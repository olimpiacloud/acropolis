use crate::ignore::Ignore;
use anyhow::{Context, Result};
use layerpack_oci::layer::{self, Layer, LayerOptions};
use layerpack_oci::tar::TarWriter;
use layerpack_store::Store;
use rayon::prelude::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug)]
pub enum EntryKind {
    Dir,
    File { size: u64, exec: bool },
    Symlink(String),
    Hardlink { target: String, exec: bool },
}

#[derive(Clone, Debug)]
pub struct SourceEntry {
    pub rel: String,
    pub kind: EntryKind,
}

type Inodes = std::collections::HashMap<(u64, u64), String>;

pub fn walk(root: &Path, ignore: &Ignore) -> Result<Vec<SourceEntry>> {
    let mut out = Vec::new();
    let mut inodes = Inodes::new();
    walk_dir(root, "", ignore, &mut out, &mut inodes)?;
    Ok(out)
}

fn walk_dir(dir: &Path, prefix: &str, ignore: &Ignore, out: &mut Vec<SourceEntry>, inodes: &mut Inodes) -> Result<()> {
    // (lossy name, metadata, original name when it is not UTF-8)
    let mut names: Vec<(String, std::fs::Metadata, Option<std::ffi::OsString>)> = Vec::new();
    for e in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let e = e?;
        let meta = e.metadata()?;
        names.push(match e.file_name().into_string() {
            Ok(name) => (name, meta, None),
            Err(raw) => (raw.to_string_lossy().into_owned(), meta, Some(raw)),
        });
    }
    names.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, meta, raw) in names {
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let excluded = ignore.excluded(&rel);
        let ft = meta.file_type();
        // Tar paths are UTF-8 and a lossy name points at a file that does not exist: fail unless it is skipped.
        if let Some(raw) = raw
            && !(excluded && (!ft.is_dir() || !ignore.has_negations()))
        {
            return Err(not_utf8("file name", &dir.join(raw)));
        }
        let path = dir.join(&name);
        if ft.is_dir() {
            if excluded && !ignore.has_negations() {
                continue;
            }
            let before = out.len();
            if !excluded {
                out.push(SourceEntry {
                    rel: rel.clone(),
                    kind: EntryKind::Dir,
                });
            }
            walk_dir(&path, &rel, ignore, out, inodes)?;
            if excluded && out.len() > before {
                out.insert(
                    before,
                    SourceEntry {
                        rel: rel.clone(),
                        kind: EntryKind::Dir,
                    },
                );
            }
        } else if excluded {
            continue;
        } else if ft.is_symlink() {
            let target = std::fs::read_link(&path)?
                .into_os_string()
                .into_string()
                .map_err(|_| not_utf8("symlink target of", &path))?;
            out.push(SourceEntry {
                rel,
                kind: EntryKind::Symlink(target),
            });
        } else if ft.is_file() {
            if meta.nlink() > 1 {
                if let Some(first) = inodes.get(&(meta.dev(), meta.ino())) {
                    let exec = meta.permissions().mode() & 0o111 != 0;
                    out.push(SourceEntry {
                        rel,
                        kind: EntryKind::Hardlink {
                            target: first.clone(),
                            exec,
                        },
                    });
                    continue;
                }
                inodes.insert((meta.dev(), meta.ino()), rel.clone());
            }
            let exec = meta.permissions().mode() & 0o111 != 0;
            out.push(SourceEntry {
                rel,
                kind: EntryKind::File {
                    size: meta.size(),
                    exec,
                },
            });
        }
    }
    Ok(())
}

fn not_utf8(what: &str, path: &Path) -> anyhow::Error {
    anyhow::anyhow!("{what} {path:?} is not valid UTF-8; rename it (image layers need UTF-8 paths)")
}

pub fn ancestors(prefix: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut acc = String::new();
    for part in prefix.split('/').filter(|p| !p.is_empty()) {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(part);
        out.push(acc.clone());
    }
    out
}

pub fn stream_tree_into<W: std::io::Write>(
    root: &Path,
    entries: &[SourceEntry],
    prefix: &str,
    with_ancestors: bool,
    out: &mut W,
) -> Result<()> {
    stream_tree(root, entries, prefix, with_ancestors, None, &mut |b| {
        out.write_all(&b)?;
        Ok(())
    })
}

