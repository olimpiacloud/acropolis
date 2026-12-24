use anyhow::{Context, Result, bail};
use layerpack_store::nofollow::Dir;
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub(crate) const IMAGE_CACHES: &[(&str, &str)] = &[
    ("root-cache", "/root/.cache"),
    ("m2", "/root/.m2"),
    ("gradle", "/root/.gradle"),
    ("nuget", "/root/.nuget"),
    ("hex", "/root/.hex"),
    ("mix", "/root/.mix"),
    ("image-cargo-home", "/root/.cargo"),
    ("image-cargo-target", "/root/.cargo-target"),
    ("gem-cache", "/usr/local/bundle/cache"),
];

pub(crate) fn canonical_dir(path: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
    std::fs::canonicalize(path).with_context(|| format!("resolving {}", path.display()))
}

pub(crate) fn real_dir(path: &Path) -> Result<()> {
    for _ in 0..2 {
        match std::fs::symlink_metadata(path) {
            Ok(m) if m.is_dir() => return Ok(()),
            Ok(_) => std::fs::remove_file(path).with_context(|| format!("replacing {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("checking {}", path.display())),
        }
        match std::fs::create_dir(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
        }
    }
    bail!("{} is not a directory", path.display())
}

pub(crate) fn open_regular(path: &Path, write: bool) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = File::options()
        .read(!write)
        .write(write)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    Ok(file)
}

pub(crate) fn open_lock(dir: &Path) -> std::io::Result<File> {
    open_lock_with(dir, |path| open_regular(path, true))
}

fn open_lock_with(dir: &Path, open: impl Fn(&Path) -> std::io::Result<File>) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = dir.join(".lock");
    for _ in 0..2 {
        match open(&path) {
            Ok(f) => return Ok(f),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => match std::fs::symlink_metadata(&path) {
                Ok(m) if m.is_file() => return Err(e),
                Ok(m) if m.is_dir() => std::fs::remove_dir_all(&path)?,
                Ok(_) => std::fs::remove_file(&path)?,
                Err(_) => {}
            },
        }
        match File::options()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(f) => return Ok(f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    open(&path)
}

fn lock_now(file: &File) -> std::io::Result<bool> {
    if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(file), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    match std::io::Error::last_os_error() {
        e if e.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
        e => Err(e),
    }
}

pub(crate) fn lock_dir(dir: &Path) -> std::io::Result<Option<File>> {
    use std::os::unix::fs::OpenOptionsExt;
    let held = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    Ok(lock_now(&held)?.then_some(held))
}

pub(crate) fn hold_dir(dir: &Path, how: libc::c_int) -> std::io::Result<Option<File>> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let held = File::options().read(true).custom_flags(libc::O_DIRECTORY).open(dir)?;
    while unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&held), how) } != 0 {
        match std::io::Error::last_os_error() {
            e if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            e if e.kind() == std::io::ErrorKind::Interrupted => {}
            e => return Err(e),
        }
    }
    let (named, ours) = (std::fs::metadata(dir)?, held.metadata()?);
    Ok(((named.dev(), named.ino()) == (ours.dev(), ours.ino())).then_some(held))
}

pub(crate) fn layers_gate(rootfs: &Path) -> Result<File> {
    hold_dir(rootfs, libc::LOCK_EX)
        .with_context(|| format!("flock on {}: it must be on a local filesystem", rootfs.display()))?
        .with_context(|| format!("{} was replaced while it was being locked", rootfs.display()))
}

pub(crate) fn create_locked(dir: &Path) -> Result<File> {
    std::fs::create_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
    match lock_dir(dir) {
        Ok(Some(held)) => Ok(held),
        Ok(None) => bail!("{} is locked by another process", dir.display()),
        Err(e) => {
            let _ = std::fs::remove_dir(dir);
            Err(e).with_context(|| format!("flock on {}: it must be on a local filesystem", dir.display()))
        }
    }
}

fn new_lock(dir: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    File::options()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(WORK_LOCK))
}

const WORK_LOCK: &str = ".lock";

pub(crate) struct WorkDir {
    pub(crate) path: PathBuf,
    keep: bool,
    _lock: File,
}

impl WorkDir {
    pub(crate) fn create(root: &Path, prefix: &str, keep: bool) -> Result<WorkDir> {
        use std::hash::{BuildHasher, Hasher};
        let name = || {
            let nonce = std::collections::hash_map::RandomState::new().build_hasher().finish();
            format!("{prefix}-{nonce:016x}")
        };
        Self::create_named(root, keep, name, lock_now)
    }

