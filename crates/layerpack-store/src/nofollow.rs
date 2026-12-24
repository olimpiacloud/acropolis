use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};

pub const MAX_FILE: u64 = 32 << 20;
pub const MAX_NESTING: usize = 64;

pub fn nesting_within(json: &str, max: usize) -> bool {
    enum At {
        Value,
        Text(char),
        LineComment,
        BlockComment,
    }
    let mut at = At::Value;
    let mut depth = 0usize;
    let mut chars = json.chars().peekable();
    while let Some(c) = chars.next() {
        match at {
            At::Value => match c {
                '"' | '\'' => at = At::Text(c),
                '/' if chars.peek() == Some(&'/') => at = At::LineComment,
                '/' if chars.peek() == Some(&'*') => {
                    chars.next();
                    at = At::BlockComment;
                }
                '[' | '{' => {
                    depth += 1;
                    if depth > max {
                        return false;
                    }
                }
                ']' | '}' => depth = depth.saturating_sub(1),
                _ => {}
            },
            At::Text(quote) => match c {
                '\\' => {
                    chars.next();
                }
                c if c == quote => at = At::Value,
                _ => {}
            },
            At::LineComment => {
                if matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
                    at = At::Value;
                }
            }
            At::BlockComment => {
                if c == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    at = At::Value;
                }
            }
        }
    }
    true
}

const DIR_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY;
const CREATE_FLAGS: libc::c_int = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;

#[derive(Debug)]
pub struct Dir(OwnedFd);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

fn invalid(rel: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{rel:?} is not a relative path without `..`"),
    )
}

fn names(rel: &Path) -> io::Result<Vec<&OsStr>> {
    let mut out = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::CurDir => {}
            _ => return Err(invalid(rel)),
        }
    }
    Ok(out)
}

fn cstring(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| invalid(Path::new(name)))
}

fn missing(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound
}

fn check(ret: libc::c_int) -> io::Result<()> {
    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn openat(dir: BorrowedFd<'_>, name: &CStr, flags: libc::c_int, mode: u32) -> io::Result<OwnedFd> {
    loop {
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode as libc::c_uint,
            )
        };
        if fd >= 0 {
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn openat2(dir: libc::c_int, path: &CStr, flags: libc::c_int, mode: u32, resolve: u64) -> io::Result<OwnedFd> {
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.mode = if flags & libc::O_CREAT != 0 { u64::from(mode) } else { 0 };
    how.resolve = resolve;
    loop {
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                dir,
                path.as_ptr(),
                &how as *const libc::open_how,
                std::mem::size_of::<libc::open_how>(),
            )
        };
        if fd >= 0 {
            return Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) });
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

#[cfg(test)]
thread_local! {
    static FORCE_WALK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn has_openat2() -> bool {
    #[cfg(test)]
    if FORCE_WALK.get() {
        return false;
    }
    static STATE: AtomicU8 = AtomicU8::new(0);
    match STATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let ok = openat2(libc::AT_FDCWD, c"/", DIR_FLAGS, 0, libc::RESOLVE_NO_SYMLINKS).is_ok();
            STATE.store(if ok { 1 } else { 2 }, Ordering::Relaxed);
            ok
        }
    }
}

fn unlinkat(dir: BorrowedFd<'_>, name: &CStr, flags: libc::c_int) -> io::Result<()> {
    check(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) })
}

fn list(dir: BorrowedFd<'_>) -> io::Result<Vec<CString>> {
    let dup = dir.try_clone_to_owned()?;
    let stream = unsafe { libc::fdopendir(dup.as_raw_fd()) };
    if stream.is_null() {
        return Err(io::Error::last_os_error());
    }
    std::mem::forget(dup);
    unsafe { libc::rewinddir(stream) };
    let mut out = Vec::new();
    let res = loop {
        unsafe { *libc::__errno_location() = 0 };
        let entry = unsafe { libc::readdir64(stream) };
        if entry.is_null() {
            let e = io::Error::last_os_error();
            break if e.raw_os_error() == Some(0) { Ok(()) } else { Err(e) };
        }
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if !matches!(name.to_bytes(), b"." | b"..") {
            out.push(name.to_owned());
        }
    };
    unsafe { libc::closedir(stream) };
    res.map(|()| out)
}

