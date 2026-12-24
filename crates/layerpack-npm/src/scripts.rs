use crate::install::{Inside, InstallPackage, InstallPlan};
use layerpack_store::nofollow::{MAX_FILE, Root};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Policy {
    All,
    None,
    Only(Vec<String>),
    /// Every package except these (`!a,!b`).
    Except(Vec<String>),
}

impl Policy {
    pub fn allows(&self, name: &str) -> bool {
        match self {
            Policy::All => true,
            Policy::None => false,
            Policy::Only(list) => list.iter().any(|n| n == name),
            Policy::Except(list) => !list.iter().any(|n| n == name),
        }
    }

    pub fn parse(s: &str) -> Policy {
        match s.trim() {
            "" | "all" | "true" => Policy::All,
            "none" | "false" | "off" => Policy::None,
            other => {
                let names = other.split(',').map(|x| x.trim()).filter(|x| !x.is_empty());
                if other.starts_with('!') {
                    Policy::Except(names.map(|x| x.trim_start_matches('!').to_string()).collect())
                } else {
                    Policy::Only(names.map(|x| x.to_string()).collect())
                }
            }
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Policy::All => "all".into(),
            Policy::None => "none".into(),
            Policy::Only(v) => v.join(","),
            Policy::Except(v) => v.iter().map(|n| format!("!{n}")).collect::<Vec<_>>().join(","),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ScriptJob {
    pub path: String,
    pub name: String,
    pub commands: Vec<(String, String)>,
}

pub fn lifecycle_jobs(plan: &InstallPlan, root: &Path, policy: &Policy) -> Vec<ScriptJob> {
    let mut pkgs: Vec<&InstallPackage> = plan.packages.iter().collect();
    pkgs.sort_by(|a, b| {
        let da = a.path.matches("node_modules/").count();
        let db = b.path.matches("node_modules/").count();
        db.cmp(&da).then(a.path.cmp(&b.path))
    });
    let mut out = Vec::new();
    let Ok(inside) = Inside::new(root) else {
        return out;
    };
    for p in pkgs {
        if !policy.allows(&p.name) {
            continue;
        }
        let Ok(dir) = inside.existing_dir(Path::new(&p.path)) else {
            continue;
        };
        let Ok(text) = dir.read_capped("package.json", MAX_FILE) else {
            continue;
        };
        let Ok(pj) = serde_json::from_slice::<Value>(&text) else {
            continue;
        };
        let scripts: BTreeMap<String, String> = pj
            .get("scripts")
            .and_then(|s| s.as_object())
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        let mut commands = Vec::new();
        for stage in ["preinstall", "install", "postinstall"] {
            if let Some(c) = scripts.get(stage).filter(|c| !c.trim().is_empty()) {
                commands.push((stage.to_string(), c.clone()));
            }
        }
        if !scripts.contains_key("install")
            && !scripts.contains_key("preinstall")
            && dir.is_file("binding.gyp").unwrap_or(false)
        {
            commands.insert(0, ("install".to_string(), "node-gyp rebuild".to_string()));
        }
        if !commands.is_empty() {
            out.push(ScriptJob {
                path: p.path.clone(),
                name: p.name.clone(),
                commands,
            });
        }
    }
    out
}

pub fn policy_for(
    manager: &str,
    app_root: &Path,
    package_json: &Value,
    override_: Option<&str>,
) -> anyhow::Result<Policy> {
    if let Some(o) = override_ {
        return Ok(Policy::parse(o));
    }
    Ok(match manager {
        "pnpm" => pnpm_policy(app_root, package_json)?,
        "bun" => {
            let mut list: Vec<String> = package_json
                .get("trustedDependencies")
                .and_then(|o| o.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
                .unwrap_or_default();
            list.extend(BUN_DEFAULT_TRUSTED.iter().map(|s| s.to_string()));
            Policy::Only(list)
        }
        _ => Policy::All,
    })
}

/// pnpm's dependency build rules, from `package.json#pnpm` or `pnpm-workspace.yaml`. Without an allow or deny
/// list pnpm >= 10 builds nothing and older versions build everything. The version comes from `packageManager`
/// only: lockfile 9.0 is written by pnpm 9, 10 and 11, and Railpack installs pnpm 9 for it.
fn pnpm_policy(app_root: &Path, package_json: &Value) -> anyhow::Result<Policy> {
    use anyhow::Context;
    let workspace: Value = match Root::open(app_root).and_then(|app| app.read_to_string("pnpm-workspace.yaml")) {
        Ok(text) => serde_norway::from_str(&text).unwrap_or_default(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Null,
        Err(e) => {
            return Err(e).context(
                "pnpm-workspace.yaml cannot be read, and it may say which install scripts are allowed to run",
            );
        }
    };
    let setting = |key: &str| {
        package_json
            .get("pnpm")
            .and_then(|p| p.get(key))
            .or_else(|| workspace.get(key))
    };
    let names = |key: &str| {
        setting(key).and_then(|v| v.as_array()).map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect::<Vec<_>>()
        })
    };
    if setting("dangerouslyAllowAllBuilds").and_then(|v| v.as_bool()) == Some(true) {
        return Ok(Policy::All);
    }
    if let Some(only) = names("onlyBuiltDependencies") {
        return Ok(Policy::Only(only));
    }
    if let Some(mut never) = names("neverBuiltDependencies") {
        never.extend(names("ignoredBuiltDependencies").unwrap_or_default());
        return Ok(if never.is_empty() {
            Policy::All
        } else {
            Policy::Except(never)
        });
    }
    let major = package_json
        .get("packageManager")
        .and_then(|v| v.as_str())
        .and_then(|s| s.strip_prefix("pnpm@"))
        .and_then(|v| v.split('.').next()?.parse::<u64>().ok());
    Ok(if major.is_some_and(|m| m >= 10) {
        Policy::None
    } else {
        Policy::All
    })
}

pub const BUN_DEFAULT_TRUSTED: &[&str] = &[
    "@biomejs/biome",
    "@prisma/client",
    "@prisma/engines",
    "@swc/core",
    "bcrypt",
    "better-sqlite3",
    "canvas",
    "esbuild",
    "node-sass",
    "prisma",
    "puppeteer",
    "sharp",
    "sqlite3",
];

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pnpm_build_policy_follows_version_and_lists() {
        let dir = std::env::temp_dir().join(format!("layerpack-pnpm-policy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let policy = |pj: Value| policy_for("pnpm", &dir, &pj, None).unwrap();
        assert_eq!(policy(json!({})), Policy::All);
        assert_eq!(policy(json!({"packageManager": "pnpm@9.15.0"})), Policy::All);
        assert_eq!(
            policy(json!({"packageManager": "pnpm@10.4.1+sha256.abc"})),
            Policy::None
        );
        assert_eq!(
            policy(json!({"packageManager": "pnpm@10.4.1", "pnpm": {"onlyBuiltDependencies": ["esbuild"]}})),
            Policy::Only(vec!["esbuild".into()])
        );
        assert_eq!(
            policy(json!({"packageManager": "pnpm@10.4.1", "pnpm": {"neverBuiltDependencies": []}})),
            Policy::All
        );
        let never =
            policy(json!({"pnpm": {"neverBuiltDependencies": ["fsevents"], "ignoredBuiltDependencies": ["sharp"]}}));
        assert!(never.allows("esbuild") && !never.allows("fsevents") && !never.allows("sharp"));
        assert_eq!(Policy::parse(&never.describe()), never);
        std::fs::write(dir.join("pnpm-workspace.yaml"), "dangerouslyAllowAllBuilds: true\n").unwrap();
        assert_eq!(policy(json!({"packageManager": "pnpm@10.4.1"})), Policy::All);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_pnpm_workspace_file_is_a_regular_file_of_the_app() {
        let tmp = std::env::temp_dir().join(format!("layerpack-pnpm-workspace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let (app, outside) = (tmp.join("app"), tmp.join("outside.yaml"));
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(&outside, "dangerouslyAllowAllBuilds: true\npackages:\n  - host/*\n").unwrap();
        let (pnpm9, pnpm10) = (
            json!({"packageManager": "pnpm@9.15.0"}),
            json!({"packageManager": "pnpm@10.4.1"}),
        );
        let policy = |manifest: &Value| policy_for("pnpm", &app, manifest, None);
        assert_eq!(policy(&pnpm9).unwrap(), Policy::All);
        assert_eq!(policy(&pnpm10).unwrap(), Policy::None);
        for target in [outside.as_path(), Path::new("/dev/zero")] {
            let _ = std::fs::remove_file(app.join("pnpm-workspace.yaml"));
            std::os::unix::fs::symlink(target, app.join("pnpm-workspace.yaml")).unwrap();
            for manifest in [&pnpm9, &pnpm10] {
                let refused = format!("{:#}", policy(manifest).unwrap_err());
                assert!(refused.contains("pnpm-workspace.yaml cannot be read"), "{refused}");
            }
            assert_eq!(
                policy_for("pnpm", &app, &pnpm9, Some("esbuild")).unwrap(),
                Policy::Only(vec!["esbuild".into()])
            );
            assert_eq!(policy_for("npm", &app, &pnpm9, None).unwrap(), Policy::All);
            assert!(crate::pnpm::workspace_globs(&app).is_empty());
        }
        std::fs::remove_file(app.join("pnpm-workspace.yaml")).unwrap();
        std::fs::create_dir(app.join("pnpm-workspace.yaml")).unwrap();
        assert!(policy(&pnpm9).is_err());
        std::fs::remove_dir(app.join("pnpm-workspace.yaml")).unwrap();
        std::os::unix::fs::symlink(tmp.join("gone.yaml"), app.join("pnpm-workspace.yaml")).unwrap();
        assert_eq!(policy(&pnpm9).unwrap(), Policy::All);
        std::fs::remove_file(app.join("pnpm-workspace.yaml")).unwrap();
        std::fs::write(app.join("pnpm-workspace.yaml"), "onlyBuiltDependencies: [esbuild]\n").unwrap();
        assert_eq!(policy(&pnpm9).unwrap(), Policy::Only(vec!["esbuild".into()]));
        std::fs::copy(&outside, app.join("pnpm-workspace.yaml")).unwrap();
        assert_eq!(policy(&pnpm10).unwrap(), Policy::All);
        assert_eq!(crate::pnpm::workspace_globs(&app), ["host/*"]);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn install_scripts_come_from_regular_manifests_inside_the_tree() {
        let tmp = std::env::temp_dir().join(format!("layerpack-script-jobs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let (root, outside) = (tmp.join("root"), tmp.join("outside"));
        let scripted = r#"{"scripts":{"postinstall":"echo run"}}"#;
        for dir in [
            root.join("node_modules/real"),
            root.join("node_modules/native"),
            root.join("node_modules/big"),
            root.join("node_modules/endless"),
            outside.join("node_modules/host"),
        ] {
            std::fs::create_dir_all(&dir).unwrap();
        }
        std::fs::write(root.join("node_modules/real/package.json"), scripted).unwrap();
        std::fs::write(root.join("node_modules/native/package.json"), "{}").unwrap();
        std::fs::write(root.join("node_modules/native/binding.gyp"), "{}").unwrap();
        std::fs::write(outside.join("node_modules/host/package.json"), scripted).unwrap();
        std::fs::write(outside.join("node_modules/host/binding.gyp"), "{}").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("vendor")).unwrap();
        std::os::unix::fs::symlink("node_modules", root.join("alias")).unwrap();
        std::fs::File::create(root.join("node_modules/big/package.json"))
            .unwrap()
            .set_len(MAX_FILE + 1)
            .unwrap();
        std::os::unix::fs::symlink("/dev/zero", root.join("node_modules/endless/package.json")).unwrap();
        std::os::unix::fs::symlink("/dev/zero", root.join("node_modules/endless/binding.gyp")).unwrap();
        let package = |path: &str| InstallPackage {
            path: path.into(),
            name: path.rsplit('/').next().unwrap().into(),
            version: "1.0.0".into(),
            source: crate::install::Source::Bundled,
            bins: None,
            has_install_script: true,
            optional: false,
            dev: false,
        };
        let plan = InstallPlan {
            packages: [
                "node_modules/real",
                "node_modules/native",
                "node_modules/big",
                "node_modules/endless",
                "vendor/node_modules/host",
                "alias/real",
                "node_modules/missing",
            ]
            .map(package)
            .to_vec(),
            ..Default::default()
        };
        let jobs: Vec<(String, String)> = lifecycle_jobs(&plan, &root, &Policy::All)
            .into_iter()
            .map(|j| (j.path, j.commands[0].1.clone()))
            .collect();
        assert_eq!(
            jobs,
            [
                ("node_modules/native".to_string(), "node-gyp rebuild".to_string()),
                ("node_modules/real".to_string(), "echo run".to_string()),
                ("alias/real".to_string(), "echo run".to_string()),
            ]
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
