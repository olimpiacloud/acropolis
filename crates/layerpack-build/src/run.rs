use crate::detect::Env;
use crate::dirs::{self, Gates, Party};
use crate::ignore::Ignore;
use crate::plan::{Action, LayerFrom, Plan, SITE_LAYER, Step};
use crate::source;
use anyhow::{Context, Result, anyhow, bail};
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use layerpack_exec::{Cmd, Executor};
use layerpack_fetch::Fetcher;
use layerpack_npm::{InstallOptions, InstallPlan, PackageLock, Tarballs};
use layerpack_oci::assemble::{self, ConfigPatch};
use layerpack_oci::image::Platform;
use layerpack_oci::layer::{self, Layer, LayerOptions};
use layerpack_oci::tar::TarWriter;
use layerpack_oci::{Reference, Registry, ResolvedImage};
use layerpack_store::Store;
use layerpack_store::nofollow::Dir;
use layerpack_toolchain::Installed;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Clone)]
pub struct BuildOptions {
    pub app_dir: PathBuf,
    pub home: PathBuf,
    pub target: Option<Reference>,
    pub env: Env,
    pub layer: LayerOptions,
    pub mirrors: Vec<(String, String)>,
    pub concurrency: usize,
    pub keep_work: bool,
    pub platform: Platform,
    pub oci_out: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct BuildResult {
    pub plan_hash: String,
    pub manifest_digest: String,
    pub reference: Option<String>,
    pub layers: Vec<Layer>,
    pub base: Option<String>,
    pub ms: u64,
    pub tools: Vec<(String, String)>,
}

pub struct NpmState {
    pub plan: InstallPlan,
    pub tarballs: Tarballs,
    pub unlocked: Option<String>,
}

#[derive(Clone)]
enum Out {
    None,
    Base(Arc<ResolvedImage>),
    Tool(Installed),
    Npm(Arc<NpmState>),
    Layer(Layer),
    Layers(Arc<HashMap<String, Layer>>),
    Pushed(String),
    Upper(PathBuf),
    Kept(Arc<Kept>),
}

struct Kept {
    id: String,
    dir: PathBuf,
}

impl Kept {
    fn in_dir(id: String, dir: PathBuf) -> Out {
        Out::Kept(Arc::new(Kept { id, dir }))
    }
}

struct Keyed {
    key: String,
    whole: bool,
    layers: Vec<(String, String)>,
}

struct AppCache {
    dir: PathBuf,
    root: Dir,
    _lock: std::fs::File,
}

fn drop_foreign_entries(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        if e.file_type().is_ok_and(|t| !t.is_dir() && !t.is_file()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn cache_key(app_dir: &Path, env: &Env) -> Option<String> {
    if env.flag("NO_CACHE") {
        return None;
    }
    Some(env.config("CACHE_KEY").map(|(v, _)| v).unwrap_or_else(|| {
        let canon = std::fs::canonicalize(app_dir).unwrap_or_else(|_| app_dir.to_path_buf());
        layerpack_store::sha256_bytes(canon.to_string_lossy().as_bytes()).hex()[..16].to_string()
    }))
}

pub fn step_readonly(home: &Path, app_dir: &Path, env: &Env) -> Vec<PathBuf> {
    let Some(key) = cache_key(app_dir, env) else {
        return Vec::new();
    };
    let dir = crate::cache::app_dir(home, &key);
    vec![dir.join("gomodcache"), dir.join("cargo-vendor")]
}

fn open_app_cache(opts: &BuildOptions) -> Option<AppCache> {
    let key = cache_key(&opts.app_dir, &opts.env)?;
    let dir = dirs::canonical_dir(&crate::cache::app_dir(&opts.home, &key)).ok()?;
    let lock = dirs::open_lock(&dir).ok()?;
    let rc = unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        layerpack_events::log(
            "cache",
            format!("app cache {key} is in use by another build; building without it"),
        );
        return None;
    }
    crate::gc::touch(&dir.join(".lock"));
    drop_foreign_entries(&dir);
    let root = Dir::open(&dir).ok()?;
    Some(AppCache { dir, root, _lock: lock })
}

/// sha256 of `packages/yarnpkg-cli/bin/yarn.js` for every yarn 2.x tag on repo.yarnpkg.com
/// (2.x has no checksummed source; 2.4.3 is not on npm). Each matched the file at the
/// `@yarnpkg/cli/<version>` tag on GitHub; 2.4.1 and 2.4.2 also match npm's `@yarnpkg/cli-dist`.
const YARN2_SHA256: &[(&str, &str)] = &[
    (
        "2.4.3",
        "8c1575156cfa42112242cc5cfbbd1049da9448ffcdb5c55ce996883610ea983f",
    ),
    (
        "2.4.2",
        "3ceae9c55cc9f52b474922a5c9bdfb32ada8fa003a3e071064e157fc156cfad0",
    ),
    (
        "2.4.1",
        "8feb0398db243b0f9deaece6d71b5d18e0dc8795758d41cbe9d1efc70038865e",
    ),
    (
        "2.4.0",
        "20e1fc90678be9e6fa93534af62b115f84d3c54f619cd654af06dabd298e2b5e",
    ),
    (
        "2.3.3",
        "63ea33a54bcabe4497fb3c5b2e2131777e1be68afb555356b2756257d9d05141",
    ),
    (
        "2.3.2",
        "875359e6a2495b7fd7833b9df53b9254448e9f40903349c11a8a99cd5b8c5d19",
    ),
    (
        "2.3.1",
        "545fa35150042a6ff59476170b0e52e589ed17744897c7f824768dec4ad09568",
    ),
    (
        "2.3.0",
        "8f8fc1d45edd1fb75eb8fc82dd795c26a844d24984a793799c161f0d6810ca02",
    ),
    (
        "2.2.2",
        "7053adad688cd251fa2aa0153435029ec12df9f4c133032bfd4fd3914c9b7c4e",
    ),
    (
        "2.2.1",
        "bd281825e52cb56177d54465e100049d1a8a95a670e0422fa6cc22ca09e54fd7",
    ),
    (
        "2.2.0",
        "c70b37c341dd281237cd4dd53b4bd7c771f79d644023562f1e4785efb9aad154",
    ),
    (
        "2.1.1",
        "df639efa2d01320b42ae58c59aba04556a17f54680e8478351e51eb61448c1b2",
    ),
    (
        "2.1.0",
        "afd7b34d2f0c13b5aba0cca8ff38bbfcaa789da6c1151c7ced6c9a7211ed7814",
    ),
    (
        "2.0.0-rc.36",
        "e64ccc6e7147784c8b2be90683ef9d5b2b44e18828190706e45b53ab5fcd68ae",
    ),
    (
        "2.0.0-rc.35",
        "cb21818590bf5559627d14748a8d68c789adb624fe7477e42f565c9acc7f9afe",
    ),
    (
        "2.0.0-rc.34",
        "e3f245ee13d70e70f0139007cbb385ba52d7069a5f63e18a36f43b40291a7917",
    ),
    (
        "2.0.0-rc.33",
        "a00b561a5036d32842bb06630382bb6d517189f97c461a4905da21ea0fcd14c4",
    ),
    (
        "2.0.0-rc.32",
        "75f0407cfe9925d2f67fdcf14ca6c9541296192e2afe47f8e0efdf6b5f9251e2",
    ),
    (
        "2.0.0-rc.31",
        "0391ce89ea589aeae5c5de9ead85a4239de2fbd67589752e74f762f391f19446",
    ),
    (
        "2.0.0-rc.30",
        "19ce531b56d31f4e29aa12d0d69a823b032298cb556c6b2d4eab5a793bdb3926",
    ),
    (
        "2.0.0-rc.29",
        "0b948cb656dce58595c96c8eece7fa43d9ddb9fa789c8af811db9724797f99b6",
    ),
    (
        "2.0.0-rc.28",
        "bd22de0cc9898c5c9457f09127f4b91ea8b3eb9eaba697e33788a75954777d45",
    ),
    (
        "2.0.0-rc.27",
        "24af7451bac0da443ae6894b53df88bc4aaa6967d5f52786f0c9870f1e13338c",
    ),
    (
        "2.0.0-rc.26",
        "dbfcc081e606a045e68bf8c7f9f0c90871a23361fc24ef469046d9cd5ecab68e",
    ),
    (
        "2.0.0-rc.25",
        "971da0553ed69f9374b264bf4c9aa634b5652009088f4ee970421a9f75c1fc4d",
    ),
    (
        "2.0.0-rc.24",
        "1880659563630bdd4d060ab352dda54ba8f94dfdf951fabfbbae75f339416d50",
    ),
    (
        "2.0.0-rc.23",
        "f5fd88f6b241689a913e488cc4909e0a99cb4fd7bfa9b7407fad473c1bedc7d8",
    ),
    (
        "2.0.0-rc.22",
        "9d5311d6fc05c2c99ec45c7e5b4a494ce1870cf3914081bb762c6d11778157b7",
    ),
    (
        "2.0.0-rc.21",
        "e2301f32270f92c4ffe3059fefc47e7732a66ea3387c1a14995c85a8ec769342",
    ),
    (
        "2.0.0-rc.20",
        "7d664a6e56e6619bfc63c572a26a2565cdf5a54b5c84928397e8a8860f4d76dd",
    ),
    (
        "2.0.0-rc.19",
        "eac662a793f19a7167edd1d176f480304a96afbf2e4c1399377fbd7386f8d56d",
    ),
    (
        "2.0.0-rc.18",
        "1f2c614d54b6383d092e15c8ae52f6b73d60dad35f561a301e3b1188b4b6f820",
    ),
    (
        "2.0.0-rc.17",
        "2871dbfab49ffa53d11fbdebcb6514bcd883fef78b55298e7cf8381db23a47d5",
    ),
    (
        "2.0.0-rc.16",
        "fd71ed1d51350a3d6e3d8fad732d8e4d1e6ab70520dec4785941fad6b98ec98e",
    ),
    (
        "2.0.0-rc.15",
        "84c4a2c8da9eb61915a93d3392aaa0c37bd6eb3a31f0f6638e298ad8d078d74d",
    ),
    (
        "2.0.0-rc.14",
        "99a6d335e070598f92cc4e58c3da551cab2bf8315ebc9d05a6ca3432059f3fae",
    ),
    (
        "2.0.0-rc.13",
        "cca14d4965c8e20efb4767c662d7aeecc8692c8a758027fdff8fa7736552b675",
    ),
    (
        "2.0.0-rc.12",
        "a3f296039b711dac6295c5d45f57baf5c93a8932c537a608561b9b2319e0b973",
    ),
    (
        "2.0.0-rc.11",
        "cdba716fd643f5ab354c3f4f058d6af02b08897aa53bd9516739163e2d22f090",
    ),
    (
        "2.0.0-rc.10",
        "fbe28d52c2634abe8248767ca636fe821a388d6e6f9e6464cc57a6bef0075657",
    ),
    (
        "2.0.0-rc.9",
        "fe63f6cf9b5b0c34489946a342fd0b94fd6a864e75c3889e97e3de74acca698e",
    ),
    (
        "2.0.0-rc.8",
        "5b459439227b791ba4d08cfc88c353f172d833c29ab3ea1f7bf244db3b170d83",
    ),
    (
        "2.0.0-rc.7",
        "8672c296fa377a067102de475634f4586647d855d5a397ab1885791fef80926c",
    ),
    (
        "2.0.0-rc.6",
        "97c819d4a630c4cc2efe6c59bb486cb70e628470c6a780c7d520381c7428b75f",
    ),
    (
        "2.0.0-rc.5",
        "da0e2e98c02427703bedf984151847a5647718176ab1b436d8f07166f0d7764a",
    ),
    (
        "2.0.0-rc.4",
        "6935ad0cdf0bfc1e6ea5fe9ec8a1338139026db9d6050e5554b7747b021f284f",
    ),
];

const NODE_CACHE_DIRS: &[&str] = &[".next/cache", "node_modules/.cache"];

fn restore_node_caches(base: &Path, cache: &Path, cwd: &Path) {
    for rel in NODE_CACHE_DIRS {
        let saved = cache.join("node").join(rel.replace('/', "__"));
        let live = cwd.join(rel);
        if std::fs::symlink_metadata(&saved).is_ok_and(|m| m.is_dir()) && std::fs::symlink_metadata(&live).is_err() {
            let _ = dirs::rename_below(base, &saved, &live);
        }
    }
}

fn save_node_caches(base: &Path, cache: &Path, cwd: &Path) {
    for rel in NODE_CACHE_DIRS {
        let live = cwd.join(rel);
        if std::fs::symlink_metadata(&live).is_ok_and(|m| m.is_dir()) {
            let name = rel.replace('/', "__");
            if let Ok(node) = Dir::open(cache).and_then(|c| c.create_dir_all("node")) {
                let _ = node.remove_all(&name);
            }
            let _ = dirs::rename_below(base, &live, &cache.join("node").join(name));
        }
    }
}

/// V8's bytecode of the modules that builds load (bundlers, tsc). Node never deletes entries, and a build that runs
/// its own output adds new ones every time.
fn trim_compile_cache(dir: &Path) {
    const MAX: u64 = 64 << 20;
    let size = |dir: &Path| -> u64 {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| std::fs::read_dir(e.path()).ok())
            .flatten()
            .flatten()
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .sum()
    };
    if size(dir) > MAX {
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn find_node_modules(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new(), 0usize)];
    while let Some((dir, rel, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if !ft.is_dir() {
                continue;
            }
            let Ok(name) = e.file_name().into_string() else {
                continue;
            };
            if name.chars().any(char::is_control) {
                continue;
            }
            let r = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if name == "node_modules" {
                out.push(r);
            } else if depth < 5 && !name.starts_with('.') {
                stack.push((e.path(), r, depth + 1));
            }
        }
    }
    out
}

fn stash_node_modules(cache: &Dir, src: &Path) {
    if cache.exists("nm-prev").unwrap_or(true) {
        let old = format!(".nm-old-{}", std::process::id());
        let _ = cache.remove_all(&old);
        if cache.rename("nm-prev", &old).is_ok()
            && let Ok(dir) = cache.try_clone()
        {
            std::thread::spawn(move || {
                let _ = dir.remove_all(&old);
            });
        }
    }
    let Ok(key) = cache.read_to_string("nm.key") else {
        return;
    };
    let _ = cache.remove_file("nm.key");
    let found = find_node_modules(src);
    if found.is_empty() || cache.create_dir_all("nm-prev").is_err() {
        return;
    }
    let mut list = Vec::new();
    for (i, rel) in found.iter().enumerate() {
        if cache.rename(format!("src/{rel}"), format!("nm-prev/{i}")).is_ok() {
            list.push(format!("{i}\t{rel}"));
        }
    }
    let _ = cache.write("nm-prev/.list", list.join("\n"), 0o644);
    let _ = cache.write("nm-prev/.key", key, 0o644);
}

fn restore_node_modules(cache: &Dir, key: &str) -> bool {
    if cache.read_to_string("nm-prev/.key").ok().as_deref() != Some(key) {
        return false;
    }
    let Ok(list) = cache.read_to_string("nm-prev/.list") else {
        return false;
    };
    for line in list.lines() {
        let Some((i, rel)) = line.split_once('\t') else {
            continue;
        };
        if i.is_empty()
            || !i.bytes().all(|b| b.is_ascii_digit())
            || rel.chars().any(char::is_control)
            || clean_relative(rel).is_err()
        {
            return false;
        }
        let (from, dest) = (format!("nm-prev/{i}"), format!("src/{rel}"));
        if !cache.is_dir(&from).unwrap_or(false) {
            return false;
        }
        if let Some(parent) = Path::new(&dest).parent()
            && cache.create_dir_all(parent).is_err()
        {
            return false;
        }
        if cache.exists(&dest).unwrap_or(true) || cache.rename(&from, &dest).is_err() {
            return false;
        }
    }
    let _ = cache.remove_all("nm-prev");
    true
}

struct Ctx {
    cache: Option<AppCache>,
    opts: BuildOptions,
    plan: Plan,
    work: PathBuf,
    src: PathBuf,
    store: Arc<Store>,
    fetcher: Fetcher,
    registry: Arc<Registry>,
    exec: Arc<dyn Executor>,
    out: Mutex<HashMap<String, Out>>,
    base_copy: Mutex<Option<tokio::task::JoinHandle<Result<u64>>>>,
    late: Mutex<HashMap<String, Vec<StepFuture>>>,
    /// Layer steps whose result goes to the app's cache, with its key.
    system_layers: Mutex<HashMap<String, String>>,
    made: Mutex<HashMap<String, (Layer, bool)>>,
    merged: Mutex<std::collections::HashSet<String>>,
    step_dirs: Vec<PathBuf>,
    gates: Gates,
}

type StepFuture = Shared<BoxFuture<'static, Result<(), Arc<anyhow::Error>>>>;

/// A step error shared between the futures that await it. Keeps the original
/// chain so `errors::classify` still finds the typed `CommandFailed`.
#[derive(Debug)]
struct StepError(Arc<anyhow::Error>);

impl std::fmt::Display for StepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&**self.0, f)
    }
}

impl std::error::Error for StepError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

impl Ctx {
    fn cache_path(&self, kind: &str) -> PathBuf {
        cache_or_work(&self.cache, &self.work, kind)
    }

    fn step_writable(&self, tree: Option<&Path>) -> Vec<PathBuf> {
        let mut dirs = self.step_dirs.clone();
        dirs.extend(tree.map(Path::to_path_buf));
        dirs
    }

    fn get(&self, id: &str) -> Out {
        self.out.lock().unwrap().get(id).cloned().unwrap_or(Out::None)
    }

    async fn await_late(&self, step: &Step) -> Result<()> {
        let late = self.late.lock().unwrap().remove(&step.id).unwrap_or_default();
        for f in late {
            f.await.map_err(|e| anyhow::Error::new(StepError(e)))?;
        }
        Ok(())
    }

    fn dep_outputs(&self, step: &Step) -> Vec<Out> {
        step.deps.iter().map(|d| self.get(d)).collect()
    }

    fn base(&self) -> Option<Arc<ResolvedImage>> {
        self.out
            .lock()
            .unwrap()
            .values()
            .find_map(|o| if let Out::Base(b) = o { Some(b.clone()) } else { None })
    }

    fn tools(&self) -> Vec<Installed> {
        let mut v: Vec<Installed> = self
            .out
            .lock()
            .unwrap()
            .values()
            .filter_map(|o| if let Out::Tool(t) = o { Some(t.clone()) } else { None })
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    fn subst(&self, s: &str) -> String {
        let mut out = s
            .replace("{cargo_target}", &self.cache_path("cargo-target").to_string_lossy())
            .replace("{work}", &self.work.to_string_lossy())
            .replace("{src}", &self.src.to_string_lossy());
        let mut from = 0;
        while let Some(i) = out[from..].find("{env:") {
            let start = from + i;
            let Some(end) = out[start..].find('}') else { break };
            let name = out[start + 5..start + end].to_string();
            let value = if crate::detect::operator_key(&name) {
                String::new()
            } else {
                self.opts.env.vars.get(&name).cloned().unwrap_or_default()
            };
            out.replace_range(start..start + end + 1, &value);
            from = start + value.len();
        }
        while let Some(start) = out.find("{tool:") {
            let Some(end) = out[start..].find('}') else { break };
            let name = out[start + 6..start + end].to_string();
            let root = self
                .tools()
                .into_iter()
                .find(|t| t.name == name)
                .map(|t| t.root.to_string_lossy().into_owned())
                .unwrap_or_default();
            out.replace_range(start..start + end + 1, &root);
        }
        out
    }

    fn subst_versions(&self, s: &str) -> String {
        let mut out = s.to_string();
        let mut from = 0;
        while let Some(i) = out[from..].find("{version:") {
            let start = from + i;
            let Some(end) = out[start..].find('}') else { break };
            let inner = out[start + 9..start + end].to_string();
            let (name, fallback) = inner.split_once('|').unwrap_or((inner.as_str(), ""));
            let v = self
                .tools()
                .into_iter()
                .find(|t| t.name == name)
                .map(|t| t.version)
                .unwrap_or_else(|| fallback.to_string());
            out.replace_range(start..start + end + 1, &v);
            from = start + v.len();
        }
        out
    }
}

fn cache_or_work(cache: &Option<AppCache>, work: &Path, kind: &str) -> PathBuf {
    match cache {
        Some(c) => c.dir.join(kind),
        None => work.join(kind),
    }
}

fn step_dirs(plan: &Plan, cache: &Option<AppCache>, work: &Path, src: &Path) -> Result<Vec<PathBuf>> {
    let tool = |name: &str| {
        plan.steps
            .iter()
            .any(|s| matches!(&s.action, Action::Toolchain { tool, .. } if tool == name))
    };
    let mut out = vec![
        cache_or_work(cache, work, "home"),
        work.join("home"),
        work.join("tmp"),
        work.join("out"),
    ];
    if tool("go") {
        out.push(cache_or_work(cache, work, "gocache"));
        out.push(work.join("gopath"));
    }
    if tool("rust") {
        out.push(cache_or_work(cache, work, "cargo-home"));
        out.push(cache_or_work(cache, work, "cargo-target"));
    }
    if tool("node") && cache.is_some() {
        out.push(cache_or_work(cache, work, "node-compile"));
    }
    out.sort();
    out.dedup();
    for dir in out.iter().map(PathBuf::as_path).chain([src]) {
        dirs::real_dir(dir)?;
    }
    Ok(out)
}

fn work_tree(work: &Path, target: &str) -> Result<PathBuf> {
    const TAKEN: &[&str] = &["src", "home", "tmp", "out", "step-tmp", "bundle", "gopath"];
    let plain = !target.is_empty()
        && target
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !plain || TAKEN.contains(&target) || target.starts_with("run-") {
        bail!("invalid install target {target:?}");
    }
    let dir = work.join(target);
    dirs::real_dir(&dir)?;
    Ok(dir)
}

pub fn make_registry(client: reqwest::Client, mirrors: &[(String, String)]) -> Registry {
    let mut reg = Registry::new(client);
    for (from, to) in mirrors {
        reg = reg.with_mirror(from, to);
    }
    reg
}

fn source_date(env: &Env) -> Result<Option<u64>> {
    let Some((value, _)) = env.config("SOURCE_DATE_EPOCH") else {
        return Ok(None);
    };
    match value.parse::<u64>() {
        Ok(0 | 1) => Ok(None),
        Ok(secs) if secs <= 0o77777777777 => Ok(Some(secs)),
        _ => bail!("invalid env SOURCE_DATE_EPOCH={value:?}, expected a whole number of seconds since 1970"),
    }
}

pub async fn execute(plan: Plan, opts: BuildOptions, exec: Arc<dyn Executor>) -> Result<BuildResult> {
    let start = Instant::now();
    let mut opts = opts;
    source_date(&opts.env)?;
    opts.home = dirs::canonical_dir(&std::path::absolute(&opts.home)?)?;
    opts.app_dir = std::path::absolute(&opts.app_dir)?;
    let store = Arc::new(Store::open(opts.home.join("store"))?);
    let fetcher = Fetcher::new(store.clone(), opts.concurrency)?;
    let registry = Arc::new(make_registry(fetcher.client().clone(), &opts.mirrors));
    let work_root = dirs::canonical_dir(&opts.home.join("work"))?;
    let ownerless = dirs::ownerless_work(&work_root, crate::gc::SHARED_LEFTOVER_AGE);
    if !ownerless.is_empty() {
        std::thread::spawn(move || ownerless.into_iter().for_each(dirs::Ownerless::remove));
    }
    let work_dir = dirs::WorkDir::create(&work_root, &plan.hash[..12], opts.keep_work)?;
    let work = work_dir.path.clone();

    layerpack_events::emit(layerpack_events::Event::PlanReady {
        hash: plan.hash.clone(),
        steps: plan.steps.len(),
    });
    let _ = rootfs_root(&opts.home);
    for warning in exec.warnings() {
        layerpack_events::log("sandbox", format!("warning: {warning}"));
    }
    let home_lock = crate::gc::shared(&opts.home);
    let cache = open_app_cache(&opts);
    let stable_src = opts.env.config("CACHE_SRC").map(|(v, _)| v != "0").unwrap_or(true);
    let src = match cache.as_ref().filter(|_| stable_src) {
        Some(c) => {
            layerpack_events::log("cache", format!("using app cache {}", c.dir.display()));
            let src = c.dir.join("src");
            if std::fs::symlink_metadata(&src).is_ok_and(|m| m.is_dir()) {
                stash_node_modules(&c.root, &src);
                let old = c.dir.join(format!(".src-old-{}", std::process::id()));
                if std::fs::rename(&src, &old).is_ok() {
                    std::thread::spawn(move || {
                        let _ = std::fs::remove_dir_all(old);
                    });
                } else {
                    std::fs::remove_dir_all(&src)?;
                }
            }
            if let Ok(rd) = std::fs::read_dir(&c.dir) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let mine = name.ends_with(&format!("-{}", std::process::id()))
                        || name.contains(&format!("-{}-", std::process::id()));
                    if (name.starts_with(".src-old-") || name.starts_with(".nm-old-")) && !mine {
                        let p = e.path();
                        std::thread::spawn(move || {
                            let _ = std::fs::remove_dir_all(p);
                        });
                    }
                }
            }
            src
        }
        None => work.join("src"),
    };
    let step_dirs = step_dirs(&plan, &cache, &work, &src)?;
    let ctx = Arc::new(Ctx {
        cache,
        opts: opts.clone(),
        plan: plan.clone(),
        work: work.clone(),
        src,
        store,
        fetcher,
        registry,
        exec,
        out: Mutex::new(HashMap::new()),
        base_copy: Mutex::new(None),
        late: Mutex::new(HashMap::new()),
        system_layers: Mutex::new(HashMap::new()),
        made: Mutex::new(HashMap::new()),
        merged: Mutex::default(),
        step_dirs,
        gates: Gates::default(),
    });
    let secs = |name: &str| {
        opts.env
            .config(name)
            .and_then(|(v, _)| v.parse::<u64>().ok())
            .filter(|s| *s > 0)
            .map(std::time::Duration::from_secs)
    };
    let step_timeout = secs("STEP_TIMEOUT");
    let build_timeout = match opts.env.config("BUILD_TIMEOUT").map(|(v, _)| v) {
        Some(v) if v.trim() == "0" => None,
        _ => secs("BUILD_TIMEOUT").or(Some(std::time::Duration::from_secs(3600))),
    };
    let mut futs: HashMap<String, StepFuture> = HashMap::new();
    let mut order = Vec::new();
    for step in &plan.steps {
        let late_ids: Vec<&String> = match &step.action {
            Action::NpmInstall { .. } => step
                .deps
                .iter()
                .filter(|d| {
                    plan.step(d)
                        .is_some_and(|s| matches!(s.action, Action::Toolchain { .. }))
                })
                .collect(),
            _ => Vec::new(),
        };
        let mut deps: Vec<StepFuture> = Vec::new();
        let mut late: Vec<StepFuture> = Vec::new();
        for d in &step.deps {
            let f = futs
                .get(d)
                .cloned()
                .ok_or_else(|| anyhow!("step {} depends on unknown {}", step.id, d))?;
            if late_ids.contains(&d) {
                late.push(f)
            } else {
                deps.push(f)
            }
        }
        if !late.is_empty() {
            ctx.late.lock().unwrap().insert(step.id.clone(), late);
        }
        let ctx2 = ctx.clone();
        let step2 = step.clone();
        let fut = async move {
            for d in deps {
                d.await?;
            }
            let guard = layerpack_events::step(&step2.id, &step2.name);
            let touch_tool = |out: &Out| {
                if let Out::Tool(t) = out {
                    crate::gc::touch(&t.root.join(".layerpack-complete"));
                }
            };
            let res = match step_timeout {
                Some(t) => match tokio::time::timeout(t, run_step(&ctx2, &step2)).await {
                    Ok(r) => r,
                    Err(_) => Err(anyhow!("timed out after {}s (LAYERPACK_STEP_TIMEOUT)", t.as_secs())),
                },
                None => run_step(&ctx2, &step2).await,
            };
            match res {
                Ok(out) => {
                    touch_tool(&out);
                    ctx2.out.lock().unwrap().insert(step2.id.clone(), out);
                    guard.finish();
                    Ok(())
                }
                Err(e) => {
                    guard.fail(&format!("{e:#}"));
                    Err(Arc::new(e.context(format!("step {} ({})", step2.id, step2.name))))
                }
            }
        }
        .boxed()
        .shared();
        let handle = tokio::spawn(fut.clone());
        order.push(handle);
        futs.insert(step.id.clone(), fut);
    }
    let aborts: Vec<tokio::task::AbortHandle> = order.iter().map(|h| h.abort_handle()).collect();
    let mut pending: futures::stream::FuturesUnordered<_> = order.into_iter().collect();
    let mut first_err: Option<Arc<anyhow::Error>> = None;
    let deadline = async {
        match build_timeout {
            Some(t) => tokio::time::sleep(t).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(deadline);
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        let interrupted: Option<String> = tokio::select! {
            next = futures::StreamExt::next(&mut pending) => match next {
                None => break,
                Some(Ok(Ok(()))) => None,
                Some(Ok(Err(e))) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                    None
                }
                Some(Err(e)) if e.is_cancelled() => None,
                Some(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(Arc::new(anyhow!("task panicked: {e}")));
                    }
                    None
                }
            },
            _ = &mut deadline, if first_err.is_none() => Some(format!("build timed out after {}s (LAYERPACK_BUILD_TIMEOUT)", build_timeout.map(|t| t.as_secs()).unwrap_or(0))),
            _ = sigint.recv(), if first_err.is_none() => Some("build interrupted (SIGINT)".to_string()),
            _ = sigterm.recv(), if first_err.is_none() => Some("build interrupted (SIGTERM)".to_string()),
        };
        if let Some(reason) = interrupted
            && first_err.is_none()
        {
            first_err = Some(Arc::new(if reason.starts_with("build interrupted") {
                anyhow::Error::new(crate::errors::Interrupted(reason)).context("the build was stopped")
            } else {
                anyhow!(reason)
            }));
        }
        if first_err.is_some() {
            for a in &aborts {
                a.abort();
            }
            if let Some(h) = ctx.base_copy.lock().unwrap().take() {
                h.abort();
            }
        }
    }
    drop(work_dir);
    drop(home_lock);
    if let Some(max) = opts
        .env
        .config("CACHE_MAX")
        .and_then(|(v, _)| crate::gc::parse_size(&v))
    {
        let rootfs = rootfs_path(&opts.home);
        let home = opts.home.clone();
        let _ = tokio::task::spawn_blocking(move || crate::gc::collect(&home, &rootfs, max)).await;
    }
    if let Some(e) = first_err {
        return Err(anyhow::Error::new(StepError(e)));
    }
    if let Some(cache) = &ctx.cache {
        sweep_kept(cache, &plan);
    }
    let layers: Vec<Layer> = plan
        .image
        .layers
        .iter()
        .filter_map(|id| if let Out::Layer(l) = ctx.get(id) { Some(l) } else { None })
        .collect();
    let digest = match ctx.get("push") {
        Out::Pushed(d) => d,
        _ => String::new(),
    };
    Ok(BuildResult {
        plan_hash: plan.hash.clone(),
        manifest_digest: digest,
        reference: opts.target.as_ref().map(|t| t.to_string()),
        layers,
        base: ctx.base().map(|b| b.reference.to_string()),
        ms: start.elapsed().as_millis() as u64,
        tools: ctx.tools().into_iter().map(|t| (t.name, t.version)).collect(),
    })
}

