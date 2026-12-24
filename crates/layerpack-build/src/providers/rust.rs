use crate::detect::{Env, VersionSpec};
use crate::plan::{Action, LayerFrom, Plan, PlanBuilder};
use anyhow::{Result, bail};
use std::collections::BTreeMap;
use std::path::Path;

pub const DEFAULT_RUST: &str = "1.98";

#[derive(Clone, Debug)]
pub struct RustApp {
    pub rust: VersionSpec,
    pub project: layerpack_cargo::RustProject,
    pub bin: String,
    pub package: Option<String>,
    pub has_lock: bool,
}

pub fn detect(dir: &Path, env: &Env) -> Result<RustApp> {
    let project = layerpack_cargo::read_project(dir)?;
    let edition_default = match project.edition.as_deref() {
        Some("2015") => Some("1.30.0"),
        Some("2018") => Some("1.55.0"),
        Some("2021") => Some("1.84.0"),
        Some("2024") => Some("1.85.1"),
        _ => None,
    }
    // Without a lockfile cargo takes the newest crates, which need a recent compiler. Cargo reads version 4 of the
    // lockfile since 1.78, whatever the edition.
    .filter(|v| {
        crate::detect::app_text(dir, "Cargo.lock")
            .is_ok_and(|lock| !lock.contains("\nversion = 4\n") || !matches!(*v, "1.30.0" | "1.55.0"))
    });
    let rust = if let Some(v) = crate::detect::tool_version(dir, "rust") {
        v
    } else if let Some(c) = layerpack_cargo::toolchain_file(dir) {
        VersionSpec {
            spec: c,
            source: "rust-toolchain".into(),
        }
    } else if let Some(v) = project.rust_version.clone() {
        VersionSpec {
            spec: v,
            source: "Cargo.toml rust-version".into(),
        }
    } else if let Some(v) = ["rust-version.txt", ".rust-version"].iter().find_map(|f| {
        crate::detect::read_app_file(dir, f)
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
    }) {
        VersionSpec {
            spec: v,
            source: ".rust-version".into(),
        }
    } else if let Some((v, k)) = env.config("RUST_VERSION") {
        VersionSpec { spec: v, source: k }
    } else if let Some(v) = edition_default {
        VersionSpec {
            spec: v.into(),
            source: "Cargo.toml edition".into(),
        }
    } else {
        VersionSpec {
            spec: DEFAULT_RUST.into(),
            source: "default".into(),
        }
    };
    let rust = VersionSpec {
        spec: rust.spec.trim().to_string(),
        source: rust.source,
    };
    let (bin, package) = if let Some((b, _)) = env.config("CARGO_BIN") {
        (b, None)
    } else if let Some(d) = &project.default_run {
        (d.clone(), None)
    } else if let Some(name) = &project.package_name {
        let b = if project.bins.is_empty() || project.bins.contains(name) {
            name.clone()
        } else {
            project.bins[0].clone()
        };
        (b, None)
    } else if !project.workspace_members.is_empty() {
        let mut found = None;
        let mut members = Vec::new();
        for m in &project.workspace_members {
            if let Some(base) = m.strip_suffix("/*") {
                let mut v: Vec<String> = std::fs::read_dir(dir.join(base))
                    .map(|rd| {
                        rd.flatten()
                            .filter(|e| e.path().join("Cargo.toml").exists())
                            .map(|e| format!("{base}/{}", e.file_name().to_string_lossy()))
                            .collect()
                    })
                    .unwrap_or_default();
                v.sort();
                members.extend(v);
            } else {
                members.push(m.clone());
            }
        }
        members.retain(|m| {
            let path = Path::new(m);
            !path.is_absolute() && !path.components().any(|c| matches!(c, std::path::Component::ParentDir))
        });
        for m in &members {
            let mdir = dir.join(m);
            if mdir.join("src/main.rs").exists()
                && let Ok(p) = layerpack_cargo::read_project(&mdir)
                && let Some(n) = p.package_name
            {
                found = Some(n);
                break;
            }
        }
        match found {
            Some(n) => (n.clone(), Some(n)),
            None => bail!("no binary crate found in the Cargo workspace"),
        }
    } else {
        bail!("Cargo.toml has no [package] or [workspace]");
    };
    Ok(RustApp {
        rust,
        project,
        bin,
        package,
        has_lock: dir.join("Cargo.lock").exists(),
    })
}

