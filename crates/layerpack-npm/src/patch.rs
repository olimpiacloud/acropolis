use crate::install::Inside;
use anyhow::{Context, Result, anyhow, bail};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

struct Hunk {
    old_start: usize,
    old: Vec<String>,
    new: Vec<String>,
    new_no_eol: bool,
}

struct FilePatch {
    old_path: Option<String>,
    new_path: Option<String>,
    hunks: Vec<Hunk>,
}

fn strip_prefix(p: &str) -> Option<String> {
    let p = p.split('\t').next().unwrap_or(p).trim();
    if p == "/dev/null" {
        return None;
    }
    let p = p.strip_prefix("a/").or_else(|| p.strip_prefix("b/")).unwrap_or(p);
    Some(p.to_string())
}

fn parse(diff: &str) -> Result<Vec<FilePatch>> {
    let lines: Vec<&str> = diff.split('\n').collect();
    let mut out: Vec<FilePatch> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some(old) = line.strip_prefix("--- ") {
            let new = lines
                .get(i + 1)
                .and_then(|l| l.strip_prefix("+++ "))
                .ok_or_else(|| anyhow!("patch: `---` without `+++` at line {}", i + 1))?;
            out.push(FilePatch {
                old_path: strip_prefix(old),
                new_path: strip_prefix(new),
                hunks: Vec::new(),
            });
            i += 2;
            continue;
        }
        if let Some(rest) = line.strip_prefix("@@ ") {
            let file = out
                .last_mut()
                .ok_or_else(|| anyhow!("patch: hunk before any file header"))?;
            let ranges = rest.split(" @@").next().unwrap_or("");
            let mut parts = ranges.split_whitespace();
            let old_range = parts
                .next()
                .and_then(|r| r.strip_prefix('-'))
                .ok_or_else(|| anyhow!("patch: bad hunk header {line:?}"))?;
            let new_range = parts
                .next()
                .and_then(|r| r.strip_prefix('+'))
                .ok_or_else(|| anyhow!("patch: bad hunk header {line:?}"))?;
            let count = |r: &str| -> Result<(usize, usize)> {
                let mut it = r.split(',');
                let start = it.next().unwrap_or("0").parse::<usize>()?;
                let len = it.next().map(|n| n.parse::<usize>()).transpose()?.unwrap_or(1);
                Ok((start, len))
            };
            let (old_start, old_len) = count(old_range)?;
            let (_, new_len) = count(new_range)?;
            let mut hunk = Hunk {
                old_start,
                old: Vec::new(),
                new: Vec::new(),
                new_no_eol: false,
            };
            i += 1;
            let mut last = ' ';
            while i < lines.len()
                && (hunk.old.len() < old_len || hunk.new.len() < new_len || lines[i].starts_with('\\'))
            {
                let l = lines[i];
                match l.chars().next() {
                    Some(' ') => {
                        hunk.old.push(l[1..].to_string());
                        hunk.new.push(l[1..].to_string());
                        last = ' ';
                    }
                    Some('-') => {
                        hunk.old.push(l[1..].to_string());
                        last = '-';
                    }
                    Some('+') => {
                        hunk.new.push(l[1..].to_string());
                        last = '+';
                    }
                    Some('\\') => {
                        if last != '-' {
                            hunk.new_no_eol = true;
                        }
                    }
                    None => {
                        hunk.old.push(String::new());
                        hunk.new.push(String::new());
                        last = ' ';
                    }
                    _ => bail!("patch: unexpected line {:?} in hunk", l),
                }
                i += 1;
            }
            file.hunks.push(hunk);
            continue;
        }
        i += 1;
    }
    Ok(out)
}

fn find(lines: &[String], want: &[String], hint: usize) -> Option<usize> {
    let hint = hint.min(lines.len());
    let fits = |pos: usize| lines.get(pos..).is_some_and(|rest| rest.starts_with(want));
    if want.is_empty() {
        return Some(hint);
    }
    for delta in 0..=lines.len() {
        if hint >= delta && fits(hint - delta) {
            return Some(hint - delta);
        }
        if fits(hint + delta) {
            return Some(hint + delta);
        }
        if hint < delta && hint + delta > lines.len() {
            break;
        }
    }
    None
}

fn hint(old_start: usize, offset: isize) -> usize {
    let start = old_start.max(1) - 1;
    if offset >= 0 {
        start.saturating_add(offset.unsigned_abs())
    } else {
        start.saturating_sub(offset.unsigned_abs())
    }
}

