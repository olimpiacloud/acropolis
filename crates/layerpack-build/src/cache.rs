use crate::ignore::Ignore;
use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

const SKIP: &[&str] = &[
    ".lock",
    "src",
    "nm-prev",
    "nm.key",
    ".src-old-*",
    ".nm-old-*",
    "*.staging-*",
    "*.stale",
];

pub fn sanitize_key(key: &str) -> String {
    key.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn app_dir(home: &Path, key: &str) -> PathBuf {
    home.join("cache").join("apps").join(sanitize_key(key))
}

/// The app cache dir for a CLI key, trimmed like `LAYERPACK_CACHE_KEY` is for builds.
fn key_dir(home: &Path, key: &str) -> Result<PathBuf> {
    let key = key.trim();
    if key.is_empty() {
        bail!("the cache key must not be empty");
    }
    Ok(app_dir(home, key))
}

fn lock(dir: &Path) -> Result<File> {
    std::fs::create_dir_all(dir)?;
    let f = crate::dirs::open_lock(dir)?;
    // A process that is being started holds a copy of the lock for an instant, until it executes its program.
    for _ in 0..20 {
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(f);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    bail!("the cache of {} is in use by a running build", dir.display())
}

fn skipped() -> Ignore {
    Ignore::new(&SKIP.iter().map(|s| s.to_string()).collect::<Vec<_>>())
}

pub fn export(home: &Path, key: &str, out: &Path) -> Result<u64> {
    let dir = key_dir(home, key)?;
    if !dir.is_dir() {
        bail!("no cache for {key}");
    }
    let _lock = lock(&dir)?;
    let entries = crate::source::walk(&dir, &skipped())?;
    let tmp = out.with_extension(format!("tmp-{}", std::process::id()));
    let file = BufWriter::with_capacity(
        1 << 20,
        File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?,
    );
    let mut enc = zstd::stream::write::Encoder::new(file, 3)?;
    let threads = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1);
    let _ = enc.multithread(threads);
    crate::source::stream_tree_into(&dir, &entries, "", false, &mut enc)?;
    enc.write_all(&[0u8; 1024])?;
    enc.finish()?.flush()?;
    std::fs::rename(&tmp, out)?;
    Ok(std::fs::metadata(out)?.len())
}

struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn leaves_the_cache(target: &Path) -> bool {
    target.is_absolute()
        || target
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
}

fn drop_escaping_links(dir: &Path) -> Result<()> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d)? {
            let e = e?;
            let kind = e.file_type()?;
            if kind.is_dir() {
                stack.push(e.path());
            } else if kind.is_symlink() && std::fs::read_link(e.path()).is_ok_and(|t| leaves_the_cache(&t)) {
                std::fs::remove_file(e.path())?;
            }
        }
    }
    Ok(())
}

