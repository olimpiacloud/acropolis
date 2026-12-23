pub mod bun;
pub mod go;
pub mod node;
pub mod npmpkg;
pub mod uv;
pub use layerpack_semver as semver_range;

use anyhow::{Context, Result, bail};
use layerpack_oci::tar::{Kind, TarReader};
use layerpack_store::nofollow::{Dir, DirCache};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Installed {
    pub name: String,
    pub version: String,
    pub root: PathBuf,
    pub bin_dir: PathBuf,
    pub archive: Option<layerpack_store::StoredBlob>,
}

pub struct ExtractStats {
    pub files: u64,
    pub bytes: u64,
}

fn clean_rel(path: &str, strip: usize) -> Option<String> {
    let rel: Vec<&str> = path
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .skip(strip)
        .collect();
    if rel.is_empty() || rel.contains(&"..") {
        return None;
    }
    Some(rel.join("/"))
}

pub fn check_spec(what: &str, spec: &str) -> Result<()> {
    let ok = spec.len() <= 64
        && spec.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && spec.bytes().all(|b| b.is_ascii_alphanumeric() || b".+!-".contains(&b))
        && !spec.contains("..");
    if !ok {
        bail!("invalid toolchain version {spec:?} for {what}");
    }
    Ok(())
}

pub fn extract_tar_filtered(
    reader: &mut dyn Read,
    dest: &Path,
    strip: usize,
    keep: &dyn Fn(&str) -> bool,
) -> Result<ExtractStats> {
    let dir = Dir::create(dest).with_context(|| format!("creating {}", dest.display()))?;
    extract_tar_into(reader, &dir, strip, keep)
}

pub fn extract_tar_into(
    reader: &mut dyn Read,
    dest: &Dir,
    strip: usize,
    keep: &dyn Fn(&str) -> bool,
) -> Result<ExtractStats> {
    let mut tr = TarReader::new(std::io::BufReader::with_capacity(256 * 1024, reader));
    let mut dirs = DirCache::new(dest);
    let mut stats = ExtractStats { files: 0, bytes: 0 };
    let mut buf = vec![0u8; 256 * 1024];
    let mut links: Vec<(String, String)> = Vec::new();
    while let Some(e) = tr.next_entry()? {
        let Some(rel) = clean_rel(&e.path, strip) else { continue };
        if !keep(&rel) {
            continue;
        }
        match e.kind {
            Kind::Dir => {
                dirs.dir(&rel).with_context(|| format!("creating {rel}"))?;
            }
            Kind::File => {
                let mode = if e.mode & 0o111 != 0 { 0o755 } else { 0o644 };
                let mut f = dirs
                    .parent_of(&rel)
                    .and_then(|(parent, name)| parent.create_file(name, mode))
                    .with_context(|| format!("creating {rel}"))?;
                let mut data = tr.data();
                loop {
                    let n = data.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    f.write_all(&buf[..n])?;
                    stats.bytes += n as u64;
                }
                stats.files += 1;
            }
            Kind::Symlink => {
                dirs.parent_of(&rel).with_context(|| format!("creating {rel}"))?;
                links.push((rel, e.link.clone()));
            }
            Kind::Hardlink => {
                let Some(target) = clean_rel(&e.link, strip) else {
                    continue;
                };
                dirs.parent_of(&rel).with_context(|| format!("creating {rel}"))?;
                if dest.hard_link(&target, &rel).is_err() {
                    let mut from = dest.open_file(&target).with_context(|| format!("linking {rel}"))?;
                    let mode = from.metadata()?.permissions().mode() & 0o777;
                    let mut to = dest
                        .create_file(&rel, mode)
                        .with_context(|| format!("creating {rel}"))?;
                    std::io::copy(&mut from, &mut to)?;
                }
            }
        }
    }
    for (rel, target) in links {
        dest.symlink(&target, &rel).with_context(|| format!("linking {rel}"))?;
    }
    layerpack_events::add_written(stats.bytes);
    Ok(stats)
}

/// npm metadata without `integrity` (packages published before 2017) still carries the sha1 `shasum`.
pub fn npm_dist_integrity(dist: &serde_json::Value) -> Result<layerpack_store::Integrity> {
    if let Some(sri) = dist["integrity"].as_str() {
        return Ok(layerpack_store::Integrity::parse_sri(sri)?);
    }
    match dist["shasum"].as_str() {
        Some(hex) => Ok(layerpack_store::Integrity::parse_hex(layerpack_store::Algo::Sha1, hex)?),
        None => bail!("registry metadata has neither integrity nor shasum"),
    }
}

