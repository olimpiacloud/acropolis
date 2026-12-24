use anyhow::Result;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub fn touch(path: &Path) {
    if let Ok(f) = crate::dirs::open_regular(path, true) {
        let _ = f.set_modified(SystemTime::now());
    }
}

pub(crate) const SHARED_LEFTOVER_AGE: Duration = Duration::from_secs(6 * 3600);

pub struct HomeLock {
    _file: File,
}

fn lock_file(home: &Path) -> Option<File> {
    std::fs::create_dir_all(home).ok()?;
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.join(".gc.lock"))
        .ok()
}

pub fn shared(home: &Path) -> Option<HomeLock> {
    let f = lock_file(home)?;
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH) };
    (rc == 0).then_some(HomeLock { _file: f })
}

fn exclusive(home: &Path) -> Option<HomeLock> {
    let f = lock_file(home)?;
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    (rc == 0).then_some(HomeLock { _file: f })
}

#[derive(Debug)]
struct Unit {
    path: PathBuf,
    size: u64,
    last_use: SystemTime,
    lock: Option<PathBuf>,
    markers: Vec<PathBuf>,
    layer: bool,
}

#[derive(Debug, Default)]
pub struct GcReport {
    pub before: u64,
    pub after: u64,
    pub removed: usize,
    pub exclusive: bool,
}

pub fn dir_size(path: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                stack.push(e.path());
            } else {
                total += m.len();
            }
        }
    }
    total
}

fn mtime(p: &Path) -> SystemTime {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default()
}

fn units(home: &Path, rootfs: &Path) -> Vec<Unit> {
    let mut out = Vec::new();
    for algo in entries(&home.join("store").join("blobs")) {
        for shard in entries(&algo) {
            for blob in entries(&shard) {
                if blob.extension().is_some_and(|e| e == "sha256") {
                    continue;
                }
                let size = std::fs::metadata(&blob).map(|m| m.len()).unwrap_or(0);
                out.push(Unit {
                    last_use: mtime(&blob),
                    path: blob,
                    size,
                    lock: None,
                    markers: Vec::new(),
                    layer: false,
                });
            }
        }
    }
    for t in entries(&home.join("toolchains")) {
        if t.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')) {
            continue;
        }
        let marker = t.join(".layerpack-complete");
        out.push(Unit {
            size: dir_size(&t),
            last_use: mtime(&marker),
            path: t,
            lock: None,
            markers: vec![marker],
            layer: false,
        });
    }
    for r in entries(rootfs) {
        let name = r
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.ends_with(".complete") || name.starts_with('.') || !r.is_dir() {
            continue;
        }
        let marker = rootfs.join(format!("{name}.complete"));
        out.push(Unit {
            size: dir_size(&r),
            last_use: mtime(&marker),
            path: r,
            lock: None,
            markers: vec![rootfs.join(format!("{name}.anonymous")), marker],
            layer: true,
        });
    }
    for a in entries(&home.join("cache").join("apps")) {
        let lock = a.join(".lock");
        out.push(Unit {
            size: dir_size(&a),
            last_use: mtime(&lock),
            path: a,
            lock: Some(lock),
            markers: Vec::new(),
            layer: false,
        });
    }
    out
}

fn try_lock(lock: &Path) -> Result<Option<File>, ()> {
    let Ok(f) = crate::dirs::open_regular(lock, true) else {
        return Ok(None);
    };
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 { Err(()) } else { Ok(Some(f)) }
}

fn remove(path: &Path) {
    if path.is_dir() {
        let _ = std::fs::remove_dir_all(path);
    } else {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(path.with_extension("sha256"));
    }
}