fn stream_tree(
    root: &Path,
    entries: &[SourceEntry],
    prefix: &str,
    with_ancestors: bool,
    date: Option<u64>,
    sink: &mut dyn FnMut(Vec<u8>) -> Result<()>,
) -> Result<()> {
    const TARGET: u64 = 2 << 20;
    let mut groups: Vec<&[SourceEntry]> = Vec::new();
    let mut start = 0;
    let mut acc = 0u64;
    for (i, e) in entries.iter().enumerate() {
        acc += match e.kind {
            EntryKind::File { size, .. } => size + 512,
            _ => 512,
        };
        if acc >= TARGET {
            groups.push(&entries[start..=i]);
            start = i + 1;
            acc = 0;
        }
    }
    if start < entries.len() {
        groups.push(&entries[start..]);
    }
    let mut head = TarWriter::new(Vec::new());
    if with_ancestors {
        for d in ancestors(prefix) {
            head.dir(&d, 0o755)?;
        }
    }
    sink(take(head))?;
    let window = (rayon::current_num_threads() * 2).max(2);
    for win in groups.chunks(window) {
        let bodies: Vec<Result<Vec<u8>>> = win
            .par_iter()
            .map(|g| {
                let cap: u64 = g
                    .iter()
                    .map(|e| match e.kind {
                        EntryKind::File { size, .. } => size + 1024,
                        _ => 512,
                    })
                    .sum();
                let mut tw = TarWriter::new(Vec::with_capacity(cap as usize));
                let secs = date.unwrap_or(0);
                for e in g.iter() {
                    tw.set_mtime(secs, 0);
                    let dest = if prefix.is_empty() {
                        e.rel.clone()
                    } else {
                        format!("{prefix}/{}", e.rel)
                    };
                    match &e.kind {
                        EntryKind::Dir => tw.dir(&dest, 0o755)?,
                        EntryKind::Symlink(t) => tw.symlink(&dest, t)?,
                        EntryKind::Hardlink { target, exec } => {
                            let to = if prefix.is_empty() {
                                target.clone()
                            } else {
                                format!("{prefix}/{target}")
                            };
                            if date.is_some() {
                                let path = root.join(target);
                                let mut f = crate::dirs::open_regular(&path, false)
                                    .with_context(|| format!("opening {}", path.display()))?;
                                tw.set_mtime(secs, content_nanos(&mut f)?);
                            }
                            tw.hardlink_mode(&dest, &to, if *exec { 0o755 } else { 0o644 })?
                        }
                        EntryKind::File { size, exec } => {
                            let mut f = open_as_walked(&root.join(&e.rel), *size)?;
                            if date.is_some() {
                                tw.set_mtime(secs, content_nanos(&mut f)?);
                            }
                            tw.file_reader(&dest, if *exec { 0o755 } else { 0o644 }, *size, &mut f)?;
                        }
                    }
                }
                Ok(take(tw))
            })
            .collect();
        for b in bodies {
            sink(b?)?;
        }
    }
    Ok(())
}

fn open_as_walked(path: &Path, size: u64) -> Result<std::fs::File> {
    let file = crate::dirs::open_regular(path, false).with_context(|| format!("opening {}", path.display()))?;
    if file.metadata()?.len() != size {
        anyhow::bail!("{} changed while its layer was being built", path.display());
    }
    Ok(file)
}

fn content_nanos(file: &mut std::fs::File) -> Result<u32> {
    use std::io::Seek;
    let mut hasher = layerpack_store::HashingWriter::new(std::io::sink());
    std::io::copy(file, &mut hasher)?;
    file.rewind()?;
    let (hash, _, _) = hasher.finish();
    let head: [u8; 8] = hash.digest[..8].try_into()?;
    Ok((u64::from_be_bytes(head) % 1_000_000_000) as u32)
}

fn take(mut tw: TarWriter<Vec<u8>>) -> Vec<u8> {
    std::mem::take(tw.get_mut())
}

pub fn dir_layer(
    store: &Store,
    root: &Path,
    ignore: &Ignore,
    prefix: &str,
    comment: &str,
    opts: LayerOptions,
    date: Option<u64>,
) -> Result<Layer> {
    use std::io::Write;
    let entries = walk(root, ignore)?;
    let mut b = layer::LayerBuilder::new(store, comment, opts)?;
    stream_tree(root, &entries, prefix, true, date, &mut |bytes| {
        b.write_all(&bytes)?;
        Ok(())
    })?;
    b.finish()
}

