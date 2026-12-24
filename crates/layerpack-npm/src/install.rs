#[cfg(test)]
use crate::lockfile::LockEntry;
use crate::lockfile::{PackageLock, bins_of, package_name_from_path};
use anyhow::{Context, Result, anyhow, bail};
use flate2::read::GzDecoder;
use futures::future::try_join_all;
use layerpack_fetch::Fetcher;
use layerpack_oci::tar::{Entry, Kind, TarReader, TarWriter, normalize_mode};
use layerpack_store::nofollow::{Dir, DirCache};
use layerpack_store::{Integrity, StoredBlob};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub type Bins = Vec<(String, String)>;

#[derive(Clone, Debug)]
pub struct Platform {
    pub os: String,
    pub cpu: String,
    pub libc: String,
}

impl Default for Platform {
    fn default() -> Self {
        let cpu = match std::env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            other => other,
        };
        Platform {
            os: "linux".into(),
            cpu: cpu.into(),
            libc: "glibc".into(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct InstallOptions {
    pub include_dev: bool,
    pub include_optional: bool,
    pub platform: Platform,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Registry { url: String, integrity: Option<Integrity> },
    Link { target: String },
    Git { url: String },
    Bundled,
}

#[derive(Clone, Debug)]
pub struct InstallPackage {
    pub path: String,
    pub name: String,
    pub version: String,
    pub source: Source,
    pub bins: Option<Vec<(String, String)>>,
    pub has_install_script: bool,
    pub optional: bool,
    pub dev: bool,
}

#[derive(Clone, Debug)]
pub struct Link {
    pub path: String,
    pub target: String,
}

#[derive(Clone, Debug, Default)]
pub struct BinDir {
    pub dir: String,
    pub packages: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct InstallPlan {
    pub packages: Vec<InstallPackage>,
    pub links: Vec<Link>,
    pub bin_dirs: Vec<BinDir>,
    pub known_bins: HashMap<String, Vec<(String, String)>>,
    pub skipped_platform: Vec<String>,
}

fn matches_list(list: &Option<Vec<String>>, value: &str) -> bool {
    let Some(list) = list else { return true };
    if list.is_empty() {
        return true;
    }
    let negs: Vec<&str> = list.iter().filter_map(|s| s.strip_prefix('!')).collect();
    if negs.contains(&value) {
        return false;
    }
    let pos: Vec<&String> = list.iter().filter(|s| !s.starts_with('!')).collect();
    pos.is_empty() || pos.iter().any(|s| s.as_str() == value || s.as_str() == "any")
}

pub fn platform_matches(
    os: &Option<Vec<String>>,
    cpu: &Option<Vec<String>>,
    libc: &Option<Vec<String>>,
    p: &Platform,
) -> bool {
    matches_list(os, &p.os) && matches_list(cpu, &p.cpu) && matches_list(libc, &p.libc)
}

pub fn inferred_libc(name: &str, libc: &Option<Vec<String>>) -> Option<Vec<String>> {
    if libc.is_some() {
        return libc.clone();
    }
    let short = name.rsplit('/').next().unwrap_or(name);
    if short.contains("linuxmusl") || short.ends_with("-musl") || short.contains("-musl-") {
        return Some(vec!["musl".into()]);
    }
    if short.ends_with("-gnu") || short.contains("-gnu-") {
        return Some(vec!["glibc".into()]);
    }
    None
}

const NAME_OS: &[(&str, &str)] = &[
    ("darwin", "darwin"),
    ("win32", "win32"),
    ("windows", "win32"),
    ("freebsd", "freebsd"),
    ("openbsd", "openbsd"),
    ("netbsd", "netbsd"),
    ("sunos", "sunos"),
    ("android", "android"),
    ("aix", "aix"),
    ("linux", "linux"),
    ("linuxmusl", "linux"),
    ("webcontainers", "webcontainers"),
];
const NAME_CPU: &[&str] = &[
    "x64",
    "arm64",
    "arm",
    "ia32",
    "ppc64",
    "ppc64le",
    "s390x",
    "riscv64",
    "loong64",
    "mips64el",
    "wasm32",
    "universal",
];

pub fn inferred_os_cpu(name: &str) -> (Option<Vec<String>>, Option<Vec<String>>) {
    let short = name.rsplit('/').next().unwrap_or(name);
    let parts: Vec<&str> = short.split('-').collect();
    for (i, w) in parts.iter().enumerate() {
        let Some(&(_, os)) = NAME_OS.iter().find(|(token, _)| token == w) else {
            continue;
        };
        let cpu = parts.get(i + 1).filter(|c| NAME_CPU.contains(c));
        if let Some(cpu) = cpu {
            let cpu = if *cpu == "universal" {
                "x64".to_string()
            } else {
                cpu.to_string()
            };
            let cpus = if short.contains("universal") {
                vec!["x64".to_string(), "arm64".to_string()]
            } else {
                vec![cpu]
            };
            return (Some(vec![os.to_string()]), Some(cpus));
        }
    }
    if parts.len() >= 2 && parts[parts.len() - 1] == "wasm32" {
        return (None, Some(vec!["wasm32".to_string()]));
    }
    (None, None)
}

pub fn platform_matches_named(
    name: &str,
    os: &Option<Vec<String>>,
    cpu: &Option<Vec<String>>,
    libc: &Option<Vec<String>>,
    p: &Platform,
) -> bool {
    let (ios, icpu) = if os.is_none() && cpu.is_none() {
        inferred_os_cpu(name)
    } else {
        (None, None)
    };
    platform_matches(
        &os.clone().or(ios),
        &cpu.clone().or(icpu),
        &inferred_libc(name, libc),
        p,
    )
}

#[cfg(test)]
fn platform_ok(e: &LockEntry, p: &Platform) -> bool {
    let name = e.name.clone().unwrap_or_default();
    platform_matches_named(&name, &e.os, &e.cpu, &e.libc, p)
}

pub fn parent_node_modules(path: &str) -> Option<(&str, &str)> {
    let idx = path.rfind("node_modules/")?;
    Some((
        &path[..idx + "node_modules".len()],
        &path[idx + "node_modules/".len()..],
    ))
}

impl InstallPlan {
    pub fn from_lock(lock: &PackageLock, opts: &InstallOptions) -> Result<Self> {
        let mut out = InstallPlan::default();
        let mut skipped: Vec<String> = Vec::new();
        let mut bin_dirs: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (path, e) in &lock.packages {
            if path.is_empty() || !path.contains("node_modules/") {
                if !path.is_empty() {
                    let bins = bins_of(e.name.as_deref().unwrap_or(""), &e.bin);
                    if !bins.is_empty() {
                        out.known_bins.insert(path.clone(), bins);
                    }
                }
                continue;
            }
            if skipped
                .iter()
                .any(|s| path.strip_prefix(s.as_str()).is_some_and(|rest| rest.starts_with('/')))
            {
                continue;
            }
            let keep = if e.dev_optional {
                opts.include_dev || opts.include_optional
            } else {
                (!e.dev || opts.include_dev) && (!e.optional || opts.include_optional)
            };
            if !keep {
                skipped.push(path.clone());
                continue;
            }
            let name = e
                .name
                .clone()
                .unwrap_or_else(|| package_name_from_path(path).to_string());
            if !platform_matches_named(&name, &e.os, &e.cpu, &e.libc, &opts.platform) {
                skipped.push(path.clone());
                out.skipped_platform.push(path.clone());
                continue;
            }
            if let Some((nm, _)) = parent_node_modules(path) {
                bin_dirs.entry(nm.to_string()).or_default().push(path.clone());
            }
            if e.link {
                let target = e
                    .resolved
                    .clone()
                    .ok_or_else(|| anyhow!("link {path} without resolved"))?;
                if let Some(t) = lock.packages.get(&target) {
                    let bins = bins_of(&name, &t.bin);
                    if !bins.is_empty() {
                        out.known_bins.insert(path.clone(), bins);
                    }
                }
                out.links.push(Link {
                    path: path.clone(),
                    target: relative_link(Path::new(path), Path::new(&target)),
                });
                continue;
            }
            let source = if e.in_bundle {
                Source::Bundled
            } else {
                let resolved = e.resolved.clone().unwrap_or_default();
                if resolved.starts_with("git+") || resolved.starts_with("github:") || resolved.starts_with("git:") {
                    Source::Git { url: resolved }
                } else if resolved.starts_with("http://") || resolved.starts_with("https://") {
                    let integrity = match &e.integrity {
                        Some(i) => Some(Integrity::parse_sri(i).with_context(|| format!("integrity of {path}"))?),
                        None => None,
                    };
                    Source::Registry {
                        url: resolved,
                        integrity,
                    }
                } else if let Some(target) = resolved.strip_prefix("file:") {
                    out.links.push(Link {
                        path: path.clone(),
                        target: relative_link(Path::new(path), Path::new(target)),
                    });
                    continue;
                } else if resolved.is_empty() {
                    let version = e.version.clone().unwrap_or_default();
                    if version.is_empty() {
                        bail!("{path} has no resolved URL or version in package-lock.json");
                    }
                    let integrity = match &e.integrity {
                        Some(i) => Some(Integrity::parse_sri(i)?),
                        None => None,
                    };
                    Source::Registry {
                        url: default_registry_url(&name, &version),
                        integrity,
                    }
                } else {
                    bail!("unsupported resolved URL for {path}: {resolved}");
                }
            };
            out.packages.push(InstallPackage {
                path: path.clone(),
                name: name.clone(),
                version: e.version.clone().unwrap_or_default(),
                source,
                bins: Some(bins_of(&name, &e.bin)),
                has_install_script: e.has_install_script,
                optional: e.optional || e.dev_optional,
                dev: e.dev,
            });
        }
        out.bin_dirs = bin_dirs
            .into_iter()
            .map(|(dir, packages)| BinDir { dir, packages })
            .collect();
        Ok(out)
    }

    pub fn check_paths(&self) -> Result<()> {
        for path in self
            .packages
            .iter()
            .map(|p| &p.path)
            .chain(self.links.iter().map(|l| &l.path))
        {
            safe_rel_path(path)?;
        }
        Ok(())
    }
}

pub fn default_registry_url(name: &str, version: &str) -> String {
    let short = name.rsplit('/').next().unwrap_or(name);
    format!("https://registry.npmjs.org/{name}/-/{short}-{version}.tgz")
}

pub type Tarballs = HashMap<String, StoredBlob>;

pub fn git_tarball_url(url: &str) -> Option<String> {
    let (repo, commit) = url.rsplit_once('#')?;
    if commit.len() < 7 || !commit.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let repo = repo
        .trim_start_matches("git+")
        .trim_start_matches("ssh://")
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("git://")
        .trim_start_matches("git@");
    let path = if let Some(rest) = repo.strip_prefix("github:") {
        rest.to_string()
    } else if let Some(rest) = repo
        .strip_prefix("github.com/")
        .or_else(|| repo.strip_prefix("github.com:"))
    {
        rest.to_string()
    } else if !repo.contains(':') && !repo.contains('.') && repo.matches('/').count() == 1 {
        repo.to_string()
    } else {
        return None;
    };
    let path = path.trim_end_matches(".git");
    Some(format!("https://codeload.github.com/{path}/tar.gz/{commit}"))
}

pub async fn fetch_all(fetcher: &Fetcher, plan: &InstallPlan) -> Result<Tarballs> {
    let mut unique: BTreeMap<String, Option<Integrity>> = BTreeMap::new();
    for p in &plan.packages {
        match &p.source {
            Source::Registry { url, integrity } => {
                unique.entry(url.clone()).or_insert_with(|| integrity.clone());
            }
            Source::Git { url } => {
                let t = git_tarball_url(url).ok_or_else(|| {
                    anyhow!(
                        "git dependency {} ({url}) is only supported for GitHub repositories pinned to a commit",
                        p.path
                    )
                })?;
                unique.entry(t).or_insert(None);
            }
            _ => {}
        }
    }
    let futs = unique.into_iter().map(|(url, integrity)| async move {
        let what = url.rsplit('/').next().unwrap_or(&url).to_string();
        let blob = fetcher.blob_capped(&what, &url, integrity, MAX_TARBALL).await?;
        Ok::<_, anyhow::Error>((url, blob))
    });
    let results = try_join_all(futs).await?;
    Ok(results.into_iter().collect())
}

pub fn blob_for<'a>(tarballs: &'a Tarballs, p: &InstallPackage) -> Option<&'a StoredBlob> {
    match &p.source {
        Source::Registry { url, .. } => tarballs.get(url),
        Source::Git { url } => git_tarball_url(url).and_then(|t| tarballs.get(&t)),
        _ => None,
    }
}

fn fetched(p: &InstallPackage) -> bool {
    matches!(p.source, Source::Registry { .. } | Source::Git { .. })
}

fn clean_rel(path: &str) -> Option<String> {
    let mut parts = Vec::new();
    for c in path.split('/') {
        match c {
            "" | "." => {}
            ".." => return None,
            c => parts.push(c),
        }
    }
    if parts.is_empty() { None } else { Some(parts.join("/")) }
}

pub struct TarEntry {
    pub rel: String,
    pub kind: Kind,
    pub mode: u32,
    pub data: Vec<u8>,
}

/// Most bytes one package tarball may unpack to, so a small gzip bomb cannot exhaust memory or disk.
/// The largest real packages stay well below it: onnxruntime-node 1.30 is 301 MB unpacked and
/// @next/swc-linux-x64-gnu 16.4 is 101 MB (npm registry `dist.unpackedSize`).
const MAX_UNPACKED: u64 = 1 << 30;
pub const MAX_TARBALL: u64 = MAX_UNPACKED;

fn count_unpacked(total: &mut u64, e: &Entry) -> Result<()> {
    *total = total.saturating_add(e.size);
    if *total > MAX_UNPACKED {
        bail!(
            "tarball unpacks to more than {} MiB (at {})",
            MAX_UNPACKED >> 20,
            e.path
        );
    }
    Ok(())
}

pub fn read_tarball(blob: &Path) -> Result<Vec<TarEntry>> {
    let mut tr = open_tarball(blob)?;
    let mut out = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut unpacked = 0;
    while let Some(e) = tr.next_entry()? {
        count_unpacked(&mut unpacked, &e)?;
        if !matches!(e.kind, Kind::File | Kind::Dir) {
            continue;
        }
        let rel = match e.path.split_once('/') {
            Some((_, rest)) => rest,
            None => continue,
        };
        let Some(rel) = clean_rel(rel) else { continue };
        let data = if e.kind == Kind::File {
            tr.read_data()?
        } else {
            Vec::new()
        };
        if let Some(&i) = seen.get(&rel) {
            out[i] = TarEntry {
                rel,
                kind: e.kind,
                mode: e.mode,
                data,
            };
            continue;
        }
        seen.insert(rel.clone(), out.len());
        out.push(TarEntry {
            rel,
            kind: e.kind,
            mode: e.mode,
            data,
        });
    }
    Ok(out)
}

pub fn bins_from_package_json(name: &str, data: &[u8], files: &[TarEntry]) -> Bins {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(data) else {
        return Vec::new();
    };
    let bins = bins_of(name, &v.get("bin").cloned());
    if !bins.is_empty() {
        return bins;
    }
    if let Some(dir) = v.get("directories").and_then(|d| d.get("bin")).and_then(|b| b.as_str())
        && let Some(dir) = clean_rel(dir)
    {
        let prefix = format!("{dir}/");
        return files
            .iter()
            .filter(|f| f.kind == Kind::File && f.rel.starts_with(&prefix) && !f.rel[prefix.len()..].contains('/'))
            .map(|f| (f.rel[prefix.len()..].to_string(), f.rel.clone()))
            .collect();
    }
    Vec::new()
}

fn package_bins(p: &InstallPackage, package_json: Option<&[u8]>, files: &[TarEntry]) -> Bins {
    match &p.bins {
        Some(b) => b.clone(),
        None => package_json
            .map(|d| bins_from_package_json(&p.name, d, files))
            .unwrap_or_default(),
    }
}

/// Sets the mode of a ustar header block and recomputes its checksum.
fn set_header_mode(h: &mut [u8], mode: u32) {
    h[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
    h[148..156].fill(b' ');
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
}

/// Re-roots one package tarball under `prefix/p.path`, streaming each file straight into the fragment. Dirs in `head`
/// (ancestors of other packages, which the layer's head already has) are not written again.
fn package_fragment(prefix: &str, p: &InstallPackage, blob: &Path, head: &BTreeSet<String>) -> Result<(Vec<u8>, Bins)> {
    let (frag, bins, seen) = fragment_pass(prefix, p, blob, head, None)?;
    if seen.values().all(|&n| n == 1) {
        return Ok((frag, bins));
    }
    // A tarball can name one file twice (`package/./dist/x.js` and `package/dist/x.js` in @rollup/plugin-alias
    // 5.1.1). Extracting it the last one wins, so a second pass writes only each file's last entry.
    let (frag, bins, _) = fragment_pass(prefix, p, blob, head, Some(&seen))?;
    Ok((frag, bins))
}

/// One pass over the tarball; `last` (entries per file, from a previous pass) keeps only each file's last entry.
/// Returns the fragment, the package's bins and how many entries each file had.
fn fragment_pass(
    prefix: &str,
    p: &InstallPackage,
    blob: &Path,
    head: &BTreeSet<String>,
    last: Option<&HashMap<String, usize>>,
) -> Result<(Vec<u8>, Bins, HashMap<String, usize>)> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut tr = open_tarball(blob)?;
    let compressed = std::fs::metadata(blob).map_or(0, |m| m.len() as usize);
    // Pre-size for typical packages, but never trust a large blob before its entries are checked against the cap.
    let mut tw = TarWriter::new(Vec::with_capacity(compressed.saturating_mul(3).min(64 << 20)));
    let mut dirs: HashSet<String> = HashSet::new();
    let root = if prefix.is_empty() {
        p.path.clone()
    } else {
        format!("{prefix}/{}", p.path)
    };
    if !head.contains(&root) {
        tw.dir(&root, 0o755)?;
    }
    dirs.insert(root.clone());
    // Bins may only be known once package.json is read, so remember each file's header to fix its mode later.
    let mut files: Vec<TarEntry> = Vec::new();
    let mut headers: Vec<usize> = Vec::new();
    let mut package_json: Option<Vec<u8>> = None;
    let mut unpacked = 0;
    while let Some(e) = tr.next_entry()? {
        count_unpacked(&mut unpacked, &e)?;
        if !matches!(e.kind, Kind::File | Kind::Dir) {
            continue;
        }
        let Some((_, rest)) = e.path.split_once('/') else {
            continue;
        };
        let Some(rel) = clean_rel(rest) else { continue };
        let parts: Vec<&str> = rel.split('/').collect();
        let upto = if e.kind == Kind::Dir {
            parts.len()
        } else {
            parts.len() - 1
        };
        let mut acc = root.clone();
        for part in &parts[..upto] {
            acc.push('/');
            acc.push_str(part);
            if !head.contains(&acc) && dirs.insert(acc.clone()) {
                tw.dir(&acc, 0o755)?;
            }
        }
        if e.kind == Kind::Dir {
            continue;
        }
        let n = seen.entry(rel.clone()).or_default();
        *n += 1;
        let n = *n;
        if last.is_some_and(|l| l.get(&rel) != Some(&n)) {
            continue;
        }
        let path = format!("{root}/{rel}");
        let mode = normalize_mode(e.mode, Kind::File);
        let size = if rel == "package.json" {
            let data = tr.read_data()?;
            tw.file_bytes(&path, mode, &data)?;
            let n = data.len();
            package_json = Some(data);
            n
        } else {
            tw.file_reader(&path, mode, e.size, &mut tr.data())?;
            e.size as usize
        };
        headers.push(tw.get_mut().len() - size.next_multiple_of(512) - 512);
        files.push(TarEntry {
            rel,
            kind: Kind::File,
            mode,
            data: Vec::new(),
        });
    }
    let bins = package_bins(p, package_json.as_deref(), &files);
    let execs: HashSet<String> = bins.iter().filter_map(|(_, t)| clean_rel(t)).collect();
    let buf = tw.get_mut();
    for (f, &at) in files.iter().zip(&headers) {
        if f.mode != 0o755 && execs.contains(&f.rel) {
            set_header_mode(&mut buf[at..at + 512], 0o755);
        }
    }
    Ok((take(tw), bins, seen))
}

fn take(mut tw: TarWriter<Vec<u8>>) -> Vec<u8> {
    std::mem::take(tw.get_mut())
}

fn bin_links(plan: &InstallPlan, bins: &HashMap<String, Bins>) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let link_targets: HashMap<&str, &str> = plan
        .links
        .iter()
        .map(|l| (l.path.as_str(), l.target.as_str()))
        .collect();
    for bd in &plan.bin_dirs {
        for pkg in &bd.packages {
            let list = bins.get(pkg).or_else(|| plan.known_bins.get(pkg));
            let Some(list) = list else { continue };
            let real = match link_targets.get(pkg.as_str()) {
                Some(t) => normalize_join(Path::new(pkg).parent().unwrap_or(Path::new("")), t),
                None => pkg.clone(),
            };
            for (name, target) in list {
                let Some(t) = clean_rel(target) else { continue };
                if name.contains('/') || name.is_empty() || name == "." || name == ".." {
                    continue;
                }
                let from = format!("{}/.bin/{name}", bd.dir);
                let to = format!("{real}/{t}");
                out.entry(bd.dir.clone())
                    .or_default()
                    .entry(name.clone())
                    .or_insert_with(|| relative_link(Path::new(&from), Path::new(&to)));
            }
        }
    }
    out
}

fn normalize_join(base: &Path, rel: &str) -> String {
    let mut parts: Vec<String> = base
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    for c in rel.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other.to_string()),
        }
    }
    parts.join("/")
}

