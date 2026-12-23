use crate::Installed;
use anyhow::{Context, Result, anyhow, bail};
use layerpack_fetch::Fetcher;
use layerpack_store::{Algo, Integrity};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub struct UvRelease {
    pub version: String,
    pub url: String,
    pub sha256: Integrity,
}

fn wheel_tag() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "manylinux_2_17_aarch64",
        _ => "manylinux_2_17_x86_64",
    }
}

const MAX_WHEEL: u64 = 256 << 20;
const MAX_WHEEL_ENTRY: u64 = 256 << 20;
const MAX_WHEEL_UNPACKED: u64 = 512 << 20;

fn metadata_url(spec: &str) -> Result<String> {
    let spec = spec.trim();
    if spec.is_empty() || spec == "latest" {
        return Ok("https://pypi.org/pypi/uv/json".to_string());
    }
    crate::check_spec("uv", spec)?;
    Ok(format!("https://pypi.org/pypi/uv/{spec}/json"))
}

fn release_from(v: &serde_json::Value) -> Result<UvRelease> {
    let name = v["info"]["name"].as_str().unwrap_or("");
    if name != "uv" {
        bail!("PyPI answered with the project {name:?} instead of uv");
    }
    let version = v["info"]["version"]
        .as_str()
        .ok_or_else(|| anyhow!("no uv version"))?
        .to_string();
    crate::check_spec("uv", &version)?;
    let files = v["urls"].as_array().cloned().unwrap_or_default();
    let tag = wheel_tag();
    let f = files
        .iter()
        .find(|f| {
            f["filename"]
                .as_str()
                .map(|n| n.contains(tag) && n.ends_with(".whl"))
                .unwrap_or(false)
        })
        .ok_or_else(|| anyhow!("uv {version} has no {tag} wheel"))?;
    Ok(UvRelease {
        version,
        url: f["url"].as_str().unwrap_or("").to_string(),
        sha256: Integrity::parse_hex(Algo::Sha256, f["digests"]["sha256"].as_str().unwrap_or(""))?,
    })
}

pub async fn resolve(fetcher: &Fetcher, spec: &str) -> Result<UvRelease> {
    let url = metadata_url(spec)?;
    let v: serde_json::Value = fetcher
        .json(&url)
        .await
        .context("fetching uv release metadata from PyPI")?;
    release_from(&v)
}

fn unpack_wheel(data: &[u8], bin: &Path) -> Result<usize> {
    let entries = layerpack_gomod::zip::entries(data)?;
    if entries.iter().map(|e| e.size).sum::<u64>() > MAX_WHEEL_UNPACKED {
        bail!("uv wheel unpacks to more than {} MB", MAX_WHEEL_UNPACKED >> 20);
    }
    std::fs::create_dir_all(bin)?;
    let mut found = 0;
    for e in &entries {
        let name = e.name.rsplit('/').next().unwrap_or("");
        if e.name.contains(".data/scripts/") && (name == "uv" || name == "uvx") {
            if e.size > MAX_WHEEL_ENTRY {
                bail!("{name} in the uv wheel is larger than {} MB", MAX_WHEEL_ENTRY >> 20);
            }
            let bytes = e.read_all()?;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o755)
                .open(bin.join(name))?;
            f.write_all(&bytes)?;
            found += 1;
        }
    }
    if found == 0 {
        bail!("uv wheel has no binaries");
    }
    Ok(found)
}

