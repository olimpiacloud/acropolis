use crate::detect::Env;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StepConfig {
    #[serde(default)]
    pub commands: Vec<Value>,
    #[serde(default)]
    pub variables: BTreeMap<String, String>,
    #[serde(default)]
    pub deploy_outputs: Option<Vec<Value>>,
    #[serde(default)]
    pub inputs: Option<Vec<Value>>,
    #[serde(default)]
    pub caches: Option<Vec<String>>,
    #[serde(default)]
    pub secrets: Option<Vec<String>>,
    #[serde(default)]
    pub uses_secrets: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeployConfig {
    #[serde(default)]
    pub start_command: Option<String>,
    #[serde(default)]
    pub apt_packages: Vec<String>,
    #[serde(default)]
    pub inputs: Vec<Value>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub variables: BTreeMap<String, String>,
    #[serde(default)]
    pub base: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    #[serde(default, rename = "$schema")]
    pub schema: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub build_apt_packages: Vec<String>,
    #[serde(default)]
    pub packages: BTreeMap<String, String>,
    #[serde(default)]
    pub steps: BTreeMap<String, StepConfig>,
    #[serde(default)]
    pub deploy: Option<DeployConfig>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub secrets: Vec<String>,
    #[serde(default)]
    pub caches: Option<Value>,
}

pub fn load(dir: &Path, env: &Env) -> Result<Option<Config>> {
    let explicit = env
        .vars
        .get("LAYERPACK_CONFIG_FILE")
        .cloned()
        .or_else(|| env.config("CONFIG_FILE").map(|(v, _)| v));
    let path = match &explicit {
        Some(p) => {
            let rel = Path::new(p);
            if rel.is_absolute() || rel.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
                anyhow::bail!("config file {p:?} must be a relative path inside the app directory");
            }
            dir.join(rel)
        }
        None => {
            let found = ["layerpack.json", "acropolis.json", "railpack.json"]
                .iter()
                .map(|f| dir.join(f))
                .find(|p| p.exists());
            match found {
                Some(p) => p,
                None => return Ok(None),
            }
        }
    };
    if let (Ok(real), Ok(root)) = (std::fs::canonicalize(&path), std::fs::canonicalize(dir))
        && !real.starts_with(&root)
    {
        anyhow::bail!("config file {} resolves outside the app directory", path.display());
    }
    let text = crate::detect::app_text(dir, path.strip_prefix(dir).unwrap_or(&path))
        .with_context(|| format!("reading config {}", path.display()))?;
    let value: Value =
        crate::detect::from_json5(&text).with_context(|| format!("{} is not valid JSON", path.display()))?;
    let cfg: Config = serde_json::from_value(value)
        .with_context(|| format!("{} does not match the config schema", path.display()))?;
    Ok(Some(cfg))
}

const INSTALL_COMMANDS: &[&str] = &[
    "npm ci",
    "npm install",
    "npm i",
    "pnpm install",
    "pnpm i",
    "yarn",
    "yarn install",
    "bun install",
    "pnpm install --frozen-lockfile",
    "yarn install --frozen-lockfile",
];

fn command_strings(step: &StepConfig) -> Vec<String> {
    step.commands
        .iter()
        .filter_map(|c| c.as_str().map(|s| s.to_string()))
        .collect()
}

