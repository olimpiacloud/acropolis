use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default)]
pub struct Env {
    pub vars: BTreeMap<String, String>,
}

pub const OPERATOR_KEYS: &[&str] = &[
    "CACHE_KEY",
    "CACHE_MAX",
    "NO_CACHE",
    "CACHE_SRC",
    "STEP_TIMEOUT",
    "BUILD_TIMEOUT",
    "TAG_TTL",
    "ALLOW_PRIVATE_REGISTRY",
    "PREWARM",
    "NFT_CACHE",
    "NFT_PREWARM_WORKER",
    "SOURCE_DATE_EPOCH",
];

/// Layerpack was called Acropolis until 0.4.0: `ACROPOLIS_X` still works as `LAYERPACK_X` when the latter is not set.
pub const FORMER_PREFIX: &str = "ACROPOLIS_";

pub fn current_key(key: &str) -> Option<String> {
    key.strip_prefix(FORMER_PREFIX).map(|rest| format!("LAYERPACK_{rest}"))
}

pub fn operator_key(key: &str) -> bool {
    ["LAYERPACK_", "RAILPACK_"]
        .iter()
        .any(|p| key.strip_prefix(p).is_some_and(|rest| OPERATOR_KEYS.contains(&rest)))
}

impl Env {
    pub fn with_current_names(mut self) -> Self {
        let former: Vec<_> = self
            .vars
            .keys()
            .filter_map(|k| Some((k.clone(), current_key(k)?)))
            .collect();
        for (old, new) in former {
            if let Some(v) = self.vars.remove(&old) {
                self.vars.entry(new).or_insert(v);
            }
        }
        self
    }

    pub fn with_operator(mut self, process: impl IntoIterator<Item = (String, String)>) -> Self {
        self.vars.retain(|k, _| !operator_key(k));
        for (k, v) in process {
            if k.starts_with("LAYERPACK_") && operator_key(&k) {
                self.vars.insert(k, v);
            } else if k == "SOURCE_DATE_EPOCH" {
                self.vars.entry("LAYERPACK_SOURCE_DATE_EPOCH".into()).or_insert(v);
            }
        }
        self
    }

    pub fn config(&self, name: &str) -> Option<(String, String)> {
        for key in [format!("LAYERPACK_{name}"), format!("RAILPACK_{name}")] {
            if let Some(v) = self.vars.get(&key).filter(|v| !v.trim().is_empty()) {
                return Some((v.trim().to_string(), key));
            }
        }
        None
    }

    pub fn flag(&self, name: &str) -> bool {
        self.config(name)
            .map(|(v, _)| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct VersionSpec {
    pub spec: String,
    pub source: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PackageManager {
    Npm,
    Pnpm,
    Yarn1,
    YarnBerry,
    Bun,
}

impl PackageManager {
    pub fn name(self) -> &'static str {
        match self {
            PackageManager::Npm => "npm",
            PackageManager::Pnpm => "pnpm",
            PackageManager::Yarn1 => "yarn",
            PackageManager::YarnBerry => "yarn",
            PackageManager::Bun => "bun",
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Framework {
    None,
    Next,
    Vite,
    TanstackStart,
    Astro,
    Remix,
    ReactRouter,
    Nuxt,
    SvelteKit,
    Cra,
    Angular,
}

#[derive(Clone, Debug)]
pub struct NodeApp {
    pub dir: PathBuf,
    pub package_json: Value,
    pub pm: PackageManager,
    pub pm_version: Option<String>,
    pub lockfile: Option<String>,
    pub node: VersionSpec,
    pub scripts: BTreeMap<String, String>,
    pub framework: Framework,
    pub has_workspaces: bool,
    pub root: PathBuf,
    pub member: Option<String>,
}

impl NodeApp {
    pub fn script(&self, name: &str) -> Option<&str> {
        self.scripts
            .get(name)
            .map(|s| s.as_str())
            .filter(|s| !s.trim().is_empty())
    }

    pub fn has_dep(&self, name: &str) -> bool {
        ["dependencies", "devDependencies", "optionalDependencies"]
            .iter()
            .any(|k| self.package_json.get(k).and_then(|d| d.get(name)).is_some())
    }

    pub fn has_prod_dep(&self, name: &str) -> bool {
        self.package_json
            .get("dependencies")
            .and_then(|d| d.get(name))
            .is_some()
    }

    pub fn main(&self) -> Option<String> {
        self.package_json
            .get("main")
            .and_then(|m| m.as_str())
            .map(|s| s.to_string())
    }
}

#[derive(Clone, Debug)]
pub struct GoApp {
    pub dir: PathBuf,
    pub module: String,
    pub go: VersionSpec,
    pub package: String,
    pub cgo: bool,
    pub has_sum: bool,
}

#[derive(Clone, Debug)]
pub enum App {
    Node(NodeApp),
    Go(GoApp),
    Rust(crate::providers::rust::RustApp),
}

impl App {
    pub fn provider(&self) -> &'static str {
        match self {
            App::Node(_) => "node",
            App::Go(_) => "go",
            App::Rust(_) => "rust",
        }
    }
}

/// Reads `dir/rel` only if it resolves to a regular file inside `dir`: a repo symlink to
/// /proc/self/environ or a host secret must not end up in the plan or in the image.
pub fn read_app_file(dir: &Path, rel: &str) -> Option<String> {
    app_text(dir, rel).ok()
}

pub const MAX_APP_FILE: u64 = 32 << 20;

pub fn app_bytes(dir: impl AsRef<Path>, rel: impl AsRef<Path>) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let file = layerpack_store::nofollow::Root::open(dir.as_ref())?.open_file(rel.as_ref())?;
    let mut out = Vec::new();
    let fits = file.metadata()?.len() <= MAX_APP_FILE;
    if fits {
        file.take(MAX_APP_FILE + 1).read_to_end(&mut out)?;
    }
    if !fits || out.len() as u64 > MAX_APP_FILE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{} is larger than the {} MiB limit for files of the app",
                rel.as_ref().display(),
                MAX_APP_FILE >> 20
            ),
        ));
    }
    Ok(out)
}