pub fn stream_node_modules(
    plan: &InstallPlan,
    tarballs: &Tarballs,
    prefix: &str,
    filter: impl Fn(&InstallPackage) -> bool + Sync,
    sink: &mut dyn FnMut(Vec<u8>) -> Result<()>,
) -> Result<()> {
    plan.check_paths()?;
    let mut pkgs: Vec<&InstallPackage> = plan.packages.iter().filter(|p| filter(p)).collect();
    pkgs.sort_by(|a, b| a.path.cmp(&b.path));
    let mut head_dirs = BTreeSet::new();
    let mut acc = String::new();
    for c in prefix.split('/').filter(|c| !c.is_empty()) {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(c);
        head_dirs.insert(acc.clone());
    }
    let base = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}/")
    };
    let mut ancestors = |path: &str| {
        let parts: Vec<&str> = path.split('/').collect();
        let mut acc = prefix.to_string();
        for part in &parts[..parts.len().saturating_sub(1)] {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(part);
            head_dirs.insert(acc.clone());
        }
    };
    for p in &pkgs {
        ancestors(&p.path);
    }
    for l in &plan.links {
        ancestors(&l.path);
    }
    let mut head = TarWriter::new(Vec::new());
    for d in &head_dirs {
        head.dir(d, 0o755)?;
    }
    let mut links = plan.links.clone();
    links.sort_by(|a, b| a.path.cmp(&b.path));
    for l in &links {
        head.symlink(&format!("{base}{}", l.path), &l.target)?;
    }
    sink(take(head))?;
    let wanted: Vec<&InstallPackage> = pkgs.iter().copied().filter(|p| fetched(p)).collect();
    let window = (rayon::current_num_threads() * 2).max(4);
    let mut bins: HashMap<String, Bins> = HashMap::new();
    for win in wanted.chunks(window) {
        let bodies: Vec<Result<(String, Vec<u8>, Bins)>> = win
            .par_iter()
            .map(|p| {
                let blob = blob_for(tarballs, p).ok_or_else(|| anyhow!("missing tarball for {}", p.path))?;
                let (frag, bins) = package_fragment(prefix, p, &blob.path, &head_dirs)
                    .with_context(|| format!("reading tarball of {}", p.path))?;
                Ok((p.path.clone(), frag, bins))
            })
            .collect();
        for b in bodies {
            let (path, frag, b) = b?;
            sink(frag)?;
            if !b.is_empty() {
                bins.insert(path, b);
            }
        }
    }
    let mut tail = TarWriter::new(Vec::new());
    for (dir, entries) in bin_links(plan, &bins) {
        tail.dir(&format!("{base}{dir}/.bin"), 0o755)?;
        for (name, target) in entries {
            tail.symlink(&format!("{base}{dir}/.bin/{name}"), &target)?;
        }
    }
    sink(take(tail))?;
    Ok(())
}