pub fn apply(cfg: &Config, env: &mut Env) -> Result<()> {
    let mut unsupported = Vec::new();
    let build_apt: Vec<String> = cfg
        .build_apt_packages
        .iter()
        .filter(|p| p.as_str() != "...")
        .cloned()
        .collect();
    if !build_apt.is_empty() {
        env.vars
            .insert("LAYERPACK_BUILD_APT_PACKAGES".into(), build_apt.join(" "));
    }
    let mut other_packages = Vec::new();
    for (k, v) in &cfg.packages {
        match k.as_str() {
            "java" => {
                env.vars.insert("LAYERPACK_JAVA_PACKAGE".into(), v.clone());
            }
            "node" | "go" | "python" | "ruby" | "bun" | "deno" | "rust" => {
                env.vars
                    .entry(format!("LAYERPACK_{}_VERSION", k.to_ascii_uppercase()))
                    .or_insert_with(|| v.clone());
            }
            other => other_packages.push(other.to_string()),
        }
    }
    if !other_packages.is_empty() {
        let specs: Vec<String> = cfg
            .packages
            .iter()
            .filter(|(k, _)| other_packages.contains(k))
            .map(|(k, v)| {
                if v.is_empty() {
                    format!("{k}@latest")
                } else {
                    format!("{k}@{v}")
                }
            })
            .collect();
        env.vars.insert("LAYERPACK_MISE_PACKAGES".into(), specs.join(" "));
    }
    let mut custom_steps = Vec::new();
    for (name, step) in &cfg.steps {
        let cmds = command_strings(step);
        match name.as_str() {
            "install" => {
                if cmds.iter().any(|c| c != "..." && !INSTALL_COMMANDS.contains(&c.trim())) {
                    unsupported.push(format!("custom install commands ({})", cmds.join("; ")));
                }
            }
            "build" => {
                let parts: Vec<String> = cmds.iter().filter(|c| *c != "...").cloned().collect();
                if !parts.is_empty() {
                    let mut chain = Vec::new();
                    if cmds.iter().any(|c| c == "...")
                        && let Some((existing, _)) = env.config("BUILD_CMD")
                    {
                        chain.push(existing);
                    }
                    chain.extend(parts);
                    env.vars.insert("LAYERPACK_BUILD_CMD".into(), chain.join(" && "));
                }
                for (k, v) in &step.variables {
                    if !crate::detect::operator_key(k) {
                        env.vars.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                }
            }
            other => custom_steps.push(serde_json::json!({
                "name": other,
                "commands": step.commands,
                "variables": step.variables,
                "secrets": step.secrets,
                "inputs": step.inputs,
                "deployOutputs": step.deploy_outputs,
            })),
        }
    }
    if let Some(d) = &cfg.deploy {
        if let Some(s) = &d.start_command {
            env.vars.insert("LAYERPACK_START_CMD".into(), s.clone());
        }
        let apt: Vec<String> = d.apt_packages.iter().filter(|p| p.as_str() != "...").cloned().collect();
        if !apt.is_empty() {
            env.vars.insert("LAYERPACK_DEPLOY_APT_PACKAGES".into(), apt.join(" "));
        }
        let inputs: Vec<&Value> = d.inputs.iter().filter(|i| i.is_object() || *i == "...").collect();
        if inputs.iter().any(|i| i.is_object()) {
            env.vars
                .insert("LAYERPACK_DEPLOY_INPUTS".into(), serde_json::to_string(&inputs)?);
        }
        if !d.paths.is_empty() {
            env.vars.insert("LAYERPACK_DEPLOY_PATHS".into(), d.paths.join(":"));
        }
        for (k, v) in &d.variables {
            env.vars.insert(format!("LAYERPACK_DEPLOY_VAR_{k}"), v.clone());
        }
    }
    if !custom_steps.is_empty() {
        env.vars
            .insert("LAYERPACK_CUSTOM_STEPS".into(), serde_json::to_string(&custom_steps)?);
    }
    if let Some(p) = &cfg.provider {
        env.vars.insert("LAYERPACK_PROVIDER".into(), p.clone());
    }
    if !cfg.exclude.is_empty() {
        env.vars.insert("LAYERPACK_EXCLUDE".into(), cfg.exclude.join("\n"));
    }
    if !unsupported.is_empty() {
        bail!(
            "config uses features that are not supported yet: {}",
            unsupported.join(", ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_symlinked_out_of_the_app_is_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(tmp.path().join("environ"), "REGISTRY_PASSWORD=hunter2").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("environ"), app.join("railpack.json")).unwrap();
        let err = load(&app, &Env::default()).unwrap_err();
        assert!(!format!("{err:#}").contains("hunter2"), "{err:#}");
        assert_eq!(crate::errors::classify(&err), crate::errors::ErrorClass::Config);
    }

    #[test]
    fn a_relative_app_directory_finds_its_config() {
        let tmp = tempfile::tempdir().unwrap();
        let up: std::path::PathBuf = std::env::current_dir()
            .unwrap()
            .components()
            .skip(1)
            .map(|_| "..")
            .collect();
        let deeper = up.components().map(|_| "d").collect::<std::path::PathBuf>();
        let app = std::fs::canonicalize(tmp.path()).unwrap().join(deeper).join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("railpack.json"), r#"{"buildAptPackages":["jq"]}"#).unwrap();
        std::fs::write(app.join("other.json"), r#"{"buildAptPackages":["yq"]}"#).unwrap();
        let relative = up.join(app.strip_prefix("/").unwrap());
        assert!(relative.is_relative() && relative.join("railpack.json").is_file());
        assert!(!app.join(&relative).exists());
        let found = load(&relative, &Env::default()).unwrap().unwrap();
        assert_eq!(found.build_apt_packages, ["jq"]);
        let mut env = Env::default();
        env.vars.insert("LAYERPACK_CONFIG_FILE".into(), "other.json".into());
        assert_eq!(load(&relative, &env).unwrap().unwrap().build_apt_packages, ["yq"]);
        assert_eq!(load(&app, &env).unwrap().unwrap().build_apt_packages, ["yq"]);
    }

    #[test]
    fn a_deeply_nested_file_of_the_app_is_refused_and_not_parsed() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path();
        let deep = format!(r#"{{"deploy":{}"#, "[".repeat(300_000));
        std::fs::write(app.join("layerpack.json"), &deep).unwrap();
        let err = load(app, &Env::default()).unwrap_err();
        assert!(format!("{err:#}").contains("levels deep"), "{err:#}");
        assert_eq!(crate::errors::classify(&err), crate::errors::ErrorClass::Config);
        std::fs::write(app.join("package.json"), &deep).unwrap();
        assert!(crate::detect::read_package_json(app).is_err());
        std::fs::write(app.join("tsconfig.json"), "[".repeat(300_000)).unwrap();
        std::fs::write(
            app.join("tsconfig.app.json"),
            r#"{ "extends": "../base.json", /* read */ }"#,
        )
        .unwrap();
        assert_eq!(crate::watch::tsconfig_refs(app), [("../base.json".to_string(), false)]);
        std::fs::write(
            app.join("layerpack.json"),
            format!("{}{}", "[".repeat(64), "]".repeat(64)),
        )
        .unwrap();
        let shallow = load(app, &Env::default()).unwrap_err();
        assert!(
            format!("{shallow:#}").contains("does not match the config schema"),
            "{shallow:#}"
        );
    }
}
