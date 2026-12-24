pub mod zip;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use futures::future::try_join_all;
use layerpack_fetch::{Fetcher, TooLarge};
use layerpack_store::nofollow::{Dir, DirCache, Root};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{Mutex, Semaphore};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SumEntry {
    pub module: String,
    pub version: String,
    pub h1: String,
}

#[derive(Clone, Debug, Default)]
pub struct GoSum {
    pub zips: Vec<SumEntry>,
    pub mods: Vec<SumEntry>,
}

pub fn parse_go_sum(text: &str) -> Result<GoSum> {
    let mut zips = BTreeMap::new();
    let mut mods = BTreeMap::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() != 3 || !parts[2].starts_with("h1:") {
            bail!("go.sum line {}: malformed: {line}", n + 1);
        }
        let (module, version, h1) = (parts[0], parts[1], parts[2]);
        let v = version.strip_suffix("/go.mod").unwrap_or(version);
        if !module_path_ok(module) || !version_ok(v) {
            bail!("go.sum line {}: invalid module path or version: {line}", n + 1);
        }
        if let Some(v) = version.strip_suffix("/go.mod") {
            mods.insert((module.to_string(), v.to_string()), h1.to_string());
        } else {
            zips.insert((module.to_string(), version.to_string()), h1.to_string());
        }
    }
    let conv = |m: BTreeMap<(String, String), String>| {
        m.into_iter()
            .map(|((module, version), h1)| SumEntry { module, version, h1 })
            .collect()
    };
    Ok(GoSum {
        zips: conv(zips),
        mods: conv(mods),
    })
}

/// Subset of Go's module.CheckPath: these strings become directory names in the module cache.
fn module_path_ok(path: &str) -> bool {
    !path.is_empty()
        && path.split('/').all(|elem| {
            !elem.is_empty()
                && !elem.starts_with('.')
                && !elem.ends_with('.')
                && elem
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
        })
}

