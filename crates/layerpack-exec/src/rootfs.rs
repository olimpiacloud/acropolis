use crate::fd;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;

#[derive(Clone, Debug)]
pub struct Bind {
    pub host: PathBuf,
    pub guest: String,
    pub readonly: bool,
}

#[derive(Clone, Debug)]
pub struct RootfsRun {
    pub step: String,
    pub lower: Vec<PathBuf>,
    pub upper: PathBuf,
    pub work: PathBuf,
    pub merged: PathBuf,
    pub binds: Vec<Bind>,
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: String,
    pub network: bool,
}

struct Entry {
    name: CString,
    identity: fd::Identity,
}

struct PreparedBind {
    source: Vec<CString>,
    identity: fd::Identity,
    guest: Vec<CString>,
    readonly: bool,
}

struct Prepared {
    dir: CString,
    dir_identity: fd::Identity,
    upper: Entry,
    work: Entry,
    merged: Entry,
    lower: Vec<Vec<CString>>,
    options: Vec<u8>,
    binds: Vec<PreparedBind>,
    sources: Vec<RawFd>,
    sys: Vec<CString>,
    resolv_src: Option<CString>,
    resolv: Vec<CString>,
    cwd: CString,
    network: bool,
    layerpack: libc::pid_t,
    startup: crate::Startup,
}

fn cpath(p: &Path) -> Result<CString> {
    Ok(CString::new(p.as_os_str().as_bytes())?)
}

fn append(options: &mut [u8], at: &mut usize, bytes: &[u8]) {
    options[*at..*at + bytes.len()].copy_from_slice(bytes);
    *at += bytes.len();
}

fn append_fd(options: &mut [u8], at: &mut usize, fd: RawFd) {
    append(options, at, fd::PROC_FD);
    *at += fd::decimal(fd.max(0) as u32, &mut options[*at..]);
}

fn enter(p: &mut Prepared) -> std::io::Result<()> {
    use crate::check;
    unsafe {
        crate::die_with_layerpack(p.layerpack)?;
        let mut flags = libc::CLONE_NEWNS | libc::CLONE_NEWUTS | libc::CLONE_NEWIPC | libc::CLONE_NEWPID;
        if !p.network {
            flags |= libc::CLONE_NEWNET;
        }
        check(libc::unshare(flags))?;
        crate::fork_into_pid_namespace()?;
        check(libc::mount(
            std::ptr::null(),
            c"/".as_ptr(),
            std::ptr::null(),
            libc::MS_REC | libc::MS_PRIVATE,
            std::ptr::null(),
        ))?;
        let dir = libc::open(
            p.dir.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        );
        if dir < 0 {
            return Err(std::io::Error::last_os_error());
        }
        fd::expect(dir, Some(p.dir_identity))?;
        let mut entries = [-1; 3];
        for (entry, fd) in [&p.upper, &p.work, &p.merged].into_iter().zip(entries.iter_mut()) {
            *fd = fd::open_beneath(dir, &entry.name, true)?;
            fd::expect(*fd, Some(entry.identity))?;
        }
        let [upper, work, merged] = entries;
        let mut at = 0;
        append(&mut p.options, &mut at, b"lowerdir=");
        for (i, names) in p.lower.iter().enumerate() {
            let lower = fd::open_path(names, true, None)?;
            if i > 0 {
                append(&mut p.options, &mut at, b":");
            }
            append_fd(&mut p.options, &mut at, lower);
        }
        append(&mut p.options, &mut at, b",upperdir=");
        append_fd(&mut p.options, &mut at, upper);
        append(&mut p.options, &mut at, b",workdir=");
        append_fd(&mut p.options, &mut at, work);
        for (b, source) in p.binds.iter().zip(p.sources.iter_mut()) {
            *source = fd::open_path(&b.source, true, Some(b.identity))?;
        }
        check(libc::mount(
            c"overlay".as_ptr(),
            fd::ProcFd::new(merged).path().as_ptr(),
            c"overlay".as_ptr(),
            0,
            p.options.as_ptr() as *const libc::c_void,
        ))?;
        let rootfs = fd::open_beneath(dir, &p.merged.name, true)?;
        let mut st: libc::statfs = std::mem::zeroed();
        check(libc::fstatfs(rootfs, &mut st))?;
        if st.f_type as libc::c_long != OVERLAYFS_SUPER_MAGIC {
            return Err(std::io::Error::from_raw_os_error(libc::ESTALE));
        }
        let sys = libc::open(c"/sys".as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC);
        if sys < 0 {
            return Err(std::io::Error::last_os_error());
        }
        fd::bind_onto(sys, rootfs, &p.sys, true, false, Some(true))?;
        if let Some(src) = &p.resolv_src {
            let src = libc::open(src.as_ptr(), libc::O_PATH | libc::O_CLOEXEC);
            if src >= 0 {
                let _ = fd::bind_onto(src, rootfs, &p.resolv, false, false, Some(true));
            }
        }
        for (b, source) in p.binds.iter().zip(&p.sources) {
            fd::bind_onto(*source, rootfs, &b.guest, true, false, b.readonly.then_some(true))?;
        }
        // pivot_root rather than chroot: the host root leaves the step's mount namespace entirely.
        check(libc::fchdir(rootfs))?;
        check(libc::syscall(libc::SYS_pivot_root, c".".as_ptr(), c".".as_ptr()) as libc::c_int)?;
        check(libc::umount2(c".".as_ptr(), libc::MNT_DETACH))?;
        check(libc::chdir(p.cwd.as_ptr()))?;
        crate::mount_proc_and_dev()?;
        if !p.network {
            crate::bring_up_lo();
        }
        crate::fork_step(p.startup)?;
        crate::drop_caps()?;
        crate::cloexec_inherited_fds();
        crate::seccomp::install()
    }
}