    fn create_named(
        root: &Path,
        keep: bool,
        mut name: impl FnMut() -> String,
        flock: impl Fn(&File) -> std::io::Result<bool>,
    ) -> Result<WorkDir> {
        for _ in 0..32 {
            let path = root.join(name());
            match std::fs::create_dir(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
            }
            match new_lock(&path) {
                Ok(lock) => match flock(&lock) {
                    Ok(true) => {
                        return Ok(WorkDir {
                            path,
                            keep,
                            _lock: lock,
                        });
                    }
                    Ok(false) => {}
                    Err(e) => {
                        let _ = std::fs::remove_file(path.join(WORK_LOCK));
                        let _ = std::fs::remove_dir(&path);
                        return Err(e).with_context(|| {
                            format!(
                                "flock on {}: the work directory must be on a local filesystem",
                                path.join(WORK_LOCK).display()
                            )
                        });
                    }
                },
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::AlreadyExists
                    ) => {}
                Err(e) => {
                    let _ = std::fs::remove_dir(&path);
                    return Err(e).with_context(|| format!("locking {}", path.display()));
                }
            }
        }
        bail!("could not create a work directory of its own in {}", root.display())
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if self.keep {
            let _ = std::fs::remove_file(self.path.join(WORK_LOCK));
        } else {
            remove_work(&self.path);
        }
    }
}

pub(crate) struct Ownerless {
    path: PathBuf,
    _lock: Option<File>,
}

impl Ownerless {
    pub(crate) fn remove(self) {
        remove_work(&self.path);
    }
}

fn remove_work(path: &Path) {
    if !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
        let _ = std::fs::remove_file(path);
        return;
    }
    for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
        if entry.file_name() == WORK_LOCK {
            continue;
        }
        let _ = match entry.file_type() {
            Ok(t) if t.is_dir() => std::fs::remove_dir_all(entry.path()),
            _ => std::fs::remove_file(entry.path()),
        };
    }
    let _ = std::fs::remove_dir_all(path);
}

pub(crate) fn ownerless_work(root: &Path, unlocked_for: std::time::Duration) -> Vec<Ownerless> {
    ownerless_with(root, unlocked_for, |lock| open_regular(lock, true))
}

fn ownerless_with(
    root: &Path,
    unlocked_for: std::time::Duration,
    open: impl Fn(&Path) -> std::io::Result<File>,
) -> Vec<Ownerless> {
    let now = std::time::SystemTime::now();
    let old = |m: &std::fs::Metadata| {
        m.modified()
            .ok()
            .and_then(|at| now.duration_since(at).ok())
            .is_some_and(|age| age > unlocked_for)
    };
    let mut out = Vec::new();
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let lock = if !meta.is_dir() {
            if !old(&meta) {
                continue;
            }
            None
        } else {
            let lock = path.join(WORK_LOCK);
            match open(&lock) {
                Ok(lock) if lock_now(&lock).unwrap_or(false) => Some(lock),
                Ok(_) => continue,
                Err(_) if !old(&meta) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => match new_lock(&path) {
                    Ok(lock) if lock_now(&lock).unwrap_or(false) => Some(lock),
                    _ => continue,
                },
                Err(_) if std::fs::symlink_metadata(&lock).is_ok_and(|m| !m.is_file()) => None,
                Err(_) => continue,
            }
        };
        out.push(Ownerless { path, _lock: lock });
    }
    out
}

pub(crate) fn rename_below(base: &Path, from: &Path, to: &Path) -> std::io::Result<()> {
    let outside = |p: &Path| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not below {}", p.display(), base.display()),
        )
    };
    let from_rel = from.strip_prefix(base).map_err(|_| outside(from))?;
    let to_rel = to.strip_prefix(base).map_err(|_| outside(to))?;
    let dir = Dir::open(base)?;
    if let Some(parent) = to_rel.parent() {
        dir.create_dir_all(parent)?;
    }
    dir.rename(from_rel, to_rel)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Party {
    Layerpack,
    Steps,
}

#[derive(Default)]
struct Gate {
    state: Mutex<(Option<Party>, usize)>,
    freed: tokio::sync::Notify,
}