pub fn app_text(dir: impl AsRef<Path>, rel: impl AsRef<Path>) -> std::io::Result<String> {
    String::from_utf8(app_bytes(dir, rel)?).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn read_trim(dir: &Path, rel: &str) -> Option<String> {
    read_app_file(dir, rel)
        .map(|s| s.lines().next().unwrap_or("").trim().to_string())
        .filter(|s| !s.is_empty())
}

fn mise_locked(dir: &Path, tool: &str) -> Option<String> {
    let text = read_app_file(dir, "mise.lock")?;
    let header = format!("[[tools.{tool}]]");
    let mut in_tool = false;
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            in_tool = l == header;
            continue;
        }
        if in_tool
            && let Some(v) = l.strip_prefix("version")
            && let Some(v) = v.trim_start().strip_prefix('=')
        {
            return Some(v.trim().trim_matches('"').to_string());
        }
    }
    None
}

pub fn tool_version(dir: &Path, tool: &str) -> Option<VersionSpec> {
    for file in ["mise.toml", ".mise.toml", "mise/config.toml", ".config/mise.toml"] {
        if let Some(text) = read_app_file(dir, file) {
            let mut in_tools = false;
            for line in text.lines() {
                let l = line.trim();
                if l.starts_with('[') {
                    in_tools = l == "[tools]";
                    continue;
                }
                if !in_tools {
                    continue;
                }
                if let Some((k, v)) = l.split_once('=') {
                    let k = k.trim().trim_matches('"');
                    if k == tool {
                        let v = v.trim();
                        let v = if v.starts_with('{') {
                            v.split("version")
                                .nth(1)
                                .and_then(|r| r.split('"').nth(1))
                                .unwrap_or("")
                                .to_string()
                        } else if v.starts_with('[') {
                            v.split('"').nth(1).unwrap_or("").to_string()
                        } else {
                            v.trim_matches('"').trim_matches('\'').to_string()
                        };
                        if v == "latest"
                            && let Some(locked) = mise_locked(dir, tool)
                        {
                            return Some(VersionSpec {
                                spec: locked,
                                source: "mise.lock".into(),
                            });
                        }
                        if !v.is_empty() {
                            return Some(VersionSpec {
                                spec: v,
                                source: file.to_string(),
                            });
                        }
                    }
                }
            }
        }
    }
    if let Some(text) = read_app_file(dir, ".tool-versions") {
        let names: Vec<&str> = match tool {
            "node" => vec!["node", "nodejs"],
            "go" => vec!["go", "golang"],
            other => vec![other],
        };
        for line in text.lines() {
            let mut it = line.split_whitespace();
            if let (Some(k), Some(v)) = (it.next(), it.next())
                && names.contains(&k)
            {
                return Some(VersionSpec {
                    spec: v.to_string(),
                    source: ".tool-versions".into(),
                });
            }
        }
    }
    None
}

/// Railpack precedence: Go and Rust win over Node when both are present; a forced provider picks among them.
pub fn detect(dir: &Path, env: &Env) -> Result<App> {
    let forced = env.config("PROVIDER").map(|(p, _)| p);
    let forced = forced.as_deref().filter(|f| matches!(*f, "node" | "go" | "rust"));
    let pick = |provider: &str, found: bool| forced.map_or(found, |f| f == provider);
    if pick(
        "go",
        dir.join("go.mod").exists() || dir.join("go.work").exists() || dir.join("main.go").exists(),
    ) {
        return Ok(App::Go(detect_go(dir, env)?));
    }
    if pick("rust", dir.join("Cargo.toml").exists()) {
        return Ok(App::Rust(crate::providers::rust::detect(dir, env)?));
    }
    if pick("node", has_package_json(dir)) {
        return Ok(App::Node(detect_node(dir, env)?));
    }
    bail!(
        "could not detect how to build {}: no file of a supported language, such as package.json, go.mod or requirements.txt",
        dir.display()
    )
}

