use anyhow::{Context, Result, anyhow, bail};
use layerpack_fetch::Fetcher;
use layerpack_npm::install::Inside;
use layerpack_npm::{InstallPackage, InstallPlan};
use layerpack_store::nofollow::{Dir, MAX_NESTING, Root, nesting_within};
use rolldown::plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, HookResolveIdArgs, HookResolveIdOutput, HookResolveIdReturn,
    HookUsage, Plugin, PluginContext, PluginContextResolveOptions, SharedLoadPluginContext,
};
use rolldown::{Bundler, BundlerOptions, InputItem, ModuleType, OutputFormat, Platform, RawMinifyOptions, TsConfig};
use rolldown_common::side_effects::HookSideEffects;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::OnceCell;

pub mod pkgindex;

use pkgindex::PkgIndex;

struct LazyPackages {
    started: Instant,
    root: PathBuf,
    inside: Inside,
    by_path: HashMap<String, InstallPackage>,
    fetcher: Fetcher,
    cells: Mutex<HashMap<String, Arc<OnceCell<Arc<PkgIndex>>>>>,
    full: Mutex<std::collections::HashSet<String>>,
    stats: Mutex<Stats>,
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub last_fetch_ms: u64,
    pub extract_ms: u64,
    pub packages_fetched: usize,
    pub bytes_fetched: u64,
    pub packages_in_lockfile: usize,
    pub files_written: usize,
    pub full_extractions: usize,
}

fn package_name(spec: &str) -> Option<&str> {
    if spec.starts_with('.')
        || spec.starts_with('/')
        || spec.starts_with('\0')
        || spec.starts_with('#')
        || spec.contains(':')
    {
        return None;
    }
    if spec.starts_with('@') {
        let mut parts = spec.splitn(3, '/');
        let scope = parts.next()?;
        let name = parts.next()?;
        Some(&spec[..scope.len() + 1 + name.len()])
    } else {
        Some(spec.split('/').next().unwrap_or(spec))
    }
}

impl LazyPackages {
    fn candidates(&self, importer: Option<&str>, name: &str) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(imp) = importer
            && let Ok(rel) = Path::new(imp).strip_prefix(&self.root)
        {
            let rel = rel.to_string_lossy();
            let mut base = rel.as_ref();
            while let Some(idx) = base.rfind("node_modules/") {
                let after = &base[idx + "node_modules/".len()..];
                let pkg_len = if after.starts_with('@') {
                    after.splitn(3, '/').take(2).map(|s| s.len()).sum::<usize>() + 1
                } else {
                    after.split('/').next().map(|s| s.len()).unwrap_or(0)
                };
                let pkg_dir = &base[..idx + "node_modules/".len() + pkg_len];
                out.push(format!("{pkg_dir}/node_modules/{name}"));
                base = &base[..idx];
            }
        }
        out.push(format!("node_modules/{name}"));
        out
    }

    fn owner(&self, file: &str) -> Option<(String, String)> {
        let rel = Path::new(file)
            .strip_prefix(&self.root)
            .ok()?
            .to_string_lossy()
            .into_owned();
        let cells = self.cells.lock().unwrap();
        let mut best: Option<&String> = None;
        for k in cells.keys() {
            if rel.starts_with(&format!("{k}/")) && best.map(|b| k.len() > b.len()).unwrap_or(true) {
                best = Some(k);
            }
        }
        let k = best?.clone();
        let inner = rel[k.len() + 1..].to_string();
        Some((k, inner))
    }

    async fn index(&self, path: &str) -> Result<Arc<PkgIndex>> {
        let pkg = self
            .by_path
            .get(path)
            .cloned()
            .ok_or_else(|| anyhow!("{path} is not in the lockfile"))?;
        let cell = {
            let mut cells = self.cells.lock().unwrap();
            cells
                .entry(path.to_string())
                .or_insert_with(|| Arc::new(OnceCell::new()))
                .clone()
        };
        let idx = cell
            .get_or_try_init(|| async {
                let (url, integrity) = match &pkg.source {
                    layerpack_npm::Source::Registry { url, integrity } => (url.clone(), integrity.clone()),
                    layerpack_npm::Source::Git { url } => (
                        layerpack_npm::install::git_tarball_url(url).ok_or_else(|| anyhow!("git dependency {path} ({url}) is only supported for GitHub repositories pinned to a commit"))?,
                        None,
                    ),
                    other => bail!("cannot lazily fetch {path}: {other:?}"),
                };
                let blob = self
                    .fetcher
                    .blob_capped(&pkg.name, &url, integrity, layerpack_npm::install::MAX_TARBALL)
                    .await?;
                let t0 = Instant::now();
                let blob_path = blob.path.clone();
                let entries = tokio::task::spawn_blocking(move || layerpack_npm::install::read_tarball(&blob_path)).await??;
                let idx = Arc::new(PkgIndex::new(entries));
                idx.materialize(&self.inside, &self.root.join(path), "package.json")?;
                let mut s = self.stats.lock().unwrap();
                s.extract_ms += t0.elapsed().as_millis() as u64;
                s.last_fetch_ms = s.last_fetch_ms.max(self.started.elapsed().as_millis() as u64);
                s.packages_fetched += 1;
                s.bytes_fetched += blob.size;
                Ok::<Arc<PkgIndex>, anyhow::Error>(idx)
            })
            .await?;
        Ok(idx.clone())
    }

    fn full_extract(&self, path: &str, idx: &PkgIndex) -> Result<()> {
        if !self.full.lock().unwrap().insert(path.to_string()) {
            return Ok(());
        }
        let root = self.root.join(path);
        for rel in idx.files.keys() {
            idx.materialize(&self.inside, &root, rel)?;
        }
        self.stats.lock().unwrap().full_extractions += 1;
        Ok(())
    }

    fn write(&self, path: &str, idx: &PkgIndex, rel: &str) -> Result<String> {
        let root = self.root.join(path);
        idx.materialize_package_jsons(&self.inside, &root, rel)?;
        idx.materialize(&self.inside, &root, rel)?;
        self.stats.lock().unwrap().files_written += 1;
        Ok(root.join(rel).to_string_lossy().into_owned())
    }

    fn prefetch_deps(self: &Arc<Self>, path: &str, idx: &PkgIndex) {
        let importer = self.root.join(path).join("package.json").to_string_lossy().into_owned();
        for key in ["dependencies", "peerDependencies"] {
            let Some(deps) = idx.pj.get(key).and_then(|d| d.as_object()) else {
                continue;
            };
            for name in deps.keys() {
                let Some(cand) = self
                    .candidates(Some(&importer), name)
                    .into_iter()
                    .find(|c| self.by_path.contains_key(c))
                else {
                    continue;
                };
                if self.cells.lock().unwrap().contains_key(&cand) {
                    continue;
                }
                let me = self.clone();
                tokio::spawn(async move {
                    if let Ok(i) = me.index(&cand).await {
                        me.prefetch_deps(&cand, &i);
                    }
                });
            }
        }
    }
}

struct LazyInstallPlugin {
    lazy: Arc<LazyPackages>,
    css: Arc<Mutex<HashMap<String, String>>>,
    base: String,
    out: Arc<Dir>,
    refused: Arc<Mutex<Vec<String>>>,
}

fn not_in_the_app(specifier: &str) -> anyhow::Error {
    anyhow!("refusing to bundle {specifier}: it is missing or resolves outside the app directory")
}

fn plain(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::ParentDir => match out.components().next_back() {
                Some(std::path::Component::Normal(_)) => {
                    out.pop();
                }
                _ => out.push(".."),
            },
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

const TSCONFIG_KEPT: &[&str] = &[
    "allowJs",
    "baseUrl",
    "checkJs",
    "customConditions",
    "emitDecoratorMetadata",
    "experimentalDecorators",
    "importsNotUsedAsValues",
    "jsx",
    "jsxFactory",
    "jsxFragmentFactory",
    "jsxImportSource",
    "module",
    "moduleSuffixes",
    "paths",
    "preserveValueImports",
    "resolveJsonModule",
    "rewriteRelativeImportExtensions",
    "rootDirs",
    "strict",
    "strictNullChecks",
    "target",
    "useDefineForClassFields",
    "verbatimModuleSyntax",
];
const TSCONFIG_FILES: usize = 64;
const TSCONFIG_MAX: u64 = 1 << 20;
const TSCONFIG_FILE: &str = "tsconfig.layerpack.json";
const CONFIG_DIR: &str = "${configDir}";

type CompilerOptions = serde_json::Map<String, serde_json::Value>;

#[derive(Clone)]
struct TsOptions {
    options: CompilerOptions,
    paths_dir: PathBuf,
    config_dir: PathBuf,
}

fn below(dir: &Path, config_dir: &Path, value: &str) -> Option<String> {
    let (dir, value) = match value.strip_prefix(CONFIG_DIR) {
        Some(rest) => (config_dir, rest.trim_start_matches('/')),
        None => (dir, value),
    };
    if value.to_ascii_lowercase().contains("${configdir}") {
        return None;
    }
    let at = plain(&dir.join(value));
    if at.is_absolute() || at.starts_with("..") {
        return None;
    }
    Some(format!("./{}", at.display()))
}

fn below_or_later(dir: &Path, value: &str) -> Option<String> {
    match value.starts_with(CONFIG_DIR) {
        true => Some(value.to_string()),
        false => below(dir, dir, value),
    }
}

fn relative_specifier(path: &str) -> String {
    match path.starts_with("./") || path.starts_with("../") || path.starts_with('/') || path == "." || path == ".." {
        true => path.to_string(),
        false => format!("./{path}"),
    }
}

enum Visit {
    Reading,
    Read(TsOptions),
    Unusable,
}

struct TsConfigs<'a> {
    inside: &'a Inside,
    lookups: usize,
    visited: HashMap<PathBuf, Visit>,
}