/// `raise-to-crates` for a build inside the rust image: the newest `rust-version` among the locked crates, or the
/// default compiler when this one cannot even read their manifests.
fn raise_in_image() -> String {
    format!(
        "have=$(rustc --version | cut -d' ' -f2) && \
         need=$({{ cargo metadata --locked --format-version 1 2>/dev/null || echo '\"rust_version\":\"{DEFAULT_RUST}\"'; }} | \
         grep -o '\"rust_version\":\"[0-9.]*\"' | cut -d'\"' -f4 | sort -V | tail -1) && \
         if [ \"$(printf '%s\\n' \"$have\" \"$need\" | sort -V | tail -1)\" != \"$have\" ]; then \
         echo \"the locked crates need rustc $need: using it instead of $have\" && \
         CARGO_HOME=/usr/local/cargo rustup toolchain install \"$need\" --profile minimal && export RUSTUP_TOOLCHAIN=\"$need\"; fi"
    )
}

const SYSTEM_SYS_CRATES: &[&str] = &[
    "openssl-sys",
    "libpq-sys",
    "pq-sys",
    "mysqlclient-sys",
    "libsqlite3-sys",
    "curl-sys",
    "libgit2-sys",
    "libssh2-sys",
    "zstd-sys",
    "rdkafka-sys",
    "librocksdb-sys",
];

fn needs_system_libs(dir: &Path) -> bool {
    let lock = crate::detect::app_text(dir, "Cargo.lock").unwrap_or_default();
    let toml = crate::detect::app_text(dir, "Cargo.toml").unwrap_or_default();
    SYSTEM_SYS_CRATES.iter().any(|c| {
        let locked = lock.contains(&format!("name = \"{c}\"")) || toml.contains(c);
        // Cargo.lock lists optional dependencies whatever features are on: every sqlx app locks libsqlite3-sys.
        if *c == "libsqlite3-sys" {
            return locked && layerpack_cargo::sqlite_needs_system_lib(dir);
        }
        locked
    }) && !toml.contains("vendored")
}

fn has_git_crates(dir: &Path) -> bool {
    crate::detect::app_text(dir, "Cargo.lock").is_ok_and(|l| l.contains("source = \"git+"))
}

/// Tools that the build scripts of some crates run and neither the rust image nor a host is sure to have.
fn build_tools(dir: &Path) -> Vec<&'static str> {
    let lock = crate::detect::app_text(dir, "Cargo.lock").unwrap_or_default();
    // aws-lc-sys lists them too, but ships its own objects and bindings for linux.
    let packages: Vec<&str> = lock
        .split("[[package]]")
        .filter(|p| !p.contains("name = \"aws-lc-sys\""))
        .collect();
    [
        ("cmake", "cmake"),
        ("prost-build", "protobuf-compiler"),
        ("bindgen", "libclang-dev"),
    ]
    .into_iter()
    .filter(|(krate, _)| {
        packages
            .iter()
            .any(|p| p.contains(&format!(" \"{krate}\",")) || p.contains(&format!(" \"{krate} ")))
    })
    .map(|(_, package)| package)
    .collect()
}

