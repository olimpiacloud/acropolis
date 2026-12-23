use anyhow::{Context, Result, anyhow, bail};
use std::ffi::{CStr, CString, OsStr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

pub(crate) type Identity = (libc::dev_t, libc::ino_t);

const BENEATH: libc::c_int = libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC;

pub(crate) fn decimal(mut value: u32, out: &mut [u8]) -> usize {
    let mut digits = [0u8; 10];
    let mut n = 0;
    loop {
        digits[n] = b'0' + (value % 10) as u8;
        n += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    for i in 0..n {
        out[i] = digits[n - 1 - i];
    }
    n
}

pub(crate) const PROC_FD: &[u8] = b"/proc/self/fd/";

pub(crate) struct ProcFd([u8; 32]);

impl ProcFd {
    pub(crate) fn new(fd: RawFd) -> Self {
        let mut path = [0u8; 32];
        path[..PROC_FD.len()].copy_from_slice(PROC_FD);
        decimal(fd.max(0) as u32, &mut path[PROC_FD.len()..]);
        ProcFd(path)
    }

    pub(crate) fn path(&self) -> &CStr {
        CStr::from_bytes_until_nul(&self.0).unwrap_or(c"/proc/self/fd/-1")
    }
}

pub(crate) fn components(path: &Path) -> Result<Vec<CString>> {
    let mut names = Vec::new();
    for c in path.components() {
        match c {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => names.push(CString::new(name.as_bytes())?),
            _ => bail!("{} must not contain `..`", path.display()),
        }
    }
    Ok(names)
}

fn opened(fd: libc::c_int) -> std::io::Result<RawFd> {
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(fd)
    }
}

pub(crate) unsafe fn open_root() -> std::io::Result<RawFd> {
    opened(unsafe { libc::open(c"/".as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) })
}

pub(crate) unsafe fn open_beneath(dir: RawFd, name: &CStr, is_dir: bool) -> std::io::Result<RawFd> {
    unsafe {
        let flags = if is_dir { BENEATH | libc::O_DIRECTORY } else { BENEATH };
        let fd = opened(libc::openat(dir, name.as_ptr(), flags))?;
        if !is_dir {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(fd, &mut st) != 0 || matches!(st.st_mode & libc::S_IFMT, libc::S_IFLNK | libc::S_IFDIR) {
                libc::close(fd);
                return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
            }
        }
        Ok(fd)
    }
}

pub(crate) unsafe fn identity(fd: RawFd) -> std::io::Result<Identity> {
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        crate::check(libc::fstat(fd, &mut st))?;
        Ok((st.st_dev, st.st_ino))
    }
}

pub(crate) unsafe fn expect(fd: RawFd, wanted: Option<Identity>) -> std::io::Result<()> {
    match wanted {
        Some(id) if unsafe { identity(fd) }? != id => Err(std::io::Error::from_raw_os_error(libc::ESTALE)),
        _ => Ok(()),
    }
}

pub(crate) unsafe fn walk(
    start: RawFd,
    names: &[CString],
    is_dir: bool,
    create: bool,
) -> std::io::Result<(RawFd, RawFd)> {
    unsafe {
        let Some((last, parents)) = names.split_last() else {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        };
        let mut dir = opened(libc::openat(
            start,
            c".".as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        ))?;
        for name in parents {
            if create {
                libc::mkdirat(dir, name.as_ptr(), 0o755);
            }
            let next = open_beneath(dir, name, true);
            libc::close(dir);
            dir = next?;
        }
        if create && is_dir {
            libc::mkdirat(dir, last.as_ptr(), 0o755);
        } else if create {
            libc::mknodat(dir, last.as_ptr(), libc::S_IFREG | 0o644, 0);
        }
        match open_beneath(dir, last, is_dir) {
            Ok(leaf) => Ok((dir, leaf)),
            Err(e) => {
                libc::close(dir);
                Err(e)
            }
        }
    }
}