impl TsConfigs<'_> {
    fn read(&self, rel: &Path) -> Option<serde_json::Value> {
        let text = String::from_utf8(self.inside.read_capped(rel, TSCONFIG_MAX).ok()?).ok()?;
        if !nesting_within(&text, MAX_NESTING) {
            return None;
        }
        json5::from_str(&text).ok()
    }

    fn named(&mut self, dir: &Path, specifier: &str) -> Option<TsOptions> {
        if !(specifier.starts_with("./") || specifier.starts_with("../") || specifier == "." || specifier == "..") {
            return None;
        }
        if self.lookups >= TSCONFIG_FILES {
            return None;
        }
        self.lookups += 1;
        let at = plain(&dir.join(specifier));
        if at.is_absolute() || at.starts_with("..") {
            return None;
        }
        let mut candidates = vec![at.clone()];
        if at.extension().is_none_or(|e| e != "json") {
            candidates.push(PathBuf::from(format!("{}.json", at.display())));
        }
        candidates.push(at.join("tsconfig.json"));
        for rel in candidates {
            match self.visited.get(&rel) {
                Some(Visit::Read(options)) => return Some(options.clone()),
                Some(Visit::Reading) => return None,
                Some(Visit::Unusable) => continue,
                None => {}
            }
            let Some(config) = self.read(&rel) else {
                self.visited.insert(rel, Visit::Unusable);
                continue;
            };
            return Some(self.chain(&rel, &config));
        }
        None
    }

    fn chain(&mut self, rel: &Path, config: &serde_json::Value) -> TsOptions {
        self.visited.insert(rel.to_path_buf(), Visit::Reading);
        let dir = rel.parent().unwrap_or(Path::new("")).to_path_buf();
        let mut merged = TsOptions {
            options: CompilerOptions::new(),
            paths_dir: dir.clone(),
            config_dir: dir.clone(),
        };
        let extends: Vec<&str> = match config.get("extends") {
            Some(serde_json::Value::String(one)) => vec![one.as_str()],
            Some(serde_json::Value::Array(many)) => many.iter().filter_map(|v| v.as_str()).collect(),
            _ => Vec::new(),
        };
        for specifier in extends {
            let Some(base) = self.named(&dir, specifier) else {
                continue;
            };
            if base.options.contains_key("paths") {
                merged.paths_dir = base.paths_dir;
            }
            merged.options.extend(base.options);
        }
        let own = config.get("compilerOptions").and_then(|o| o.as_object());
        for (key, value) in own.into_iter().flatten() {
            if !TSCONFIG_KEPT.contains(&key.as_str()) {
                continue;
            }
            let value = match (key.as_str(), value) {
                ("baseUrl", serde_json::Value::String(url)) => match below_or_later(&dir, url) {
                    Some(url) => url.into(),
                    None => {
                        merged.options.remove(key);
                        continue;
                    }
                },
                ("rootDirs", serde_json::Value::Array(dirs)) => dirs
                    .iter()
                    .filter_map(|d| below_or_later(&dir, d.as_str()?))
                    .collect::<Vec<_>>()
                    .into(),
                ("baseUrl" | "rootDirs", _) => {
                    merged.options.remove(key);
                    continue;
                }
                ("paths", _) => {
                    merged.paths_dir = dir.clone();
                    value.clone()
                }
                _ => value.clone(),
            };
            merged.options.insert(key.clone(), value);
        }
        self.visited.insert(rel.to_path_buf(), Visit::Read(merged.clone()));
        merged
    }
}

fn governs_the_app(options: &CompilerOptions) -> bool {
    ["jsx", "jsxImportSource", "paths", "baseUrl"]
        .iter()
        .any(|key| options.contains_key(*key))
}

fn app_tsconfig(inside: &Inside) -> Option<String> {
    let mut configs = TsConfigs {
        inside,
        lookups: 0,
        visited: HashMap::new(),
    };
    let rel = Path::new("tsconfig.json");
    let root = configs.read(rel)?;
    let mut chosen = configs.chain(rel, &root);
    let solution = root
        .get("files")
        .and_then(|f| f.as_array())
        .is_some_and(|f| f.is_empty())
        || root.get("compilerOptions").is_none();
    if solution {
        let referenced: Vec<TsOptions> = root
            .get("references")
            .and_then(|r| r.as_array())
            .into_iter()
            .flatten()
            .filter_map(|r| r.get("path")?.as_str())
            .filter_map(|path| configs.named(Path::new(""), &relative_specifier(path)))
            .collect();
        let at = referenced.iter().position(|r| governs_the_app(&r.options)).unwrap_or(0);
        if let Some(project) = referenced.into_iter().nth(at) {
            chosen = project;
        }
    }
    let TsOptions {
        mut options,
        paths_dir,
        config_dir,
    } = chosen;
    let settled = |value: &serde_json::Value| below(Path::new(""), &config_dir, value.as_str()?);
    if let Some(url) = options.remove("baseUrl")
        && let Some(url) = settled(&url)
    {
        options.insert("baseUrl".into(), url.into());
    }
    if let Some(serde_json::Value::Array(dirs)) = options.get_mut("rootDirs") {
        *dirs = dirs.iter().filter_map(settled).map(Into::into).collect();
    }
    let base_url = options.get("baseUrl").and_then(|u| u.as_str()).map(PathBuf::from);
    if let Some(serde_json::Value::Object(paths)) = options.get_mut("paths") {
        for targets in paths.values_mut() {
            let kept: Vec<serde_json::Value> = targets
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t.as_str())
                .filter_map(|t| {
                    let at = below(base_url.as_deref().unwrap_or(&paths_dir), &config_dir, t)?;
                    Some(match base_url {
                        Some(_) => format!("{CONFIG_DIR}/{}", at.trim_start_matches("./")),
                        None => at,
                    })
                })
                .map(Into::into)
                .collect();
            *targets = kept.into();
        }
    }
    Some(serde_json::json!({ "compilerOptions": options }).to_string())
}

fn read_inside(inside: &Inside, path: &Path) -> Result<Vec<u8>> {
    inside.read(path).map_err(|_| {
        anyhow!(
            "refusing to bundle {}: it is missing or resolves outside the app directory",
            path.display()
        )
    })
}

fn text_inside(inside: &Inside, path: &Path) -> Result<String> {
    String::from_utf8(read_inside(inside, path)?).map_err(|_| anyhow!("{} is not valid UTF-8", path.display()))
}

fn write_out(out: &Dir, name: &str, data: &[u8]) -> Result<()> {
    out.write(name, data, 0o666)
        .with_context(|| format!("writing {name} to the output directory"))
}

const ASSET_EXTS: &[&str] = &[
    "svg", "png", "jpg", "jpeg", "gif", "webp", "avif", "ico", "bmp", "woff", "woff2", "ttf", "otf", "eot", "mp4",
    "webm", "ogg", "mp3", "wav", "flac", "aac", "pdf", "txt",
];
const INLINE_LIMIT: usize = 4096;

fn mime_of(ext: &str) -> &'static str {
    match ext {
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        _ => "application/octet-stream",
    }
}

const PUBLIC_PREFIX: &str = "\0layerpack-public:";

impl std::fmt::Debug for LazyInstallPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LazyInstallPlugin")
    }
}

impl Plugin for LazyInstallPlugin {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("layerpack:lazy-install")
    }

    async fn resolve_id(&self, ctx: &PluginContext, args: &HookResolveIdArgs<'_>) -> HookResolveIdReturn {
        match self.resolve_lazily(args).await? {
            Some(resolved) => Ok(Some(resolved)),
            None => self.keep_inside(ctx, args).await,
        }
    }

    async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
        self.load_module(args).inspect_err(|e| {
            self.refused.lock().unwrap().push(format!("{e:#}"));
        })
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::ResolveId | HookUsage::Load
    }
}

fn path_like(specifier: &str) -> bool {
    specifier.starts_with('/') || specifier.starts_with("./") || specifier.starts_with("../")
}

impl LazyInstallPlugin {
    fn refuse(&self, specifier: &str) -> anyhow::Error {
        let refused = not_in_the_app(specifier);
        self.refused.lock().unwrap().push(format!("{refused:#}"));
        refused
    }

    async fn keep_inside(&self, ctx: &PluginContext, args: &HookResolveIdArgs<'_>) -> HookResolveIdReturn {
        let options = PluginContextResolveOptions {
            import_kind: args.kind,
            is_entry: args.is_entry,
            skip_self: true,
            custom: args.custom.clone(),
            attributes: args.attributes.clone(),
        };
        let stated = matches!(
            args.kind,
            rolldown_common::ImportKind::Import | rolldown_common::ImportKind::DynamicImport
        );
        match ctx.resolve(args.specifier, args.importer, Some(options)).await? {
            Ok(found) => {
                let id = found.id.as_str();
                let file = Path::new(id.split('?').next().unwrap_or(id));
                let outside = !found.external.is_external() && file.is_absolute() && !self.lazy.inside.holds(file);
                match outside {
                    false => Ok(None),
                    true if path_like(args.specifier) => Err(self.refuse(args.specifier)),
                    true => Ok(Some(HookResolveIdOutput {
                        id: args.specifier.into(),
                        external: Some(true.into()),
                        ..Default::default()
                    })),
                }
            }
            Err(_) if stated && path_like(args.specifier) => Err(self.refuse(args.specifier)),
            Err(_) => Ok(None),
        }
    }

