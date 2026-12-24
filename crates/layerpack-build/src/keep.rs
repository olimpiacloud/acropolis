use crate::ignore::Ignore;
use crate::source::{self, EntryKind};
use anyhow::{Context, Result};
use layerpack_oci::layer::{Compression, Layer, LayerBuilder, LayerOptions};
use layerpack_store::nofollow::{Dir, Kind};
use layerpack_store::{Algo, HashingReader, Store, sha256_bytes};
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub packed: u64,
    pub unpacked: u64,
    pub entries: u64,
}

pub(crate) const LIMITS: Limits = Limits {
    packed: 2 << 30,
    unpacked: layerpack_oci::unpack::MAX_UNPACKED,
    entries: layerpack_oci::unpack::MAX_ENTRIES,
};

const BLOB: LayerOptions = LayerOptions {
    compression: Compression::Zstd,
    level: 0,
    threads: 0,
};

struct Capped<'a> {
    layer: LayerBuilder<'a>,
    written: u64,
    limits: Limits,
}

impl std::io::Write for Capped<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.written += buf.len() as u64;
        if self.written > self.limits.unpacked {
            return Err(std::io::Error::other(format!(
                "more than {} bytes",
                self.limits.unpacked
            )));
        }
        let n = self.layer.write(buf)?;
        if self.layer.packed() > self.limits.packed {
            return Err(std::io::Error::other(format!(
                "more than {} bytes once packed",
                self.limits.packed
            )));
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.layer.flush()
    }
}

pub(crate) fn pack_upper(store: &Store, upper: &Path, comment: &str, limits: Limits) -> Result<Layer> {
    let mut out = Capped {
        layer: LayerBuilder::new(store, comment, BLOB)?,
        written: 0,
        limits,
    };
    source::stream_whole_upper(upper, limits.entries, &mut out)?;
    let layer = out.layer.finish()?;
    if layer.size > limits.packed {
        anyhow::bail!("more than {} bytes once packed", limits.packed);
    }
    Ok(layer)
}

pub(crate) struct StepInputs<'a> {
    pub image: &'a str,
    pub step: &'a str,
    pub env: &'a BTreeMap<String, String>,
    pub tools: &'a [String],
    pub under: &'a [String],
    pub week: Option<u64>,
}

fn field(text: &mut Vec<u8>, value: &str) {
    text.extend((value.len() as u64).to_le_bytes());
    text.extend(value.as_bytes());
}

fn list<'a>(text: &mut Vec<u8>, items: impl ExactSizeIterator<Item = &'a str>) {
    text.extend((items.len() as u64).to_le_bytes());
    for item in items {
        field(text, item);
    }
}

pub(crate) fn step_key(inputs: &StepInputs) -> String {
    let mut text = Vec::new();
    field(&mut text, "step v1");
    field(&mut text, env!("CARGO_PKG_VERSION"));
    field(&mut text, inputs.image);
    field(&mut text, inputs.step);
    text.extend((inputs.env.len() as u64).to_le_bytes());
    for (name, value) in inputs.env {
        field(&mut text, name);
        field(&mut text, value);
    }
    list(&mut text, inputs.tools.iter().map(String::as_str));
    list(&mut text, inputs.under.iter().map(String::as_str));
    field(&mut text, &inputs.week.map(|w| w.to_string()).unwrap_or_default());
    sha256_bytes(&text).hex()
}