pub(crate) unsafe fn open_path(names: &[CString], is_dir: bool, wanted: Option<Identity>) -> std::io::Result<RawFd> {
    unsafe {
        let root = open_root()?;
        let found = walk(root, names, is_dir, false);
        libc::close(root);
        let (dir, leaf) = found?;
        libc::close(dir);
        expect(leaf, wanted)?;
        Ok(leaf)
    }
}

pub(crate) unsafe fn bind_onto(
    source: RawFd,
    start: RawFd,
    names: &[CString],
    is_dir: bool,
    create: bool,
    readonly: Option<bool>,
) -> std::io::Result<RawFd> {
    unsafe {
        let (dir, stub) = walk(start, names, is_dir, create)?;
        crate::bind(ProcFd::new(source).path(), ProcFd::new(stub).path())?;
        let top = open_beneath(dir, &names[names.len() - 1], is_dir)?;
        expect(top, Some(identity(source)?))?;
        if let Some(readonly) = readonly {
            crate::set_readonly(ProcFd::new(top).path(), readonly)?;
        }
        libc::close(dir);
        libc::close(stub);
        Ok(top)
    }
}

pub(crate) unsafe fn tmpfs_onto(
    start: RawFd,
    names: &[CString],
    create: bool,
    flags: libc::c_ulong,
    options: &CStr,
) -> std::io::Result<RawFd> {
    unsafe {
        let (dir, stub) = walk(start, names, true, create)?;
        crate::check(libc::mount(
            c"tmpfs".as_ptr(),
            ProcFd::new(stub).path().as_ptr(),
            c"tmpfs".as_ptr(),
            flags,
            options.as_ptr() as *const libc::c_void,
        ))?;
        let top = open_beneath(dir, &names[names.len() - 1], true)?;
        if identity(top)?.0 == identity(stub)?.0 {
            return Err(std::io::Error::from_raw_os_error(libc::ESTALE));
        }
        libc::close(dir);
        libc::close(stub);
        Ok(top)
    }
}

pub(crate) fn identity_of(fd: &OwnedFd) -> std::io::Result<Identity> {
    unsafe { identity(fd.as_raw_fd()) }
}

pub(crate) fn open_real_dir(what: &str, path: &Path) -> Result<OwnedFd> {
    if !path.is_absolute() {
        bail!("{what} {} must be an absolute path", path.display());
    }
    let names = components(path).with_context(|| format!("{what} {}", path.display()))?;
    let mut at = PathBuf::from("/");
    let mut dir = unsafe { OwnedFd::from_raw_fd(open_root()?) };
    for name in &names {
        at.push(OsStr::from_bytes(name.as_bytes()));
        let next = unsafe { open_beneath(dir.as_raw_fd(), name, true) }.map_err(|e| {
            if std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_symlink()) {
                anyhow!(
                    "{what} {}: {} is a symbolic link; pass the resolved path",
                    path.display(),
                    at.display()
                )
            } else {
                anyhow!("{what} {}: {} is not a directory: {e}", path.display(), at.display())
            }
        })?;
        dir = unsafe { OwnedFd::from_raw_fd(next) };
    }
    Ok(dir)
}

pub(crate) fn make_dir_at(dir: &OwnedFd, name: &CStr, fresh: bool) -> std::io::Result<OwnedFd> {
    unsafe {
        if libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o755) != 0 {
            let e = std::io::Error::last_os_error();
            if fresh || e.raw_os_error() != Some(libc::EEXIST) {
                return Err(e);
            }
        }
        let fd = opened(libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        ))?;
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

pub(crate) fn dirs_at(dir: &OwnedFd, names: &[CString], create: bool) -> std::io::Result<OwnedFd> {
    let mut at = dir.try_clone()?;
    for name in names {
        at = if create {
            make_dir_at(&at, name, false)?
        } else {
            unsafe { OwnedFd::from_raw_fd(open_beneath(at.as_raw_fd(), name, true)?) }
        };
    }
    Ok(at)
}
