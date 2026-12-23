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
    use std::os::unix::fs::OpenOptionsExt;
    let path = dir.join(".lock");
    for _ in 0..2 {
        match open_regular(&path, true) {
            Ok(f) => return Ok(f),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => match std::fs::symlink_metadata(&path) {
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
    open_regular(&path, true)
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