const OVERLAYFS_SUPER_MAGIC: libc::c_long = 0x794c_7630;

fn on_overlayfs(dir: &OwnedFd) -> Result<bool> {
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    crate::check(unsafe { libc::fstatfs(dir.as_raw_fd(), &mut st) })?;
    Ok(st.f_type as libc::c_long == OVERLAYFS_SUPER_MAGIC)
}

struct RunDir {
    path: PathBuf,
    dir: OwnedFd,
    upper: OwnedFd,
    work: OwnedFd,
    merged: OwnedFd,
    names: [CString; 3],
}

fn fresh_run_dir(spec: &RootfsRun) -> Result<RunDir> {
    use std::os::unix::fs::OpenOptionsExt;
    let Some(path) = spec.upper.parent().filter(|d| d.is_absolute()) else {
        bail!("{} must be an absolute path", spec.upper.display());
    };
    let name = |p: &Path| match (p.parent(), p.file_name()) {
        (Some(parent), Some(name)) if parent == path => Ok(CString::new(name.as_bytes())?),
        _ => bail!(
            "the upper, work and merged directories of an image step must share a directory of their own: {} is not in {}",
            p.display(),
            path.display()
        ),
    };
    let names = [name(&spec.upper)?, name(&spec.work)?, name(&spec.merged)?];
    if names[0] == names[1] || names[0] == names[2] || names[1] == names[2] {
        bail!("the upper, work and merged directories of an image step must differ");
    }
    std::fs::create_dir(path)
        .with_context(|| format!("{} must not exist before its image step runs", path.display()))?;
    let dir: OwnedFd = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?
        .into();
    let entry = |name: &CString| {
        fd::make_dir_at(&dir, name, true).with_context(|| format!("creating {name:?} in {}", path.display()))
    };
    let (upper, work, merged) = (entry(&names[0])?, entry(&names[1])?, entry(&names[2])?);
    Ok(RunDir {
        path: path.to_path_buf(),
        dir,
        upper,
        work,
        merged,
        names,
    })
}