async fn run_step(ctx: &Arc<Ctx>, step: &Step) -> Result<Out> {
    match &step.action {
        Action::ResolveBase { image } => {
            let image = resolve_alias(ctx, image).await?;
            resolve_base(ctx, step, &image).await
        }
        Action::ResolveNodeBase { spec, variant } if variant.starts_with(crate::providers::node::DISTROLESS) => {
            let version =
                layerpack_toolchain::node::resolve(&ctx.fetcher, &layerpack_semver::fuzzy_version(spec)).await?;
            let major: u32 = version.split('.').next().and_then(|m| m.parse().ok()).unwrap_or(0);
            if crate::providers::node::DISTROLESS_NODE_MAJORS.contains(&major) {
                let order = if variant.ends_with("debian13") {
                    ["debian13", "debian12"]
                } else {
                    ["debian12", "debian13"]
                };
                for debian in order {
                    let image = format!("gcr.io/distroless/nodejs{major}-{debian}:debug");
                    match resolve_base(ctx, step, &image).await {
                        Ok(out) => return Ok(out),
                        Err(e) if missing_manifest(&e) => continue,
                        Err(e) => return Err(e),
                    }
                }
            }
            layerpack_events::log(
                &step.id,
                format!("no distroless image for node {version}: using node:{version}-bookworm-slim"),
            );
            resolve_base(ctx, step, &format!("node:{version}-bookworm-slim")).await
        }
        Action::ResolveNodeBase { spec, variant } => {
            let version = layerpack_toolchain::node::resolve(&ctx.fetcher, spec).await?;
            resolve_base(ctx, step, &format!("node:{version}-{variant}")).await
        }
        Action::ResolveBaseLatest { template, github } => {
            let tag = github_latest_tag(github).await?;
            resolve_base(ctx, step, &template.replace("{tag}", &tag)).await
        }
        Action::CopyBase => {
            let handle = ctx.base_copy.lock().unwrap().take();
            let Some(handle) = handle else { return Ok(Out::None) };
            let n = handle.await??;
            layerpack_events::log(&step.id, format!("copied {:.1} MB", n as f64 / 1e6));
            Ok(Out::None)
        }
        Action::Toolchain { tool, spec, parts } => {
            let fetcher = &ctx.fetcher;
            match tool.as_str() {
                "node" => {
                    let fuzzy = layerpack_semver::fuzzy_version(spec);
                    let version = layerpack_toolchain::node::resolve(fetcher, &fuzzy).await?;
                    let want = layerpack_toolchain::node::Parts {
                        npm: parts.iter().any(|p| p == "npm"),
                        corepack: parts.iter().any(|p| p == "corepack"),
                        headers: parts.iter().any(|p| p == "headers"),
                    };
                    // Install scripts need npm's node-gyp: a dir that a plan asking for fewer parts (yarn berry
                    // only wants the headers) installed first must not serve it. Missing parts go to a sibling dir
                    // instead of rewriting one that running builds may be using.
                    let complete = |d: &Path| {
                        d.join(".layerpack-complete").exists()
                            && (!want.npm || d.join("lib/node_modules/npm").is_dir())
                            && (!want.corepack || d.join("lib/node_modules/corepack").is_dir())
                            && (!want.headers || d.join("include/node").is_dir())
                    };
                    let p = layerpack_toolchain::node::Parts {
                        npm: true,
                        corepack: want.corepack,
                        headers: true,
                    };
                    let suffix = if p.corepack { "+corepack" } else { "" };
                    let candidates = [
                        toolchain_dir(&ctx.opts.home, &format!("node-{version}"))?,
                        toolchain_dir(&ctx.opts.home, &format!("node-{version}+npm+headers{suffix}"))?,
                    ];
                    for dest in candidates {
                        if !complete(&dest) && !dest.join(".layerpack-complete").exists() {
                            let tmp = staging(&dest);
                            layerpack_toolchain::node::install(fetcher, &version, &tmp, p).await?;
                            publish(&tmp, &dest)?;
                            layerpack_events::log(&step.id, format!("node {version}"));
                        }
                        // Another build may have published this dir first with fewer parts: then try the next one.
                        if complete(&dest) {
                            return Ok(Out::Tool(Installed {
                                name: "node".into(),
                                version,
                                bin_dir: dest.join("bin"),
                                root: dest,
                                archive: None,
                            }));
                        }
                    }
                    bail!("node {version}: no toolchain dir with the requested parts ({parts:?})")
                }
                "go" => {
                    let version = layerpack_toolchain::go::resolve(fetcher, spec).await?;
                    let dest = toolchain_dir(&ctx.opts.home, &format!("go-{version}"))?;
                    let marker = dest.join(".layerpack-complete");
                    if marker.exists() {
                        if ctx.opts.env.flag("PREWARM") {
                            precompile_go_std(step, &dest).await?;
                        }
                        return Ok(Out::Tool(Installed {
                            name: "go".into(),
                            version,
                            bin_dir: dest.join("bin"),
                            root: dest,
                            archive: None,
                        }));
                    }
                    let tmp = staging(&dest);
                    layerpack_toolchain::go::install(fetcher, &version, &tmp).await?;
                    publish(&tmp, &dest)?;
                    layerpack_events::log(&step.id, format!("go {version}"));
                    if ctx.opts.env.flag("PREWARM") {
                        precompile_go_std(step, &dest).await?;
                    }
                    Ok(Out::Tool(Installed {
                        name: "go".into(),
                        version,
                        bin_dir: dest.join("bin"),
                        root: dest,
                        archive: None,
                    }))
                }
                "bun" => {
                    let release = layerpack_toolchain::bun::resolve(fetcher, spec).await?;
                    let dest = toolchain_dir(&ctx.opts.home, &format!("bun-{}", release.version))?;
                    let marker = dest.join(".layerpack-complete");
                    if !marker.exists() {
                        let tmp = staging(&dest);
                        layerpack_toolchain::bun::install(fetcher, &release, &tmp).await?;
                        publish(&tmp, &dest)?;
                    }
                    layerpack_events::log(&step.id, format!("bun {}", release.version));
                    Ok(Out::Tool(Installed {
                        name: "bun".into(),
                        version: release.version,
                        bin_dir: dest.join("bin"),
                        root: dest,
                        archive: None,
                    }))
                }
                "yarn-berry" => {
                    let dest = toolchain_dir(&ctx.opts.home, &format!("yarn-berry-{spec}"))?;
                    if !dest.join(".layerpack-complete").exists() {
                        let tmp = staging(&dest);
                        let Some((_, sha256)) = YARN2_SHA256.iter().find(|(v, _)| *v == spec.as_str()) else {
                            bail!(
                                "invalid toolchain version yarn {spec}: not a released yarn 2.x (set yarnPath in .yarnrc.yml or use yarn 3+)"
                            );
                        };
                        let url = format!("https://repo.yarnpkg.com/{spec}/packages/yarnpkg-cli/bin/yarn.js");
                        let expected = layerpack_store::Integrity::parse_oci(&format!("sha256:{sha256}"))?;
                        let blob = fetcher.blob("yarn.js", &url, Some(expected)).await?;
                        std::fs::create_dir_all(&tmp)?;
                        std::fs::copy(&blob.path, tmp.join("yarn.js"))?;
                        publish(&tmp, &dest)?;
                    }
                    Ok(Out::Tool(Installed {
                        name: "yarn-berry".into(),
                        version: spec.clone(),
                        bin_dir: dest.clone(),
                        root: dest,
                        archive: None,
                    }))
                }
                "composer" => {
                    let dest = ctx.opts.home.join("toolchains").join("composer-latest-stable");
                    if !dest.join(".layerpack-complete").exists() {
                        let tmp = staging(&dest);
                        let sum = fetcher
                            .bytes("https://getcomposer.org/download/latest-stable/composer.phar.sha256sum")
                            .await?;
                        let hex = String::from_utf8_lossy(&sum)
                            .split_whitespace()
                            .next()
                            .unwrap_or("")
                            .to_string();
                        let expected = layerpack_store::Integrity::parse_hex(layerpack_store::Algo::Sha256, &hex)?;
                        let blob = fetcher
                            .blob(
                                "composer.phar",
                                "https://getcomposer.org/download/latest-stable/composer.phar",
                                Some(expected),
                            )
                            .await?;
                        std::fs::create_dir_all(tmp.join("bin"))?;
                        std::fs::copy(&blob.path, tmp.join("bin/composer"))?;
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(tmp.join("bin/composer"), std::fs::Permissions::from_mode(0o755))?;
                        publish(&tmp, &dest)?;
                    }
                    Ok(Out::Tool(Installed {
                        name: "composer".into(),
                        version: "latest-stable".into(),
                        bin_dir: dest.join("bin"),
                        root: dest,
                        archive: None,
                    }))
                }
                "mise" => {
                    let tag = if spec.is_empty() || spec == "latest" {
                        github_latest_tag("jdx/mise").await?
                    } else {
                        layerpack_toolchain::check_spec("mise", spec)?;
                        format!("v{}", spec.trim_start_matches('v'))
                    };
                    let dest = toolchain_dir(&ctx.opts.home, &format!("mise-{tag}"))?;
                    if !dest.join(".layerpack-complete").exists() {
                        let tmp = staging(&dest);
                        let arch = if std::env::consts::ARCH == "aarch64" {
                            "arm64"
                        } else {
                            "x64"
                        };
                        let file = format!("mise-{tag}-linux-{arch}-musl");
                        let base = format!("https://github.com/jdx/mise/releases/download/{tag}");
                        let sums = String::from_utf8_lossy(&fetcher.bytes(&format!("{base}/SHASUMS256.txt")).await?)
                            .into_owned();
                        let expected = layerpack_toolchain::parse_shasums(&sums.replace("./", ""), &file)?;
                        let blob = fetcher.blob(&file, &format!("{base}/{file}"), Some(expected)).await?;
                        std::fs::create_dir_all(tmp.join("bin"))?;
                        std::fs::copy(&blob.path, tmp.join("bin/mise"))?;
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(tmp.join("bin/mise"), std::fs::Permissions::from_mode(0o755))?;
                        publish(&tmp, &dest)?;
                    }
                    layerpack_events::log(&step.id, format!("mise {tag}"));
                    Ok(Out::Tool(Installed {
                        name: "mise".into(),
                        version: tag,
                        bin_dir: dest.join("bin"),
                        root: dest,
                        archive: None,
                    }))
                }
                t if t.starts_with("npm:") => {
                    let pkg = &t[4..];
                    let release = layerpack_toolchain::npmpkg::resolve(fetcher, pkg, spec).await?;
                    let dest = toolchain_dir(
                        &ctx.opts.home,
                        &format!("npm-{}-{}", pkg.replace('/', "+"), release.version),
                    )?;
                    if !dest.join(".layerpack-complete").exists() {
                        let tmp = staging(&dest);
                        layerpack_toolchain::npmpkg::install(fetcher, &release, &tmp).await?;
                        publish(&tmp, &dest)?;
                    }
                    layerpack_events::log(&step.id, format!("{pkg} {}", release.version));
                    Ok(Out::Tool(Installed {
                        name: t.to_string(),
                        version: release.version,
                        bin_dir: dest.join("bin"),
                        root: dest,
                        archive: None,
                    }))
                }
                "uv" => {
                    let release = layerpack_toolchain::uv::resolve(fetcher, spec).await?;
                    let dest = toolchain_dir(&ctx.opts.home, &format!("uv-{}", release.version))?;
                    let marker = dest.join(".layerpack-complete");
                    if !marker.exists() {
                        let tmp = staging(&dest);
                        layerpack_toolchain::uv::install(fetcher, &release, &tmp).await?;
                        publish(&tmp, &dest)?;
                    }
                    layerpack_events::log(&step.id, format!("uv {}", release.version));
                    Ok(Out::Tool(Installed {
                        name: "uv".into(),
                        version: release.version,
                        bin_dir: dest.join("bin"),
                        root: dest,
                        archive: None,
                    }))
                }
                "python-standalone" => {
                    let key = if spec.is_empty() {
                        "latest".to_string()
                    } else {
                        spec.clone()
                    };
                    let dest = toolchain_dir(&ctx.opts.home, &format!("python-standalone-{key}"))?;
                    if !dest.join(".layerpack-complete").exists() {
                        let uv = layerpack_toolchain::uv::resolve(fetcher, "").await?;
                        let uv_dest = toolchain_dir(&ctx.opts.home, &format!("uv-{}", uv.version))?;
                        if !uv_dest.join(".layerpack-complete").exists() {
                            let tmp = staging(&uv_dest);
                            layerpack_toolchain::uv::install(fetcher, &uv, &tmp).await?;
                            publish(&tmp, &uv_dest)?;
                        }
                        let tmp = staging(&dest);
                        let install_dir = PathBuf::from(format!("{}.uv", tmp.display()));
                        let _ = std::fs::remove_dir_all(&install_dir);
                        let neutral = ctx.work.join("uv-home");
                        dirs::real_dir(&neutral)?;
                        let out = uv_python_install(
                            &uv_dest.join("bin/uv"),
                            &install_dir,
                            spec,
                            &ctx.work.join("uv-cache"),
                            &neutral,
                        )
                        .output()
                        .await?;
                        if !out.status.success() {
                            bail!("uv python install {key}: {}", String::from_utf8_lossy(&out.stderr));
                        }
                        let inner = std::fs::read_dir(&install_dir)?
                            .flatten()
                            .map(|e| e.path())
                            .find(|p| {
                                std::fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false)
                                    && p.file_name()
                                        .map(|n| n.to_string_lossy().starts_with("cpython-"))
                                        .unwrap_or(false)
                            })
                            .ok_or_else(|| anyhow!("uv python install {key} produced no cpython directory"))?;
                        std::fs::rename(&inner, &tmp)?;
                        let _ = std::fs::remove_dir_all(&install_dir);
                        let bin = tmp.join("bin");
                        if !bin.join("python").exists() {
                            let _ = std::os::unix::fs::symlink("python3", bin.join("python"));
                        }
                        publish(&tmp, &dest)?;
                    }
                    let version = python_version_probe(&dest)
                        .output()
                        .await
                        .ok()
                        .filter(|o| o.status.success())
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                        .filter(|v| !v.is_empty())
                        .unwrap_or(key);
                    layerpack_events::log(&step.id, format!("python {version} (standalone)"));
                    Ok(Out::Tool(Installed {
                        name: "python-standalone".into(),
                        version,
                        bin_dir: dest.join("bin"),
                        root: dest,
                        archive: None,
                    }))
                }
                "rust" => {
                    let mut release = layerpack_cargo::resolve(fetcher, spec, &[]).await?;
                    if parts.iter().any(|p| p == "raise-to-crates") {
                        let text = String::from_utf8(read_app_file(&ctx.opts.app_dir, "Cargo.lock")?)
                            .context("Cargo.lock is not UTF-8")?;
                        let lock = layerpack_cargo::parse_lock(&text)?;
                        let vendor_dir = ctx.cache_path("cargo-vendor");
                        dirs::real_dir(&vendor_dir)?;
                        let need =
                            tokio::task::spawn_blocking(move || layerpack_cargo::max_rust_version(&lock, &vendor_dir))
                                .await?;
                        let have = layerpack_cargo::parse_rust_version(&release.version);
                        if let Some((a, b, c)) = need
                            && have.is_some_and(|h| h < (a, b, c))
                        {
                            layerpack_events::log(
                                &step.id,
                                format!("the locked crates need rustc {a}.{b}.{c}: using it instead of {spec}"),
                            );
                            release = layerpack_cargo::resolve(fetcher, &format!("{a}.{b}.{c}"), &[]).await?;
                        }
                    }
                    let dest = toolchain_dir(&ctx.opts.home, &format!("rust-{}", release.version))?;
                    let marker = dest.join(".layerpack-complete");
                    if !marker.exists() {
                        let tmp = staging(&dest);
                        layerpack_cargo::install(fetcher, &release, &tmp).await?;
                        publish(&tmp, &dest)?;
                    }
                    layerpack_events::log(&step.id, format!("rust {} ({})", release.version, release.date));
                    Ok(Out::Tool(Installed {
                        name: "rust".into(),
                        version: release.version,
                        bin_dir: dest.join("bin"),
                        root: dest,
                        archive: None,
                    }))
                }
                other => bail!("unsupported toolchain {other}"),
            }
        }
        Action::NpmFetch {
            manager,
            lockfile,
            dev,
            workspaces,
            keep,
            ..
        } => {
            let opts = InstallOptions {
                include_dev: *dev,
                include_optional: true,
                platform: Default::default(),
            };
            let locked = if lockfile.is_empty() {
                None
            } else {
                let (manager, app, lockfile) = (manager.clone(), ctx.opts.app_dir.clone(), lockfile.clone());
                let (opts, workspaces, keep) = (opts.clone(), workspaces.clone(), keep.clone());
                Some(
                    tokio::task::spawn_blocking(move || {
                        locked_plan(&manager, &app, &lockfile, &opts, &workspaces, &keep)
                    })
                    .await??,
                )
            };
            let mut unlocked = None;
            let plan = match locked {
                Some(Some(plan)) => plan,
                out_of_sync => {
                    if out_of_sync.is_some() {
                        if ctx.opts.env.flag("STRICT_LOCKFILE") {
                            bail!(
                                "package-lock.json is out of sync with package.json (LAYERPACK_STRICT_LOCKFILE=1); run `npm install` and commit the lockfile"
                            );
                        }
                        layerpack_events::log(
                            &step.id,
                            "warning: package-lock.json is out of sync with package.json; resolving from the registry like `npm install`",
                        );
                    }
                    let pj = crate::detect::read_package_json(&ctx.opts.app_dir)?;
                    let mut ws = layerpack_npm::yarn::expand_workspaces(&ctx.opts.app_dir, &pj);
                    for (name, dir) in crate::providers::node::local_packages(&ctx.opts.app_dir, &ctx.opts.app_dir, &pj)
                    {
                        // Like npm: its dependencies, not its devDependencies, under the name the app gives it.
                        let mut local = crate::detect::read_package_json(&ctx.opts.app_dir.join(&dir))?;
                        if let Some(m) = local.as_object_mut() {
                            m.remove("devDependencies");
                            m.insert("name".into(), name.into());
                        }
                        ws.push((dir, local));
                    }
                    if out_of_sync.is_some() {
                        unlocked = Some(manifests_hash(&pj, &ws));
                    }
                    layerpack_npm::resolve::plan_without_lockfile(&ctx.fetcher, &pj, &ws, &opts).await?
                }
            };
            check_package_urls(&plan, &ctx.opts.env)?;
            for p in &plan.packages {
                if let layerpack_npm::Source::Git { url } = &p.source {
                    layerpack_events::log(
                        &step.id,
                        format!(
                            "warning: {} comes from git ({url}); it is pinned by commit, not by content hash",
                            p.path
                        ),
                    );
                }
            }
            let tarballs = layerpack_npm::install::fetch_all(&ctx.fetcher, &plan).await?;
            layerpack_events::log(
                &step.id,
                format!("{} packages ({} tarballs)", plan.packages.len(), tarballs.len()),
            );
            Ok(Out::Npm(Arc::new(NpmState {
                plan,
                tarballs,
                unlocked,
            })))
        }
        Action::CopySource { exclude } => {
            let app = ctx.opts.app_dir.clone();
            let src = ctx.src.clone();
            let ex = with_config_excludes(ctx, exclude);
            // Only cargo looks at them.
            let rust = ctx.plan.facts.contains_key("rust");
            let times = ctx.cache.as_ref().filter(|_| rust).map(|c| c.dir.join("src.times"));
            let pass = ctx.gates.enter(&ctx.src, Party::Layerpack).await;
            let n = pass
                .hold(move || {
                    let ig = Ignore::load(&app, &ex)?;
                    let n = source::copy_tree(&app, &src, &ig)?;
                    if let Some(times) = times {
                        source::keep_times(&src, &times)?;
                    }
                    Ok::<_, anyhow::Error>(n)
                })
                .await??;
            layerpack_events::log(&step.id, format!("{:.1} MB", n as f64 / 1e6));
            Ok(Out::None)
        }
        Action::Files { include, exclude } => {
            let app = ctx.opts.app_dir.clone();
            let ex = with_config_excludes(ctx, exclude);
            let include = include.clone();
            let base = ctx.work.join(format!("run-{}", step.id));
            std::fs::create_dir(&base).with_context(|| format!("creating {}", base.display()))?;
            let upper = base.join("upper");
            let to = upper.join("app");
            let files = tokio::task::spawn_blocking(move || {
                let ig = Ignore::load(&app, &ex)?;
                crate::keep::copy_files(&app, &to, &ig, &include)
            })
            .await??;
            layerpack_events::log(
                &step.id,
                format!("{} files, {:.1} MB", files.count, files.bytes as f64 / 1e6),
            );
            Ok(Kept::in_dir(files.digest, upper))
        }
        Action::NpmInstall {
            target,
            scripts,
            manager,
            types_only,
            ..
        } => {
            let state = ctx
                .dep_outputs(step)
                .into_iter()
                .find_map(|o| if let Out::Npm(s) = o { Some(s) } else { None })
                .ok_or_else(|| anyhow!("install without fetched packages"))?;
            let root = if target == "src" {
                ctx.src.clone()
            } else {
                work_tree(&ctx.work, target)?
            };
            let reuse = ctx
                .cache
                .as_ref()
                .filter(|c| target == "src" && ctx.src == c.dir.join("src"));
            if reuse.is_some() {
                ctx.await_late(step).await?;
            }
            let pass = ctx.gates.enter(&root, Party::Layerpack).await;
            let mut versions: Vec<String> = ctx
                .dep_outputs(step)
                .into_iter()
                .filter_map(|o| {
                    if let Out::Tool(t) = o {
                        Some(format!("{}={}", t.name, t.version))
                    } else {
                        None
                    }
                })
                .collect();
            versions.sort();
            // The release salts the key: a newer install plan (more links, other paths) must not reuse the tree an
            // older Layerpack materialized from the same lockfile.
            let key = nm_reuse_key(&step.hash, &versions, state.unlocked.as_deref());
            if let Some(cache) = reuse {
                if restore_node_modules(&cache.root, &key) {
                    cache.root.write("nm.key", &key, 0o644)?;
                    layerpack_events::log(
                        &step.id,
                        "reused node_modules from the previous build (same lockfile and toolchains)",
                    );
                    return Ok(Out::None);
                }
                if cache.root.exists("nm-prev").unwrap_or(true) {
                    let old = format!(".nm-old-{}-{}", std::process::id(), step.id);
                    if cache.root.rename("nm-prev", &old).is_ok()
                        && let Ok(dir) = cache.root.try_clone()
                    {
                        std::thread::spawn(move || {
                            let _ = dir.remove_all(&old);
                        });
                    }
                }
            }
            let tree = Dir::open(&root)?;
            if target != "src"
                && let Ok(pj) = read_app_file(&ctx.opts.app_dir, "package.json")
            {
                tree.write("package.json", pj, 0o644)?;
            }
            let r2 = root.clone();
            let s2 = state.clone();
            let types = *types_only;
            let n = pass
                .share()
                .hold(move || layerpack_npm::install::materialize_with(&s2.plan, &s2.tarballs, &r2, types))
                .await??;
            layerpack_events::log(&step.id, format!("{:.1} MB written", n as f64 / 1e6));
            for line in apply_patched_dependencies(&ctx.opts.app_dir, &state.plan, &root)? {
                layerpack_events::log(&step.id, line);
            }
            if manager == "pnpm" && matches!(tree.exists("node_modules/.modules.yaml"), Ok(false)) {
                tree.create_dir_all("node_modules")?.write(
                    ".modules.yaml",
                    "hoistPattern:\n  - '*'\nhoistedDependencies: {}\nincluded:\n  dependencies: true\n  devDependencies: true\n  optionalDependencies: true\nlayoutVersion: 5\nnodeLinker: isolated\npendingBuilds: []\npublicHoistPattern: []\nregistries:\n  default: https://registry.npmjs.org/\nskipped: []\nvirtualStoreDir: .pnpm\n",
                    0o644,
                )?;
            }
            ctx.await_late(step).await?;
            if !scripts.is_empty() && scripts != "none" {
                let policy = layerpack_npm::scripts::Policy::parse(scripts);
                let mut jobs = layerpack_npm::scripts::lifecycle_jobs(&state.plan, &root, &policy);
                if target == "prod"
                    && ctx.opts.env.flag("NODE_PLAYWRIGHT_INSTALL")
                    && root.join("node_modules/playwright/cli.js").exists()
                {
                    jobs.push(layerpack_npm::scripts::ScriptJob {
                        path: "node_modules/playwright".into(),
                        name: "playwright".into(),
                        commands: vec![("install".into(), "node cli.js install --only-shell".into())],
                    });
                }
                drop(pass);
                run_lifecycle(ctx, step, &root, &jobs).await?;
            }
            if let Some(cache) = reuse {
                cache.root.write("nm.key", &key, 0o644)?;
            }
            Ok(Out::None)
        }
        Action::GoModules { .. } => {
            let text = String::from_utf8(read_app_file(&ctx.opts.app_dir, "go.sum")?).context("go.sum is not UTF-8")?;
            let sum = layerpack_gomod::parse_go_sum(&text)?;
            let root = ctx.cache_path("gomodcache");
            dirs::real_dir(&root)?;
            let cache = layerpack_gomod::ModCache { root };
            let proxy = ctx
                .opts
                .env
                .vars
                .get("GOPROXY")
                .map(|p| p.split([',', '|']).next().unwrap_or("").to_string())
                .filter(|p| p.starts_with("http"))
                .unwrap_or_else(|| "https://proxy.golang.org".to_string());
            if !ctx.opts.env.flag("ALLOW_PRIVATE_REGISTRY") {
                check_fetch_url("GOPROXY", &proxy)?;
            }
            let stats = layerpack_gomod::download_all(&ctx.fetcher, &sum, &cache, &proxy).await?;
            layerpack_events::log(
                &step.id,
                format!("{} modules, {} go.mod files", stats.modules, stats.gomods),
            );
            Ok(Out::None)
        }
        Action::BundleSpa { manager, lockfile, out } => {
            let opts = InstallOptions {
                include_dev: true,
                include_optional: true,
                platform: Default::default(),
            };
            let (m, app, lock) = (manager.clone(), ctx.opts.app_dir.clone(), lockfile.clone());
            let plan = tokio::task::spawn_blocking(move || install_plan_for(&m, &app, &lock, &opts)).await??;
            check_package_urls(&plan, &ctx.opts.env)?;
            let out = clean_relative(out)?.trim_end_matches('/').to_string();
            let root = ctx.work.join("bundle");
            dirs::real_dir(&root)?;
            let app = ctx.opts.app_dir.clone();
            let r2 = root.clone();
            tokio::task::spawn_blocking(move || {
                source::copy_tree(
                    &app,
                    &r2,
                    &Ignore::load(&app, &["**/node_modules".to_string(), "dist".to_string()])?,
                )?;
                source::drop_links_leaving(&r2)
            })
            .await??;
            let out_dir = root.join(&out);
            if matches!(out.as_str(), "" | ".") || symlink_on_the_way(&root, &out) {
                bail!("output directory {out:?} must stay inside the app directory");
            }
            Dir::open(&root)?.remove_all(&out)?;
            let env = ctx
                .opts
                .env
                .vars
                .iter()
                .filter(|(k, _)| !crate::detect::operator_key(k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let res = layerpack_bundle::build_spa(layerpack_bundle::SpaInput {
                root: root.clone(),
                out_dir,
                plan: Arc::new(plan),
                fetcher: ctx.fetcher.clone(),
                base: "/".into(),
                env,
            })
            .await?;
            layerpack_events::log(
                &step.id,
                format!(
                    "{} of {} packages fetched ({:.1} MB, last at {} ms, extract {} ms), {} files in {} ms",
                    res.stats.packages_fetched,
                    res.stats.packages_in_lockfile,
                    res.stats.bytes_fetched as f64 / 1e6,
                    res.stats.last_fetch_ms,
                    res.stats.extract_ms,
                    res.files,
                    res.ms
                ),
            );
            Ok(Out::None)
        }
        Action::CargoVendor { .. } => {
            let text = String::from_utf8(read_app_file(&ctx.opts.app_dir, "Cargo.lock")?)
                .context("Cargo.lock is not UTF-8")?;
            let lock = layerpack_cargo::parse_lock(&text)?;
            let vendor_dir = ctx.cache_path("cargo-vendor");
            dirs::real_dir(&vendor_dir)?;
            let stats = layerpack_cargo::vendor(&ctx.fetcher, &lock, &vendor_dir).await?;
            let cargo_home = ctx.cache_path("cargo-home");
            dirs::real_dir(&cargo_home)?;
            Dir::open(&cargo_home)?.write("config.toml", layerpack_cargo::cargo_config(&vendor_dir), 0o644)?;
            layerpack_events::log(
                &step.id,
                format!("{} crates, {:.1} MB", stats.crates, stats.bytes as f64 / 1e6),
            );
            Ok(Out::None)
        }
        Action::Run {
            argv,
            env,
            network,
            cwd,
        } => {
            let tools = ctx.tools();
            let mut path: Vec<String> = Vec::new();
            let cwd_path = match cwd.as_str() {
                "@app" => ctx.opts.app_dir.clone(),
                "." => ctx.src.clone(),
                other => ctx.src.join(other),
            };
            let nm_bin = cwd_path.join("node_modules").join(".bin");
            if nm_bin.exists() {
                path.push(nm_bin.to_string_lossy().into_owned());
            }
            let root_bin = ctx.src.join("node_modules").join(".bin");
            if cwd_path != ctx.src && cwd_path.starts_with(&ctx.src) && root_bin.exists() {
                path.push(root_bin.to_string_lossy().into_owned());
            }
            for t in &tools {
                path.push(t.bin_dir.to_string_lossy().into_owned());
            }
            path.push("/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
            let home = ctx.cache_path("home");
            let tmp = ctx.work.join("tmp");
            let mut full_env: BTreeMap<String, String> = BTreeMap::new();
            full_env.insert("PATH".into(), path.join(":"));
            full_env.insert("HOME".into(), home.to_string_lossy().into_owned());
            full_env.insert("TMPDIR".into(), tmp.to_string_lossy().into_owned());
            full_env.insert("LANG".into(), "C.UTF-8".into());
            full_env.insert("SOURCE_DATE_EPOCH".into(), "0".into());
            // Nx kills the pid its daemon left on disk, which in the next step's PID namespace is another process.
            full_env.insert("NX_DAEMON".into(), "false".into());
            if tools.iter().any(|t| t.name == "npm:pnpm") {
                // node_modules comes from Layerpack, so pnpm must not check or reinstall it. A file because Turborepo
                // does not pass the variables on to its tasks.
                write_pnpm_config(&home)?;
            }
            let pnpm_hoisted = ctx.src.join("node_modules/.pnpm/node_modules");
            if pnpm_hoisted.is_dir() {
                full_env.insert("NODE_PATH".into(), pnpm_hoisted.to_string_lossy().into_owned());
            }
            if let Some(go) = tools.iter().find(|t| t.name == "go") {
                if env.get("CGO_ENABLED").map(|v| v == "0").unwrap_or(false) {
                    seed_go_cache(&go.root, &ctx.cache_path("gocache"));
                }
                dirs::real_dir(&ctx.cache_path("gomodcache"))?;
                full_env.insert("GOPATH".into(), ctx.work.join("gopath").to_string_lossy().into_owned());
                full_env.insert(
                    "GOMODCACHE".into(),
                    ctx.cache_path("gomodcache").to_string_lossy().into_owned(),
                );
                full_env.insert(
                    "GOCACHE".into(),
                    ctx.cache_path("gocache").to_string_lossy().into_owned(),
                );
                full_env.insert("GOPROXY".into(), "off".into());
                full_env.insert("GOSUMDB".into(), "off".into());
                full_env.insert("GOTOOLCHAIN".into(), "local".into());
                full_env.insert("GOFLAGS".into(), "-mod=readonly".into());
            }
            if tools.iter().any(|t| t.name == "rust") {
                let cargo_home = ctx.cache_path("cargo-home");
                full_env.insert("CARGO_HOME".into(), cargo_home.to_string_lossy().into_owned());
                full_env.insert(
                    "CARGO_TARGET_DIR".into(),
                    ctx.cache_path("cargo-target").to_string_lossy().into_owned(),
                );
                full_env.insert("CARGO_TERM_COLOR".into(), "never".into());
                full_env.insert("CARGO_INCREMENTAL".into(), "0".into());
            }
            if let Some(node) = tools.iter().find(|t| t.name == "node") {
                let global = home.join(".npm-global");
                full_env.insert("npm_config_prefix".into(), global.to_string_lossy().into_owned());
                if let Some(p) = full_env.get_mut("PATH") {
                    *p = format!("{}:{p}", global.join("bin").display());
                }
                full_env.insert(
                    "npm_node_execpath".into(),
                    node.bin_dir.join("node").to_string_lossy().into_owned(),
                );
                full_env.insert("INIT_CWD".into(), cwd_path.to_string_lossy().into_owned());
                if ctx.cache.is_some() {
                    let compiled = ctx.cache_path("node-compile");
                    trim_compile_cache(&compiled);
                    full_env.insert("NODE_COMPILE_CACHE".into(), compiled.to_string_lossy().into_owned());
                }
            }
            for (k, v) in env {
                full_env.insert(k.clone(), ctx.subst(v));
            }
            if env.contains_key("LAYERPACK_NFT_CACHE") {
                Dir::open(&ctx.work)?.write("layerpack-nft-cache.js", NFT_CACHE_HOOK, 0o644)?;
            }
            let argv: Vec<String> = argv.iter().map(|a| ctx.subst(a)).collect();
            let goflags_vendor = argv.iter().any(|a| a == "-mod=vendor");
            if goflags_vendor {
                full_env.remove("GOFLAGS");
            }
            let tree = (cwd != "@app").then_some(ctx.src.as_path());
            let node_cache = ctx
                .cache
                .as_ref()
                .filter(|_| tree.is_some() && cwd_path.join("package.json").exists())
                .map(|c| {
                    let base = if cwd_path.starts_with(&c.dir) {
                        c.dir.clone()
                    } else {
                        ctx.opts.home.clone()
                    };
                    (base, c.dir.clone())
                });
            if let Some((base, c)) = &node_cache {
                restore_node_caches(base, c, &cwd_path);
            }
            let pass = match tree {
                Some(t) => Some(ctx.gates.enter(t, Party::Steps).await),
                None => None,
            };
            let res = ctx
                .exec
                .run(Cmd {
                    step: step.id.clone(),
                    argv,
                    cwd: cwd_path.clone(),
                    env: full_env,
                    network: *network,
                    writable: ctx.step_writable(tree),
                    readonly: vec![ctx.work.clone()],
                    tmp: Some(ctx.work.join("step-tmp")),
                })
                .await;
            drop(pass);
            if let Some((base, c)) = &node_cache {
                save_node_caches(base, c, &cwd_path);
            }
            res?;
            Ok(Out::None)
        }
        Action::ImageRun { .. } => run_image(ctx, step).await,
        Action::Layer { dest, from } => {
            let key = layer_cache_key(ctx, step, from);
            let made = ctx.made.lock().unwrap().remove(&step.id);
            let fresh = made.as_ref().is_some_and(|(_, fresh)| *fresh);
            let ready = made.map(|(layer, _)| layer).or_else(|| match from {
                LayerFrom::Upper { step: source, .. } => match ctx.get(source) {
                    Out::Layers(kept) => kept.get(&step.id).cloned(),
                    _ => None,
                },
                _ => None,
            });
            let cached = ready.or_else(|| key.as_ref().and_then(|k| load_cached_layer(ctx, k)));
            let reused = cached.is_some() && !fresh;
            let layer = match cached {
                Some(l) => l,
                None => build_layer(ctx, step, dest, from).await?,
            };
            if let Some(k) = &key
                && !reused
                && !fresh
            {
                save_cached_layer(ctx, k, &layer);
            }
            let system_key = ctx.system_layers.lock().unwrap().remove(&step.id);
            if let Some(k) = system_key {
                save_kept(ctx, "system", &step.id, &k, &layer);
            }
            if reused {
                layerpack_events::log(&step.id, "reused layer built from the same inputs");
            }
            layerpack_events::log(
                &step.id,
                format!(
                    "{} {:.1} MB -> {:.1} MB",
                    &layer.digest.hex()[..12],
                    layer.uncompressed_size as f64 / 1e6,
                    layer.size as f64 / 1e6
                ),
            );
            if let Some(target) = &ctx.opts.target
                && ctx.plan.image.layers.iter().any(|l| l == &step.id)
            {
                assemble::push_layers(&ctx.registry, target, std::slice::from_ref(&layer)).await?;
            }
            Ok(Out::Layer(layer))
        }
        Action::Push => {
            let base = ctx.base();
            let layers: Vec<Layer> = ctx
                .plan
                .image
                .layers
                .iter()
                .map(|id| match ctx.get(id) {
                    Out::Layer(l) => Ok(l),
                    _ => Err(anyhow!("layer {id} missing")),
                })
                .collect::<Result<_>>()?;
            let spec = &ctx.plan.image;
            if let Some((k, _)) = spec.env.iter().find(|(_, v)| v.contains("{env:")) {
                bail!(
                    "image env {k} holds an {{env:}} placeholder: text of the app that reaches the image must not contain it"
                );
            }
            let mut labels = BTreeMap::new();
            labels.insert("dev.layerpack.plan".to_string(), ctx.plan.hash.clone());
            let patch = ConfigPatch {
                env: spec
                    .env
                    .iter()
                    .map(|(k, v)| (k.clone(), ctx.subst_versions(v)))
                    .collect(),
                entrypoint: spec.entrypoint.clone(),
                cmd: spec.cmd.clone(),
                workdir: spec.workdir.clone(),
                user: spec.user.clone(),
                exposed_ports: spec.ports.clone(),
                labels,
            };
            let assembled = assemble::assemble(base.as_deref(), &layers, &patch)?;
            if let Some(out) = &ctx.opts.oci_out {
                write_oci_layout(ctx, base.as_deref(), &layers, &assembled, out).await?;
                layerpack_events::log(&step.id, format!("wrote OCI layout {}", out.display()));
            }
            if let Some(target) = &ctx.opts.target {
                assemble::push_layers(&ctx.registry, target, &layers).await?;
                let digest = assemble::push_manifest(&ctx.registry, target, &assembled).await?;
                layerpack_events::emit(layerpack_events::Event::ImagePushed {
                    reference: target.to_string(),
                    digest: digest.clone(),
                });
                Ok(Out::Pushed(digest))
            } else {
                ctx.store.put_bytes("manifest", &assembled.manifest, None)?;
                ctx.store.put_bytes("config", &assembled.config, None)?;
                Ok(Out::Pushed(assembled.manifest_digest))
            }
        }
    }
}

async fn run_image(ctx: &Arc<Ctx>, step: &Step) -> Result<Out> {
    let Action::ImageRun {
        image,
        commands,
        env,
        network,
        mount_app,
        after,
        tools,
        lowers,
    } = &step.action
    else {
        bail!("step {} does not run in an image", step.id);
    };
    let known = (image == "@base").then(|| ctx.base()).flatten();
    let image = if image == "@base" {
        ctx.base()
            .map(|b| b.reference.to_string())
            .ok_or_else(|| anyhow!("no base image resolved"))?
    } else if let Some(variant) = image.strip_prefix("@base-variant:") {
        let (from, to) = variant
            .split_once('=')
            .ok_or_else(|| anyhow!("invalid image alias {image}"))?;
        let base = ctx.base().ok_or_else(|| anyhow!("no base image resolved"))?;
        let mut r = base.reference.clone();
        r.digest = None;
        r.tag = r.tag.map(|t| t.replacen(from, to, 1));
        r.to_string()
    } else {
        resolve_alias(ctx, image).await?
    };
    let resolved = match known {
        Some(base) => base,
        None => Arc::new(resolve_image(ctx, &image).await?),
    };
    let base = ctx.work.join(format!("run-{}", step.id));
    let upper = base.join("upper");
    let mut full_env: BTreeMap<String, String> = image_env(&resolved);
    full_env
        .entry("PATH".into())
        .or_insert_with(|| "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
    full_env.insert("HOME".into(), "/root".into());
    full_env.insert("SOURCE_DATE_EPOCH".into(), "0".into());
    for (k, v) in env {
        let v = ctx.subst(v);
        let placeholder = format!("${{{k}}}");
        let v = if v.contains(&placeholder) {
            v.replace(&placeholder, full_env.get(k).map(|s| s.as_str()).unwrap_or(""))
        } else {
            v
        };
        full_env.insert(k.clone(), v);
    }
    let mut binds = Vec::new();
    let installed = ctx.tools();
    let mut extra_path = Vec::new();
    let mut versions = Vec::new();
    for t in tools {
        let inst = installed
            .iter()
            .find(|i| &i.name == t)
            .ok_or_else(|| anyhow!("toolchain {t} not installed"))?;
        versions.push(format!("{}={}", inst.name, inst.version));
        let root = format!("/opt/layerpack/{}", t.replace(':', "-"));
        let rel = inst
            .bin_dir
            .strip_prefix(&inst.root)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "bin".into());
        binds.push(layerpack_exec::rootfs::Bind {
            host: inst.root.clone(),
            guest: root.clone(),
            readonly: true,
        });
        extra_path.push(format!("{root}/{rel}"));
    }
    if !extra_path.is_empty() {
        let p = full_env.get("PATH").cloned().unwrap_or_default();
        full_env.insert("PATH".into(), format!("{}:{p}", extra_path.join(":")));
    }
    let keyed = keyed_step(ctx, step, &resolved.manifest_digest, &full_env, &versions);
    if let Some(keyed) = &keyed {
        if let Some(out) = load_keyed(ctx, step, keyed).await {
            layerpack_events::log(&step.id, "reused from the previous build");
            return Ok(out);
        }
        forget_kept(ctx, "step", &step.id);
        for (id, _) in &keyed.layers {
            forget_kept(ctx, "system", id);
        }
    }
    let (mut lower, _) = resolved_rootfs(ctx, &resolved).await?;
    for prev in after.iter().chain(lowers.iter()) {
        lower.push(upper_dir(ctx, prev)?);
    }
    if *mount_app {
        binds.push(layerpack_exec::rootfs::Bind {
            host: ctx.src.clone(),
            guest: "/app".into(),
            readonly: false,
        });
        if let Some(c) = &ctx.cache {
            for (name, guest) in dirs::IMAGE_CACHES.iter().copied() {
                let host = c.dir.join(name);
                dirs::real_dir(&host)?;
                binds.push(layerpack_exec::rootfs::Bind {
                    host,
                    guest: guest.into(),
                    readonly: false,
                });
            }
            trim_compile_cache(&c.dir.join("root-cache/node-compile"));
            full_env
                .entry("NODE_COMPILE_CACHE".into())
                .or_insert_with(|| "/root/.cache/node-compile".into());
            if full_env.contains_key("UV_CACHE_DIR") {
                full_env.insert("UV_CACHE_DIR".into(), "/root/.cache/uv".into());
            }
            full_env
                .entry("COMPOSER_CACHE_DIR".into())
                .or_insert_with(|| "/root/.cache/composer".into());
            full_env
                .entry("PIP_CACHE_DIR".into())
                .or_insert_with(|| "/root/.cache/pip".into());
        }
    }
    let spec = layerpack_exec::rootfs::RootfsRun {
        step: step.id.clone(),
        lower,
        upper: upper.clone(),
        work: base.join("work"),
        merged: base.join("merged"),
        binds,
        argv: vec!["/bin/sh".into(), "-c".into(), commands.join(" && ")],
        env: full_env,
        cwd: if *mount_app { "/app".into() } else { "/".into() },
        network: *network,
    };
    if *mount_app {
        let custom = ctx.plan.facts.get("custom-steps").cloned().unwrap_or_default();
        for prev in lowers.iter().filter(|l| custom.split(' ').any(|id| id == *l)) {
            let pass = ctx.gates.enter(&ctx.src, Party::Layerpack).await;
            if !ctx.merged.lock().unwrap().insert(prev.clone()) {
                continue;
            }
            let (from, to) = (upper_dir(ctx, prev)?, ctx.src.clone());
            let files = pass
                .hold(move || crate::keep::merge_app(&from, &to))
                .await?
                .with_context(|| format!("putting what step {prev} left under /app into the app"))?;
            if files > 0 {
                layerpack_events::log(&step.id, format!("{files} files of {prev} under /app put into the app"));
            }
        }
    }
    let _pass = match mount_app {
        true => Some(ctx.gates.enter(&ctx.src, Party::Steps).await),
        false => None,
    };
    layerpack_exec::rootfs::run(spec).await?;
    if runs_under(&ctx.plan, &step.id) {
        for layer in layers_of(&ctx.plan, &step.id) {
            if let Action::Layer {
                dest,
                from: LayerFrom::Upper { include, exclude, .. },
            } = &layer.action
            {
                let made = upper_layer(ctx, &layer.id, upper.clone(), dest, include, exclude).await?;
                ctx.made.lock().unwrap().insert(layer.id.clone(), (made, true));
            }
        }
        let dir = upper.clone();
        if let Err(e) = tokio::task::spawn_blocking(move || drop_volatile(&dir)).await? {
            layerpack_events::log(&step.id, format!("not kept for the next build: {e:#}"));
            return Ok(Out::Upper(upper));
        }
    }
    match keyed {
        Some(keyed) => keep_step(ctx, step, keyed, upper).await,
        None => Ok(Out::Upper(upper)),
    }
}

fn contained(base: &Path, path: &Path) -> Result<()> {
    if !std::fs::symlink_metadata(base).is_ok_and(|m| m.is_dir()) {
        bail!("{} is not a directory, outside of the build", base.display());
    }
    let real = std::fs::canonicalize(path).with_context(|| format!("resolving {}", path.display()))?;
    let root = std::fs::canonicalize(base).with_context(|| format!("resolving {}", base.display()))?;
    if !real.starts_with(&root) {
        bail!(
            "{} resolves to {}, outside of {}",
            path.display(),
            real.display(),
            root.display()
        );
    }
    Ok(())
}

fn open_work_file(bases: &[PathBuf], file: &Path) -> Result<std::fs::File> {
    for base in bases {
        let Ok(rel) = file.strip_prefix(base) else { continue };
        if !std::fs::symlink_metadata(base).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        return Dir::open(base)
            .and_then(|dir| dir.open_file(rel))
            .with_context(|| format!("opening {}", file.display()));
    }
    bail!("{} is outside the build directories", file.display())
}

fn gate_tree(ctx: &Ctx, path: &Path) -> PathBuf {
    match path.strip_prefix(&ctx.work) {
        Ok(rel) if !path.starts_with(&ctx.src) => match rel.components().next() {
            Some(first) => ctx.work.join(first),
            None => ctx.work.clone(),
        },
        _ => ctx.src.clone(),
    }
}

fn read_app_file(app_dir: &Path, rel: &str) -> Result<Vec<u8>> {
    crate::detect::app_bytes(app_dir, rel).with_context(|| format!("reading {rel}"))
}

fn toolchain_dir(home: &Path, name: &str) -> Result<PathBuf> {
    if name.contains(['/', '\0']) || name.starts_with('.') || name.contains("..") || name.len() > 200 {
        bail!("invalid toolchain version in {name:?}");
    }
    Ok(home.join("toolchains").join(name))
}

fn symlink_on_the_way(root: &Path, rel: &str) -> bool {
    let mut cur = root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
    for part in parts.iter().take(parts.len().saturating_sub(1)) {
        cur.push(part);
        if std::fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
            return true;
        }
    }
    false
}

fn clean_relative(p: &str) -> Result<&str> {
    let t = p.trim_start_matches("./");
    if Path::new(t).is_absolute()
        || Path::new(t)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        bail!("path {p:?} must stay inside the app directory");
    }
    Ok(t)
}

