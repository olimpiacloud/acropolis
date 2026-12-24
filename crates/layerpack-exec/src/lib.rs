mod fd;
pub mod rootfs;
mod seccomp;
use anyhow::{Context, Result, bail};
use futures::future::BoxFuture;
use std::collections::{BTreeMap, VecDeque};
use std::ffi::{CStr, CString, OsStr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::io::BufReader;
use tokio::process::Command;

#[derive(Clone, Debug)]
pub struct Cmd {
    pub step: String,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub network: bool,
    /// Directories a hardened step may write. Everything else is read-only for the step (besides
    /// its own /tmp and /var/tmp): the builder's binaries and /etc included.
    pub writable: Vec<PathBuf>,
    pub readonly: Vec<PathBuf>,
    pub tmp: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub struct Output {
    pub tail: Vec<String>,
}

#[derive(Debug)]
pub struct CommandFailed {
    pub command: String,
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub status: String,
    pub tail: Vec<String>,
}

impl std::fmt::Display for CommandFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "`{}` failed with {}\n{}",
            self.command,
            self.status,
            self.tail.join("\n")
        )
    }
}

impl std::error::Error for CommandFailed {}

impl CommandFailed {
    pub fn new(argv: &[String], status: std::process::ExitStatus, tail: Vec<String>) -> Self {
        use std::os::unix::process::ExitStatusExt;
        CommandFailed {
            command: argv.join(" "),
            code: status.code(),
            signal: status.signal(),
            status: status.to_string(),
            tail,
        }
    }

    pub fn killed(&self) -> bool {
        self.signal == Some(libc::SIGKILL) || self.code == Some(137)
    }
}

const MAX_LINE: usize = 64 * 1024;
const MAX_STEP_LOG: u64 = 32 * 1024 * 1024;

pub async fn collect_output<R: tokio::io::AsyncRead + Unpin>(
    step: &str,
    reader: R,
    tail: Arc<Mutex<VecDeque<String>>>,
) {
    use tokio::io::AsyncReadExt;
    let mut reader = BufReader::with_capacity(64 * 1024, reader);
    let mut line: Vec<u8> = Vec::with_capacity(256);
    let mut chunk = vec![0u8; 64 * 1024];
    let mut logged: u64 = 0;
    let mut truncated = false;
    let emit = |bytes: &[u8], logged: &mut u64, truncated: &mut bool| {
        let text = String::from_utf8_lossy(bytes).into_owned();
        *logged += text.len() as u64 + 1;
        if *logged <= MAX_STEP_LOG {
            layerpack_events::log(step, text.clone());
        } else if !*truncated {
            *truncated = true;
            layerpack_events::log(
                step,
                format!("[layerpack] log truncated after {} MB", MAX_STEP_LOG >> 20),
            );
        }
        let mut t = tail.lock().unwrap_or_else(|e| e.into_inner());
        t.push_back(text);
        if t.len() > 40 {
            t.pop_front();
        }
    };
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        for &b in &chunk[..n] {
            if b == b'\n' {
                emit(&line, &mut logged, &mut truncated);
                line.clear();
            } else {
                line.push(b);
                if line.len() >= MAX_LINE {
                    emit(&line, &mut logged, &mut truncated);
                    line.clear();
                }
            }
        }
    }
    if !line.is_empty() {
        emit(&line, &mut logged, &mut truncated);
    }
}

pub async fn wait_with_output(
    step: &str,
    child: &mut tokio::process::Child,
    group: ProcessGroup,
) -> Result<(std::process::ExitStatus, Vec<String>)> {
    let tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let mut tasks = Vec::new();
    if let Some(out) = child.stdout.take() {
        let (t, s) = (tail.clone(), step.to_string());
        tasks.push(tokio::spawn(async move { collect_output(&s, out, t).await }));
    }
    if let Some(err) = child.stderr.take() {
        let (t, s) = (tail.clone(), step.to_string());
        tasks.push(tokio::spawn(async move { collect_output(&s, err, t).await }));
    }
    let status = child.wait().await?;
    drop(group);
    for t in tasks {
        let abort = t.abort_handle();
        if tokio::time::timeout(std::time::Duration::from_secs(2), t)
            .await
            .is_err()
        {
            abort.abort();
        }
    }
    let tail: Vec<String> = tail.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect();
    Ok((status, tail))
}