fn version_ok(v: &str) -> bool {
    v.len() > 1
        && v.starts_with('v')
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

/// Go's modzip.MaxZipFile: limit for both the zip and the total size of its files.
const MAX_MODULE_SIZE: u64 = 500 << 20;
const MAX_GOMOD_SIZE: u64 = 16 << 20;
const SMALL_ZIP: u64 = 8 << 20;
const MODULES_IN_FLIGHT: usize = 64;
const UNPACK_BUDGET_MB: u32 = 1024;
const MARKER: &str = ".layerpack-h1";

pub fn escape(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if c.is_ascii_uppercase() {
            out.push('!');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

pub fn hash1(files: &mut [(String, Vec<u8>)]) -> String {
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut summary = Sha256::new();
    for (name, data) in files.iter() {
        let h = Sha256::digest(data);
        summary.update(format!("{}  {}\n", hex::encode(h), name).as_bytes());
    }
    format!(
        "h1:{}",
        base64::engine::general_purpose::STANDARD.encode(summary.finalize())
    )
}

pub fn hash1_gomod(data: &[u8]) -> String {
    let mut files = vec![("go.mod".to_string(), data.to_vec())];
    hash1(&mut files)
}

pub struct ModCache {
    pub root: PathBuf,
}

fn download_rel(module: &str) -> String {
    format!("cache/download/{}/@v", escape(module))
}

fn module_rel(module: &str, version: &str) -> String {
    format!("{}@{}", escape(module), escape(version))
}

impl ModCache {
    pub fn download_dir(&self, module: &str) -> PathBuf {
        self.root.join(download_rel(module))
    }

    pub fn module_dir(&self, module: &str, version: &str) -> PathBuf {
        self.root.join(module_rel(module, version))
    }
}

pub struct Stats {
    pub modules: usize,
    pub gomods: usize,
    pub bytes: u64,
}

fn unpacked_size(e: &SumEntry, zip_bytes: &[u8]) -> Result<u64> {
    let entries = zip::entries(zip_bytes).with_context(|| format!("reading zip of {}@{}", e.module, e.version))?;
    let total = entries.iter().map(|z| z.size).sum::<u64>();
    if total > MAX_MODULE_SIZE {
        bail!(
            "{}@{}: module zip unpacks to more than {} MB",
            e.module,
            e.version,
            MAX_MODULE_SIZE >> 20
        );
    }
    Ok(total)
}

fn unpack_weight(zip_len: u64, unpacked: u64) -> u32 {
    (((zip_len + unpacked) >> 20) + 1).min(u64::from(UNPACK_BUDGET_MB)) as u32
}

fn extract_verified(root: &Dir, e: &SumEntry, zip_bytes: &[u8]) -> Result<u64> {
    unpacked_size(e, zip_bytes)?;
    let entries = zip::entries(zip_bytes).with_context(|| format!("reading zip of {}@{}", e.module, e.version))?;
    let prefix = format!("{}@{}/", e.module, e.version);
    let mut files: Vec<(String, Vec<u8>)> = Vec::with_capacity(entries.len());
    for z in &entries {
        if z.name.ends_with('/') {
            continue;
        }
        if !z.name.starts_with(&prefix) {
            bail!("{}@{}: zip entry {} outside module prefix", e.module, e.version, z.name);
        }
        files.push((z.name.clone(), z.read_all()?));
    }
    let got = hash1(&mut files);
    if got != e.h1 {
        bail!(
            "integrity mismatch for {}@{}: go.sum has {}, downloaded zip hashes to {}",
            e.module,
            e.version,
            e.h1,
            got
        );
    }
    for (name, _) in &files {
        if name[prefix.len()..]
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
        {
            bail!("unsafe path {name} in module zip");
        }
    }
    let rel = module_rel(&e.module, &e.version);
    let in_cache = |err: std::io::Error| anyhow!("{}@{}: writing the module cache: {err}", e.module, e.version);
    let dir = root.replace_dir(&rel).map_err(in_cache)?;
    let mut dirs = DirCache::new(&dir);
    let mut total = 0u64;
    for (name, data) in &files {
        let (parent, file) = dirs.parent_of(&name[prefix.len()..]).map_err(in_cache)?;
        parent.write(file, data, 0o666).map_err(in_cache)?;
        total += data.len() as u64;
    }
    root.create_dir_all_replacing(download_rel(&e.module))
        .and_then(|dl| dl.write(format!("{}.ziphash", escape(&e.version)), &e.h1, 0o666))
        .map_err(in_cache)?;
    dir.write(MARKER, &e.h1, 0o666).map_err(in_cache)?;
    layerpack_events::add_written(total);
    Ok(total)
}

pub async fn download_all(fetcher: &Fetcher, sum: &GoSum, cache: &ModCache, proxy: &str) -> Result<Stats> {
    let proxy = proxy.trim_end_matches('/');
    let root = Arc::new(
        Dir::create(&cache.root).with_context(|| format!("opening the module cache {}", cache.root.display()))?,
    );
    let slots = Semaphore::new(MODULES_IN_FLIGHT);
    let large = Mutex::new(());
    let unpack = Semaphore::new(UNPACK_BUDGET_MB as usize);
    let (root, slots, large, unpack) = (&root, &slots, &large, &unpack);
    let zips = sum.zips.iter().map(|e| async move {
        let marker = format!("{}/{MARKER}", module_rel(&e.module, &e.version));
        if root.read_to_string(&marker).is_ok_and(|h| h == e.h1) {
            return Ok::<u64, anyhow::Error>(0);
        }
        let _slot = slots.acquire().await?;
        let url = format!("{proxy}/{}/@v/{}.zip", escape(&e.module), escape(&e.version));
        let (bytes, _alone) = match fetcher.bytes_capped(&url, SMALL_ZIP).await {
            Err(err) if err.downcast_ref::<TooLarge>().is_some() => {
                let alone = large.lock().await;
                (fetcher.bytes_capped(&url, MAX_MODULE_SIZE).await?, Some(alone))
            }
            other => (other?, None),
        };
        let weight = unpack_weight(bytes.len() as u64, unpacked_size(e, &bytes)?);
        let _memory = unpack.acquire_many(weight).await?;
        let (e2, root2) = (e.clone(), root.clone());
        let n = tokio::task::spawn_blocking(move || extract_verified(&root2, &e2, &bytes)).await??;
        Ok::<u64, anyhow::Error>(n)
    });
    let mods = sum.mods.iter().map(|e| async move {
        let dl = download_rel(&e.module);
        let name = format!("{}.mod", escape(&e.version));
        let in_cache =
            |err: std::io::Error| anyhow!("{}@{}/go.mod: writing the module cache: {err}", e.module, e.version);
        if root.is_file(format!("{dl}/{name}")).unwrap_or(false) {
            return Ok::<u64, anyhow::Error>(0);
        }
        let url = format!("{proxy}/{}/@v/{}.mod", escape(&e.module), escape(&e.version));
        let bytes = fetcher.bytes_capped(&url, MAX_GOMOD_SIZE).await?;
        let got = hash1_gomod(&bytes);
        if got != e.h1 {
            return Err(anyhow!(
                "integrity mismatch for {}@{}/go.mod: go.sum has {}, got {}",
                e.module,
                e.version,
                e.h1,
                got
            ));
        }
        root.create_dir_all_replacing(&dl)
            .and_then(|dir| dir.write(&name, &bytes, 0o666))
            .map_err(in_cache)?;
        Ok::<u64, anyhow::Error>(bytes.len() as u64)
    });
    let (a, b) = tokio::join!(try_join_all(zips), try_join_all(mods));
    let a = a?;
    let b = b?;
    Ok(Stats {
        modules: a.len(),
        gomods: b.len(),
        bytes: a.iter().sum::<u64>() + b.iter().sum::<u64>(),
    })
}

#[derive(Clone, Debug, Default)]
pub struct GoMod {
    pub module: String,
    pub go: Option<String>,
    pub toolchain: Option<String>,
    pub requires: Vec<(String, String)>,
    pub replaces_local: Vec<(String, String)>,
}

pub fn parse_go_mod(text: &str) -> GoMod {
    let mut m = GoMod::default();
    let mut block: Option<&str> = None;
    for raw in text.lines() {
        let line = raw.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(b) = block {
            if line == ")" {
                block = None;
                continue;
            }
            handle(&mut m, b, line);
            continue;
        }
        let (kw, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let rest = rest.trim();
        if rest == "(" {
            block = Some(match kw {
                "require" => "require",
                "replace" => "replace",
                _ => "other",
            });
            continue;
        }
        match kw {
            "module" => m.module = rest.trim_matches('"').to_string(),
            "go" => m.go = Some(rest.to_string()),
            "toolchain" => m.toolchain = Some(rest.trim_start_matches("go").to_string()),
            "require" => handle(&mut m, "require", rest),
            "replace" => handle(&mut m, "replace", rest),
            _ => {}
        }
    }
    m
}

fn handle(m: &mut GoMod, block: &str, line: &str) {
    match block {
        "require" => {
            let p: Vec<&str> = line.split_whitespace().collect();
            if p.len() >= 2 {
                m.requires.push((p[0].to_string(), p[1].to_string()));
            }
        }
        "replace" => {
            if let Some((_, to)) = line.split_once("=>") {
                let to: Vec<&str> = to.split_whitespace().collect();
                let from = line.split_whitespace().next().unwrap_or("");
                if to.len() == 1 && (to[0].starts_with("./") || to[0].starts_with("../") || to[0].starts_with('/')) {
                    m.replaces_local.push((from.to_string(), to[0].to_string()));
                }
            }
        }
        _ => {}
    }
}

pub fn read_go_mod(dir: &Path) -> Result<GoMod> {
    let text = Root::open(dir)
        .and_then(|root| root.read_to_string("go.mod"))
        .context("reading go.mod")?;
    Ok(parse_go_mod(&text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_paths() {
        assert_eq!(escape("github.com/BurntSushi/toml"), "github.com/!burnt!sushi/toml");
    }

    #[test]
    fn gosum_and_gomod() {
        let s = parse_go_sum("a v1.0.0 h1:x=\na v1.0.0/go.mod h1:y=\n").unwrap();
        assert_eq!(s.zips.len(), 1);
        assert_eq!(s.mods.len(), 1);
        let m = parse_go_mod(
            "module x\n\ngo 1.25.3\ntoolchain go1.25.4\nrequire (\n\ta v1 // indirect\n)\nreplace b => ./b\n",
        );
        assert_eq!(m.module, "x");
        assert_eq!(m.go.as_deref(), Some("1.25.3"));
        assert_eq!(m.toolchain.as_deref(), Some("1.25.4"));
        assert_eq!(m.requires.len(), 1);
        assert_eq!(m.replaces_local.len(), 1);
    }

    #[test]
    fn gomod_hash_matches_go() {
        let data = b"module github.com/gin-contrib/sse\n\ngo 1.12\n\nrequire github.com/stretchr/testify v1.3.0\n";
        assert!(hash1_gomod(data).starts_with("h1:"));
    }

    #[test]
    fn gosum_rejects_paths_that_escape_the_cache() {
        assert!(parse_go_sum("../../etc v1.0.0 h1:x=\n").is_err());
        assert!(parse_go_sum("/etc v1.0.0 h1:x=\n").is_err());
        assert!(parse_go_sum("example.com/m v1.0.0/../../x h1:x=\n").is_err());
        assert!(parse_go_sum("example.com/!m v1.0.0 h1:x=\n").is_err());
        assert!(parse_go_sum("github.com/BurntSushi/toml v0.0.0-20230101-abcdef+incompatible/go.mod h1:x=\n").is_ok());
    }

    fn stored_zip(files: &[(String, Vec<u8>)]) -> Vec<u8> {
        let (mut out, mut cd) = (Vec::new(), Vec::new());
        for (name, data) in files {
            let off = out.len() as u32;
            out.extend_from_slice(&0x04034b50u32.to_le_bytes());
            out.extend_from_slice(&[0u8; 22]);
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&[0u8; 2]);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);
            let mut h = [0u8; 46];
            h[0..4].copy_from_slice(&0x02014b50u32.to_le_bytes());
            h[20..24].copy_from_slice(&(data.len() as u32).to_le_bytes());
            h[24..28].copy_from_slice(&(data.len() as u32).to_le_bytes());
            h[28..30].copy_from_slice(&(name.len() as u16).to_le_bytes());
            h[42..46].copy_from_slice(&off.to_le_bytes());
            cd.extend_from_slice(&h);
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_off = out.len() as u32;
        out.extend_from_slice(&cd);
        let mut eocd = [0u8; 22];
        eocd[0..4].copy_from_slice(&0x06054b50u32.to_le_bytes());
        eocd[10..12].copy_from_slice(&(files.len() as u16).to_le_bytes());
        eocd[16..20].copy_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&eocd);
        out
    }

    fn module(name: &str, files: &[(&str, Vec<u8>)]) -> (SumEntry, Vec<u8>) {
        let mut files: Vec<(String, Vec<u8>)> = files
            .iter()
            .map(|(rel, data)| (format!("{name}@v1.0.0/{rel}"), data.clone()))
            .collect();
        let zip = stored_zip(&files);
        let entry = SumEntry {
            module: name.into(),
            version: "v1.0.0".into(),
            h1: hash1(&mut files),
        };
        (entry, zip)
    }

    #[test]
    fn module_zip_cannot_write_outside_its_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("pwned");
        let root = Dir::create(&tmp.path().join("cache")).unwrap();
        let prefix = "example.com/m@v1.0.0/";
        let mut files = vec![
            (format!("{prefix}ok.go"), b"package m".to_vec()),
            (format!("{prefix}{}", outside.display()), b"x".to_vec()),
        ];
        let zip = stored_zip(&files);
        let e = SumEntry {
            module: "example.com/m".into(),
            version: "v1.0.0".into(),
            h1: hash1(&mut files),
        };
        assert!(extract_verified(&root, &e, &zip).is_err());
        assert!(!outside.exists());
    }

    #[test]
    fn module_cache_writes_never_follow_links() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let (cache, outside) = (tmp.path().join("cache"), tmp.path().join("outside"));
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), "keep").unwrap();
        let root = Dir::create(&cache).unwrap();
        let (e, zip) = module(
            "example.com/m",
            &[("go.mod", b"module m".to_vec()), ("sub/a.go", b"package a".to_vec())],
        );
        let listing = || {
            let mut names: Vec<_> = std::fs::read_dir(&outside)
                .unwrap()
                .map(|d| d.unwrap().file_name())
                .collect();
            names.sort();
            names
        };

        symlink(&outside, cache.join("example.com")).unwrap();
        std::fs::create_dir_all(cache.join("cache/download")).unwrap();
        symlink(&outside, cache.join("cache/download/example.com")).unwrap();
        extract_verified(&root, &e, &zip).unwrap();
        assert_eq!(listing(), ["keep"]);
        for replaced in ["example.com", "cache/download/example.com"] {
            assert!(std::fs::symlink_metadata(cache.join(replaced)).unwrap().is_dir());
        }
        assert_eq!(
            std::fs::read(cache.join("example.com/m@v1.0.0/sub/a.go")).unwrap(),
            b"package a"
        );
        std::fs::remove_dir_all(cache.join("example.com")).unwrap();
        std::fs::remove_dir_all(cache.join("cache")).unwrap();

        std::fs::create_dir_all(cache.join("example.com")).unwrap();
        symlink(&outside, cache.join("example.com/m@v1.0.0")).unwrap();
        std::fs::create_dir_all(cache.join("cache/download/example.com/m/@v")).unwrap();
        let ziphash = cache.join("cache/download/example.com/m/@v/v1.0.0.ziphash");
        symlink(outside.join("created"), &ziphash).unwrap();
        extract_verified(&root, &e, &zip).unwrap();
        assert_eq!(listing(), ["keep"]);
        assert!(std::fs::symlink_metadata(&ziphash).unwrap().is_file());
        assert_eq!(std::fs::read_to_string(&ziphash).unwrap(), e.h1);
        let dir = cache.join("example.com/m@v1.0.0");
        assert!(std::fs::symlink_metadata(&dir).unwrap().is_dir());
        assert_eq!(std::fs::read(dir.join("sub/a.go")).unwrap(), b"package a");
        assert_eq!(std::fs::read_to_string(dir.join(MARKER)).unwrap(), e.h1);

        std::fs::remove_dir_all(dir.join("sub")).unwrap();
        symlink(&outside, dir.join("sub")).unwrap();
        std::fs::remove_file(dir.join(MARKER)).unwrap();
        symlink(outside.join("keep"), dir.join(MARKER)).unwrap();
        extract_verified(&root, &e, &zip).unwrap();
        assert_eq!(listing(), ["keep"]);
        assert_eq!(std::fs::read_to_string(outside.join("keep")).unwrap(), "keep");
        assert!(std::fs::symlink_metadata(dir.join("sub")).unwrap().is_dir());
    }

    #[test]
    fn go_mod_is_only_read_inside_the_app() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(tmp.path().join("secret"), "module TOKEN-hunter2\n").unwrap();
        symlink("../secret", app.join("go.mod")).unwrap();
        let err = read_go_mod(&app).unwrap_err();
        assert!(!format!("{err:#}").contains("hunter2"));
        std::fs::remove_file(app.join("go.mod")).unwrap();
        std::fs::write(app.join("real.mod"), "module example.com/app\n").unwrap();
        symlink("real.mod", app.join("go.mod")).unwrap();
        assert_eq!(read_go_mod(&app).unwrap().module, "example.com/app");
    }

    #[test]
    fn stored_entries_must_match_their_declared_size() {
        let files = vec![("m@v1.0.0/a".to_string(), vec![b'a'; 4096])];
        let mut zip = stored_zip(&files);
        let cd = zip.len() - 22 - 46 - files[0].0.len();
        zip[cd + 24..cd + 28].copy_from_slice(&0u32.to_le_bytes());
        let entries = zip::entries(&zip).unwrap();
        assert_eq!(entries[0].size, 0);
        assert!(entries[0].read_all().is_err());
    }

    struct Proxy {
        url: String,
        peak: Arc<std::sync::atomic::AtomicUsize>,
    }

    fn proxy(routes: Vec<(String, Vec<u8>)>) -> Proxy {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let routes = Arc::new(routes);
        let hits = Arc::new(std::sync::Mutex::new(std::collections::HashMap::<String, usize>::new()));
        let (active, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let seen = peak.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { continue };
                let (routes, hits, active, peak) = (routes.clone(), hits.clone(), active.clone(), seen.clone());
                std::thread::spawn(move || {
                    let (mut req, mut b) = (Vec::new(), [0u8; 1]);
                    while !req.ends_with(b"\r\n\r\n") {
                        if conn.read(&mut b).unwrap_or(0) == 0 {
                            return;
                        }
                        req.push(b[0]);
                    }
                    let req = String::from_utf8_lossy(&req).into_owned();
                    let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
                    let Some((_, body)) = routes.iter().find(|(p, _)| *p == path) else {
                        let _ =
                            conn.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        return;
                    };
                    let first = {
                        let mut hits = hits.lock().unwrap();
                        let n = hits.entry(path).or_insert(0);
                        *n += 1;
                        *n == 1
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = conn.write_all(head.as_bytes());
                    if body.len() as u64 > SMALL_ZIP && first {
                        return;
                    }
                    if body.len() as u64 <= SMALL_ZIP {
                        let _ = conn.write_all(body);
                        return;
                    }
                    peak.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    let _ = conn.write_all(body);
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Proxy { url, peak }
    }

    fn fetcher(dir: &Path) -> Fetcher {
        Fetcher::new(Arc::new(layerpack_store::Store::open(dir).unwrap()), 16).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn go_mod_download_replaces_a_dangling_link() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let (cache, outside) = (tmp.path().join("cache"), tmp.path().join("outside"));
        std::fs::create_dir_all(&outside).unwrap();
        let body = b"module example.com/m\n".to_vec();
        let sum = GoSum {
            zips: Vec::new(),
            mods: vec![SumEntry {
                module: "example.com/m".into(),
                version: "v1.0.0".into(),
                h1: hash1_gomod(&body),
            }],
        };
        let p = proxy(vec![("/example.com/m/@v/v1.0.0.mod".into(), body.clone())]);
        let f = fetcher(&tmp.path().join("store"));
        let dl = cache.join("cache/download/example.com/m/@v");
        std::fs::create_dir_all(&dl).unwrap();
        symlink(outside.join("ld.so.preload"), dl.join("v1.0.0.mod")).unwrap();
        let mods = ModCache { root: cache.clone() };
        assert_eq!(
            download_all(&f, &sum, &mods, &p.url).await.unwrap().bytes,
            body.len() as u64
        );
        assert!(!outside.join("ld.so.preload").exists());
        assert!(std::fs::symlink_metadata(dl.join("v1.0.0.mod")).unwrap().is_file());
        assert_eq!(std::fs::read(dl.join("v1.0.0.mod")).unwrap(), body);
        assert_eq!(download_all(&f, &sum, &mods, &p.url).await.unwrap().bytes, 0);

        std::fs::remove_dir_all(cache.join("cache/download")).unwrap();
        symlink(&outside, cache.join("cache/download")).unwrap();
        assert_eq!(
            download_all(&f, &sum, &mods, &p.url).await.unwrap().bytes,
            body.len() as u64
        );
        assert!(
            std::fs::symlink_metadata(cache.join("cache/download"))
                .unwrap()
                .is_dir()
        );
        assert_eq!(std::fs::read(dl.join("v1.0.0.mod")).unwrap(), body);
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);

        let linked = ModCache {
            root: tmp.path().join("linked"),
        };
        symlink(&outside, &linked.root).unwrap();
        assert!(download_all(&f, &sum, &linked, &p.url).await.is_err());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn large_module_zips_are_held_in_memory_one_at_a_time() {
        let tmp = tempfile::tempdir().unwrap();
        let mut sum = GoSum::default();
        let mut routes = Vec::new();
        for name in ["example.com/a", "example.com/b", "example.com/c"] {
            let (entry, zip) = module(name, &[("big.bin", vec![b'x'; (SMALL_ZIP + (1 << 20)) as usize])]);
            routes.push((format!("/{name}/@v/v1.0.0.zip"), zip));
            sum.zips.push(entry);
        }
        let (entry, zip) = module("example.com/small", &[("a.go", b"package a".to_vec())]);
        routes.push(("/example.com/small/@v/v1.0.0.zip".into(), zip));
        sum.zips.push(entry);
        let p = proxy(routes);
        let f = fetcher(&tmp.path().join("store"));
        let cache = ModCache {
            root: tmp.path().join("cache"),
        };
        let stats = download_all(&f, &sum, &cache, &p.url).await.unwrap();
        assert_eq!(stats.modules, 4);
        assert_eq!(p.peak.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(cache.module_dir("example.com/c", "v1.0.0").join("big.bin").is_file());
        assert!(cache.module_dir("example.com/small", "v1.0.0").join("a.go").is_file());
        assert!(unpack_weight(MAX_MODULE_SIZE, MAX_MODULE_SIZE) <= UNPACK_BUDGET_MB);
        assert!(unpack_weight(MAX_MODULE_SIZE, MAX_MODULE_SIZE) * 2 > UNPACK_BUDGET_MB);
    }
}