pub fn relative_link(from: &Path, to: &Path) -> String {
    let from_dir: Vec<_> = from.parent().map(|p| p.components().collect()).unwrap_or_default();
    let to_c: Vec<_> = to.components().collect();
    let mut common = 0;
    while common < from_dir.len() && common < to_c.len() && from_dir[common] == to_c[common] {
        common += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..from_dir.len() {
        parts.push("..".into());
    }
    for c in &to_c[common..] {
        parts.push(c.as_os_str().to_string_lossy().into_owned());
    }
    if parts.is_empty() { ".".into() } else { parts.join("/") }
}

const TYPE_FILES: &[&str] = &[".d.ts", ".d.mts", ".d.cts", ".ts", ".tsx", ".mts", ".cts", ".json"];

fn type_files_only(entries: &[TarEntry], bins: &[(String, String)]) -> bool {
    if !bins.is_empty() {
        return false;
    }
    let declared = entries
        .iter()
        .find(|e| e.rel == "package.json")
        .and_then(|e| serde_json::from_slice::<serde_json::Value>(&e.data).ok())
        .map(|v| v.get("types").is_some() || v.get("typings").is_some())
        .unwrap_or(false);
    declared
        || entries
            .iter()
            .any(|e| e.rel.ends_with(".d.ts") || e.rel.ends_with(".d.mts") || e.rel.ends_with(".d.cts"))
}

pub fn safe_rel_path(path: &str) -> Result<()> {
    if path.is_empty() || path.starts_with('/') || path.contains('\0') || path.contains('\\') {
        bail!("unsafe install path {path:?}");
    }
    if path.split('/').any(|c| c == "..") {
        bail!("unsafe install path {path:?}");
    }
    Ok(())
}

/// Confines writes to a root: every directory is opened beneath it without following links, and a link on the
/// way is only taken when it resolves inside the root.
pub struct Inside {
    given: PathBuf,
    root: PathBuf,
    top: Dir,
}

fn outside(path: &Path, real: &Path) -> anyhow::Error {
    anyhow!(
        "refusing to write outside the install root: {} resolves to {}",
        path.display(),
        real.display()
    )
}

impl Inside {
    pub fn new(root: &Path) -> Result<Self> {
        std::fs::create_dir_all(root)?;
        let (real, top) = Dir::open_canonical(root)?;
        Ok(Inside {
            given: root.to_path_buf(),
            top,
            root: real,
        })
    }

    pub fn top(&self) -> &Dir {
        &self.top
    }

    pub fn holds(&self, path: &Path) -> bool {
        path.starts_with(&self.given) || path.starts_with(&self.root)
    }

    /// True if `path` exists and, with every symlink resolved, stays inside the root.
    pub fn contains(&self, path: &Path) -> bool {
        std::fs::canonicalize(path).is_ok_and(|real| real.starts_with(&self.root))
    }

    fn rel<'a>(&self, path: &'a Path) -> Result<&'a Path> {
        if path.is_relative() {
            return Ok(path);
        }
        path.strip_prefix(&self.given)
            .or_else(|_| path.strip_prefix(&self.root))
            .map_err(|_| outside(path, path))
    }

    fn resolved(&self, path: &Path) -> Result<PathBuf> {
        let real = std::fs::canonicalize(self.root.join(self.rel(path)?))?;
        match real.strip_prefix(&self.root) {
            Ok(rel) => Ok(rel.to_path_buf()),
            Err(_) => Err(outside(path, &real)),
        }
    }

    fn open(&self, dir: &Path, create: bool) -> Result<Dir> {
        let rel = self.rel(dir)?;
        let direct = if create {
            self.top.create_dir_all(rel)
        } else {
            self.top.open_dir(rel)
        };
        let linked = |e: &std::io::Error| matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR));
        match direct {
            Ok(d) => return Ok(d),
            Err(e) if !linked(&e) => return Err(e).with_context(|| format!("opening {}", dir.display())),
            Err(_) => {}
        }
        let mut existing = self.root.join(rel);
        let mut missing = Vec::new();
        while std::fs::symlink_metadata(&existing).is_err() {
            let name = existing
                .file_name()
                .ok_or_else(|| anyhow!("no existing ancestor for {}", dir.display()))?;
            missing.push(name.to_os_string());
            existing.pop();
        }
        let mut target = self.resolved(&existing)?;
        target.extend(missing.iter().rev());
        let through = if create {
            self.top.create_dir_all(&target)
        } else {
            self.top.open_dir(&target)
        };
        through.with_context(|| format!("opening {}", dir.display()))
    }

    pub fn dir(&self, dir: &Path) -> Result<Dir> {
        self.open(dir, true)
    }

    pub fn existing_dir(&self, dir: &Path) -> Result<Dir> {
        self.open(dir, false)
    }

    pub fn open_file(&self, path: &Path) -> Result<std::fs::File> {
        Ok(self.top.open_file(self.resolved(path)?)?)
    }

    pub fn read(&self, path: &Path) -> Result<Vec<u8>> {
        Ok(self.top.read(self.resolved(path)?)?)
    }

    pub fn read_capped(&self, path: &Path, max: u64) -> Result<Vec<u8>> {
        Ok(self.top.read_capped(self.resolved(path)?, max)?)
    }
}