fn guest_names(guest: &str) -> Result<Vec<CString>> {
    let names = fd::components(Path::new(guest.trim_start_matches('/')))?;
    if names.is_empty() {
        bail!("an image step cannot bind over its root");
    }
    Ok(names)
}

pub async fn run(spec: RootfsRun) -> Result<Vec<String>> {
    if unsafe { libc::geteuid() } != 0 {
        bail!("running steps inside an image rootfs requires root (or a microVM backend)");
    }
    crate::recursive_readonly(crate::mount_setattr_errno(), true)?;
    let run_dir = fresh_run_dir(&spec)?;
    // The kernel refuses an overlayfs upper dir on overlayfs (EINVAL), which is what a container's root is.
    if on_overlayfs(&run_dir.upper)? {
        bail!(
            "{} is on overlayfs, which can't hold the upper dir of an image step; mount a volume (ext4, xfs or tmpfs) at $LAYERPACK_HOME/work",
            spec.upper.display()
        );
    }
    let mut held: Vec<OwnedFd> = Vec::new();
    let mut lower_paths: Vec<PathBuf> = Vec::new();
    let mut lower = Vec::new();
    for p in spec.lower.iter().rev() {
        let p = std::path::absolute(p)?;
        // Images repeat layers, usually empty ones, and the kernel refuses the same directory twice (ELOOP).
        if !lower_paths.contains(&p) {
            held.push(fd::open_real_dir("image layer", &p)?);
            lower.push(fd::components(&p)?);
            lower_paths.push(p);
        }
    }
    let mut binds = Vec::new();
    for b in &spec.binds {
        let guest = guest_names(&b.guest).with_context(|| format!("bind target {}", b.guest))?;
        let host = std::path::absolute(&b.host)?;
        let source = fd::open_real_dir("bind source", &host)?;
        fd::dirs_at(&run_dir.upper, &guest, true)
            .with_context(|| format!("creating {} in {}", b.guest, spec.upper.display()))?;
        binds.push(PreparedBind {
            source: fd::components(&host)?,
            identity: fd::identity_of(&source)?,
            guest,
            readonly: b.readonly,
        });
        held.push(source);
    }
    let in_upper = |name: &std::ffi::CStr| {
        fd::make_dir_at(&run_dir.upper, name, false)
            .with_context(|| format!("creating {name:?} in {}", spec.upper.display()))
    };
    for d in [c"proc", c"dev", c"sys"] {
        in_upper(d)?;
    }
    let etc = in_upper(c"etc")?;
    {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::fs::File::from(in_upper(c"tmp")?);
        tmp.set_permissions(std::fs::Permissions::from_mode(0o1777))?;
    }
    let resolv = Path::new("/run/systemd/resolve/resolv.conf");
    let resolv_src = if spec.network {
        let src = if resolv.exists() {
            resolv.to_path_buf()
        } else {
            PathBuf::from("/etc/resolv.conf")
        };
        let created = unsafe {
            libc::openat(
                etc.as_raw_fd(),
                c"resolv.conf".as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o644,
            )
        };
        if created < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("creating etc/resolv.conf in {}", spec.upper.display()));
        }
        unsafe { libc::close(created) };
        Some(cpath(&src)?)
    } else {
        None
    };
    let [upper, work, merged] = run_dir.names.clone();
    let mut prepared = Prepared {
        dir: cpath(&run_dir.path)?,
        dir_identity: fd::identity_of(&run_dir.dir)?,
        upper: Entry {
            name: upper,
            identity: fd::identity_of(&run_dir.upper)?,
        },
        work: Entry {
            name: work,
            identity: fd::identity_of(&run_dir.work)?,
        },
        merged: Entry {
            name: merged,
            identity: fd::identity_of(&run_dir.merged)?,
        },
        options: vec![0; 128 + 32 * lower.len()],
        lower,
        sources: vec![-1; binds.len()],
        binds,
        sys: vec![c"sys".into()],
        resolv_src,
        resolv: vec![c"etc".into(), c"resolv.conf".into()],
        cwd: CString::new(spec.cwd.clone())?,
        network: spec.network,
        layerpack: unsafe { libc::getpid() },
        startup: crate::startup_strings(),
    };
    let mut c = Command::new(&spec.argv[0]);
    c.args(&spec.argv[1..]).env_clear().envs(&spec.env);
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    unsafe {
        c.pre_exec(move || enter(&mut prepared));
    }
    let mut child = crate::spawn_supervised(c).with_context(|| format!("starting {} in image rootfs", spec.argv[0]))?;
    drop(held);
    let group = crate::ProcessGroup::supervised(&child);
    let (status, tail) = crate::wait_with_output(&spec.step, &mut child, group).await?;
    remove_bind_targets(&run_dir.upper, &spec.binds);
    if !status.success() {
        return Err(crate::CommandFailed::new(&spec.argv, status, tail).into());
    }
    Ok(tail)
}