pub fn import(home: &Path, key: &str, input: &Path) -> Result<u64> {
    let dir = key_dir(home, key)?;
    let _lock = lock(&dir)?;
    let stem = format!("{}.import-", dir.file_name().unwrap_or_default().to_string_lossy());
    if let Some(parent) = dir.parent() {
        for e in std::fs::read_dir(parent)?.flatten() {
            if e.file_name().to_string_lossy().starts_with(&stem) {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    let staging = Staging(dir.with_extension(format!("import-{}", std::process::id())));
    let reader = zstd::stream::read::Decoder::new(BufReader::with_capacity(
        1 << 20,
        File::open(input).with_context(|| format!("opening {}", input.display()))?,
    ))?;
    let n = layerpack_oci::unpack::unpack_plain(reader, &staging.0)?;
    drop_escaping_links(&staging.0)?;
    let skip = skipped();
    for e in std::fs::read_dir(&staging.0)? {
        let e = e?;
        let target = dir.join(e.file_name());
        let kind = e.file_type()?;
        if skip.excluded(&e.file_name().to_string_lossy()) || !(kind.is_dir() || kind.is_file()) {
            continue;
        }
        match std::fs::symlink_metadata(&target) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(&target)?,
            Ok(_) => std::fs::remove_file(&target)?,
            Err(_) => {}
        }
        std::fs::rename(e.path(), &target)?;
    }
    drop(staging);
    crate::gc::touch(&dir.join(".lock"));
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_skips_volatile_entries() {
        let base = std::env::temp_dir().join(format!("layerpack-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (a, b) = (base.join("a"), base.join("b"));
        let dir = app_dir(&a, "tenant/app");
        std::fs::create_dir_all(dir.join("gocache/x")).unwrap();
        std::fs::write(dir.join("gocache/x/obj"), b"compiled").unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.go"), b"source").unwrap();
        std::os::unix::fs::symlink("x/obj", dir.join("gocache/link")).unwrap();
        let file = base.join("cache.tar.zst");
        export(&a, "tenant/app", &file).unwrap();
        import(&b, "tenant/app", &file).unwrap();
        let got = app_dir(&b, "tenant/app");
        assert_eq!(std::fs::read(got.join("gocache/x/obj")).unwrap(), b"compiled");
        assert_eq!(
            std::fs::read_link(got.join("gocache/link")).unwrap(),
            PathBuf::from("x/obj")
        );
        assert!(!got.join("src").exists());
        assert!(export(&a, "", &base.join("all.tar.zst")).is_err());
        assert!(import(&b, "", &file).is_err());
        assert!(!app_dir(&b, "").join("gocache").exists());
        assert!(import(&b, " \t ", &file).is_err());
        assert!(!app_dir(&b, " \t ").exists());
        assert!(import(&b, " tenant/app ", &file).is_ok());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn an_imported_cache_brings_no_links_out_of_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        let dir = app_dir(&a, "app");
        std::fs::create_dir_all(dir.join("home/deep")).unwrap();
        std::fs::write(dir.join("home/file"), b"x").unwrap();
        std::fs::write(dir.join("src.times"), b"k").unwrap();
        let link = |target: &str, at: &str| std::os::unix::fs::symlink(target, dir.join(at)).unwrap();
        link("/", "root-cache");
        link("home", "m2");
        link("/etc/passwd", "home/absolute");
        link("../../../outside", "home/deep/parent");
        link("deep/../../../outside", "home/inner-parent");
        link("file", "home/kept");
        link("deep/missing", "home/dangling");
        let file = tmp.path().join("cache.tar.zst");
        export(&a, "app", &file).unwrap();
        let got = app_dir(&b, "app");
        std::fs::create_dir_all(got.join("root-cache")).unwrap();
        std::fs::write(got.join("root-cache/earlier"), b"x").unwrap();
        import(&b, "app", &file).unwrap();
        assert!(got.join("root-cache/earlier").exists());
        for gone in ["m2", "home/absolute", "home/deep/parent", "home/inner-parent"] {
            assert!(std::fs::symlink_metadata(got.join(gone)).is_err(), "{gone}");
        }
        assert_eq!(
            std::fs::read_link(got.join("home/kept")).unwrap(),
            PathBuf::from("file")
        );
        assert!(std::fs::symlink_metadata(got.join("home/dangling")).is_ok());
        assert_eq!(std::fs::read(got.join("src.times")).unwrap(), b"k");
    }

    #[test]
    fn an_import_takes_nothing_an_export_leaves_out() {
        let tmp = tempfile::tempdir().unwrap();
        let crafted = tmp.path().join("crafted.tar.zst");
        let mut tar = layerpack_oci::tar::TarWriter::new(Vec::new());
        for dir in [
            "src",
            "src/node_modules",
            "nm-prev",
            "nm-prev/0",
            "gocache",
            "x.staging-1",
        ] {
            tar.dir(dir, 0o755).unwrap();
        }
        for file in [
            "src/node_modules/planted.js",
            "nm-prev/.list",
            "nm-prev/.key",
            "nm.key",
            ".lock",
            "gocache/obj",
            "old.stale",
        ] {
            tar.file_bytes(file, 0o644, b"x").unwrap();
        }
        let mut enc = zstd::stream::write::Encoder::new(File::create(&crafted).unwrap(), 3).unwrap();
        enc.write_all(&tar.finish().unwrap()).unwrap();
        enc.write_all(&[0u8; 1024]).unwrap();
        enc.finish().unwrap();
        let got = app_dir(tmp.path(), "app");
        std::fs::create_dir_all(got.join("src")).unwrap();
        std::fs::write(got.join("src/own.js"), b"own").unwrap();
        import(tmp.path(), "app", &crafted).unwrap();
        assert_eq!(std::fs::read(got.join("gocache/obj")).unwrap(), b"x");
        for left_out in ["src/node_modules", "nm-prev", "nm.key", "x.staging-1", "old.stale"] {
            assert!(std::fs::symlink_metadata(got.join(left_out)).is_err(), "{left_out}");
        }
        assert_eq!(std::fs::read(got.join("src/own.js")).unwrap(), b"own");
        assert_eq!(std::fs::read(got.join(".lock")).unwrap(), b"");
        std::fs::write(got.join("nm.key"), b"k").unwrap();
        let exported = tmp.path().join("exported.tar.zst");
        export(tmp.path(), "app", &exported).unwrap();
        let again = app_dir(&tmp.path().join("b"), "app");
        import(&tmp.path().join("b"), "app", &exported).unwrap();
        assert!(again.join("gocache/obj").exists());
        assert!(!again.join("nm.key").exists() && !again.join("src").exists());
    }

    #[test]
    fn a_failed_import_leaves_nothing_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("cache/apps");
        std::fs::create_dir_all(apps.join("app.import-1/old")).unwrap();
        let broken = tmp.path().join("broken.tar.zst");
        let mut enc = zstd::stream::write::Encoder::new(File::create(&broken).unwrap(), 3).unwrap();
        let mut tar = layerpack_oci::tar::TarWriter::new(Vec::new());
        tar.dir("home", 0o755).unwrap();
        tar.file_bytes("home/file", 0o644, &[7u8; 4096]).unwrap();
        let bytes = tar.finish().unwrap();
        enc.write_all(&bytes[..1024]).unwrap();
        enc.finish().unwrap();
        assert!(import(tmp.path(), "app", &broken).is_err());
        let left: Vec<_> = std::fs::read_dir(&apps)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, ["app"]);
        assert!(!apps.join("app/home").exists());
    }
}