fn split(rel: &str) -> (&Path, &str) {
    let (dir, name) = rel.rsplit_once('/').unwrap_or(("", rel));
    (Path::new(dir), name)
}

fn checked<'a>(inside: &Inside, root: &Path, rel: &'a str) -> Result<(&'a Path, &'a str)> {
    let (dir, name) = split(rel);
    let parent = root.join(dir);
    if parent.exists() && !inside.contains(&parent) {
        bail!("patch: {rel} resolves outside the package directory");
    }
    Ok((dir, name))
}

fn apply_file(inside: &Inside, root: &Path, f: &FilePatch) -> Result<()> {
    for p in [&f.old_path, &f.new_path].into_iter().flatten() {
        if p.starts_with('/') || p.contains('\0') || p.split('/').any(|c| c == "..") {
            bail!("patch touches unsafe path {p:?}");
        }
    }
    let Some(target) = f.new_path.as_ref().or(f.old_path.as_ref()) else {
        return Ok(());
    };
    let (dir, name) = checked(inside, root, target)?;
    if f.new_path.is_none() {
        if let Ok(parent) = inside.existing_dir(dir) {
            let _ = parent.remove_file(name);
        }
        return Ok(());
    }
    let (source, mode) = match &f.old_path {
        Some(old) => {
            let (old_dir, old_name) = checked(inside, root, old)?;
            let mut file = inside
                .existing_dir(old_dir)
                .and_then(|parent| Ok(parent.open_file(old_name)?))
                .with_context(|| format!("patch: reading {old}"))?;
            let mode = file.metadata()?.permissions().mode() & 0o777;
            let mut text = String::new();
            file.read_to_string(&mut text)
                .with_context(|| format!("patch: reading {old}"))?;
            (text, mode)
        }
        None => (String::new(), 0o644),
    };
    let had_eol = source.ends_with('\n');
    let mut lines: Vec<String> = source.split('\n').map(|s| s.to_string()).collect();
    if had_eol || source.is_empty() {
        lines.pop();
    }
    let mut offset: isize = 0;
    let mut no_eol = !had_eol && !source.is_empty();
    for h in &f.hunks {
        let pos = find(&lines, &h.old, hint(h.old_start, offset))
            .ok_or_else(|| anyhow!("patch: hunk at line {} does not apply to {target}", h.old_start))?;
        lines.splice(pos..pos + h.old.len(), h.new.iter().cloned());
        offset += h.new.len() as isize - h.old.len() as isize;
        if pos + h.new.len() == lines.len() {
            no_eol = h.new_no_eol;
        }
    }
    let mut text = lines.join("\n");
    if !no_eol && !lines.is_empty() {
        text.push('\n');
    }
    let parent = inside.dir(dir)?;
    if let Some(old) = &f.old_path
        && old != target
    {
        let (old_dir, old_name) = split(old);
        if let Ok(old_parent) = inside.existing_dir(old_dir) {
            let _ = old_parent.remove_file(old_name);
        }
    }
    parent
        .write(name, text.as_bytes(), mode)
        .with_context(|| format!("patch: writing {target}"))?;
    Ok(())
}

pub fn apply(diff: &str, root: &Path) -> Result<usize> {
    let files = parse(diff)?;
    let inside = Inside::new(root)?;
    for f in &files {
        apply_file(&inside, root, f)?;
    }
    Ok(files.len())
}