pub trait Executor: Send + Sync {
    fn name(&self) -> &'static str;
    fn hermetic(&self) -> bool;
    fn run(&self, cmd: Cmd) -> BoxFuture<'_, Result<Output>>;
    fn warnings(&self) -> Vec<String> {
        Vec::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Isolation {
    None,
    NetNamespace,
}

pub struct HostExecutor {
    pub isolation: Isolation,
    pub readonly: Vec<std::path::PathBuf>,
}

impl HostExecutor {
    pub fn detect() -> Self {
        if probe_netns() {
            HostExecutor {
                isolation: Isolation::NetNamespace,
                readonly: Vec::new(),
            }
        } else {
            HostExecutor {
                isolation: Isolation::None,
                readonly: Vec::new(),
            }
        }
    }

    pub fn with_readonly(mut self, paths: Vec<std::path::PathBuf>) -> Self {
        self.readonly = paths;
        self
    }
}

/// CHOWN, DAC_OVERRIDE, FOWNER, FSETID, KILL, SETGID, SETUID, NET_BIND_SERVICE: what package
/// managers and build scripts use as root. Every other capability is removed from all sets,
/// including ones the kernel adds later.
const KEEP_CAPS: &[u32] = &[0, 1, 3, 4, 5, 6, 7, 10];

pub(crate) fn check(rc: libc::c_int) -> std::io::Result<()> {
    if rc != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) unsafe fn drop_caps() -> std::io::Result<()> {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let keep = KEEP_CAPS.iter().fold(0u64, |m, &c| m | (1 << c));
    unsafe {
        for c in 0..64u32 {
            if keep & (1 << c) == 0 && libc::prctl(libc::PR_CAPBSET_DROP, c as libc::c_ulong, 0, 0, 0) != 0 {
                let e = std::io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::EINVAL) {
                    break;
                }
                return Err(e);
            }
        }
        libc::prctl(
            libc::PR_CAP_AMBIENT,
            libc::PR_CAP_AMBIENT_CLEAR_ALL as libc::c_ulong,
            0,
            0,
            0,
        );
        let mut hdr = Header {
            version: 0x2008_0522,
            pid: 0,
        };
        let mut data = [Data {
            effective: 0,
            permitted: 0,
            inheritable: 0,
        }; 2];
        if libc::syscall(libc::SYS_capget, &mut hdr as *mut Header, data.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        for (d, mask) in data.iter_mut().zip([keep as u32, (keep >> 32) as u32]) {
            d.effective &= mask;
            d.permitted &= mask;
            d.inheritable &= mask;
        }
        if libc::syscall(libc::SYS_capset, &mut hdr as *mut Header, data.as_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))
    }
}

#[repr(C)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

const MOUNT_ATTR_RDONLY: u64 = 1;

/// Bind-mounts `src` on `target` read-only, submounts included: a plain read-only remount only
/// covers the top mount, which left e.g. /sys/fs/cgroup writable under a read-only /sys.
pub(crate) unsafe fn bind_readonly(src: &CStr, target: &CStr) -> std::io::Result<()> {
    unsafe {
        bind(src, target)?;
        set_readonly(target, true)
    }
}

pub(crate) unsafe fn bind(src: &CStr, target: &CStr) -> std::io::Result<()> {
    unsafe {
        check(libc::mount(
            src.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            libc::MS_BIND | libc::MS_REC,
            std::ptr::null(),
        ))
    }
}

/// Sets or clears the read-only flag of the mount at `target` and all its submounts.
/// Kernels before 5.12 have no `mount_setattr`: the call fails there, and `recursive_readonly`
/// refuses to start a step before it gets this far.
pub(crate) unsafe fn set_readonly(target: &CStr, readonly: bool) -> std::io::Result<()> {
    unsafe {
        let attr = MountAttr {
            attr_set: if readonly { MOUNT_ATTR_RDONLY } else { 0 },
            attr_clr: if readonly { 0 } else { MOUNT_ATTR_RDONLY },
            propagation: 0,
            userns_fd: 0,
        };
        check(libc::syscall(
            libc::SYS_mount_setattr,
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::AT_RECURSIVE as libc::c_uint,
            &attr as *const MountAttr,
            std::mem::size_of::<MountAttr>(),
        ) as libc::c_int)
    }
}

pub(crate) fn mount_setattr_errno() -> Option<i32> {
    static ERRNO: OnceLock<Option<i32>> = OnceLock::new();
    *ERRNO.get_or_init(|| {
        unsafe {
            libc::syscall(
                libc::SYS_mount_setattr,
                -1,
                c"".as_ptr(),
                0 as libc::c_uint,
                std::ptr::null::<MountAttr>(),
                0usize,
            )
        };
        std::io::Error::last_os_error().raw_os_error()
    })
}

pub(crate) fn recursive_readonly(probed: Option<i32>, in_image: bool) -> Result<()> {
    if probed == Some(libc::ENOSYS) {
        let needs = "this kernel has no mount_setattr (Linux 5.12 or newer), which build steps need for a read-only view of the machine";
        if in_image {
            bail!("{needs}; this step runs inside an image, which has no mode without it");
        }
        bail!("{needs}; pass --hermetic=off to build without isolation");
    }
    Ok(())
}

/// Docker's read-only /proc paths: root can write sysctls without any capability, and
/// kernel.core_pattern or kernel.modprobe run a helper as host root.
const PROC_READONLY: &[&CStr] = &[
    c"/proc/sys",
    c"/proc/sysrq-trigger",
    c"/proc/irq",
    c"/proc/bus",
    c"/proc/fs",
];
const DEV_NODES: &[(&CStr, u32, u32)] = &[
    (c"/dev/null", 1, 3),
    (c"/dev/zero", 1, 5),
    (c"/dev/full", 1, 7),
    (c"/dev/random", 1, 8),
    (c"/dev/urandom", 1, 9),
];
const DEV_LINKS: &[(&CStr, &CStr)] = &[
    (c"/proc/self/fd", c"/dev/fd"),
    (c"/proc/self/fd/0", c"/dev/stdin"),
    (c"/proc/self/fd/1", c"/dev/stdout"),
    (c"/proc/self/fd/2", c"/dev/stderr"),
    (c"pts/ptmx", c"/dev/ptmx"),
];

/// Mounts, on the current root, a /proc of the step's PID namespace and a /dev with only the
/// standard character devices (the host /dev of a privileged container has its disks).
pub(crate) unsafe fn mount_proc_and_dev() -> std::io::Result<()> {
    unsafe {
        check(libc::mount(
            c"proc".as_ptr(),
            c"/proc".as_ptr(),
            c"proc".as_ptr(),
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            std::ptr::null(),
        ))?;
        for p in PROC_READONLY {
            match bind_readonly(p, p) {
                Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {}
                r => r?,
            }
        }
        check(libc::mount(
            c"tmpfs".as_ptr(),
            c"/dev".as_ptr(),
            c"tmpfs".as_ptr(),
            libc::MS_NOSUID | libc::MS_NOEXEC,
            c"mode=755,size=65536k".as_ptr() as *const libc::c_void,
        ))?;
        for &(path, major, minor) in DEV_NODES {
            check(libc::mknod(
                path.as_ptr(),
                libc::S_IFCHR | 0o666,
                libc::makedev(major, minor),
            ))?;
            check(libc::chmod(path.as_ptr(), 0o666))?;
        }
        for &(target, link) in DEV_LINKS {
            libc::symlink(target.as_ptr(), link.as_ptr());
        }
        if libc::mkdir(c"/dev/shm".as_ptr(), 0o1777) == 0 {
            let _ = libc::mount(
                c"tmpfs".as_ptr(),
                c"/dev/shm".as_ptr(),
                c"tmpfs".as_ptr(),
                libc::MS_NOSUID | libc::MS_NODEV,
                c"mode=1777".as_ptr() as *const libc::c_void,
            );
        }
    }
    Ok(())
}

unsafe fn close_fds(first: u32, last: u32) {
    unsafe {
        if first <= last && libc::syscall(libc::SYS_close_range, first, last, 0u32) != 0 {
            for fd in first..=last.min(4095) {
                libc::close(fd as RawFd);
            }
        }
    }
}

pub(crate) unsafe fn cloexec_inherited_fds() {
    unsafe {
        if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) != 0 {
            for fd in 3..4096 {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
    }
}

pub(crate) unsafe fn die_with_layerpack(layerpack: libc::pid_t) -> std::io::Result<()> {
    unsafe {
        check(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL))?;
        if libc::getppid() != layerpack {
            libc::_exit(1);
        }
    }
    Ok(())
}

unsafe fn exit_like(status: libc::c_int) -> ! {
    unsafe {
        if libc::WIFEXITED(status) {
            libc::_exit(libc::WEXITSTATUS(status));
        }
        libc::_exit(128 + libc::WTERMSIG(status))
    }
}

/// After `unshare(CLONE_NEWPID)` the caller is still outside the new namespace: fork its PID 1.
/// The calling copy only waits and exits with the child's status, so this returns in the child.
pub(crate) unsafe fn fork_into_pid_namespace() -> std::io::Result<()> {
    unsafe {
        let mut alive: [RawFd; 2] = [-1; 2];
        check(libc::pipe2(alive.as_mut_ptr(), libc::O_CLOEXEC))?;
        let pid = libc::fork();
        if pid < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if pid > 0 {
            close_fds(3, alive[1] as u32 - 1);
            close_fds(alive[1] as u32 + 1, u32::MAX);
            let mut status: libc::c_int = 0;
            while libc::waitpid(pid, &mut status, 0) < 0 {
                if *libc::__errno_location() != libc::EINTR {
                    libc::_exit(70);
                }
            }
            exit_like(status);
        }
        libc::close(alive[1]);
        for signal in 1..=64 {
            let previous = libc::signal(signal, libc::SIG_DFL);
            if previous == libc::SIG_IGN {
                libc::signal(signal, libc::SIG_IGN);
            }
        }
        check(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL))?;
        let mut waiter = libc::pollfd {
            fd: alive[0],
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            match libc::poll(&mut waiter, 1, 0) {
                0 => break,
                n if n < 0 && *libc::__errno_location() == libc::EINTR => {}
                _ => libc::_exit(1),
            }
        }
        libc::close(alive[0]);
        if libc::setsid() < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(crate) type Startup = [(usize, usize); 2];

pub(crate) fn startup_strings() -> Startup {
    static AT: OnceLock<Startup> = OnceLock::new();
    *AT.get_or_init(|| {
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
        let fields: Vec<usize> = stat
            .rsplit_once(')')
            .map(|(_, rest)| {
                rest.split_whitespace()
                    .skip(45)
                    .take(4)
                    .filter_map(|f| f.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
        match fields[..] {
            [args, args_end, env, env_end] if args < args_end && env < env_end => {
                [(args, args_end - args), (env, env_end - env)]
            }
            _ => [(0, 0); 2],
        }
    })
}

pub(crate) unsafe fn fork_step(startup: Startup) -> std::io::Result<()> {
    unsafe {
        check(libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0))?;
        for (at, len) in startup {
            if len > 0 {
                std::ptr::write_bytes(at as *mut u8, 0, len);
            }
        }
        let pid = libc::fork();
        if pid < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if pid == 0 {
            return Ok(());
        }
        close_fds(3, u32::MAX);
        loop {
            let mut status: libc::c_int = 0;
            let reaped = libc::waitpid(-1, &mut status, 0);
            if reaped == pid {
                exit_like(status);
            }
            if reaped < 0 && *libc::__errno_location() != libc::EINTR {
                libc::_exit(70);
            }
        }
    }
}

pub(crate) const OFFLINE_RESOLV: &str = "nameserver 192.0.2.1\noptions timeout:1 attempts:1\n";

pub(crate) fn offline_resolv_conf() -> Option<CString> {
    let path = std::env::temp_dir().join(format!("layerpack-offline-resolv-{}.conf", unsafe { libc::geteuid() }));
    if std::fs::read_to_string(&path).ok().as_deref() != Some(OFFLINE_RESOLV) {
        use std::io::Write;
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        std::fs::File::create_new(&tmp)
            .ok()?
            .write_all(OFFLINE_RESOLV.as_bytes())
            .ok()?;
        std::fs::rename(&tmp, &path).ok()?;
    }
    CString::new(path.as_os_str().as_encoded_bytes()).ok()
}

/// Docker credential directories of this process, hidden from hardened steps: they run as root
/// and could otherwise read the passwords layerpack pushes with.
fn credential_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = [
        std::env::var_os("DOCKER_CONFIG").map(PathBuf::from),
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".docker")),
    ]
    .into_iter()
    .flatten()
    .chain([PathBuf::from("/root/.docker")])
    .filter_map(|d| std::path::absolute(d).ok())
    .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

const HOST_RUN: [&str; 2] = ["/run", "/var/run"];

fn default_masks(allow_host_run: Option<&OsStr>) -> Vec<PathBuf> {
    let mut masked = credential_dirs();
    let allowed = allow_host_run
        .and_then(OsStr::to_str)
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if !allowed {
        masked.extend(HOST_RUN.map(PathBuf::from));
    }
    masked
}

fn operator_masks(list: Option<&OsStr>) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in list.map(OsStr::as_bytes).unwrap_or_default().split(|b| *b == b':') {
        if entry.is_empty() {
            continue;
        }
        let path = PathBuf::from(OsStr::from_bytes(entry));
        if !path.is_absolute() {
            bail!("LAYERPACK_MASK_PATHS: {} is not an absolute path", path.display());
        }
        paths.push(path);
    }
    Ok(paths)
}

fn missing_masks(list: Option<&OsStr>) -> Vec<String> {
    let mut missing: Vec<PathBuf> = operator_masks(list)
        .unwrap_or_default()
        .into_iter()
        .filter(|path| std::fs::canonicalize(path).is_err())
        .collect();
    missing.sort();
    missing.dedup();
    missing
        .iter()
        .map(|path| {
            format!(
                "LAYERPACK_MASK_PATHS: {} does not exist, so build steps are not kept from it",
                path.display()
            )
        })
        .collect()
}

fn private_tmp(dir: &Path) -> Result<(PathBuf, fd::Identity)> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    match std::fs::create_dir(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(e).with_context(|| format!("creating {}", dir.display()));
        }
        _ => {}
    }
    let open = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
        .with_context(|| format!("the steps' /tmp {} must be a real directory", dir.display()))?;
    open.set_permissions(std::fs::Permissions::from_mode(0o1777))?;
    let meta = open.metadata()?;
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        bail!("the steps' /tmp {} must be a directory of the build", dir.display());
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    Ok((std::fs::canonicalize(parent)?.join(name), (meta.dev(), meta.ino())))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Tmp,
    TmpFs,
    Mask,
    Readonly,
    Writable,
}