    async fn resolve_lazily(&self, args: &HookResolveIdArgs<'_>) -> HookResolveIdReturn {
        let inside = &self.lazy.inside;
        if args
            .specifier
            .get(..5)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
        {
            return Err(self.refuse(args.specifier));
        }
        if args.specifier.starts_with('/') && !args.specifier.starts_with("//") {
            let clean = args.specifier.split(['?', '#']).next().unwrap_or(args.specifier);
            if clean.split('/').any(|part| part == "..") {
                return Err(self.refuse(args.specifier));
            }
            let rel = clean.trim_start_matches('/');
            if inside.open_file(&self.lazy.root.join("public").join(rel)).is_ok() {
                return Ok(Some(HookResolveIdOutput::from_id(format!(
                    "{PUBLIC_PREFIX}{clean}#public"
                ))));
            }
            for p in [self.lazy.root.join(rel), PathBuf::from(clean)] {
                if inside.open_file(&p).is_ok() {
                    return Ok(Some(HookResolveIdOutput::from_id(p.to_string_lossy().into_owned())));
                }
            }
            return Err(self.refuse(args.specifier));
        }
        if args.specifier.starts_with("./") || args.specifier.starts_with("../") {
            let from = args.importer.map(|i| Path::new(i.split('?').next().unwrap_or(i)));
            let dir = from.and_then(Path::parent).unwrap_or(&self.lazy.root);
            let relative = args.specifier.split(['?', '#']).next().unwrap_or(args.specifier);
            if inside.holds(dir) && !inside.holds(&plain(&dir.join(relative))) {
                return Err(self.refuse(args.specifier));
            }
        }
        let require = matches!(args.kind, rolldown_common::ImportKind::Require);
        let conditions: &[&str] = if require {
            &["require", "module", "browser", "production", "default"]
        } else {
            &["import", "module", "browser", "production", "default"]
        };
        let lazy = &self.lazy;
        let (spec, query) = match args.specifier.find('?') {
            Some(at) => args.specifier.split_at(at),
            None => (args.specifier, ""),
        };
        let found: Option<(String, Arc<PkgIndex>, Option<String>)> = if let Some(name) = package_name(spec) {
            let Some(cand) = lazy
                .candidates(args.importer, name)
                .into_iter()
                .find(|c| lazy.by_path.contains_key(c))
            else {
                return Ok(None);
            };
            let idx = lazy.index(&cand).await?;
            lazy.prefetch_deps(&cand, &idx);
            let subpath = spec[name.len()..].trim_start_matches('/');
            let rel = if idx.browser_remaps() {
                None
            } else {
                idx.resolve_subpath(subpath, conditions)
            };
            Some((cand, idx, rel))
        } else if let Some(imp) = args.importer
            && let Some((pkg, inner)) = lazy.owner(imp)
        {
            let idx = lazy.index(&pkg).await?;
            if spec.starts_with('#') {
                let rel = idx
                    .pj
                    .get("imports")
                    .and_then(|m| pkgindex::resolve_exports(m, spec, conditions))
                    .and_then(|t| idx.resolve_path(t.trim_start_matches("./")));
                Some((pkg, idx, rel))
            } else if spec.starts_with('.') {
                let dir = Path::new(&inner)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let target = if dir.is_empty() {
                    spec.to_string()
                } else {
                    format!("{dir}/{spec}")
                };
                let rel = if idx.browser_remaps() {
                    None
                } else {
                    idx.resolve_path(&target)
                };
                Some((pkg, idx, rel))
            } else {
                None
            }
        } else {
            None
        };
        let Some((pkg, idx, rel)) = found else { return Ok(None) };
        match rel {
            Some(rel) => {
                let id = lazy.write(&pkg, &idx, &rel)?;
                let mut out = HookResolveIdOutput::from_id(format!("{id}{query}"));
                out.package_json_path = Some(lazy.root.join(&pkg).join("package.json").to_string_lossy().into_owned());
                if let Some(se) = idx.side_effects(&rel) {
                    out.side_effects = Some(if se {
                        HookSideEffects::True
                    } else {
                        HookSideEffects::False
                    });
                }
                Ok(Some(out))
            }
            None => {
                lazy.full_extract(&pkg, &idx)?;
                Ok(None)
            }
        }
    }

    fn load_module(&self, args: &HookLoadArgs<'_>) -> HookLoadReturn {
        if let Some(url) = args.id.strip_prefix(PUBLIC_PREFIX) {
            let url = url.trim_end_matches("#public");
            let base = self.base.trim_end_matches('/');
            return Ok(Some(HookLoadOutput {
                code: format!("export default {:?};", format!("{base}{url}")).into(),
                module_type: Some(ModuleType::Js),
                ..Default::default()
            }));
        }
        if args.id.starts_with('\0') || args.id.starts_with("rolldown:") {
            return Ok(None);
        }
        let path = args.id.split('?').next().unwrap_or(args.id);
        if !Path::new(path).is_absolute() {
            bail!("refusing to bundle {path}: it is missing or resolves outside the app directory");
        }
        let inside = &self.lazy.inside;
        let ext = Path::new(path)
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if ASSET_EXTS.contains(&ext.as_str()) {
            let data = read_inside(inside, Path::new(path))?;
            let url = if data.len() < INLINE_LIMIT
                && !matches!(ext.as_str(), "woff" | "woff2" | "ttf" | "otf" | "eot")
                && !args.id.contains("?url")
            {
                use base64::Engine;
                format!(
                    "data:{};base64,{}",
                    mime_of(&ext),
                    base64::engine::general_purpose::STANDARD.encode(&data)
                )
            } else {
                let stem = Path::new(path)
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let name = format!("assets/{stem}-{}.{ext}", short_hash(&data));
                write_out(&self.out, &name, &data)?;
                format!("{}/{name}", self.base.trim_end_matches('/'))
            };
            return Ok(Some(HookLoadOutput {
                code: format!("export default {url:?};").into(),
                module_type: Some(ModuleType::Js),
                ..Default::default()
            }));
        }
        if path.ends_with(".css") {
            if path.ends_with(".module.css") || args.id.contains('?') {
                anyhow::bail!(
                    "CSS modules and CSS query imports are not supported by the native bundler: {}",
                    args.id
                );
            }
            let text = text_inside(inside, Path::new(path))?;
            self.css.lock().unwrap().insert(args.id.to_string(), text);
            return Ok(Some(HookLoadOutput {
                code: "export {};".into(),
                side_effects: Some(HookSideEffects::NoTreeshake),
                module_type: Some(ModuleType::Js),
                ..Default::default()
            }));
        }
        if args.id.contains('?') {
            bail!(
                "refusing to bundle {}: query imports of modules are not supported by the native bundler",
                args.id
            );
        }
        Ok(Some(HookLoadOutput {
            code: text_inside(inside, Path::new(path))?.into(),
            ..Default::default()
        }))
    }
}

pub struct SpaInput {
    pub root: PathBuf,
    pub out_dir: PathBuf,
    pub plan: Arc<InstallPlan>,
    pub fetcher: Fetcher,
    pub base: String,
    pub env: BTreeMap<String, String>,
}

pub struct SpaOutput {
    pub stats: Stats,
    pub files: usize,
    pub ms: u64,
}

fn html_entries(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut pos = 0;
    while let Some(i) = lower[pos..].find("<script") {
        let start = pos + i;
        let end = match lower[start..].find('>') {
            Some(e) => start + e,
            None => break,
        };
        let tag = &html[start..=end];
        let tag_lower = &lower[start..=end];
        if (tag_lower.contains("type=\"module\"") || tag_lower.contains("type='module'"))
            && let Some(src) = attr(tag, "src")
            && !src.starts_with("http")
        {
            out.push(src);
        }
        pos = end + 1;
    }
    out
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let key = format!("{name}=");
    // `src=` must start an attribute, so `data-src=` does not match.
    let i = lower
        .match_indices(&key)
        .map(|(i, _)| i)
        .find(|&i| i == 0 || lower.as_bytes()[i - 1].is_ascii_whitespace())?;
    let rest = &tag[i + key.len()..];
    let q = rest.chars().next()?;
    if q == '"' || q == '\'' {
        let r = &rest[1..];
        let e = r.find(q)?;
        Some(r[..e].to_string())
    } else {
        Some(rest.split([' ', '>']).next()?.to_string())
    }
}

fn remove_entry_scripts(html: &str, entries: &[String]) -> String {
    let mut out = html.to_string();
    for e in entries {
        let lower = out.to_ascii_lowercase();
        let mut pos = 0;
        while let Some(i) = lower[pos..].find("<script") {
            let start = pos + i;
            let Some(close) = lower[start..].find("</script>") else {
                break;
            };
            let end = start + close + "</script>".len();
            let tag_end = start + lower[start..].find('>').unwrap_or(0);
            let tag = &out[start..=tag_end];
            if attr(tag, "src").as_deref() == Some(e.as_str()) {
                let mut s = String::new();
                s.push_str(&out[..start]);
                s.push_str(&out[end..]);
                out = s;
                break;
            }
            pos = end;
        }
    }
    out
}