pub fn drop_links_leaving(root: &Path) -> Result<usize> {
    let real = std::fs::canonicalize(root)?;
    let (mut stack, mut dropped) = (vec![real.clone()], 0);
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_symlink() && !std::fs::canonicalize(entry.path()).is_ok_and(|to| to.starts_with(&real)) {
                std::fs::remove_file(entry.path())?;
                dropped += 1;
            }
        }
    }
    Ok(dropped)
}

pub fn copy_tree(src: &Path, dst: &Path, ignore: &Ignore) -> Result<u64> {
    let entries = walk(src, ignore)?;
    std::fs::create_dir_all(dst)?;
    let mut bytes = 0;
    for e in &entries {
        if let EntryKind::Dir = e.kind {
            std::fs::create_dir_all(dst.join(&e.rel))?;
        }
    }
    let results: Vec<Result<u64>> = entries
        .par_iter()
        .map(|e| {
            let to: PathBuf = dst.join(&e.rel);
            match &e.kind {
                EntryKind::Dir => Ok(0),
                EntryKind::Symlink(t) => {
                    let _ = std::fs::remove_file(&to);
                    std::os::unix::fs::symlink(t, &to)?;
                    Ok(0)
                }
                EntryKind::File { size, .. } => {
                    std::fs::copy(src.join(&e.rel), &to)?;
                    Ok(*size)
                }
                EntryKind::Hardlink { .. } => Ok(0),
            }
        })
        .collect();
    for r in results {
        bytes += r?;
    }
    for e in &entries {
        if let EntryKind::Hardlink { target: first, .. } = &e.kind {
            let to = dst.join(&e.rel);
            let _ = std::fs::remove_file(&to);
            if std::fs::hard_link(dst.join(first), &to).is_err() {
                std::fs::copy(dst.join(first), &to)?;
            }
        }
    }
    layerpack_events::add_written(bytes);
    Ok(bytes)
}

/// Gives each file that is the same as in the previous build the time it had then. Cargo compares times, so without
/// this every crate of a workspace is compiled again. A file that changed keeps the time of its copy, now.
pub fn keep_times(root: &Path, list: &Path) -> Result<()> {
    let before: std::collections::HashMap<String, (String, u64)> = crate::run::open_in_cache(list)
        .ok()
        .and_then(|f| serde_json::from_reader(std::io::BufReader::new(f)).ok())
        .unwrap_or_default();
    let entries = walk(root, &Ignore::new(&[]))?;
    let after: std::collections::HashMap<String, (String, u64)> = entries
        .par_iter()
        .filter(|e| matches!(e.kind, EntryKind::File { .. }))
        .map(|e| {
            let path = root.join(&e.rel);
            let hash = layerpack_store::sha256_bytes(&std::fs::read(&path)?).hex();
            let nanos = |t: SystemTime| t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
            let time = match before.get(&e.rel) {
                Some((h, time)) if *h == hash => {
                    let file = std::fs::File::options().write(true).open(&path);
                    match file.and_then(|f| f.set_modified(UNIX_EPOCH + Duration::from_nanos(*time))) {
                        Ok(()) => *time,
                        Err(_) => nanos(std::fs::metadata(&path)?.modified()?),
                    }
                }
                _ => nanos(std::fs::metadata(&path)?.modified()?),
            };
            Ok((e.rel.clone(), (hash, time)))
        })
        .collect::<Result<_>>()?;
    std::io::Write::write_all(&mut crate::run::create_in_cache(list)?, &serde_json::to_vec(&after)?)?;
    Ok(())
}

pub fn stream_upper<W: std::io::Write>(
    upper: &Path,
    prefix: &str,
    include: &[String],
    exclude: &[String],
    out: &mut W,
) -> Result<()> {
    let named = |dir: &str| include.iter().any(|i| i == dir || i.starts_with(&format!("{dir}/")));
    let skip: Vec<&str> = [
        "proc",
        "dev",
        "sys",
        "etc/resolv.conf",
        "etc/hostname",
        "etc/hosts",
        "app",
        "tmp",
    ]
    .into_iter()
    .filter(|dir| !named(dir))
    .collect();
    stream_upper_but(upper, prefix, include, exclude, &skip, u64::MAX, out)
}

pub const VOLATILE: &[&str] = &["proc", "dev", "sys", "tmp", "run"];

pub fn stream_whole_upper<W: std::io::Write>(upper: &Path, max_entries: u64, out: &mut W) -> Result<()> {
    stream_upper_but(upper, "", &[], &[], VOLATILE, max_entries, out)
}