pub fn has_package_json(dir: &Path) -> bool {
    dir.join("package.json").exists() || dir.join("package.json5").exists() || dir.join("package.yaml").exists()
}

pub(crate) fn from_json5<T: serde::de::DeserializeOwned>(text: &str) -> Result<T> {
    use layerpack_store::nofollow::{MAX_NESTING, nesting_within};
    if !nesting_within(text, MAX_NESTING) {
        bail!("it nests arrays and objects more than {MAX_NESTING} levels deep");
    }
    Ok(json5::from_str(text)?)
}

pub fn read_package_json(dir: &Path) -> Result<Value> {
    let file = ["package.json", "package.json5"]
        .into_iter()
        .find(|f| dir.join(f).exists())
        .unwrap_or("package.yaml");
    // Parser errors quote the input, so the file must be the app's own (not a symlink to /proc/self/environ).
    let text = read_app_file(dir, file).with_context(|| {
        format!(
            "{file} in {} is missing or resolves outside the app directory",
            dir.display()
        )
    })?;
    if file == "package.yaml" {
        return serde_norway::from_str(&text).context("parsing package.yaml");
    }
    match serde_json::from_str(&text) {
        Ok(v) => Ok(v),
        Err(_) => from_json5(&text).with_context(|| format!("parsing {file}")),
    }
}

pub fn workspace_members(root: &Path, pj: &Value) -> Vec<String> {
    let mut globs: Vec<String> = Vec::new();
    if let Some(text) = read_app_file(root, "pnpm-workspace.yaml") {
        let mut in_packages = false;
        for line in text.lines() {
            if !line.starts_with(' ') && !line.starts_with('-') {
                in_packages = line.trim_end() == "packages:";
                continue;
            }
            if in_packages && let Some(g) = line.trim().strip_prefix('-') {
                globs.push(g.trim().trim_matches(['"', '\'']).to_string());
            }
        }
    }
    let ws = pj.get("workspaces");
    let arr = ws
        .and_then(|w| w.as_array())
        .or_else(|| ws.and_then(|w| w.get("packages")).and_then(|p| p.as_array()));
    for g in arr.into_iter().flatten().filter_map(|g| g.as_str()) {
        globs.push(g.to_string());
    }
    let real_root = std::fs::canonicalize(root).ok();
    let inside =
        |p: &Path| std::fs::canonicalize(p).is_ok_and(|r| real_root.as_ref().is_some_and(|root| r.starts_with(root)));
    let mut out = Vec::new();
    for g in globs {
        let g = g.trim_start_matches("./").trim_end_matches('/');
        if g.starts_with('!') {
            continue;
        }
        if let Some(parent) = g.strip_suffix("/*").or_else(|| g.strip_suffix("/**")) {
            if !inside(&root.join(parent)) {
                continue;
            }
            let Ok(rd) = std::fs::read_dir(root.join(parent)) else {
                continue;
            };
            for e in rd.flatten() {
                if e.path().join("package.json").exists() && inside(&e.path()) {
                    out.push(format!("{parent}/{}", e.file_name().to_string_lossy()));
                }
            }
        } else if root.join(g).join("package.json").exists() && inside(&root.join(g)) {
            out.push(g.to_string());
        }
    }
    out.sort();
    out.dedup();
    out
}

const LOCKFILES: &[(&str, PackageManager)] = &[
    ("package-lock.json", PackageManager::Npm),
    ("pnpm-lock.yaml", PackageManager::Pnpm),
    ("bun.lock", PackageManager::Bun),
    ("bun.lockb", PackageManager::Bun),
    ("yarn.lock", PackageManager::Yarn1),
];

pub fn workspace_root(dir: &Path) -> Option<(PathBuf, String)> {
    let dir = std::fs::canonicalize(dir).ok()?;
    if LOCKFILES.iter().any(|(f, _)| dir.join(f).exists()) {
        return None;
    }
    let mut cur = dir.parent();
    for _ in 0..6 {
        let root = cur?;
        if has_package_json(root) || root.join("pnpm-workspace.yaml").exists() {
            let pj = read_package_json(root).unwrap_or(Value::Null);
            let rel = dir.strip_prefix(root).ok()?.to_string_lossy().into_owned();
            if workspace_members(root, &pj).contains(&rel) {
                return Some((root.to_path_buf(), rel));
            }
        }
        cur = root.parent();
    }
    None
}