pub async fn build_spa(input: SpaInput) -> Result<SpaOutput> {
    let start = Instant::now();
    let inside = Inside::new(&input.root)?;
    let html = inside
        .read(Path::new("index.html"))
        .map_err(|_| anyhow!("index.html is missing or resolves outside the app directory"))
        .and_then(|data| String::from_utf8(data).context("index.html is not valid UTF-8"))
        .context("reading index.html")?;
    let entries = html_entries(&html);
    if entries.is_empty() {
        bail!("index.html has no module script entry");
    }
    input.plan.check_paths()?;
    let mut by_path = HashMap::new();
    for p in &input.plan.packages {
        by_path.insert(p.path.clone(), p.clone());
    }
    let lazy = Arc::new(LazyPackages {
        started: Instant::now(),
        root: input.root.clone(),
        inside,
        by_path,
        fetcher: input.fetcher.clone(),
        cells: Mutex::new(HashMap::new()),
        full: Mutex::new(std::collections::HashSet::new()),
        stats: Mutex::new(Stats {
            packages_in_lockfile: input.plan.packages.len(),
            ..Default::default()
        }),
    });
    for l in &input.plan.links {
        let (parent, name) = l.path.rsplit_once('/').unwrap_or(("", &l.path));
        let target = plain(&Path::new(parent).join(&l.target));
        let mut after_a_name = Path::new(&l.target)
            .components()
            .skip_while(|c| !matches!(c, std::path::Component::Normal(_)));
        if target.is_absolute()
            || target.starts_with("..")
            || after_a_name.any(|c| c == std::path::Component::ParentDir)
        {
            continue;
        }
        let _ = lazy.inside.dir(Path::new(parent))?.symlink(&l.target, name);
    }
    let out = match input.out_dir.strip_prefix(&input.root) {
        Ok(rel) => lazy.inside.top().create_dir_all(rel),
        Err(_) => Dir::create(&input.out_dir),
    }
    .with_context(|| format!("opening the output directory {}", input.out_dir.display()))?;
    out.create_dir_all("assets")
        .context("creating assets in the output directory")?;
    let out = Arc::new(out);
    let mut defines: Vec<(String, String)> = vec![
        ("process.env.NODE_ENV".into(), "\"production\"".into()),
        ("import.meta.env.MODE".into(), "\"production\"".into()),
        ("import.meta.env.PROD".into(), "true".into()),
        ("import.meta.env.DEV".into(), "false".into()),
        ("import.meta.env.SSR".into(), "false".into()),
        ("import.meta.env.BASE_URL".into(), format!("{:?}", input.base)),
    ];
    let mut env_obj = vec![
        ("MODE".to_string(), "\"production\"".to_string()),
        ("PROD".to_string(), "true".to_string()),
        ("DEV".to_string(), "false".to_string()),
        ("SSR".to_string(), "false".to_string()),
        ("BASE_URL".to_string(), format!("{:?}", input.base)),
    ];
    for (k, v) in &input.env {
        if k.starts_with("VITE_") {
            defines.push((format!("import.meta.env.{k}"), format!("{v:?}")));
            env_obj.push((k.clone(), format!("{v:?}")));
        }
    }
    let obj = format!(
        "{{{}}}",
        env_obj
            .iter()
            .map(|(k, v)| format!("{k:?}:{v}"))
            .collect::<Vec<_>>()
            .join(",")
    );
    defines.push(("import.meta.env".into(), obj));
    let reader = lazy.clone();
    let tsconfig = match tokio::task::spawn_blocking(move || app_tsconfig(&reader.inside)).await? {
        Some(flat) => {
            lazy.inside
                .top()
                .write(TSCONFIG_FILE, flat, 0o644)
                .with_context(|| format!("writing {TSCONFIG_FILE}"))?;
            TsConfig::Manual(input.root.join(TSCONFIG_FILE))
        }
        None => TsConfig::Auto(false),
    };
    let options = BundlerOptions {
        tsconfig: Some(tsconfig),
        input: Some(
            entries
                .iter()
                .map(|e| InputItem {
                    name: Some("index".into()),
                    import: format!("./{}", e.trim_start_matches('/')),
                })
                .collect(),
        ),
        cwd: Some(input.root.clone()),
        dir: Some(input.out_dir.to_string_lossy().into_owned()),
        format: Some(OutputFormat::Esm),
        platform: Some(Platform::Browser),
        minify: Some(RawMinifyOptions::Bool(true)),
        entry_filenames: Some("assets/[name]-[hash].js".to_string().into()),
        chunk_filenames: Some("assets/[name]-[hash].js".to_string().into()),
        asset_filenames: Some("assets/[name]-[hash][extname]".to_string().into()),
        define: Some(defines.into_iter().collect()),
        ..Default::default()
    };
    let css_map: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let refused: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let plugin = rolldown::plugin::__inner::Pluginable::new_shared(LazyInstallPlugin {
        lazy: lazy.clone(),
        css: css_map.clone(),
        base: input.base.clone(),
        out: out.clone(),
        refused: refused.clone(),
    });
    let mut bundler = Bundler::with_plugins(options, vec![plugin]).map_err(|e| anyhow!("{e:?}"))?;
    let output = bundler.generate().await.map_err(|e| {
        let reasons = refused.lock().unwrap().join("; ");
        let sep = if reasons.is_empty() { "" } else { ": " };
        anyhow!("bundling failed: {e}{sep}{reasons}")
    })?;
    for o in &output.assets {
        match o {
            rolldown_common::Output::Chunk(c) => write_out(&out, &c.filename, c.code.as_bytes())?,
            rolldown_common::Output::Asset(a) => write_out(&out, &a.filename, a.source.as_bytes())?,
        }
    }
    let mut entry_js = None;
    let mut css = Vec::new();
    let mut chunks: Vec<&Arc<rolldown_common::OutputChunk>> = Vec::new();
    for o in &output.assets {
        match o {
            rolldown_common::Output::Chunk(c) => {
                if c.is_entry {
                    entry_js = Some(c.filename.to_string());
                }
                chunks.push(c);
            }
            rolldown_common::Output::Asset(a) if a.filename.ends_with(".css") => css.push(a.filename.to_string()),
            _ => {}
        }
    }
    chunks.sort_by_key(|c| (!c.is_entry, c.filename.to_string()));
    let css_contents = css_map.lock().unwrap().clone();
    let mut ordered: Vec<String> = Vec::new();
    for c in &chunks {
        for m in &c.module_ids {
            let id = m.as_str().to_string();
            if css_contents.contains_key(&id) && !ordered.contains(&id) {
                ordered.push(id);
            }
        }
    }
    for id in css_contents.keys() {
        if !ordered.contains(id) {
            ordered.push(id.clone());
        }
    }
    ordered.dedup();
    if !ordered.is_empty() {
        let mut combined = String::new();
        let mut copied: HashMap<PathBuf, String> = HashMap::new();
        for id in &ordered {
            let path = PathBuf::from(id.split('?').next().unwrap_or(id));
            combined.push_str(&process_css(
                &lazy.inside,
                &path,
                &css_contents[id],
                &out,
                &input.base,
                &mut copied,
                0,
            )?);
        }
        let hash = short_hash(combined.as_bytes());
        let name = format!("assets/index-{hash}.css");
        write_out(&out, &name, combined.as_bytes())?;
        css.push(name);
    }
    let entry_js = entry_js.ok_or_else(|| anyhow!("bundle produced no entry chunk"))?;
    let base = input.base.trim_end_matches('/');
    let mut head = format!("<script type=\"module\" crossorigin src=\"{base}/{entry_js}\"></script>");
    for c in &css {
        head.push_str(&format!(
            "\n    <link rel=\"stylesheet\" crossorigin href=\"{base}/{c}\">"
        ));
    }
    let mut out_html = remove_entry_scripts(&html, &entries);
    match out_html.to_ascii_lowercase().find("</head>") {
        Some(i) => out_html.insert_str(i, &format!("  {head}\n  ")),
        None => out_html = format!("{head}\n{out_html}"),
    }
    write_out(&out, "index.html", out_html.as_bytes())?;
    let public = input.root.join("public");
    if public.is_dir() {
        let mut left = MAX_PUBLIC_ENTRIES;
        copy_dir(&lazy.inside, &public, &out, 0, &mut left)?;
    }
    let stats = lazy.stats.lock().unwrap().clone();
    Ok(SpaOutput {
        stats,
        files: output.assets.len() + 1,
        ms: start.elapsed().as_millis() as u64,
    })
}

fn short_hash(data: &[u8]) -> String {
    use sha2::Digest;
    let h = sha2::Sha256::digest(data);
    let mut s = String::new();
    for b in h.iter().take(5) {
        s.push_str(&format!("{b:02x}"));
    }
    s.truncate(8);
    s
}

fn process_css(
    inside: &Inside,
    path: &Path,
    text: &str,
    out: &Dir,
    base: &str,
    copied: &mut HashMap<PathBuf, String>,
    depth: usize,
) -> Result<String> {
    use lightningcss::dependencies::{Dependency, DependencyOptions};
    use lightningcss::printer::PrinterOptions;
    use lightningcss::stylesheet::{MinifyOptions, ParserOptions, StyleSheet};
    if depth > 32 {
        bail!("@import nesting too deep at {}", path.display());
    }
    let filename = path.to_string_lossy().into_owned();
    let mut sheet = StyleSheet::parse(
        text,
        ParserOptions {
            filename: filename.clone(),
            ..Default::default()
        },
    )
    .map_err(|e| anyhow!("parsing {filename}: {e}"))?;
    sheet
        .minify(MinifyOptions::default())
        .map_err(|e| anyhow!("minifying {filename}: {e}"))?;
    let res = sheet
        .to_css(PrinterOptions {
            minify: true,
            analyze_dependencies: Some(DependencyOptions { remove_imports: true }),
            ..Default::default()
        })
        .map_err(|e| anyhow!("printing {filename}: {e}"))?;
    let mut code = res.code;
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut prefix = String::new();
    for dep in res.dependencies.unwrap_or_default() {
        match dep {
            Dependency::Import(imp) => {
                if imp.url.starts_with("http") || imp.url.starts_with("//") {
                    prefix.push_str(&format!("@import url({:?});", imp.url));
                    continue;
                }
                let target = dir.join(&imp.url);
                let t = text_inside(inside, &target).with_context(|| format!("@import {} from {filename}", imp.url))?;
                prefix.push_str(&process_css(inside, &target, &t, out, base, copied, depth + 1)?);
            }
            Dependency::Url(u) => {
                let url = u.url.clone();
                let replacement = if url.starts_with("data:")
                    || url.starts_with("http")
                    || url.starts_with("//")
                    || url.starts_with('#')
                    || url.starts_with('/')
                {
                    url.clone()
                } else {
                    let clean = url.split(['?', '#']).next().unwrap_or(&url);
                    let src = dir.join(clean);
                    match copied.get(&src) {
                        Some(r) => r.clone(),
                        None => {
                            let data =
                                read_inside(inside, &src).with_context(|| format!("url({url}) in {filename}"))?;
                            let stem = src
                                .file_stem()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            let ext = src
                                .extension()
                                .map(|s| format!(".{}", s.to_string_lossy()))
                                .unwrap_or_default();
                            let name = format!("assets/{stem}-{}{ext}", short_hash(&data));
                            write_out(out, &name, &data)?;
                            let r = format!("{}/{name}", base.trim_end_matches('/'));
                            copied.insert(src.clone(), r.clone());
                            r
                        }
                    }
                };
                code = code.replace(&u.placeholder, &replacement);
            }
        }
    }
    Ok(format!("{prefix}{code}"))
}