use layerpack_fetch::private_host;

fn check_fetch_url(what: &str, url: &str) -> Result<()> {
    let Ok(u) = url::Url::parse(url) else { return Ok(()) };
    if u.scheme() == "http" {
        bail!("{what} is fetched over plain http ({url}); use https or set LAYERPACK_ALLOW_PRIVATE_REGISTRY=1");
    }
    if u.host_str().is_some_and(private_host) {
        bail!(
            "{what} points at a private or link-local address ({url}); set LAYERPACK_ALLOW_PRIVATE_REGISTRY=1 if this registry is intended"
        );
    }
    Ok(())
}

fn check_package_urls(plan: &InstallPlan, env: &crate::Env) -> Result<()> {
    if env.flag("ALLOW_PRIVATE_REGISTRY") {
        return Ok(());
    }
    for p in &plan.packages {
        if let layerpack_npm::Source::Registry { url, .. } | layerpack_npm::Source::Git { url } = &p.source {
            check_fetch_url(&p.path, url)?;
        }
    }
    Ok(())
}

pub fn patched_dependencies(app_dir: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Ok(pj) = crate::detect::read_package_json(app_dir) {
        for v in [
            pj.get("patchedDependencies"),
            pj.get("pnpm").and_then(|p| p.get("patchedDependencies")),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(m) = v.as_object() {
                out.extend(
                    m.iter()
                        .filter_map(|(k, v)| v.as_str().map(|f| (k.clone(), f.to_string()))),
                );
            }
        }
    }
    if let Some(text) = read_app_file(app_dir, "pnpm-workspace.yaml")
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
    {
        let mut inside = false;
        for line in text.lines() {
            if !line.starts_with(' ') && !line.starts_with('\t') {
                inside = line.trim_end() == "patchedDependencies:";
                continue;
            }
            if inside && let Some((k, v)) = line.trim().split_once(": ") {
                out.push((
                    k.trim_matches(['"', '\'']).to_string(),
                    v.trim().trim_matches(['"', '\'']).to_string(),
                ));
            }
        }
    }
    if uses_patch_package(app_dir) {
        let files = std::fs::read_dir(app_dir.join("patches"))
            .into_iter()
            .flatten()
            .flatten();
        out.extend(
            files
                .filter_map(|e| e.file_name().into_string().ok())
                .filter_map(|f| Some((patch_package_spec(&f)?, format!("patches/{f}")))),
        );
    }
    out.sort();
    out.dedup();
    out
}

/// `patch-package` in an install script, with its default directory.
pub fn uses_patch_package(app_dir: &Path) -> bool {
    let Ok(pj) = crate::detect::read_package_json(app_dir) else {
        return false;
    };
    ["install", "postinstall", "prepare"]
        .iter()
        .filter_map(|k| pj.get("scripts")?.get(k)?.as_str())
        .any(|s| s.contains("patch-package") && !s.contains("--patch-dir"))
}

/// `@scope+name+1.2.3.patch`, `outer++inner+1.2.3.patch` or `name+1.2.3+001+reason.patch` as `name@version`.
fn patch_package_spec(file: &str) -> Option<String> {
    let stem = file.strip_suffix(".patch")?;
    let last = stem.rsplit("++").next()?;
    let parts: Vec<&str> = last.split('+').collect();
    let at = parts
        .iter()
        .skip(1)
        .position(|p| p.starts_with(|c: char| c.is_ascii_digit()))?
        + 1;
    Some(format!("{}@{}", parts[..at].join("/"), parts[at]))
}

fn apply_patched_dependencies(app_dir: &Path, plan: &InstallPlan, root: &Path) -> Result<Vec<String>> {
    let mut log = Vec::new();
    for (spec, file) in patched_dependencies(app_dir) {
        let rel = clean_relative(&file)?;
        let diff = read_app_file(app_dir, rel)
            .and_then(|b| Ok(String::from_utf8(b)?))
            .with_context(|| format!("reading patch {file} for {spec}"))?;
        let (name, version) = layerpack_npm::patch::targets(&spec);
        let diff = layerpack_npm::patch::relative_to_package(&diff, &name);
        let mut applied = 0;
        for p in plan
            .packages
            .iter()
            .filter(|p| p.name == name && version.as_ref().is_none_or(|v| *v == p.version))
        {
            let dir = root.join(&p.path);
            if dir.is_dir() {
                contained(root, &dir)?;
                layerpack_npm::patch::apply(&diff, &dir).with_context(|| format!("applying {file} to {}", p.path))?;
                applied += 1;
            }
        }
        if applied == 0 {
            log.push(format!("warning: patch {file} matches no installed {spec}"));
        } else {
            log.push(format!("patched {spec} ({applied} copies) with {file}"));
        }
    }
    Ok(log)
}

fn keep_packages(mut plan: InstallPlan, full: InstallPlan, keep: &[String]) -> InstallPlan {
    let have: std::collections::BTreeSet<String> = plan.packages.iter().map(|p| p.path.clone()).collect();
    let roots: Vec<String> = keep.iter().map(|k| format!("node_modules/{k}")).collect();
    for p in full.packages {
        if keep.contains(&p.name) && !have.contains(&p.path) {
            plan.packages.push(p);
        }
    }
    for l in full.links {
        if roots.contains(&l.path) && !plan.links.iter().any(|x| x.path == l.path) {
            plan.links.push(l);
        }
    }
    plan
}

pub fn install_plan_for(manager: &str, app_dir: &Path, lockfile: &str, opts: &InstallOptions) -> Result<InstallPlan> {
    Lock::read(manager, app_dir, lockfile)?.plan(opts, &[])
}

/// A lockfile parsed once, so several install plans (prod, full) can be derived from it.
enum Lock {
    Npm(PackageLock),
    Pnpm(layerpack_npm::pnpm::PnpmLock),
    Yarn(
        layerpack_npm::yarn::YarnLock,
        serde_json::Value,
        Vec<(String, serde_json::Value)>,
    ),
    Bun(layerpack_npm::bun::BunLock),
}

impl Lock {
    fn read(manager: &str, app_dir: &Path, lockfile: &str) -> Result<Self> {
        let bytes = read_app_file(app_dir, lockfile)?;
        Ok(match manager {
            "npm" => Lock::Npm(PackageLock::parse(&bytes)?),
            "pnpm" => {
                let text = String::from_utf8(bytes).context("pnpm-lock.yaml is not UTF-8")?;
                Lock::Pnpm(layerpack_npm::pnpm::PnpmLock::parse(&text)?)
            }
            "yarn" => {
                let text = String::from_utf8(bytes).context("yarn.lock is not UTF-8")?;
                let pj: serde_json::Value = serde_json::from_slice(&read_app_file(app_dir, "package.json")?)?;
                let ws = layerpack_npm::yarn::expand_workspaces(app_dir, &pj);
                Lock::Yarn(layerpack_npm::yarn::YarnLock::parse(&text)?, pj, ws)
            }
            "bun" => {
                let text = String::from_utf8(bytes).context("bun.lock is not UTF-8")?;
                Lock::Bun(layerpack_npm::bun::BunLock::parse(&text)?)
            }
            other => bail!("unsupported package manager {other}"),
        })
    }

    fn plan(&self, opts: &InstallOptions, workspaces: &[String]) -> Result<InstallPlan> {
        match self {
            Lock::Npm(lock) => InstallPlan::from_lock(lock, opts),
            Lock::Pnpm(lock) => lock.install_plan(opts, &[]),
            Lock::Yarn(lock, pj, ws) => lock.install_plan(pj, ws, opts),
            Lock::Bun(lock) => lock.install_plan_scoped(opts, workspaces),
        }
    }
}

/// Install plan from the lockfile (blocking: reads and parses it once). `None` when an npm
/// lockfile is out of sync with package.json and the registry must resolve instead.
fn locked_plan(
    manager: &str,
    app_dir: &Path,
    lockfile: &str,
    opts: &InstallOptions,
    workspaces: &[String],
    keep: &[String],
) -> Result<Option<InstallPlan>> {
    let lock = match Lock::read(manager, app_dir, lockfile) {
        Ok(lock) => lock,
        // Valid JSON that is not lockfile-shaped is still ignored when package.json moved on.
        Err(e) => {
            let raw = (manager == "npm")
                .then(|| read_app_file(app_dir, lockfile).ok())
                .flatten()
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
            let root = raw.as_ref().and_then(|v| v.get("packages")).and_then(|p| p.get(""));
            return if raw.is_some() && npm_lock_out_of_sync(app_dir, root) {
                Ok(None)
            } else {
                Err(e)
            };
        }
    };
    if let Lock::Npm(l) = &lock {
        let root = l.packages.get("").map(|r| {
            serde_json::json!({
                "dependencies": r.dependencies,
                "devDependencies": r.dev_dependencies,
                "optionalDependencies": r.optional_dependencies,
            })
        });
        if npm_lock_out_of_sync(app_dir, root.as_ref()) {
            return Ok(None);
        }
    }
    let plan = lock.plan(opts, workspaces)?;
    if keep.is_empty() || opts.include_dev {
        return Ok(Some(plan));
    }
    let full = InstallOptions {
        include_dev: true,
        ..opts.clone()
    };
    Ok(Some(keep_packages(plan, lock.plan(&full, workspaces)?, keep)))
}