pub fn detect_node(dir: &Path, env: &Env) -> Result<NodeApp> {
    let member = workspace_root(dir);
    let root = member
        .as_ref()
        .map(|(r, _)| r.clone())
        .unwrap_or_else(|| dir.to_path_buf());
    let root_pj = if member.is_some() {
        read_package_json(&root)?
    } else {
        Value::Null
    };
    let pj = read_package_json(dir)?;
    let scripts: BTreeMap<String, String> = pj
        .get("scripts")
        .and_then(|s| s.as_object())
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let dev_engine = pj
        .get("devEngines")
        .and_then(|d| d.get("packageManager"))
        .and_then(|p| {
            let first = if let Some(a) = p.as_array() { a.first()? } else { p };
            let name = first.get("name")?.as_str()?;
            let version = first.get("version").and_then(|v| v.as_str()).unwrap_or("");
            Some(if version.is_empty() {
                name.to_string()
            } else {
                format!("{name}@{version}")
            })
        });
    let root_dev_engine = root_pj
        .get("devEngines")
        .and_then(|d| d.get("packageManager"))
        .and_then(|p| {
            let first = if let Some(a) = p.as_array() { a.first()? } else { p };
            let name = first.get("name")?.as_str()?;
            let version = first.get("version").and_then(|v| v.as_str()).unwrap_or("");
            Some(if version.is_empty() {
                name.to_string()
            } else {
                format!("{name}@{version}")
            })
        });
    let pm_field = root_pj
        .get("packageManager")
        .and_then(|p| p.as_str())
        .map(|s| s.to_string())
        .or(root_dev_engine)
        .or_else(|| pj.get("packageManager").and_then(|p| p.as_str()).map(|s| s.to_string()))
        .or(dev_engine);
    let (mut pm, mut lockfile) = (PackageManager::Npm, None);
    for (file, m) in LOCKFILES {
        if root.join(file).exists() {
            pm = *m;
            lockfile = Some(file.to_string());
            break;
        }
    }
    if lockfile.is_none() && pm_field.is_none() {
        let eng = |k: &str| {
            pj.get("engines")
                .and_then(|e| e.get(k))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        };
        if eng("pnpm").is_some()
            || dir.join("pnpm-workspace.yaml").exists()
            || dir.join("package.json5").exists()
            || dir.join("package.yaml").exists()
        {
            pm = PackageManager::Pnpm;
        } else if eng("bun").is_some() {
            pm = PackageManager::Bun;
        }
    }
    let mut pm_version = None;
    if let Some(f) = &pm_field {
        let (name, ver) = f.split_once('@').unwrap_or((f.as_str(), ""));
        let ver = ver.split('+').next().unwrap_or("").to_string();
        pm = match name {
            "pnpm" => PackageManager::Pnpm,
            "yarn" => {
                if ver.starts_with('1') || ver.is_empty() {
                    PackageManager::Yarn1
                } else {
                    PackageManager::YarnBerry
                }
            }
            "bun" => PackageManager::Bun,
            _ => PackageManager::Npm,
        };
        if !ver.is_empty() {
            // The version reaches toolchain cache paths and download URLs (yarn berry).
            if !ver
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-^~<>=*| ".contains(c))
            {
                bail!("invalid packageManager version {ver:?} in package.json");
            }
            pm_version = Some(ver);
        }
    }
    if pm == PackageManager::Yarn1
        && pm_field.is_none()
        && let Ok(text) = crate::detect::app_text(&root, "yarn.lock")
        && text.contains("__metadata:")
    {
        pm = PackageManager::YarnBerry;
    }
    let mut node = node_version(dir, &pj, env);
    if member.is_some() && node.source == "default" {
        node = node_version(&root, &root_pj, env);
    }
    let framework = detect_framework(&pj, &scripts);
    let has_workspaces =
        member.is_none() && (pj.get("workspaces").is_some() || dir.join("pnpm-workspace.yaml").exists());
    Ok(NodeApp {
        dir: dir.to_path_buf(),
        package_json: pj,
        pm,
        pm_version,
        lockfile,
        node,
        scripts,
        framework,
        has_workspaces,
        root,
        member: member.map(|(_, rel)| rel),
    })
}

fn node_version(dir: &Path, pj: &Value, env: &Env) -> VersionSpec {
    if let Some(v) = tool_version(dir, "node") {
        return v;
    }
    for f in [".nvmrc", ".node-version"] {
        if let Some(v) = read_trim(dir, f) {
            return VersionSpec {
                spec: v.trim_start_matches('v').to_string(),
                source: f.into(),
            };
        }
    }
    if let Some((v, k)) = env.config("NODE_VERSION") {
        return VersionSpec { spec: v, source: k };
    }
    if let Some(rt) = pj.get("devEngines").and_then(|d| d.get("runtime")) {
        let items: Vec<&Value> = if let Some(a) = rt.as_array() {
            a.iter().collect()
        } else {
            vec![rt]
        };
        for it in items {
            if it.get("name").and_then(|n| n.as_str()) == Some("node")
                && let Some(v) = it.get("version").and_then(|v| v.as_str())
            {
                return VersionSpec {
                    spec: v.to_string(),
                    source: "package.json devEngines.runtime".into(),
                };
            }
        }
    }
    if let Some(e) = pj.get("engines").and_then(|e| e.get("node")).and_then(|v| v.as_str())
        && !e.trim().is_empty()
    {
        return VersionSpec {
            spec: e.trim().to_string(),
            source: "package.json engines.node".into(),
        };
    }
    VersionSpec {
        spec: "lts".into(),
        source: "default".into(),
    }
}