fn evict_layer(u: &Unit, rootfs: &Path, idle: impl Fn(SystemTime) -> bool) -> bool {
    let aside = {
        let Ok(_gate) = crate::dirs::layers_gate(rootfs) else {
            return false;
        };
        let Ok(Some(_unused)) = crate::dirs::hold_dir(&u.path, libc::LOCK_EX | libc::LOCK_NB) else {
            return false;
        };
        if !u.markers.last().is_none_or(|complete| idle(mtime(complete))) {
            return false;
        }
        let aside = PathBuf::from(format!("{}.stale", crate::run::staging(&u.path).display()));
        if std::fs::rename(&u.path, &aside).is_err() {
            return false;
        }
        for marker in &u.markers {
            let _ = std::fs::remove_file(marker);
        }
        aside
    };
    remove(&aside);
    true
}

fn sweep_leftovers(home: &Path, rootfs: &Path, older_than: Duration) {
    let now = SystemTime::now();
    let old = |p: &Path| now.duration_since(mtime(p)).map(|d| d > older_than).unwrap_or(false);
    for work in crate::dirs::ownerless_work(&home.join("work"), older_than) {
        work.remove();
    }
    for p in entries(&home.join("store").join("tmp")) {
        if old(&p) {
            remove(&p);
        }
    }
    for dir in [
        home.join("toolchains"),
        home.join("cache").join("apps"),
        rootfs.to_path_buf(),
    ] {
        for p in entries(&dir) {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !(name.starts_with('.') && (name.contains(".staging-") || name.ends_with(".stale"))) || !old(&p) {
                continue;
            }
            let folder = std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir());
            let lock = folder.then(|| crate::dirs::lock_dir(&p));
            if matches!(lock, Some(Ok(None) | Err(_))) {
                continue;
            }
            remove(&p);
        }
    }
    for app in entries(&home.join("cache").join("apps")) {
        for p in entries(&app) {
            if p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(".src-old-"))
                && old(&p)
            {
                remove(&p);
            }
        }
    }
}

/// Base image records refetch with one manifest request, so a week without a refresh is enough.
const IMAGE_CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 3600);

/// `layer-cache/*.json` records are dropped once their blob is gone (they can never hit again),
/// `cache/images/*` once older than [`IMAGE_CACHE_TTL`].
fn sweep_caches(home: &Path, older_than: Duration) {
    let now = SystemTime::now();
    let old = |p: &Path, age: Duration| now.duration_since(mtime(p)).is_ok_and(|d| d > age);
    let blobs = home.join("store").join("blobs");
    let blob_exists = |record: &Path| {
        let Ok(text) = std::fs::read(record) else { return true };
        serde_json::from_slice::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| layerpack_store::Integrity::parse_oci(v["digest"].as_str()?).ok())
            .is_some_and(|i| {
                let hex = i.hex();
                blobs.join(i.algo.name()).join(&hex[..2]).join(&hex).exists()
            })
    };
    for p in entries(&home.join("layer-cache")) {
        let record = p.extension().is_some_and(|e| e == "json");
        if (record && !blob_exists(&p)) || (!record && old(&p, older_than)) {
            let _ = std::fs::remove_file(&p);
        }
    }
    for p in entries(&home.join("cache").join("images")) {
        if old(&p, IMAGE_CACHE_TTL) {
            let _ = std::fs::remove_file(&p);
        }
    }
}