const MAX_PUBLIC_ENTRIES: usize = 100_000;

fn copy_dir(inside: &Inside, from: &Path, to: &Dir, depth: usize, left: &mut usize) -> Result<()> {
    if depth > 32 {
        bail!("{} is nested too deep (symlink loop?)", from.display());
    }
    let broken = |p: &Path| anyhow!("{} is a broken link or points outside the app directory", p.display());
    let dir = inside.existing_dir(from).map_err(|_| broken(from))?;
    for name in dir.entries()? {
        if *left == 0 {
            bail!(
                "{} holds too many entries to copy (links that point back into it?)",
                from.display()
            );
        }
        *left -= 1;
        let p = from.join(&name);
        if p.is_dir() {
            let below = to
                .create_dir_all(&name)
                .with_context(|| format!("creating {} in the output directory", p.display()))?;
            copy_dir(inside, &p, &below, depth + 1, left)?;
        } else {
            let mut file = inside.open_file(&p).map_err(|_| broken(&p))?;
            let mode = file.metadata()?.permissions().mode() & 0o777;
            let mut copy = to
                .create_file(&name, mode)
                .with_context(|| format!("writing {} to the output directory", p.display()))?;
            std::io::copy(&mut file, &mut copy)?;
        }
    }
    Ok(())
}