fn detect_framework(pj: &Value, scripts: &BTreeMap<String, String>) -> Framework {
    let has = |name: &str| {
        ["dependencies", "devDependencies"]
            .iter()
            .any(|k| pj.get(k).and_then(|d| d.get(name)).is_some())
    };
    let prod = |name: &str| pj.get("dependencies").and_then(|d| d.get(name)).is_some();
    let build = scripts.get("build").map(|s| s.as_str()).unwrap_or("");
    if has("next") && (build.contains("next") || build.is_empty()) {
        return Framework::Next;
    }
    if prod("@tanstack/react-start") || prod("@tanstack/solid-start") {
        return Framework::TanstackStart;
    }
    if has("nuxt") {
        return Framework::Nuxt;
    }
    if has("@sveltejs/kit") {
        return Framework::SvelteKit;
    }
    if has("astro") {
        return Framework::Astro;
    }
    if has("@remix-run/react") || has("@remix-run/dev") {
        return Framework::Remix;
    }
    if has("@react-router/dev") {
        return Framework::ReactRouter;
    }
    if has("@angular/core") {
        return Framework::Angular;
    }
    if has("react-scripts") {
        return Framework::Cra;
    }
    if has("vite") {
        return Framework::Vite;
    }
    Framework::None
}

pub fn detect_go(dir: &Path, env: &Env) -> Result<GoApp> {
    let gomod = if dir.join("go.mod").exists() {
        Some(layerpack_gomod::read_go_mod(dir)?)
    } else {
        None
    };
    let go = if let Some((v, k)) = env.config("GO_VERSION") {
        VersionSpec { spec: v, source: k }
    } else if let Some(v) = tool_version(dir, "go") {
        v
    } else if let Some(t) = gomod.as_ref().and_then(|m| m.toolchain.clone()) {
        VersionSpec {
            spec: t,
            source: "go.mod toolchain".into(),
        }
    } else if let Some(g) = gomod.as_ref().and_then(|m| m.go.clone()) {
        VersionSpec {
            spec: g,
            source: "go.mod go".into(),
        }
    } else if let Some(g) = crate::detect::app_text(dir, "go.work").ok().and_then(|t| {
        t.lines()
            .find_map(|l| l.trim().strip_prefix("go ").map(|v| v.trim().to_string()))
    }) {
        VersionSpec {
            spec: g,
            source: "go.work".into(),
        }
    } else {
        VersionSpec {
            spec: layerpack_toolchain::go::DEFAULT_GO.into(),
            source: "default".into(),
        }
    };
    let package = if let Some((m, k)) = env.config("GO_WORKSPACE_MODULE") {
        if m.starts_with('/') || m.split('/').any(|part| part == "..") {
            bail!("{k} {m:?} must be a relative path inside the app directory");
        }
        format!("./{}", m.trim_start_matches("./"))
    } else if let Some((p, _)) = env.config("GO_BIN") {
        format!("./cmd/{p}")
    } else if gomod.is_none() && !dir.join("go.work").exists() && dir.join("main.go").exists() {
        "main.go".to_string()
    } else if has_main_package(dir) {
        ".".to_string()
    } else if let Some(cmd) = first_main_dir(&dir.join("cmd")) {
        format!("./cmd/{cmd}")
    } else if let Some(m) = workspace_main(dir).or_else(|| only_main_dir(dir)) {
        format!("./{m}")
    } else {
        ".".to_string()
    };
    let cgo = env.vars.get("CGO_ENABLED").map(|v| v == "1").unwrap_or(false);
    Ok(GoApp {
        dir: dir.to_path_buf(),
        module: gomod.map(|m| m.module).unwrap_or_default(),
        go,
        package,
        cgo,
        has_sum: dir.join("go.sum").exists(),
    })
}