async fn run_lifecycle(
    ctx: &Arc<Ctx>,
    step: &Step,
    root: &Path,
    jobs: &[layerpack_npm::scripts::ScriptJob],
) -> Result<()> {
    if jobs.is_empty() {
        return Ok(());
    }
    let tools = ctx.tools();
    let node = tools
        .iter()
        .find(|t| t.name == "node")
        .ok_or_else(|| anyhow!("install scripts need the node toolchain"))?;
    let npm_dir = node.root.join("lib/node_modules/npm");
    let home = ctx.work.join("home");
    let tree = layerpack_store::nofollow::Root::open(root)?;
    for job in jobs {
        let pkg_dir = root.join(&job.path);
        let version = tree
            .open_file(Path::new(&job.path).join("package.json"))
            .ok()
            .and_then(|f| serde_json::from_reader::<_, serde_json::Value>(std::io::Read::take(f, 4 << 20)).ok())
            .and_then(|v| v.get("version").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .unwrap_or_default();
        for (stage, command) in &job.commands {
            let mut path = vec![
                pkg_dir.join("node_modules/.bin").to_string_lossy().into_owned(),
                root.join("node_modules/.bin").to_string_lossy().into_owned(),
                npm_dir
                    .join("node_modules/@npmcli/run-script/lib/node-gyp-bin")
                    .to_string_lossy()
                    .into_owned(),
                npm_dir.join("bin/node-gyp-bin").to_string_lossy().into_owned(),
            ];
            for t in &tools {
                path.push(t.bin_dir.to_string_lossy().into_owned());
            }
            path.push("/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
            let mut env = BTreeMap::new();
            env.insert("PATH".to_string(), path.join(":"));
            env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
            env.insert("npm_lifecycle_event".to_string(), stage.clone());
            env.insert("npm_lifecycle_script".to_string(), command.clone());
            env.insert("npm_package_name".to_string(), job.name.clone());
            env.insert("npm_package_version".to_string(), version.clone());
            env.insert(
                "npm_config_nodedir".to_string(),
                node.root.to_string_lossy().into_owned(),
            );
            env.insert(
                "npm_config_node_gyp".to_string(),
                npm_dir
                    .join("node_modules/node-gyp/bin/node-gyp.js")
                    .to_string_lossy()
                    .into_owned(),
            );
            // Browsers and git hooks that only tests and developers use.
            env.entry("CYPRESS_INSTALL_BINARY".into()).or_insert_with(|| "0".into());
            env.entry("HUSKY".into()).or_insert_with(|| "0".into());
            env.insert(
                "npm_config_user_agent".to_string(),
                format!("npm/10 node/v{} linux x64", node.version),
            );
            env.insert(
                "npm_node_execpath".to_string(),
                node.bin_dir.join("node").to_string_lossy().into_owned(),
            );
            env.insert("INIT_CWD".to_string(), root.to_string_lossy().into_owned());
            env.insert(
                "PUPPETEER_CACHE_DIR".to_string(),
                root.join("node_modules/.cache/puppeteer")
                    .to_string_lossy()
                    .into_owned(),
            );
            env.insert(
                "PLAYWRIGHT_BROWSERS_PATH".to_string(),
                root.join("node_modules/.cache/ms-playwright")
                    .to_string_lossy()
                    .into_owned(),
            );
            env.insert("NODE_ENV".to_string(), "production".to_string());
            layerpack_events::log(&step.id, format!("{} {stage}: {command}", job.name));
            let _pass = ctx.gates.enter(root, Party::Steps).await;
            let Some(cwd) = tree
                .resolve(&job.path)
                .ok()
                .filter(|real| tree.dir().is_dir(real).unwrap_or(false))
                .map(|real| tree.path().join(real))
            else {
                bail!(
                    "{stage} script of {}: {} is not a directory of the install tree any more",
                    job.name,
                    job.path
                );
            };
            ctx.exec
                .run(Cmd {
                    step: step.id.clone(),
                    argv: vec!["/bin/sh".into(), "-c".into(), command.clone()],
                    cwd,
                    env,
                    network: true,
                    writable: ctx.step_writable(Some(root)),
                    readonly: vec![ctx.work.clone()],
                    tmp: Some(ctx.work.join("step-tmp")),
                })
                .await
                .with_context(|| format!("{stage} script of {}", job.name))?;
        }
    }
    Ok(())
}

async fn resolve_alias(ctx: &Arc<Ctx>, image: &str) -> Result<String> {
    let Some(build_image) = image.strip_prefix("@slim-of:") else {
        return Ok(image.to_string());
    };
    let (layers, _) = image_rootfs(ctx, build_image).await?;
    for dir in layers.iter().rev() {
        for rel in ["etc/os-release", "usr/lib/os-release"] {
            let Ok(text) = std::fs::read_to_string(dir.join(rel)) else {
                continue;
            };
            let field = |k: &str| {
                text.lines()
                    .find_map(|l| l.strip_prefix(k))
                    .map(|v| v.trim_matches('"').to_string())
            };
            if field("ID=").as_deref() == Some("debian")
                && let Some(code) = field("VERSION_CODENAME=").filter(|c| !c.is_empty())
            {
                return Ok(format!("debian:{code}-slim"));
            }
        }
    }
    bail!("could not determine the Debian release of {build_image} for a slim runtime image")
}

async fn resolve_image(ctx: &Arc<Ctx>, image: &str) -> Result<ResolvedImage> {
    if let Some(resolved) = load_cached_image(ctx, image) {
        return Ok(resolved);
    }
    let resolved = ctx
        .registry
        .resolve(&Reference::parse(image)?, &ctx.opts.platform)
        .await?;
    save_cached_image(ctx, image, &resolved);
    Ok(resolved)
}

fn repo_image(image: &str, env: &Env) -> Result<Reference> {
    Reference::parse_untrusted(image, env.flag("ALLOW_PRIVATE_REGISTRY"))
}

async fn image_layer(
    fetcher: &Fetcher,
    registry: &Registry,
    rootfs_root: &Path,
    reference: &Reference,
    layer: &layerpack_oci::image::Descriptor,
) -> Result<PathBuf> {
    if !layerpack_oci::reference::valid_digest(&layer.digest) {
        bail!("invalid layer digest {:?} in {}", layer.digest, reference);
    }
    let hex = layer.digest.trim_start_matches("sha256:");
    let dir = rootfs_root.join(hex);
    let marker = rootfs_root.join(format!("{hex}.complete"));
    let anonymous = reference
        .anonymous
        .then(|| rootfs_root.join(format!("{hex}.anonymous")));
    let reused = {
        let _gate = dirs::layers_gate(rootfs_root)?;
        let reused = if marker.exists() {
            dirs::hold_dir(&dir, libc::LOCK_SH).ok().flatten()
        } else {
            None
        };
        if reused.is_some() {
            crate::gc::touch(&marker);
        }
        reused
    };
    let unpacked = reused.is_some();
    if unpacked && anonymous.as_ref().is_none_or(|pulled| pulled.exists()) {
        return Ok(dir);
    }
    let (url, headers) = registry.blob_location(reference, &layer.digest).await?;
    let staged = staging(&dir);
    let expected = layerpack_store::Integrity::parse_oci(&layer.digest)?;
    let (media_type, into) = (layer.media_type.clone(), staged.clone());
    let unpack = move |r: &mut dyn std::io::Read| -> Result<u64> {
        if unpacked {
            return Ok(std::io::copy(r, &mut std::io::sink())?);
        }
        let reader: Box<dyn std::io::Read + '_> = if media_type.contains("zstd") {
            Box::new(zstd::stream::read::Decoder::new(r)?)
        } else if media_type.contains("gzip") {
            Box::new(flate2::read::MultiGzDecoder::new(r))
        } else {
            Box::new(std::io::Read::take(r, u64::MAX))
        };
        layerpack_oci::unpack::unpack_for_overlay(reader, &into)
    };
    let held = if unpacked {
        None
    } else {
        Some(dirs::create_locked(&staged)?)
    };
    let downloaded = if anonymous.is_some() {
        fetcher
            .stream_verified(&layer.digest, &url, &headers, expected, unpack)
            .await
            .map(|_| None)
    } else {
        let kept = fetcher.store().get(&expected).is_some();
        fetcher
            .blob_streaming(&layer.digest, &url, &headers, Some(expected), unpack)
            .await
            .map(|(_, stored)| (!kept).then_some(stored))
    };
    let downloaded = match downloaded {
        Ok(blob) => blob,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(e);
        }
    };
    let gate = match dirs::layers_gate(rootfs_root) {
        Ok(gate) => gate,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(e);
        }
    };
    if !unpacked {
        if !marker.exists()
            && let Ok(Some(_half_removed)) = dirs::lock_dir(&dir)
        {
            let stale = PathBuf::from(format!("{}.stale", staged.display()));
            if std::fs::rename(&dir, &stale).is_ok() {
                std::thread::spawn(move || {
                    let _ = std::fs::remove_dir_all(stale);
                });
            }
        }
        if std::fs::rename(&staged, &dir).is_err() {
            let _ = std::fs::remove_dir_all(&staged);
        }
    }
    if !dir.is_dir() {
        bail!("could not place image layer {} at {}", layer.digest, dir.display());
    }
    std::fs::write(&marker, "")?;
    if let Some(pulled) = anonymous {
        std::fs::write(pulled, "")?;
    }
    drop((held, reused, gate));
    if let Some(blob) = downloaded {
        let _ = std::fs::remove_file(&blob.path);
        let _ = std::fs::remove_file(blob.path.with_extension("sha256"));
    }
    Ok(dir)
}

async fn image_rootfs(ctx: &Arc<Ctx>, image: &str) -> Result<(Vec<PathBuf>, BTreeMap<String, String>)> {
    resolved_rootfs(ctx, &resolve_image(ctx, image).await?).await
}

fn image_env(resolved: &ResolvedImage) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    if let Some(list) = resolved
        .config
        .get("config")
        .and_then(|c| c.get("Env"))
        .and_then(|e| e.as_array())
    {
        for item in list {
            if let Some((k, v)) = item.as_str().and_then(|s| s.split_once('=')) {
                env.insert(k.to_string(), v.to_string());
            }
        }
    }
    env
}

async fn resolved_rootfs(ctx: &Arc<Ctx>, resolved: &ResolvedImage) -> Result<(Vec<PathBuf>, BTreeMap<String, String>)> {
    let env = image_env(resolved);
    let rootfs_root = rootfs_root(&ctx.opts.home)?;
    let futs = resolved.manifest.layers.iter().map(|layer| {
        let ctx = ctx.clone();
        let rootfs_root = rootfs_root.clone();
        async move { image_layer(&ctx.fetcher, &ctx.registry, &rootfs_root, &resolved.reference, layer).await }
    });
    let dirs = futures::future::try_join_all(futs).await?;
    Ok((dirs, env))
}

/// `root` is the lockfile's `packages[""]` entry.
fn npm_lock_out_of_sync(app_dir: &Path, root: Option<&serde_json::Value>) -> bool {
    let Ok(pj) = crate::detect::read_package_json(app_dir) else {
        return false;
    };
    ["dependencies", "devDependencies", "optionalDependencies"]
        .into_iter()
        .any(|k| {
            let have = root.and_then(|r| r.get(k)).and_then(|d| d.as_object());
            pj.get(k).and_then(|d| d.as_object()).is_some_and(|want| {
                want.iter()
                    .any(|(name, range)| have.and_then(|h| h.get(name)) != Some(range))
            })
        })
}

fn write_pnpm_config(home: &Path) -> Result<()> {
    let config = Dir::open(home)
        .and_then(|h| h.create_dir_all(".config/pnpm"))
        .with_context(|| format!("{}/.config/pnpm must be a directory", home.display()))?;
    config.write("config.yaml", "verifyDepsBeforeRun: false\n", 0o644)?;
    config.write("rc", "verify-deps-before-run=false\n", 0o644)?;
    Ok(())
}

fn rootfs_path(home: &Path) -> PathBuf {
    std::env::var_os("LAYERPACK_ROOTFS")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("rootfs"))
}

fn rootfs_root(home: &Path) -> Result<PathBuf> {
    canonical_rootfs(rootfs_path(home))
}

fn canonical_rootfs(root: PathBuf) -> Result<PathBuf> {
    std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700)
        .create(&root)
        .with_context(|| format!("creating {}", root.display()))?;
    std::fs::canonicalize(&root).with_context(|| format!("resolving {}", root.display()))
}

fn with_config_excludes(ctx: &Ctx, base: &[String]) -> Vec<String> {
    let mut out = base.to_vec();
    if let Some(extra) = ctx.opts.env.vars.get("LAYERPACK_EXCLUDE") {
        out.extend(extra.lines().map(|l| l.to_string()));
    }
    out
}

pub(crate) fn staging(dest: &Path) -> PathBuf {
    use std::hash::{BuildHasher, Hasher};
    let nonce = std::collections::hash_map::RandomState::new().build_hasher().finish();
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    dest.with_file_name(format!(".{name}.staging-{}-{nonce:016x}", std::process::id()))
}

const GO_STD_CACHE: &str = ".layerpack-std-cgo0";

async fn precompile_go_std(step: &Step, root: &Path) -> Result<()> {
    let done = root.join(GO_STD_CACHE).join(".complete");
    if done.exists() {
        return Ok(());
    }
    let staged = staging(&root.join(GO_STD_CACHE));
    let _ = std::fs::remove_dir_all(&staged);
    std::fs::create_dir_all(&staged)?;
    let home = PathBuf::from(format!("{}.home", staged.display()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home)?;
    let started = Instant::now();
    let out = go_std_build(root, &home, &staged).output().await;
    let _ = std::fs::remove_dir_all(&home);
    let out = out?;
    if !out.status.success() {
        bail!(
            "precompiling the Go standard library failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    std::fs::write(staged.join(".complete"), "")?;
    if std::fs::rename(&staged, root.join(GO_STD_CACHE)).is_err() {
        let _ = std::fs::remove_dir_all(&staged);
    }
    layerpack_events::log(
        &step.id,
        format!(
            "precompiled the Go standard library in {:.1}s",
            started.elapsed().as_secs_f64()
        ),
    );
    Ok(())
}

const PASSED_TO_HELPERS: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

fn helper(program: &Path, cwd: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    cmd.env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    cmd
}

fn uv_python_install(
    uv: &Path,
    install_dir: &Path,
    spec: &str,
    cache: &Path,
    neutral: &Path,
) -> tokio::process::Command {
    let mut cmd = helper(uv, neutral);
    cmd.args(["--no-config", "python", "install", "--install-dir"])
        .arg(install_dir);
    if !spec.is_empty() {
        cmd.arg("--").arg(spec);
    }
    for name in PASSED_TO_HELPERS.iter().chain(&["UV_PYTHON_INSTALL_MIRROR"]) {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    cmd.env("HOME", neutral)
        .env("UV_NO_CONFIG", "1")
        .env("UV_CACHE_DIR", cache)
        .env("UV_PYTHON_BIN_DIR", install_dir.join(".bin"));
    cmd
}

fn python_version_probe(python_root: &Path) -> tokio::process::Command {
    let mut cmd = helper(&python_root.join("bin/python3"), python_root);
    cmd.args(["-I", "-c", "import platform; print(platform.python_version())"]);
    cmd
}

fn go_std_build(go_root: &Path, home: &Path, gocache: &Path) -> tokio::process::Command {
    let mut cmd = helper(&go_root.join("bin/go"), home);
    cmd.args(["build", "-trimpath", "std"])
        .env("PATH", format!("{}:/usr/bin:/bin", go_root.join("bin").display()))
        .env("HOME", home)
        .env("GOENV", "off")
        .env("GOCACHE", gocache)
        .env("GOROOT", go_root)
        .env("CGO_ENABLED", "0")
        .env("GOTOOLCHAIN", "local")
        .env("GOFLAGS", "");
    cmd
}

fn seed_go_cache(go_root: &Path, gocache: &Path) {
    let std_cache = go_root.join(GO_STD_CACHE);
    if !std_cache.join(".complete").exists() {
        return;
    }
    let empty = std::fs::read_dir(gocache)
        .map(|mut rd| rd.next().is_none())
        .unwrap_or(true);
    if !empty {
        return;
    }
    let staged = staging(gocache);
    let ig = crate::ignore::Ignore::new(&[".complete".to_string()]);
    if source::copy_tree(&std_cache, &staged, &ig).is_err() || std::fs::rename(&staged, gocache).is_err() {
        let _ = std::fs::remove_dir_all(&staged);
    }
}

fn publish(staged: &Path, dest: &Path) -> Result<()> {
    std::fs::write(staged.join(".layerpack-complete"), "")?;
    for _ in 0..3 {
        if dest.join(".layerpack-complete").exists() {
            let _ = std::fs::remove_dir_all(staged);
            return Ok(());
        }
        if dest.exists() {
            let stale = PathBuf::from(format!("{}.stale", staging(dest).display()));
            if std::fs::rename(dest, &stale).is_ok() {
                std::thread::spawn(move || {
                    let _ = std::fs::remove_dir_all(stale);
                });
            }
        }
        match std::fs::rename(staged, dest) {
            Ok(()) => return Ok(()),
            Err(_) if dest.join(".layerpack-complete").exists() => {
                let _ = std::fs::remove_dir_all(staged);
                return Ok(());
            }
            Err(_) => continue,
        }
    }
    bail!("could not publish {}", dest.display())
}

fn image_cache_path(ctx: &Ctx, image: &str) -> PathBuf {
    let key = layerpack_store::sha256_bytes(format!("{image}|{:?}", ctx.opts.platform).as_bytes()).hex();
    ctx.opts.home.join("cache").join("images").join(&key[..24])
}

fn load_cached_image(ctx: &Ctx, image: &str) -> Option<ResolvedImage> {
    let base = image_cache_path(ctx, image);
    let meta = std::fs::metadata(base.with_extension("json")).ok()?;
    let ttl = ctx
        .opts
        .env
        .config("TAG_TTL")
        .and_then(|(v, _)| v.parse::<u64>().ok())
        .unwrap_or(900);
    let pinned = image.contains("@sha256:");
    let age = meta.modified().ok()?.elapsed().ok()?;
    if !pinned && (ttl == 0 || age.as_secs() > ttl) {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(base.with_extension("json")).ok()?).ok()?;
    let config_raw = bytes::Bytes::from(std::fs::read(base.with_extension("config")).ok()?);
    let config_digest = layerpack_store::sha256_bytes(&config_raw).to_oci();
    let manifest: layerpack_oci::image::Manifest = serde_json::from_value(v.get("manifest")?.clone()).ok()?;
    if manifest.config.digest != config_digest
        || !manifest
            .layers
            .iter()
            .all(|l| layerpack_oci::reference::valid_digest(&l.digest))
    {
        return None;
    }
    Some(ResolvedImage {
        reference: Reference::parse(v.get("reference")?.as_str()?).ok()?,
        manifest,
        manifest_digest: v.get("digest")?.as_str()?.to_string(),
        config: serde_json::from_slice(&config_raw).ok()?,
        config_raw,
    })
}

fn save_cached_image(ctx: &Ctx, image: &str, r: &ResolvedImage) {
    let base = image_cache_path(ctx, image);
    if let Some(parent) = base.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let v = serde_json::json!({ "reference": r.reference.to_string(), "digest": r.manifest_digest, "manifest": r.manifest });
    let _ = std::fs::write(base.with_extension("config"), &r.config_raw);
    if let Ok(bytes) = serde_json::to_vec(&v) {
        let tmp = base.with_extension(format!("json.{}", std::process::id()));
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, base.with_extension("json"));
        }
    }
}

fn missing_manifest(e: &anyhow::Error) -> bool {
    let text = format!("{e:#}");
    text.contains("MANIFEST_UNKNOWN") || text.contains("NAME_UNKNOWN") || text.contains("404")
}

async fn resolve_base(ctx: &Arc<Ctx>, step: &Step, image: &str) -> Result<Out> {
    if let Some(resolved) = load_cached_image(ctx, image) {
        if let Some(target) = ctx.opts.target.clone() {
            let reg = ctx.registry.clone();
            let src = resolved.reference.clone();
            let layers = resolved.manifest.layers.clone();
            let handle = tokio::spawn(async move { assemble::copy_layers(&reg, &src, &layers, &target).await });
            *ctx.base_copy.lock().unwrap() = Some(handle);
        }
        layerpack_events::log(&step.id, format!("{} -> {} (cached)", image, resolved.manifest_digest));
        return Ok(Out::Base(Arc::new(resolved)));
    }
    let r = Reference::parse(image)?;
    let (reference, manifest, digest) = match ctx.registry.resolve_manifest(&r, &ctx.opts.platform).await {
        Err(e) if image.contains("-trixie-slim") && format!("{e:#}").contains("MANIFEST_UNKNOWN") => {
            let fallback = image.replace("-trixie-slim", "-bookworm-slim");
            layerpack_events::log(&step.id, format!("warning: {image} does not exist, using {fallback}"));
            ctx.registry
                .resolve_manifest(&Reference::parse(&fallback)?, &ctx.opts.platform)
                .await?
        }
        other => other?,
    };
    if let Some(target) = ctx.opts.target.clone() {
        let reg = ctx.registry.clone();
        let src = reference.clone();
        let layers = manifest.layers.clone();
        let handle = tokio::spawn(async move { assemble::copy_layers(&reg, &src, &layers, &target).await });
        *ctx.base_copy.lock().unwrap() = Some(handle);
    }
    let resolved = ctx.registry.with_config(reference, manifest, digest).await?;
    save_cached_image(ctx, image, &resolved);
    layerpack_events::log(&step.id, format!("{} -> {}", image, resolved.manifest_digest));
    Ok(Out::Base(Arc::new(resolved)))
}

async fn write_oci_layout(
    ctx: &Arc<Ctx>,
    base: Option<&ResolvedImage>,
    layers: &[Layer],
    a: &assemble::Assembled,
    out: &Path,
) -> Result<()> {
    let mut blobs: Vec<(String, PathBuf)> = Vec::new();
    if let Some(b) = base {
        let futs = b.manifest.layers.iter().map(|d| async move {
            let (url, headers) = ctx.registry.blob_location(&b.reference, &d.digest).await?;
            let expected = layerpack_store::Integrity::parse_oci(&d.digest)?;
            let blob = ctx.fetcher.blob_with(&d.digest, &url, &headers, Some(expected)).await?;
            Ok::<_, anyhow::Error>((d.digest.trim_start_matches("sha256:").to_string(), blob.path))
        });
        blobs.extend(futures::future::try_join_all(futs).await?);
    }
    for l in layers {
        blobs.push((l.digest.hex(), l.path.clone()));
    }
    let mut desc = serde_json::json!({
        "mediaType": layerpack_oci::image::MT_OCI_MANIFEST,
        "digest": a.manifest_digest,
        "size": a.manifest.len(),
    });
    if let Some(t) = &ctx.opts.target {
        desc["annotations"] = serde_json::json!({ "org.opencontainers.image.ref.name": t.tag.clone().unwrap_or_else(|| "latest".into()), "io.containerd.image.name": t.to_string() });
    }
    let index =
        serde_json::json!({ "schemaVersion": 2, "mediaType": layerpack_oci::image::MT_OCI_INDEX, "manifests": [desc] });
    // Docker without the containerd image store reads this file and not index.json.
    let docker = serde_json::json!([{
        "Config": format!("blobs/{}", a.config_digest.replace(':', "/")),
        "RepoTags": ctx.opts.target.as_ref().map(|t| vec![t.to_string()]),
        "Layers": blobs.iter().map(|(hex, _)| format!("blobs/sha256/{hex}")).collect::<Vec<_>>(),
    }]);
    let manifest = a.manifest.clone();
    let config = a.config.clone();
    let manifest_hex = a.manifest_digest.trim_start_matches("sha256:").to_string();
    let config_hex = a.config_digest.trim_start_matches("sha256:").to_string();
    let out = out.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<()> {
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = out.with_extension("tmp");
        let file = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&tmp)?);
        let mut tw = TarWriter::new(file);
        tw.dir("blobs", 0o755)?;
        tw.dir("blobs/sha256", 0o755)?;
        tw.file_bytes("oci-layout", 0o644, br#"{"imageLayoutVersion":"1.0.0"}"#)?;
        tw.file_bytes("index.json", 0o644, serde_json::to_vec(&index)?.as_slice())?;
        tw.file_bytes("manifest.json", 0o644, serde_json::to_vec(&docker)?.as_slice())?;
        tw.file_bytes(&format!("blobs/sha256/{manifest_hex}"), 0o644, &manifest)?;
        tw.file_bytes(&format!("blobs/sha256/{config_hex}"), 0o644, &config)?;
        let mut seen = std::collections::HashSet::new();
        for (hex, path) in blobs {
            if !seen.insert(hex.clone()) {
                continue;
            }
            let mut f = std::fs::File::open(&path).with_context(|| format!("opening blob {}", path.display()))?;
            let size = f.metadata()?.len();
            tw.file_reader(&format!("blobs/sha256/{hex}"), 0o644, size, &mut f)?;
        }
        let mut w = tw.finish()?;
        std::io::Write::flush(&mut w)?;
        drop(w);
        std::fs::rename(&tmp, &out)?;
        Ok(())
    })
    .await??;
    Ok(())
}

const NFT_CACHE_HOOK: &str = include_str!("nft-cache.js");

fn manifests_hash(root: &serde_json::Value, workspaces: &[(String, serde_json::Value)]) -> String {
    let mut text = root.to_string();
    for (dir, manifest) in workspaces {
        text.push('\0');
        text.push_str(dir);
        text.push('\0');
        text.push_str(&manifest.to_string());
    }
    layerpack_store::sha256_bytes(text.as_bytes()).hex()
}

fn nm_reuse_key(step_hash: &str, versions: &[String], unlocked: Option<&str>) -> String {
    let key = format!("{} {step_hash} {}", env!("CARGO_PKG_VERSION"), versions.join(" "));
    match unlocked {
        Some(manifests) => format!("{key} manifests:{manifests}"),
        None => key,
    }
}

fn shared_layer(from: &LayerFrom, deps: &[Out]) -> bool {
    let unlocked = deps
        .iter()
        .any(|o| matches!(o, Out::Npm(state) if state.unlocked.is_some()));
    match from {
        LayerFrom::NodeModules { .. } => !unlocked,
        LayerFrom::Tool { .. } | LayerFrom::ToolTree { .. } | LayerFrom::Inline { .. } => true,
        _ => false,
    }
}

fn layer_cache_key(ctx: &Arc<Ctx>, step: &Step, from: &LayerFrom) -> Option<String> {
    if !shared_layer(from, &ctx.dep_outputs(step)) {
        return None;
    }
    let mut versions: Vec<String> = ctx
        .dep_outputs(step)
        .into_iter()
        .filter_map(|o| {
            if let Out::Tool(t) = o {
                Some(format!("{}={}", t.name, t.version))
            } else {
                None
            }
        })
        .collect();
    versions.sort();
    let o = ctx.opts.layer;
    // The release salts it like the node_modules reuse key: the files of a node-modules layer come from the install
    // plan, which a newer Layerpack may compute differently for the same step.
    let text = format!(
        "v1 {} {} {:?} {} {} {}",
        env!("CARGO_PKG_VERSION"),
        step.hash,
        o.compression,
        o.level,
        versions.join(","),
        step.id
    );
    Some(layerpack_store::sha256_bytes(text.as_bytes()).hex())
}

/// A step that mounts nothing of the build tree has a key when everything it reads has one: the image, its command
/// and variables, its tools and the files of the steps under it. Layerpack's own package steps also change with the
/// week, so a rebuild days later gets the security updates.
fn keyed_step(ctx: &Ctx, step: &Step, image: &str, env: &BTreeMap<String, String>, tools: &[String]) -> Option<Keyed> {
    let Action::ImageRun {
        mount_app: false,
        after,
        lowers,
        ..
    } = &step.action
    else {
        return None;
    };
    ctx.cache.as_ref()?;
    let mut under = Vec::new();
    for prev in after.iter().chain(lowers) {
        match ctx.get(prev) {
            Out::Kept(kept) => under.push(kept.id.clone()),
            _ => return None,
        }
    }
    let whole = runs_under(&ctx.plan, &step.id);
    let layers = layers_of(&ctx.plan, &step.id);
    if !whole && layers.is_empty() {
        return None;
    }
    let custom = ctx
        .plan
        .facts
        .get("custom-steps")
        .is_some_and(|ids| ids.split(' ').any(|id| id == step.id));
    let week = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() / (7 * 24 * 3600));
    let key = crate::keep::step_key(&crate::keep::StepInputs {
        image,
        step: &step.hash,
        env,
        tools,
        under: &under,
        week: (!custom).then_some(week),
    });
    let o = ctx.opts.layer;
    let layers = layers
        .iter()
        .map(|l| {
            let text = format!("{key} {} {:?} {}", l.hash, o.compression, o.level);
            (l.id.clone(), layerpack_store::sha256_bytes(text.as_bytes()).hex())
        })
        .collect();
    Some(Keyed { key, whole, layers })
}