pub fn parse_shasums(text: &str, file: &str) -> Result<layerpack_store::Integrity> {
    for line in text.lines() {
        let mut it = line.split_whitespace();
        if let (Some(hash), Some(name)) = (it.next(), it.next())
            && name.trim_start_matches('*') == file
        {
            return Ok(layerpack_store::Integrity::parse_hex(
                layerpack_store::Algo::Sha256,
                hash,
            )?);
        }
    }
    bail!("{file} not listed in checksums")
}

pub fn verify(blob: &layerpack_store::StoredBlob, expected: &layerpack_store::Integrity, what: &str) -> Result<()> {
    if &blob.sha256 != expected {
        let _ = std::fs::remove_file(&blob.path);
        bail!(
            "integrity mismatch for {what}: expected {}, got {}",
            expected.to_oci(),
            blob.sha256.to_oci()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use layerpack_oci::tar::TarWriter;

    #[test]
    fn hardlink_cannot_point_outside_dest() {
        let base = tempfile::tempdir().unwrap();
        let dest = base.path().join("dest");
        std::fs::write(base.path().join("secret"), b"s").unwrap();
        let mut tw = TarWriter::new(Vec::new());
        tw.file_bytes("pkg/ok", 0o644, b"y").unwrap();
        tw.hardlink("pkg/leak", "pkg/../secret").unwrap();
        tw.hardlink("pkg/same", "pkg/ok").unwrap();
        let data = tw.finish().unwrap();
        extract_tar_filtered(&mut std::io::Cursor::new(data), &dest, 1, &|_| true).unwrap();
        assert_eq!(std::fs::read(dest.join("same")).unwrap(), b"y");
        assert!(!dest.join("leak").exists());
    }

    #[test]
    fn extraction_never_writes_through_links_in_the_destination() {
        use std::os::unix::fs::symlink;
        let base = tempfile::tempdir().unwrap();
        let (dest, outside) = (base.path().join("dest"), base.path().join("outside"));
        std::fs::create_dir_all(dest.join("bin")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("tool"), b"old").unwrap();
        symlink(outside.join("tool"), dest.join("bin/tool")).unwrap();
        symlink(outside.join("new"), dest.join("bin/dangling")).unwrap();
        let mut tw = TarWriter::new(Vec::new());
        tw.file_bytes("pkg/bin/tool", 0o755, b"new").unwrap();
        tw.file_bytes("pkg/bin/dangling", 0o644, b"new").unwrap();
        tw.symlink("pkg/bin/alias", "tool").unwrap();
        tw.hardlink("pkg/lib/copy", "pkg/bin/tool").unwrap();
        let data = tw.finish().unwrap();
        let stats = extract_tar_filtered(&mut std::io::Cursor::new(&data), &dest, 1, &|_| true).unwrap();
        assert_eq!((stats.files, stats.bytes), (2, 6));
        assert_eq!(std::fs::read(outside.join("tool")).unwrap(), b"old");
        assert!(!outside.join("new").exists());
        assert!(std::fs::symlink_metadata(dest.join("bin/tool")).unwrap().is_file());
        assert_eq!(std::fs::read(dest.join("bin/alias")).unwrap(), b"new");
        assert_eq!(std::fs::read(dest.join("lib/copy")).unwrap(), b"new");
        let mode = std::fs::metadata(dest.join("bin/tool")).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111);

        std::fs::remove_dir_all(dest.join("lib")).unwrap();
        symlink(&outside, dest.join("lib")).unwrap();
        assert!(extract_tar_filtered(&mut std::io::Cursor::new(&data), &dest, 1, &|_| true).is_err());
        assert!(!outside.join("copy").exists());
        symlink(&outside, base.path().join("linked")).unwrap();
        assert!(
            extract_tar_filtered(
                &mut std::io::Cursor::new(&data),
                &base.path().join("linked"),
                1,
                &|_| true
            )
            .is_err()
        );
        assert!(!outside.join("bin").exists());
    }

    #[test]
    fn version_specs_are_plain_versions() {
        for ok in [
            "0.5.11",
            "1.80.0",
            "stable",
            "nightly-2026-01-02",
            "1.0+local",
            "1!2.0",
            "v22",
        ] {
            assert!(check_spec("uv", ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "../evilpkg",
            "..",
            "1..2",
            "0.5/x",
            "0.5?x=1",
            "0.5#f",
            " 0.5",
            "-1",
            ".5",
            "0.5%2f",
            "a_b",
        ] {
            let err = check_spec("uv", bad).unwrap_err().to_string();
            assert!(err.contains("invalid toolchain version"), "{bad}: {err}");
        }
        assert!(check_spec("uv", &"1".repeat(65)).is_err());
    }
}