fn workspace_main(dir: &Path) -> Option<String> {
    let text = crate::detect::app_text(dir, "go.work").ok()?;
    let mut uses = Vec::new();
    let mut in_block = false;
    for line in text.lines() {
        let l = line.split("//").next().unwrap_or("").trim();
        if l.starts_with("use (") {
            in_block = true;
            continue;
        }
        if in_block {
            if l == ")" {
                in_block = false;
                continue;
            }
            if !l.is_empty() {
                uses.push(l.trim_start_matches("./").to_string());
            }
        } else if let Some(u) = l.strip_prefix("use ") {
            uses.push(u.trim().trim_start_matches("./").to_string());
        }
    }
    uses.into_iter().find(|u| {
        std::fs::read_dir(dir.join(u))
            .map(|rd| {
                rd.flatten().any(|e| {
                    e.file_name().to_string_lossy().ends_with(".go")
                        && app_text(dir, Path::new(u).join(e.file_name()))
                            .map(|t| t.contains("package main"))
                            .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    })
}

/// Whether `go build` makes a binary of this directory: library packages, tests and helper scripts behind a
/// `//go:build ignore` do not count.
fn has_main_package(dir: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    rd.flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.ends_with(".go") && !name.ends_with("_test.go")
        })
        .filter_map(|e| read_app_file(dir, &e.file_name().to_string_lossy()))
        .any(|text| is_main_file(&text))
}

fn is_main_file(text: &str) -> bool {
    let mut rest = text.trim_start_matches('\u{feff}').trim_start();
    let mut constraint = None;
    loop {
        if let Some(comment) = rest.strip_prefix("//") {
            let (line, tail) = comment.split_once('\n').unwrap_or((comment, ""));
            if let Some(expr) = line.strip_prefix("go:build ") {
                constraint = Some(expr);
            }
            rest = tail.trim_start();
        } else if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment.split_once("*/").map_or("", |(_, tail)| tail).trim_start();
        } else {
            break;
        }
    }
    let main = rest
        .strip_prefix("package")
        .and_then(|r| r.split_whitespace().next())
        .is_some_and(|name| name.split([';', '/']).next() == Some("main"));
    main && constraint.is_none_or(go_constraint)
}

fn go_constraint(expr: &str) -> bool {
    fn any<'a>(t: &mut std::iter::Peekable<impl Iterator<Item = &'a str>>) -> bool {
        let mut value = all(t);
        while t.next_if_eq(&"||").is_some() {
            value |= all(t);
        }
        value
    }
    fn all<'a>(t: &mut std::iter::Peekable<impl Iterator<Item = &'a str>>) -> bool {
        let mut value = one(t);
        while t.next_if_eq(&"&&").is_some() {
            value &= one(t);
        }
        value
    }
    fn one<'a>(t: &mut std::iter::Peekable<impl Iterator<Item = &'a str>>) -> bool {
        let mut negate = false;
        while t.next_if_eq(&"!").is_some() {
            negate = !negate;
        }
        let value = match t.next() {
            Some("linux" | "unix" | "amd64" | "arm64" | "cgo" | "gc") => true,
            Some(tag) => tag.starts_with("go1."),
            None => false,
        };
        value != negate
    }
    // Parentheses are rare here: an expression with them builds unless it names `ignore` or `tools`.
    if expr.contains('(') {
        return !expr
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|t| t == "ignore" || t == "tools");
    }
    let spaced = expr.replace("&&", " && ").replace("||", " || ").replace('!', " ! ");
    any(&mut spaced.split_whitespace().peekable())
}

/// The program of a module that has it in a folder of its own, when there is no doubt which one.
fn only_main_dir(dir: &Path) -> Option<String> {
    let mut found = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().is_dir() && has_main_package(&e.path()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with(['.', '_']) && !["vendor", "testdata", "examples", "tools"].contains(&n.as_str()));
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

fn first_main_dir(dir: &Path) -> Option<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names.into_iter().find(|n| has_main_package(&dir.join(n)))
}