fn remove_entry(at: BorrowedFd<'_>, name: &CStr) -> io::Result<()> {
    struct Frame {
        fd: OwnedFd,
        left: Vec<CString>,
        name: CString,
    }
    let is_dir = |e: &io::Error| matches!(e.raw_os_error(), Some(libc::EISDIR | libc::EPERM));
    let enter = |at: BorrowedFd<'_>, name: &CStr, unlink_error: io::Error| -> io::Result<Option<Frame>> {
        match openat(at, name, DIR_FLAGS, 0) {
            Ok(fd) => Ok(Some(Frame {
                left: list(fd.as_fd())?,
                fd,
                name: name.to_owned(),
            })),
            Err(e) if missing(&e) => Ok(None),
            Err(_) => Err(unlink_error),
        }
    };
    let mut stack = match unlinkat(at, name, 0) {
        Ok(()) => return Ok(()),
        Err(e) if missing(&e) => return Ok(()),
        Err(e) if is_dir(&e) => match enter(at, name, e)? {
            Some(f) => vec![f],
            None => return Ok(()),
        },
        Err(e) => return Err(e),
    };
    while let Some(top) = stack.last_mut() {
        let Some(child) = top.left.pop() else {
            let done = stack.pop().expect("frame");
            let parent = stack.last().map(|f| f.fd.as_fd()).unwrap_or(at);
            match unlinkat(parent, &done.name, libc::AT_REMOVEDIR) {
                Err(e) if !missing(&e) => return Err(e),
                _ => continue,
            }
        };
        match unlinkat(top.fd.as_fd(), &child, 0) {
            Ok(()) => {}
            Err(e) if missing(&e) => {}
            Err(e) if is_dir(&e) => {
                if let Some(f) = enter(top.fd.as_fd(), &child, e)? {
                    stack.push(f);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn reserve(out: &mut Vec<u8>, size: usize) -> io::Result<()> {
    out.try_reserve(size)
        .map_err(|e| io::Error::new(io::ErrorKind::OutOfMemory, e))
}

fn spelled_plainly(path: &Path) -> PathBuf {
    let mut plain: PathBuf = path.components().collect();
    if plain.as_os_str().is_empty() {
        plain.push(".");
    }
    plain
}

impl Dir {
    pub fn open(path: &Path) -> io::Result<Dir> {
        let plain = spelled_plainly(path);
        let c = CString::new(plain.as_os_str().as_bytes()).map_err(|_| invalid(path))?;
        let cwd = unsafe { BorrowedFd::borrow_raw(libc::AT_FDCWD) };
        openat(cwd, &c, DIR_FLAGS, 0).map(Dir)
    }

    pub fn open_canonical(path: &Path) -> io::Result<(PathBuf, Dir)> {
        let real = std::fs::canonicalize(path)?;
        let dir = Dir::open_resolved(&real)?;
        dir.expect_at(&real)?;
        Ok((real, dir))
    }

    fn open_resolved(real: &Path) -> io::Result<Dir> {
        let below = real.strip_prefix("/").map_err(|_| invalid(real))?;
        Dir::open(Path::new("/"))?.open_dir(below)
    }

    fn expect_at(&self, path: &Path) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let (named, held) = (std::fs::metadata(path)?, File::from(self.0.try_clone()?).metadata()?);
        if (named.dev(), named.ino()) != (held.dev(), held.ino()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{path:?} changed while it was being opened"),
            ));
        }
        Ok(())
    }

    pub fn create(path: &Path) -> io::Result<Dir> {
        if let Err(e) = std::fs::create_dir_all(path)
            && std::fs::symlink_metadata(path).is_err()
        {
            return Err(e);
        }
        Dir::open(path)
    }

    pub fn try_clone(&self) -> io::Result<Dir> {
        self.0.try_clone().map(Dir)
    }

    fn open_names(&self, names: &[&OsStr], flags: libc::c_int, mode: u32) -> io::Result<OwnedFd> {
        let Some((last, dirs)) = names.split_last() else {
            return Err(invalid(Path::new("")));
        };
        if !dirs.is_empty() && has_openat2() {
            let joined = cstring(&names.join(OsStr::new("/")))?;
            let resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS;
            for _ in 0..4 {
                match openat2(self.0.as_raw_fd(), &joined, flags | libc::O_NOFOLLOW, mode, resolve) {
                    Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => continue,
                    other => return other,
                }
            }
        }
        let mut cur: Option<OwnedFd> = None;
        for name in dirs {
            let at = cur.as_ref().map(|fd| fd.as_fd()).unwrap_or(self.0.as_fd());
            cur = Some(openat(at, &cstring(name)?, DIR_FLAGS, 0)?);
        }
        let at = cur.as_ref().map(|fd| fd.as_fd()).unwrap_or(self.0.as_fd());
        openat(at, &cstring(last)?, flags, mode)
    }

    fn parent(&self, rel: &Path) -> io::Result<(Option<Dir>, CString)> {
        let names = names(rel)?;
        let Some((last, dirs)) = names.split_last() else {
            return Err(invalid(rel));
        };
        let dir = if dirs.is_empty() {
            None
        } else {
            Some(Dir(self.open_names(dirs, DIR_FLAGS, 0)?))
        };
        Ok((dir, cstring(last)?))
    }

    fn fd<'a>(&'a self, parent: &'a Option<Dir>) -> BorrowedFd<'a> {
        parent.as_ref().unwrap_or(self).0.as_fd()
    }

    pub fn open_dir(&self, rel: impl AsRef<Path>) -> io::Result<Dir> {
        let names = names(rel.as_ref())?;
        if names.is_empty() {
            return self.try_clone();
        }
        self.open_names(&names, DIR_FLAGS, 0).map(Dir)
    }

    pub fn create_dir_all(&self, rel: impl AsRef<Path>) -> io::Result<Dir> {
        let names = names(rel.as_ref())?;
        if names.is_empty() {
            return self.try_clone();
        }
        if names.len() > 1 {
            match self.open_names(&names, DIR_FLAGS, 0) {
                Err(e) if missing(&e) => {}
                other => return other.map(Dir),
            }
        }
        let mut cur: Option<OwnedFd> = None;
        for name in names {
            let at = cur.as_ref().map(|fd| fd.as_fd()).unwrap_or(self.0.as_fd());
            let name = cstring(name)?;
            let next = match openat(at, &name, DIR_FLAGS, 0) {
                Err(e) if missing(&e) => match check(unsafe { libc::mkdirat(at.as_raw_fd(), name.as_ptr(), 0o777) }) {
                    Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                    _ => openat(at, &name, DIR_FLAGS, 0)?,
                },
                other => other?,
            };
            cur = Some(next);
        }
        Ok(Dir(cur.expect("at least one component")))
    }

    fn unblock(&self, rel: &Path) -> io::Result<bool> {
        let mut at = self.try_clone()?;
        for name in names(rel)? {
            match at.kind(name)? {
                Some(Kind::Dir) => at = at.open_dir(name)?,
                Some(_) => {
                    at.remove_file(name)?;
                    return Ok(true);
                }
                None => return Ok(false),
            }
        }
        Ok(false)
    }

    fn past_a_link<T>(&self, rel: &Path, op: impl Fn() -> io::Result<T>) -> io::Result<T> {
        match op() {
            Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) && self.unblock(rel)? => op(),
            other => other,
        }
    }

    pub fn create_dir_all_replacing(&self, rel: impl AsRef<Path>) -> io::Result<Dir> {
        let rel = rel.as_ref();
        self.past_a_link(rel, || self.create_dir_all(rel))
    }

    pub fn replace_dir(&self, rel: impl AsRef<Path>) -> io::Result<Dir> {
        let rel = rel.as_ref();
        self.past_a_link(rel, || self.remove_all(rel).and_then(|()| self.create_dir_all(rel)))
    }

    pub fn create_file(&self, rel: impl AsRef<Path>, mode: u32) -> io::Result<File> {
        let names = names(rel.as_ref())?;
        let replace = |e: &io::Error| e.kind() == io::ErrorKind::AlreadyExists || e.raw_os_error() == Some(libc::ELOOP);
        let first = match self.open_names(&names, CREATE_FLAGS, mode) {
            Err(e) if replace(&e) => e,
            other => return other.map(File::from),
        };
        let (parent, name) = self.parent(rel.as_ref())?;
        let at = self.fd(&parent);
        let mut last = first;
        for _ in 0..3 {
            match unlinkat(at, &name, 0) {
                Err(e) if !missing(&e) => return Err(e),
                _ => {}
            }
            match openat(at, &name, CREATE_FLAGS, mode) {
                Err(e) if replace(&e) => last = e,
                other => return other.map(File::from),
            }
        }
        Err(last)
    }

    pub fn write(&self, rel: impl AsRef<Path>, data: impl AsRef<[u8]>, mode: u32) -> io::Result<()> {
        self.create_file(rel, mode)?.write_all(data.as_ref())
    }

    pub fn open_file(&self, rel: impl AsRef<Path>) -> io::Result<File> {
        let names = names(rel.as_ref())?;
        let file = File::from(self.open_names(&names, libc::O_RDONLY | libc::O_NONBLOCK, 0)?);
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{:?} is not a regular file", rel.as_ref()),
            ));
        }
        Ok(file)
    }

    pub fn read(&self, rel: impl AsRef<Path>) -> io::Result<Vec<u8>> {
        self.read_capped(rel, u64::MAX)
    }

    pub fn read_capped(&self, rel: impl AsRef<Path>, max: u64) -> io::Result<Vec<u8>> {
        let file = self.open_file(&rel)?;
        let size = file.metadata()?.len();
        let too_large = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{:?} is larger than the {max} byte limit", rel.as_ref()),
            )
        };
        if size > max {
            return Err(too_large());
        }
        let mut out = Vec::new();
        reserve(&mut out, usize::try_from(size).map_err(|_| too_large())?)?;
        file.take(max.saturating_add(1)).read_to_end(&mut out)?;
        if out.len() as u64 > max {
            return Err(too_large());
        }
        Ok(out)
    }

    pub fn read_to_string(&self, rel: impl AsRef<Path>) -> io::Result<String> {
        String::from_utf8(self.read_capped(rel, MAX_FILE)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn kind(&self, rel: impl AsRef<Path>) -> io::Result<Option<Kind>> {
        if names(rel.as_ref())?.is_empty() {
            return Ok(Some(Kind::Dir));
        }
        let (parent, name) = match self.parent(rel.as_ref()) {
            Err(e) if missing(&e) => return Ok(None),
            other => other?,
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let at = self.fd(&parent);
        match check(unsafe { libc::fstatat(at.as_raw_fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) }) {
            Err(e) if missing(&e) => Ok(None),
            Err(e) => Err(e),
            Ok(()) => Ok(Some(match st.st_mode & libc::S_IFMT {
                libc::S_IFREG => Kind::File,
                libc::S_IFDIR => Kind::Dir,
                libc::S_IFLNK => Kind::Symlink,
                _ => Kind::Other,
            })),
        }
    }

    pub fn exists(&self, rel: impl AsRef<Path>) -> io::Result<bool> {
        Ok(self.kind(rel)?.is_some())
    }

    pub fn is_file(&self, rel: impl AsRef<Path>) -> io::Result<bool> {
        Ok(self.kind(rel)? == Some(Kind::File))
    }

    pub fn is_dir(&self, rel: impl AsRef<Path>) -> io::Result<bool> {
        Ok(self.kind(rel)? == Some(Kind::Dir))
    }

    pub fn entries(&self) -> io::Result<Vec<std::ffi::OsString>> {
        Ok(list(self.0.as_fd())?
            .into_iter()
            .map(|n| OsStr::from_bytes(n.as_bytes()).to_os_string())
            .collect())
    }

    pub fn remove_file(&self, rel: impl AsRef<Path>) -> io::Result<()> {
        let (parent, name) = match self.parent(rel.as_ref()) {
            Err(e) if missing(&e) => return Ok(()),
            other => other?,
        };
        match unlinkat(self.fd(&parent), &name, 0) {
            Err(e) if !missing(&e) => Err(e),
            _ => Ok(()),
        }
    }

    pub fn remove_all(&self, rel: impl AsRef<Path>) -> io::Result<()> {
        let (parent, name) = match self.parent(rel.as_ref()) {
            Err(e) if missing(&e) => return Ok(()),
            other => other?,
        };
        remove_entry(self.fd(&parent), &name)
    }

    pub fn symlink(&self, target: impl AsRef<Path>, rel: impl AsRef<Path>) -> io::Result<()> {
        let target = CString::new(target.as_ref().as_os_str().as_bytes()).map_err(|_| invalid(target.as_ref()))?;
        let (parent, name) = self.parent(rel.as_ref())?;
        let at = self.fd(&parent);
        let link = || check(unsafe { libc::symlinkat(target.as_ptr(), at.as_raw_fd(), name.as_ptr()) });
        match link() {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                unlinkat(at, &name, 0)?;
                link()
            }
            other => other,
        }
    }

    pub fn hard_link(&self, from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
        let (from_parent, from_name) = self.parent(from.as_ref())?;
        let (to_parent, to_name) = self.parent(to.as_ref())?;
        let (from_at, to_at) = (self.fd(&from_parent), self.fd(&to_parent));
        let link = || {
            check(unsafe {
                libc::linkat(
                    from_at.as_raw_fd(),
                    from_name.as_ptr(),
                    to_at.as_raw_fd(),
                    to_name.as_ptr(),
                    0,
                )
            })
        };
        match link() {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                unlinkat(to_at, &to_name, 0)?;
                link()
            }
            other => other,
        }
    }

    pub fn rename(&self, from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
        let (from_parent, from_name) = self.parent(from.as_ref())?;
        let (to_parent, to_name) = self.parent(to.as_ref())?;
        check(unsafe {
            libc::renameat(
                self.fd(&from_parent).as_raw_fd(),
                from_name.as_ptr(),
                self.fd(&to_parent).as_raw_fd(),
                to_name.as_ptr(),
            )
        })
    }
}