pub fn collect(home: &Path, rootfs: &Path, max_size: u64) -> Result<GcReport> {
    let lock = exclusive(home);
    let exclusive = lock.is_some();
    let grace = if exclusive {
        Duration::from_secs(0)
    } else {
        Duration::from_secs(3600)
    };
    let leftover_age = if exclusive {
        Duration::from_secs(600)
    } else {
        SHARED_LEFTOVER_AGE
    };
    sweep_leftovers(home, rootfs, leftover_age);
    let mut all = units(home, rootfs);
    let before: u64 = all.iter().map(|u| u.size).sum();
    let mut total = before;
    all.sort_by_key(|u| u.last_use);
    let now = SystemTime::now();
    let mut removed = 0;
    let idle = |last_use: SystemTime| !now.duration_since(last_use).map(|d| d < grace).unwrap_or(true);
    for u in all {
        if total <= max_size {
            break;
        }
        if !idle(u.last_use) {
            continue;
        }
        let Ok(_held) = u.lock.as_deref().map_or(Ok(None), try_lock) else {
            continue;
        };
        if u.layer {
            if !evict_layer(&u, rootfs, idle) {
                continue;
            }
        } else {
            for marker in &u.markers {
                let _ = std::fs::remove_file(marker);
            }
            remove(&u.path);
        }
        total = total.saturating_sub(u.size);
        removed += 1;
    }
    sweep_caches(home, leftover_age);
    drop(lock);
    Ok(GcReport {
        before,
        after: total,
        removed,
        exclusive,
    })
}

pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, mul) = match s.chars().last()? {
        'K' | 'k' => (&s[..s.len() - 1], 1u64 << 10),
        'M' | 'm' => (&s[..s.len() - 1], 1 << 20),
        'G' | 'g' => (&s[..s.len() - 1], 1 << 30),
        'T' | 't' => (&s[..s.len() - 1], 1 << 40),
        _ => (s, 1),
    };
    num.trim()
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(|n| (n * mul as f64) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("10G"), Some(10 << 30));
        assert_eq!(parse_size("512M"), Some(512 << 20));
        assert_eq!(parse_size("1.5g"), Some((1.5 * (1u64 << 30) as f64) as u64));
        assert_eq!(parse_size("100"), Some(100));
        assert_eq!(parse_size("-1G"), None);
        assert_eq!(parse_size("NaN"), None);
    }

    #[test]
    fn evicts_least_recently_used_first() {
        let home = std::env::temp_dir().join(format!("layerpack-gc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let shard = home.join("store/blobs/sha256/ab");
        std::fs::create_dir_all(&shard).unwrap();
        let old = shard.join("ab01");
        let new = shard.join("ab02");
        std::fs::write(&old, vec![0u8; 4096]).unwrap();
        std::fs::write(&new, vec![0u8; 4096]).unwrap();
        File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(7200))
            .unwrap();
        let r = collect(&home, &home.join("rootfs"), 5000).unwrap();
        assert_eq!(r.removed, 1);
        assert!(!old.exists());
        assert!(new.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn an_evicted_image_layer_takes_both_of_its_markers() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, rootfs) = (tmp.path().join("home"), tmp.path().join("rootfs"));
        std::fs::create_dir_all(rootfs.join("abcd/etc")).unwrap();
        std::fs::write(rootfs.join("abcd/etc/os-release"), vec![0u8; 4096]).unwrap();
        for marker in ["abcd.complete", "abcd.anonymous"] {
            std::fs::write(rootfs.join(marker), "").unwrap();
        }
        File::options()
            .write(true)
            .open(rootfs.join("abcd.complete"))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(7200))
            .unwrap();
        let report = collect(&home, &rootfs, 0).unwrap();
        assert_eq!(report.removed, 1);
        assert_eq!(std::fs::read_dir(&rootfs).unwrap().count(), 0);
    }

    #[test]
    fn a_layer_is_evicted_only_while_nobody_holds_its_folder_and_it_is_still_idle() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, rootfs) = (tmp.path().join("home"), tmp.path().join("rootfs"));
        let (layer, complete) = (rootfs.join("abcd"), rootfs.join("abcd.complete"));
        std::fs::create_dir_all(layer.join("etc")).unwrap();
        std::fs::write(layer.join("etc/os-release"), vec![0u8; 4096]).unwrap();
        std::fs::write(&complete, "").unwrap();
        std::fs::write(rootfs.join("abcd.anonymous"), "").unwrap();
        let aged = || {
            File::options()
                .write(true)
                .open(&complete)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(7200))
                .unwrap()
        };
        let whole = || layer.join("etc/os-release").is_file() && std::fs::read_dir(&rootfs).unwrap().count() == 3;
        let now = SystemTime::now();
        let idle = |last_use: SystemTime| {
            now.duration_since(last_use)
                .is_ok_and(|d| d >= Duration::from_secs(3600))
        };

        aged();
        let listed = units(&home, &rootfs);
        assert!(listed.len() == 1 && listed[0].layer && idle(listed[0].last_use));
        touch(&complete);
        assert!(
            !evict_layer(&listed[0], &rootfs, idle),
            "a layer used after it was listed was evicted"
        );
        assert!(whole());

        aged();
        let pull = crate::dirs::hold_dir(&layer, libc::LOCK_SH).unwrap().unwrap();
        let report = collect(&home, &rootfs, 0).unwrap();
        assert!(report.exclusive);
        assert_eq!(report.removed, 0, "a layer was evicted while a pull held its folder");
        assert!(whole());
        drop(pull);
        let evicted = (0..200).any(|_| {
            collect(&home, &rootfs, 0).unwrap();
            let left = std::fs::read_dir(&rootfs).unwrap().count();
            if left > 0 {
                std::thread::sleep(Duration::from_millis(25));
            }
            left == 0
        });
        assert!(evicted, "an idle layer with a free folder stayed");
    }

    #[test]
    fn the_staging_folder_a_cancelled_pull_left_is_swept_once_it_is_old() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, rootfs) = (tmp.path().join("home"), tmp.path().join("rootfs"));
        let (left, running) = (
            rootfs.join(".abcd.staging-7-00000000000000ff"),
            rootfs.join(".ef01.staging-7-00000000000000aa"),
        );
        for dir in [&left, &running, &rootfs.join("abcd")] {
            std::fs::create_dir_all(dir.join("etc")).unwrap();
            std::fs::write(dir.join("etc/os-release"), "x").unwrap();
        }
        std::fs::write(rootfs.join("abcd.complete"), "").unwrap();
        File::open(&left)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(7200))
            .unwrap();
        let report = collect(&home, &rootfs, u64::MAX).unwrap();
        assert!(report.exclusive);
        assert!(!left.exists(), "the leftover of a cancelled pull stayed");
        assert!(running.join("etc/os-release").is_file());
        assert!(rootfs.join("abcd/etc/os-release").is_file() && rootfs.join("abcd.complete").is_file());
    }

    #[test]
    fn a_staging_folder_is_swept_only_when_it_is_old_and_its_lock_is_free() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, rootfs) = (tmp.path().join("home"), tmp.path().join("rootfs"));
        let (running, killed, moved_aside) = (
            rootfs.join(".abcd.staging-7-00000000000000ff"),
            rootfs.join(".ef01.staging-7-00000000000000aa"),
            rootfs.join(".ef01.staging-7-00000000000000bb.stale"),
        );
        for dir in [&running, &killed, &moved_aside] {
            std::fs::create_dir_all(dir.join("usr")).unwrap();
            std::fs::write(dir.join("usr/file"), "x").unwrap();
            File::open(dir)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(30 * 24 * 3600))
                .unwrap();
        }
        let pull = crate::dirs::lock_dir(&running).unwrap().unwrap();
        let placing = crate::dirs::lock_dir(&moved_aside).unwrap().unwrap();
        assert!(collect(&home, &rootfs, u64::MAX).unwrap().exclusive);
        assert!(
            running.join("usr/file").is_file(),
            "the staging folder of a running pull was swept"
        );
        assert!(moved_aside.join("usr/file").is_file());
        assert!(!killed.exists(), "the leftover of a killed pull stayed");
        drop((pull, placing));
        let emptied = (0..200).any(|_| {
            collect(&home, &rootfs, u64::MAX).unwrap();
            let left = std::fs::read_dir(&rootfs).unwrap().count();
            if left > 0 {
                std::thread::sleep(Duration::from_millis(25));
            }
            left == 0
        });
        assert!(emptied, "a staging folder with a free lock stayed");
    }

    #[test]
    fn the_staging_folder_of_a_toolchain_being_installed_is_not_evicted() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, rootfs) = (tmp.path().join("home"), tmp.path().join("rootfs"));
        let installing = home.join("toolchains/.node-22.0.0.staging-7-00000000000000ff");
        let idle = home.join("toolchains/go-1.25.3");
        for dir in [&installing, &idle] {
            std::fs::create_dir_all(dir.join("bin")).unwrap();
            std::fs::write(dir.join("bin/tool"), vec![0u8; 4096]).unwrap();
        }
        std::fs::write(idle.join(".layerpack-complete"), "").unwrap();
        File::options()
            .write(true)
            .open(idle.join(".layerpack-complete"))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(7200))
            .unwrap();
        let _build = shared(&home).unwrap();
        let report = collect(&home, &rootfs, 1024).unwrap();
        assert!(!report.exclusive);
        assert!(!idle.exists(), "nothing was evicted");
        assert!(
            installing.join("bin/tool").is_file(),
            "the staging folder of a toolchain being installed was evicted"
        );
    }

    #[test]
    fn the_work_directory_of_a_running_build_outlives_a_collection() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let work = home.join("work");
        std::fs::create_dir_all(work.join("left-behind/src")).unwrap();
        let running = crate::dirs::WorkDir::create(&work, "abc", false).unwrap();
        std::fs::create_dir(running.path.join("src")).unwrap();
        for dir in [&running.path, &work.join("left-behind")] {
            File::open(dir)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(7200))
                .unwrap();
        }
        let report = collect(home, &home.join("rootfs"), u64::MAX).unwrap();
        assert!(report.exclusive);
        assert!(running.path.join("src").is_dir());
        assert!(!work.join("left-behind").exists());
    }

    #[test]
    fn sweeps_dead_layer_records_and_stale_image_records() {
        let home = std::env::temp_dir().join(format!("layerpack-gc-caches-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let shard = home.join("store/blobs/sha256/ab");
        std::fs::create_dir_all(&shard).unwrap();
        let (evicted, kept) = (format!("ab{}", "0".repeat(62)), format!("ab{}1", "0".repeat(61)));
        let age = |p: &Path, secs: u64| {
            File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(secs))
                .unwrap()
        };
        for b in [&evicted, &kept] {
            std::fs::write(shard.join(b), vec![0u8; 4096]).unwrap();
        }
        age(&shard.join(&evicted), 7200);
        let layers = home.join("layer-cache");
        std::fs::create_dir_all(&layers).unwrap();
        for (name, blob) in [("gone", &evicted), ("live", &kept)] {
            std::fs::write(
                layers.join(format!("{name}.json")),
                format!(r#"{{"digest":"sha256:{blob}"}}"#),
            )
            .unwrap();
        }
        std::fs::write(layers.join("junk.json"), "not json").unwrap();
        let images = home.join("cache/images");
        std::fs::create_dir_all(&images).unwrap();
        for f in ["stale.json", "stale.config", "fresh.json", "fresh.config"] {
            std::fs::write(images.join(f), "{}").unwrap();
        }
        age(&images.join("stale.json"), 8 * 24 * 3600);
        age(&images.join("stale.config"), 8 * 24 * 3600);
        collect(&home, &home.join("rootfs"), 5000).unwrap();
        assert!(!shard.join(&evicted).exists());
        assert!(!layers.join("gone.json").exists());
        assert!(!layers.join("junk.json").exists());
        assert!(layers.join("live.json").exists());
        assert!(!images.join("stale.json").exists() && !images.join("stale.config").exists());
        assert!(images.join("fresh.json").exists() && images.join("fresh.config").exists());
        let _ = std::fs::remove_dir_all(&home);
    }
}