async fn load_keyed(ctx: &Arc<Ctx>, step: &Step, keyed: &Keyed) -> Option<Out> {
    let blob = match keyed.whole {
        true => Some(load_kept(ctx, "step", &step.id, &keyed.key).await?),
        false => None,
    };
    let mut ready = HashMap::new();
    for (id, key) in &keyed.layers {
        ready.insert(id.clone(), load_kept(ctx, "system", id, key).await?);
    }
    let Some(blob) = blob else {
        return Some(Out::Layers(Arc::new(ready)));
    };
    let base = ctx.work.join(format!("run-{}", step.id));
    match unpack_kept(&base, blob.clone()).await {
        Ok(bytes) => layerpack_events::log(
            &step.id,
            format!("{:.1} MB of the previous build unpacked", bytes as f64 / 1e6),
        ),
        Err(e) => {
            layerpack_events::log(
                &step.id,
                format!("not reusing the previous build, its files cannot be unpacked: {e:#}"),
            );
            forget_kept(ctx, "step", &step.id);
            for (id, _) in &keyed.layers {
                forget_kept(ctx, "system", id);
            }
            tokio::task::spawn_blocking(move || std::fs::remove_dir_all(base))
                .await
                .ok()?
                .ok();
            return None;
        }
    }
    let mut made = ctx.made.lock().unwrap();
    made.extend(ready.into_iter().map(|(id, layer)| (id, (layer, false))));
    Some(Kept::in_dir(blob.diff_id.hex(), base.join("upper")))
}

fn layers_of<'a>(plan: &'a Plan, id: &str) -> Vec<&'a Step> {
    plan.steps
        .iter()
        .filter(|s| matches!(&s.action, Action::Layer { from: LayerFrom::Upper { step: from, .. }, .. } if from == id))
        .collect()
}

async fn upper_layer(
    ctx: &Arc<Ctx>,
    id: &str,
    upper: PathBuf,
    dest: &str,
    include: &[String],
    exclude: &[String],
) -> Result<Layer> {
    let (opts, store, comment) = (ctx.opts.layer, ctx.store.clone(), id.to_string());
    let (dest, include, exclude) = (dest.trim_matches('/').to_string(), include.to_vec(), exclude.to_vec());
    tokio::task::spawn_blocking(move || {
        let mut b = layer::LayerBuilder::new(&store, &comment, opts)?;
        source::stream_upper(&upper, &dest, &include, &exclude, &mut b)?;
        b.finish()
    })
    .await?
}

fn runs_under(plan: &Plan, id: &str) -> bool {
    plan.steps.iter().any(|s| {
        matches!(&s.action, Action::ImageRun { after, lowers, .. }
            if after.as_deref() == Some(id) || lowers.iter().any(|l| l == id))
    })
}

fn drop_volatile(upper: &Path) -> Result<()> {
    let dir = Dir::open(upper)?;
    for name in ["tmp", "run"] {
        dir.remove_all(name)?;
    }
    Ok(())
}

async fn keep_step(ctx: &Arc<Ctx>, step: &Step, keyed: Keyed, upper: PathBuf) -> Result<Out> {
    ctx.system_layers.lock().unwrap().extend(keyed.layers);
    if !keyed.whole {
        return Ok(Out::Upper(upper));
    }
    let store = ctx.store.clone();
    let (dir, comment) = (upper.clone(), step.id.clone());
    let packed =
        tokio::task::spawn_blocking(move || crate::keep::pack_upper(&store, &dir, &comment, crate::keep::LIMITS))
            .await?;
    match packed {
        Ok(blob) => {
            save_kept(ctx, "step", &step.id, &keyed.key, &blob);
            Ok(Kept::in_dir(blob.diff_id.hex(), upper))
        }
        Err(e) => {
            layerpack_events::log(&step.id, format!("not kept for the next build: {e:#}"));
            Ok(Out::Upper(upper))
        }
    }
}

async fn unpack_kept(base: &Path, blob: Layer) -> Result<u64> {
    std::fs::create_dir(base).with_context(|| format!("creating {}", base.display()))?;
    let to = base.join("upper");
    tokio::task::spawn_blocking(move || {
        let packed = layerpack_oci::unpack::open_layer(&blob.path, &blob.media_type)?;
        layerpack_oci::unpack::unpack_for_overlay(packed, &to)
    })
    .await?
}

fn upper_dir(ctx: &Ctx, id: &str) -> Result<PathBuf> {
    match ctx.get(id) {
        Out::Upper(dir) => Ok(dir),
        Out::Kept(kept) => Ok(kept.dir.clone()),
        _ => bail!("step {id} has no filesystem output"),
    }
}

fn forget_kept(ctx: &Ctx, kind: &str, id: &str) {
    let Some(cache) = &ctx.cache else { return };
    let name = format!("{kind}-{}", crate::cache::sanitize_key(id));
    for file in [format!("{name}.json"), format!("{name}.blob")] {
        let _ = cache.root.remove_file(&file);
    }
}

fn sweep_kept(cache: &AppCache, plan: &Plan) {
    for name in cache.root.entries().unwrap_or_default() {
        let name = name.to_string_lossy().into_owned();
        let id = name
            .strip_suffix(".json")
            .or_else(|| name.strip_suffix(".blob"))
            .and_then(|stem| stem.strip_prefix("step-").or_else(|| stem.strip_prefix("system-")));
        if id.is_some_and(|id| plan.step(id).is_none()) {
            let _ = cache.root.remove_file(&name);
        }
    }
}