pub fn simple_vite_config(root: &Path) -> bool {
    let names = ["vite.config.ts", "vite.config.js", "vite.config.mjs", "vite.config.mts"];
    let Some(name) = names.iter().find(|f| root.join(f).symlink_metadata().is_ok()) else {
        return true;
    };
    let Ok(cfg) = Root::open(root).and_then(|app| app.read_to_string(name)) else {
        return false;
    };
    let mut imports: Vec<String> = Vec::new();
    for line in cfg.lines() {
        let l = line.trim();
        if l.starts_with("import ")
            && let Some(from) = l.rsplit(" from ").next()
        {
            imports.push(
                from.trim()
                    .trim_end_matches(';')
                    .trim_matches(|c| c == '\'' || c == '"')
                    .to_string(),
            );
        }
    }
    let allowed = [
        "vite",
        "@vitejs/plugin-react",
        "@vitejs/plugin-react-swc",
        "node:path",
        "path",
        "node:url",
        "url",
    ];
    let postcss = [
        "postcss.config.js",
        "postcss.config.cjs",
        "postcss.config.mjs",
        "postcss.config.ts",
        "tailwind.config.js",
        "tailwind.config.ts",
    ]
    .iter()
    .any(|f| root.join(f).exists());
    !postcss
        && imports.iter().all(|i| allowed.contains(&i.as_str()))
        && !cfg.contains("resolve:")
        && !cfg.contains("css:")
        && !cfg.contains("build:")
        && !cfg.contains("define:")
        && !cfg.contains("base:")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_and_names() {
        let html = r#"<html><head><script type="module" src="/src/main.tsx"></script></head><body></body></html>"#;
        assert_eq!(html_entries(html), vec!["/src/main.tsx"]);
        assert_eq!(package_name("@mui/material/Button"), Some("@mui/material"));
        assert_eq!(package_name("react-dom/client"), Some("react-dom"));
        assert_eq!(package_name("./x"), None);
        let out = remove_entry_scripts(html, &["/src/main.tsx".to_string()]);
        assert!(!out.contains("main.tsx"));
    }

    #[test]
    fn attr_needs_a_boundary() {
        let tag = r#"<script data-src="/lazy.js" type="module" src="/src/main.ts">"#;
        assert_eq!(attr(tag, "src").as_deref(), Some("/src/main.ts"));
        assert_eq!(attr(r#"<script data-src="/lazy.js">"#, "src"), None);
        assert_eq!(attr("<script\tSRC=/a.js>", "src").as_deref(), Some("/a.js"));
    }

    #[test]
    fn css_and_public_reads_stay_inside_root() {
        let base = std::env::temp_dir().join(format!("layerpack-bundle-inside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("app");
        std::fs::create_dir_all(root.join("public")).unwrap();
        std::fs::write(base.join("secret.png"), "s").unwrap();
        std::os::unix::fs::symlink(base.join("secret.png"), root.join("public/x.png")).unwrap();
        let inside = Inside::new(&root).unwrap();
        let out_path = root.join("dist");
        let out = Dir::create(&out_path).unwrap();
        out.create_dir_all("assets").unwrap();
        assert!(copy_dir(&inside, &root.join("public"), &out, 0, &mut 1000).is_err());
        assert!(!out_path.join("x.png").exists());
        let mut copied = HashMap::new();
        assert!(
            process_css(
                &inside,
                &root.join("a.css"),
                "a{background:url(../secret.png)}",
                &out,
                "/",
                &mut copied,
                0
            )
            .is_err()
        );
        assert!(
            process_css(
                &inside,
                &root.join("a.css"),
                "@import '../secret.png';",
                &out,
                "/",
                &mut copied,
                0
            )
            .is_err()
        );
        std::fs::remove_file(root.join("public/x.png")).unwrap();
        std::os::unix::fs::symlink(&root, root.join("public/loop")).unwrap();
        assert!(copy_dir(&inside, &root.join("public"), &out, 0, &mut 1000).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    struct App {
        tmp: tempfile::TempDir,
        root: PathBuf,
        outside: PathBuf,
    }

    fn app(files: &[(&str, &str)]) -> App {
        let tmp = tempfile::tempdir().unwrap();
        let (root, outside) = (tmp.path().join("app"), tmp.path().join("outside"));
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "TOP-SECRET-TOKEN").unwrap();
        std::fs::write(outside.join("secret.json"), r#"{"token":"TOP-SECRET-TOKEN"}"#).unwrap();
        for (rel, data) in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, data).unwrap();
        }
        App { tmp, root, outside }
    }

    async fn build(app: &App) -> Result<SpaOutput> {
        build_with(app, InstallPlan::default()).await
    }

    async fn build_with(app: &App, plan: InstallPlan) -> Result<SpaOutput> {
        let store = Arc::new(layerpack_store::Store::open(app.tmp.path().join("store")).unwrap());
        build_spa(SpaInput {
            root: app.root.clone(),
            out_dir: app.root.join("dist"),
            plan: Arc::new(plan),
            fetcher: Fetcher::new(store, 4).unwrap(),
            base: "/".into(),
            env: BTreeMap::new(),
        })
        .await
    }

    fn output(dir: &Path) -> String {
        let mut all = String::new();
        let Ok(entries) = std::fs::read_dir(dir) else {
            return all;
        };
        for e in entries.flatten() {
            if e.file_type().unwrap().is_dir() {
                all.push_str(&output(&e.path()));
            } else if let Ok(data) = std::fs::read(e.path()) {
                all.push_str(&String::from_utf8_lossy(&data));
            }
        }
        all
    }

    const INDEX: &str = r#"<html><head><script type="module" src="/src/main.js"></script></head><body></body></html>"#;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_query_in_a_module_id_cannot_reach_files_outside_the_app() {
        use std::os::unix::fs::symlink;
        let a = app(&[
            ("index.html", INDEX),
            (
                "src/main.js",
                "import leak from './a.js?/../x.txt';\nimport one from './a.js';\ndocument.title = leak + one;\n",
            ),
            ("src/a.js", "export default 'one';\n"),
            ("src/a.js?/placeholder", ""),
        ]);
        symlink(a.outside.join("secret.txt"), a.root.join("src/x.txt")).unwrap();
        let err = build(&a).await.err().expect("the build must fail");
        assert!(format!("{err:#}").contains("refusing to bundle"), "{err:#}");
        assert!(!output(&a.root.join("dist")).contains("TOP-SECRET-TOKEN"));

        let json = "import leak from './a.js?/../../../outside/secret.json';\ndocument.title = leak.token;\n";
        std::fs::write(a.root.join("src/main.js"), json).unwrap();
        assert!(build(&a).await.is_err());
        assert!(!output(&a.root.join("dist")).contains("TOP-SECRET-TOKEN"));

        std::fs::create_dir_all(a.root.join("src/a.js#")).unwrap();
        let fragment = "import leak from './a.js#/../x.txt';\ndocument.title = leak;\n";
        std::fs::write(a.root.join("src/main.js"), fragment).unwrap();
        assert!(build(&a).await.is_err());
        assert!(!output(&a.root.join("dist")).contains("TOP-SECRET-TOKEN"));

        std::fs::write(
            a.root.join("src/main.js"),
            "import leak from './x.txt';\ndocument.title = leak;\n",
        )
        .unwrap();
        assert!(build(&a).await.is_err());
        assert!(!output(&a.root.join("dist")).contains("TOP-SECRET-TOKEN"));

        std::fs::write(
            a.root.join("src/main.js"),
            "import one from './a.js';\ndocument.title = one;\n",
        )
        .unwrap();
        build(&a).await.unwrap();
        assert!(output(&a.root.join("dist")).contains("one"));
    }

    fn serving(body: Vec<u8>) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/icons.tgz", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut conn in listener.incoming().flatten() {
                let (mut request, mut byte) = (Vec::new(), [0u8; 1]);
                while !request.ends_with(b"\r\n\r\n") && conn.read(&mut byte).unwrap_or(0) == 1 {
                    request.push(byte[0]);
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = conn.write_all(head.as_bytes()).and_then(|()| conn.write_all(&body));
            }
        });
        url
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_of_a_package_keeps_the_query_it_was_imported_with() {
        layerpack_fetch::ensure_tls();
        let mut tar = layerpack_oci::tar::TarWriter::new(Vec::new());
        for (name, text) in [
            ("package/package.json", r#"{"name":"icons","version":"1.0.0"}"#),
            (
                "package/small.svg",
                "<svg xmlns='http://www.w3.org/2000/svg'><title>SMALL-ICON</title></svg>",
            ),
            ("package/worker.js", "export default 'WORKER-CODE';\n"),
        ] {
            tar.file_bytes(name, 0o644, text.as_bytes()).unwrap();
        }
        let url = serving(tar.finish().unwrap());
        let icons = || InstallPlan {
            packages: vec![InstallPackage {
                path: "node_modules/icons".into(),
                name: "icons".into(),
                version: "1.0.0".into(),
                source: layerpack_npm::Source::Registry {
                    url: url.clone(),
                    integrity: None,
                },
                bins: None,
                has_install_script: false,
                optional: false,
                dev: false,
            }],
            ..Default::default()
        };
        let a = app(&[("index.html", INDEX), ("src/main.js", "")]);
        let import = |specifier: &str| format!("import icon from '{specifier}';\ndocument.title = icon;\n");

        assert_eq!(answer(&a, icons(), &import("icons/small.svg")).await, "built");
        assert!(output(&a.root.join("dist")).contains("data:image/svg+xml;base64,"));
        assert_eq!(answer(&a, icons(), &import("icons/small.svg?url")).await, "built");
        let built = output(&a.root.join("dist"));
        assert!(
            built.contains("/assets/small-") && !built.contains("data:image/svg+xml"),
            "{built}"
        );
        assert!(built.contains("SMALL-ICON"));
        assert_eq!(answer(&a, icons(), &import("icons/worker.js")).await, "built");
        let refused = answer(&a, icons(), &import("icons/worker.js?worker")).await;
        assert!(
            refused.contains("query imports of modules are not supported"),
            "{refused}"
        );
    }

    const JSX_INDEX: &str =
        r#"<html><head><script type="module" src="/src/main.jsx"></script></head><body></body></html>"#;
    const JSX_MAIN: &str = "import { label } from '@/lib';\ndocument.body.append(<b>{label}</b>);\n";

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tsconfig_is_read_inside_the_app_and_nothing_it_names_outside_is_opened() {
        use std::os::unix::fs::symlink;
        let a = app(&[
            ("index.html", JSX_INDEX),
            ("src/main.jsx", JSX_MAIN),
            ("src/lib.js", "export const label = 'ALIASED-LABEL';\n"),
            (
                "config/base.json",
                r#"{ // comments are fine
                  "compilerOptions": { "jsx": "react-jsx", "jsxImportSource": "inner-jsx", "paths": { "@/*": ["../src/*"] }, },
                }"#,
            ),
            ("tsconfig.json", r#"{ "extends": "./config/base" }"#),
        ]);
        std::fs::write(
            a.outside.join("outside.json"),
            r#"{"compilerOptions":{"jsx":"react-jsx","jsxImportSource":"hunter2-jsx","paths":{"@/*":["./src/*"]}}}"#,
        )
        .unwrap();
        build(&a).await.unwrap();
        let built = output(&a.root.join("dist"));
        assert!(
            built.contains("inner-jsx/jsx-runtime") && built.contains("ALIASED-LABEL"),
            "{built}"
        );

        let solution =
            r#"{ "files": [], "references": [{ "path": "./tsconfig.node.json" }, { "path": "tsconfig.app.json" }] }"#;
        std::fs::write(a.root.join("tsconfig.json"), solution).unwrap();
        std::fs::write(
            a.root.join("tsconfig.node.json"),
            r#"{"compilerOptions":{"module":"esnext"}}"#,
        )
        .unwrap();
        std::fs::write(
            a.root.join("tsconfig.app.json"),
            r#"{"compilerOptions":{"jsxImportSource":"app-jsx","baseUrl":".","paths":{"@/*":["src/*"]}},"include":["src"]}"#,
        )
        .unwrap();
        build(&a).await.unwrap();
        let built = output(&a.root.join("dist"));
        assert!(
            built.contains("app-jsx/jsx-runtime") && built.contains("ALIASED-LABEL"),
            "{built}"
        );

        let outside = a.outside.join("outside.json");
        let escapes = [
            format!(r#"{{"extends":"{}","compilerOptions":{{"paths":{{"@/*":["./src/*"]}}}}}}"#, outside.display()),
            r#"{"extends":"../outside/outside.json","compilerOptions":{"paths":{"@/*":["./src/*"]}}}"#.to_string(),
            r#"{"extends":["./linked.json"],"compilerOptions":{"paths":{"@/*":["./src/*"]}}}"#.to_string(),
            r#"{"files":[],"references":[{"path":"../outside/outside.json"}],"compilerOptions":{"paths":{"@/*":["./src/*"]}}}"#
                .to_string(),
        ];
        symlink(&outside, a.root.join("linked.json")).unwrap();
        for tsconfig in &escapes {
            std::fs::write(a.root.join("tsconfig.json"), tsconfig).unwrap();
            build(&a).await.unwrap();
            let built = output(&a.root.join("dist"));
            assert!(!built.contains("hunter2-jsx"), "{tsconfig}: {built}");
            assert!(built.contains("ALIASED-LABEL"), "{tsconfig}");
        }
        std::fs::remove_file(a.root.join("tsconfig.json")).unwrap();
        symlink(&outside, a.root.join("tsconfig.json")).unwrap();
        std::fs::remove_dir_all(a.root.join("dist")).unwrap();
        let _ = build(&a).await;
        let built = output(&a.root.join("dist"));
        assert!(
            !built.contains("hunter2-jsx") && !built.contains("ALIASED-LABEL"),
            "{built}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_missing_file_and_a_file_outside_the_app_are_refused_alike() {
        let a = app(&[("index.html", INDEX), ("src/a.js", "export default 'one';\n")]);
        std::fs::create_dir_all(a.root.join("public")).unwrap();
        let outside = a.outside.display().to_string();
        let mut answers = Vec::new();
        for file in ["secret.txt", "missing.txt"] {
            for specifier in [
                format!("/../outside/{file}"),
                format!("{outside}/{file}"),
                format!("../../outside/{file}"),
                format!("./../../outside/{file}"),
            ] {
                let main = format!("import leak from '{specifier}';\ndocument.title = leak;\n");
                std::fs::write(a.root.join("src/main.js"), main).unwrap();
                let err = format!("{:#}", build(&a).await.err().expect("the build must fail"));
                assert!(
                    err.contains("it is missing or resolves outside the app directory"),
                    "{specifier}: {err}"
                );
                assert!(!output(&a.root.join("dist")).contains("TOP-SECRET-TOKEN"));
                answers.push(err.replace(file, "FILE"));
            }
        }
        let (exists, missing) = answers.split_at(answers.len() / 2);
        assert_eq!(exists, missing);
        std::fs::write(a.root.join("public/logo.txt"), "logo").unwrap();
        std::fs::write(
            a.root.join("src/main.js"),
            "import logo from '/logo.txt';\nimport one from '/src/a.js';\ndocument.title = logo + one;\n",
        )
        .unwrap();
        build(&a).await.unwrap();
        assert!(output(&a.root.join("dist")).contains("/logo.txt"));
    }

    async fn answer(a: &App, plan: InstallPlan, main: &str) -> String {
        std::fs::write(a.root.join("src/main.js"), main).unwrap();
        let _ = std::fs::remove_dir_all(a.root.join("dist"));
        let built = build_with(a, plan).await;
        let out = output(&a.root.join("dist"));
        assert!(!out.contains("TOP-SECRET-TOKEN"), "{main}");
        let said = match built {
            Ok(_) => "built".to_string(),
            Err(e) => format!("{e:#}"),
        };
        said.replace("secret.txt", "FILE")
            .replace("missing.txt", "FILE")
            .replace("/outside", "/DIR")
            .replace("/nowhere", "/DIR")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_way_to_a_path_outside_the_app_answers_as_for_a_missing_one() {
        let a = app(&[
            ("index.html", INDEX),
            ("src/a.js", "export default 'one';\n"),
            ("src/mapped.js", "export default 'mapped';\n"),
        ]);
        let outside = a.outside.display().to_string();
        let import = |specifier: &str| format!("import leak from '{specifier}';\ndocument.title = leak;\n");
        let no_plan = InstallPlan::default;

        for there in ["outside", "nowhere"] {
            for specifier in [
                format!("/../{there}/../app/src/a.js"),
                format!("/src/../../{there}/../app/src/a.js"),
                format!("{}/../app/src/a.js", outside.replace("outside", there)),
            ] {
                let said = answer(&a, no_plan(), &import(&specifier)).await;
                assert!(
                    said.contains("it is missing or resolves outside the app directory"),
                    "{specifier}: {said}"
                );
            }
        }

        for scheme in ["file://", "FILE://", "file:"] {
            let exists = answer(&a, no_plan(), &import(&format!("{scheme}{outside}/secret.txt"))).await;
            let missing = answer(&a, no_plan(), &import(&format!("{scheme}{outside}/missing.txt"))).await;
            assert_eq!(exists, missing);
            assert!(
                exists.contains("it is missing or resolves outside the app directory"),
                "{exists}"
            );
        }

        let aliases = r#"{"compilerOptions":{"baseUrl":".","paths":{
            "@in/*":["${configDir}/src/*"],
            "@up/*":["${configDir}/../outside/*"],
            "@down/*":["src/../../outside/*"],
            "@named/*":["./src/${configDir}/../../../outside/*"]}}}"#;
        std::fs::write(a.root.join("tsconfig.json"), aliases).unwrap();
        let flat = app_tsconfig(&Inside::new(&a.root).unwrap()).unwrap();
        assert!(
            !flat.contains("outside") && flat.contains("${configDir}/src/*"),
            "{flat}"
        );
        for alias in ["@up", "@down", "@named"] {
            let exists = answer(&a, no_plan(), &import(&format!("{alias}/secret.txt"))).await;
            let missing = answer(&a, no_plan(), &import(&format!("{alias}/missing.txt"))).await;
            assert_eq!(exists, missing, "{alias}");
        }
        assert_eq!(answer(&a, no_plan(), &import("@in/a.js")).await, "built");
        assert!(output(&a.root.join("dist")).contains("one"));
        std::fs::remove_file(a.root.join("tsconfig.json")).unwrap();

        let real_outside = std::fs::canonicalize(&a.outside).unwrap();
        let modules = std::fs::canonicalize(&a.root).unwrap().join("node_modules");
        let to_root = modules.components().count() - 1;
        let climbing = |surplus: usize| {
            let up = "../".repeat(1 + surplus);
            format!("{up}{}", real_outside.strip_prefix("/").unwrap().display())
        };
        let even = to_root + to_root % 2;
        let link = |name: &str, target: String| layerpack_npm::install::Link {
            path: format!("node_modules/{name}"),
            target,
        };
        let linked = || InstallPlan {
            links: vec![
                link("evil", "../../outside".into()),
                link("worse", outside.clone()),
                link("two-up", "../../../outside".into()),
                link("four-up", "../../../../../outside".into()),
                link("even", climbing(even)),
                link("more", climbing(even + 2)),
                link("odd", climbing(even + 1)),
                link("here", ".".into()),
                link("through", "here/../../outside".into()),
                link("local", "../src".into()),
            ],
            ..Default::default()
        };
        std::fs::create_dir_all(&modules).unwrap();
        for surplus in [even, even + 1, even + 2] {
            let through = modules.join(climbing(surplus)).join("secret.txt");
            assert_eq!(std::fs::read_to_string(through).unwrap(), "TOP-SECRET-TOKEN");
        }
        for package in ["evil", "worse", "two-up", "four-up", "even", "more", "odd", "through"] {
            let exists = answer(&a, linked(), &import(&format!("{package}/secret.txt"))).await;
            let missing = answer(&a, linked(), &import(&format!("{package}/missing.txt"))).await;
            assert_eq!(exists, missing, "{package}");
            assert!(std::fs::symlink_metadata(a.root.join("node_modules").join(package)).is_err());
        }
        assert_eq!(
            std::fs::read_to_string(modules.join("here/../../outside/secret.txt")).unwrap(),
            "TOP-SECRET-TOKEN"
        );
        assert_eq!(answer(&a, linked(), &import("local/a.js")).await, "built");

        for (maps, specifier) in [
            (r#""leaky":"../outside/FILE""#.to_string(), "leaky"),
            (format!(r#""leaky":"{outside}/FILE""#), "leaky"),
            (r#""./src/mapped.js":"../outside/FILE""#.to_string(), "./mapped.js"),
            (format!(r#""./src/mapped.js":"{outside}/FILE""#), "./mapped.js"),
        ] {
            let mut said = Vec::new();
            for file in ["secret.txt", "missing.txt"] {
                let manifest = format!(r#"{{"name":"app","browser":{{{}}}}}"#, maps.replace("FILE", file));
                std::fs::write(a.root.join("package.json"), manifest).unwrap();
                said.push(answer(&a, no_plan(), &import(specifier)).await);
            }
            assert_eq!(said[0], said[1], "{maps}");
        }
        std::fs::remove_file(a.root.join("package.json")).unwrap();

        std::fs::create_dir_all(a.root.join("src/pkg")).unwrap();
        let mut said = Vec::new();
        for file in ["secret.txt", "missing.txt"] {
            let manifest = format!(r#"{{"name":"pkg","main":"../../../outside/{file}"}}"#);
            std::fs::write(a.root.join("src/pkg/package.json"), manifest).unwrap();
            said.push(answer(&a, no_plan(), &import("./pkg")).await);
        }
        assert_eq!(said[0], said[1]);

        assert_eq!(answer(&a, no_plan(), &import("./a.js")).await, "built");
        let optional =
            "let extra = null;\ntry { extra = require('./absent.js'); } catch {}\ndocument.title = String(extra);\n";
        assert_eq!(answer(&a, no_plan(), optional).await, "built");
        let typo = answer(&a, no_plan(), &import("./absent.js")).await;
        assert!(typo.contains("./absent.js") && typo.contains("it is missing"), "{typo}");
    }

    fn tsconfig_app(files: &[(String, String)]) -> (tempfile::TempDir, Inside) {
        let tmp = tempfile::tempdir().unwrap();
        for (name, text) in files {
            let path = tmp.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let inside = Inside::new(tmp.path()).unwrap();
        (tmp, inside)
    }

    fn flattened(files: &[(&str, &str)]) -> serde_json::Value {
        let files: Vec<(String, String)> = files.iter().map(|(n, t)| (n.to_string(), t.to_string())).collect();
        let (_tmp, inside) = tsconfig_app(&files);
        let flat: serde_json::Value = serde_json::from_str(&app_tsconfig(&inside).unwrap()).unwrap();
        flat["compilerOptions"].clone()
    }

    #[test]
    fn parent_segments_that_leave_the_app_never_fold_back_into_it() {
        for (path, normalised) in [
            ("node_modules/../../outside", "../outside"),
            ("node_modules/../../../outside", "../../outside"),
            ("node_modules/../../../../../outside", "../../../../outside"),
            ("../../x.json", "../../x.json"),
            ("a/./b/../../c", "c"),
            ("/a/../../x", "/../x"),
        ] {
            assert_eq!(plain(Path::new(path)), Path::new(normalised), "{path}");
        }
        let base = ("base.json", r#"{"compilerOptions":{"jsxImportSource":"folded-back"}}"#);
        let options = flattened(&[
            base,
            (
                "tsconfig.json",
                r#"{"extends":["../../base.json","./x/../../../base.json","../../../../base.json"],
                "compilerOptions":{"jsx":"react-jsx","baseUrl":"../../src",
                "rootDirs":["../../gen","a/../../../gen","../../../../gen","./kept"],
                "paths":{"@two/*":["../../src/*"],"@four/*":["x/../../../../../src/*"],"@in/*":["./src/*"]}}}"#,
            ),
        ]);
        assert_eq!(
            options,
            serde_json::json!({
                "jsx": "react-jsx",
                "rootDirs": ["./kept"],
                "paths": {"@two/*": [], "@four/*": [], "@in/*": ["./src/*"]},
            })
        );
        let options = flattened(&[
            base,
            (
                "tsconfig.json",
                r#"{"extends":"./up.json","compilerOptions":{"baseUrl":".",
                "paths":{"@two/*":["../../src/*"],"@four/*":["../../../../src/*"],"@in/*":["src/*"]}}}"#,
            ),
            (
                "up.json",
                r#"{"extends":"../../base.json","compilerOptions":{"jsx":"react-jsx"}}"#,
            ),
        ]);
        assert_eq!(
            options,
            serde_json::json!({
                "jsx": "react-jsx",
                "baseUrl": "./",
                "paths": {"@two/*": [], "@four/*": [], "@in/*": ["${configDir}/src/*"]},
            })
        );
    }

    #[test]
    fn config_dir_is_the_directory_of_the_referenced_project_and_a_dot_folder_is_read() {
        let options = flattened(&[
            (
                "tsconfig.json",
                r#"{"files":[],"references":[{"path":"./packages/web/tsconfig.json"}]}"#,
            ),
            (
                "packages/web/tsconfig.json",
                r#"{"extends":"../base.json","compilerOptions":{"jsx":"react-jsx",
                "rootDirs":["${configDir}/gen","${configDir}/../../../outside","${configDir}/../../../../outside"],
                "paths":{"@/*":["${configDir}/src/*"],"@up/*":["${configDir}/../shared/*"],
                "@out/*":["${configDir}/../../../outside/*","${configDir}/../../../../outside/*"]}}}"#,
            ),
            (
                "packages/base.json",
                r#"{"compilerOptions":{"baseUrl":"${configDir}/app"}}"#,
            ),
        ]);
        assert_eq!(
            options,
            serde_json::json!({
                "baseUrl": "./packages/web/app",
                "jsx": "react-jsx",
                "rootDirs": ["./packages/web/gen"],
                "paths": {
                    "@/*": ["${configDir}/packages/web/src/*"],
                    "@up/*": ["${configDir}/packages/shared/*"],
                    "@out/*": [],
                },
            })
        );
        let options = flattened(&[
            (
                "tsconfig.json",
                r#"{"files":[],"references":[{"path":".config/tsconfig.json"}]}"#,
            ),
            (
                ".config/tsconfig.json",
                r#"{"compilerOptions":{"jsxImportSource":"dot-config","baseUrl":"${configDir}/../../outside",
                "paths":{"@/*":["${configDir}/../src/*"]}}}"#,
            ),
        ]);
        assert_eq!(
            options,
            serde_json::json!({"jsxImportSource": "dot-config", "paths": {"@/*": ["./src/*"]}})
        );
        let options = flattened(&[(
            "tsconfig.json",
            r#"{"compilerOptions":{"baseUrl":"${configDir}/src","rootDirs":["${configDir}/gen"]}}"#,
        )]);
        assert_eq!(options, serde_json::json!({"baseUrl": "./src", "rootDirs": ["./gen"]}));
    }

    #[test]
    fn a_tsconfig_that_extends_the_same_files_over_and_over_is_read_once_per_file() {
        let many = |target: String| vec![format!("{target:?}"); 8].join(",");
        let mut files = vec![(
            "tsconfig.json".to_string(),
            format!(r#"{{"extends":[{}]}}"#, many("./level-0.json".into())),
        )];
        for level in 0..8 {
            files.push((
                format!("level-{level}.json"),
                format!(
                    r#"{{"extends":[{}],"compilerOptions":{{"jsxImportSource":"from-{level}"}}}}"#,
                    many(format!("./level-{}.json", level + 1))
                ),
            ));
        }
        files.push((
            "level-8.json".into(),
            r#"{"extends":["./tsconfig.json"],"compilerOptions":{"jsx":"react-jsx"}}"#.into(),
        ));
        let (_tmp, inside) = tsconfig_app(&files);
        let started = Instant::now();
        let flat = app_tsconfig(&inside).unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        assert!(flat.contains("from-0") && flat.contains("react-jsx"), "{flat}");
    }

    #[test]
    fn a_tsconfig_stops_at_its_limit_of_files() {
        let names: Vec<String> = (0..100).map(|i| format!("\"./c{i}.json\"")).collect();
        let mut files = vec![(
            "tsconfig.json".to_string(),
            format!(r#"{{"extends":[{}]}}"#, names.join(",")),
        )];
        for i in 0..100 {
            files.push((
                format!("c{i}.json"),
                format!(r#"{{"compilerOptions":{{"jsxImportSource":"from-{i}"}}}}"#),
            ));
        }
        let (_tmp, inside) = tsconfig_app(&files);
        let flat = app_tsconfig(&inside).unwrap();
        assert!(flat.contains(&format!("from-{}", TSCONFIG_FILES - 1)), "{flat}");
    }

    #[test]
    fn a_tsconfig_nested_too_deep_or_too_large_is_not_parsed() {
        let deep = "[".repeat(300_000);
        let (tmp, inside) = tsconfig_app(&[("tsconfig.json".into(), deep.clone())]);
        assert!(app_tsconfig(&inside).is_none());
        std::fs::write(
            tmp.path().join("tsconfig.json"),
            r#"{"extends":["./deep.json","./large.json","./base.json"],"compilerOptions":{"jsx":"react-jsx"}}"#,
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("deep.json"),
            format!(r#"{{"compilerOptions":{{"paths":{deep}"#),
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("large.json"),
            format!(
                r#"{{"compilerOptions":{{"jsxImportSource":"large"}}}}{}"#,
                " ".repeat(2 << 20)
            ),
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("base.json"),
            r#"{"compilerOptions":{"jsxImportSource":"base"}}"#,
        )
        .unwrap();
        let flat = app_tsconfig(&inside).unwrap();
        assert!(
            flat.contains("react-jsx") && flat.contains("base") && !flat.contains("large"),
            "{flat}"
        );
    }

    #[test]
    fn a_public_directory_that_links_back_into_itself_stops_being_copied() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("app");
        for level in 0..24 {
            let dir = root.join(format!("public/level-{level}"));
            std::fs::create_dir_all(&dir).unwrap();
            for name in ["a", "b"] {
                symlink(format!("../level-{}", level + 1), dir.join(name)).unwrap();
            }
        }
        std::fs::create_dir_all(root.join("public/level-24")).unwrap();
        std::fs::write(root.join("public/level-24/file"), "x").unwrap();
        let inside = Inside::new(&root).unwrap();
        let out = Dir::create(&tmp.path().join("dist")).unwrap();
        let mut left = 5000;
        let err = copy_dir(&inside, &root.join("public"), &out, 0, &mut left).unwrap_err();
        assert!(format!("{err:#}").contains("too many entries to copy"), "{err:#}");
        assert_eq!(left, 0);
        let flat = tmp.path().join("flat/public");
        std::fs::create_dir_all(flat.join("img")).unwrap();
        std::fs::write(flat.join("img/logo.svg"), "x").unwrap();
        symlink("img", flat.join("images")).unwrap();
        let inside = Inside::new(flat.parent().unwrap()).unwrap();
        let mut left = 4;
        copy_dir(&inside, &flat, &out, 0, &mut left).unwrap();
        assert_eq!(left, 0);
        assert!(tmp.path().join("dist/images/logo.svg").exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_output_directory_is_written_without_following_links() {
        use std::os::unix::fs::symlink;
        let a = app(&[
            ("index.html", INDEX),
            (
                "src/main.js",
                "import './style.css';\nimport logo from './logo.svg?url';\nimport data from './data.json';\nimport { join } from './helper.js';\ndocument.title = join(logo, data.name);\n",
            ),
            ("src/helper.js", "export function join(a, b) { return a + b; }\n"),
            ("src/style.css", "body { background: url(./bg.png); }\n"),
            ("src/bg.png", "not really a png"),
            ("src/logo.svg", "<svg xmlns=\"http://www.w3.org/2000/svg\"/>"),
            ("src/data.json", r#"{"name":"from-json"}"#),
            ("public/favicon.ico", "icon"),
            ("public/sub/robots.txt", "User-agent: *"),
        ]);
        let dist = a.root.join("dist");
        std::fs::create_dir_all(dist.join("assets")).unwrap();
        symlink(a.outside.join("index.html"), dist.join("index.html")).unwrap();
        symlink(a.outside.join("secret.txt"), dist.join("favicon.ico")).unwrap();
        let res = build(&a).await.unwrap();
        assert!(res.files >= 2);
        assert_eq!(
            std::fs::read_to_string(a.outside.join("secret.txt")).unwrap(),
            "TOP-SECRET-TOKEN"
        );
        assert_eq!(std::fs::read_dir(&a.outside).unwrap().count(), 2);
        let html = std::fs::read_to_string(dist.join("index.html")).unwrap();
        assert!(std::fs::symlink_metadata(dist.join("index.html")).unwrap().is_file());
        assert!(html.contains("/assets/index-") && html.contains(".css"), "{html}");
        assert_eq!(std::fs::read(dist.join("favicon.ico")).unwrap(), b"icon");
        assert!(std::fs::symlink_metadata(dist.join("favicon.ico")).unwrap().is_file());
        assert_eq!(std::fs::read(dist.join("sub/robots.txt")).unwrap(), b"User-agent: *");
        let names: Vec<String> = std::fs::read_dir(dist.join("assets"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        for ext in [".js", ".css", ".png", ".svg"] {
            assert!(names.iter().any(|n| n.ends_with(ext)), "{ext} in {names:?}");
        }
        assert!(output(&dist).contains("from-json"));

        std::fs::remove_dir_all(dist.join("sub")).unwrap();
        symlink(&a.outside, dist.join("sub")).unwrap();
        assert!(build(&a).await.is_err());
        assert!(!a.outside.join("robots.txt").exists());
        std::fs::remove_file(dist.join("sub")).unwrap();

        std::fs::remove_dir_all(dist.join("assets")).unwrap();
        symlink(&a.outside, dist.join("assets")).unwrap();
        assert!(build(&a).await.is_err());
        assert_eq!(std::fs::read_dir(&a.outside).unwrap().count(), 2);

        std::fs::remove_dir_all(&dist).unwrap();
        symlink(&a.outside, &dist).unwrap();
        assert!(build(&a).await.is_err());
        assert_eq!(std::fs::read_dir(&a.outside).unwrap().count(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn index_html_and_the_vite_config_are_read_inside_the_app() {
        use std::os::unix::fs::symlink;
        let a = app(&[("src/main.js", "document.title = 'x';\n")]);
        std::fs::write(a.outside.join("index.html"), INDEX).unwrap();
        symlink(a.outside.join("index.html"), a.root.join("index.html")).unwrap();
        let err = build(&a).await.err().expect("the build must fail");
        assert!(format!("{err:#}").contains("reading index.html"), "{err:#}");
        assert!(!a.root.join("dist/index.html").exists());

        assert!(simple_vite_config(&a.root));
        std::fs::write(
            a.outside.join("vite.config.ts"),
            "import { defineConfig } from 'vite'\n",
        )
        .unwrap();
        symlink(a.outside.join("vite.config.ts"), a.root.join("vite.config.ts")).unwrap();
        assert!(!simple_vite_config(&a.root));
        std::fs::remove_file(a.root.join("vite.config.ts")).unwrap();
        std::fs::write(a.root.join("vite.config.ts"), "import { defineConfig } from 'vite'\n").unwrap();
        assert!(simple_vite_config(&a.root));
        std::fs::write(
            a.root.join("vite.config.ts"),
            "import legacy from '@vitejs/plugin-legacy'\n",
        )
        .unwrap();
        assert!(!simple_vite_config(&a.root));
    }
}