pub async fn install(fetcher: &Fetcher, release: &UvRelease, dest: &Path) -> Result<Installed> {
    let blob = fetcher
        .blob_capped("uv wheel", &release.url, Some(release.sha256.clone()), MAX_WHEEL)
        .await?;
    if blob.size > MAX_WHEEL {
        bail!("uv wheel is larger than {} MB", MAX_WHEEL >> 20);
    }
    // Inflating the ~40 MB binary is CPU and disk work: keep it off the async workers.
    let (path, bin) = (blob.path.clone(), dest.join("bin"));
    let bin = tokio::task::spawn_blocking(move || -> Result<_> {
        unpack_wheel(&std::fs::read(&path)?, &bin)?;
        Ok(bin)
    })
    .await??;
    Ok(Installed {
        name: "uv".into(),
        version: release.version.clone(),
        root: dest.to_path_buf(),
        bin_dir: bin,
        archive: Some(blob),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zip(entries: &[(&str, u16, &[u8], u32)]) -> Vec<u8> {
        let (mut out, mut cd) = (Vec::new(), Vec::new());
        for (name, method, data, size) in entries {
            let off = out.len() as u32;
            out.extend_from_slice(&0x04034b50u32.to_le_bytes());
            out.extend_from_slice(&[0u8; 22]);
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&[0u8; 2]);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);
            let mut h = [0u8; 46];
            h[0..4].copy_from_slice(&0x02014b50u32.to_le_bytes());
            h[10..12].copy_from_slice(&method.to_le_bytes());
            h[20..24].copy_from_slice(&(data.len() as u32).to_le_bytes());
            h[24..28].copy_from_slice(&size.to_le_bytes());
            h[28..30].copy_from_slice(&(name.len() as u16).to_le_bytes());
            h[42..46].copy_from_slice(&off.to_le_bytes());
            cd.extend_from_slice(&h);
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_off = out.len() as u32;
        out.extend_from_slice(&cd);
        let mut eocd = [0u8; 22];
        eocd[0..4].copy_from_slice(&0x06054b50u32.to_le_bytes());
        eocd[10..12].copy_from_slice(&(entries.len() as u16).to_le_bytes());
        eocd[16..20].copy_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&eocd);
        out
    }

    #[test]
    fn the_version_spec_cannot_change_the_pypi_project() {
        assert_eq!(metadata_url("").unwrap(), "https://pypi.org/pypi/uv/json");
        assert_eq!(metadata_url(" latest ").unwrap(), "https://pypi.org/pypi/uv/json");
        assert_eq!(metadata_url("0.5.11").unwrap(), "https://pypi.org/pypi/uv/0.5.11/json");
        for bad in [
            "../evilpkg",
            "../evilpkg/0.9.99",
            "0.5.11/../../evilpkg",
            "0.5?x",
            "0.5#",
        ] {
            assert!(metadata_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_pypi_answer_must_be_the_uv_project() {
        let file = format!("uv-0.5.11-py3-none-{}.whl", wheel_tag());
        let answer = |name: &str, version: &str| {
            serde_json::json!({
                "info": {"name": name, "version": version},
                "urls": [{"filename": file, "url": "https://files.pythonhosted.org/x.whl", "digests": {"sha256": "0".repeat(64)}}],
            })
        };
        assert_eq!(release_from(&answer("uv", "0.5.11")).unwrap().version, "0.5.11");
        assert!(release_from(&answer("evilpkg", "0.5.11")).is_err());
        assert!(release_from(&answer("uv", "../../node-22.0.0")).is_err());
        assert!(release_from(&serde_json::json!({})).is_err());
    }

    #[test]
    fn wheels_are_capped_in_total_and_per_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        let good = zip(&[
            ("uv-1.data/scripts/uv", 0, b"#!uv", 4),
            ("uv-1.dist-info/METADATA", 0, b"m", 1),
        ]);
        assert_eq!(unpack_wheel(&good, &bin).unwrap(), 1);
        assert_eq!(std::fs::read(bin.join("uv")).unwrap(), b"#!uv");
        let entry = zip(&[("uv-1.data/scripts/uv", 8, b"", (MAX_WHEEL_ENTRY + 1) as u32)]);
        let err = unpack_wheel(&entry, &tmp.path().join("entry")).unwrap_err();
        assert!(err.to_string().contains("larger than"), "{err}");
        let total = zip(&[
            ("uv-1.data/scripts/uv", 0, b"#!uv", 4),
            ("a", 8, b"", (MAX_WHEEL_ENTRY - 1) as u32),
            ("b", 8, b"", (MAX_WHEEL_ENTRY - 1) as u32),
            ("c", 8, b"", 16),
        ]);
        let err = unpack_wheel(&total, &tmp.path().join("total")).unwrap_err();
        assert!(err.to_string().contains("unpacks to more than"), "{err}");
        assert!(!tmp.path().join("total/uv").exists());
    }
}