fn merge_dir(from: &Dir, to: &Dir, at: &Path, files: &mut u64) -> Result<()> {
    if at.components().count() > 128 {
        anyhow::bail!("/app/{} is more than 128 folders deep", at.display());
    }
    let mut names = from.entries()?;
    names.sort();
    for name in names {
        let path = at.join(&name);
        let clash = |here: &str, there: &str| {
            anyhow::anyhow!(
                "/app/{} is a {here} in that step and a {there} in the app: rename one of them",
                path.display()
            )
        };
        let named = || format!("copying /app/{}", path.display());
        match (
            from.kind(&name).with_context(named)?,
            to.kind(&name).with_context(named)?,
        ) {
            (Some(Kind::Dir), Some(Kind::File)) => return Err(clash("folder", "file")),
            (Some(Kind::File), Some(Kind::Dir)) => return Err(clash("file", "folder")),
            (Some(Kind::Dir), _) => {
                let (inner, made) = (from.open_dir(&name), to.create_dir_all_replacing(&name));
                merge_dir(&inner.with_context(named)?, &made.with_context(named)?, &path, files)?
            }
            (Some(Kind::File), _) => {
                use std::os::unix::fs::PermissionsExt;
                let copy = || -> std::io::Result<u64> {
                    let mut file = from.open_file(&name)?;
                    let mode = file.metadata()?.permissions().mode() & 0o777;
                    std::io::copy(&mut file, &mut to.create_file(&name, mode)?)
                };
                copy().with_context(named)?;
                *files += 1;
            }
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn merge_app(upper: &Path, tree: &Path) -> Result<u64> {
    let upper = Dir::open(upper)?;
    if upper.kind("app")? != Some(Kind::Dir) {
        return Ok(0);
    }
    let mut files = 0;
    merge_dir(&upper.open_dir("app")?, &Dir::open(tree)?, Path::new(""), &mut files)?;
    Ok(files)
}

pub(crate) struct Files {
    pub digest: String,
    pub count: usize,
    pub bytes: u64,
}

fn copy_file(from: &Path, to: &Path, exec: bool) -> Result<(String, u64)> {
    let file = crate::dirs::open_regular(from, false).with_context(|| format!("opening {}", from.display()))?;
    let mut out = std::fs::File::options()
        .write(true)
        .create_new(true)
        .mode(if exec { 0o755 } else { 0o644 })
        .open(to)
        .with_context(|| format!("creating {}", to.display()))?;
    let mut hashed = HashingReader::new(file, Algo::Sha256);
    std::io::copy(&mut hashed, &mut out)?;
    let (digest, bytes, _) = hashed.finish();
    Ok((digest.hex(), bytes))
}

pub(crate) fn copy_files(app: &Path, to: &Path, ignore: &Ignore, include: &[String]) -> Result<Files> {
    let mut wanted = Ignore::default();
    for path in include {
        wanted.add(&format!("./{}", path.trim_start_matches("./").trim_start_matches('/')));
    }
    let whole = include.is_empty();
    let entries: Vec<_> = source::walk(app, ignore)?
        .into_iter()
        .filter(|e| whole || wanted.excluded(&e.rel))
        .collect();
    std::fs::create_dir_all(to)?;
    for e in &entries {
        let dir = match e.kind {
            EntryKind::Dir => Some(Path::new(&e.rel)),
            _ => Path::new(&e.rel).parent(),
        };
        if let Some(dir) = dir {
            std::fs::create_dir_all(to.join(dir))?;
        }
    }
    let copied: Vec<Result<(String, u64)>> = entries
        .par_iter()
        .map(|e| match &e.kind {
            EntryKind::Dir => Ok((String::new(), 0)),
            EntryKind::Symlink(target) => {
                std::os::unix::fs::symlink(target, to.join(&e.rel))?;
                Ok((target.clone(), 0))
            }
            EntryKind::File { exec, .. } | EntryKind::Hardlink { exec, .. } => {
                copy_file(&app.join(&e.rel), &to.join(&e.rel), *exec)
            }
        })
        .collect();
    let mut text = Vec::new();
    field(&mut text, "files v1");
    let (mut count, mut bytes) = (0, 0);
    for (e, copied) in entries.iter().zip(copied) {
        let (content, size) = copied?;
        let kind = match &e.kind {
            EntryKind::Dir => "dir",
            EntryKind::Symlink(_) => "link",
            EntryKind::File { exec: true, .. } | EntryKind::Hardlink { exec: true, .. } => "exec",
            EntryKind::File { .. } | EntryKind::Hardlink { .. } => "file",
        };
        count += usize::from(matches!(kind, "exec" | "file"));
        field(&mut text, kind);
        field(&mut text, &e.rel);
        field(&mut text, &content);
        bytes += size;
    }
    layerpack_events::add_written(bytes);
    Ok(Files {
        digest: sha256_bytes(&text).hex(),
        count,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(change: impl Fn(&mut BTreeMap<String, String>, &mut Vec<String>, &mut Vec<String>)) -> String {
        let mut env = BTreeMap::from([("TOKEN".to_string(), "one".to_string())]);
        let mut tools = vec!["bun=1.5.0".to_string()];
        let mut under = vec!["aaaa".to_string()];
        change(&mut env, &mut tools, &mut under);
        step_key(&StepInputs {
            image: "sha256:image",
            step: "hash of the command",
            env: &env,
            tools: &tools,
            under: &under,
            week: None,
        })
    }

    #[test]
    fn the_key_of_a_step_changes_with_each_thing_it_reads() {
        let same = key(|_, _, _| {});
        assert_eq!(same, key(|_, _, _| {}));
        assert_eq!(same.len(), 64);
        let changed = [
            key(|env, _, _| {
                env.insert("TOKEN".into(), "two".into());
            }),
            key(|env, _, _| {
                env.insert("OTHER".into(), String::new());
            }),
            key(|_, tools, _| tools[0] = "bun=1.5.1".into()),
            key(|_, _, under| under[0] = "bbbb".into()),
            key(|_, tools, under| {
                under.push(tools.remove(0));
            }),
        ];
        for (i, k) in changed.iter().enumerate() {
            assert_ne!(*k, same, "{i}");
            assert!(!changed[..i].contains(k), "{i}");
        }
        let env = BTreeMap::new();
        let with = |image: &str, step: &str, week| {
            step_key(&StepInputs {
                image,
                step,
                env: &env,
                tools: &[],
                under: &[],
                week,
            })
        };
        assert_ne!(with("a", "b", None), with("b", "a", None));
        assert_ne!(with("a", "b", None), with("ab", "", None));
        assert_ne!(with("a", "b", None), with("a", "b", Some(0)));
        assert_ne!(with("a", "b", Some(1)), with("a", "b", Some(2)));
    }

    #[test]
    fn declared_files_are_copied_and_named_by_their_content() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("app");
        std::fs::create_dir_all(app.join("scripts/deep")).unwrap();
        std::fs::create_dir_all(app.join("src")).unwrap();
        std::fs::create_dir_all(app.join(".git")).unwrap();
        std::fs::write(app.join("scripts/run.sh"), "echo one").unwrap();
        std::fs::write(app.join("scripts/deep/data.txt"), "data").unwrap();
        std::fs::write(app.join("src/main.ts"), "code").unwrap();
        std::fs::write(app.join(".git/HEAD"), "ref").unwrap();
        std::fs::write(app.join("secret.env"), "TOKEN=1").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", app.join("scripts/link")).unwrap();
        let copy = |name: &str, include: &[&str], exclude: &[&str]| {
            let include: Vec<String> = include.iter().map(|s| s.to_string()).collect();
            let exclude: Vec<String> = exclude.iter().map(|s| s.to_string()).collect();
            let to = tmp.path().join(name);
            let files = copy_files(&app, &to, &Ignore::new(&exclude), &include).unwrap();
            (files.digest, to)
        };
        let (scripts, to) = copy("a", &["./scripts"], &[]);
        assert_eq!(std::fs::read_to_string(to.join("scripts/run.sh")).unwrap(), "echo one");
        assert_eq!(
            std::fs::read_to_string(to.join("scripts/deep/data.txt")).unwrap(),
            "data"
        );
        assert_eq!(
            std::fs::read_link(to.join("scripts/link")).unwrap(),
            Path::new("/etc/passwd")
        );
        assert!(!to.join("src").exists() && !to.join("secret.env").exists());
        let (nested, to) = copy("nested", &["scripts/deep/data.txt"], &[]);
        assert!(to.join("scripts/deep/data.txt").is_file() && !to.join("scripts/run.sh").exists());
        assert_ne!(nested, scripts);
        let (whole, to) = copy("whole", &[], &["secret.env"]);
        assert!(to.join("src/main.ts").is_file() && to.join("scripts/run.sh").is_file());
        assert!(!to.join(".git").exists() && !to.join("secret.env").exists());
        assert_ne!(whole, scripts);

        std::fs::write(app.join("src/main.ts"), "other code").unwrap();
        assert_eq!(copy("b", &["scripts"], &[]).0, scripts);
        assert_ne!(copy("whole-b", &[], &["secret.env"]).0, whole);
        std::fs::write(app.join("scripts/run.sh"), "echo two").unwrap();
        let (edited, _) = copy("c", &["scripts"], &[]);
        assert_ne!(edited, scripts);
        std::fs::write(app.join("scripts/run.sh"), "echo one").unwrap();
        assert_eq!(copy("d", &["scripts"], &[]).0, scripts);
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(app.join("scripts/run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let (exec, to) = copy("e", &["scripts"], &[]);
        assert_ne!(exec, scripts);
        assert_eq!(
            std::fs::metadata(to.join("scripts/run.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        std::fs::rename(app.join("scripts/deep/data.txt"), app.join("scripts/deep/moved.txt")).unwrap();
        assert_ne!(copy("f", &["scripts"], &[]).0, exec);
    }

    #[test]
    fn a_step_gets_no_git_folder_it_did_not_declare() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("app");
        for dir in [
            ".git",
            ".layerpack",
            "scripts",
            "#notes",
            "!important",
            "routes/[id]",
            "routes/i",
        ] {
            std::fs::create_dir_all(app.join(dir)).unwrap();
            std::fs::write(app.join(dir).join("file"), dir).unwrap();
        }
        std::fs::write(app.join(".dockerignore"), "!.git\n!.layerpack\n").unwrap();
        let copy = |name: &str, include: &[&str]| {
            let include: Vec<String> = include.iter().map(|s| s.to_string()).collect();
            let to = tmp.path().join(name);
            let files = copy_files(&app, &to, &Ignore::load(&app, &[]).unwrap(), &include).unwrap();
            (files.digest, to)
        };
        let (declared, to) = copy("a", &["scripts"]);
        assert!(to.join("scripts/file").is_file());
        assert!(!to.join(".git").exists() && !to.join(".layerpack").exists());
        std::fs::write(app.join(".git/file"), "another commit").unwrap();
        assert_eq!(copy("b", &["scripts"]).0, declared);
        let (_, to) = copy("c", &["scripts", ".git"]);
        assert!(to.join(".git/file").is_file() && !to.join(".layerpack").exists());
        let (_, to) = copy("d", &[]);
        assert!(to.join(".git/file").is_file() && to.join("scripts/file").is_file());
        let (_, to) = copy("e", &["#notes", "/!important/"]);
        assert!(to.join("#notes/file").is_file() && to.join("!important/file").is_file());
        assert!(!to.join("scripts").exists() && !to.join(".git").exists());
        let (_, to) = copy("f", &["routes/\\[id]"]);
        assert!(to.join("routes/[id]/file").is_file() && !to.join("routes/i").exists());
    }

    #[test]
    fn what_a_step_left_in_the_app_is_copied_without_links_and_a_clash_names_its_path() {
        let tmp = tempfile::tempdir().unwrap();
        let (upper, tree, outside) = (
            tmp.path().join("upper"),
            tmp.path().join("tree"),
            tmp.path().join("outside"),
        );
        for dir in [
            upper.join("app/deep/er"),
            upper.join("app/public"),
            tree.join("public"),
            outside.clone(),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(upper.join("app/deep/er/file"), "deep").unwrap();
        std::fs::write(upper.join("app/public/logo.svg"), "logo").unwrap();
        std::fs::write(tree.join("public/index.html"), "page").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", upper.join("app/link")).unwrap();
        std::os::unix::fs::symlink(&outside, tree.join("deep")).unwrap();
        assert_eq!(merge_app(&upper, &tree).unwrap(), 2);
        assert_eq!(std::fs::read(tree.join("deep/er/file")).unwrap(), b"deep");
        assert_eq!(std::fs::read(tree.join("public/logo.svg")).unwrap(), b"logo");
        assert!(tree.join("public/index.html").is_file());
        assert!(std::fs::symlink_metadata(tree.join("link")).is_err());
        assert!(std::fs::symlink_metadata(tree.join("deep")).unwrap().is_dir());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);

        std::fs::create_dir(tree.join("config")).unwrap();
        std::fs::write(upper.join("app/config"), "a file").unwrap();
        let err = merge_app(&upper, &tree).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("/app/config is a file in that step and a folder in the app"),
            "{text}"
        );
        assert_eq!(crate::errors::classify(&err), crate::errors::ErrorClass::Config);
        std::fs::remove_file(upper.join("app/config")).unwrap();
        std::fs::write(tree.join("public/logo.svg/"), "").unwrap_err();
        std::fs::remove_file(tree.join("public/logo.svg")).unwrap();
        std::fs::write(tree.join("deep/er/file2"), "").unwrap();
        std::fs::create_dir(upper.join("app/deep/er/file2")).unwrap();
        let err = merge_app(&upper, &tree).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("/app/deep/er/file2 is a folder in that step and a file in the app"),
            "{text}"
        );
        assert_eq!(crate::errors::classify(&err), crate::errors::ErrorClass::Config);

        let gone = tmp.path().join("no-app");
        std::fs::create_dir(&gone).unwrap();
        std::os::unix::fs::symlink(&outside, gone.join("app")).unwrap();
        assert_eq!(merge_app(&gone, &tree).unwrap(), 0);
    }

    fn noise(len: usize) -> Vec<u8> {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }

    #[test]
    fn what_cannot_be_unpacked_later_is_not_packed() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join("store")).unwrap();
        let upper = tmp.path().join("upper");
        for dir in ["root", "tmp", "run", "proc", "dev", "sys", "etc"] {
            std::fs::create_dir_all(upper.join(dir)).unwrap();
        }
        std::fs::write(upper.join("root/noise"), noise(3 << 20)).unwrap();
        for file in ["etc/config", "tmp/left", "run/pid", "dev/left"] {
            std::fs::write(upper.join(file), file).unwrap();
        }
        let packed = pack_upper(&store, &upper, "step", LIMITS).unwrap();
        let unpacked = tmp.path().join("unpacked");
        let plain = layerpack_oci::unpack::open_layer(&packed.path, &packed.media_type).unwrap();
        layerpack_oci::unpack::unpack_for_overlay(plain, &unpacked).unwrap();
        assert_eq!(std::fs::read(unpacked.join("root/noise")).unwrap(), noise(3 << 20));
        assert_eq!(std::fs::read(unpacked.join("etc/config")).unwrap(), b"etc/config");
        for left_out in ["tmp", "run", "proc", "dev", "sys"] {
            assert!(!unpacked.join(left_out).exists(), "{left_out}");
        }
        let with = |limits: Limits| format!("{:#}", pack_upper(&store, &upper, "step", limits).unwrap_err());
        let entries = with(Limits { entries: 3, ..LIMITS });
        assert!(entries.contains("more than 3 files"), "{entries}");
        assert!(pack_upper(&store, &upper, "step", Limits { entries: 4, ..LIMITS }).is_ok());
        let unpacked = with(Limits {
            unpacked: 1 << 20,
            ..LIMITS
        });
        assert!(unpacked.contains("more than 1048576 bytes"), "{unpacked}");
        let packed = with(Limits {
            packed: 1 << 20,
            ..LIMITS
        });
        assert!(packed.contains("once packed"), "{packed}");
    }
}