struct Wanted {
    kind: Kind,
    dir: bool,
    source: Option<PathBuf>,
    identity: Option<fd::Identity>,
}

impl Wanted {
    fn new(kind: Kind, dir: bool) -> Self {
        Wanted {
            kind,
            dir,
            source: None,
            identity: None,
        }
    }
}

#[derive(Debug)]
struct Mount {
    kind: Kind,
    dir: bool,
    parent: Option<usize>,
    target: Vec<CString>,
    source: Vec<CString>,
    identity: Option<fd::Identity>,
}

#[derive(Debug)]
struct Mounts {
    mounts: Vec<Mount>,
    sources: Vec<RawFd>,
    tops: Vec<RawFd>,
    root: RawFd,
}

impl Mounts {
    fn plan(
        readonly: &[PathBuf],
        writable: &[PathBuf],
        masked: &[PathBuf],
        tmp: Option<&Path>,
        cwd: &Path,
    ) -> Result<(Mounts, CString)> {
        let root = Path::new("/");
        let mut wanted: BTreeMap<PathBuf, Wanted> = BTreeMap::new();
        for w in writable {
            std::fs::create_dir_all(w).with_context(|| format!("creating {}", w.display()))?;
            let real = std::fs::canonicalize(w).with_context(|| format!("resolving {}", w.display()))?;
            wanted.insert(real, Wanted::new(Kind::Writable, true));
        }
        let cwd = std::fs::canonicalize(cwd).with_context(|| format!("working directory {}", cwd.display()))?;
        let private = match tmp {
            Some(dir) => {
                let (real, identity) = private_tmp(dir)?;
                wanted.insert(real.clone(), Wanted::new(Kind::Writable, true));
                Some((real, identity))
            }
            None => None,
        };
        for r in readonly {
            if let Ok(real) = std::fs::canonicalize(r) {
                let dir = real.is_dir();
                wanted.insert(real, Wanted::new(Kind::Readonly, dir));
            }
        }
        wanted.remove(root);
        for t in ["/tmp", "/var/tmp"] {
            let Ok(real) = std::fs::canonicalize(t) else { continue };
            if !real.is_dir() || real == root {
                continue;
            }
            let tmp = match &private {
                Some((source, identity)) => Wanted {
                    kind: Kind::Tmp,
                    dir: true,
                    source: Some(source.clone()),
                    identity: Some(*identity),
                },
                None => Wanted::new(Kind::TmpFs, true),
            };
            wanted.insert(real, tmp);
        }
        for m in masked {
            let Ok(real) = std::fs::canonicalize(m) else { continue };
            match wanted.get(&real).map(|w| w.kind) {
                Some(Kind::Tmp | Kind::TmpFs | Kind::Mask) => continue,
                Some(_) => bail!(
                    "{} cannot be hidden from build steps: it is one of the directories they are given",
                    real.display()
                ),
                None => {}
            }
            if real == root || real == cwd {
                bail!(
                    "{} cannot be hidden from build steps: it is where they run",
                    real.display()
                );
            }
            let dir = real.is_dir();
            wanted.insert(real, Wanted::new(Kind::Mask, dir));
        }
        let over = |path: &Path| {
            wanted
                .iter()
                .rev()
                .find(|(p, _)| path.starts_with(p))
                .filter(|(p, _)| p.as_path() != path)
                .map(|(p, w)| (p.clone(), w.kind))
        };
        if let Some((hidden, Kind::Tmp | Kind::TmpFs | Kind::Mask)) = over(&cwd) {
            bail!(
                "the working directory {} is inside {}, which build steps do not see",
                cwd.display(),
                hidden.display()
            );
        }
        if let Ok(resolv) = std::fs::canonicalize("/etc/resolv.conf")
            && HOST_RUN
                .iter()
                .filter_map(|run| std::fs::canonicalize(run).ok())
                .any(|run| resolv.starts_with(run))
            && matches!(over(&resolv), Some((_, Kind::Mask)))
            && resolv.is_file()
        {
            wanted.insert(resolv, Wanted::new(Kind::Readonly, false));
        }
        let given: Vec<PathBuf> = wanted
            .iter()
            .filter(|(_, w)| matches!(w.kind, Kind::Readonly | Kind::Writable))
            .map(|(p, _)| p.clone())
            .collect();
        let mut placed: Vec<PathBuf> = Vec::new();
        let mut mounts: Vec<Mount> = Vec::new();
        for (path, w) in wanted {
            let parent = placed.iter().rposition(|p| path.starts_with(p));
            let above = parent.map(|i| mounts[i].kind);
            if w.kind == Kind::Mask {
                match (above, parent) {
                    (Some(Kind::Mask), _) => continue,
                    (Some(Kind::Tmp | Kind::TmpFs), _) if !given.iter().any(|g| g.starts_with(&path)) => continue,
                    (Some(Kind::Writable), Some(i)) => bail!(
                        "{} cannot be hidden from build steps: it is inside {}, which they write",
                        path.display(),
                        placed[i].display()
                    ),
                    _ => {}
                }
            }
            let below = match parent {
                Some(i) => path.strip_prefix(&placed[i])?,
                None => &path,
            };
            let source = match w.kind {
                Kind::TmpFs | Kind::Mask => Vec::new(),
                _ => fd::components(w.source.as_deref().unwrap_or(&path))?,
            };
            mounts.push(Mount {
                kind: w.kind,
                dir: w.dir,
                parent,
                target: fd::components(below)?,
                source,
                identity: w.identity,
            });
            placed.push(path);
        }
        let cwd = CString::new(cwd.into_os_string().into_encoded_bytes())?;
        Ok((
            Mounts {
                sources: vec![-1; mounts.len()],
                tops: vec![-1; mounts.len()],
                mounts,
                root: -1,
            },
            cwd,
        ))
    }

    unsafe fn open_sources(&mut self) -> std::io::Result<()> {
        unsafe {
            self.root = fd::open_root()?;
            for (m, source) in self.mounts.iter().zip(self.sources.iter_mut()) {
                if !m.source.is_empty() {
                    *source = fd::open_path(&m.source, m.dir, m.identity)?;
                }
            }
        }
        Ok(())
    }

    unsafe fn apply(&mut self) -> std::io::Result<()> {
        const HIDDEN: libc::c_ulong = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
        unsafe {
            for i in 0..self.mounts.len() {
                let m = &self.mounts[i];
                let start = m.parent.map_or(self.root, |p| self.tops[p]);
                let create = m
                    .parent
                    .is_some_and(|p| matches!(self.mounts[p].kind, Kind::Tmp | Kind::TmpFs | Kind::Mask));
                self.tops[i] = match m.kind {
                    Kind::TmpFs => {
                        fd::tmpfs_onto(start, &m.target, create, libc::MS_NOSUID | libc::MS_NODEV, c"mode=1777")?
                    }
                    Kind::Mask if m.dir => fd::tmpfs_onto(start, &m.target, create, HIDDEN, c"size=4k,mode=700")?,
                    Kind::Mask => {
                        let null = libc::open(c"/dev/null".as_ptr(), libc::O_PATH | libc::O_CLOEXEC);
                        if null < 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        fd::bind_onto(null, start, &m.target, false, create, Some(true))?
                    }
                    Kind::Readonly => fd::bind_onto(self.sources[i], start, &m.target, m.dir, create, Some(true))?,
                    Kind::Writable | Kind::Tmp => {
                        fd::bind_onto(self.sources[i], start, &m.target, m.dir, create, Some(false))?
                    }
                };
            }
            for (m, top) in self.mounts.iter().zip(&self.tops) {
                if m.kind == Kind::Mask && m.dir {
                    check(libc::mount(
                        std::ptr::null(),
                        fd::ProcFd::new(*top).path().as_ptr(),
                        std::ptr::null(),
                        libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY | HIDDEN,
                        std::ptr::null(),
                    ))?;
                }
            }
        }
        Ok(())
    }
}

/// Steps of a root layerpack: own mount and PID namespaces (the step cannot see layerpack or
/// read its environment, which holds the registry credentials), read-only store, toolchains,
/// /sys and sysctls, hidden `masked` directories, a /dev without host devices and only the
/// capabilities in `KEEP_CAPS`, under the `seccomp` filter. The whole tree is read-only except
/// the `writable` directories. /tmp and /var/tmp are the build's own directory (or an empty
/// tmpfs), never the host's.
fn enter_hardened(
    mounts: &mut Mounts,
    network: bool,
    resolv: Option<&CStr>,
    cwd: &CStr,
    layerpack: libc::pid_t,
    startup: Startup,
) -> std::io::Result<()> {
    unsafe {
        die_with_layerpack(layerpack)?;
        let mut flags = libc::CLONE_NEWNS | libc::CLONE_NEWPID;
        if !network {
            flags |= libc::CLONE_NEWNET;
        }
        check(libc::unshare(flags))?;
        fork_into_pid_namespace()?;
        check(libc::mount(
            std::ptr::null(),
            c"/".as_ptr(),
            std::ptr::null(),
            libc::MS_REC | libc::MS_PRIVATE,
            std::ptr::null(),
        ))?;
        set_readonly(c"/", true)?;
        if !network && let Some(r) = resolv {
            let _ = bind_readonly(r, c"/etc/resolv.conf");
        }
        mounts.open_sources()?;
        bind_readonly(c"/sys", c"/sys")?;
        mount_proc_and_dev()?;
        mounts.apply()?;
        // The working directory was entered before these mounts and still points at the mount
        // underneath: enter it again so relative paths see the writable binds.
        check(libc::chdir(cwd.as_ptr()))?;
        if !network {
            bring_up_lo();
        }
        fork_step(startup)?;
        drop_caps()?;
        cloexec_inherited_fds();
        seccomp::install()
    }
}