fn stream_upper_but<W: std::io::Write>(
    upper: &Path,
    prefix: &str,
    include: &[String],
    exclude: &[String],
    skip_always: &[&str],
    max_entries: u64,
    out: &mut W,
) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;
    let mut tw = TarWriter::new(out);
    for d in ancestors(prefix) {
        tw.dir(&d, 0o755)?;
    }
    fn opaque(p: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap_or_default();
        let mut buf = [0u8; 4];
        let n = unsafe {
            libc::lgetxattr(
                c.as_ptr(),
                c"trusted.overlay.opaque".as_ptr(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        n > 0 && buf[0] == b'y'
    }
    #[allow(clippy::too_many_arguments)]
    fn walk_upper<W: std::io::Write>(
        dir: &Path,
        rel: &str,
        tw: &mut TarWriter<W>,
        prefix: &str,
        include: &[String],
        exclude: &[String],
        skip: &[&str],
        max_entries: u64,
        inodes: &mut Inodes,
    ) -> Result<()> {
        let mut names: Vec<_> = std::fs::read_dir(dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name())
            .collect();
        names.sort();
        for n in names {
            let name = n.to_string_lossy().into_owned();
            let r = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if skip.contains(&r.as_str()) || exclude.iter().any(|e| r == *e || r.starts_with(&format!("{e}/"))) {
                continue;
            }
            let inside = include.is_empty()
                || include
                    .iter()
                    .any(|i| r == *i || r.starts_with(&format!("{i}/")) || i.starts_with(&format!("{r}/")));
            if !inside {
                continue;
            }
            if tw.entries() >= max_entries {
                anyhow::bail!("more than {max_entries} files");
            }
            let full = dir.join(&n);
            let meta = std::fs::symlink_metadata(&full)?;
            let ft = meta.file_type();
            let dest = if prefix.is_empty() {
                r.clone()
            } else {
                format!("{prefix}/{r}")
            };
            tw.set_owner(meta.uid(), meta.gid());
            if ft.is_char_device() && meta.rdev() == 0 {
                let parent = Path::new(&dest)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let wh = if parent.is_empty() {
                    format!(".wh.{name}")
                } else {
                    format!("{parent}/.wh.{name}")
                };
                tw.set_owner(0, 0);
                tw.file_bytes(&wh, 0o644, b"")?;
            } else if ft.is_dir() {
                tw.dir(&dest, meta.permissions().mode() & 0o7777)?;
                if opaque(&full) {
                    tw.set_owner(0, 0);
                    tw.file_bytes(&format!("{dest}/.wh..wh..opq"), 0o644, b"")?;
                }
                walk_upper(&full, &r, tw, prefix, include, exclude, skip, max_entries, inodes)?;
            } else if ft.is_symlink() {
                let t = std::fs::read_link(&full)?.to_string_lossy().into_owned();
                tw.symlink(&dest, &t)?;
            } else if ft.is_file() {
                if meta.nlink() > 1 {
                    if let Some(first) = inodes.get(&(meta.dev(), meta.ino())) {
                        tw.hardlink_mode(&dest, first, meta.permissions().mode() & 0o7777)?;
                        continue;
                    }
                    inodes.insert((meta.dev(), meta.ino()), dest.clone());
                }
                let mut f = std::fs::File::open(&full)?;
                tw.file_reader(&dest, meta.permissions().mode() & 0o7777, meta.size(), &mut f)?;
            }
        }
        Ok(())
    }
    let mut inodes = Inodes::new();
    walk_upper(
        upper,
        "",
        &mut tw,
        prefix,
        include,
        exclude,
        skip_always,
        max_entries,
        &mut inodes,
    )?;
    tw.set_owner(0, 0);
    Ok(())
}

#[cfg(test)]
mod hardlink_tests {
    use super::*;
    use layerpack_oci::tar::{Kind, TarReader};

    #[test]
    fn times_change_only_with_the_content() {
        let tmp = tempfile::tempdir().unwrap();
        let (app, list) = (tmp.path().join("app"), tmp.path().join("times"));
        std::fs::create_dir(&app).unwrap();
        for f in ["same.rs", "changed.rs"] {
            std::fs::write(app.join(f), "fn a() {}").unwrap();
        }
        let build = |name: &str| {
            let src = tmp.path().join(name);
            copy_tree(&app, &src, &Ignore::new(&[])).unwrap();
            keep_times(&src, &list).unwrap();
            let time = |f: &str| std::fs::metadata(src.join(f)).unwrap().modified().unwrap();
            (time("same.rs"), time("changed.rs"))
        };
        let first = build("1");
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(app.join("changed.rs"), "fn b() {}").unwrap();
        // Older than the last compilation, as in a checkout of a previous commit.
        let old = std::fs::File::options().write(true).open(app.join("changed.rs"));
        old.unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(1)).unwrap();
        let second = build("2");
        assert_eq!(second.0, first.0);
        assert!(second.1 > first.1);
    }

    fn times(tar: &[u8]) -> std::collections::BTreeMap<String, (u64, u32)> {
        let mut out = std::collections::BTreeMap::new();
        let (mut at, mut nanos) = (0, 0);
        while at < tar.len() {
            let header = &tar[at..at + 512];
            let text = |field: std::ops::Range<usize>| {
                let raw = String::from_utf8_lossy(&header[field]).into_owned();
                raw.trim_end_matches('\0').to_string()
            };
            let size = usize::from_str_radix(&text(124..136), 8).unwrap();
            if header[156] == b'x' {
                let record = String::from_utf8_lossy(&tar[at + 512..at + 512 + size]).into_owned();
                let (_, time) = record.trim_end().split_once(" mtime=").unwrap();
                nanos = time.split_once('.').unwrap().1.parse().unwrap();
            } else {
                let secs = u64::from_str_radix(&text(136..148), 8).unwrap();
                out.insert(text(0..100), (secs, std::mem::take(&mut nanos)));
            }
            at += 512 + size.next_multiple_of(512);
        }
        out
    }

    #[test]
    fn files_of_a_dated_tree_carry_the_date_and_a_fraction_that_follows_their_content() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("dist");
        std::fs::create_dir_all(root.join("assets")).unwrap();
        std::fs::write(root.join("index.html"), "<script src=/assets/a1.js>").unwrap();
        std::fs::write(root.join("assets/app.css"), "body{}").unwrap();
        std::fs::hard_link(root.join("assets/app.css"), root.join("assets/copy.css")).unwrap();
        let tar = |date: Option<u64>| {
            let entries = walk(&root, &Ignore::new(&[])).unwrap();
            let mut out = Vec::new();
            stream_tree(&root, &entries, "app/dist", true, date, &mut |bytes| {
                out.extend(bytes);
                Ok(())
            })
            .unwrap();
            out
        };
        assert!(times(&tar(None)).values().all(|time| *time == (0, 0)));
        let date = 1_766_000_000;
        let first = tar(Some(date));
        assert_eq!(first, tar(Some(date)));
        let before = times(&first);
        assert_eq!(before["app/dist/"], (0, 0));
        assert_eq!(before["app/dist/assets/"], (date, 0));
        let (html, css) = (before["app/dist/index.html"], before["app/dist/assets/app.css"]);
        assert_eq!((html.0, css.0), (date, date));
        assert!(html.1 != 0 && css.1 != 0 && html.1 != css.1);
        assert_eq!(before["app/dist/assets/copy.css"], css);
        std::fs::write(root.join("index.html"), "<script src=/assets/b2.js>").unwrap();
        let after = times(&tar(Some(date)));
        assert_eq!(after["app/dist/index.html"].0, date);
        assert_ne!(after["app/dist/index.html"].1, html.1);
        assert_eq!(after["app/dist/assets/app.css"], css);
        let later = times(&tar(Some(date + 60)));
        assert_eq!(
            later["app/dist/index.html"],
            (date + 60, after["app/dist/index.html"].1)
        );
    }

    #[test]
    fn hardlinks_are_stored_once() {
        let dir = std::env::temp_dir().join(format!("layerpack-hardlinks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("dri")).unwrap();
        std::fs::write(dir.join("dri/a.so"), vec![7u8; 100_000]).unwrap();
        std::fs::set_permissions(dir.join("dri/a.so"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::hard_link(dir.join("dri/a.so"), dir.join("dri/b.so")).unwrap();
        let entries = walk(&dir, &Ignore::new(&[])).unwrap();
        let mut out = Vec::new();
        stream_tree_into(&dir, &entries, "usr/lib", true, &mut out).unwrap();
        out.extend_from_slice(&[0u8; 1024]);
        let mut tr = TarReader::new(std::io::Cursor::new(out.clone()));
        let mut kinds = Vec::new();
        while let Some(e) = tr.next_entry().unwrap() {
            kinds.push((e.path.clone(), e.kind, e.link.clone()));
        }
        assert!(
            kinds
                .iter()
                .any(|(p, k, _)| p == "usr/lib/dri/a.so" && *k == Kind::File)
        );
        assert!(
            kinds
                .iter()
                .any(|(p, k, l)| p == "usr/lib/dri/b.so" && *k == Kind::Hardlink && l == "usr/lib/dri/a.so")
        );
        let mut tr = TarReader::new(std::io::Cursor::new(out.clone()));
        while let Some(e) = tr.next_entry().unwrap() {
            if e.kind == Kind::Hardlink {
                assert_eq!(e.mode & 0o777, 0o755);
            }
        }
        assert!(out.len() < 150_000);
        let copy = dir.with_extension("copy");
        copy_tree(&dir, &copy, &Ignore::new(&[])).unwrap();
        assert_eq!(std::fs::metadata(copy.join("dri/b.so")).unwrap().nlink(), 2);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&copy);
    }

    #[test]
    fn non_utf8_names_are_a_config_error() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!("layerpack-non-utf8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let bad = std::ffi::OsStr::from_bytes(b"caf\xff.txt");
        std::fs::write(dir.join("src").join(bad), b"x").unwrap();
        let err = walk(&dir, &Ignore::new(&[])).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains(r"src/caf\xFF.txt"), "{msg}");
        assert_eq!(crate::errors::classify(&err).exit_code(), 78);
        assert_eq!(walk(&dir, &Ignore::new(&["src".into()])).unwrap().len(), 0);
        assert_eq!(walk(&dir, &Ignore::new(&["src/*.txt".into()])).unwrap().len(), 1);
        std::fs::remove_file(dir.join("src").join(bad)).unwrap();
        std::os::unix::fs::symlink(bad, dir.join("src/link")).unwrap();
        let err = copy_tree(&dir, &dir.with_extension("copy"), &Ignore::new(&[])).unwrap_err();
        assert!(format!("{err:#}").contains("symlink target of"), "{err:#}");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(dir.with_extension("copy"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_that_leave_a_copy_are_dropped_and_the_rest_stay() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, outside) = (tmp.path().join("copy"), tmp.path().join("outside"));
        std::fs::create_dir_all(root.join("src/sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("tsconfig.json"), "{}").unwrap();
        std::fs::write(root.join("src/real.ts"), "x").unwrap();
        let link = |target: &str, at: &str| std::os::unix::fs::symlink(target, root.join(at)).unwrap();
        link(outside.join("tsconfig.json").to_str().unwrap(), "tsconfig.json");
        link("../../../outside/tsconfig.json", "src/sub/package.json");
        link(outside.to_str().unwrap(), "src/host");
        link("missing", "src/dangling");
        link("../real.ts", "src/sub/inner.ts");
        link("sub", "src/alias");
        assert_eq!(drop_links_leaving(&root).unwrap(), 4);
        for gone in ["tsconfig.json", "src/sub/package.json", "src/host", "src/dangling"] {
            assert!(std::fs::symlink_metadata(root.join(gone)).is_err(), "{gone}");
        }
        assert_eq!(std::fs::read(root.join("src/alias/inner.ts")).unwrap(), b"x");
        assert!(outside.join("tsconfig.json").exists());
    }

    #[test]
    fn a_file_swapped_after_the_walk_is_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, secret) = (tmp.path().join("root"), tmp.path().join("secret"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a"), "12345").unwrap();
        std::fs::write(&secret, "token").unwrap();
        let entries = walk(&root, &Ignore::new(&[])).unwrap();
        let mut out = Vec::new();
        stream_tree_into(&root, &entries, "app", true, &mut out).unwrap();
        assert!(out.windows(5).any(|w| w == b"12345"));
        std::fs::remove_file(root.join("a")).unwrap();
        std::os::unix::fs::symlink(&secret, root.join("a")).unwrap();
        let mut out = Vec::new();
        assert!(stream_tree_into(&root, &entries, "app", true, &mut out).is_err());
        assert!(!out.windows(5).any(|w| w == b"token"));
        std::fs::remove_file(root.join("a")).unwrap();
        let pipe = std::ffi::CString::new(root.join("a").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        assert!(stream_tree_into(&root, &entries, "app", true, &mut Vec::new()).is_err());
        std::fs::remove_file(root.join("a")).unwrap();
        std::fs::write(root.join("a"), "1234567").unwrap();
        let err = stream_tree_into(&root, &entries, "app", true, &mut Vec::new()).unwrap_err();
        assert!(format!("{err:#}").contains("changed while"), "{err:#}");
    }
}