/// patch-package writes paths from the app's root (`a/node_modules/name/file`): makes them start at the package.
pub fn relative_to_package(diff: &str, name: &str) -> String {
    let dir = format!("node_modules/{name}/");
    diff.split('\n')
        .map(|line| match (line.get(..6), line.rfind(&dir)) {
            (Some("--- a/" | "+++ b/"), Some(i)) => format!("{}{}", &line[..6], &line[i + dir.len()..]),
            _ => line.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn targets(spec: &str) -> (String, Option<String>) {
    let at = spec.rfind('@').filter(|&i| i > 0);
    match at {
        Some(i) => (spec[..i].to_string(), Some(spec[i + 1..].to_string())),
        None => (spec.to_string(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_package_paths_start_at_the_package() {
        let diff = "--- a/node_modules/a/node_modules/@s/b/x.js\n+++ b/node_modules/a/node_modules/@s/b/x.js\n-- node_modules/@s/b/";
        assert_eq!(
            relative_to_package(diff, "@s/b"),
            "--- a/x.js\n+++ b/x.js\n-- node_modules/@s/b/"
        );
        assert_eq!(
            relative_to_package("--- a/x.js\n+++ b/x.js", "b"),
            "--- a/x.js\n+++ b/x.js"
        );
    }

    #[test]
    fn applies_git_style_patches() {
        let dir = std::env::temp_dir().join(format!("layerpack-patch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("dist")).unwrap();
        let body: String = (1..=30).map(|i| format!("line {i}\n")).collect();
        std::fs::write(
            dir.join("dist/index.js"),
            body.replace("line 20\n", "defaultValue: x,\n"),
        )
        .unwrap();
        let diff = "diff --git a/dist/index.js b/dist/index.js\nindex 1..2 100644\n--- a/dist/index.js\n+++ b/dist/index.js\n@@ -17,7 +17,7 @@ ctx\n line 17\n line 18\n line 19\n-defaultValue: x,\n+value: x ?? \"\",\n line 21\n line 22\n line 23\ndiff --git a/new.txt b/new.txt\nnew file mode 100644\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+hello\n\\ No newline at end of file\n";
        assert_eq!(apply(diff, &dir).unwrap(), 2);
        let out = std::fs::read_to_string(dir.join("dist/index.js")).unwrap();
        assert!(out.contains("value: x ?? \"\",\nline 21"));
        assert!(!out.contains("defaultValue"));
        assert!(out.ends_with("line 30\n"));
        assert_eq!(std::fs::read_to_string(dir.join("new.txt")).unwrap(), "hello");
        assert!(apply("--- a/../x\n+++ b/../x\n@@ -1 +1 @@\n-a\n+b\n", &dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn huge_line_numbers_are_only_a_hint() {
        let dir = std::env::temp_dir().join(format!("layerpack-patch-huge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for start in ["9223372036854775807", "9223372036854775808", "18446744073709551615"] {
            std::fs::write(dir.join("f"), "keep\na\nb\n").unwrap();
            let diff = format!(
                "--- a/f\n+++ b/f\n@@ -1 +1,3 @@\n keep\n+one\n+two\n@@ -{start},1 +{start},1 @@\n-a\n+A\n@@ -{start} +{start} @@\n-b\n+B\n"
            );
            assert_eq!(apply(&diff, &dir).unwrap(), 1, "{start}");
            assert_eq!(
                std::fs::read_to_string(dir.join("f")).unwrap(),
                "keep\none\ntwo\nA\nB\n"
            );
        }
        assert!(apply("--- a/f\n+++ b/f\n@@ -18446744073709551616 +1 @@\n-a\n+b\n", &dir).is_err());
        assert_eq!(hint(usize::MAX, isize::MAX), usize::MAX);
        assert_eq!(hint(0, isize::MIN), 0);
        assert_eq!(find(&["a".to_string()], &["a".to_string()], usize::MAX), Some(0));
        assert_eq!(find(&[], &[], usize::MAX), Some(0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stays_inside_package_and_keeps_mode() {
        let base = std::env::temp_dir().join(format!("layerpack-patch-escape-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let pkg = base.join("pkg");
        let outside = base.join("outside");
        std::fs::create_dir_all(pkg.join("bin")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), "a\n").unwrap();
        std::os::unix::fs::symlink(&outside, pkg.join("evil")).unwrap();
        assert!(apply("--- /dev/null\n+++ b/evil/cron\n@@ -0,0 +1 @@\n+pwned\n", &pkg).is_err());
        assert!(!outside.join("cron").exists());
        assert!(apply("--- a/evil/secret\n+++ b/leak\n@@ -1 +1 @@\n-a\n+a\n", &pkg).is_err());
        assert!(!pkg.join("leak").exists());
        std::fs::write(pkg.join("bin/cli.js"), "old\n").unwrap();
        std::fs::set_permissions(pkg.join("bin/cli.js"), std::fs::Permissions::from_mode(0o755)).unwrap();
        apply("--- a/bin/cli.js\n+++ b/bin/cli.js\n@@ -1 +1 @@\n-old\n+new\n", &pkg).unwrap();
        assert_eq!(std::fs::read_to_string(pkg.join("bin/cli.js")).unwrap(), "new\n");
        assert_eq!(
            std::fs::metadata(pkg.join("bin/cli.js")).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn package_specs() {
        assert_eq!(
            targets("@radix-ui/react-select@2.3.2"),
            ("@radix-ui/react-select".into(), Some("2.3.2".into()))
        );
        assert_eq!(targets("lodash"), ("lodash".into(), None));
        assert_eq!(targets("@scope/pkg"), ("@scope/pkg".into(), None));
    }
}