fn probe_netns() -> bool {
    let mut cmd = std::process::Command::new("/bin/true");
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(enter_netns);
    }
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    matches!(cmd.status(), Ok(s) if s.success())
}

fn write_file(path: &[u8], data: &[u8]) -> bool {
    unsafe {
        let fd = libc::open(path.as_ptr() as *const libc::c_char, libc::O_WRONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return false;
        }
        let n = libc::write(fd, data.as_ptr() as *const libc::c_void, data.len());
        libc::close(fd);
        n == data.len() as isize
    }
}

/// Needs CAP_NET_ADMIN: call before `drop_caps`.
pub(crate) fn bring_up_lo() {
    unsafe {
        let s = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if s < 0 {
            return;
        }
        let mut req: libc::ifreq = std::mem::zeroed();
        let name = b"lo\0";
        for (i, b) in name.iter().enumerate() {
            req.ifr_name[i] = *b as libc::c_char;
        }
        if libc::ioctl(s, libc::SIOCGIFFLAGS, &mut req) == 0 {
            req.ifr_ifru.ifru_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
            libc::ioctl(s, libc::SIOCSIFFLAGS, &mut req);
        }
        libc::close(s);
    }
}

fn enter_netns() -> std::io::Result<()> {
    unsafe {
        if libc::unshare(libc::CLONE_NEWNET) == 0 {
            bring_up_lo();
            return Ok(());
        }
        let uid = libc::getuid();
        let gid = libc::getgid();
        if libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut buf = [0u8; 64];
        write_file(b"/proc/self/setgroups\0", b"deny");
        let n = fmt_map(&mut buf, uid);
        if !write_file(b"/proc/self/uid_map\0", &buf[..n]) {
            return Err(std::io::Error::other("uid_map"));
        }
        let n = fmt_map(&mut buf, gid);
        if !write_file(b"/proc/self/gid_map\0", &buf[..n]) {
            return Err(std::io::Error::other("gid_map"));
        }
        bring_up_lo();
        Ok(())
    }
}