pub struct Root {
    path: PathBuf,
    dir: Dir,
}

impl Root {
    pub fn open(path: &Path) -> io::Result<Root> {
        let (path, dir) = Dir::open_canonical(path)?;
        Ok(Root { path, dir })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn dir(&self) -> &Dir {
        &self.dir
    }

    pub fn resolve(&self, path: impl AsRef<Path>) -> io::Result<PathBuf> {
        let real = std::fs::canonicalize(self.path.join(path.as_ref()))?;
        match real.strip_prefix(&self.path) {
            Ok(rel) => Ok(rel.to_path_buf()),
            Err(_) => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{:?} resolves outside {:?}", path.as_ref(), self.path),
            )),
        }
    }

    pub fn contains(&self, path: impl AsRef<Path>) -> bool {
        self.resolve(path).is_ok()
    }

    pub fn open_file(&self, path: impl AsRef<Path>) -> io::Result<File> {
        self.dir.open_file(self.resolve(path)?)
    }

    pub fn read(&self, path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
        self.dir.read(self.resolve(path)?)
    }

    pub fn read_capped(&self, path: impl AsRef<Path>, max: u64) -> io::Result<Vec<u8>> {
        self.dir.read_capped(self.resolve(path)?, max)
    }

    pub fn read_to_string(&self, path: impl AsRef<Path>) -> io::Result<String> {
        self.dir.read_to_string(self.resolve(path)?)
    }
}