/// Removes the mount points `run` created in `upper` for the binds. The step may have replaced one
/// of their parents with a symlink to a host path (`upper/root -> /etc`): never follow one.
fn remove_bind_targets(upper: &OwnedFd, binds: &[Bind]) {
    for b in binds {
        let Ok(names) = guest_names(&b.guest) else { continue };
        let Some((last, parents)) = names.split_last() else {
            continue;
        };
        if let Ok(dir) = fd::dirs_at(upper, parents, false) {
            unsafe {
                libc::unlinkat(dir.as_raw_fd(), last.as_ptr(), libc::AT_REMOVEDIR);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn busybox_rootfs(name: &str) -> Option<(PathBuf, PathBuf)> {
        let busybox = Path::new("/usr/bin/busybox");
        if unsafe { libc::geteuid() } != 0 || !busybox.exists() {
            return None;
        }
        let tmp = PathBuf::from(format!("/tmp/layerpack-rootfs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let lower = tmp.join("lower");
        std::fs::create_dir_all(lower.join("bin")).unwrap();
        std::fs::copy(busybox, lower.join("bin/busybox")).unwrap();
        Some((tmp, lower))
    }

    fn step(dir: &Path, lower: &Path, script: &str, binds: Vec<Bind>) -> RootfsRun {
        RootfsRun {
            step: "test".into(),
            lower: vec![lower.to_path_buf()],
            upper: dir.join("upper"),
            work: dir.join("work"),
            merged: dir.join("merged"),
            binds,
            argv: vec!["/bin/busybox".into(), "sh".into(), "-c".into(), script.to_string()],
            env: [("PATH".to_string(), "/bin".to_string())].into_iter().collect(),
            cwd: "/".into(),
            network: false,
        }
    }

    fn bind(host: &Path, guest: &str, readonly: bool) -> Bind {
        Bind {
            host: host.to_path_buf(),
            guest: guest.into(),
            readonly,
        }
    }

    #[tokio::test]
    async fn rootfs_steps_are_isolated_and_keep_loopback() {
        let Some((tmp, lower)) = busybox_rootfs("isolated") else {
            return;
        };
        let checks = [
            "busybox test $$ -ne 1",
            "busybox test \"$(busybox cut -d' ' -f5-6 /proc/$$/stat)\" = '1 1'",
            "if busybox cat /proc/1/environ > /dev/null 2>&1; then exit 1; fi",
            "if busybox readlink /proc/1/fd/1; then exit 1; fi",
            "busybox test -z \"$(busybox tr -d '\\0' < /proc/1/cmdline)\"",
            "busybox kill -9 1; busybox kill -15 1; busybox sleep 0.2; echo still here",
            "busybox test ! -e /dev/tty",
            "busybox test \"$(busybox ls /proc/self/fd | busybox wc -l)\" -le 4",
            "busybox ip link show lo | busybox grep -q ',UP'",
            "busybox grep -q '^CapBnd:[[:space:]]*00000000000004fb$' /proc/self/status",
            "busybox test -c /dev/null && busybox test -z \"$(busybox find /dev -type b)\"",
            "if echo x > /proc/sys/kernel/hostname; then exit 1; fi",
            "if busybox mkdir /sys/fs/cgroup/layerpack-probe; then busybox rmdir /sys/fs/cgroup/layerpack-probe; exit 1; fi",
            "busybox grep -q '^Seccomp:[[:space:]]*2$' /proc/self/status",
            "if busybox unshare -U /bin/busybox true; then exit 1; fi",
            "if busybox unshare -m /bin/busybox true; then exit 1; fi",
            "busybox mkdir -p /mnt && if busybox mount -t tmpfs x /mnt; then exit 1; fi",
            "echo ok && busybox ls / > /dev/null",
        ];
        let leaked = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
        for (i, c) in checks.iter().enumerate() {
            let r = run(step(&tmp.join(i.to_string()), &lower, c, Vec::new())).await;
            assert!(r.is_ok(), "{c}: {r:?}");
        }
        unsafe {
            libc::close(leaked);
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn rootfs_steps_cannot_signal_their_waiter_and_their_death_is_reported() {
        let Some((tmp, lower)) = busybox_rootfs("signals") else {
            return;
        };
        for (i, (script, code)) in [
            ("busybox kill -9 0; busybox sleep 5", 137),
            ("busybox kill -9 $$", 137),
            ("exit 3", 3),
        ]
        .into_iter()
        .enumerate()
        {
            let err = run(step(&tmp.join(i.to_string()), &lower, script, Vec::new()))
                .await
                .unwrap_err();
            let failed = err.downcast_ref::<crate::CommandFailed>().unwrap();
            assert_eq!((failed.code, failed.signal), (Some(code), None), "{script}");
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn a_rootfs_step_that_left_its_session_dies_when_the_run_is_dropped() {
        let Some((tmp, lower)) = busybox_rootfs("escape") else {
            return;
        };
        let marker = format!("layerpack-rootfs-escape-{}", std::process::id());
        let running = |command_line: &str| {
            let ps = std::process::Command::new("pgrep")
                .args(["-f", command_line])
                .output()
                .unwrap();
            !String::from_utf8_lossy(&ps.stdout).trim().is_empty()
        };
        let detached = format!("^busybox sh -c busybox sleep 300; echo {marker}$");
        let script = format!("busybox setsid busybox sh -c 'busybox sleep 300; echo {marker}' & busybox sleep 300");
        let mut step = Box::pin(run(step(&tmp.join("run"), &lower, &script, Vec::new())));
        let mut started = false;
        for _ in 0..200 {
            if tokio::time::timeout(std::time::Duration::from_millis(50), &mut step)
                .await
                .is_ok()
            {
                panic!("the step ended early");
            }
            started = running(&detached);
            if started {
                break;
            }
        }
        assert!(started, "the step never started");
        drop(step);
        let mut gone = false;
        for _ in 0..200 {
            gone = !running(&marker);
            if gone {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(gone, "the step outlived its run");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn bind_sources_must_be_real_directories() {
        let Some((tmp, lower)) = busybox_rootfs("binds") else {
            return;
        };
        let (cache, tools, victim) = (tmp.join("cache"), tmp.join("tools"), tmp.join("victim"));
        for d in [&cache, &tools, &victim.join("sub")] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(tools.join("tool"), b"original").unwrap();
        std::fs::write(tmp.join("file"), b"original").unwrap();
        std::os::unix::fs::symlink(&victim, tmp.join("link")).unwrap();
        let script = "echo written > /mnt/cache/out; echo poisoned > /mnt/tools/tool; busybox cat /mnt/tools/tool";
        let binds = vec![bind(&cache, "/mnt/cache", false), bind(&tools, "/mnt/tools", true)];
        let tail = run(step(&tmp.join("ok"), &lower, script, binds)).await.unwrap();
        assert!(tail.iter().any(|line| line == "original"), "{tail:?}");
        assert_eq!(std::fs::read(cache.join("out")).unwrap(), b"written\n");
        assert_eq!(std::fs::read(tools.join("tool")).unwrap(), b"original");
        assert!(!tmp.join("ok/upper/mnt/cache").exists());
        for (i, (host, reason)) in [
            (tmp.join("link"), "link is a symbolic link"),
            (tmp.join("link/sub"), "link is a symbolic link"),
            (tmp.join("file"), "file is not a directory"),
            (tmp.join("cache/../victim"), "must not contain `..`"),
        ]
        .into_iter()
        .enumerate()
        {
            let escape = "echo poisoned > /mnt/x/out; echo poisoned > /mnt/x/sub/out";
            let spec = step(
                &tmp.join(format!("bad{i}")),
                &lower,
                escape,
                vec![bind(&host, "/mnt/x", false)],
            );
            let err = run(spec).await.unwrap_err();
            let message = format!("{err:#}");
            assert!(
                message.contains(&format!("bind source {}", host.display())) && message.contains(reason),
                "{message}"
            );
        }
        assert!(!victim.join("out").exists() && !victim.join("sub/out").exists());
        let above = run(step(
            &tmp.join("above"),
            &lower,
            "true",
            vec![bind(&cache, "/mnt/../../x", false)],
        ))
        .await;
        assert!(above.is_err());
        let linked_layer = run(step(&tmp.join("layer"), &tmp.join("link"), "true", Vec::new())).await;
        assert!(format!("{:#}", linked_layer.unwrap_err()).contains("is a symbolic link"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn the_directory_of_an_image_step_is_made_fresh_and_never_through_links() {
        let Some((tmp, lower)) = busybox_rootfs("fresh") else {
            return;
        };
        let victim = tmp.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        let untouched = || std::fs::read_dir(&victim).unwrap().next().is_none();
        let planted = tmp.join("planted");
        std::fs::create_dir_all(&planted).unwrap();
        std::os::unix::fs::symlink(&victim, planted.join("upper")).unwrap();
        let mut spec = step(&planted, &lower, "true", vec![bind(&lower, "/mnt/x", true)]);
        spec.network = true;
        let err = run(spec).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("must not exist before its image step runs"),
            "{err:#}"
        );
        assert!(untouched());
        std::os::unix::fs::symlink(&victim, tmp.join("linked")).unwrap();
        assert!(
            run(step(&tmp.join("linked"), &lower, "true", Vec::new()))
                .await
                .is_err()
        );
        assert!(untouched());
        let mut apart = step(&tmp.join("apart"), &lower, "true", Vec::new());
        apart.work = victim.join("work");
        let err = run(apart).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("must share a directory of their own"),
            "{err:#}"
        );
        assert!(untouched() && !tmp.join("apart").exists());
        let mut network = step(
            &tmp.join("network"),
            &lower,
            "busybox test -d /tmp -a -e /etc/resolv.conf",
            Vec::new(),
        );
        network.network = true;
        assert!(run(network).await.is_ok());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn bind_cleanup_does_not_follow_symlinks_left_by_the_step() {
        let tmp = std::env::temp_dir().join(format!("layerpack-rootfs-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let upper = tmp.join("upper");
        let victim = tmp.join("victim");
        std::fs::create_dir_all(victim.join(".cache")).unwrap();
        std::fs::create_dir_all(victim.join("hosts")).unwrap();
        std::fs::create_dir_all(upper.join("app")).unwrap();
        std::os::unix::fs::symlink(&victim, upper.join("root")).unwrap();
        std::os::unix::fs::symlink(&victim, upper.join("etc")).unwrap();
        let binds = [
            bind(&tmp, "/root/.cache", false),
            bind(&tmp, "/etc/hosts", false),
            bind(&tmp, "/app", false),
        ];
        remove_bind_targets(&OwnedFd::from(std::fs::File::open(&upper).unwrap()), &binds);
        assert!(victim.join(".cache").is_dir());
        assert!(victim.join("hosts").is_dir());
        assert!(!upper.join("app").exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