#[cfg(test)]
pub fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("layerpack-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_files_are_regular_files_of_the_app_below_the_size_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("app");
        std::fs::create_dir_all(app.join("sub")).unwrap();
        std::fs::write(app.join("sub/ok.txt"), "inside").unwrap();
        std::fs::write(tmp.path().join("secret"), "outside").unwrap();
        assert_eq!(app_text(&app, "sub/ok.txt").unwrap(), "inside");
        assert_eq!(app_text(&app, app.join("sub/ok.txt")).unwrap(), "inside");
        std::os::unix::fs::symlink("sub/ok.txt", app.join("alias")).unwrap();
        assert_eq!(app_text(&app, "alias").unwrap(), "inside");
        std::os::unix::fs::symlink(tmp.path().join("secret"), app.join("link")).unwrap();
        assert!(app_text(&app, "link").is_err());
        assert!(app_text(&app, "../secret").is_err());
        assert!(app_text(&app, tmp.path().join("secret")).is_err());
        std::os::unix::fs::symlink("/dev/zero", app.join("zero")).unwrap();
        assert!(app_bytes(&app, "zero").is_err());
        let pipe = std::ffi::CString::new(app.join("pipe").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        assert!(app_bytes(&app, "pipe").is_err());
        assert!(app_bytes(&app, "sub").is_err());
        let big = std::fs::File::create(app.join("big")).unwrap();
        big.set_len(MAX_APP_FILE + 1).unwrap();
        let err = app_bytes(&app, "big").unwrap_err();
        assert!(err.to_string().contains("limit for files of the app"), "{err}");
        big.set_len(MAX_APP_FILE).unwrap();
        assert_eq!(app_bytes(&app, "big").unwrap().len() as u64, MAX_APP_FILE);
    }

    #[test]
    fn an_ignore_file_that_is_refused_stops_the_build_and_a_missing_one_has_no_rules() {
        use crate::ignore::Ignore;
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        let ignore = app.join(".dockerignore");
        let rules = || Ignore::load(&app, &["extra".to_string()]);
        assert!(!rules().unwrap().excluded(".env") && rules().unwrap().excluded("extra"));
        std::fs::write(&ignore, ".env\n").unwrap();
        assert!(rules().unwrap().excluded(".env"));
        std::fs::write(&ignore, b"# caf\xe9\n.env\n").unwrap();
        assert!(rules().unwrap().excluded(".env"));
        let refused = |what: &str| {
            let err = rules().expect_err(what);
            let said = format!("{err:#}");
            assert!(said.contains(".dockerignore cannot be read"), "{what}: {said}");
            assert_eq!(
                crate::errors::classify(&err),
                crate::errors::ErrorClass::Config,
                "{what}: {said}"
            );
            said
        };
        std::fs::File::options()
            .write(true)
            .open(&ignore)
            .unwrap()
            .set_len(MAX_APP_FILE + 1)
            .unwrap();
        assert!(refused("larger than the limit").contains("limit for files of the app"));
        std::fs::remove_file(&ignore).unwrap();
        std::fs::write(tmp.path().join("patterns"), ".env\n").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("patterns"), &ignore).unwrap();
        refused("a link out of the app");
        std::fs::remove_file(&ignore).unwrap();
        std::fs::create_dir(&ignore).unwrap();
        refused("a folder");
        std::fs::remove_dir(&ignore).unwrap();
        std::os::unix::fs::symlink(&ignore, &ignore).unwrap();
        assert!(rules().is_err(), "a link to itself");
        std::fs::remove_file(&ignore).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("gone"), &ignore).unwrap();
        assert!(!rules().unwrap().excluded(".env"));
        std::fs::remove_file(&ignore).unwrap();
        std::os::unix::fs::symlink("inside", &ignore).unwrap();
        std::fs::write(app.join("inside"), ".env\n").unwrap();
        assert!(rules().unwrap().excluded(".env"));
    }

    #[test]
    fn go_program_in_its_own_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |file: &str, text: &str| {
            let path = tmp.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("go.mod", "module demo\n\ngo 1.26\n");
        write("server/main.go", "package main\n\nfunc main() {}\n");
        write("lib/lib.go", "package lib\n");
        let package = || detect_go(tmp.path(), &Env::default()).unwrap().package;
        assert_eq!(package(), "./server");
        write("other/main.go", "package main\n\nfunc main() {}\n");
        assert_eq!(package(), ".");
    }

    #[test]
    fn go_workspace_program_is_found_from_a_relative_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |file: &str, text: &str| {
            let path = tmp.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("go.work", "go 1.26\n\nuse ./services/api\n");
        write("services/api/go.mod", "module demo/api\n\ngo 1.26\n");
        write("services/api/main.go", "package main\n\nfunc main() {}\n");
        let here = std::env::current_dir().unwrap();
        let up: PathBuf = here.components().skip(1).map(|_| "..").collect();
        let relative = up.join(tmp.path().canonicalize().unwrap().strip_prefix("/").unwrap());
        assert!(relative.is_relative());
        for dir in [tmp.path(), relative.as_path()] {
            assert_eq!(
                detect_go(dir, &Env::default()).unwrap().package,
                "./services/api",
                "{dir:?}"
            );
        }
    }

    #[test]
    fn version_files_cannot_point_outside_the_app() {
        let base = scratch_dir("detect-symlink");
        let app = base.join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(base.join("secret"), "TOKEN=hunter2\n").unwrap();
        std::os::unix::fs::symlink("../secret", app.join(".nvmrc")).unwrap();
        std::fs::write(app.join(".node-version"), "22\n").unwrap();
        assert_eq!(read_app_file(&app, ".nvmrc"), None);
        let v = node_version(&app, &Value::Null, &Env::default());
        assert_eq!((v.spec.as_str(), v.source.as_str()), ("22", ".node-version"));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn package_json_symlink_out_of_the_app_is_not_parsed() {
        let base = scratch_dir("detect-pj");
        let app = base.join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(base.join("secret"), "TOKEN=hunter2\n").unwrap();
        std::os::unix::fs::symlink("../secret", app.join("package.json")).unwrap();
        let err = format!("{:#}", read_package_json(&app).unwrap_err());
        assert!(!err.contains("hunter2"), "{err}");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn package_manager_version_cannot_carry_a_path() {
        let app = scratch_dir("detect-pm");
        std::fs::write(
            app.join("package.json"),
            r#"{"packageManager":"yarn@2.4.3/../../../../2.4.3"}"#,
        )
        .unwrap();
        assert!(detect_node(&app, &Env::default()).is_err());
        std::fs::write(
            app.join("package.json"),
            r#"{"packageManager":"yarn@2.4.3+sha512.abc"}"#,
        )
        .unwrap();
        assert_eq!(
            detect_node(&app, &Env::default()).unwrap().pm_version.as_deref(),
            Some("2.4.3")
        );
        std::fs::remove_dir_all(&app).unwrap();
    }

    #[test]
    fn workspace_globs_stay_inside_the_root() {
        let base = scratch_dir("detect-ws");
        let root = base.join("repo");
        for d in ["repo/packages/a", "outside/b"] {
            std::fs::create_dir_all(base.join(d)).unwrap();
            std::fs::write(base.join(d).join("package.json"), "{}").unwrap();
        }
        std::os::unix::fs::symlink("../outside", root.join("linked")).unwrap();
        let pj = serde_json::json!({ "workspaces": ["packages/*", "../outside/*", "linked/*", "../outside/b"] });
        assert_eq!(workspace_members(&root, &pj), vec!["packages/a".to_string()]);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn go_builds_only_main_packages() {
        assert!(is_main_file("// Copyright\n\npackage main\n"));
        assert!(is_main_file("//go:build linux && !windows\n\npackage main // entry\n"));
        assert!(!is_main_file("/*\nUsage:\n\npackage main\n*/\npackage greeting\n"));
        assert!(!is_main_file("//go:build ignore\n\npackage main\n"));
        assert!(!is_main_file(
            "//go:build windows || (darwin && ignore)\n\npackage main\n"
        ));
        assert!(!is_main_file("package mainly\n"));
    }

    #[test]
    fn former_names_still_work() {
        let mut user = Env::default();
        user.vars.insert("ACROPOLIS_START_CMD".into(), "node old.js".into());
        user.vars.insert("ACROPOLIS_BUILD_CMD".into(), "old".into());
        user.vars.insert("LAYERPACK_BUILD_CMD".into(), "new".into());
        user.vars.insert("ACROPOLIS_CACHE_KEY".into(), "someone-else".into());
        let env = user.with_current_names().with_operator([]);
        assert_eq!(env.config("START_CMD").unwrap().0, "node old.js");
        assert_eq!(env.config("BUILD_CMD").unwrap().0, "new");
        assert!(
            env.vars
                .keys()
                .all(|k| !k.starts_with(FORMER_PREFIX) && !operator_key(k))
        );
    }

    #[test]
    fn operator_knobs_come_only_from_the_process() {
        let mut user = Env::default();
        user.vars.insert("LAYERPACK_CACHE_KEY".into(), "someone-else".into());
        user.vars.insert("RAILPACK_STEP_TIMEOUT".into(), "999999".into());
        user.vars.insert("LAYERPACK_NODE_VERSION".into(), "22".into());
        let env = user.with_operator(vec![
            ("LAYERPACK_CACHE_KEY".to_string(), "tenant-app".to_string()),
            ("LAYERPACK_NODE_VERSION".to_string(), "18".to_string()),
            ("PATH".to_string(), "/bin".to_string()),
        ]);
        assert_eq!(env.config("CACHE_KEY").unwrap().0, "tenant-app");
        assert!(env.config("STEP_TIMEOUT").is_none());
        assert_eq!(env.config("NODE_VERSION").unwrap().0, "22");
        assert!(!env.vars.contains_key("PATH"));
    }

    #[test]
    fn the_source_date_comes_from_the_process_under_its_usual_name() {
        let mut user = Env::default();
        user.vars.insert("LAYERPACK_SOURCE_DATE_EPOCH".into(), "1".into());
        user.vars.insert("SOURCE_DATE_EPOCH".into(), "2".into());
        assert!(user.clone().with_operator([]).config("SOURCE_DATE_EPOCH").is_none());
        let usual = ("SOURCE_DATE_EPOCH".to_string(), "1766000000".to_string());
        let own = ("LAYERPACK_SOURCE_DATE_EPOCH".to_string(), "1766000060".to_string());
        let env = user.clone().with_operator(vec![usual.clone()]);
        assert_eq!(env.config("SOURCE_DATE_EPOCH").unwrap().0, "1766000000");
        assert_eq!(env.vars["SOURCE_DATE_EPOCH"], "2");
        for process in [vec![usual.clone(), own.clone()], vec![own, usual]] {
            let env = user.clone().with_operator(process);
            assert_eq!(env.config("SOURCE_DATE_EPOCH").unwrap().0, "1766000060");
        }
    }

    #[test]
    fn repo_config_cannot_escape_the_app_dir() {
        let mut env = Env::default();
        env.vars
            .insert("LAYERPACK_CONFIG_FILE".into(), "../../etc/passwd".into());
        assert!(crate::config::load(Path::new("/tmp"), &env).is_err());
        env.vars.insert("LAYERPACK_CONFIG_FILE".into(), "/etc/passwd".into());
        assert!(crate::config::load(Path::new("/tmp"), &env).is_err());
    }
}