fn plan_in_image(app: &RustApp, env: &Env, dir: &Path, name: &str, why: &str) -> Result<Plan> {
    let mut b = PlanBuilder::new(name, "rust");
    b.fact("rust", format!("{} ({})", app.rust.spec, app.rust.source));
    b.fact("binary", app.bin.clone());
    b.fact("build", format!("inside rust image ({why})"));
    let tag = match app.rust.spec.as_str() {
        "stable" | "latest" | "" => "1".to_string(),
        v => layerpack_semver::fuzzy_version(v),
    };
    let image = format!("rust:{}-bookworm", super::tag_part("Rust", &tag)?);
    let base = "gcr.io/distroless/cc-debian12";
    b.step(
        "base",
        format!("resolve {base}"),
        Action::ResolveBase { image: base.into() },
        &[],
    );
    b.step("copy-base", "copy base layers", Action::CopyBase, &["base"]);
    b.step(
        "source",
        "copy source",
        Action::CopySource {
            exclude: vec!["target".into()],
        },
        &[],
    );
    let mut cmd = "cargo build --release".to_string();
    if dir.join("Cargo.lock").exists() {
        cmd.push_str(" --locked");
    }
    match &app.package {
        Some(p) => cmd.push_str(&format!(" --package {p}")),
        None => cmd.push_str(&format!(" --bin {}", app.bin)),
    }
    let raise = dir.join("Cargo.lock").exists() && app.rust.source == "Cargo.toml edition";
    let mut run = Vec::new();
    let tools = build_tools(dir);
    if !tools.is_empty() {
        run.push(format!(
            "apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends {} >/dev/null",
            tools.join(" ")
        ));
    }
    if raise {
        run.push(raise_in_image());
    }
    run.push(cmd.clone());
    // Both live in the app's cache, outside the tree that becomes the image.
    let bin = super::sh_quote(&format!("release/{}", app.bin));
    run.push(format!(
        "mkdir -p target/release && cp \"$CARGO_TARGET_DIR\"/{bin} target/{bin}"
    ));
    let mut run_env = BTreeMap::new();
    run_env.insert("CARGO_HOME".to_string(), "/root/.cargo".to_string());
    run_env.insert("CARGO_TARGET_DIR".to_string(), "/root/.cargo-target".to_string());
    run_env.extend(crate::user_env(env));
    b.step(
        "build",
        format!("{cmd} (in {image})"),
        Action::ImageRun {
            image,
            commands: vec![run.join(" && ")],
            env: run_env,
            network: true,
            mount_app: true,
            after: None,
            tools: vec![],
            lowers: vec![],
        },
        &["source"],
    );
    b.step(
        "layer-bin",
        "layer binary",
        Action::Layer {
            dest: "app".into(),
            from: LayerFrom::Paths {
                items: vec![(format!("target/release/{}", app.bin), format!("bin/{}", app.bin))],
            },
        },
        &["build"],
    );
    b.step("push", "push image", Action::Push, &["base", "copy-base", "layer-bin"]);
    b.plan
        .warnings
        .push("the build runs inside the rust image with network access".into());
    b.plan.image.layers = vec!["layer-bin".into()];
    b.plan.image.workdir = Some("/app".into());
    b.plan.image.cmd = Some(vec![format!("/app/bin/{}", app.bin)]);
    b.plan.image.entrypoint = Some(vec![]);
    b.plan.image.env.push(("ROCKET_ADDRESS".into(), "0.0.0.0".into()));
    Ok(b.finish())
}