pub struct DirCache<'a> {
    root: &'a Dir,
    open: Vec<(String, Dir)>,
}

impl<'a> DirCache<'a> {
    pub fn new(root: &'a Dir) -> Self {
        DirCache { root, open: Vec::new() }
    }

    pub fn dir(&mut self, rel: &str) -> io::Result<&Dir> {
        let rel = rel.trim_matches('/');
        if rel.is_empty() {
            return Ok(self.root);
        }
        let below = |top: &str| {
            rel.strip_prefix(top)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        while self.open.last().is_some_and(|(top, _)| !below(top)) {
            self.open.pop();
        }
        let next = match self.open.last() {
            Some((top, _)) if top.len() == rel.len() => None,
            Some((top, dir)) => Some(dir.create_dir_all(&rel[top.len() + 1..])?),
            None => Some(self.root.create_dir_all(rel)?),
        };
        if let Some(dir) = next {
            self.open.push((rel.to_string(), dir));
        }
        Ok(&self.open.last().expect("found or pushed").1)
    }

    pub fn parent_of<'p>(&mut self, rel: &'p str) -> io::Result<(&Dir, &'p str)> {
        let (dir, name) = rel.rsplit_once('/').unwrap_or(("", rel));
        Ok((self.dir(dir)?, name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn nesting_is_counted_the_way_the_json5_reader_nests() {
        assert!(nesting_within(r#"{"a":[{"b":[1,2,{"c":[]}]}]}"#, 6));
        assert!(!nesting_within(r#"{"a":[{"b":[1,2,{"c":[]}]}]}"#, 5));
        assert!(nesting_within(&"[1],".repeat(100_000), 1));
        assert!(!nesting_within(&"[".repeat(300_000), MAX_NESTING));
        assert!(!nesting_within(&"{a:".repeat(65), MAX_NESTING));
        assert!(nesting_within(
            &format!("{}{}", "[".repeat(64), "]".repeat(64)),
            MAX_NESTING
        ));
        let quiet = [
            r#"["[[[[", '{{{{', "a\"[[[", 'b\'{{{', "c\\"]"#,
            "[ // [[[[ {{{{\n /* [[[[ \n {{{{ */ 1]",
            "[/**/1, /*/ [[[[ */ 2, /***/ 3]",
        ];
        for text in quiet {
            assert!(nesting_within(text, 1), "{text}");
        }
        let closers_that_do_not_count = [
            r#"["]","#,
            "['}',",
            "[/*]*/",
            "[//]\n",
            "[//]\r",
            "[//]\u{2028}",
            "[//]\u{2029}",
            r#"["\"]","#,
            r#"["\\\"]","#,
        ];
        for step in closers_that_do_not_count {
            assert!(!nesting_within(&step.repeat(65), MAX_NESTING), "{step:?}");
        }
        let openers_that_count = [
            "//\n[",
            "//\r[",
            "//\u{2028}[",
            "//\u{2029}[",
            "/**/[",
            r#""\\"["#,
            "'\\\\'{a:",
        ];
        for step in openers_that_count {
            assert!(!nesting_within(&step.repeat(65), MAX_NESTING), "{step:?}");
        }
    }

    fn both(test: impl Fn()) {
        assert!(has_openat2(), "this kernel has no openat2: only the fallback is tested");
        test();
        FORCE_WALK.set(true);
        test();
        FORCE_WALK.set(false);
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: std::path::PathBuf,
        outside: std::path::PathBuf,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let (root, outside) = (tmp.path().join("root"), tmp.path().join("outside"));
        std::fs::create_dir_all(root.join("real/sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), "secret").unwrap();
        std::fs::write(root.join("real/file"), "data").unwrap();
        Fixture {
            _tmp: tmp,
            root,
            outside,
        }
    }

    #[test]
    fn a_symlink_as_the_root_is_refused() {
        let f = fixture();
        let link = f.root.join("link");
        symlink(&f.outside, &link).unwrap();
        assert!(Dir::open(&link).is_err());
        assert!(Dir::create(&link).is_err());
        let dangling = f.root.join("dangling");
        symlink(f.outside.join("new"), &dangling).unwrap();
        assert!(Dir::create(&dangling).is_err());
        assert!(!f.outside.join("new").exists());
        assert!(Dir::create(&f.root.join("made/deeper")).is_ok());
    }

    #[test]
    fn a_trailing_slash_or_dot_does_not_make_the_root_follow_a_link() {
        let f = fixture();
        let link = f.root.join("link");
        symlink(&f.outside, &link).unwrap();
        for spelling in ["link/", "link//", "link/.", "link/./"] {
            let path = std::path::PathBuf::from(format!("{}/{spelling}", f.root.display()));
            assert!(Dir::open(&path).is_err(), "{spelling}");
            assert!(Dir::create(&path).is_err(), "{spelling}");
        }
        for spelling in ["real/", "real/.", "real/sub//"] {
            let path = std::path::PathBuf::from(format!("{}/{spelling}", f.root.display()));
            assert!(Dir::open(&path).is_ok(), "{spelling}");
            assert!(Dir::create(&path).is_ok(), "{spelling}");
        }
        assert!(Dir::open(Path::new("/")).is_ok() && Dir::open(Path::new(".")).is_ok());
        assert_eq!(std::fs::read_dir(&f.outside).unwrap().count(), 1);
    }

    #[test]
    fn the_root_is_opened_where_its_canonical_path_says() {
        both(|| {
            let f = fixture();
            symlink(&f.root, f.outside.join("to-root")).unwrap();
            let real = std::fs::canonicalize(&f.root).unwrap();
            let (path, dir) = Dir::open_canonical(&f.outside.join("to-root")).unwrap();
            assert_eq!(path, real);
            assert_eq!(dir.read("real/file").unwrap(), b"data");
            assert_eq!(Root::open(&f.outside.join("to-root")).unwrap().path(), real);
            let outside = std::fs::canonicalize(&f.outside).unwrap();
            symlink(&outside, real.join("swapped")).unwrap();
            std::fs::create_dir(outside.join("inner")).unwrap();
            assert!(Dir::open(&real.join("swapped/inner")).is_ok());
            assert!(Dir::open_resolved(&real.join("swapped/inner")).is_err());
            assert!(Dir::open_resolved(&outside.join("inner")).is_ok());
            assert!(dir.expect_at(&real).is_ok());
            assert!(dir.expect_at(&outside).is_err());
        });
    }

    #[test]
    fn reads_stop_at_their_limit_and_never_reserve_what_a_file_claims() {
        both(|| {
            let f = fixture();
            let root = Dir::open(&f.root).unwrap();
            root.write("exact", [7u8; 64], 0o644).unwrap();
            root.write("over", [7u8; 65], 0o644).unwrap();
            assert_eq!(root.read_capped("exact", 64).unwrap().len(), 64);
            assert!(root.read_capped("over", 64).is_err());
            assert_eq!(root.read("over").unwrap().len(), 65);
            let sparse = root.create_file("sparse", 0o644).unwrap();
            sparse.set_len(1 << 43).unwrap();
            assert!(root.read_capped("sparse", MAX_FILE).is_err());
            assert!(root.read_to_string("sparse").is_err());
            let big = root.create_file("config", 0o644).unwrap();
            big.set_len(MAX_FILE + 1).unwrap();
            assert!(root.read_to_string("config").is_err());
            big.set_len(MAX_FILE).unwrap();
            assert_eq!(root.read_to_string("config").unwrap().len() as u64, MAX_FILE);
            let app = Root::open(&f.root).unwrap();
            assert!(app.read_capped("over", 64).is_err() && app.read_capped("exact", 64).is_ok());
        });
    }

    #[test]
    fn a_size_that_cannot_be_reserved_is_an_error_and_not_an_abort() {
        let mut out = Vec::new();
        let refused = reserve(&mut out, usize::MAX).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::OutOfMemory);
        assert_eq!(out.capacity(), 0);
        reserve(&mut out, 64).unwrap();
        assert!(out.capacity() >= 64);
    }

    #[test]
    fn a_tree_layerpack_owns_is_written_past_a_link_by_removing_it() {
        both(|| {
            let f = fixture();
            let root = Dir::open(&f.root).unwrap();
            symlink(&f.outside, f.root.join("real/host")).unwrap();
            assert!(root.create_dir_all("real/host/mod/v1").is_err());
            root.create_dir_all_replacing("real/host/mod/v1")
                .unwrap()
                .write("file", "x", 0o644)
                .unwrap();
            assert!(std::fs::symlink_metadata(f.root.join("real/host")).unwrap().is_dir());
            std::fs::write(f.root.join("real/host/mod/v2"), "a file in the way").unwrap();
            symlink("/", f.root.join("real/host/mod/v3")).unwrap();
            for blocked in ["real/host/mod/v2", "real/host/mod/v3"] {
                root.replace_dir(format!("{blocked}/pkg")).unwrap();
                assert!(std::fs::symlink_metadata(f.root.join(blocked)).unwrap().is_dir());
            }
            root.replace_dir("real/host/mod/v1").unwrap();
            assert_eq!(std::fs::read_dir(f.root.join("real/host/mod/v1")).unwrap().count(), 0);
            assert!(root.replace_dir("../outside").is_err());
            assert_eq!(std::fs::read_to_string(f.outside.join("secret")).unwrap(), "secret");
            assert_eq!(std::fs::read_dir(&f.outside).unwrap().count(), 1);
        });
    }

    #[test]
    fn a_symlink_in_a_middle_component_is_never_followed() {
        both(|| {
            let f = fixture();
            symlink(&f.outside, f.root.join("link")).unwrap();
            let root = Dir::open(&f.root).unwrap();
            assert!(root.create_dir_all("link/made").is_err());
            assert!(root.open_dir("link").is_err());
            assert!(root.create_file("link/new", 0o644).is_err());
            assert!(root.write("link/secret", "x", 0o644).is_err());
            assert!(root.open_file("link/secret").is_err());
            assert!(root.kind("link/secret").is_err());
            assert!(root.remove_all("link/secret").is_err());
            assert!(root.remove_file("link/secret").is_err());
            assert!(root.symlink("x", "link/l").is_err());
            assert!(root.hard_link("real/file", "link/hard").is_err());
            assert!(root.rename("real/file", "link/moved").is_err());
            assert!(root.create_dir_all("real/sub/../../link/made").is_err());
            assert_eq!(std::fs::read_to_string(f.outside.join("secret")).unwrap(), "secret");
            assert_eq!(std::fs::read_dir(&f.outside).unwrap().count(), 1);
        });
    }

    #[test]
    fn a_symlink_as_the_final_component_is_replaced_or_refused() {
        both(|| {
            let f = fixture();
            let root = Dir::open(&f.root).unwrap();
            symlink(f.outside.join("secret"), f.root.join("real/to-file")).unwrap();
            symlink(f.outside.join("new"), f.root.join("real/dangling")).unwrap();
            symlink(&f.outside, f.root.join("real/to-dir")).unwrap();
            assert_eq!(root.kind("real/to-file").unwrap(), Some(Kind::Symlink));
            assert_eq!(root.kind("real/dangling").unwrap(), Some(Kind::Symlink));
            assert!(root.exists("real/dangling").unwrap());
            assert!(!root.is_file("real/to-file").unwrap());
            assert!(!root.is_dir("real/to-dir").unwrap());
            assert!(root.open_file("real/to-file").is_err());
            assert!(root.open_dir("real/to-dir").is_err());
            assert!(root.create_dir_all("real/to-dir").is_err());
            assert!(root.create_dir_all("real/dangling").is_err());
            root.write("real/to-file", "mine", 0o644).unwrap();
            root.write("real/dangling", "mine", 0o644).unwrap();
            assert_eq!(std::fs::read_to_string(f.outside.join("secret")).unwrap(), "secret");
            assert!(!f.outside.join("new").exists());
            assert_eq!(root.kind("real/to-file").unwrap(), Some(Kind::File));
            assert_eq!(root.read_to_string("real/dangling").unwrap(), "mine");
            root.remove_all("real/to-dir").unwrap();
            assert_eq!(root.kind("real/to-dir").unwrap(), None);
            assert!(f.outside.join("secret").exists());
        });
    }

    #[test]
    fn parent_and_absolute_paths_are_refused() {
        both(|| {
            let f = fixture();
            let root = Dir::open(&f.root).unwrap();
            let abs = f.outside.join("secret");
            for bad in [
                "..",
                "../outside/secret",
                "real/../../outside/secret",
                abs.to_str().unwrap(),
                "/",
            ] {
                assert!(root.open_file(bad).is_err(), "{bad}");
                assert!(root.open_dir(bad).is_err(), "{bad}");
                assert!(root.create_dir_all(bad).is_err(), "{bad}");
                assert!(root.create_file(bad, 0o644).is_err(), "{bad}");
                assert!(root.kind(bad).is_err(), "{bad}");
                assert!(root.remove_all(bad).is_err(), "{bad}");
                assert!(root.symlink("x", bad).is_err(), "{bad}");
            }
            assert!(root.create_file("", 0o644).is_err());
            assert!(root.create_file("a\0b", 0o644).is_err());
            assert!(f.outside.join("secret").exists());
        });
    }

    #[test]
    fn files_and_directories_inside_the_root() {
        both(|| {
            let f = fixture();
            let root = Dir::open(&f.root).unwrap();
            let deep = root.create_dir_all("a/b/c").unwrap();
            deep.write("one", "1", 0o644).unwrap();
            deep.write("two", "2", 0o755).unwrap();
            deep.write("one", "again", 0o644).unwrap();
            assert_eq!(std::fs::read_to_string(f.root.join("a/b/c/one")).unwrap(), "again");
            let mode = std::fs::metadata(f.root.join("a/b/c/two"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o111, 0o111);
            assert_eq!(root.read("./a//b/c/two").unwrap(), b"2");
            assert_eq!(root.kind("a/b").unwrap(), Some(Kind::Dir));
            assert_eq!(root.kind("a/missing/x").unwrap(), None);
            assert_eq!(root.kind("").unwrap(), Some(Kind::Dir));
            assert!(root.open_file("a/b").is_err());
            let mut names = deep.entries().unwrap();
            names.sort();
            assert_eq!(names, ["one", "two"]);
            assert_eq!(deep.entries().unwrap().len(), 2);
            root.symlink("../outside", "a/link").unwrap();
            root.symlink("elsewhere", "a/link").unwrap();
            assert_eq!(
                std::fs::read_link(f.root.join("a/link")).unwrap(),
                Path::new("elsewhere")
            );
            root.hard_link("a/b/c/one", "a/hard").unwrap();
            root.hard_link("a/b/c/two", "a/hard").unwrap();
            assert_eq!(root.read("a/hard").unwrap(), b"2");
            root.rename("a/hard", "a/b/moved").unwrap();
            assert_eq!(root.read("a/b/moved").unwrap(), b"2");
            root.remove_file("a/b/moved").unwrap();
            root.remove_file("a/b/moved").unwrap();
            root.remove_all("missing/tree").unwrap();
        });
    }

    #[test]
    fn removing_a_tree_never_leaves_it_through_a_link() {
        both(|| {
            let f = fixture();
            std::fs::create_dir_all(f.root.join("tree/x/y/z")).unwrap();
            std::fs::write(f.root.join("tree/x/y/z/file"), "x").unwrap();
            std::fs::write(f.root.join("tree/top"), "x").unwrap();
            symlink(&f.outside, f.root.join("tree/x/out")).unwrap();
            symlink(f.outside.join("secret"), f.root.join("tree/x/y/file")).unwrap();
            let root = Dir::open(&f.root).unwrap();
            root.remove_all("tree").unwrap();
            assert!(!f.root.join("tree").exists());
            assert_eq!(std::fs::read_to_string(f.outside.join("secret")).unwrap(), "secret");
            symlink(&f.outside, f.root.join("vendor")).unwrap();
            assert!(root.remove_all("vendor/secret").is_err());
            root.remove_all("vendor").unwrap();
            assert!(f.outside.join("secret").exists());
            root.remove_all("real").unwrap();
            assert!(!f.root.join("real").exists());
        });
    }

    #[test]
    fn a_held_directory_survives_being_swapped_for_a_link() {
        both(|| {
            let f = fixture();
            let root = Dir::open(&f.root).unwrap();
            let held = root.open_dir("real/sub").unwrap();
            std::fs::rename(f.root.join("real"), f.root.join("moved")).unwrap();
            symlink(&f.outside, f.root.join("real")).unwrap();
            held.write("late", "x", 0o644).unwrap();
            assert!(f.root.join("moved/sub/late").exists());
            assert!(root.write("real/late", "x", 0o644).is_err());
            assert!(root.create_dir_all("real/sub").is_err());
            assert_eq!(std::fs::read_dir(&f.outside).unwrap().count(), 1);
        });
    }

    #[test]
    fn root_reads_only_regular_files_that_resolve_inside() {
        both(|| {
            let f = fixture();
            symlink("real/file", f.root.join("inner")).unwrap();
            symlink("real", f.root.join("dir-link")).unwrap();
            symlink(f.outside.join("secret"), f.root.join("leak")).unwrap();
            symlink(&f.outside, f.root.join("out")).unwrap();
            symlink("/dev/zero", f.root.join("zero")).unwrap();
            let root = Root::open(&f.root).unwrap();
            assert_eq!(root.read_to_string("real/file").unwrap(), "data");
            assert_eq!(root.read_to_string("inner").unwrap(), "data");
            assert_eq!(root.read_to_string("dir-link/file").unwrap(), "data");
            assert_eq!(root.read(f.root.join("real/file")).unwrap(), b"data");
            assert_eq!(root.resolve("dir-link/sub").unwrap(), Path::new("real/sub"));
            for bad in ["leak", "out/secret", "../outside/secret", "zero", "real", "missing"] {
                assert!(root.read(bad).is_err(), "{bad}");
            }
            assert!(root.read(f.outside.join("secret")).is_err());
            assert!(root.contains("real/sub") && !root.contains("out") && !root.contains("missing"));
        });
    }

    #[test]
    fn cache_keeps_the_directories_on_the_way_open() {
        both(|| {
            let f = fixture();
            let root = Dir::open(&f.root).unwrap();
            let mut dirs = DirCache::new(&root);
            let files = [
                "top",
                "pkg/a",
                "pkg/b",
                "pkg/lib/c",
                "pkg/lib/deep/er/d",
                "pkg/lib/deep/e",
                "pkg/library/f",
                "pkg/lib/g",
                "pkg/h",
                "other/i",
                "j",
                "pkg/lib/k",
            ];
            for rel in files {
                let (dir, name) = dirs.parent_of(rel).unwrap();
                dir.write(name, rel, 0o644).unwrap();
            }
            for rel in files {
                assert_eq!(std::fs::read_to_string(f.root.join(rel)).unwrap(), rel);
            }
            assert_eq!(dirs.open.len(), 1);
            dirs.parent_of("pkg/lib/deep/x").unwrap();
            dirs.parent_of("pkg/lib/y").unwrap();
            assert_eq!(dirs.open.len(), 1);
            dirs.parent_of("pkg/lib/deep/x").unwrap();
            assert_eq!(dirs.open.len(), 2);
            std::fs::rename(f.root.join("pkg"), f.root.join("moved")).unwrap();
            symlink(&f.outside, f.root.join("pkg")).unwrap();
            let (dir, name) = dirs.parent_of("pkg/lib/late").unwrap();
            dir.write(name, "late", 0o644).unwrap();
            assert!(f.root.join("moved/lib/late").exists());
            assert!(dirs.parent_of("pkg/lib/fresh/x").is_ok());
            assert!(f.root.join("moved/lib/fresh").is_dir());
            assert!(dirs.parent_of("other/x").is_ok());
            assert!(dirs.parent_of("pkg/again/x").is_err());
            assert_eq!(std::fs::read_dir(&f.outside).unwrap().count(), 1);
            std::fs::remove_file(f.root.join("pkg")).unwrap();
            std::fs::rename(f.root.join("moved"), f.root.join("pkg")).unwrap();
            symlink(&f.outside, f.root.join("pkg/out")).unwrap();
            assert!(dirs.parent_of("pkg/out/x").is_err());
            assert!(dirs.parent_of("pkg/../../outside/x").is_err());
        });
    }
}