pub(crate) struct Pass(Arc<Gate>);

impl Pass {
    pub(crate) fn share(&self) -> Pass {
        self.0.state.lock().unwrap().1 += 1;
        Pass(self.0.clone())
    }

    pub(crate) async fn hold<T: Send + 'static>(
        self,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> std::result::Result<T, tokio::task::JoinError> {
        tokio::task::spawn_blocking(move || {
            let _held = self;
            job()
        })
        .await
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.1 -= 1;
        if state.1 == 0 {
            state.0 = None;
            self.0.freed.notify_waiters();
        }
    }
}

#[derive(Default)]
pub(crate) struct Gates(Mutex<HashMap<PathBuf, Arc<Gate>>>);

impl Gates {
    pub(crate) async fn enter(&self, tree: &Path, party: Party) -> Pass {
        let gate = self.0.lock().unwrap().entry(tree.to_path_buf()).or_default().clone();
        loop {
            let freed = gate.freed.notified();
            tokio::pin!(freed);
            freed.as_mut().enable();
            {
                let mut state = gate.state.lock().unwrap();
                if state.1 == 0 || state.0 == Some(party) {
                    *state = (Some(party), state.1 + 1);
                    break;
                }
            }
            freed.await;
        }
        Pass(gate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_where_a_step_directory_goes_is_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let (outside, home) = (tmp.path().join("outside"), tmp.path().join("home"));
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, &home).unwrap();
        real_dir(&home).unwrap();
        assert!(std::fs::symlink_metadata(&home).unwrap().is_dir());
        assert!(outside.is_dir());
        std::fs::write(tmp.path().join("file"), "x").unwrap();
        real_dir(&tmp.path().join("file")).unwrap();
        assert!(tmp.path().join("file").is_dir());
        std::fs::write(home.join("kept"), "x").unwrap();
        real_dir(&home).unwrap();
        assert!(home.join("kept").exists());
    }