pub fn plan(app: &RustApp, env: &Env, dir: &Path, name: &str) -> Result<Plan> {
    if needs_system_libs(dir) {
        return plan_in_image(app, env, dir, name, "system libraries needed by -sys crates");
    }
    if has_git_crates(dir) {
        return plan_in_image(app, env, dir, name, "crates from git repositories");
    }
    if !build_tools(dir).is_empty() {
        return plan_in_image(app, env, dir, name, "tools that build scripts run");
    }
    let glibc = layerpack_cargo::host_glibc();
    let Some(base) = layerpack_cargo::runtime_base_for_glibc(glibc) else {
        return plan_in_image(
            app,
            env,
            dir,
            name,
            "the host's glibc is newer than the runtime image's",
        );
    };
    let mut b = PlanBuilder::new(name, "rust");
    b.fact("rust", format!("{} ({})", app.rust.spec, app.rust.source));
    b.fact("binary", app.bin.clone());
    if let Some((a, c)) = glibc {
        b.fact("host-glibc", format!("{a}.{c}"));
    }
    b.step(
        "base",
        format!("resolve {base}"),
        Action::ResolveBase { image: base.into() },
        &[],
    );
    b.step("copy-base", "copy base layers", Action::CopyBase, &["base"]);
    // Without a pinned version (Railpack's default or the edition minimum), crates that need a newer rustc would
    // fail (sqlx 0.9 needs 1.94): the toolchain step waits for the vendored crates and raises the version to the
    // highest `rust-version` among them.
    let raise = app.has_lock && matches!(app.rust.source.as_str(), "default" | "Cargo.toml edition");
    if app.has_lock {
        let lock = crate::detect::app_bytes(dir, "Cargo.lock")?;
        b.step(
            "crates",
            "fetch crates",
            Action::CargoVendor {
                lockfile_sha256: layerpack_store::sha256_bytes(&lock).hex(),
            },
            &[],
        );
    }
    b.step(
        "rust",
        format!("rust {}", app.rust.spec),
        Action::Toolchain {
            tool: "rust".into(),
            spec: app.rust.spec.clone(),
            parts: if raise { vec!["raise-to-crates".into()] } else { vec![] },
        },
        if raise { &["crates"] } else { &[] },
    );
    let mut deps = vec!["rust"];
    let run_env = crate::user_env(env);
    if app.has_lock {
        deps.push("crates");
    } else {
        b.plan
            .warnings
            .push("no Cargo.lock: dependencies are resolved by cargo with network access".into());
        // cargo writes Cargo.lock next to Cargo.toml: work on a copy so the build never changes the app directory.
        b.step("source", "copy source", Action::CopySource { exclude: vec![] }, &[]);
        b.step(
            "crates",
            "cargo fetch (no lockfile)",
            Action::Run {
                argv: vec!["cargo".into(), "fetch".into()],
                env: BTreeMap::new(),
                network: true,
                cwd: ".".into(),
            },
            &["rust", "source"],
        );
        deps.push("crates");
    }
    let mut argv: Vec<String> = vec!["cargo".into(), "build".into(), "--release".into()];
    if app.has_lock {
        argv.push("--locked".into());
        argv.push("--offline".into());
    }
    match &app.package {
        Some(p) => {
            argv.push("--package".into());
            argv.push(p.clone());
        }
        None => {
            argv.push("--bin".into());
            argv.push(app.bin.clone());
        }
    }
    b.step(
        "build",
        format!("cargo build --release ({})", app.bin),
        Action::Run {
            argv,
            env: run_env,
            network: false,
            cwd: if app.has_lock { "@app" } else { "." }.into(),
        },
        &deps,
    );
    b.step(
        "layer-bin",
        "layer binary",
        Action::Layer {
            dest: format!("app/bin/{}", app.bin),
            from: LayerFrom::WorkFile {
                path: format!("{{cargo_target}}/release/{}", app.bin),
                mode: 0o755,
            },
        },
        &["build"],
    );
    b.step("push", "push image", Action::Push, &["base", "copy-base", "layer-bin"]);
    b.plan.image.layers = vec!["layer-bin".into()];
    b.plan.image.workdir = Some("/app".into());
    b.plan.image.cmd = Some(vec![format!("/app/bin/{}", app.bin)]);
    b.plan.image.entrypoint = Some(vec![]);
    b.plan.image.env.push(("ROCKET_ADDRESS".into(), "0.0.0.0".into()));
    Ok(b.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_never_runs_in_the_app_dir_without_a_lockfile() {
        let dir = crate::detect::scratch_dir("rust-nolock");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        let cwds = |p: &Plan| -> Vec<String> {
            p.steps
                .iter()
                .filter_map(|s| match &s.action {
                    Action::Run { cwd, .. } => Some(cwd.clone()),
                    _ => None,
                })
                .collect()
        };
        if layerpack_cargo::runtime_base_for_glibc(layerpack_cargo::host_glibc()).is_none() {
            return;
        }
        let p = crate::plan_app(&dir, &Env::default()).unwrap();
        assert_eq!(cwds(&p), [".", "."]);
        std::fs::write(dir.join("Cargo.lock"), "version = 4\n").unwrap();
        let p = crate::plan_app(&dir, &Env::default()).unwrap();
        assert_eq!(cwds(&p), ["@app"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn locked_sqlite_needs_the_system_library_only_when_used() {
        let dir = crate::detect::scratch_dir("rust-syslibs");
        std::fs::create_dir_all(dir.join("api")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"api\"]\n").unwrap();
        std::fs::write(
            dir.join("Cargo.lock"),
            "[[package]]\nname = \"libsqlite3-sys\"\nversion = \"0.30.1\"\n",
        )
        .unwrap();
        let api = |deps: &str| {
            let toml = format!("[package]\nname = \"api\"\n{deps}\n");
            std::fs::write(dir.join("api/Cargo.toml"), toml).unwrap();
        };
        // sqlx's own `sqlite` bundles SQLite; only `sqlite-unbundled` links the system library.
        api("[dependencies]\nsqlx = { version = \"0.9\", features = [\"postgres\"] }");
        assert!(!needs_system_libs(&dir));
        api("[dependencies]\nsqlx = { version = \"0.9\", features = [\"sqlite\"] }");
        assert!(!needs_system_libs(&dir));
        api("[dependencies]\nsqlx = \"0.9\"\n[features]\ndb = [\n  \"sqlx/sqlite-unbundled\",\n]");
        assert!(needs_system_libs(&dir));
        // An unrelated `bundled` feature does not turn rusqlite into a bundled build.
        api("[dependencies]\nrusqlite = \"0.32\"\nother = { version = \"1\", features = [\"bundled\"] }");
        assert!(needs_system_libs(&dir));
        api("[dependencies]\nlite = { package = \"rusqlite\", version = \"0.32\", features = [\"bundled\"] }");
        assert!(!needs_system_libs(&dir));
        std::fs::write(dir.join("Cargo.lock"), "[[package]]\nname = \"openssl-sys\"\n").unwrap();
        assert!(needs_system_libs(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