fn fmt_map(buf: &mut [u8; 64], id: u32) -> usize {
    let mut digits = [0u8; 10];
    let mut n = 0;
    let mut v = id;
    loop {
        digits[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    let mut pos = 0;
    for _ in 0..2 {
        for i in (0..n).rev() {
            buf[pos] = digits[i];
            pos += 1;
        }
        buf[pos] = b' ';
        pos += 1;
    }
    buf[pos] = b'1';
    buf[pos + 1] = b'\n';
    pos + 2
}

pub struct ProcessGroup {
    pgid: Option<i32>,
    handle: Option<OwnedFd>,
    supervised: bool,
}

impl ProcessGroup {
    pub fn of(child: &tokio::process::Child) -> Self {
        Self::new(child, false)
    }

    pub(crate) fn supervised(child: &tokio::process::Child) -> Self {
        Self::new(child, true)
    }

    fn new(child: &tokio::process::Child, supervised: bool) -> Self {
        let pgid = child.id().map(|p| p as i32).filter(|p| *p > 1);
        let handle = pgid.and_then(|pid| {
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
            (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
        });
        ProcessGroup {
            pgid,
            handle,
            supervised,
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        let Some(pgid) = self.pgid else { return };
        let reaped = self.handle.as_ref().is_some_and(|handle| unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                handle.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            ) != 0
        });
        if !(reaped && self.supervised) {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
}

type Job = Box<dyn FnOnce() + Send>;

fn spawn_thread() -> std::io::Result<&'static std::sync::mpsc::Sender<Job>> {
    static JOBS: OnceLock<std::sync::mpsc::Sender<Job>> = OnceLock::new();
    if let Some(jobs) = JOBS.get() {
        return Ok(jobs);
    }
    static STARTING: Mutex<()> = Mutex::new(());
    let _starting = STARTING.lock().unwrap_or_else(|e| e.into_inner());
    if JOBS.get().is_none() {
        let (jobs, queue) = std::sync::mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("layerpack-steps".into())
            .spawn(move || {
                for job in queue {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                }
            })?;
        let _ = JOBS.set(jobs);
    }
    JOBS.get()
        .ok_or_else(|| std::io::Error::other("no thread to start steps from"))
}

pub(crate) fn spawn_supervised(mut command: Command) -> std::io::Result<tokio::process::Child> {
    let gone = || std::io::Error::other("the thread that starts steps is gone");
    let runtime = tokio::runtime::Handle::try_current().map_err(std::io::Error::other)?;
    let (done, spawned) = std::sync::mpsc::sync_channel(1);
    let job: Job = Box::new(move || {
        let _runtime = runtime.enter();
        let _ = done.send(command.spawn());
    });
    spawn_thread()?.send(job).map_err(|_| gone())?;
    spawned.recv().map_err(|_| gone())?
}

impl Executor for HostExecutor {
    fn name(&self) -> &'static str {
        match self.isolation {
            Isolation::None => "host",
            Isolation::NetNamespace => "host+netns",
        }
    }

    fn hermetic(&self) -> bool {
        self.isolation == Isolation::NetNamespace
    }

    fn run(&self, cmd: Cmd) -> BoxFuture<'_, Result<Output>> {
        Box::pin(async move {
            let mut masked = default_masks(std::env::var_os("LAYERPACK_ALLOW_HOST_RUN").as_deref());
            masked.extend(operator_masks(std::env::var_os("LAYERPACK_MASK_PATHS").as_deref())?);
            self.run_masked(cmd, masked).await
        })
    }

    fn warnings(&self) -> Vec<String> {
        if !self.hardens() {
            return Vec::new();
        }
        missing_masks(std::env::var_os("LAYERPACK_MASK_PATHS").as_deref())
    }
}

impl HostExecutor {
    fn hardens(&self) -> bool {
        self.isolation == Isolation::NetNamespace && unsafe { libc::geteuid() } == 0
    }

    async fn run_masked(&self, cmd: Cmd, masked: Vec<PathBuf>) -> Result<Output> {
        if cmd.argv.is_empty() {
            bail!("empty command");
        }
        let mut c = Command::new(&cmd.argv[0]);
        c.args(&cmd.argv[1..]).current_dir(&cmd.cwd).env_clear().envs(&cmd.env);
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        c.kill_on_drop(true);
        c.process_group(0);
        let hardened = self.hardens();
        if hardened {
            recursive_readonly(mount_setattr_errno(), false)?;
            let readonly: Vec<PathBuf> = self.readonly.iter().chain(&cmd.readonly).cloned().collect();
            let (mut mounts, cwd) = Mounts::plan(&readonly, &cmd.writable, &masked, cmd.tmp.as_deref(), &cmd.cwd)
                .with_context(|| format!("preparing the sandbox of step {}", cmd.step))?;
            let network = cmd.network;
            let resolv = if network { None } else { offline_resolv_conf() };
            let layerpack = unsafe { libc::getpid() };
            let startup = startup_strings();
            unsafe {
                c.pre_exec(move || enter_hardened(&mut mounts, network, resolv.as_deref(), &cwd, layerpack, startup));
            }
        } else if !cmd.network {
            if self.isolation != Isolation::NetNamespace {
                bail!(
                    "step {} must run without network but this host cannot create a network namespace; pass --hermetic=off to allow it",
                    cmd.step
                );
            }
            unsafe {
                c.pre_exec(|| {
                    enter_netns()?;
                    cloexec_inherited_fds();
                    Ok(())
                });
            }
        } else {
            unsafe {
                c.pre_exec(|| {
                    cloexec_inherited_fds();
                    Ok(())
                });
            }
        }
        let spawned = if hardened { spawn_supervised(c) } else { c.spawn() };
        let mut child = spawned.map_err(|e| anyhow::anyhow!("spawning {}: {e}", cmd.argv[0]))?;
        let group = if hardened {
            ProcessGroup::supervised(&child)
        } else {
            ProcessGroup::of(&child)
        };
        let (status, tail) = wait_with_output(&cmd.step, &mut child, group).await?;
        if !status.success() {
            return Err(CommandFailed::new(&cmd.argv, status, tail).into());
        }
        Ok(Output { tail })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn map_format() {
        let mut b = [0u8; 64];
        let n = fmt_map(&mut b, 1000);
        assert_eq!(&b[..n], b"1000 1000 1\n");
    }

    fn sh(script: &str, dir: &std::path::Path) -> Cmd {
        Cmd {
            step: "test".into(),
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            cwd: dir.to_path_buf(),
            env: [("PATH".to_string(), "/usr/bin:/bin".to_string())]
                .into_iter()
                .collect(),
            network: false,
            writable: Vec::new(),
            readonly: Vec::new(),
            tmp: None,
        }
    }

    fn can_harden() -> bool {
        let root = unsafe { libc::geteuid() } == 0;
        root && probe_netns()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = PathBuf::from(format!("/tmp/layerpack-exec-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn visible(name: &str) -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let dir = exe
            .parent()
            .unwrap()
            .join(format!("layerpack-exec-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const PROBE: [&str; 3] = ["--exact", "tests::probe", "--nocapture"];

    fn probe_step(what: &str, marker: &str) -> Cmd {
        let mut cmd = sh("", &std::env::temp_dir());
        cmd.argv = vec![std::env::current_exe().unwrap().to_string_lossy().into_owned()];
        cmd.argv.extend(PROBE.map(String::from));
        cmd.env.insert("LAYERPACK_EXEC_PROBE".into(), what.into());
        cmd.env.insert("LAYERPACK_EXEC_MARKER".into(), marker.into());
        cmd
    }

    fn probe_executor() -> HostExecutor {
        let exe = std::env::current_exe().unwrap();
        HostExecutor::detect().with_readonly(vec![exe.parent().unwrap().to_path_buf()])
    }

    fn probe_process(what: &str, marker: &str) -> std::process::Command {
        let mut c = std::process::Command::new(std::env::current_exe().unwrap());
        c.args(PROBE)
            .env("LAYERPACK_EXEC_PROBE", what)
            .env("LAYERPACK_EXEC_MARKER", marker)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        c
    }

    fn blocked(errno: i32, call: impl FnOnce() -> i64) -> bool {
        call() == -1 && std::io::Error::last_os_error().raw_os_error() == Some(errno)
    }

    #[test]
    fn probe() {
        let Ok(what) = std::env::var("LAYERPACK_EXEC_PROBE") else {
            return;
        };
        let marker = std::env::var("LAYERPACK_EXEC_MARKER").unwrap_or_default();
        let run = |e: HostExecutor, cmd: Cmd| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(e.run(cmd))
        };
        match what.as_str() {
            "escape" => {
                use std::os::unix::process::CommandExt;
                unsafe {
                    libc::setsid();
                    libc::prctl(libc::PR_SET_PDEATHSIG, 0);
                }
                let e = std::process::Command::new("/bin/sh")
                    .args(["-c", &format!("sleep 300; echo {marker}")])
                    .exec();
                panic!("{e}");
            }
            "syscalls" => {
                let mut byte = 0u8;
                let mut size: libc::winsize = unsafe { std::mem::zeroed() };
                let checks = unsafe {
                    [
                        blocked(libc::EPERM, || {
                            libc::syscall(libc::SYS_io_uring_setup, 0, std::ptr::null::<u8>())
                        }),
                        blocked(libc::EPERM, || {
                            libc::syscall(libc::SYS_io_uring_enter, -1, 0, 0, 0, std::ptr::null::<u8>(), 0)
                        }),
                        blocked(libc::EPERM, || {
                            libc::syscall(libc::SYS_io_uring_register, -1, 0, std::ptr::null::<u8>(), 0)
                        }),
                        blocked(libc::EPERM, || libc::ioctl(0, libc::TIOCSTI, &mut byte) as i64),
                        blocked(libc::EPERM, || libc::ioctl(0, libc::TIOCLINUX, &mut byte) as i64),
                        blocked(libc::ENOTTY, || libc::ioctl(0, libc::TIOCGWINSZ, &mut size) as i64),
                        blocked(libc::EAFNOSUPPORT, || {
                            libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM, 0) as i64
                        }),
                        libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) >= 0,
                    ]
                };
                println!("{checks:?}");
                std::process::exit(if checks.iter().all(|ok| *ok) { 0 } else { 1 });
            }
            "build" => {
                let _ = run(
                    HostExecutor::detect(),
                    sh(&format!("sleep 300; echo {marker}"), &std::env::temp_dir()),
                );
            }
            "connect" => {
                let reached = std::os::unix::net::UnixStream::connect(&marker).is_ok();
                std::process::exit(if reached { 0 } else { 1 });
            }
            "masks" => {
                let top = PathBuf::from(marker);
                let e = HostExecutor::detect().with_readonly(vec![top.clone()]);
                let read = run(e, sh(&format!("cat {}/secret/token", top.display()), &top));
                std::process::exit(if read.is_ok() { 1 } else { 0 });
            }
            _ => {}
        }
    }

    fn running(marker: &str) -> bool {
        let ps = std::process::Command::new("pgrep")
            .args(["-f", marker])
            .output()
            .unwrap();
        !String::from_utf8_lossy(&ps.stdout).trim().is_empty()
    }

    async fn becomes(marker: &str, wanted: bool) -> bool {
        for _ in 0..200 {
            if running(marker) == wanted {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    #[tokio::test]
    async fn readonly_paths_cannot_be_written_or_remounted() {
        if !can_harden() {
            return;
        }
        let tmp = std::env::temp_dir().join(format!("layerpack-exec-ro-{}", std::process::id()));
        let store = tmp.join("store");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("blob"), b"original").unwrap();
        let e = HostExecutor::detect().with_readonly(vec![store.clone()]);
        let attempts = [
            format!("echo poisoned > {}/blob", store.display()),
            format!(
                "mount -o remount,rw {} && echo poisoned > {}/blob",
                store.display(),
                store.display()
            ),
            format!("umount {} && echo poisoned > {}/blob", store.display(), store.display()),
        ];
        let run = |script: &str| {
            let mut c = sh(script, &tmp);
            c.writable = vec![tmp.clone()];
            e.run(c)
        };
        for a in &attempts {
            assert!(run(a).await.is_err(), "{a} should fail");
        }
        assert_eq!(std::fs::read(store.join("blob")).unwrap(), b"original");
        assert!(run("echo ok > out").await.is_ok());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn hardened_steps_cannot_reach_layerpack_or_the_host_kernel() {
        if !can_harden() {
            return;
        }
        let tmp = std::env::temp_dir();
        let e = HostExecutor::detect();
        let checks = [
            "test $$ -ne 1".to_string(),
            "test \"$(cut -d' ' -f5-6 /proc/$$/stat)\" = '1 1'".to_string(),
            "if cat /proc/1/environ > /dev/null 2>&1; then exit 1; fi".to_string(),
            "if readlink /proc/1/fd/1; then exit 1; fi".to_string(),
            "if readlink /proc/1/cwd; then exit 1; fi".to_string(),
            "test -z \"$(tr -d '\\0' < /proc/1/cmdline)\"".to_string(),
            "kill -9 1; kill -15 1; sleep 0.2; echo still here".to_string(),
            "test ! -e /dev/tty".to_string(),
            format!("test ! -e /proc/{}/environ", std::process::id()),
            "grep -q '^CapBnd:[[:space:]]*00000000000004fb$' /proc/self/status".to_string(),
            "grep -q '^CapEff:[[:space:]]*00000000000004fb$' /proc/self/status".to_string(),
            "test -c /dev/null && echo ok > /dev/null && test -z \"$(find /dev -type b)\"".to_string(),
            "if cat /proc/sys/kernel/hostname > /proc/sys/kernel/hostname; then exit 1; fi".to_string(),
            "if mkdir /sys/fs/cgroup/layerpack-probe; then rmdir /sys/fs/cgroup/layerpack-probe; exit 1; fi"
                .to_string(),
            "grep -q '^Seccomp:[[:space:]]*2$' /proc/self/status".to_string(),
            "if unshare -U true; then exit 1; fi".to_string(),
            "if unshare -r true; then exit 1; fi".to_string(),
            "if unshare -m true; then exit 1; fi".to_string(),
            "if mount -t tmpfs x /mnt; then exit 1; fi".to_string(),
            "echo ok; ls / > /dev/null".to_string(),
        ];
        for c in &checks {
            let r = e.run(sh(c, &tmp)).await;
            assert!(r.is_ok(), "{c}: {r:?}");
        }
    }

    #[tokio::test]
    async fn credential_dirs_are_hidden_from_hardened_steps() {
        if !can_harden() {
            return;
        }
        let home = scratch("creds");
        let creds = home.join("docker");
        std::fs::create_dir_all(&creds).unwrap();
        std::fs::write(creds.join("config.json"), b"{\"auths\":{}}").unwrap();
        let e = HostExecutor::detect().with_readonly(vec![home.clone()]);
        let read = format!("cat {}/config.json", creds.display());
        assert!(e.run_masked(sh(&read, &home), Vec::new()).await.is_ok());
        assert!(e.run_masked(sh(&read, &home), vec![creds.clone()]).await.is_err());
        let write = format!("touch {}/x", creds.display());
        assert!(e.run_masked(sh(&write, &home), vec![creds.clone()]).await.is_err());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_operator_mask_list_is_absolute_paths_between_colons() {
        assert!(operator_masks(None).unwrap().is_empty());
        assert_eq!(
            operator_masks(Some(OsStr::new("/run/secrets::/root:/home/"))).unwrap(),
            ["/run/secrets", "/root", "/home/"].map(PathBuf::from)
        );
        let relative = operator_masks(Some(OsStr::new("/root:secrets"))).unwrap_err();
        assert!(relative.to_string().contains("secrets is not an absolute path"));
    }

    #[tokio::test]
    async fn masked_paths_are_hidden_but_what_a_step_is_given_stays() {
        if !can_harden() {
            return;
        }
        let top = scratch("masks");
        let (secrets, store, work) = (top.join("secrets"), top.join("secrets/store"), top.join("work"));
        for d in [&store, &top.join("open"), &work.join("inner")] {
            std::fs::create_dir_all(d).unwrap();
        }
        for f in ["secrets/token", "secrets/store/blob", "open/readme", "token"] {
            std::fs::write(top.join(f), b"content").unwrap();
        }
        let e = HostExecutor::detect().with_readonly(vec![top.clone(), store.clone()]);
        let run = |script: String, masked: &[&PathBuf]| {
            let mut c = sh(&script, &top);
            c.writable = vec![work.clone()];
            e.run_masked(c, masked.iter().map(|p| (*p).clone()).collect())
        };
        let t = top.display();
        let token = top.join("token");
        let masks = [&secrets, &token];
        assert!(
            run(format!("cat {t}/secrets/token && test -s {t}/token"), &[])
                .await
                .is_ok()
        );
        for visible in [
            format!("cat {t}/open/readme"),
            format!("cat {t}/secrets/store/blob"),
            format!("test \"$(ls -A {t}/secrets)\" = store"),
            format!("echo x > {t}/token; test -e {t}/token && test ! -s {t}/token"),
            format!("touch {t}/work/out"),
        ] {
            let r = run(visible.clone(), &masks).await;
            assert!(r.is_ok(), "{visible}: {r:?}");
        }
        for hidden in [
            format!("cat {t}/secrets/token"),
            format!("touch {t}/secrets/new"),
            format!("touch {t}/secrets/store/new"),
        ] {
            assert!(run(hidden.clone(), &masks).await.is_err(), "{hidden} should fail");
        }
        assert_eq!(std::fs::read(&token).unwrap(), b"content");
        for conflict in [&top, &store, &work, &work.join("inner")] {
            let err = run("true".into(), &[conflict]).await.unwrap_err();
            assert!(
                format!("{err:#}").contains("cannot be hidden from build steps"),
                "{err:#}"
            );
        }
        let _ = std::fs::remove_dir_all(&top);
    }

    #[test]
    fn layerpack_mask_paths_comes_from_the_process_environment() {
        if !can_harden() {
            return;
        }
        let top = scratch("mask-env");
        std::fs::create_dir_all(top.join("secret")).unwrap();
        std::fs::write(top.join("secret/token"), b"content").unwrap();
        let hidden = |list: Option<String>| {
            let mut c = probe_process("masks", &top.to_string_lossy());
            c.env_remove("LAYERPACK_MASK_PATHS");
            if let Some(list) = list {
                c.env("LAYERPACK_MASK_PATHS", list);
            }
            c.status().unwrap().code()
        };
        assert_eq!(hidden(None), Some(1));
        assert_eq!(hidden(Some(format!("/nonexistent:{}/secret", top.display()))), Some(0));
        let _ = std::fs::remove_dir_all(&top);
    }

    #[tokio::test]
    async fn steps_share_the_tmp_of_their_build_and_never_see_the_host_one() {
        if !can_harden() {
            return;
        }
        let pid = std::process::id();
        let home = scratch("tmp");
        let (store, work) = (home.join("store"), home.join("work/build"));
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("blob"), b"original").unwrap();
        let secrets = ["/tmp", "/var/tmp"].map(|d| PathBuf::from(format!("{d}/layerpack-exec-secret-{pid}")));
        for s in &secrets {
            std::fs::write(s, b"token").unwrap();
        }
        let e = HostExecutor::detect().with_readonly(vec![home.clone()]);
        let run = |script: String, tmp: &Option<PathBuf>| {
            let mut c = sh(&script, &work);
            c.writable = vec![work.clone()];
            c.tmp = tmp.clone();
            e.run_masked(c, Vec::new())
        };
        let own = Some(work.join("step-tmp"));
        for tmp in [&own, &None] {
            for check in [
                format!("test \"$(ls -A /tmp)\" = layerpack-exec-tmp-{pid}"),
                format!(
                    "test ! -e {} && test ! -e {}",
                    secrets[0].display(),
                    secrets[1].display()
                ),
                "test \"$(stat -c %a /tmp)\" = 1777".to_string(),
                format!("cat {}/blob", store.display()),
                format!("if touch {}/new; then exit 1; fi", store.display()),
                format!(
                    "touch out && mktemp > /dev/null && echo one > /tmp/one-{pid} && echo two > /var/tmp/two-{pid}"
                ),
            ] {
                let r = run(check.clone(), tmp).await;
                assert!(r.is_ok(), "{check} with {tmp:?}: {r:?}");
            }
            for leaked in ["/tmp/one", "/tmp/two", "/var/tmp/one", "/var/tmp/two"] {
                assert!(
                    !Path::new(&format!("{leaked}-{pid}")).exists(),
                    "{leaked} reached the host"
                );
            }
        }
        assert!(work.join("out").exists());
        assert_eq!(
            std::fs::read(work.join(format!("step-tmp/one-{pid}"))).unwrap(),
            b"one\n"
        );
        assert_eq!(
            std::fs::read(work.join(format!("step-tmp/two-{pid}"))).unwrap(),
            b"two\n"
        );
        assert!(
            run(format!("test -e /tmp/one-{pid} && test -e /var/tmp/two-{pid}"), &own)
                .await
                .is_ok()
        );
        assert!(run(format!("test ! -e /tmp/one-{pid}"), &None).await.is_ok());
        let moved = format!("mv {w}/step-tmp {w}/gone || rmdir {w}/step-tmp", w = work.display());
        assert!(run(moved, &own).await.is_err());
        for s in &secrets {
            let _ = std::fs::remove_file(s);
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn the_tmp_of_a_build_must_be_a_real_directory() {
        if !can_harden() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let home = scratch("tmp-link");
        let (work, victim) = (home.join("work"), home.join("victim"));
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&victim, work.join("step-tmp")).unwrap();
        let mut c = sh("echo x > /tmp/planted", &work);
        c.writable = vec![work.clone()];
        c.tmp = Some(work.join("step-tmp"));
        let err = HostExecutor::detect().run_masked(c, Vec::new()).await.unwrap_err();
        assert!(format!("{err:#}").contains("must be a real directory"), "{err:#}");
        assert!(std::fs::read_dir(&victim).unwrap().next().is_none());
        assert_eq!(std::fs::metadata(&victim).unwrap().permissions().mode() & 0o7777, 0o700);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn a_step_cannot_signal_its_waiter_and_its_death_is_reported() {
        if !can_harden() {
            return;
        }
        let tmp = std::env::temp_dir();
        let e = HostExecutor::detect();
        for (script, code) in [
            ("kill -9 0; sleep 5", 137),
            ("kill -9 $$", 137),
            ("kill -15 $$", 143),
            ("exit 3", 3),
        ] {
            let err = e.run(sh(script, &tmp)).await.unwrap_err();
            let failed = err.downcast_ref::<CommandFailed>().unwrap();
            assert_eq!((failed.code, failed.signal), (Some(code), None), "{script}");
            assert_eq!(failed.killed(), code == 137, "{script}");
        }
    }

    #[tokio::test]
    async fn a_step_that_left_its_session_dies_when_the_run_is_dropped() {
        if !can_harden() {
            return;
        }
        let marker = format!("layerpack-escape-{}", std::process::id());
        let e = probe_executor();
        let mut run = e.run(probe_step("escape", &marker));
        tokio::select! {
            r = &mut run => panic!("the step ended early: {r:?}"),
            started = becomes(&marker, true) => assert!(started, "the step never started"),
        }
        drop(run);
        assert!(becomes(&marker, false).await, "the step outlived its run");
    }

    #[test]
    fn steps_die_when_layerpack_is_killed() {
        if !can_harden() {
            return;
        }
        let marker = format!("layerpack-crash-{}", std::process::id());
        let mut layerpack = probe_process("build", &marker).spawn().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(rt.block_on(becomes(&marker, true)), "the step never started");
        unsafe {
            libc::kill(layerpack.id() as i32, libc::SIGKILL);
        }
        layerpack.wait().unwrap();
        assert!(rt.block_on(becomes(&marker, false)), "the step outlived layerpack");
    }

    #[test]
    fn a_step_outlives_the_thread_that_started_it() {
        if !can_harden() {
            return;
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let e: &'static HostExecutor = Box::leak(Box::new(HostExecutor::detect()));
        let handle = rt.handle().clone();
        let started = std::thread::spawn(move || {
            let mut run = e.run(sh("sleep 1; echo ok", &std::env::temp_dir()));
            handle.block_on(async {
                let _ = tokio::time::timeout(Duration::from_millis(300), &mut run).await;
            });
            run
        });
        let run = started.join().unwrap();
        assert_eq!(rt.block_on(run).unwrap().tail, vec!["ok".to_string()]);
    }

    #[tokio::test]
    async fn steps_do_not_inherit_open_files() {
        let leaked = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
        assert!(leaked > 2);
        let closed = format!("test ! -e /proc/self/fd/{leaked}");
        let tmp = std::env::temp_dir();
        let mut executors = vec![HostExecutor {
            isolation: Isolation::None,
            readonly: Vec::new(),
        }];
        if can_harden() {
            executors.push(HostExecutor::detect());
        }
        for e in &executors {
            let mut c = sh(&closed, &tmp);
            c.network = true;
            let r = e.run(c).await;
            assert!(r.is_ok(), "{}: {r:?}", e.name());
        }
        unsafe {
            libc::close(leaked);
        }
    }

    #[tokio::test]
    async fn the_kernel_refuses_io_uring_terminal_injection_and_vsock_to_steps() {
        if !can_harden() {
            return;
        }
        let r = probe_executor().run(probe_step("syscalls", "")).await;
        assert!(r.is_ok(), "{r:?}");
    }

    #[test]
    fn mounts_are_planned_parents_first_and_conflicts_are_refused() {
        let top = scratch("plan");
        let dirs = ["home/store", "home/work/build", "home/secret", "app/src"].map(|d| top.join(d));
        for d in &dirs {
            std::fs::create_dir_all(d).unwrap();
        }
        let [store, work, secret, src] = dirs;
        let home = top.join("home");
        let app = top.join("app");
        let (plan, cwd) = Mounts::plan(
            &[home.clone(), app.clone(), top.join("missing")],
            std::slice::from_ref(&work),
            std::slice::from_ref(&secret),
            None,
            &src,
        )
        .unwrap();
        assert_eq!(cwd.to_bytes(), src.as_os_str().as_bytes());
        let kinds: Vec<(Kind, Option<usize>, usize)> =
            plan.mounts.iter().map(|m| (m.kind, m.parent, m.target.len())).collect();
        assert_eq!(
            kinds[..5],
            [
                (Kind::TmpFs, None, 1),
                (Kind::Readonly, Some(0), 2),
                (Kind::Readonly, Some(0), 2),
                (Kind::Mask, Some(2), 1),
                (Kind::Writable, Some(2), 2),
            ]
        );
        let twice = Mounts::plan(
            &[store.clone(), app.clone()],
            std::slice::from_ref(&store),
            &[],
            None,
            &src,
        )
        .unwrap();
        assert_eq!(twice.0.mounts.iter().filter(|m| m.kind == Kind::Readonly).count(), 2);
        assert!(twice.0.mounts.iter().all(|m| m.kind != Kind::Writable));
        let nested = Mounts::plan(
            &[home.clone(), app.clone()],
            &[],
            &[home.clone().join("work"), work.clone()],
            None,
            &src,
        )
        .unwrap();
        assert_eq!(nested.0.mounts.iter().filter(|m| m.kind == Kind::Mask).count(), 1);
        let hidden = Mounts::plan(&[], &[], &[PathBuf::from("/tmp"), top.clone()], None, Path::new("/")).unwrap();
        assert!(hidden.0.mounts.iter().all(|m| m.kind == Kind::TmpFs));
        let kept = Mounts::plan(
            std::slice::from_ref(&store),
            std::slice::from_ref(&work),
            std::slice::from_ref(&home),
            Some(&work.join("step-tmp")),
            &work,
        )
        .unwrap();
        let kinds: Vec<(Kind, usize)> = kept.0.mounts.iter().map(|m| (m.kind, m.target.len())).collect();
        assert_eq!(
            kinds[..5],
            [
                (Kind::Tmp, 1),
                (Kind::Mask, 2),
                (Kind::Readonly, 1),
                (Kind::Writable, 2),
                (Kind::Writable, 1)
            ]
        );
        assert!(Mounts::plan(&[], &[], std::slice::from_ref(&src), None, &src).is_err());
        assert!(Mounts::plan(std::slice::from_ref(&app), &[], &[PathBuf::from("/")], None, &src).is_err());
        let _ = std::fs::remove_dir_all(&top);
    }

    #[test]
    fn a_working_directory_under_something_hidden_is_refused() {
        let top = visible("cwd");
        let (tree, masked) = (top.join("tree"), top.join("masked"));
        let in_tmp = scratch("cwd-hidden").join("inner");
        for d in [&tree, &masked.join("inner"), &masked.join("given/inner"), &in_tmp] {
            std::fs::create_dir_all(d).unwrap();
        }
        let plan = |cwd: &Path, tmp: Option<&Path>| {
            Mounts::plan(
                &[masked.join("given")],
                std::slice::from_ref(&tree),
                std::slice::from_ref(&masked),
                tmp,
                cwd,
            )
        };
        let own_tmp = tree.join("step-tmp");
        for (hidden, over) in [(&in_tmp, "/tmp"), (&masked.join("inner"), "masked")] {
            for tmp in [None, Some(own_tmp.as_path())] {
                let link = tree.join("pkg");
                let _ = std::fs::remove_file(&link);
                std::os::unix::fs::symlink(hidden, &link).unwrap();
                for cwd in [hidden, &link] {
                    let err = format!("{:#}", plan(cwd, tmp).unwrap_err());
                    assert!(err.contains("which build steps do not see"), "{err}");
                    assert!(err.contains(over), "{err}");
                }
            }
        }
        for given in [&tree, &masked.join("given/inner"), &PathBuf::from("/tmp"), &top] {
            let (mounts, _) = plan(given, None).unwrap();
            assert!(
                mounts
                    .mounts
                    .iter()
                    .all(|m| m.target.last().unwrap().as_bytes() != b"inner")
            );
        }
        let _ = std::fs::remove_dir_all(&top);
        let _ = std::fs::remove_dir_all(in_tmp.parent().unwrap());
    }

    #[tokio::test]
    async fn a_step_that_swaps_its_directory_for_a_link_does_not_get_the_target_bound_back() {
        if !can_harden() {
            return;
        }
        let pid = std::process::id();
        let top = visible("swap");
        let (tree, masked, other) = (top.join("tree"), top.join("masked"), top.join("cache/apps/other/home"));
        let var_tmp = PathBuf::from(format!("/var/tmp/layerpack-exec-swap-{pid}"));
        for d in [&tree, &masked.join("inner"), &other, &var_tmp] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("secret"), b"token").unwrap();
        }
        let e = HostExecutor::detect();
        let masks = vec![masked.clone(), top.join("cache/apps")];
        for target in [&var_tmp, &masked.join("inner"), &other] {
            let pkg = tree.join("pkg");
            let _ = std::fs::remove_dir_all(tree.join("pkg.real"));
            let _ = std::fs::remove_file(&pkg);
            std::fs::create_dir(&pkg).unwrap();
            let run = |script: String| {
                let mut c = sh(&script, &pkg);
                c.writable = vec![tree.clone()];
                c.tmp = Some(top.join("step-tmp"));
                e.run_masked(c, masks.clone())
            };
            let swap = format!("cd .. && mv pkg pkg.real && ln -s {} pkg", target.display());
            let swapped = run(swap).await;
            assert!(swapped.is_ok(), "{swapped:?}");
            let err = run("ls; cat secret".into()).await.unwrap_err();
            assert!(err.downcast_ref::<CommandFailed>().is_none(), "the step ran: {err:#}");
            assert!(
                format!("{err:#}").contains("which build steps do not see"),
                "{}: {err:#}",
                target.display()
            );
        }
        let _ = std::fs::remove_dir_all(&top);
        let _ = std::fs::remove_dir_all(&var_tmp);
    }

    #[test]
    fn run_directories_are_hidden_unless_the_operator_allows_them() {
        let with = |v: Option<&str>| default_masks(v.map(OsStr::new));
        for hidden in [None, Some(""), Some("0"), Some("no")] {
            let masks = with(hidden);
            assert!(masks.contains(&PathBuf::from("/run")), "{hidden:?}");
            assert!(masks.contains(&PathBuf::from("/var/run")), "{hidden:?}");
        }
        for allowed in ["1", "true", "TRUE"] {
            assert!(with(Some(allowed)).iter().all(|m| !m.ends_with("run")), "{allowed}");
        }
        assert!(with(Some("1")).contains(&PathBuf::from("/root/.docker")));
    }

    #[tokio::test]
    async fn a_mask_path_that_does_not_exist_is_reported_and_does_not_fail_the_step() {
        let tmp = scratch("missing-mask");
        std::fs::create_dir_all(tmp.join("there")).unwrap();
        std::os::unix::fs::symlink(tmp.join("nowhere"), tmp.join("dangling")).unwrap();
        let (there, gone, dangling) = (tmp.join("there"), tmp.join("gone"), tmp.join("dangling"));
        let list = std::ffi::OsString::from(format!(
            "{}:{}::{}:{}",
            there.display(),
            gone.display(),
            dangling.display(),
            gone.display()
        ));
        let warnings = missing_masks(Some(&list));
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains(&*dangling.to_string_lossy()) && warnings[0].contains("does not exist"));
        assert!(warnings[1].contains(&*gone.to_string_lossy()));
        assert!(missing_masks(None).is_empty());
        assert!(missing_masks(Some(OsStr::new("relative/path"))).is_empty());
        if can_harden() {
            let e = HostExecutor::detect().with_readonly(vec![tmp.clone()]);
            let run = e.run_masked(sh("true", &tmp), vec![there, gone, dangling]).await;
            assert!(run.is_ok(), "{run:?}");
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn a_socket_under_run_cannot_be_reached_from_a_step() {
        if !can_harden() {
            return;
        }
        let dir = PathBuf::from(format!("/run/layerpack-exec-sock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("daemon.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let e = probe_executor();
        let connect = || {
            let mut c = probe_step("connect", &socket.to_string_lossy());
            c.network = true;
            c
        };
        let open = e.run_masked(connect(), Vec::new()).await;
        assert!(open.is_ok(), "without the mask the socket answers: {open:?}");
        assert!(e.run_masked(connect(), default_masks(None)).await.is_err());
        assert!(e.run(connect()).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn name_resolution_survives_a_hidden_run() {
        if !can_harden() {
            return;
        }
        let Ok(real) = std::fs::canonicalize("/etc/resolv.conf") else {
            return;
        };
        let host = std::fs::read_to_string(&real).unwrap();
        let e = HostExecutor::detect();
        let run = |script: &str, network: bool| {
            let mut c = sh(script, &std::env::temp_dir());
            c.network = network;
            e.run_masked(c, default_masks(None))
        };
        let seen = run("cat /etc/resolv.conf", true).await.unwrap().tail.join("\n");
        assert_eq!(seen.trim_end(), host.trim_end());
        let offline = run("cat /etc/resolv.conf", false).await.unwrap().tail.join("\n");
        assert_eq!(offline.trim_end(), OFFLINE_RESOLV.trim_end());
        if real.starts_with("/run") {
            let hidden = format!(
                "test \"$(ls -A /run)\" = {} && if touch {}; then exit 1; fi",
                real.strip_prefix("/run")
                    .unwrap()
                    .components()
                    .next()
                    .unwrap()
                    .as_os_str()
                    .to_string_lossy(),
                real.display()
            );
            for network in [true, false] {
                let r = run(&hidden, network).await;
                assert!(r.is_ok(), "{hidden}: {r:?}");
            }
        }
    }

    #[test]
    fn without_mount_setattr_steps_do_not_start() {
        let err = recursive_readonly(Some(libc::ENOSYS), false).unwrap_err().to_string();
        assert!(err.contains("mount_setattr") && err.contains("--hermetic=off"), "{err}");
        let in_image = recursive_readonly(Some(libc::ENOSYS), true).unwrap_err().to_string();
        assert!(
            in_image.contains("has no mount_setattr (Linux 5.12 or newer)") && !in_image.contains("--hermetic"),
            "{in_image}"
        );
        assert!(recursive_readonly(Some(libc::EINVAL), false).is_ok());
        assert_ne!(mount_setattr_errno(), Some(libc::ENOSYS));
        assert!(recursive_readonly(mount_setattr_errno(), false).is_ok());
        assert!(recursive_readonly(mount_setattr_errno(), true).is_ok());
    }

    #[tokio::test]
    async fn a_step_without_writable_directories_still_gets_a_read_only_machine() {
        if !can_harden() {
            return;
        }
        let top = visible("strict");
        let e = HostExecutor::detect();
        let written = e.run_masked(sh("touch here", &top), Vec::new()).await;
        assert!(written.is_err(), "{written:?}");
        assert!(!top.join("here").exists());
        assert!(e.run_masked(sh("touch /tmp/here", &top), Vec::new()).await.is_ok());
        let _ = std::fs::remove_dir_all(&top);
    }

    /// The isolation tests return early on a machine that cannot isolate: in CI that would be a green run that checked
    /// nothing.
    #[test]
    fn ci_can_run_the_isolation_tests() {
        if std::env::var_os("CI").is_some() {
            assert_eq!(unsafe { libc::geteuid() }, 0, "the tests must run as root");
            assert!(probe_netns(), "this machine cannot create a network namespace");
        }
    }

    #[tokio::test]
    async fn a_step_without_network_cannot_reach_the_host() {
        if !can_harden() {
            return;
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let connect = format!(
            "exec bash -c 'exec 3<>/dev/tcp/127.0.0.1/{}'",
            listener.local_addr().unwrap().port()
        );
        let work = std::env::temp_dir().join(format!("layerpack-exec-net-{}", std::process::id()));
        std::fs::create_dir_all(&work).unwrap();
        let e = HostExecutor::detect();
        let run = |network: bool| {
            let mut c = sh(&connect, &work);
            c.writable = vec![work.clone()];
            c.network = network;
            e.run_masked(c, Vec::new())
        };
        assert!(run(true).await.is_ok());
        assert!(run(false).await.is_err());
        let _ = std::fs::remove_dir_all(&work);
    }

    #[tokio::test]
    async fn steps_only_write_their_own_directories() {
        if !can_harden() {
            return;
        }
        let home = std::env::temp_dir().join(format!("layerpack-exec-home-{}", std::process::id()));
        let own = home.join("work/this-build");
        let other = home.join("cache/apps/other-app");
        std::fs::create_dir_all(&other).unwrap();
        let e = HostExecutor::detect().with_readonly(vec![home.clone()]);
        let run = |script: String| {
            let mut c = sh(&script, &own);
            c.writable = vec![own.clone()];
            e.run_masked(c, Vec::new())
        };
        assert!(run(format!("touch {}/out", own.display())).await.is_ok());
        assert!(run("mkdir -p build && touch build/Makefile".into()).await.is_ok());
        assert!(
            run("touch /tmp/layerpack-exec-scratch && rm /tmp/layerpack-exec-scratch".into())
                .await
                .is_ok()
        );
        assert!(run(format!("touch {}/poison", other.display())).await.is_err());
        assert!(run("touch /usr/layerpack-exec-probe".into()).await.is_err());
        assert!(
            run("echo nameserver 192.0.2.1 > /etc/resolv.conf".into())
                .await
                .is_err()
        );
        assert!(!other.join("poison").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn a_shared_home_shows_a_step_only_what_it_is_given() {
        if !can_harden() {
            return;
        }
        for home in [scratch("shared-home"), visible("shared-home")] {
            let (work, own) = (home.join("work/this-build"), home.join("cache/apps/own"));
            for dir in [
                "toolchains/node",
                "store/blobs",
                "layer-cache",
                "rootfs/layer",
                "cache/images/x",
            ] {
                std::fs::create_dir_all(home.join(dir)).unwrap();
            }
            for dir in [
                &work.join("out"),
                &own.join("home"),
                &home.join("work/other"),
                &home.join("cache/apps/other"),
            ] {
                std::fs::create_dir_all(dir).unwrap();
            }
            for file in [
                "toolchains/node/tool",
                "store/blobs/secret",
                "layer-cache/secret",
                "rootfs/layer/secret",
                "cache/images/x/secret",
                "work/other/secret",
                "cache/apps/other/secret",
                "cache/apps/own/nm.key",
                "work/this-build/plan",
            ] {
                std::fs::write(home.join(file), b"content").unwrap();
            }
            let e = HostExecutor::detect().with_readonly(vec![home.join("toolchains")]);
            let run = |script: String| {
                let mut c = sh(&script, &work.join("out"));
                c.writable = vec![work.join("out"), own.join("home")];
                c.readonly = vec![work.clone()];
                c.tmp = Some(work.join("step-tmp"));
                e.run_masked(c, vec![home.clone()])
            };
            let h = home.display();
            for allowed in [
                format!("cat {h}/toolchains/node/tool {h}/work/this-build/plan"),
                format!("touch {h}/cache/apps/own/home/x {h}/work/this-build/out/x /tmp/x"),
                format!("test \"$(ls {h} | tr '\\n' ' ')\" = 'cache toolchains work '"),
                format!(
                    "test \"$(ls -A {h}/cache/apps {h}/cache/apps/own {h}/work | tr '\\n' ' ')\" = '{h}/cache/apps: own  {h}/cache/apps/own: home  {h}/work: this-build '"
                ),
            ] {
                let r = run(allowed.clone()).await;
                assert!(r.is_ok(), "{allowed}: {r:?}");
            }
            for refused in [
                format!("cat {h}/store/blobs/secret"),
                format!("ls {h}/layer-cache"),
                format!("ls {h}/rootfs"),
                format!("ls {h}/cache/images"),
                format!("cat {h}/work/other/secret"),
                format!("cat {h}/cache/apps/other/secret"),
                format!("cat {h}/cache/apps/own/nm.key"),
                format!("touch {h}/planted"),
                format!("touch {h}/cache/apps/own/planted"),
                format!("ln -s / {h}/cache/apps/own/m2"),
                format!("mv {h}/cache/apps/own/home {h}/cache/apps/own/moved"),
                format!("touch {h}/toolchains/node/planted"),
                format!("touch {h}/work/this-build/planted"),
            ] {
                assert!(run(refused.clone()).await.is_err(), "{refused} should fail");
            }
            assert!(own.join("home/x").exists() && work.join("out/x").exists());
            let _ = std::fs::remove_dir_all(&home);
        }
    }

    #[tokio::test]
    async fn steps_do_not_inherit_the_layerpack_environment() {
        let e = HostExecutor {
            isolation: Isolation::None,
            readonly: Vec::new(),
        };
        let mut c = sh(
            "test -z \"${HOME-}\" && test -z \"${CARGO-}\" && test \"$PATH\" = /usr/bin:/bin",
            &std::env::temp_dir(),
        );
        c.network = true;
        assert!(std::env::var_os("HOME").is_some() || std::env::var_os("CARGO").is_some());
        assert!(e.run(c).await.is_ok());
    }

    #[tokio::test]
    async fn background_children_do_not_hang_the_step() {
        let tmp = std::env::temp_dir();
        let e = HostExecutor {
            isolation: Isolation::None,
            readonly: Vec::new(),
        };
        let started = std::time::Instant::now();
        let mut c = sh("sleep 600 & echo ok", &tmp);
        c.network = true;
        let out = e.run(c).await.unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(out.tail, vec!["ok".to_string()]);
    }

    #[tokio::test]
    async fn huge_lines_are_split_and_failures_are_typed() {
        let tmp = std::env::temp_dir();
        let e = HostExecutor {
            isolation: Isolation::None,
            readonly: Vec::new(),
        };
        let mut c = sh("head -c 1000000 /dev/zero | tr '\\0' x; echo; exit 3", &tmp);
        c.network = true;
        let err = e.run(c).await.unwrap_err();
        let cf = err.downcast_ref::<CommandFailed>().unwrap();
        assert_eq!(cf.code, Some(3));
        assert!(cf.tail.iter().all(|l| l.len() <= MAX_LINE));
        assert!(cf.tail.len() >= 15);
    }

    #[tokio::test]
    async fn dropping_a_run_kills_the_whole_process_group() {
        let tmp = std::env::temp_dir().join(format!("layerpack-exec-pg-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let marker = format!("layerpack-pg-test-{}", std::process::id());
        let e = HostExecutor {
            isolation: Isolation::None,
            readonly: Vec::new(),
        };
        let mut cmd = sh(&format!("sh -c 'sleep 300; echo {marker}' & sleep 300"), &tmp);
        cmd.network = true;
        let fut = e.run(cmd);
        let _ = tokio::time::timeout(std::time::Duration::from_millis(500), fut).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let ps = std::process::Command::new("pgrep")
            .args(["-f", &marker])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&ps.stdout).trim().is_empty(),
            "orphaned processes survived"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