    fn aged(path: &Path, secs: u64) {
        File::open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(secs))
            .unwrap();
    }

    #[test]
    fn a_work_directory_is_created_once_and_never_taken_from_another_build() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let first = WorkDir::create_named(root, false, || "abc-7".into(), lock_now).unwrap();
        std::fs::write(first.path.join("mine"), "first").unwrap();
        let mut names = ["abc-7", "abc-7", "abc-8"].into_iter();
        let second = WorkDir::create_named(root, false, || names.next().unwrap().into(), lock_now).unwrap();
        assert_eq!(second.path, root.join("abc-8"));
        assert_eq!(std::fs::read_to_string(first.path.join("mine")).unwrap(), "first");
        assert!(
            std::fs::read_dir(&second.path)
                .unwrap()
                .all(|e| e.unwrap().file_name() == WORK_LOCK)
        );
        assert!(WorkDir::create_named(root, false, || "abc-7".into(), lock_now).is_err());
        assert_eq!(std::fs::read_to_string(first.path.join("mine")).unwrap(), "first");
        std::fs::create_dir_all(root.join("abc-9/src")).unwrap();
        let mut names = ["abc-9", "abc-10"].into_iter();
        let third = WorkDir::create_named(root, true, || names.next().unwrap().into(), lock_now).unwrap();
        assert_eq!(third.path, root.join("abc-10"));
        assert!(root.join("abc-9/src").is_dir());
        let (gone, kept) = (first.path.clone(), third.path.clone());
        drop(first);
        drop(third);
        assert!(!gone.exists());
        assert!(kept.is_dir() && !kept.join(WORK_LOCK).exists());
        assert!(second.path.join(WORK_LOCK).is_file());
    }

    #[test]
    fn only_a_work_directory_whose_owner_is_gone_is_cleaned() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let hours = |n: u64| std::time::Duration::from_secs(n * 3600);
        let running = WorkDir::create_named(root, false, || "running".into(), lock_now).unwrap();
        std::fs::create_dir_all(running.path.join("src/a")).unwrap();
        aged(&running.path, 7 * 3600);
        let killed = root.join("killed");
        std::fs::create_dir_all(killed.join("src/a")).unwrap();
        std::fs::write(killed.join("src/a/file"), "x").unwrap();
        std::fs::write(killed.join(WORK_LOCK), "").unwrap();
        let (recent, old) = (root.join("unlocked-recent"), root.join("unlocked-old"));
        for dir in [&recent, &old] {
            std::fs::create_dir_all(dir.join("src")).unwrap();
        }
        aged(&old, 7 * 3600);
        let linked = root.join("linked-lock-old");
        std::fs::create_dir(&linked).unwrap();
        std::fs::write(root.join("victim"), "kept").unwrap();
        std::os::unix::fs::symlink(root.join("victim"), linked.join(WORK_LOCK)).unwrap();
        aged(&linked, 7 * 3600);
        let found = ownerless_work(root, hours(6));
        let mut names: Vec<String> = found
            .iter()
            .map(|w| w.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["killed", "linked-lock-old", "unlocked-old"]);
        found.into_iter().for_each(Ownerless::remove);
        assert!(!killed.exists() && !old.exists() && !linked.exists());
        assert!(recent.join("src").is_dir());
        assert!(running.path.join("src/a").is_dir());
        assert_eq!(std::fs::read_to_string(root.join("victim")).unwrap(), "kept");
        aged(&root.join("victim"), 7 * 3600);
        let found = ownerless_work(root, hours(6));
        assert_eq!(found.len(), 1);
        found.into_iter().for_each(Ownerless::remove);
        assert!(!root.join("victim").exists());
        let was = running.path.clone();
        drop(running);
        assert!(!was.exists());
    }

    #[test]
    fn a_work_directory_whose_lock_cannot_be_opened_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (busy, piped) = (root.join("busy"), root.join("piped"));
        std::fs::create_dir_all(busy.join("src")).unwrap();
        std::fs::write(busy.join(WORK_LOCK), "").unwrap();
        std::fs::create_dir(&piped).unwrap();
        let pipe = std::ffi::CString::new(piped.join(WORK_LOCK).to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        aged(&busy, 7 * 3600);
        aged(&piped, 7 * 3600);
        let found = ownerless_with(root, std::time::Duration::from_secs(6 * 3600), |_| {
            Err(std::io::Error::from_raw_os_error(libc::EMFILE))
        });
        let names: Vec<_> = found.iter().map(|w| w.path.file_name().unwrap()).collect();
        assert_eq!(names, ["piped"]);
        found.into_iter().for_each(Ownerless::remove);
        assert!(busy.join("src").is_dir() && !piped.exists());
    }

    #[test]
    fn a_work_directory_that_flock_refuses_is_removed_and_the_build_says_why() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut tried = 0;
        let name = || {
            tried += 1;
            format!("abc-{tried}")
        };
        let refused = WorkDir::create_named(root, false, name, |_| {
            Err(std::io::Error::from_raw_os_error(libc::ENOLCK))
        });
        let said = format!("{:#}", refused.err().unwrap());
        assert!(said.contains("flock") && said.contains("local filesystem"), "{said}");
        assert_eq!(tried, 1);
        assert_eq!(std::fs::read_dir(root).unwrap().count(), 0);
        let asked = std::cell::Cell::new(0);
        let mut names = ["abc-1", "abc-2"].into_iter();
        let taken = WorkDir::create_named(
            root,
            false,
            || names.next().unwrap().into(),
            |lock| {
                asked.set(asked.get() + 1);
                Ok(asked.get() > 1 && lock_now(lock)?)
            },
        )
        .unwrap();
        assert_eq!(taken.path, root.join("abc-2"));
        assert!(root.join("abc-1").join(WORK_LOCK).is_file());
    }

    #[test]
    fn the_lock_is_never_a_link_or_a_pipe() {
        let tmp = tempfile::tempdir().unwrap();
        let victim = tmp.path().join("victim");
        std::os::unix::fs::symlink(&victim, tmp.path().join(".lock")).unwrap();
        open_lock(tmp.path()).unwrap();
        assert!(!victim.exists());
        assert!(std::fs::symlink_metadata(tmp.path().join(".lock")).unwrap().is_file());
        std::fs::remove_file(tmp.path().join(".lock")).unwrap();
        let pipe = std::ffi::CString::new(tmp.path().join(".lock").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        open_lock(tmp.path()).unwrap();
        assert!(std::fs::symlink_metadata(tmp.path().join(".lock")).unwrap().is_file());
        let first = open_lock(tmp.path()).unwrap();
        let second = open_lock(tmp.path()).unwrap();
        use std::os::unix::fs::MetadataExt;
        assert_eq!(first.metadata().unwrap().ino(), second.metadata().unwrap().ino());
    }

    #[test]
    fn a_regular_lock_that_cannot_be_opened_stays_where_it_is() {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        let held = open_lock(tmp.path()).unwrap();
        assert!(lock_now(&held).unwrap());
        let out_of_descriptors = |_: &Path| Err(std::io::Error::from_raw_os_error(libc::EMFILE));
        let refused = open_lock_with(tmp.path(), out_of_descriptors).unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(libc::EMFILE));
        let again = open_lock(tmp.path()).unwrap();
        assert_eq!(again.metadata().unwrap().ino(), held.metadata().unwrap().ino());
        assert!(
            !lock_now(&again).unwrap(),
            "a second lock file took the place of the held one"
        );
        std::fs::remove_file(tmp.path().join(".lock")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("victim"), tmp.path().join(".lock")).unwrap();
        open_lock_with(tmp.path(), out_of_descriptors).unwrap();
        assert!(std::fs::symlink_metadata(tmp.path().join(".lock")).unwrap().is_file());
    }

    #[test]
    fn a_pipe_is_not_a_cache_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nm.key");
        let pipe = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        assert!(open_regular(&path, false).is_err());
        assert!(open_regular(&path, true).is_err());
        assert!(Dir::open(tmp.path()).unwrap().read_to_string("nm.key").is_err());
    }

    #[test]
    fn a_rename_never_goes_through_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(base.join("src/app/.next/cache")).unwrap();
        std::fs::create_dir_all(outside.join("cache")).unwrap();
        rename_below(&base, &base.join("src/app/.next/cache"), &base.join("node/a")).unwrap();
        assert!(base.join("node/a").is_dir());
        std::fs::remove_dir(base.join("src/app/.next")).unwrap();
        std::os::unix::fs::symlink(&outside, base.join("src/app/.next")).unwrap();
        assert!(rename_below(&base, &base.join("src/app/.next/cache"), &base.join("node/b")).is_err());
        assert!(outside.join("cache").is_dir());
        assert!(rename_below(&base, &outside.join("cache"), &base.join("node/c")).is_err());
        std::fs::remove_dir_all(base.join("node")).unwrap();
        std::os::unix::fs::symlink(&outside, base.join("node")).unwrap();
        std::fs::create_dir_all(base.join("src/x")).unwrap();
        assert!(rename_below(&base, &base.join("src/x"), &base.join("node/x")).is_err());
        assert!(!outside.join("x").exists());
    }

    #[tokio::test]
    async fn layerpack_and_steps_never_hold_a_tree_together() {
        let gates = Arc::new(Gates::default());
        let tree = Path::new("/tree");
        let first = gates.enter(tree, Party::Layerpack).await;
        let also = gates.enter(tree, Party::Layerpack).await;
        let other = gates.enter(Path::new("/other"), Party::Steps).await;
        let g2 = gates.clone();
        let step = tokio::spawn(async move {
            let _pass = g2.enter(Path::new("/tree"), Party::Steps).await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!step.is_finished());
        drop(first);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!step.is_finished());
        drop(also);
        tokio::time::timeout(std::time::Duration::from_secs(5), step)
            .await
            .unwrap()
            .unwrap();
        drop(other);
        let _steps = gates.enter(tree, Party::Steps).await;
        let _more = gates.enter(tree, Party::Steps).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tree_stays_held_while_its_blocking_job_runs_after_the_future_is_gone() {
        let gates = Arc::new(Gates::default());
        let tree = Path::new("/tree");
        let (started, has_started) = std::sync::mpsc::channel::<()>();
        let (finish, may_finish) = std::sync::mpsc::channel::<()>();
        let pass = gates.enter(tree, Party::Layerpack).await;
        let shared = pass.share();
        let copy = tokio::spawn(shared.hold(move || {
            started.send(()).unwrap();
            may_finish.recv().unwrap();
        }));
        tokio::task::spawn_blocking(move || has_started.recv().unwrap())
            .await
            .unwrap();
        copy.abort();
        assert!(copy.await.unwrap_err().is_cancelled());
        drop(pass);
        let g2 = gates.clone();
        let step = tokio::spawn(async move {
            let _pass = g2.enter(Path::new("/tree"), Party::Steps).await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!step.is_finished(), "a step got the tree under a running job");
        finish.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), step)
            .await
            .unwrap()
            .unwrap();
    }
}