fn split_parent(rel: &str) -> (&Path, &str) {
    let (dir, name) = rel.rsplit_once('/').unwrap_or(("", rel));
    (Path::new(dir), name)
}

pub fn materialize_with(plan: &InstallPlan, tarballs: &Tarballs, root: &Path, types_only: bool) -> Result<u64> {
    plan.check_paths()?;
    let inside = Inside::new(root)?;
    let pkgs: Vec<&InstallPackage> = plan.packages.iter().collect();
    let written: Vec<Result<(String, u64, Bins)>> = pkgs
        .par_iter()
        .filter(|p| fetched(p))
        .map(|p| {
            let blob = blob_for(tarballs, p).ok_or_else(|| anyhow!("missing tarball for {}", p.path))?;
            let dest = Path::new(&p.path);
            let (n, bins) = if types_only {
                extract_package_with(p, &blob.path, dest, true, &inside)?
            } else {
                extract_package_streaming(p, &blob.path, dest, &inside)?
            };
            Ok((p.path.clone(), n, bins))
        })
        .collect();
    let mut total = 0;
    let mut bins: HashMap<String, Bins> = HashMap::new();
    for w in written {
        let (path, n, b) = w?;
        total += n;
        if !b.is_empty() {
            bins.insert(path, b);
        }
    }
    for l in &plan.links {
        let (parent, name) = split_parent(&l.path);
        inside
            .dir(parent)?
            .symlink(&l.target, name)
            .with_context(|| format!("linking {}", l.path))?;
    }
    for (dir, entries) in bin_links(plan, &bins) {
        let bin_path = Path::new(&dir).join(".bin");
        let bin_dir = inside.dir(&bin_path)?;
        for (name, target) in entries {
            bin_dir.symlink(&target, &name)?;
            if let Ok(file) = inside.open_file(&bin_path.join(&target))
                && let Ok(meta) = file.metadata()
            {
                let mut perm = meta.permissions();
                perm.set_mode(perm.mode() | 0o111);
                let _ = file.set_permissions(perm);
            }
        }
    }
    layerpack_events::add_written(total);
    Ok(total)
}