/// The app's build steps can write in its cache, so a file there may be a link to another app's: these never follow one.
pub(crate) fn open_in_cache(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

pub(crate) fn create_in_cache(path: &Path) -> std::io::Result<std::fs::File> {
    let _ = std::fs::remove_file(path);
    std::fs::File::options().write(true).create_new(true).open(path)
}

async fn load_kept(ctx: &Arc<Ctx>, kind: &str, id: &str, key: &str) -> Option<Layer> {
    let dir = ctx.cache.as_ref()?.dir.clone();
    let name = format!("{kind}-{}", crate::cache::sanitize_key(id));
    let record = open_in_cache(&dir.join(format!("{name}.json"))).ok()?;
    let read = serde_json::from_reader::<_, serde_json::Value>(record)
        .ok()
        .and_then(|v| Some((v["key"].as_str()?.to_string(), layer_from_json(&v, PathBuf::new())?)));
    let Some((recorded, mut layer)) = read else {
        layerpack_events::log(id, "not reusing the previous build: its record cannot be read");
        forget_kept(ctx, kind, id);
        return None;
    };
    if recorded != key {
        return None;
    }
    layer.comment = id.to_string();
    let store = ctx.store.clone();
    let blob = dir.join(format!("{name}.blob"));
    let limits = crate::keep::LIMITS;
    let checked = tokio::task::spawn_blocking(move || -> Result<Layer> {
        let mut file = open_in_cache(&blob)?;
        if layer.size > limits.packed
            || layer.uncompressed_size > limits.unpacked
            || file.metadata()?.len() != layer.size
        {
            bail!("its size is not the recorded one, or is over the limit");
        }
        // The store checks the digest while it takes the file.
        layer.path = store
            .put_reader("kept step", &mut file, Some(layer.digest.clone()))?
            .path;
        check_kept_layer(&layer)?;
        Ok(layer)
    })
    .await
    .unwrap_or_else(|e| Err(anyhow!("{e}")));
    match checked {
        Ok(layer) => Some(layer),
        Err(e) => {
            layerpack_events::log(id, format!("not reusing the previous build: {e:#}"));
            forget_kept(ctx, kind, id);
            None
        }
    }
}

fn check_kept_layer(layer: &Layer) -> Result<()> {
    use layerpack_oci::layer::{MT_OCI_LAYER_GZIP, MT_OCI_LAYER_TAR, MT_OCI_LAYER_ZSTD};
    let file = std::fs::File::open(&layer.path)?;
    if file.metadata()?.len() != layer.size {
        bail!("its size is not the recorded one");
    }
    let file = std::io::BufReader::with_capacity(1 << 20, file);
    let plain: Box<dyn std::io::Read> = match layer.media_type.as_str() {
        MT_OCI_LAYER_ZSTD => Box::new(zstd::stream::read::Decoder::new(file)?),
        MT_OCI_LAYER_GZIP => Box::new(flate2::read::MultiGzDecoder::new(file)),
        MT_OCI_LAYER_TAR => Box::new(file),
        other => bail!("unknown layer type {other:?}"),
    };
    let mut hashed = layerpack_store::HashingReader::new(plain, layerpack_store::Algo::Sha256);
    layerpack_oci::layer::verify_unique_paths(MT_OCI_LAYER_TAR, &mut hashed)?;
    std::io::copy(&mut hashed, &mut std::io::sink())?;
    let (diff_id, size, _) = hashed.finish();
    if diff_id != layer.diff_id || size != layer.uncompressed_size {
        bail!("its content is not the recorded one");
    }
    Ok(())
}

fn save_kept(ctx: &Ctx, kind: &str, id: &str, key: &str, layer: &Layer) {
    let Some(cache) = &ctx.cache else { return };
    let name = format!("{kind}-{}", crate::cache::sanitize_key(id));
    let mut v = layer_json(layer);
    v["key"] = key.into();
    let save = || -> Result<()> {
        if layer.size > crate::keep::LIMITS.packed {
            bail!("it is larger than {} GiB", crate::keep::LIMITS.packed >> 30);
        }
        let _ = std::fs::remove_file(cache.dir.join(format!("{name}.json")));
        let mut blob = create_in_cache(&cache.dir.join(format!("{name}.blob")))?;
        std::io::copy(&mut std::fs::File::open(&layer.path)?, &mut blob)?;
        serde_json::to_writer(create_in_cache(&cache.dir.join(format!("{name}.json")))?, &v)?;
        Ok(())
    };
    if let Err(e) = save() {
        layerpack_events::log(id, format!("not kept for the next build: {e:#}"));
    }
}

fn layer_from_json(v: &serde_json::Value, path: PathBuf) -> Option<Layer> {
    Some(Layer {
        digest: layerpack_store::Integrity::parse_oci(v["digest"].as_str()?).ok()?,
        diff_id: layerpack_store::Integrity::parse_oci(v["diff_id"].as_str()?).ok()?,
        size: v["size"].as_u64()?,
        uncompressed_size: v["uncompressed_size"].as_u64()?,
        media_type: v["media_type"].as_str()?.to_string(),
        path,
        comment: v["comment"].as_str().unwrap_or("").to_string(),
    })
}

fn layer_json(l: &Layer) -> serde_json::Value {
    serde_json::json!({
        "digest": l.digest.to_oci(),
        "diff_id": l.diff_id.to_oci(),
        "size": l.size,
        "uncompressed_size": l.uncompressed_size,
        "media_type": l.media_type,
        "comment": l.comment,
    })
}

fn load_cached_layer(ctx: &Arc<Ctx>, key: &str) -> Option<Layer> {
    let text = std::fs::read_to_string(ctx.opts.home.join("layer-cache").join(format!("{key}.json"))).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let mut layer = layer_from_json(&v, PathBuf::new())?;
    layer.path = ctx.store.get(&layer.digest)?.path;
    crate::gc::touch(&layer.path);
    Some(layer)
}

fn save_cached_layer(ctx: &Arc<Ctx>, key: &str, l: &Layer) {
    let dir = ctx.opts.home.join("layer-cache");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let v = layer_json(l);
    let tmp = dir.join(format!("{key}.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, v.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, dir.join(format!("{key}.json")));
    }
}

async fn github_latest_tag(repo: &str) -> Result<String> {
    let url = format!("https://github.com/{repo}/releases/latest");
    layerpack_fetch::ensure_tls();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    layerpack_events::add_request();
    let resp = client.get(&url).send().await?;
    let loc = resp
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| anyhow!("{url} did not redirect to a release"))?;
    Ok(loc.rsplit('/').next().unwrap_or("").to_string())
}

fn tree_layer(
    store: &Store,
    comment: &str,
    opts: LayerOptions,
    src: &Path,
    dest: &str,
    items: &[(String, String)],
    through_links: bool,
) -> Result<Layer> {
    use layerpack_store::nofollow::Kind;
    use std::os::unix::fs::PermissionsExt;
    let tree = layerpack_store::nofollow::Root::open(src).with_context(|| format!("opening {}", src.display()))?;
    let mut b = layer::LayerBuilder::new(store, comment, opts)?;
    let mut written = std::collections::HashSet::new();
    let mut folders = |tw: &mut TarWriter<Vec<u8>>, path: &str| -> Result<()> {
        for d in source::ancestors(path) {
            if written.insert(d.clone()) {
                tw.dir(&d, 0o755)?;
            }
        }
        Ok(())
    };
    let mut head = TarWriter::new(Vec::new());
    folders(&mut head, dest)?;
    std::io::Write::write_all(&mut b, head.get_mut())?;
    let covered = |at: usize, to: &str| {
        items.iter().enumerate().any(|(other, (_, over))| {
            other != at && (to.starts_with(&format!("{over}/")) || (to == over && other < at))
        })
    };
    for (at, (from, to)) in items.iter().enumerate() {
        if covered(at, to) {
            continue;
        }
        let from = clean_relative(from)?;
        let prefix = if dest.is_empty() {
            to.clone()
        } else {
            format!("{dest}/{to}")
        };
        let parent = Path::new(&prefix)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let inside = if through_links {
            if !src.join(from).exists() {
                continue;
            }
            tree.resolve(from)
                .with_context(|| format!("{from} must stay inside the build directory"))?
        } else {
            match tree.dir().kind(from) {
                Ok(Some(Kind::File | Kind::Dir)) => PathBuf::from(from),
                Ok(Some(Kind::Symlink)) => {
                    let target = std::fs::read_link(src.join(from))?;
                    let mut tw = TarWriter::new(Vec::new());
                    folders(&mut tw, &parent)?;
                    tw.symlink(&prefix, &target.to_string_lossy())?;
                    std::io::Write::write_all(&mut b, tw.get_mut())?;
                    continue;
                }
                Ok(_) => continue,
                Err(_) => {
                    layerpack_events::log(comment, format!("{from} is behind a link and is not taken"));
                    continue;
                }
            }
        };
        let root = src.join(&inside);
        let mut tw = TarWriter::new(Vec::new());
        if root.is_file() {
            folders(&mut tw, &parent)?;
            let mut f = tree
                .dir()
                .open_file(&inside)
                .with_context(|| format!("opening {}", root.display()))?;
            let meta = f.metadata()?;
            let mode = if meta.permissions().mode() & 0o111 != 0 {
                0o755
            } else {
                0o644
            };
            tw.file_reader(&prefix, mode, meta.len(), &mut f)?;
            std::io::Write::write_all(&mut b, tw.get_mut())?;
            continue;
        }
        let entries = source::walk(&root, &Ignore::new(&[]))?;
        folders(&mut tw, &prefix)?;
        std::io::Write::write_all(&mut b, tw.get_mut())?;
        source::stream_tree_into(&root, &entries, &prefix, false, &mut b)?;
    }
    b.finish()
}

async fn build_layer(ctx: &Arc<Ctx>, step: &Step, dest: &str, from: &LayerFrom) -> Result<Layer> {
    let opts = ctx.opts.layer;
    let store = ctx.store.clone();
    let comment = step.id.clone();
    let dest = dest.trim_matches('/').to_string();
    let date = match step.id == SITE_LAYER {
        true => source_date(&ctx.opts.env)?,
        false => None,
    };
    if step.id == SITE_LAYER && date.is_none() {
        layerpack_events::log(
            &step.id,
            "no date in SOURCE_DATE_EPOCH: the files carry none, and the site sends no ETag or Last-Modified",
        );
    }
    match from {
        LayerFrom::AppSource { exclude } => {
            let app = ctx.opts.app_dir.clone();
            let ex = with_config_excludes(ctx, exclude);
            tokio::task::spawn_blocking(move || {
                let ig = Ignore::load(&app, &ex)?;
                source::dir_layer(&store, &app, &ig, &dest, &comment, opts, date)
            })
            .await?
        }
        LayerFrom::AppSubdir { path, exclude } => {
            let root = ctx.opts.app_dir.join(clean_relative(path)?);
            if !root.exists() {
                bail!("{} does not exist", root.display());
            }
            contained(&ctx.opts.app_dir, &root)?;
            let ex = exclude.clone();
            tokio::task::spawn_blocking(move || {
                let ig = Ignore::new(&ex);
                source::dir_layer(&store, &root, &ig, &dest, &comment, opts, date)
            })
            .await?
        }
        LayerFrom::WorkDir { path, exclude } => {
            let (base, root) = if path == "." {
                (ctx.src.clone(), ctx.src.clone())
            } else if let Some(rest) = path.strip_prefix("@work/") {
                (ctx.work.clone(), ctx.work.join(clean_relative(rest)?))
            } else {
                (ctx.src.clone(), ctx.src.join(clean_relative(path)?))
            };
            let pass = ctx.gates.enter(&gate_tree(ctx, &root), Party::Layerpack).await;
            if !root.exists() {
                bail!("build output {} does not exist", root.display());
            }
            contained(&base, &root)?;
            let ex = exclude.clone();
            pass.hold(move || {
                let ig = Ignore::new(&ex);
                source::dir_layer(&store, &root, &ig, &dest, &comment, opts, date)
            })
            .await?
        }
        LayerFrom::Paths { items } => {
            let (src, items) = (ctx.src.clone(), items.clone());
            let pass = ctx.gates.enter(&ctx.src, Party::Layerpack).await;
            pass.hold(move || tree_layer(&store, &comment, opts, &src, &dest, &items, true))
                .await?
        }
        LayerFrom::Outputs { items } => {
            let src = ctx.src.clone();
            let items: Vec<(String, String)> = items.iter().map(|p| (p.clone(), format!("app/{p}"))).collect();
            let pass = ctx.gates.enter(&ctx.src, Party::Layerpack).await;
            pass.hold(move || tree_layer(&store, &comment, opts, &src, &dest, &items, false))
                .await?
        }
        LayerFrom::WorkFile { path, mode } => {
            let file = PathBuf::from(ctx.subst(path));
            if std::fs::symlink_metadata(&file).is_ok_and(|m| !m.is_file()) {
                bail!("{} is not a regular file", file.display());
            }
            let mut bases = vec![ctx.work.clone(), ctx.src.clone()];
            if let Some(c) = &ctx.cache {
                bases.push(c.dir.clone());
            }
            let mut f = open_work_file(&bases, &file)?;
            let mode = *mode;
            tokio::task::spawn_blocking(move || {
                let mut tw = TarWriter::new(layer::LayerBuilder::new(&store, &comment, opts)?);
                let parent = Path::new(&dest)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                for d in source::ancestors(&parent) {
                    tw.dir(&d, 0o755)?;
                }
                let size = f.metadata()?.len();
                tw.file_reader(&dest, mode, size, &mut f)?;
                tw.into_inner().finish()
            })
            .await?
        }
        LayerFrom::Tool { tool, files } => {
            let t = ctx
                .tools()
                .into_iter()
                .find(|t| &t.name == tool)
                .ok_or_else(|| anyhow!("toolchain {tool} not installed"))?;
            let files = files.clone();
            tokio::task::spawn_blocking(move || {
                let mut tw = TarWriter::new(layer::LayerBuilder::new(&store, &comment, opts)?);
                let mut dirs = std::collections::BTreeSet::new();
                for (_, to) in &files {
                    let full = if dest.is_empty() {
                        to.clone()
                    } else {
                        format!("{dest}/{to}")
                    };
                    let parent = Path::new(&full)
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    for d in source::ancestors(&parent) {
                        dirs.insert(d);
                    }
                }
                for d in &dirs {
                    tw.dir(d, 0o755)?;
                }
                for (from, to) in &files {
                    let full = if dest.is_empty() {
                        to.clone()
                    } else {
                        format!("{dest}/{to}")
                    };
                    let src = t.root.join(from);
                    // `bunx` is a link to `bun`: a second copy would weigh as much as the first.
                    if let Ok(target) = std::fs::read_link(&src)
                        && let Some(target) = target.to_str().filter(|t| files.iter().any(|(_, to)| to == t))
                    {
                        tw.symlink(&full, target)?;
                        continue;
                    }
                    let mut f = std::fs::File::open(&src).with_context(|| format!("opening {}", src.display()))?;
                    let size = f.metadata()?.len();
                    tw.file_reader(&full, 0o755, size, &mut f)?;
                }
                tw.into_inner().finish()
            })
            .await?
        }
        LayerFrom::Upper {
            step: from_step,
            include,
            exclude,
        } => {
            let upper = upper_dir(ctx, from_step)?;
            upper_layer(ctx, &comment, upper, &dest, include, exclude).await
        }
        LayerFrom::ToolTree { tool } => {
            let t = ctx
                .tools()
                .into_iter()
                .find(|t| &t.name == tool)
                .ok_or_else(|| anyhow!("toolchain {tool} not installed"))?;
            tokio::task::spawn_blocking(move || {
                let entries = source::walk(
                    &t.root,
                    &Ignore::new(&[".layerpack-complete".into(), ".layerpack-std-*".into()]),
                )?;
                let mut b = layer::LayerBuilder::new(&store, &comment, opts)?;
                source::stream_tree_into(&t.root, &entries, &dest, true, &mut b)?;
                b.finish()
            })
            .await?
        }
        LayerFrom::NodeShim => {
            let base = ctx.base().map(|b| b.reference.to_string()).unwrap_or_default();
            let shell = base.contains("/distroless/");
            let node = base.contains("/distroless/nodejs");
            tokio::task::spawn_blocking(move || {
                let mut tw = TarWriter::new(Vec::new());
                if shell {
                    tw.symlink("bin/sh", "/busybox/sh")?;
                    tw.symlink("usr/bin/env", "/busybox/env")?;
                }
                if node {
                    tw.dir("usr/local", 0o755)?;
                    tw.dir("usr/local/bin", 0o755)?;
                    tw.symlink("usr/local/bin/node", "/nodejs/bin/node")?;
                }
                layer::from_fragments(&store, &comment, vec![std::mem::take(tw.get_mut())], opts)
            })
            .await?
        }
        LayerFrom::Inline { files } => {
            let files = files.clone();
            tokio::task::spawn_blocking(move || {
                let mut tw = TarWriter::new(Vec::new());
                for d in source::ancestors(&dest) {
                    tw.dir(&d, 0o755)?;
                }
                for (name, content) in &files {
                    let p = if dest.is_empty() {
                        name.clone()
                    } else {
                        format!("{dest}/{name}")
                    };
                    let mode = if name.ends_with(".sh") { 0o755 } else { 0o644 };
                    tw.file_bytes(&p, mode, content.as_bytes())?;
                }
                layer::from_fragments(&store, &comment, vec![std::mem::take(tw.get_mut())], opts)
            })
            .await?
        }
        LayerFrom::Image { image, include } => {
            let named = repo_image(image, &ctx.opts.env)?;
            let resolved = ctx.registry.resolve(&named, &ctx.opts.platform).await?;
            let (layers, _) = resolved_rootfs(ctx, &resolved).await?;
            let include = include.clone();
            let image = image.clone();
            tokio::task::spawn_blocking(move || {
                let mut b = layer::LayerBuilder::new(&store, &comment, opts)?;
                let ig = Ignore::new(&[".wh.*".into(), "**/.wh.*".into()]);
                for path in &include {
                    let rel = clean_relative(path.trim_matches('/'))?;
                    let target = if dest.is_empty() {
                        rel.to_string()
                    } else {
                        format!("{dest}/{rel}")
                    };
                    let found: Vec<PathBuf> = layers
                        .iter()
                        .filter(|l| !symlink_on_the_way(l, rel))
                        .map(|l| l.join(rel))
                        .filter(|p| std::fs::symlink_metadata(p).is_ok())
                        .collect();
                    if found.is_empty() {
                        bail!("{rel} not found in {image}");
                    }
                    let mut head = TarWriter::new(Vec::new());
                    let parent = Path::new(&target)
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    for d in source::ancestors(&parent) {
                        head.dir(&d, 0o755)?;
                    }
                    std::io::Write::write_all(&mut b, head.get_mut())?;
                    for p in found {
                        let meta = std::fs::symlink_metadata(&p)?;
                        let mut tw = TarWriter::new(Vec::new());
                        if meta.file_type().is_symlink() {
                            tw.symlink(&target, &std::fs::read_link(&p)?.to_string_lossy())?;
                            std::io::Write::write_all(&mut b, tw.get_mut())?;
                        } else if meta.is_file() {
                            use std::os::unix::fs::PermissionsExt;
                            let mut f = std::fs::File::open(&p)?;
                            tw.file_reader(&target, meta.permissions().mode() & 0o7777, meta.len(), &mut f)?;
                            std::io::Write::write_all(&mut b, tw.get_mut())?;
                        } else {
                            let entries = source::walk(&p, &ig)?;
                            source::stream_tree_into(&p, &entries, &target, true, &mut b)?;
                        }
                    }
                }
                b.finish()
            })
            .await?
        }
        LayerFrom::NodeModules { .. } => {
            let state = ctx
                .dep_outputs(step)
                .into_iter()
                .find_map(|o| if let Out::Npm(s) = o { Some(s) } else { None })
                .ok_or_else(|| anyhow!("node_modules layer without fetched packages"))?;
            tokio::task::spawn_blocking(move || {
                let mut b = layer::LayerBuilder::new(&store, &comment, opts)?;
                layerpack_npm::install::stream_node_modules(
                    &state.plan,
                    &state.tarballs,
                    &dest,
                    |_| true,
                    &mut |frag| {
                        std::io::Write::write_all(&mut b, &frag)?;
                        Ok(())
                    },
                )?;
                b.finish()
            })
            .await?
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_files_never_follow_links() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, other) = (tmp.path().join("mine"), tmp.path().join("other"));
        std::fs::write(&other, "of another app").unwrap();
        std::os::unix::fs::symlink(&other, &mine).unwrap();
        assert!(open_in_cache(&mine).is_err());
        std::io::Write::write_all(&mut create_in_cache(&mine).unwrap(), b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "of another app");
        assert_eq!(std::fs::read_to_string(&mine).unwrap(), "new");
        assert!(open_in_cache(&mine).is_ok());
    }

    #[test]
    fn a_pipe_in_the_cache_does_not_hang_the_build() {
        let tmp = tempfile::tempdir().unwrap();
        let pipe = tmp.path().join("src.times");
        let path = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("main.rs"), "fn main() {}").unwrap();
        crate::source::keep_times(&src, &pipe).unwrap();
        assert!(std::fs::read_to_string(&pipe).unwrap().contains("main.rs"));
    }

    #[test]
    fn patch_package_file_names() {
        for (file, spec) in [
            ("ms+2.1.3.patch", "ms@2.1.3"),
            ("@scope+name+1.0.0-rc.1.patch", "@scope/name@1.0.0-rc.1"),
            ("outer++@s+inner+4.5.6.patch", "@s/inner@4.5.6"),
            ("ms+2.1.3+001+reason.patch", "ms@2.1.3"),
        ] {
            assert_eq!(patch_package_spec(file).as_deref(), Some(spec));
        }
        assert_eq!(patch_package_spec("README.md"), None);
    }

    #[test]
    fn toolchain_versions_cannot_leave_the_toolchains_dir() {
        let home = Path::new("/h");
        assert_eq!(
            toolchain_dir(home, "yarn-berry-4.1.0").unwrap(),
            PathBuf::from("/h/toolchains/yarn-berry-4.1.0")
        );
        assert!(toolchain_dir(home, "yarn-berry-../../../../4.1.0").is_err());
        assert!(toolchain_dir(home, "mise-v1/../../x").is_err());
        let dest = home.join("toolchains/node-22.1.0");
        assert_ne!(staging(&dest), staging(&dest));
    }

    #[test]
    fn private_hosts_include_ipv4_embedded_in_ipv6() {
        for h in [
            "169.254.169.254",
            "[::ffff:169.254.169.254]",
            "[::ffff:a9fe:a9fe]",
            "[64:ff9b::a9fe:a9fe]",
            "[::ffff:10.0.0.5]",
            "localhost",
            "[fd00::1]",
        ] {
            assert!(private_host(h), "{h}");
        }
        for h in [
            "registry.npmjs.org",
            "8.8.8.8",
            "[64:ff9b::808:808]",
            "[2606:4700::1111]",
        ] {
            assert!(!private_host(h), "{h}");
        }
        assert!(check_fetch_url("GOPROXY", "https://[::ffff:169.254.169.254]/").is_err());
        assert!(check_fetch_url("GOPROXY", "http://proxy.example.com").is_err());
        assert!(check_fetch_url("GOPROXY", "https://proxy.golang.org").is_ok());
        assert!(check_fetch_url("GOPROXY", "https://localhost./").is_err());
        assert!(check_fetch_url("GOPROXY", "https://proxy.internal.:8443/").is_err());
    }

    #[test]
    fn shared_step_errors_keep_the_command_class() {
        use std::os::unix::process::ExitStatusExt;
        let failed = layerpack_exec::CommandFailed::new(
            &["/bin/sh".into(), "-c".into(), "vite build".into()],
            std::process::ExitStatus::from_raw(1 << 8),
            vec!["FATAL ERROR: JavaScript heap out of memory".into()],
        );
        let original = anyhow::Error::new(failed).context("step build (run vite build)");
        let text = format!("{original:#}");
        let shared = anyhow::Error::new(StepError(Arc::new(original)));
        assert_eq!(format!("{shared:#}"), text);
        assert_eq!(crate::errors::classify(&shared), crate::errors::ErrorClass::User);
    }

    #[test]
    fn app_files_behind_symlinks_out_of_the_app_are_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(tmp.path().join("secret.json"), br#"{"auths":{}}"#).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("secret.json"), app.join("package-lock.json")).unwrap();
        let opts = InstallOptions {
            include_dev: true,
            include_optional: true,
            platform: Default::default(),
        };
        let err = install_plan_for("npm", &app, "package-lock.json", &opts).unwrap_err();
        assert_eq!(
            crate::errors::classify(&err),
            crate::errors::ErrorClass::Config,
            "{err:#}"
        );
        std::fs::write(app.join("ok.lock"), b"x").unwrap();
        assert_eq!(read_app_file(&app, "ok.lock").unwrap(), b"x");
    }

    #[test]
    fn yarn2_pins_cover_the_default_and_parse() {
        assert!(YARN2_SHA256.iter().any(|(v, _)| *v == "2.4.3"));
        for (_, sha) in YARN2_SHA256 {
            layerpack_store::Integrity::parse_oci(&format!("sha256:{sha}")).unwrap();
        }
    }

    #[test]
    fn npm_lock_sync_is_judged_from_the_single_parse() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path();
        let opts = InstallOptions {
            include_dev: false,
            include_optional: true,
            platform: Default::default(),
        };
        let plan = |lock: &str| {
            std::fs::write(app.join("package-lock.json"), lock).unwrap();
            locked_plan("npm", app, "package-lock.json", &opts, &[], &[])
        };
        std::fs::write(app.join("package.json"), r#"{"dependencies":{"a":"^1.0.0"}}"#).unwrap();
        let a = r#""node_modules/a":{"version":"1.0.0","resolved":"https://r/a.tgz","integrity":"sha512-M82xg3uZnE836u68o/DpLtSQjxHUoYkuK82v4psznrFjZO3msYD6qb/wAhGD9KdkO/puwfnDhOc9imA3NDrp9g=="}"#;
        let synced = plan(&format!(
            r#"{{"lockfileVersion":3,"packages":{{"":{{"dependencies":{{"a":"^1.0.0"}}}},{a}}}}}"#
        ));
        assert_eq!(synced.unwrap().unwrap().packages.len(), 1);
        let stale = plan(&format!(
            r#"{{"lockfileVersion":3,"packages":{{"":{{"dependencies":{{"a":"^0.9.0"}}}},{a}}}}}"#
        ));
        assert!(stale.unwrap().is_none());
        // Not lockfile-shaped: ignored when out of sync, an error otherwise.
        assert!(plan(r#"{"packages":{"":{"dependencies":{"a":1}}}}"#).unwrap().is_none());
        assert!(plan(r#"{"packages":{"":{"dependencies":{"a":"^1.0.0"}},"x":{"dependencies":{"b":1}}}}"#).is_err());
        assert!(plan("not json").is_err());
    }

    #[test]
    fn node_modules_restore_stays_inside_src() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cache");
        std::fs::create_dir_all(dir.join("nm-prev/0")).unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let cache = Dir::open(&dir).unwrap();
        std::fs::write(dir.join("nm-prev/.key"), "k").unwrap();
        std::fs::write(dir.join("nm-prev/.list"), "0\t../escape/node_modules").unwrap();
        assert!(!restore_node_modules(&cache, "k"));
        assert!(!tmp.path().join("escape").exists());
        std::os::unix::fs::symlink(tmp.path(), dir.join("src/pkg")).unwrap();
        std::fs::write(dir.join("nm-prev/.list"), "0\tpkg/node_modules").unwrap();
        assert!(!restore_node_modules(&cache, "k"));
        assert!(!tmp.path().join("node_modules").exists());
        std::fs::write(dir.join("nm-prev/.list"), "0\tweb/node_modules").unwrap();
        assert!(restore_node_modules(&cache, "k"));
        assert!(dir.join("src/web/node_modules").is_dir());
        assert!(!dir.join("nm-prev").exists());
    }

    #[test]
    fn the_node_modules_list_cannot_name_a_path_outside_the_stash() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cache");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(outside.join("keys")).unwrap();
        for index in [
            outside.to_str().unwrap().to_string(),
            "../../outside".to_string(),
            "0/../../../outside".to_string(),
            "link".to_string(),
            "1".to_string(),
            "2".to_string(),
            String::new(),
        ] {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("nm-prev/0")).unwrap();
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("nm-prev/link")).unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("nm-prev/1")).unwrap();
            std::fs::write(dir.join("nm-prev/2"), "a file").unwrap();
            std::fs::write(dir.join("nm-prev/.key"), "k").unwrap();
            std::fs::write(dir.join("nm-prev/.list"), format!("{index}\tnode_modules")).unwrap();
            assert!(!restore_node_modules(&Dir::open(&dir).unwrap(), "k"), "{index:?}");
            assert!(outside.join("keys").is_dir(), "{index:?}");
            assert!(!dir.join("src/node_modules").exists(), "{index:?}");
        }
    }

    #[test]
    fn folders_with_control_characters_are_not_stashed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cache");
        std::fs::create_dir_all(dir.join("src/web/node_modules")).unwrap();
        std::fs::create_dir_all(dir.join("src/a\n/root/.docker\tx/node_modules")).unwrap();
        std::fs::create_dir_all(dir.join("src/b\tc/node_modules")).unwrap();
        assert_eq!(find_node_modules(&dir.join("src")), ["web/node_modules"]);
        std::fs::write(dir.join("nm.key"), "k").unwrap();
        let cache = Dir::open(&dir).unwrap();
        stash_node_modules(&cache, &dir.join("src"));
        assert_eq!(
            std::fs::read_to_string(dir.join("nm-prev/.list")).unwrap(),
            "0\tweb/node_modules"
        );
        assert!(dir.join("nm-prev/0").is_dir());
        assert!(!dir.join("nm.key").exists());
    }

    type Seen = Arc<Mutex<Vec<Cmd>>>;

    struct Recorder {
        seen: Seen,
        during: Box<dyn Fn(&Cmd) + Send + Sync>,
    }

    impl Recorder {
        fn new(during: impl Fn(&Cmd) + Send + Sync + 'static) -> (Arc<Self>, Seen) {
            let seen = Seen::default();
            let exec = Recorder {
                seen: seen.clone(),
                during: Box::new(during),
            };
            (Arc::new(exec), seen)
        }
    }

    impl Executor for Recorder {
        fn name(&self) -> &'static str {
            "recorder"
        }
        fn hermetic(&self) -> bool {
            true
        }
        fn run(&self, cmd: Cmd) -> BoxFuture<'_, Result<layerpack_exec::Output>> {
            Box::pin(async move {
                (self.during)(&cmd);
                self.seen.lock().unwrap().push(cmd);
                Ok(layerpack_exec::Output { tail: vec![] })
            })
        }
    }

    fn test_options(app: &Path, home: &Path, cache_key: Option<&str>) -> BuildOptions {
        let mut env = Env::default();
        match cache_key {
            Some(key) => env.vars.insert("LAYERPACK_CACHE_KEY".into(), key.into()),
            None => env.vars.insert("LAYERPACK_NO_CACHE".into(), "1".into()),
        };
        BuildOptions {
            app_dir: app.to_path_buf(),
            home: home.to_path_buf(),
            target: None,
            env,
            layer: LayerOptions::default(),
            mirrors: vec![],
            concurrency: 2,
            keep_work: true,
            platform: layerpack_oci::image::host_platform(),
            oci_out: None,
        }
    }

    async fn layer_of(app: &Path, home: &Path, id: &str, date: Option<&str>) -> Result<Vec<u8>> {
        let mut b = crate::plan::PlanBuilder::new("site", "staticfile");
        let from = LayerFrom::AppSource { exclude: vec![] };
        let dest = "app/dist".to_string();
        b.step(id, "layer .", Action::Layer { dest, from }, &[]);
        b.plan.image.layers = vec![id.into()];
        let mut opts = test_options(app, home, None);
        opts.layer.compression = layerpack_oci::layer::Compression::None;
        if let Some(date) = date {
            opts.env.vars.insert("LAYERPACK_SOURCE_DATE_EPOCH".into(), date.into());
        }
        let (exec, _) = Recorder::new(|_| {});
        let built = execute(b.finish(), opts, exec).await?;
        Ok(std::fs::read(&built.layers[0].path)?)
    }

    #[tokio::test]
    async fn the_files_of_a_site_carry_the_source_date_and_the_layer_is_the_same_in_every_home() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let app = base.join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("index.html"), "<h1>one</h1>").unwrap();
        let has = |tar: &[u8], text: &str| tar.windows(text.len()).any(|w| w == text.as_bytes());
        let date = Some("1766000000");
        let dated = layer_of(&app, &base.join("1"), SITE_LAYER, date).await.unwrap();
        assert!(has(&dated, " mtime=1766000000."));
        assert_eq!(dated, layer_of(&app, &base.join("2"), SITE_LAYER, date).await.unwrap());
        let undated = layer_of(&app, &base.join("3"), SITE_LAYER, None).await.unwrap();
        assert!(!has(&undated, "mtime="));
        for none in ["0", "1"] {
            let epoch = layer_of(&app, &base.join("4"), SITE_LAYER, Some(none)).await.unwrap();
            assert_eq!(epoch, undated);
        }
        let other = layer_of(&app, &base.join("5"), "layer-app", date).await.unwrap();
        assert_eq!(other, undated);
        for bad in ["yesterday", "-1", "1766000000.5", "8589934592"] {
            let err = layer_of(&app, &base.join("6"), SITE_LAYER, Some(bad))
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains("SOURCE_DATE_EPOCH"), "{err:#}");
            assert_eq!(crate::errors::classify(&err), crate::errors::ErrorClass::Config);
        }
    }

    fn kept_work(home: &Path, plan: &Plan) -> PathBuf {
        let mut kept: Vec<PathBuf> = std::fs::read_dir(home.join("work"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        let work = kept.remove(0);
        let name = work.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(&format!("{}-", &plan.hash[..12])), "{name}");
        work
    }

    fn run_in(cwd: &str) -> Action {
        Action::Run {
            argv: vec!["true".into()],
            env: BTreeMap::new(),
            network: false,
            cwd: cwd.into(),
        }
    }

    fn test_ctx(app: &Path, home: &Path, exec: Arc<dyn Executor>) -> Arc<Ctx> {
        let opts = test_options(app, home, None);
        let store = Arc::new(Store::open(home.join("store")).unwrap());
        let fetcher = Fetcher::new(store.clone(), 2).unwrap();
        let registry = Arc::new(make_registry(fetcher.client().clone(), &[]));
        let work = home.join("work/build");
        let node = home.join("toolchains/node");
        for dir in [&work.join("src"), &work.join("home"), &node.join("bin")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let tool = Out::Tool(Installed {
            name: "node".into(),
            version: "22.1.0".into(),
            bin_dir: node.join("bin"),
            root: node,
            archive: None,
        });
        Arc::new(Ctx {
            cache: None,
            opts,
            plan: crate::plan::PlanBuilder::new("t", "test").finish(),
            src: work.join("src"),
            step_dirs: vec![work.join("home")],
            work,
            store,
            fetcher,
            registry,
            exec,
            out: Mutex::new(HashMap::from([("node".to_string(), tool)])),
            base_copy: Mutex::new(None),
            late: Mutex::new(HashMap::new()),
            system_layers: Mutex::new(HashMap::new()),
            made: Mutex::new(HashMap::new()),
            merged: Mutex::default(),
            gates: Gates::default(),
        })
    }

    #[tokio::test]
    async fn an_install_script_does_not_start_in_a_package_directory_swapped_for_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let (app, home) = (base.join("app"), base.join("home"));
        std::fs::create_dir_all(&app).unwrap();
        let targets = [
            base.join("var-tmp/secrets"),
            base.join("masked/inner"),
            home.join("cache/apps/other/home"),
        ];
        for target in &targets {
            std::fs::create_dir_all(target).unwrap();
            let link_to = target.clone();
            let (exec, seen) = Recorder::new(move |cmd| {
                if cmd.env["npm_lifecycle_event"] == "preinstall" {
                    std::fs::rename(&cmd.cwd, cmd.cwd.with_extension("real")).unwrap();
                    std::os::unix::fs::symlink(&link_to, &cmd.cwd).unwrap();
                }
            });
            let ctx = test_ctx(&app, &home, exec);
            let pkg = ctx.src.join("vendor/xnode_modules/b");
            let _ = std::fs::remove_dir_all(pkg.parent().unwrap());
            std::fs::create_dir_all(&pkg).unwrap();
            std::fs::write(pkg.join("package.json"), r#"{"version":"1.0.0"}"#).unwrap();
            let mut b = crate::plan::PlanBuilder::new("t", "test");
            b.step("install", "install", run_in("."), &[]);
            let step = b.finish().steps.remove(0);
            let job = |commands: &[&str]| layerpack_npm::scripts::ScriptJob {
                path: "vendor/xnode_modules/b".into(),
                name: "b".into(),
                commands: commands.iter().map(|c| (c.to_string(), "true".to_string())).collect(),
            };
            let err = run_lifecycle(&ctx, &step, &ctx.src, &[job(&["preinstall", "postinstall"])])
                .await
                .unwrap_err();
            let text = format!("{err:#}");
            assert!(
                text.contains("postinstall script of b") && text.contains("not a directory of the install tree"),
                "{text}"
            );
            assert_eq!(crate::errors::classify(&err), crate::errors::ErrorClass::User);
            let ran: Vec<String> = seen
                .lock()
                .unwrap()
                .iter()
                .map(|c| c.env["npm_lifecycle_event"].clone())
                .collect();
            assert_eq!(ran, ["preinstall"]);
            std::fs::remove_file(&pkg).unwrap();
            std::fs::rename(pkg.with_extension("real"), &pkg).unwrap();
            let parent = pkg.parent().unwrap();
            std::fs::rename(parent, parent.with_extension("real")).unwrap();
            std::os::unix::fs::symlink(parent.with_extension("real"), parent).unwrap();
            run_lifecycle(&ctx, &step, &ctx.src, &[job(&["install"])])
                .await
                .unwrap();
            assert_eq!(
                seen.lock().unwrap().last().unwrap().cwd,
                parent.with_extension("real").join("b")
            );
            std::fs::remove_file(parent).unwrap();
            std::os::unix::fs::symlink(target.parent().unwrap(), parent).unwrap();
            let name = target.file_name().unwrap().to_str().unwrap();
            let through = layerpack_npm::scripts::ScriptJob {
                path: format!("vendor/xnode_modules/{name}"),
                ..job(&["install"])
            };
            assert!(run_lifecycle(&ctx, &step, &ctx.src, &[through]).await.is_err());
            assert_eq!(seen.lock().unwrap().len(), 2);
            std::fs::remove_file(parent).unwrap();
            std::fs::remove_dir_all(parent.with_extension("real")).unwrap();
        }
    }

    fn answering(response: &'static str) -> (u16, Arc<Mutex<usize>>) {
        answering_after(response, || {})
    }

    fn answering_after(response: &'static str, before: impl Fn() + Send + 'static) -> (u16, Arc<Mutex<usize>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let asked = Arc::new(Mutex::new(0));
        let count = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let (mut request, mut buf) = (Vec::new(), [0u8; 1024]);
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                *count.lock().unwrap() += 1;
                before();
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (port, asked)
    }

    fn layer_with(name: &str, text: &str) -> (layerpack_oci::image::Descriptor, &'static str, String) {
        let mut tar = layerpack_oci::tar::TarWriter::new(Vec::new());
        tar.file_bytes(name, 0o644, text.as_bytes()).unwrap();
        let body = String::from_utf8(tar.finish().unwrap()).unwrap();
        let layer = layerpack_oci::image::Descriptor {
            media_type: "application/vnd.oci.image.layer.v1.tar".into(),
            digest: layerpack_store::sha256_bytes(body.as_bytes()).to_oci(),
            size: body.len() as u64,
            platform: None,
            annotations: None,
            artifact_type: None,
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        (layer, Box::leak(response.into_boxed_str()), body)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_repo_named_image_gets_only_the_layers_its_own_pull_downloaded() {
        layerpack_fetch::ensure_tls();
        let tmp = tempfile::tempdir().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir(&rootfs).unwrap();
        let store = Arc::new(Store::open(tmp.path().join("store")).unwrap());
        let fetcher = Fetcher::new(store.clone(), 2).unwrap();
        let registry = make_registry(fetcher.client().clone(), &[]);
        let (private, private_response, _) = layer_with("secret.txt", "of the operator's image");
        let (stored, _, stored_body) = layer_with("cached.txt", "a layer another build keeps in the store");
        let (public, public_response, _) = layer_with("public.txt", "anyone can pull this");
        let (has_private, asked_private) = answering(private_response);
        let (has_public, asked_public) = answering(public_response);
        let (claims, asked_claims) = answering("HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let named = |port: u16| Reference::parse_untrusted(&format!("localhost:{port}/team/app:1"), true).unwrap();
        let operator = |port: u16| Reference::parse(&format!("localhost:{port}/team/app:1")).unwrap();
        let hex = |layer: &layerpack_oci::image::Descriptor| layer.digest.trim_start_matches("sha256:").to_string();

        let dir = image_layer(&fetcher, &registry, &rootfs, &operator(has_private), &private)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("secret.txt")).unwrap(),
            "of the operator's image"
        );
        assert!(!rootfs.join(format!("{}.anonymous", hex(&private))).exists());
        let asked = *asked_private.lock().unwrap();
        image_layer(&fetcher, &registry, &rootfs, &operator(has_private), &private)
            .await
            .unwrap();
        assert_eq!(
            *asked_private.lock().unwrap(),
            asked,
            "an unpacked layer was asked for again"
        );

        let taken = image_layer(&fetcher, &registry, &rootfs, &named(claims), &private).await;
        assert!(taken.is_err(), "reused a layer that the named registry never served");
        assert!(*asked_claims.lock().unwrap() >= 2);
        assert!(dir.join("secret.txt").is_file());

        let kept = store.put_bytes("cached", stored_body.as_bytes(), None).unwrap();
        assert_eq!(kept.integrity.to_oci(), stored.digest);
        let taken = image_layer(&fetcher, &registry, &rootfs, &named(claims), &stored).await;
        assert!(taken.is_err(), "served a blob of the store without a download");
        assert!(kept.path.is_file());
        assert!(!rootfs.join(hex(&stored)).exists());
        image_layer(&fetcher, &registry, &rootfs, &operator(claims), &stored)
            .await
            .unwrap();
        assert!(
            kept.path.is_file(),
            "deleted a blob that was in the store before the pull"
        );
        assert!(rootfs.join(hex(&stored)).join("cached.txt").is_file());

        let dir = image_layer(&fetcher, &registry, &rootfs, &named(has_public), &public)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("public.txt")).unwrap(),
            "anyone can pull this"
        );
        assert!(rootfs.join(format!("{}.anonymous", hex(&public))).is_file());
        assert!(
            store
                .get(&layerpack_store::Integrity::parse_oci(&public.digest).unwrap())
                .is_none()
        );
        let asked = *asked_public.lock().unwrap();
        image_layer(&fetcher, &registry, &rootfs, &named(claims), &public)
            .await
            .unwrap();
        assert_eq!(*asked_public.lock().unwrap(), asked);

        let asked = *asked_private.lock().unwrap();
        image_layer(&fetcher, &registry, &rootfs, &named(has_private), &private)
            .await
            .unwrap();
        assert!(
            *asked_private.lock().unwrap() > asked,
            "the named registry was not asked for the bytes"
        );
        assert!(rootfs.join(format!("{}.anonymous", hex(&private))).is_file());
        assert!(dir.parent().unwrap().join(hex(&private)).join("secret.txt").is_file());
        let leftovers = std::fs::read_dir(&rootfs)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains(".staging-"))
            .count();
        assert_eq!(leftovers, 0);
    }

    struct LooksForTheRootfs {
        rootfs: PathBuf,
        there: Mutex<Option<bool>>,
    }

    impl Executor for LooksForTheRootfs {
        fn name(&self) -> &'static str {
            "looks-for-the-rootfs"
        }
        fn hermetic(&self) -> bool {
            true
        }
        fn run(&self, _cmd: Cmd) -> BoxFuture<'_, Result<layerpack_exec::Output>> {
            Box::pin(async { Ok(layerpack_exec::Output { tail: vec![] }) })
        }
        fn warnings(&self) -> Vec<String> {
            *self.there.lock().unwrap() = Some(self.rootfs.is_dir());
            Vec::new()
        }
    }

    #[tokio::test]
    async fn the_rootfs_folder_exists_before_the_missing_masks_are_looked_for() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let (app, home) = (base.join("app"), base.join("home"));
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("main.go"), "package main").unwrap();
        let mut b = crate::plan::PlanBuilder::new("t", "test");
        b.step("source", "copy source", Action::CopySource { exclude: vec![] }, &[]);
        b.step("build", "build", run_in("."), &["source"]);
        let exec = Arc::new(LooksForTheRootfs {
            rootfs: rootfs_path(&home),
            there: Mutex::new(None),
        });
        execute(b.finish(), test_options(&app, &home, None), exec.clone())
            .await
            .unwrap();
        assert_eq!(*exec.there.lock().unwrap(), Some(true));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_layer_counts_as_unpacked_only_with_its_marker_and_its_folder() {
        layerpack_fetch::ensure_tls();
        let tmp = tempfile::tempdir().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir(&rootfs).unwrap();
        let store = Arc::new(Store::open(tmp.path().join("store")).unwrap());
        let fetcher = Fetcher::new(store.clone(), 2).unwrap();
        let registry = make_registry(fetcher.client().clone(), &[]);
        let (private, private_response, _) = layer_with("secret.txt", "of the operator's image");
        let (public, public_response, _) = layer_with("public.txt", "anyone can pull this");
        let named = |port: u16| Reference::parse_untrusted(&format!("localhost:{port}/team/app:1"), true).unwrap();
        let operator = |port: u16| Reference::parse(&format!("localhost:{port}/team/app:1")).unwrap();
        let file = |layer: &layerpack_oci::image::Descriptor, suffix: &str| {
            rootfs.join(format!("{}{suffix}", layer.digest.trim_start_matches("sha256:")))
        };
        let age = |path: &Path| std::fs::metadata(path).unwrap().modified().unwrap().elapsed().unwrap();

        let (has_private, _) = answering(private_response);
        let (has_public, _) = answering(public_response);
        std::fs::write(file(&public, ".complete"), "").unwrap();
        std::fs::write(file(&public, ".anonymous"), "").unwrap();
        std::fs::write(file(&private, ".complete"), "").unwrap();
        let dir = image_layer(&fetcher, &registry, &rootfs, &named(has_public), &public)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("public.txt")).unwrap(),
            "anyone can pull this",
            "markers without a folder were taken for an unpacked layer"
        );
        let dir = image_layer(&fetcher, &registry, &rootfs, &operator(has_private), &private)
            .await
            .unwrap();
        assert!(dir.join("secret.txt").is_file());

        let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        let complete = file(&private, ".complete");
        std::fs::File::options()
            .write(true)
            .open(&complete)
            .unwrap()
            .set_modified(two_hours_ago)
            .unwrap();
        let seen = Arc::new(Mutex::new(None));
        let (first, marker) = (seen.clone(), complete.clone());
        let (verifies, _) = answering_after(private_response, move || {
            first.lock().unwrap().get_or_insert_with(|| age(&marker));
        });
        image_layer(&fetcher, &registry, &rootfs, &named(verifies), &private)
            .await
            .unwrap();
        let during = seen.lock().unwrap().unwrap();
        assert!(
            during < std::time::Duration::from_secs(3600),
            "the marker was {during:?} old while its layer was being verified"
        );
        assert!(file(&private, ".anonymous").is_file() && dir.join("secret.txt").is_file());

        std::fs::remove_file(file(&private, ".anonymous")).unwrap();
        let collected = [complete.clone(), file(&private, ".anonymous"), dir.clone()];
        let (collects, _) = answering_after(private_response, move || {
            let _ = std::fs::remove_file(&collected[0]);
            let _ = std::fs::remove_file(&collected[1]);
            let _ = std::fs::remove_dir_all(&collected[2]);
        });
        let pulled = image_layer(&fetcher, &registry, &rootfs, &named(collects), &private).await;
        assert!(pulled.is_err(), "a layer whose folder was collected was returned");
        assert!(
            !complete.exists() && !file(&private, ".anonymous").exists() && !dir.exists(),
            "markers were written back for a layer without a folder"
        );
        assert_eq!(std::fs::read_dir(&rootfs).unwrap().count(), 3);
        let dir = image_layer(&fetcher, &registry, &rootfs, &named(has_private), &private)
            .await
            .unwrap();
        assert!(dir.join("secret.txt").is_file() && file(&private, ".anonymous").is_file());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_collection_during_a_pull_leaves_its_staging_folder() {
        layerpack_fetch::ensure_tls();
        let tmp = tempfile::tempdir().unwrap();
        let (home, rootfs) = (tmp.path().join("home"), tmp.path().join("rootfs"));
        std::fs::create_dir(&rootfs).unwrap();
        let store = Arc::new(Store::open(tmp.path().join("store")).unwrap());
        let fetcher = Fetcher::new(store.clone(), 2).unwrap();
        let registry = make_registry(fetcher.client().clone(), &[]);
        let (layer, response, _) = layer_with("usr.txt", "the whole layer");
        let survived = Arc::new(Mutex::new(Vec::new()));
        let (seen, folder) = (survived.clone(), rootfs.clone());
        let (slow, _) = answering_after(response, move || {
            for entry in std::fs::read_dir(&folder).unwrap() {
                let staged = entry.unwrap().path();
                std::fs::File::open(&staged)
                    .unwrap()
                    .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 24 * 3600))
                    .unwrap();
                assert!(crate::gc::collect(&home, &folder, u64::MAX).unwrap().exclusive);
                seen.lock().unwrap().push(staged.is_dir());
            }
        });
        let reference = Reference::parse(&format!("localhost:{slow}/team/app:1")).unwrap();
        let dir = image_layer(&fetcher, &registry, &rootfs, &reference, &layer)
            .await
            .unwrap();
        assert_eq!(
            *survived.lock().unwrap(),
            [true],
            "the staging folder of a running pull was swept"
        );
        assert_eq!(std::fs::read_to_string(dir.join("usr.txt")).unwrap(), "the whole layer");
        let free = (0..200).any(|_| {
            let free = dirs::lock_dir(&dir).unwrap().is_some();
            if !free {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            free
        });
        assert!(free, "the lock outlived the pull");
        assert_eq!(std::fs::read_dir(&rootfs).unwrap().count(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_collection_during_a_pull_leaves_the_layer_it_reuses() {
        layerpack_fetch::ensure_tls();
        let tmp = tempfile::tempdir().unwrap();
        let (home, rootfs) = (tmp.path().join("home"), tmp.path().join("rootfs"));
        std::fs::create_dir(&rootfs).unwrap();
        let store = Arc::new(Store::open(tmp.path().join("store")).unwrap());
        let fetcher = Fetcher::new(store.clone(), 2).unwrap();
        let registry = make_registry(fetcher.client().clone(), &[]);
        let (layer, response, _) = layer_with("usr.txt", "the whole layer");
        let hex = layer.digest.trim_start_matches("sha256:");
        let (complete, anonymous) = (
            rootfs.join(format!("{hex}.complete")),
            rootfs.join(format!("{hex}.anonymous")),
        );
        let (serves, _) = answering(response);
        let operator = Reference::parse(&format!("localhost:{serves}/team/app:1")).unwrap();
        let dir = image_layer(&fetcher, &registry, &rootfs, &operator, &layer)
            .await
            .unwrap();
        assert!(complete.is_file() && !anonymous.exists());
        std::fs::File::options()
            .write(true)
            .open(&complete)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200))
            .unwrap();

        let collections = Arc::new(Mutex::new(Vec::new()));
        let (seen, h, r) = (collections.clone(), home.clone(), rootfs.clone());
        let (verifies, _) = answering_after(response, move || {
            let report = crate::gc::collect(&h, &r, 0).unwrap();
            seen.lock().unwrap().push((report.exclusive, report.removed));
        });
        let named = Reference::parse_untrusted(&format!("localhost:{verifies}/team/app:1"), true).unwrap();
        let reused = image_layer(&fetcher, &registry, &rootfs, &named, &layer)
            .await
            .expect("the layer was collected while its pull was verifying it");
        let collections = collections.lock().unwrap().clone();
        assert!(
            !collections.is_empty() && collections.iter().all(|c| *c == (true, 0)),
            "{collections:?}"
        );
        assert_eq!(reused, dir);
        assert_eq!(std::fs::read_to_string(dir.join("usr.txt")).unwrap(), "the whole layer");
        assert!(complete.is_file() && anonymous.is_file());

        let evicted = (0..200).any(|_| {
            crate::gc::collect(&home, &rootfs, 0).unwrap();
            let gone = !dir.exists();
            if !gone {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            gone
        });
        assert!(evicted, "the lock on the layer outlived the pull");
        assert_eq!(std::fs::read_dir(&rootfs).unwrap().count(), 0);
        let again = image_layer(&fetcher, &registry, &rootfs, &operator, &layer)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(again.join("usr.txt")).unwrap(),
            "the whole layer"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_half_removed_layer_folder_is_replaced_by_the_next_pull() {
        layerpack_fetch::ensure_tls();
        let tmp = tempfile::tempdir().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir(&rootfs).unwrap();
        let store = Arc::new(Store::open(tmp.path().join("store")).unwrap());
        let fetcher = Fetcher::new(store.clone(), 2).unwrap();
        let registry = make_registry(fetcher.client().clone(), &[]);
        let operator = |port: u16| Reference::parse(&format!("localhost:{port}/team/app:1")).unwrap();
        let file = |layer: &layerpack_oci::image::Descriptor, suffix: &str| {
            rootfs.join(format!("{}{suffix}", layer.digest.trim_start_matches("sha256:")))
        };

        let (half, half_response, _) = layer_with("usr.txt", "the whole layer");
        let (serves_half, _) = answering(half_response);
        std::fs::create_dir_all(file(&half, "").join("var")).unwrap();
        std::fs::write(
            file(&half, "").join("var/left"),
            "what the collector had not removed yet",
        )
        .unwrap();
        let dir = image_layer(&fetcher, &registry, &rootfs, &operator(serves_half), &half)
            .await
            .unwrap();
        assert!(file(&half, ".complete").is_file());
        assert_eq!(
            std::fs::read_to_string(dir.join("usr.txt")).ok().as_deref(),
            Some("the whole layer"),
            "a half-removed folder was marked complete"
        );
        assert!(!dir.join("var").exists());
        let staged = || {
            std::fs::read_dir(&rootfs)
                .unwrap()
                .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains(".staging-"))
                .count()
        };
        for _ in 0..500 {
            if staged() == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(staged(), 0, "the folder moved aside was not removed");

        let (placed, placed_response, _) = layer_with("usr.txt", "pulled again");
        let (serves_placed, _) = answering(placed_response);
        std::fs::create_dir(file(&placed, "")).unwrap();
        std::fs::write(file(&placed, "").join("usr.txt"), "placed by another pull").unwrap();
        let other_pull = dirs::lock_dir(&file(&placed, "")).unwrap().unwrap();
        let dir = image_layer(&fetcher, &registry, &rootfs, &operator(serves_placed), &placed)
            .await
            .unwrap();
        drop(other_pull);
        assert_eq!(
            std::fs::read_to_string(dir.join("usr.txt")).unwrap(),
            "placed by another pull",
            "the folder another pull had just placed was moved aside"
        );
        assert!(file(&placed, ".complete").is_file());
        assert_eq!(staged(), 0);
    }

    fn real_directory(path: &Path) -> bool {
        std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) && std::fs::canonicalize(path).unwrap() == path
    }

    #[tokio::test]
    async fn host_steps_write_their_own_directories_and_never_the_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let (app, home, outside) = (base.join("app"), base.join("home"), base.join("outside"));
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(app.join("main.go"), "package main").unwrap();
        let cache = crate::cache::app_dir(&home, "app");
        std::fs::create_dir_all(cache.join("gomodcache")).unwrap();
        for planted in ["home", "src", "m2", "root-cache", "node", "nm-prev", "nm.key", ".lock"] {
            std::os::unix::fs::symlink(&outside, cache.join(planted)).unwrap();
        }
        let pipe = std::ffi::CString::new(cache.join("src.times").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        let mut b = crate::plan::PlanBuilder::new("t", "test");
        b.step("source", "copy source", Action::CopySource { exclude: vec![] }, &[]);
        b.step("build", "build", run_in("."), &["source"]);
        b.step("compile", "compile", run_in("@app"), &[]);
        let plan = b.finish();
        let (exec, seen) = Recorder::new(|_| {});
        execute(plan.clone(), test_options(&app, &home, Some("app")), exec)
            .await
            .unwrap();
        let work = kept_work(&home, &plan);
        let seen = seen.lock().unwrap();
        let of = |step: &str| seen.iter().find(|c| c.step == step).unwrap();
        for cmd in seen.iter() {
            assert!(!cmd.writable.is_empty());
            for dir in &cmd.writable {
                assert!(real_directory(dir), "{}", dir.display());
                assert!(!cache.starts_with(dir) && !work.starts_with(dir), "{}", dir.display());
                let parent = dir.parent().unwrap();
                assert!(parent == cache || parent == work, "{}", dir.display());
            }
            for kept in [
                "gomodcache",
                "cargo-vendor",
                "nm-prev",
                "node",
                "m2",
                "root-cache",
                "bundle",
            ] {
                assert!(!cmd.writable.contains(&cache.join(kept)), "{kept}");
                assert!(!cmd.writable.contains(&work.join(kept)), "{kept}");
            }
            assert_eq!(cmd.readonly, std::slice::from_ref(&work));
            assert!(cmd.writable.contains(&cache.join("home")));
            assert!(cmd.writable.contains(&work.join("tmp")));
            assert!(cmd.writable.contains(&work.join("out")));
        }
        assert_eq!(of("build").cwd, cache.join("src"));
        assert!(of("build").writable.contains(&cache.join("src")));
        assert!(!of("compile").writable.contains(&cache.join("src")));
        assert_eq!(
            std::fs::read_to_string(cache.join("src/main.go")).unwrap(),
            "package main"
        );
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
        for gone in ["m2", "root-cache", "node", "nm-prev", "nm.key", "src.times"] {
            assert!(std::fs::symlink_metadata(cache.join(gone)).is_err(), "{gone}");
        }
        assert!(std::fs::symlink_metadata(cache.join(".lock")).unwrap().is_file());
        let _ = std::fs::remove_dir_all(&work);
    }

    #[tokio::test]
    async fn without_a_cache_steps_get_directories_of_the_work_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let (app, home) = (base.join("app"), base.join("home"));
        std::fs::create_dir_all(&app).unwrap();
        let mut b = crate::plan::PlanBuilder::new("t", "test");
        b.step("source", "copy source", Action::CopySource { exclude: vec![] }, &[]);
        b.step("build", "build", run_in("."), &["source"]);
        let plan = b.finish();
        let (exec, seen) = Recorder::new(|_| {});
        execute(plan.clone(), test_options(&app, &home, None), exec)
            .await
            .unwrap();
        let work = kept_work(&home, &plan);
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].cwd, work.join("src"));
        assert!(!seen[0].writable.contains(&work));
        for dir in &seen[0].writable {
            assert_eq!(dir.parent(), Some(work.as_path()));
            assert!(real_directory(dir));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_builds_of_one_plan_work_in_directories_of_their_own() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let (app, home) = (base.join("app"), base.join("home"));
        std::fs::create_dir_all(&app).unwrap();
        let mut b = crate::plan::PlanBuilder::new("t", "test");
        b.step("source", "copy source", Action::CopySource { exclude: vec![] }, &[]);
        b.step("build", "build", run_in("."), &["source"]);
        let plan = b.finish();
        let inside = Arc::new((Mutex::new(0usize), std::sync::Condvar::new()));
        let i2 = inside.clone();
        let (exec, seen) = Recorder::new(move |cmd| {
            let (count, both) = &*i2;
            let mut count = count.lock().unwrap();
            *count += 1;
            let mine = *count;
            both.notify_all();
            drop(
                both.wait_timeout_while(count, std::time::Duration::from_secs(20), |n| *n < 2)
                    .unwrap(),
            );
            let work = &cmd.readonly[0];
            std::fs::write(work.join("out").join(mine.to_string()), "mine").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
        });
        let build = |exec: Arc<Recorder>| {
            let (plan, opts) = (plan.clone(), test_options(&app, &home, None));
            tokio::spawn(async move { execute(plan, opts, exec).await })
        };
        let (first, second) = (build(exec.clone()), build(exec));
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_ne!(seen[0].readonly, seen[1].readonly);
        assert_ne!(seen[0].cwd, seen[1].cwd);
        for cmd in seen.iter() {
            let work = &cmd.readonly[0];
            assert_eq!(cmd.cwd, work.join("src"));
            assert_eq!(
                std::fs::read_dir(work.join("out")).unwrap().count(),
                1,
                "{}",
                work.display()
            );
        }
        assert_eq!(std::fs::read_dir(home.join("work")).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn a_build_removes_the_work_directory_a_killed_one_left_and_no_other() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let (app, home) = (base.join("app"), base.join("home"));
        std::fs::create_dir_all(&app).unwrap();
        let work = home.join("work");
        let killed = work.join("0123456789ab-1");
        std::fs::create_dir_all(killed.join("src/node_modules")).unwrap();
        std::fs::write(killed.join(".lock"), "").unwrap();
        let running = dirs::WorkDir::create(&work, "0123456789ab", false).unwrap();
        std::fs::create_dir(running.path.join("src")).unwrap();
        let unlocked = work.join("0123456789ab-7");
        std::fs::create_dir_all(unlocked.join("src")).unwrap();
        let mut b = crate::plan::PlanBuilder::new("t", "test");
        b.step("build", "build", run_in("@app"), &[]);
        let (exec, _) = Recorder::new(|_| {});
        let mut opts = test_options(&app, &home, None);
        opts.keep_work = false;
        execute(b.finish(), opts, exec).await.unwrap();
        for _ in 0..100 {
            if !killed.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(!killed.exists());
        assert!(running.path.join("src").is_dir());
        assert!(unlocked.join("src").is_dir());
        assert_eq!(std::fs::read_dir(&work).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn a_home_behind_a_link_is_used_by_its_real_path() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let (app, real, link) = (base.join("app"), base.join("disk/home"), base.join("home"));
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut b = crate::plan::PlanBuilder::new("t", "test");
        b.step("source", "copy source", Action::CopySource { exclude: vec![] }, &[]);
        b.step("build", "build", run_in("."), &["source"]);
        let (exec, seen) = Recorder::new(|_| {});
        execute(b.finish(), test_options(&app, &link, Some("app")), exec)
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        assert!(seen[0].cwd.starts_with(&real), "{}", seen[0].cwd.display());
        assert!(seen[0].tmp.as_ref().unwrap().starts_with(&real));
        assert!(seen[0].writable.iter().all(|d| d.starts_with(&real)));
        let rootfs = base.join("rootfs-link");
        std::os::unix::fs::symlink(real.join("layers"), &rootfs).unwrap();
        std::fs::create_dir_all(real.join("layers")).unwrap();
        assert_eq!(canonical_rootfs(rootfs).unwrap(), real.join("layers"));
        assert_eq!(rootfs_root(&real).unwrap(), real.join("rootfs"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_source_copy_never_runs_under_a_step_that_writes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let (app, home) = (base.join("app"), base.join("home"));
        for i in 0..40 {
            std::fs::create_dir_all(app.join(format!("d{i}"))).unwrap();
            for j in 0..50 {
                std::fs::write(app.join(format!("d{i}/f{j}")), "x").unwrap();
            }
        }
        let mut b = crate::plan::PlanBuilder::new("t", "test");
        b.step("early", "runs without waiting for the copy", run_in("."), &[]);
        b.step("source", "copy source", Action::CopySource { exclude: vec![] }, &[]);
        let count = |dir: &Path| {
            let mut n = 0;
            let mut stack = vec![dir.to_path_buf()];
            while let Some(d) = stack.pop() {
                for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                    n += 1;
                    if e.file_type().is_ok_and(|t| t.is_dir()) {
                        stack.push(e.path());
                    }
                }
            }
            n
        };
        let changed = Arc::new(Mutex::new(None));
        let c2 = changed.clone();
        let (exec, _) = Recorder::new(move |cmd| {
            let before = count(&cmd.cwd);
            std::thread::sleep(std::time::Duration::from_millis(400));
            *c2.lock().unwrap() = Some((before, count(&cmd.cwd)));
        });
        execute(b.finish(), test_options(&app, &home, None), exec)
            .await
            .unwrap();
        let (before, after) = changed.lock().unwrap().unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn the_pnpm_config_is_not_written_through_links() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, victim) = (tmp.path().join("home"), tmp.path().join("victim"));
        std::fs::create_dir_all(home.join(".config/pnpm")).unwrap();
        std::fs::write(&victim, "builder file").unwrap();
        std::os::unix::fs::symlink(&victim, home.join(".config/pnpm/rc")).unwrap();
        std::os::unix::fs::symlink(&victim, home.join(".config/pnpm/config.yaml")).unwrap();
        write_pnpm_config(&home).unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "builder file");
        assert_eq!(
            std::fs::read_to_string(home.join(".config/pnpm/rc")).unwrap(),
            "verify-deps-before-run=false\n"
        );
        std::fs::remove_dir_all(home.join(".config")).unwrap();
        std::fs::create_dir_all(tmp.path().join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("elsewhere"), home.join(".config")).unwrap();
        assert!(write_pnpm_config(&home).is_err());
        assert!(
            std::fs::read_dir(tmp.path().join("elsewhere"))
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[test]
    fn install_targets_are_plain_names_of_the_work_dir() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(work_tree(tmp.path(), "prod").unwrap(), tmp.path().join("prod"));
        for bad in [
            "",
            "../x",
            "a/b",
            "/etc",
            "home",
            "tmp",
            "out",
            "bundle",
            "run-build",
            ".x",
        ] {
            assert!(work_tree(tmp.path(), bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_base_that_became_a_link_contains_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (real, src) = (tmp.path().join("real"), tmp.path().join("src"));
        std::fs::create_dir_all(real.join("sub")).unwrap();
        assert!(contained(&real, &real.join("sub")).is_ok());
        std::os::unix::fs::symlink(&real, &src).unwrap();
        assert!(contained(&src, &src).is_err());
        assert!(contained(&src, &src.join("sub")).is_err());
        assert!(contained(&tmp.path().join("missing"), &real).is_err());
    }

    #[test]
    fn step_outputs_are_opened_without_following_links() {
        let tmp = tempfile::tempdir().unwrap();
        let (work, secret) = (tmp.path().join("work"), tmp.path().join("secret"));
        std::fs::create_dir_all(work.join("out")).unwrap();
        std::fs::create_dir_all(&secret).unwrap();
        std::fs::write(work.join("out/app"), "binary").unwrap();
        std::fs::write(secret.join("app"), "credentials").unwrap();
        let bases = [work.clone()];
        let mut text = String::new();
        std::io::Read::read_to_string(&mut open_work_file(&bases, &work.join("out/app")).unwrap(), &mut text).unwrap();
        assert_eq!(text, "binary");
        std::fs::remove_file(work.join("out/app")).unwrap();
        std::os::unix::fs::symlink(secret.join("app"), work.join("out/app")).unwrap();
        assert!(open_work_file(&bases, &work.join("out/app")).is_err());
        std::fs::remove_dir_all(work.join("out")).unwrap();
        std::os::unix::fs::symlink(&secret, work.join("out")).unwrap();
        assert!(open_work_file(&bases, &work.join("out/app")).is_err());
        assert!(open_work_file(&bases, &secret.join("app")).is_err());
        let pipe = std::ffi::CString::new(work.join("pipe").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        assert!(open_work_file(&bases, &work.join("pipe")).is_err());
        let linked = tmp.path().join("linked");
        std::os::unix::fs::symlink(&secret, &linked).unwrap();
        assert!(open_work_file(std::slice::from_ref(&linked), &linked.join("app")).is_err());
    }

    fn kept_layer(store: &Store, tar: &[u8], media_type: &str) -> Layer {
        let blob = match media_type {
            layerpack_oci::layer::MT_OCI_LAYER_ZSTD => zstd::bulk::compress(tar, 3).unwrap(),
            _ => tar.to_vec(),
        };
        let stored = store.put_bytes("layer", &blob, None).unwrap();
        Layer {
            digest: layerpack_store::sha256_bytes(&blob),
            diff_id: layerpack_store::sha256_bytes(tar),
            size: blob.len() as u64,
            uncompressed_size: tar.len() as u64,
            media_type: media_type.to_string(),
            path: stored.path,
            comment: String::new(),
        }
    }

    #[test]
    fn a_kept_system_layer_is_checked_again_before_use() {
        use layerpack_oci::layer::{MT_OCI_LAYER_TAR, MT_OCI_LAYER_ZSTD};
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join("store")).unwrap();
        let mut tar = TarWriter::new(Vec::new());
        tar.dir("usr", 0o755).unwrap();
        tar.file_bytes("usr/tool", 0o755, b"elf").unwrap();
        let good = tar.finish().unwrap();
        for media_type in [MT_OCI_LAYER_ZSTD, MT_OCI_LAYER_TAR] {
            let layer = kept_layer(&store, &good, media_type);
            check_kept_layer(&layer).unwrap();
            let mut other = layer.clone();
            other.diff_id = layerpack_store::sha256_bytes(b"another layer");
            assert!(check_kept_layer(&other).is_err());
            let mut other = layer.clone();
            other.uncompressed_size += 1;
            assert!(check_kept_layer(&other).is_err());
            let mut other = layer.clone();
            other.size += 1;
            assert!(check_kept_layer(&other).is_err());
            let mut other = layer.clone();
            other.media_type = "application/x-anything".into();
            assert!(check_kept_layer(&other).is_err());
        }
        let mut twice = good[..good.len() - 1024].to_vec();
        twice.extend_from_slice(&good);
        let err = check_kept_layer(&kept_layer(&store, &twice, MT_OCI_LAYER_ZSTD)).unwrap_err();
        assert!(format!("{err:#}").contains("twice"), "{err:#}");
    }

    #[test]
    fn packages_resolved_from_the_manifests_are_not_keyed_by_the_lockfile() {
        let state = |unlocked: Option<&str>| {
            Out::Npm(Arc::new(NpmState {
                plan: InstallPlan::default(),
                tarballs: Tarballs::default(),
                unlocked: unlocked.map(String::from),
            }))
        };
        let modules = LayerFrom::NodeModules { dev: false };
        assert!(shared_layer(&modules, &[state(None)]));
        assert!(!shared_layer(&modules, &[state(Some("abc"))]));
        assert!(shared_layer(&LayerFrom::Inline { files: BTreeMap::new() }, &[]));
        let pj = |range: &str| serde_json::json!({ "dependencies": { "left-pad": range } });
        assert_ne!(manifests_hash(&pj("^1.0.0"), &[]), manifests_hash(&pj("^1.3.0"), &[]));
        assert_ne!(
            manifests_hash(&pj("^1.0.0"), &[]),
            manifests_hash(&pj("^1.0.0"), &[("web".into(), pj("^1.0.0"))])
        );
        let versions = ["node=22.1.0".to_string()];
        let locked = nm_reuse_key("hash", &versions, None);
        assert_ne!(locked, nm_reuse_key("hash", &versions, Some("abc")));
        assert_ne!(
            nm_reuse_key("hash", &versions, Some("abc")),
            nm_reuse_key("hash", &versions, Some("abd"))
        );
        assert!(locked.contains("hash") && locked.contains("node=22.1.0"));
    }

    fn fake_program(dir: &Path, name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "#!/bin/sh\necho \"args: $*\"\necho \"cwd: $(pwd)\"\nenv\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[tokio::test]
    async fn helper_programs_get_a_clean_environment_and_a_neutral_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let neutral = base.join("neutral");
        std::fs::create_dir_all(&neutral).unwrap();
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        let text = |out: std::process::Output| String::from_utf8(out.stdout).unwrap();
        let uv = fake_program(&base, "uv/bin/uv");
        let mut cmd = uv_python_install(&uv, &base.join("install"), "3.12", &base.join("cache"), &neutral);
        assert!(cmd.get_kill_on_drop());
        let out = text(cmd.output().await.unwrap());
        assert!(out.contains("args: --no-config python install --install-dir"), "{out}");
        assert!(out.contains("-- 3.12"), "{out}");
        assert!(out.contains(&format!("cwd: {}", neutral.display())), "{out}");
        assert!(out.contains("UV_NO_CONFIG=1"), "{out}");
        assert!(!out.contains("CARGO_"), "{out}");
        assert!(out.contains(&format!("HOME={}", neutral.display())), "{out}");
        let python = base.join("python");
        fake_program(&python, "bin/python3");
        let mut cmd = python_version_probe(&python);
        assert!(cmd.get_kill_on_drop());
        let out = text(cmd.output().await.unwrap());
        assert!(out.contains("args: -I -c import platform"), "{out}");
        assert!(out.contains(&format!("cwd: {}", python.display())), "{out}");
        assert!(!out.contains("CARGO_") && !out.contains("HOME="), "{out}");
        let go = base.join("go");
        fake_program(&go, "bin/go");
        let mut cmd = go_std_build(&go, &neutral, &base.join("gocache"));
        assert!(cmd.get_kill_on_drop());
        let out = text(cmd.output().await.unwrap());
        assert!(out.contains("GOENV=off"), "{out}");
        assert!(out.contains(&format!("HOME={}", neutral.display())), "{out}");
        assert!(out.contains(&format!("cwd: {}", neutral.display())), "{out}");
        assert!(!out.contains("CARGO_"), "{out}");
    }

    #[test]
    fn images_named_by_the_repo_are_public_and_anonymous() {
        let mut env = Env::default();
        for image in [
            "localhost:5000/other-tenant/app:latest",
            "127.0.0.1:5000/x",
            "10.0.0.5/x:1",
            "169.254.169.254/x",
            "[::1]:5000/x",
        ] {
            let err = repo_image(image, &env).unwrap_err();
            assert_eq!(
                crate::errors::classify(&err),
                crate::errors::ErrorClass::Config,
                "{err:#}"
            );
        }
        let named = repo_image("ghcr.io/owner/tool:1", &env).unwrap();
        assert!(named.anonymous);
        assert!(!Reference::parse("ghcr.io/owner/tool:1").unwrap().anonymous);
        env.vars.insert("LAYERPACK_ALLOW_PRIVATE_REGISTRY".into(), "1".into());
        assert!(repo_image("localhost:5000/x", &env).unwrap().anonymous);
    }

    struct Sleeper;

    impl Executor for Sleeper {
        fn name(&self) -> &'static str {
            "sleeper"
        }
        fn hermetic(&self) -> bool {
            false
        }
        fn run(&self, _cmd: Cmd) -> BoxFuture<'_, Result<layerpack_exec::Output>> {
            Box::pin(async {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                Ok(layerpack_exec::Output { tail: vec![] })
            })
        }
    }

    fn runs_alone(elf: &[u8]) -> bool {
        let field = |at: usize, len: usize| {
            elf.get(at..at + len)
                .map(|b| b.iter().rev().fold(0u64, |n, byte| n << 8 | u64::from(*byte)))
        };
        let (Some(table), Some(size), Some(count)) = (field(0x20, 8), field(0x36, 2), field(0x38, 2)) else {
            return false;
        };
        elf.starts_with(b"\x7fELF\x02\x01")
            && (0..count).all(|i| field((table + i * size) as usize, 4).is_some_and(|kind| kind != 3))
    }

    fn busybox_image() -> Option<String> {
        use std::io::{Read, Write};
        let busybox = std::fs::read("/usr/bin/busybox").ok()?;
        if unsafe { libc::geteuid() } != 0 || !runs_alone(&busybox) {
            return None;
        }
        let mut tar = TarWriter::new(Vec::new());
        tar.dir("bin", 0o755).unwrap();
        tar.file_bytes("bin/busybox", 0o755, &busybox).unwrap();
        for applet in ["sh", "cat", "mkdir", "ln", "chmod", "rm", "ls", "true"] {
            tar.symlink(&format!("bin/{applet}"), "busybox").unwrap();
        }
        tar.file_bytes("etc/removed", 0o644, b"of the image").unwrap();
        let layer = tar.finish().unwrap();
        let digest = |bytes: &[u8]| layerpack_store::sha256_bytes(bytes).to_oci();
        let config = serde_json::json!({
            "architecture": layerpack_oci::image::host_platform().architecture,
            "os": "linux",
            "config": { "Env": ["PATH=/bin"] },
            "rootfs": { "type": "layers", "diff_ids": [digest(&layer)] },
        })
        .to_string()
        .into_bytes();
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": digest(&config),
                "size": config.len(),
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar",
                "digest": digest(&layer),
                "size": layer.len(),
            }],
        })
        .to_string()
        .into_bytes();
        let blobs = [(digest(&config), config), (digest(&layer), layer)];
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let (mut request, mut buf) = (Vec::new(), [0u8; 1024]);
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                let path = request.split(' ').nth(1).unwrap_or_default();
                let body = match path.rsplit_once('/') {
                    Some((dir, _)) if dir.ends_with("/manifests") => Some(&manifest),
                    Some((dir, name)) if dir.ends_with("/blobs") => {
                        blobs.iter().find(|(d, _)| d == name).map(|(_, body)| body)
                    }
                    _ => None,
                };
                let head = match body {
                    Some(body) => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.oci.image.manifest.v1+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    ),
                    None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                };
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body.map_or(&[][..], |b| b.as_slice()));
            }
        });
        Some(format!("localhost:{port}/t/box:1"))
    }

    fn image_step(image: &str, commands: &[&str], lowers: &[&str], mount_app: bool) -> Action {
        Action::ImageRun {
            image: image.into(),
            commands: commands.iter().map(|c| c.to_string()).collect(),
            env: BTreeMap::new(),
            network: false,
            mount_app,
            after: None,
            tools: vec![],
            lowers: lowers.iter().map(|l| l.to_string()).collect(),
        }
    }

    const STEP: &str = "mkdir out && cat /packages > out/packages && cat /proc/sys/kernel/random/uuid > out/ran && { cat scripts/run.sh > out/script 2>/dev/null; true; }";

    fn step_plan(image: &str, command: &str, files: Option<&[&str]>) -> Plan {
        let mut b = crate::plan::PlanBuilder::new("t", "test");
        b.step(
            "build-apt",
            "build packages",
            image_step(image, &["cat /proc/sys/kernel/random/uuid > /packages"], &[], false),
            &[],
        );
        let mut lowers = vec!["build-apt"];
        if let Some(include) = files {
            let include = include.iter().map(|p| p.to_string()).collect();
            b.step(
                "input-custom-x",
                "files for step x",
                Action::Files {
                    include,
                    exclude: vec![],
                },
                &[],
            );
            lowers.push("input-custom-x");
        }
        let mut step = image_step(image, &["mkdir -p /app && cd /app", command], &lowers, false);
        if let Action::ImageRun { env, .. } = &mut step {
            env.insert("TOKEN".into(), "{env:TOKEN}".into());
        }
        b.step("custom-x", "step x", step, &lowers);
        b.step(
            "layer-custom-x",
            "layer outputs of x",
            Action::Layer {
                dest: String::new(),
                from: LayerFrom::Upper {
                    step: "custom-x".into(),
                    include: vec!["app/out".into()],
                    exclude: vec![],
                },
            },
            &["custom-x"],
        );
        b.plan.image.layers = vec!["layer-custom-x".into()];
        b.plan.facts.insert("custom-steps".into(), "custom-x".into());
        b.finish()
    }

    fn layer_text(layer: &Layer, path: &str) -> Option<String> {
        let packed = layerpack_oci::unpack::open_layer(&layer.path, &layer.media_type).unwrap();
        let mut tar = layerpack_oci::tar::TarReader::new(packed);
        while let Some(entry) = tar.next_entry().unwrap() {
            if entry.path == path {
                return Some(String::from_utf8(tar.read_data().unwrap()).unwrap());
            }
        }
        None
    }

    #[derive(Debug, PartialEq)]
    struct Ran {
        packages: String,
        step: String,
        script: Option<String>,
        layer: String,
    }

    async fn build_steps(app: &Path, home: &Path, plan: &Plan, token: &str) -> Ran {
        build_keyed(app, home, "app", plan, token).await
    }

    async fn build_keyed(app: &Path, home: &Path, key: &str, plan: &Plan, token: &str) -> Ran {
        let mut opts = test_options(app, home, Some(key));
        opts.keep_work = false;
        opts.env.vars.insert("TOKEN".into(), token.into());
        let (exec, _) = Recorder::new(|_| {});
        let built = execute(plan.clone(), opts, exec).await.unwrap();
        let layer = &built.layers[0];
        Ran {
            packages: layer_text(layer, "app/out/packages").unwrap(),
            step: layer_text(layer, "app/out/ran").unwrap(),
            script: layer_text(layer, "app/out/script").filter(|s| !s.is_empty()),
            layer: layer.digest.to_oci(),
        }
    }

    fn app_and_home(tmp: &tempfile::TempDir) -> (PathBuf, PathBuf) {
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let (app, home) = (base.join("app"), base.join("home"));
        std::fs::create_dir_all(app.join("scripts")).unwrap();
        std::fs::write(app.join("scripts/run.sh"), "echo one").unwrap();
        std::fs::write(app.join("main.ts"), "code").unwrap();
        (app, home)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_step_and_the_build_packages_are_not_run_again_when_nothing_they_read_changed() {
        let Some(image) = busybox_image() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let (app, home) = app_and_home(&tmp);
        let plan = step_plan(&image, STEP, None);
        let first = build_steps(&app, &home, &plan, "one").await;
        assert_eq!(first.script, None, "a step with no declared input saw the app's files");
        assert_eq!(build_steps(&app, &home, &plan, "one").await, first);
        std::fs::write(app.join("main.ts"), "other code").unwrap();
        std::fs::write(app.join("scripts/run.sh"), "echo two").unwrap();
        assert_eq!(build_steps(&app, &home, &plan, "one").await, first);
        let cache = crate::cache::app_dir(&home, "app");
        for kept in ["step-build-apt.blob", "system-layer-custom-x.blob"] {
            assert!(cache.join(kept).is_file(), "{kept}");
        }
        let mut uncached = test_options(&app, &home, None);
        uncached.env.vars.insert("TOKEN".into(), "one".into());
        let (exec, _) = Recorder::new(|_| {});
        let built = execute(plan.clone(), uncached, exec).await.unwrap();
        assert_ne!(layer_text(&built.layers[0], "app/out/ran").unwrap(), first.step);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_step_runs_again_when_its_command_or_a_variable_it_sees_changes() {
        let Some(image) = busybox_image() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let (app, home) = app_and_home(&tmp);
        let plan = step_plan(&image, STEP, None);
        let first = build_steps(&app, &home, &plan, "one").await;
        let other_value = build_steps(&app, &home, &plan, "two").await;
        assert_ne!(
            other_value.step, first.step,
            "a new value of a variable reused the step"
        );
        assert_eq!(
            other_value.packages, first.packages,
            "the build packages were installed again"
        );
        assert_eq!(build_steps(&app, &home, &plan, "two").await, other_value);
        let cache = crate::cache::app_dir(&home, "app");
        for record in std::fs::read_dir(&cache).unwrap() {
            let record = record.unwrap().path();
            if record.extension().is_some_and(|e| e == "json") {
                let text = std::fs::read_to_string(&record).unwrap();
                assert!(!text.contains("two") && !text.contains("TOKEN"), "{text}");
            }
        }
        let other_command = step_plan(&image, &format!("{STEP} && true"), None);
        let changed = build_steps(&app, &home, &other_command, "two").await;
        assert_ne!(changed.step, other_value.step, "a new command reused the step");
        assert_eq!(
            changed.packages, first.packages,
            "the build packages were installed again"
        );
        assert_eq!(build_steps(&app, &home, &other_command, "two").await, changed);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_step_runs_again_only_when_a_file_it_declared_changes() {
        let Some(image) = busybox_image() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let (app, home) = app_and_home(&tmp);
        let plan = step_plan(&image, STEP, Some(&["scripts"]));
        let first = build_steps(&app, &home, &plan, "one").await;
        assert_eq!(first.script.as_deref(), Some("echo one"));
        std::fs::write(app.join("main.ts"), "other code").unwrap();
        assert_eq!(build_steps(&app, &home, &plan, "one").await, first);
        std::fs::write(app.join("scripts/run.sh"), "echo two").unwrap();
        let edited = build_steps(&app, &home, &plan, "one").await;
        assert_eq!(edited.script.as_deref(), Some("echo two"));
        assert_ne!(edited.step, first.step);
        assert_eq!(
            edited.packages, first.packages,
            "the build packages were installed again"
        );
        std::fs::write(app.join("scripts/new.sh"), "echo new").unwrap();
        assert_ne!(build_steps(&app, &home, &plan, "one").await.step, edited.step);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_step_that_takes_the_whole_source_runs_again_when_any_file_changes() {
        let Some(image) = busybox_image() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let (app, home) = app_and_home(&tmp);
        let plan = step_plan(&image, STEP, Some(&[]));
        let first = build_steps(&app, &home, &plan, "one").await;
        assert_eq!(first.script.as_deref(), Some("echo one"));
        assert_eq!(build_steps(&app, &home, &plan, "one").await, first);
        std::fs::write(app.join("main.ts"), "other code").unwrap();
        let edited = build_steps(&app, &home, &plan, "one").await;
        assert_ne!(
            edited.step, first.step,
            "a change in the source reused a step that reads all of it"
        );
        assert_eq!(
            edited.packages, first.packages,
            "the build packages were installed again"
        );
        assert_eq!(build_steps(&app, &home, &plan, "one").await, edited);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_step_over_the_build_tree_runs_on_every_build() {
        let Some(image) = busybox_image() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let (app, home) = app_and_home(&tmp);
        let mut b = crate::plan::PlanBuilder::new("t", "test");
        b.step("source", "copy source", Action::CopySource { exclude: vec![] }, &[]);
        b.step(
            "custom-x",
            "step x",
            image_step(
                &image,
                &["mkdir /made && cat /proc/sys/kernel/random/uuid > /made/ran && cat main.ts > /made/source"],
                &[],
                true,
            ),
            &["source"],
        );
        b.step(
            "layer-custom-x",
            "layer outputs of x",
            Action::Layer {
                dest: String::new(),
                from: LayerFrom::Upper {
                    step: "custom-x".into(),
                    include: vec!["made".into()],
                    exclude: vec![],
                },
            },
            &["custom-x"],
        );
        b.plan.image.layers = vec!["layer-custom-x".into()];
        let plan = b.finish();
        let mut ran = Vec::new();
        for _ in 0..2 {
            let (exec, _) = Recorder::new(|_| {});
            let built = execute(plan.clone(), test_options(&app, &home, Some("app")), exec)
                .await
                .unwrap();
            assert_eq!(layer_text(&built.layers[0], "made/source").as_deref(), Some("code"));
            ran.push(layer_text(&built.layers[0], "made/ran").unwrap());
        }
        assert_ne!(ran[0], ran[1]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kept_steps_travel_in_the_exported_cache_and_are_checked_before_use() {
        let Some(image) = busybox_image() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let (app, home) = app_and_home(&tmp);
        let plan = step_plan(&image, STEP, Some(&["scripts"]));
        let first = build_steps(&app, &home, &plan, "one").await;
        let exported = tmp.path().join("cache.tar.zst");
        crate::cache::export(&home, "app", &exported).unwrap();
        let elsewhere = std::fs::canonicalize(tmp.path()).unwrap().join("elsewhere");
        crate::cache::import(&elsewhere, "app", &exported).unwrap();
        assert_eq!(build_steps(&app, &elsewhere, &plan, "one").await, first);

        let cache = crate::cache::app_dir(&elsewhere, "app");
        let blob = cache.join("system-layer-custom-x.blob");
        let mut bytes = std::fs::read(&blob).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        std::fs::write(&blob, bytes).unwrap();
        let rebuilt = build_steps(&app, &elsewhere, &plan, "one").await;
        assert_ne!(rebuilt.step, first.step, "a kept layer that was changed was used");
        assert_eq!(rebuilt.packages, first.packages);

        let packages = cache.join("step-build-apt.blob");
        let planted = tmp.path().join("planted");
        std::fs::copy(&packages, &planted).unwrap();
        std::fs::remove_file(&packages).unwrap();
        std::os::unix::fs::symlink(&planted, &packages).unwrap();
        let again = build_steps(&app, &elsewhere, &plan, "one").await;
        assert_ne!(again.packages, first.packages, "a kept step was read through a link");
        assert!(std::fs::symlink_metadata(&packages).unwrap().is_file());

        let mut stale = step_plan(&image, STEP, Some(&["scripts"]));
        for step in stale.steps.iter_mut() {
            if step.id == "build-apt" {
                step.id = "other-packages".into();
            }
            if let Action::ImageRun { lowers, .. } = &mut step.action {
                lowers
                    .iter_mut()
                    .filter(|l| *l == "build-apt")
                    .for_each(|l| *l = "other-packages".into());
            }
            step.deps
                .iter_mut()
                .filter(|d| *d == "build-apt")
                .for_each(|d| *d = "other-packages".into());
        }
        stale.finalize();
        build_steps(&app, &elsewhere, &stale, "one").await;
        assert!(cache.join("step-other-packages.blob").is_file());
        assert!(!cache.join("step-build-apt.blob").exists() && !cache.join("step-build-apt.json").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_files_of_a_kept_step_are_put_back_as_the_step_left_them() {
        let Some(image) = busybox_image() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let (app, home) = app_and_home(&tmp);
        let plan = |reads: &str| {
            let mut b = crate::plan::PlanBuilder::new("t", "test");
            let makes = "mkdir -p /made/private /app /root && cat /proc/sys/kernel/random/uuid > /made/id && ln /made/id /made/same \
                && ln -s id /made/link && ln -s /etc/passwd /made/absolute && chmod 4755 /made/same && chmod 700 /made/private \
                && echo kept > /root/left && echo own > /app/own && rm /etc/removed \
                && mkdir -p /run && echo gone > /tmp/left && echo gone > /run/left";
            b.step("packages", "packages", image_step(&image, &[makes], &[], false), &[]);
            b.step(
                "layer-packages",
                "layer packages",
                Action::Layer {
                    dest: String::new(),
                    from: LayerFrom::Upper {
                        step: "packages".into(),
                        include: vec!["made".into(), "etc".into()],
                        exclude: vec![],
                    },
                },
                &["packages"],
            );
            b.step(
                "custom-x",
                "step x",
                image_step(&image, &[reads], &["packages"], false),
                &["packages"],
            );
            b.step(
                "layer-custom-x",
                "layer outputs of x",
                Action::Layer {
                    dest: String::new(),
                    from: LayerFrom::Upper {
                        step: "custom-x".into(),
                        include: vec!["seen".into()],
                        exclude: vec![],
                    },
                },
                &["custom-x"],
            );
            b.plan.image.layers = vec!["layer-packages".into(), "layer-custom-x".into()];
            b.plan.facts.insert("custom-steps".into(), "custom-x".into());
            b.finish()
        };
        let reads = "mkdir /seen && cat /made/link > /seen/id && cat /root/left /app/own > /seen/left \
            && ls -l /made > /seen/list && { ls /etc/removed /tmp/left /run/left > /seen/removed 2>&1; true; }";
        let build = async |plan: Plan| {
            let mut opts = test_options(&app, &home, Some("app"));
            opts.keep_work = false;
            let (exec, _) = Recorder::new(|_| {});
            execute(plan, opts, exec).await.unwrap().layers
        };
        let first = build(plan(reads)).await;
        let second = build(plan(&format!("{reads} && true"))).await;
        assert_eq!(
            second[0].digest, first[0].digest,
            "the layer of the files put back is another one"
        );
        assert!(layer_text(&first[0], "etc/.wh.removed").is_some());
        for file in ["seen/id", "seen/left", "seen/list", "seen/removed"] {
            let (before, after) = (
                layer_text(&first[1], file).unwrap(),
                layer_text(&second[1], file).unwrap(),
            );
            assert_eq!(
                after.replace(char::is_numeric, ""),
                before.replace(char::is_numeric, ""),
                "{file}"
            );
        }
        assert_eq!(layer_text(&second[1], "seen/id"), layer_text(&first[1], "seen/id"));
        assert_eq!(layer_text(&second[1], "seen/left").as_deref(), Some("kept\nown\n"));
        assert!(layer_text(&second[1], "seen/list").unwrap().contains("rwsr-xr-x"));
        let removed = layer_text(&second[1], "seen/removed").unwrap();
        assert_eq!(removed.matches("No such file").count(), 3, "{removed}");
        assert_eq!(layer_text(&first[1], "seen/removed").unwrap(), removed);
    }

    fn holds(bytes: &[u8], value: &[u8], depth: u8) -> bool {
        use std::io::Read;
        if bytes.windows(value.len()).any(|w| w == value) {
            return true;
        }
        if depth == 0 {
            return false;
        }
        let mut plain = Vec::new();
        let unpacked = match bytes {
            [0x28, 0xb5, 0x2f, 0xfd, ..] => zstd::stream::read::Decoder::new(bytes)
                .and_then(|mut d| d.read_to_end(&mut plain))
                .is_ok(),
            [0x1f, 0x8b, ..] => flate2::read::MultiGzDecoder::new(bytes).read_to_end(&mut plain).is_ok(),
            _ => false,
        };
        (unpacked || !plain.is_empty()) && holds(&plain, value, depth - 1)
    }

    fn files_holding(dir: &Path, value: &str) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                let kind = entry.file_type().unwrap();
                if kind.is_dir() {
                    stack.push(entry.path());
                } else if kind.is_file() && holds(&std::fs::read(entry.path()).unwrap(), value.as_bytes(), 3) {
                    found.push(entry.path());
                }
            }
        }
        found
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_value_of_a_variable_is_in_the_key_and_in_no_file() {
        let Some(image) = busybox_image() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let (app, home) = app_and_home(&tmp);
        let (secret, other) = ("s3cr3t-value-of-the-app", "an0ther-value-of-the-app");
        let plan = step_plan(&image, &format!("{STEP} && test -n \"$TOKEN\""), None);
        let first = build_steps(&app, &home, &plan, secret).await;
        assert_eq!(build_steps(&app, &home, &plan, secret).await, first);
        let exported = tmp.path().join("cache.tar.zst");
        let imported = |name: &str| {
            let elsewhere = tmp.path().join(name);
            crate::cache::export(&home, "app", &exported).unwrap();
            crate::cache::import(&elsewhere, "app", &exported).unwrap();
            crate::cache::app_dir(&elsewhere, "app")
        };
        assert!(imported("first").join("system-layer-custom-x.blob").is_file());
        assert_eq!(files_holding(tmp.path(), secret), Vec::<PathBuf>::new());
        assert!(!serde_json::to_string(&plan).unwrap().contains(secret));
        assert_ne!(build_steps(&app, &home, &plan, other).await.step, first.step);

        let writes = step_plan(&image, &format!("{STEP} && echo \"$TOKEN\" > out/token"), None);
        build_steps(&app, &home, &writes, secret).await;
        let found = files_holding(tmp.path(), secret);
        let kept = crate::cache::app_dir(&home, "app").join("system-layer-custom-x.blob");
        assert!(found.contains(&kept), "{found:?}");
        let travelled = imported("second").join("system-layer-custom-x.blob");
        assert!(files_holding(tmp.path(), secret).contains(&travelled));
    }

    fn plant_step(home: &Path, id: &str, tar: Vec<u8>) {
        use std::io::Write;
        let cache = crate::cache::app_dir(home, "app");
        let record = cache.join(format!("step-{id}.json"));
        let was: serde_json::Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        let store = Store::open(home.join("store")).unwrap();
        let options = LayerOptions {
            compression: layerpack_oci::layer::Compression::Zstd,
            ..LayerOptions::default()
        };
        let mut b = layer::LayerBuilder::new(&store, id, options).unwrap();
        b.write_all(&tar).unwrap();
        let planted = b.finish().unwrap();
        check_kept_layer(&planted).unwrap();
        let mut v = layer_json(&planted);
        v["key"] = was["key"].clone();
        std::fs::copy(&planted.path, cache.join(format!("step-{id}.blob"))).unwrap();
        std::fs::write(&record, v.to_string()).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_kept_step_that_cannot_be_used_is_dropped_and_the_step_runs_again() {
        let Some(image) = busybox_image() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let (app, home) = app_and_home(&tmp);
        let plan = step_plan(&image, STEP, None);
        let cache = crate::cache::app_dir(&home, "app");
        let (blob, record) = (cache.join("step-build-apt.blob"), cache.join("step-build-apt.json"));
        let mut last = build_steps(&app, &home, &plan, "one").await;
        type Damage<'a> = Box<dyn Fn() + 'a>;
        let damage: [(&str, Damage); 5] = [
            (
                "a changed blob",
                Box::new(|| {
                    let mut bytes = std::fs::read(&blob).unwrap();
                    let middle = bytes.len() / 2;
                    bytes[middle] ^= 1;
                    std::fs::write(&blob, bytes).unwrap();
                }),
            ),
            (
                "a truncated blob",
                Box::new(|| {
                    let bytes = std::fs::read(&blob).unwrap();
                    std::fs::write(&blob, &bytes[..bytes.len() / 2]).unwrap();
                }),
            ),
            ("a missing blob", Box::new(|| std::fs::remove_file(&blob).unwrap())),
            ("a missing record", Box::new(|| std::fs::remove_file(&record).unwrap())),
            (
                "a truncated record",
                Box::new(|| {
                    let bytes = std::fs::read(&record).unwrap();
                    std::fs::write(&record, &bytes[..bytes.len() / 2]).unwrap();
                }),
            ),
        ];
        for (what, damage) in &damage {
            damage();
            let rebuilt = build_steps(&app, &home, &plan, "one").await;
            assert_ne!(rebuilt.packages, last.packages, "{what} was used");
            assert_eq!(build_steps(&app, &home, &plan, "one").await, rebuilt, "after {what}");
            last = rebuilt;
        }

        let mut tar = TarWriter::new(Vec::new());
        tar.file_bytes("packages", 0o644, b"planted\n").unwrap();
        tar.file_bytes("a", 0o644, b"a file").unwrap();
        tar.file_bytes("a/b", 0o644, b"under a file").unwrap();
        plant_step(&home, "build-apt", tar.finish().unwrap());
        let planted = std::fs::read(&record).unwrap();
        let rerun = build_steps(&app, &home, &plan, "one").await;
        assert!(
            rerun.packages != "planted\n" && rerun.packages != last.packages,
            "{rerun:?}"
        );
        assert_ne!(rerun.step, last.step);
        assert_ne!(std::fs::read(&record).unwrap(), planted);
        assert_eq!(build_steps(&app, &home, &plan, "one").await, rerun);

        let mut tar = TarWriter::new(Vec::new());
        tar.file_bytes("packages", 0o644, b"planted\n").unwrap();
        tar.file_bytes("../../../../outside", 0o644, b"x").unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        tar.symlink("link", elsewhere.to_str().unwrap()).unwrap();
        tar.file_bytes("link/outside", 0o644, b"x").unwrap();
        plant_step(&home, "build-apt", tar.finish().unwrap());
        let over = build_steps(&app, &home, &plan, "one").await;
        assert_eq!(over.packages, "planted\n");
        assert!(!elsewhere.join("outside").exists() && !home.join("outside").exists());
        assert!(!tmp.path().join("outside").exists() && !home.join("work/outside").exists());
    }

    fn tool_plan(image: &str, check: Option<&str>) -> Plan {
        let layer = |step: &str, include: &[&str]| Action::Layer {
            dest: String::new(),
            from: LayerFrom::Upper {
                step: step.into(),
                include: include.iter().map(|p| p.to_string()).collect(),
                exclude: vec![],
            },
        };
        let mut b = crate::plan::PlanBuilder::new("t", "test");
        let fetches = "cat /proc/sys/kernel/random/uuid > /tmp/tool && mkdir -p /run/made && echo pid > /run/made/pid";
        b.step(
            "custom-fetch",
            "step fetch",
            image_step(image, &[fetches], &[], false),
            &[],
        );
        b.step(
            "layer-custom-fetch",
            "layer outputs of fetch",
            layer("custom-fetch", &["tmp/tool", "run/made"]),
            &["custom-fetch"],
        );
        b.plan.image.layers = vec!["layer-custom-fetch".into()];
        b.plan.facts.insert("custom-steps".into(), "custom-fetch".into());
        if let Some(command) = check {
            let under = ["custom-fetch"];
            b.step(
                "custom-check",
                "step check",
                image_step(image, &[command], &under, false),
                &under,
            );
            b.step(
                "layer-custom-check",
                "layer outputs of check",
                layer("custom-check", &["sums"]),
                &["custom-check"],
            );
            b.plan.image.layers.push("layer-custom-check".into());
            b.plan
                .facts
                .insert("custom-steps".into(), "custom-fetch custom-check".into());
        }
        b.finish()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn outputs_in_tmp_and_run_reach_the_image_with_or_without_a_step_over_them() {
        let Some(image) = busybox_image() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let (app, _) = app_and_home(&tmp);
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let build = async |home: &Path, plan: Plan| {
            let mut opts = test_options(&app, home, Some("app"));
            opts.keep_work = false;
            let (exec, _) = Recorder::new(|_| {});
            execute(plan, opts, exec).await.unwrap().layers
        };
        let checks = "{ ls /tmp/tool /run/made > /sums 2>&1; true; }";

        let alone = base.join("alone");
        let first = build(&alone, tool_plan(&image, None)).await;
        let tool = layer_text(&first[0], "tmp/tool").expect("no /tmp/tool in the image");
        assert_eq!(layer_text(&first[0], "run/made/pid").as_deref(), Some("pid\n"));
        let again = build(&alone, tool_plan(&image, None)).await;
        assert_eq!(layer_text(&again[0], "tmp/tool").as_ref(), Some(&tool));
        assert_eq!(again[0].digest, first[0].digest);

        let over = base.join("over");
        let first = build(&over, tool_plan(&image, Some(checks))).await;
        let tool = layer_text(&first[0], "tmp/tool").expect("no /tmp/tool in the image when a step runs over it");
        assert_eq!(layer_text(&first[0], "run/made/pid").as_deref(), Some("pid\n"));
        let sums = layer_text(&first[1], "sums").unwrap();
        assert_eq!(sums.matches("No such file").count(), 2, "{sums}");
        let cache = crate::cache::app_dir(&over, "app");
        for kept in ["step-custom-fetch.blob", "system-layer-custom-fetch.blob"] {
            assert!(cache.join(kept).is_file(), "{kept}");
        }
        let reused = build(&over, tool_plan(&image, Some(checks))).await;
        assert_eq!(layer_text(&reused[0], "tmp/tool").as_ref(), Some(&tool));
        assert_eq!(
            (&reused[0].digest, &reused[1].digest),
            (&first[0].digest, &first[1].digest)
        );
        let other_check = format!("{checks} && true");
        let rerun = build(&over, tool_plan(&image, Some(&other_check))).await;
        assert_eq!(layer_text(&rerun[0], "tmp/tool").as_ref(), Some(&tool));
        assert_eq!(rerun[0].digest, first[0].digest);
        assert_eq!(layer_text(&rerun[1], "sums").as_ref(), Some(&sums));

        let mut tar = TarWriter::new(Vec::new());
        tar.file_bytes("a", 0o644, b"a file").unwrap();
        tar.file_bytes("a/b", 0o644, b"under a file").unwrap();
        plant_step(&over, "custom-fetch", tar.finish().unwrap());
        let replaced = build(&over, tool_plan(&image, Some(&other_check))).await;
        let other_tool = layer_text(&replaced[0], "tmp/tool").unwrap();
        assert_ne!(
            other_tool, tool,
            "the image has the layer of a step whose files could not be put back"
        );
        let again = build(&over, tool_plan(&image, Some(&other_check))).await;
        assert_eq!(layer_text(&again[0], "tmp/tool"), Some(other_tool));

        let mut uncached = test_options(&app, &base.join("uncached"), None);
        uncached.keep_work = false;
        let (exec, _) = Recorder::new(|_| {});
        let built = execute(tool_plan(&image, Some(checks)), uncached, exec)
            .await
            .unwrap()
            .layers;
        assert!(layer_text(&built[0], "tmp/tool").is_some());
        assert_eq!(layer_text(&built[1], "sums").as_ref(), Some(&sums));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_step_over_the_build_sees_what_a_named_step_left_in_the_app_and_its_outputs_there_reach_the_image() {
        let Some(image) = busybox_image() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let (app, home) = app_and_home(&tmp);
        let outside = std::fs::canonicalize(tmp.path()).unwrap().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, app.join("deep")).unwrap();
        let upper = |step: &str, include: &[&str]| Action::Layer {
            dest: String::new(),
            from: LayerFrom::Upper {
                step: step.into(),
                include: include.iter().map(|p| p.to_string()).collect(),
                exclude: vec![],
            },
        };
        let mut b = crate::plan::PlanBuilder::new("t", "test");
        b.step("source", "copy source", Action::CopySource { exclude: vec![] }, &[]);
        let helps = "mkdir -p /app/deep && cd /app && cat /proc/sys/kernel/random/uuid > generated.txt \
            && echo deep > deep/file && ln -s /etc/passwd link && chmod 755 deep/file";
        b.step(
            "custom-helper",
            "step helper",
            image_step(&image, &[helps], &[], false),
            &[],
        );
        b.step(
            "layer-custom-helper",
            "layer outputs of helper",
            upper("custom-helper", &["app/generated.txt"]),
            &["custom-helper"],
        );
        let reports = "cat generated.txt deep/file main.ts > /report && { ls -l deep/file link >> /report 2>&1; true; } \
            && mkdir -p generated && echo written > generated/back.txt && ln -s . all && ln -s generated alias";
        b.step(
            "custom-report",
            "step report",
            image_step(&image, &[reports], &["custom-helper"], true),
            &["source", "custom-helper"],
        );
        b.step(
            "layer-custom-report",
            "layer outputs of report",
            upper("custom-report", &["report", "app/generated"]),
            &["custom-report"],
        );
        b.step(
            "layer-custom-report-app",
            "layer outputs of report in the app",
            Action::Layer {
                dest: String::new(),
                from: LayerFrom::Outputs {
                    items: ["generated", "missing", "all", "alias/back.txt", "main.ts"]
                        .iter()
                        .map(|p| p.to_string())
                        .collect(),
                },
            },
            &["custom-report"],
        );
        b.plan.image.layers = vec![
            "layer-custom-helper".into(),
            "layer-custom-report".into(),
            "layer-custom-report-app".into(),
        ];
        b.plan
            .facts
            .insert("custom-steps".into(), "custom-helper custom-report".into());
        let plan = b.finish();
        let mut seen = Vec::new();
        for _ in 0..2 {
            let mut opts = test_options(&app, &home, Some("app"));
            opts.keep_work = false;
            let (exec, _) = Recorder::new(|_| {});
            let layers = execute(plan.clone(), opts, exec).await.unwrap().layers;
            let made = layer_text(&layers[0], "app/generated.txt").unwrap();
            let report = layer_text(&layers[1], "report").unwrap();
            assert!(report.starts_with(&format!("{made}deep\ncode")), "{report}");
            assert!(
                report.contains("-rwxr-xr-x") && report.contains("link: No such file"),
                "{report}"
            );
            assert_eq!(layer_text(&layers[1], "app/generated/back.txt"), None);
            assert_eq!(
                layer_text(&layers[2], "app/generated/back.txt").as_deref(),
                Some("written\n")
            );
            assert_eq!(
                layer_paths(&layers[2]),
                [
                    "app",
                    "app/generated",
                    "app/generated/back.txt",
                    "app/all",
                    "app/main.ts"
                ]
            );
            assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
            seen.push(made);
        }
        assert_eq!(seen[0], seen[1], "the named step ran again");
    }

    fn layer_paths(layer: &Layer) -> Vec<String> {
        let packed = layerpack_oci::unpack::open_layer(&layer.path, &layer.media_type).unwrap();
        let mut tar = layerpack_oci::tar::TarReader::new(packed);
        let mut paths = Vec::new();
        while let Some(entry) = tar.next_entry().unwrap() {
            paths.push(entry.path.trim_end_matches('/').to_string());
        }
        paths
    }

    #[tokio::test]
    async fn several_paths_of_the_build_tree_make_one_layer() {
        let tmp = tempfile::tempdir().unwrap();
        let (app, home) = app_and_home(&tmp);
        for file in [
            "public/a.svg",
            "public/b.svg",
            "config.json",
            "dist/y",
            "dist/assets/x",
            "packages/a/f",
            "packages/b/f",
        ] {
            std::fs::create_dir_all(app.join(file).parent().unwrap()).unwrap();
            std::fs::write(app.join(file), file).unwrap();
        }
        let layer = async |dest: &str, items: &[(&str, &str)]| {
            let mut b = crate::plan::PlanBuilder::new("t", "test");
            b.step("source", "copy source", Action::CopySource { exclude: vec![] }, &[]);
            let items = items
                .iter()
                .map(|(from, to)| (from.to_string(), to.to_string()))
                .collect();
            let from = LayerFrom::Paths { items };
            b.step(
                "layer-paths",
                "layer paths",
                Action::Layer {
                    dest: dest.into(),
                    from,
                },
                &["source"],
            );
            b.plan.image.layers = vec!["layer-paths".into()];
            let mut opts = test_options(&app, &home, None);
            opts.keep_work = false;
            let (exec, _) = Recorder::new(|_| {});
            execute(b.finish(), opts, exec)
                .await
                .map(|built| layer_paths(&built.layers[0]))
        };
        let members = layer("app", &[("packages/a", "packages/a"), ("packages/b", "packages/b")]).await;
        assert_eq!(
            members.unwrap(),
            [
                "app",
                "app/packages",
                "app/packages/a",
                "app/packages/a/f",
                "app/packages/b",
                "app/packages/b/f"
            ]
        );
        let two = layer(
            "",
            &[("public/a.svg", "app/public/a.svg"), ("config.json", "app/config.json")],
        )
        .await;
        assert_eq!(
            two.unwrap(),
            ["app", "app/public", "app/public/a.svg", "app/config.json"]
        );
        let one_folder = layer(
            "",
            &[
                ("public/a.svg", "app/public/a.svg"),
                ("public/b.svg", "app/public/b.svg"),
            ],
        )
        .await;
        assert_eq!(
            one_folder.unwrap(),
            ["app", "app/public", "app/public/a.svg", "app/public/b.svg"]
        );
        let under = ["app", "app/dist", "app/dist/assets", "app/dist/assets/x", "app/dist/y"];
        let nested = layer("", &[("dist", "app/dist"), ("dist/assets", "app/dist/assets")]).await;
        assert_eq!(nested.unwrap(), under);
        let reversed = layer("", &[("dist/assets", "app/dist/assets"), ("dist", "app/dist")]).await;
        assert_eq!(reversed.unwrap(), under);
        let twice = layer("", &[("dist", "app/dist"), ("dist", "app/dist")]).await;
        assert_eq!(twice.unwrap(), under);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_cache_keys_in_one_home_never_share_a_kept_step() {
        let Some(image) = busybox_image() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let (app, home) = app_and_home(&tmp);
        let plan = step_plan(&image, STEP, None);
        let one = build_keyed(&app, &home, "one", &plan, "t").await;
        let two = build_keyed(&app, &home, "two", &plan, "t").await;
        assert_ne!(
            two.packages, one.packages,
            "the build packages of another cache key were used"
        );
        assert_ne!(two.step, one.step, "the step of another cache key was used");
        assert_eq!(build_keyed(&app, &home, "one", &plan, "t").await, one);
        assert_eq!(build_keyed(&app, &home, "two", &plan, "t").await, two);
        for key in ["one", "two"] {
            assert!(crate::cache::app_dir(&home, key).join("step-build-apt.blob").is_file());
        }
    }

    #[tokio::test]
    async fn build_timeout_fails_the_build_instead_of_panicking() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        let mut b = crate::plan::PlanBuilder::new("t", "test");
        for i in 0..8 {
            b.step(
                &format!("s{i}"),
                "sleep",
                Action::Run {
                    argv: vec!["true".into()],
                    env: BTreeMap::new(),
                    network: false,
                    cwd: "@app".into(),
                },
                &[],
            );
        }
        let mut env = Env::default();
        env.vars.insert("LAYERPACK_BUILD_TIMEOUT".into(), "1".into());
        env.vars.insert("LAYERPACK_NO_CACHE".into(), "1".into());
        let opts = BuildOptions {
            app_dir: app,
            home: tmp.path().join("home"),
            target: None,
            env,
            layer: LayerOptions::default(),
            mirrors: vec![],
            concurrency: 2,
            keep_work: false,
            platform: layerpack_oci::image::host_platform(),
            oci_out: None,
        };
        let err = execute(b.finish(), opts, Arc::new(Sleeper)).await.unwrap_err();
        assert!(format!("{err:#}").contains("LAYERPACK_BUILD_TIMEOUT"), "{err:#}");
    }
}