fn open_tarball(blob: &Path) -> Result<TarReader<BufReader<Box<dyn Read>>>> {
    let file = std::fs::File::open(blob)?;
    let mut raw = BufReader::with_capacity(128 * 1024, file);
    let mut magic = [0u8; 2];
    let n = raw.read(&mut magic)?;
    let chained = std::io::Cursor::new(magic[..n].to_vec()).chain(raw);
    let reader: Box<dyn Read> = if n == 2 && magic == [0x1f, 0x8b] {
        Box::new(GzDecoder::new(chained))
    } else {
        Box::new(chained)
    };
    Ok(TarReader::new(BufReader::with_capacity(128 * 1024, reader)))
}

fn mark_executable(pkg: &Dir, bins: &Bins) {
    for (_, t) in bins {
        if let Some(t) = clean_rel(t)
            && let Ok(file) = pkg.open_file(&t)
        {
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o755));
        }
    }
}

fn extract_package_streaming(p: &InstallPackage, blob: &Path, dest: &Path, inside: &Inside) -> Result<(u64, Bins)> {
    let mut tr = open_tarball(blob).with_context(|| format!("extracting {}", p.path))?;
    let pkg = inside.dir(dest)?;
    let mut dirs = DirCache::new(&pkg);
    let mut files: Vec<TarEntry> = Vec::new();
    let mut package_json: Option<Vec<u8>> = None;
    let mut total = 0u64;
    let mut unpacked = 0;
    while let Some(e) = tr.next_entry().with_context(|| format!("extracting {}", p.path))? {
        count_unpacked(&mut unpacked, &e).with_context(|| format!("extracting {}", p.path))?;
        if !matches!(e.kind, Kind::File | Kind::Dir) {
            continue;
        }
        let Some((_, rest)) = e.path.split_once('/') else {
            continue;
        };
        let Some(rel) = clean_rel(rest) else { continue };
        let writing = || format!("writing {}", dest.join(&rel).display());
        if e.kind == Kind::Dir {
            dirs.dir(&rel).with_context(writing)?;
            continue;
        }
        let mode = normalize_mode(e.mode, Kind::File);
        let mut f = dirs
            .parent_of(&rel)
            .and_then(|(parent, name)| parent.create_file(name, mode))
            .with_context(writing)?;
        if rel == "package.json" {
            let data = tr.read_data()?;
            std::io::Write::write_all(&mut f, &data)?;
            total += data.len() as u64;
            package_json = Some(data);
        } else {
            total += std::io::copy(&mut tr.data(), &mut f)?;
        }
        files.push(TarEntry {
            rel,
            kind: Kind::File,
            mode,
            data: Vec::new(),
        });
    }
    let bins = package_bins(p, package_json.as_deref(), &files);
    mark_executable(&pkg, &bins);
    Ok((total, bins))
}

fn extract_package_with(
    p: &InstallPackage,
    blob: &Path,
    dest: &Path,
    types_only: bool,
    inside: &Inside,
) -> Result<(u64, Bins)> {
    use std::io::Write;
    let mut entries = read_tarball(blob).with_context(|| format!("extracting {}", p.path))?;
    let package_json = entries
        .iter()
        .find(|e| e.rel == "package.json")
        .map(|e| e.data.as_slice());
    let bins = package_bins(p, package_json, &entries);
    if types_only && type_files_only(&entries, &bins) {
        entries.retain(|e| {
            e.kind == Kind::Dir || e.rel == "package.json" || TYPE_FILES.iter().any(|x| e.rel.ends_with(x))
        });
    }
    let execs: HashSet<String> = bins.iter().filter_map(|(_, t)| clean_rel(t)).collect();
    let pkg = inside.dir(dest)?;
    let mut dirs = DirCache::new(&pkg);
    let mut total = 0u64;
    for e in &entries {
        let writing = || format!("writing {}", dest.join(&e.rel).display());
        if e.kind == Kind::Dir {
            dirs.dir(&e.rel).with_context(writing)?;
            continue;
        }
        let mode = if execs.contains(&e.rel) {
            0o755
        } else {
            normalize_mode(e.mode, Kind::File)
        };
        let mut f = dirs
            .parent_of(&e.rel)
            .and_then(|(parent, name)| parent.create_file(name, mode))
            .with_context(writing)?;
        f.write_all(&e.data)?;
        total += e.data.len() as u64;
    }
    Ok((total, bins))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rel_links() {
        assert_eq!(
            relative_link(Path::new("node_modules/a"), Path::new("packages/a")),
            "../packages/a"
        );
        assert_eq!(
            relative_link(Path::new("node_modules/@s/a"), Path::new("packages/a")),
            "../../packages/a"
        );
        assert_eq!(
            relative_link(
                Path::new("node_modules/.bin/vite"),
                Path::new("node_modules/vite/bin/vite.js")
            ),
            "../vite/bin/vite.js"
        );
    }

    #[test]
    fn platform_filters() {
        let p = Platform::default();
        let mut e = LockEntry {
            os: Some(vec!["darwin".into()]),
            ..Default::default()
        };
        assert!(!platform_ok(&e, &p));
        e.os = Some(vec!["!win32".into()]);
        assert!(platform_ok(&e, &p));
    }

    #[test]
    fn git_urls() {
        assert_eq!(
            git_tarball_url(
                "git+ssh://git@github.com/iloveitaly/rehype-remove-images.git#6307a5d2b29f4b96f08fb4f62f6c2badf012cef2"
            )
            .unwrap(),
            "https://codeload.github.com/iloveitaly/rehype-remove-images/tar.gz/6307a5d2b29f4b96f08fb4f62f6c2badf012cef2"
        );
        assert_eq!(
            git_tarball_url("github:a/b#abcdef1").unwrap(),
            "https://codeload.github.com/a/b/tar.gz/abcdef1"
        );
        assert!(git_tarball_url("git+https://gitlab.com/a/b.git#abcdef1").is_none());
    }

    #[test]
    fn platform_from_names() {
        let p = Platform {
            os: "linux".into(),
            cpu: "x64".into(),
            libc: "glibc".into(),
        };
        let ok = |n: &str| platform_matches_named(n, &None, &None, &None, &p);
        for n in [
            "@img/sharp-linux-x64",
            "@img/sharp-libvips-linux-x64",
            "@esbuild/linux-x64",
            "@next/swc-linux-x64-gnu",
            "lightningcss-linux-x64-gnu",
            "sharp",
            "react",
            "linux-utils",
            "@rollup/rollup-linux-x64-gnu",
        ] {
            assert!(ok(n), "{n}");
        }
        for n in [
            "@img/sharp-darwin-arm64",
            "@img/sharp-libvips-linuxmusl-x64",
            "@img/sharp-win32-ia32",
            "@img/sharp-wasm32",
            "@img/sharp-webcontainers-wasm32",
            "@img/sharp-freebsd-wasm32",
            "@esbuild/linux-arm64",
            "@next/swc-linux-x64-musl",
            "@esbuild/android-arm",
        ] {
            assert!(!ok(n), "{n}");
        }
    }

    #[test]
    fn unsafe_paths() {
        assert!(safe_rel_path("node_modules/a").is_ok());
        assert!(safe_rel_path("node_modules/.pnpm/a@1/node_modules/a").is_ok());
        assert!(safe_rel_path("node_modules/../../etc/cron.d/x").is_err());
        assert!(safe_rel_path("/etc/passwd").is_err());
        assert!(safe_rel_path("node_modules/a\0b").is_err());
    }

    #[test]
    fn extraction_stays_inside_root() {
        let base = std::env::temp_dir().join(format!("layerpack-inside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("evil")).unwrap();
        let inside = Inside::new(&root).unwrap();
        assert!(inside.dir(&root.join("node_modules/a")).is_ok());
        assert!(inside.dir(&root.join("evil/node_modules/a")).is_err());
        assert!(inside.dir(Path::new("evil/node_modules/a")).is_err());
        assert!(inside.dir(&outside.join("node_modules/a")).is_err());
        assert!(inside.dir(Path::new("../outside/node_modules/a")).is_err());
        assert!(!outside.join("node_modules").exists());
        std::os::unix::fs::symlink("node_modules", root.join("alias")).unwrap();
        inside
            .dir(&root.join("alias/b/lib"))
            .unwrap()
            .write("index.js", "b", 0o644)
            .unwrap();
        assert_eq!(std::fs::read(root.join("node_modules/b/lib/index.js")).unwrap(), b"b");
        assert!(inside.existing_dir(Path::new("alias/b")).is_ok());
        assert!(inside.existing_dir(Path::new("alias/missing")).is_err());
        assert!(inside.existing_dir(Path::new("evil")).is_err());
        assert!(inside.open_file(Path::new("alias/b/lib/index.js")).is_ok());
        std::os::unix::fs::symlink(outside.join("secret"), root.join("node_modules/leak")).unwrap();
        std::fs::write(outside.join("secret"), "s").unwrap();
        assert!(inside.open_file(Path::new("node_modules/leak")).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_package_directory_swapped_for_a_link_gets_nothing_written_outside() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("layerpack-inside-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (root, outside) = (base.join("root"), base.join("outside"));
        std::fs::create_dir_all(&outside).unwrap();
        let inside = Inside::new(&root).unwrap();
        let pkg = inside.dir(Path::new("node_modules/a")).unwrap();
        let mut dirs = DirCache::new(&pkg);
        dirs.parent_of("lib/first.js")
            .unwrap()
            .0
            .write("first.js", "1", 0o644)
            .unwrap();
        std::fs::rename(root.join("node_modules/a"), root.join("node_modules/moved")).unwrap();
        symlink(&outside, root.join("node_modules/a")).unwrap();
        let (lib, name) = dirs.parent_of("lib/second.js").unwrap();
        lib.write(name, "2", 0o644).unwrap();
        let (top, name) = dirs.parent_of("third.js").unwrap();
        top.write(name, "3", 0o644).unwrap();
        assert!(inside.dir(Path::new("node_modules/a/other")).is_err());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        assert!(root.join("node_modules/moved/lib/second.js").exists());
        assert!(root.join("node_modules/moved/third.js").exists());

        let mut tw = TarWriter::new(Vec::new());
        tw.file_bytes("package/package.json", 0o644, br#"{"name":"b","bin":"cli.js"}"#)
            .unwrap();
        tw.file_bytes("package/cli.js", 0o644, b"#!/usr/bin/env node").unwrap();
        tw.file_bytes("package/lib/x.js", 0o644, b"x").unwrap();
        let blob = temp_file("swap-tarball", &tw.finish().unwrap());
        let p = InstallPackage {
            path: "node_modules/b".into(),
            name: "b".into(),
            version: "1.0.0".into(),
            source: Source::Bundled,
            bins: None,
            has_install_script: false,
            optional: false,
            dev: false,
        };
        std::fs::create_dir_all(root.join("node_modules/b")).unwrap();
        symlink(&outside, root.join("node_modules/b/lib")).unwrap();
        symlink(outside.join("cli.js"), root.join("node_modules/b/cli.js")).unwrap();
        assert!(extract_package_streaming(&p, &blob, Path::new("node_modules/b"), &inside).is_err());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        std::fs::remove_file(root.join("node_modules/b/lib")).unwrap();
        let (_, bins) = extract_package_streaming(&p, &blob, Path::new("node_modules/b"), &inside).unwrap();
        assert_eq!(bins, [("b".to_string(), "cli.js".to_string())]);
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        let cli = std::fs::symlink_metadata(root.join("node_modules/b/cli.js")).unwrap();
        assert!(cli.is_file() && cli.permissions().mode() & 0o111 == 0o111);
        let _ = std::fs::remove_file(&blob);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn joins() {
        assert_eq!(normalize_join(Path::new("node_modules"), "../packages/a"), "packages/a");
    }

    fn temp_file(name: &str, data: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("layerpack-{name}-{}", std::process::id()));
        std::fs::write(&path, data).unwrap();
        path
    }

    #[test]
    fn oversized_tarball_is_rejected() {
        // A 512-byte header declaring an 8 GiB entry, gzipped: the size must be refused before reading it.
        let mut tw = TarWriter::new(Vec::new());
        tw.file_bytes("package/big", 0o644, b"").unwrap();
        let mut h = tw.into_inner();
        h[124..136].copy_from_slice(format!("{:011o}\0", (8u64 << 30) - 1).as_bytes());
        set_header_mode(&mut h, 0o644);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gz, &h).unwrap();
        let path = temp_file("bomb.tgz", &gz.finish().unwrap());
        let err = read_tarball(&path).err().expect("oversized tarball accepted");
        let _ = std::fs::remove_file(&path);
        assert!(format!("{err:#}").contains("more than 1024 MiB"), "{err:#}");
    }

    #[test]
    fn fragment_streams_files_and_marks_late_bins_executable() {
        let mut tw = TarWriter::new(Vec::new());
        tw.file_bytes("package/cli.js", 0o644, b"#!/usr/bin/env node\n")
            .unwrap();
        tw.file_bytes("package/lib/a.js", 0o644, b"a").unwrap();
        tw.file_bytes("package/package.json", 0o644, br#"{"name":"x","bin":{"x":"cli.js"}}"#)
            .unwrap();
        let path = temp_file("frag.tar", &tw.finish().unwrap());
        let p = InstallPackage {
            path: "node_modules/x".into(),
            name: "x".into(),
            version: "1.0.0".into(),
            source: Source::Registry {
                url: String::new(),
                integrity: None,
            },
            bins: None,
            has_install_script: false,
            optional: false,
            dev: false,
        };
        let (frag, bins) = package_fragment("app", &p, &path, &BTreeSet::new()).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(bins, vec![("x".to_string(), "cli.js".to_string())]);
        for h in frag.chunks(512).filter(|h| h.len() == 512 && &h[257..262] == b"ustar") {
            let mut blank = h.to_vec();
            blank[148..156].fill(b' ');
            let sum: u32 = blank.iter().map(|&b| u32::from(b)).sum();
            assert_eq!(&h[148..154], format!("{sum:06o}").as_bytes());
        }
        let mut tr = TarReader::new(&frag[..]);
        let mut files = HashMap::new();
        while let Some(e) = tr.next_entry().unwrap() {
            let data = tr.read_data().unwrap();
            files.insert(e.path.trim_end_matches('/').to_string(), (e.kind, e.mode, data));
        }
        assert_eq!(files["app/node_modules/x/cli.js"].1, 0o755);
        assert_eq!(files["app/node_modules/x/cli.js"].2, b"#!/usr/bin/env node\n");
        assert_eq!(files["app/node_modules/x/lib/a.js"].1, 0o644);
        assert_eq!(files["app/node_modules/x/lib"].0, Kind::Dir);
        assert!(files.contains_key("app/node_modules/x/package.json"));
    }

    #[test]
    fn tarball_naming_a_file_twice_keeps_the_last_entry() {
        let mut tw = TarWriter::new(Vec::new());
        tw.file_bytes("package/package.json", 0o644, br#"{"name":"alias"}"#)
            .unwrap();
        tw.file_bytes("package/./dist/index.js", 0o644, b"first").unwrap();
        tw.file_bytes("package/dist/index.js", 0o644, b"last").unwrap();
        let path = temp_file("twice.tar", &tw.finish().unwrap());
        let p = InstallPackage {
            path: "node_modules/alias".into(),
            name: "alias".into(),
            version: "1.0.0".into(),
            source: Source::Registry {
                url: String::new(),
                integrity: None,
            },
            bins: None,
            has_install_script: false,
            optional: false,
            dev: false,
        };
        let (frag, _) = package_fragment("app", &p, &path, &BTreeSet::new()).unwrap();
        let _ = std::fs::remove_file(&path);
        let mut tr = TarReader::new(&frag[..]);
        let mut got = Vec::new();
        while let Some(e) = tr.next_entry().unwrap() {
            if e.path == "app/node_modules/alias/dist/index.js" {
                got.push(tr.read_data().unwrap());
            }
        }
        assert_eq!(got, [b"last".to_vec()]);
    }

    #[test]
    fn node_modules_layer_has_each_path_once() {
        // A scoped package with its own nested node_modules (`@ai-sdk/provider-utils-v5` in a bun lockfile): its
        // dir is an ancestor of the nested package, so the head and its fragment both wrote it, and overlay2's
        // `docker pull` refused the layer.
        let tarball = |name: &str, extra: &[&str]| {
            let mut tw = TarWriter::new(Vec::new());
            tw.dir("package/", 0o755).unwrap();
            tw.file_bytes(
                "package/package.json",
                0o644,
                format!(r#"{{"name":"{name}"}}"#).as_bytes(),
            )
            .unwrap();
            for d in extra {
                tw.dir(&format!("package/{d}"), 0o755).unwrap();
            }
            temp_file(&format!("dup-{}.tar", name.replace('/', "-")), &tw.finish().unwrap())
        };
        let pkg = |path: &str, name: &str| InstallPackage {
            path: path.into(),
            name: name.into(),
            version: "1.0.0".into(),
            source: Source::Registry {
                url: format!("https://registry.example/{name}"),
                integrity: None,
            },
            bins: None,
            has_install_script: false,
            optional: false,
            dev: false,
        };
        let plan = InstallPlan {
            packages: vec![
                pkg("node_modules/@s/utils", "@s/utils"),
                pkg("node_modules/@s/utils/node_modules/dep", "dep"),
                pkg("node_modules/@s/core", "@s/core"),
            ],
            ..Default::default()
        };
        let mut tarballs = Tarballs::new();
        for (name, extra) in [("@s/utils", &["node_modules"][..]), ("dep", &[]), ("@s/core", &[])] {
            let path = tarball(name, extra);
            tarballs.insert(
                format!("https://registry.example/{name}"),
                StoredBlob {
                    integrity: layerpack_store::sha256_bytes(b""),
                    sha256: layerpack_store::sha256_bytes(b""),
                    size: 0,
                    path,
                },
            );
        }
        let mut layer = Vec::new();
        stream_node_modules(&plan, &tarballs, "app", |_| true, &mut |f| {
            layer.extend(f);
            Ok(())
        })
        .unwrap();
        for b in tarballs.values() {
            let _ = std::fs::remove_file(&b.path);
        }
        let mut guard = layerpack_oci::tar::PathGuard::default();
        guard.feed(&layer).unwrap();
        guard.finish().unwrap();
        let mut tr = TarReader::new(&layer[..]);
        let mut paths = Vec::new();
        while let Some(e) = tr.next_entry().unwrap() {
            paths.push(e.path.trim_end_matches('/').to_string());
        }
        for p in [
            "app/node_modules/@s",
            "app/node_modules/@s/utils",
            "app/node_modules/@s/utils/node_modules",
            "app/node_modules/@s/utils/node_modules/dep",
        ] {
            assert_eq!(paths.iter().filter(|x| *x == p).count(), 1, "{p} in {paths:?}");
        }
    }
}
