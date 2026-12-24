use crate::detect::Env;
use crate::plan::{Action, LayerFrom, Plan, Step};
use anyhow::{Result, bail};
use serde_json::Value;
use std::collections::BTreeMap;

pub const MISE_ENV: &[(&str, &str)] = &[
    ("MISE_DATA_DIR", "/mise"),
    ("MISE_CONFIG_DIR", "/mise"),
    ("MISE_CACHE_DIR", "/mise/cache"),
    ("MISE_GLOBAL_CONFIG_FILE", "/mise/config.toml"),
    ("MISE_TRUSTED_CONFIG_PATHS", "/app"),
];

fn step(id: &str, name: String, action: Action, deps: Vec<String>) -> Step {
    Step {
        id: id.to_string(),
        name,
        action,
        deps,
        hash: String::new(),
    }
}

fn push_index(plan: &Plan) -> usize {
    plan.steps
        .iter()
        .position(|s| s.id == "push")
        .unwrap_or(plan.steps.len())
}

fn insert_before_push(plan: &mut Plan, s: Step) {
    let idx = push_index(plan);
    plan.steps.insert(idx, s);
}

fn add_push_dep(plan: &mut Plan, id: &str) {
    if let Some(push) = plan.steps.iter_mut().find(|s| s.id == "push")
        && !push.deps.iter().any(|d| d == id)
    {
        push.deps.push(id.to_string());
    }
}

fn unique_id(plan: &Plan, base: &str) -> String {
    let clean: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let mut id = clean.clone();
    let mut n = 2;
    while plan.step(&id).is_some() {
        id = format!("{clean}-{n}");
        n += 1;
    }
    id
}

fn debian_like(image: &str) -> bool {
    !(image.contains("distroless") || image.contains("alpine") || image.starts_with("caddy") || image == "scratch")
}

fn is_build_run(s: &Step) -> bool {
    matches!(s.action, Action::ImageRun { mount_app: true, .. }) && s.id != "native-libs"
}

fn work_image(plan: &Plan) -> (String, Vec<String>) {
    if let Some(Action::ImageRun { image, .. }) = plan
        .steps
        .iter()
        .rev()
        .filter(|s| is_build_run(s))
        .map(|s| &s.action)
        .next()
        && debian_like(image)
    {
        let deps = if image.starts_with('@') {
            vec!["base".to_string()]
        } else {
            vec![]
        };
        return (image.clone(), deps);
    }
    match plan.step("base").map(|s| &s.action) {
        Some(Action::ResolveBase { image }) if image.starts_with('@') => ("@base".into(), vec!["base".into()]),
        Some(Action::ResolveBase { image }) if debian_like(image) => (image.clone(), vec![]),
        Some(Action::ResolveNodeBase { variant, .. }) if debian_like(variant) => ("@base".into(), vec!["base".into()]),
        _ => ("debian:bookworm-slim".into(), vec![]),
    }
}

fn user_env(env: &Env, only: Option<&[String]>) -> BTreeMap<String, String> {
    let mut vars = crate::user_env(env);
    if let Some(only) = only {
        vars.retain(|k, _| only.contains(k));
    }
    vars
}

fn ensure_source(plan: &mut Plan) -> String {
    if let Some(s) = plan
        .steps
        .iter()
        .find(|s| matches!(s.action, Action::CopySource { .. }))
    {
        return s.id.clone();
    }
    let id = unique_id(plan, "source");
    plan.steps.insert(
        0,
        step(
            &id,
            "copy source".into(),
            Action::CopySource { exclude: vec![] },
            vec![],
        ),
    );
    id
}

fn image_run(
    image: String,
    commands: Vec<String>,
    env: BTreeMap<String, String>,
    mount_app: bool,
    tools: Vec<String>,
    lowers: Vec<String>,
) -> Action {
    Action::ImageRun {
        image,
        commands,
        env,
        network: true,
        mount_app,
        after: None,
        tools,
        lowers,
    }
}

const PROXY: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];

pub fn apply_build_apt(plan: &mut Plan, env: &Env, needed_by_custom: bool) -> Result<Option<String>> {
    let Some(pkgs) = crate::providers::node::build_apt_packages(env) else {
        return Ok(None);
    };
    if plan.facts.contains_key("build-apt-packages") {
        return Ok(None);
    }
    let runs_in_image = plan.steps.iter().any(is_build_run);
    if !runs_in_image && !needed_by_custom {
        if plan.provider == "node" || plan.provider == "static" {
            plan.warnings.push(format!(
                "buildAptPackages ({pkgs}) not applied: this build path runs on the host"
            ));
            return Ok(None);
        }
        bail!(
            "buildAptPackages ({pkgs}) is not supported for {} projects yet",
            plan.provider
        );
    }
    let (image, deps) = work_image(plan);
    let id = unique_id(plan, "build-apt");
    let cmd = format!(
        "{}; apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends {pkgs} >/dev/null && rm -rf /var/lib/apt/lists/*",
        crate::providers::ruby::APT_ARCHIVE_FIX
    );
    let proxy: BTreeMap<String, String> = PROXY
        .iter()
        .filter(|name| env.vars.contains_key(**name))
        .map(|name| (name.to_string(), format!("{{env:{name}}}")))
        .collect();
    let s = step(
        &id,
        format!("apt-get install {pkgs} (build only)"),
        image_run(image.clone(), vec![cmd], proxy, false, vec![], vec![]),
        deps,
    );
    let idx = plan
        .steps
        .iter()
        .position(is_build_run)
        .unwrap_or_else(|| push_index(plan));
    plan.steps.insert(idx, s);
    for s in plan.steps.iter_mut() {
        let build_run = is_build_run(s);
        if let Action::ImageRun { image: img, lowers, .. } = &mut s.action
            && build_run
            && *img == image
        {
            lowers.push(id.clone());
            s.deps.push(id.clone());
        }
    }
    plan.facts.insert("build-apt-packages".into(), pkgs);
    Ok(Some(id))
}

fn mise_spec(p: &str) -> String {
    let p = p.trim();
    if p.contains('@') {
        p.to_string()
    } else {
        format!("{p}@latest")
    }
}

pub fn apply_packages(plan: &mut Plan, env: &Env) -> Option<String> {
    let mut pkgs: Vec<String> = env
        .vars
        .get("LAYERPACK_MISE_PACKAGES")
        .map(|v| v.split_whitespace().map(|s| s.to_string()).collect())
        .unwrap_or_default();
    if let Some((v, _)) = env.config("PACKAGES") {
        pkgs.extend(v.split([' ', ',']).filter(|p| !p.is_empty()).map(mise_spec));
    }
    let mut seen = std::collections::BTreeSet::new();
    pkgs.retain(|p| seen.insert(p.clone()));
    if pkgs.is_empty() {
        return None;
    }
    let (image, mut deps) = work_image(plan);
    let tool_id = unique_id(plan, "mise");
    plan.steps.insert(
        0,
        step(
            &tool_id,
            "mise".into(),
            Action::Toolchain {
                tool: "mise".into(),
                spec: String::new(),
                parts: vec![],
            },
            vec![],
        ),
    );
    deps.push(tool_id);
    let mut menv: BTreeMap<String, String> = MISE_ENV.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    menv.insert("PATH".into(), "/mise/shims:/usr/local/bin:${PATH}".into());
    menv.insert("MISE_YES".into(), "1".into());
    let mut commands = vec![
        format!(
            "{{ [ -e /etc/ssl/certs/ca-certificates.crt ] || {{ {}; apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends ca-certificates >/dev/null && rm -rf /var/lib/apt/lists/*; }}; }}",
            crate::providers::ruby::APT_ARCHIVE_FIX
        ),
        "mkdir -p /usr/local/bin /mise".to_string(),
        "cp /opt/layerpack/mise/bin/mise /usr/local/bin/mise".to_string(),
        "export PATH=\"/mise/shims:/usr/local/bin:$(echo \"$PATH\" | sed 's#/opt/layerpack/mise/bin:##')\"".to_string(),
    ];
    for p in &pkgs {
        commands.push(format!("/usr/local/bin/mise use -g {p}"));
    }
    commands.push("/usr/local/bin/mise reshim".into());
    commands.push("rm -rf /mise/cache /mise/downloads".into());
    let id = unique_id(plan, "packages");
    let s = step(
        &id,
        format!("mise use {}", pkgs.join(" ")),
        image_run(image.clone(), commands, menv, false, vec!["mise".into()], vec![]),
        deps,
    );
    let idx = plan
        .steps
        .iter()
        .position(is_build_run)
        .unwrap_or_else(|| push_index(plan));
    plan.steps.insert(idx, s);
    for s in plan.steps.iter_mut() {
        let build_run = is_build_run(s);
        if let Action::ImageRun {
            image: img,
            lowers,
            env: senv,
            ..
        } = &mut s.action
            && build_run
            && *img == image
        {
            lowers.push(id.clone());
            s.deps.push(id.clone());
            for (k, v) in MISE_ENV {
                senv.insert(k.to_string(), v.to_string());
            }
            let path = senv.get("PATH").cloned().unwrap_or_else(|| "${PATH}".into());
            senv.insert("PATH".into(), format!("/mise/shims:{path}"));
        }
    }
    let layer = unique_id(plan, "layer-packages");
    insert_before_push(
        plan,
        step(
            &layer,
            "layer mise packages".into(),
            Action::Layer {
                dest: String::new(),
                from: LayerFrom::Upper {
                    step: id.clone(),
                    include: vec![
                        "mise".into(),
                        "usr/local/bin/mise".into(),
                        "etc/ssl".into(),
                        "usr/share/ca-certificates".into(),
                        "etc/ca-certificates".into(),
                        "etc/ca-certificates.conf".into(),
                    ],
                    exclude: vec![],
                },
            },
            vec![id.clone()],
        ),
    );
    add_push_dep(plan, &layer);
    plan.image.layers.insert(0, layer);
    for (k, v) in MISE_ENV {
        plan.image.env.retain(|(ek, _)| ek != k);
        plan.image.env.push((k.to_string(), v.to_string()));
    }
    match plan.image.env.iter_mut().find(|(k, _)| k == "PATH") {
        Some((_, v)) => *v = format!("/mise/shims:{v}"),
        None => plan.image.env.push(("PATH".into(), "/mise/shims:${PATH}".into())),
    }
    plan.facts.insert("packages".into(), pkgs.join(" "));
    Some(id)
}

fn local_path(p: &str) -> &str {
    let p = p.trim_start_matches("./").trim_end_matches('/');
    if p == "." { "" } else { p }
}

#[derive(Default)]
struct StepInputs {
    tree: bool,
    local: Option<(Vec<String>, Vec<String>)>,
    steps: Vec<String>,
}

impl StepInputs {
    fn add_local(&mut self, include: Vec<String>, exclude: Vec<String>) {
        let whole = include.is_empty() || include.iter().any(|p| local_path(p).is_empty());
        let (all, skip) = self.local.get_or_insert_with(|| (include.clone(), Vec::new()));
        if whole || all.is_empty() {
            all.clear();
        } else {
            for p in include {
                if !all.contains(&p) {
                    all.push(p);
                }
            }
        }
        skip.extend(exclude);
    }
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default()
}

fn step_inputs(name: &str, cfg: &Value, custom: &[&str], warnings: &mut Vec<String>) -> StepInputs {
    let mut inputs = StepInputs::default();
    for input in cfg.get("inputs").and_then(|v| v.as_array()).into_iter().flatten() {
        if input.get("local").and_then(|v| v.as_bool()).unwrap_or(false) {
            inputs.add_local(strings(input.get("include")), strings(input.get("exclude")));
        } else if let Some(from) = input.get("step").and_then(|v| v.as_str()) {
            if from == name {
                continue;
            }
            if custom.contains(&from) {
                inputs.steps.push(from.to_string());
            } else if !matches!(from, "packages:mise" | "packages" | "mise") {
                inputs.tree = true;
            }
        } else if let Some(image) = input.get("image").and_then(|v| v.as_str()) {
            warnings.push(format!(
                "step {name:?}: the input from image {image} is ignored, a step takes files of the app or of other steps"
            ));
        }
    }
    for c in cfg.get("commands").and_then(|v| v.as_array()).into_iter().flatten() {
        if let Some(src) = c.get("src").and_then(|v| v.as_str())
            && c.get("dest").is_some()
        {
            let literal = src.chars().fold(String::new(), |mut name, c| {
                if matches!(c, '*' | '?' | '[' | '\\') {
                    name.push('\\');
                }
                name.push(c);
                name
            });
            inputs.add_local(vec![literal], Vec::new());
        }
    }
    inputs
}

fn translate_commands(cmds: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for c in cmds {
        match c {
            Value::String(s) if s == "..." => {}
            Value::String(s) => out.push(s.clone()),
            Value::Object(m) => {
                if let Some(p) = m.get("path").and_then(|v| v.as_str()) {
                    out.push(format!("export PATH=\"{p}:$PATH\""));
                } else if let Some(cmd) = m.get("cmd").and_then(|v| v.as_str()) {
                    out.push(cmd.to_string());
                } else if let (Some(src), Some(dest)) = (
                    m.get("src").and_then(|v| v.as_str()),
                    m.get("dest").and_then(|v| v.as_str()),
                ) {
                    let src = local_path(src);
                    let dest = local_path(dest);
                    if src != dest {
                        let src = if src.is_empty() { "." } else { src };
                        let dest = if dest.is_empty() { "." } else { dest };
                        out.push(format!(
                            "mkdir -p \"$(dirname '{dest}')\" && cp -a '/app/{src}' '{dest}'"
                        ));
                    }
                } else if let Some(name) = m.get("name").and_then(|v| v.as_str())
                    && let Some(value) = m.get("value").and_then(|v| v.as_str())
                {
                    out.push(format!("export {name}='{}'", value.replace('\'', "'\\''")));
                }
            }
            _ => {}
        }
    }
    out
}

fn output_paths(outputs: &[Value]) -> Vec<String> {
    let mut paths = Vec::new();
    for o in outputs {
        let items: Vec<&str> = match o {
            Value::String(s) => vec![s.as_str()],
            Value::Object(m) => m
                .get("include")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default(),
            _ => vec![],
        };
        for p in items {
            if p == "..." {
                continue;
            }
            let names: Vec<&str> = p.split('/').filter(|n| !n.is_empty() && *n != ".").collect();
            match (p.starts_with('/'), names.is_empty()) {
                (true, true) => {}
                (true, false) => paths.push(names.join("/")),
                (false, true) => paths.push("app".to_string()),
                (false, false) => paths.push(format!("app/{}", names.join("/"))),
            }
        }
    }
    let all = paths.clone();
    let mut at = 0;
    paths.retain(|p| {
        at += 1;
        !all.iter().enumerate().any(|(other, over)| {
            other + 1 != at && (p.starts_with(&format!("{over}/")) || (p == over && other + 1 < at))
        })
    });
    paths
}

pub fn apply_custom_steps(plan: &mut Plan, env: &Env, build_apt: Option<&str>, packages: Option<&str>) -> Result<()> {
    let Some(raw) = env.vars.get("LAYERPACK_CUSTOM_STEPS") else {
        return Ok(());
    };
    let steps: Vec<Value> = serde_json::from_str(raw)?;
    if steps.is_empty() {
        return Ok(());
    }
    let name_of = |cfg: &Value| cfg.get("name").and_then(|v| v.as_str()).unwrap_or("custom").to_string();
    let reads = |cfg: &Value| -> Vec<String> {
        cfg.get("inputs")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|input| input.get("step").and_then(|v| v.as_str()))
            .filter(|from| *from != name_of(cfg))
            .map(|from| from.to_string())
            .collect()
    };
    let mut needed: Vec<String> = env
        .vars
        .get("LAYERPACK_DEPLOY_INPUTS")
        .and_then(|r| serde_json::from_str::<Vec<Value>>(r).ok())
        .unwrap_or_default()
        .iter()
        .filter_map(|i| i.get("step").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .collect();
    for cfg in &steps {
        let has_outputs = cfg
            .get("deployOutputs")
            .and_then(|v| v.as_array())
            .map(|a| !output_paths(a).is_empty())
            .unwrap_or(false);
        if has_outputs {
            needed.push(name_of(cfg));
        }
    }
    let mut next = 0;
    while next < needed.len() {
        if let Some(cfg) = steps.iter().find(|cfg| name_of(cfg) == needed[next]) {
            for from in reads(cfg) {
                if !needed.contains(&from) {
                    needed.push(from);
                }
            }
        }
        next += 1;
    }
    let mut pending = Vec::new();
    for cfg in &steps {
        let name = name_of(cfg);
        if needed.contains(&name) {
            pending.push(cfg);
        } else {
            plan.warnings.push(format!("step {name:?} is skipped: nothing in the deploy image uses its output (add deployOutputs or a deploy input from it)"));
        }
    }
    if pending.is_empty() {
        return Ok(());
    }
    let mut included = Vec::new();
    while !pending.is_empty() {
        let ready = pending.iter().position(|cfg| {
            reads(cfg)
                .iter()
                .all(|from| !pending.iter().any(|other| name_of(other) == *from))
        });
        let Some(ready) = ready else {
            let names: Vec<String> = pending.iter().map(|cfg| name_of(cfg)).collect();
            bail!(
                "steps {} of the config take each other as input: a step cannot run over a step that runs over it",
                names.join(", ")
            );
        };
        included.push(pending.remove(ready));
    }
    let names: Vec<String> = included.iter().map(|cfg| name_of(cfg)).collect();
    let custom: Vec<&str> = names.iter().map(|n| n.as_str()).collect();
    let mut ids: Vec<String> = Vec::new();
    for name in &names {
        let mut id = unique_id(plan, &format!("custom-{name}"));
        let mut n = 2;
        while ids.contains(&id) {
            id = unique_id(plan, &format!("custom-{name}-{n}"));
            n += 1;
        }
        ids.push(id);
    }
    let (image, base_deps) = work_image(plan);
    let tools: Vec<(String, String)> = plan
        .steps
        .iter()
        .filter_map(|s| match &s.action {
            Action::Toolchain { tool, .. } if tool != "mise" => Some((tool.clone(), s.id.clone())),
            _ => None,
        })
        .collect();
    let system: Vec<String> = build_apt.into_iter().chain(packages).map(|s| s.to_string()).collect();
    let mut tree: Option<(String, String)> = None;
    let mut tree_ids = Vec::new();
    for (cfg, id) in included.into_iter().zip(&ids) {
        let name = name_of(cfg);
        let mut inputs = step_inputs(&name, cfg, &custom, &mut plan.warnings);
        inputs.tree |= inputs
            .steps
            .iter()
            .any(|from| names.iter().zip(&ids).any(|(n, id)| n == from && tree_ids.contains(id)));
        if cfg.get("inputs").is_none_or(Value::is_null) && inputs.local.is_none() {
            plan.warnings.push(format!(
                "step {name:?} declares no inputs, so it runs in an empty /app and sees no files of the app. Add \"inputs\": [{{ \"local\": true }}] for the app's files, \"inputs\": [{{ \"step\": \"build\" }}] for the app as the build left it, which is what a step got before, or \"inputs\": [\"...\"] if it needs none"
            ));
        }
        let mut commands = translate_commands(
            cfg.get("commands")
                .and_then(|v| v.as_array())
                .map(|a| a.as_slice())
                .unwrap_or(&[]),
        );
        let only: Option<Vec<String>> = cfg
            .get("secrets")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect());
        let mut senv = user_env(env, only.as_deref());
        if let Some(vars) = cfg.get("variables").and_then(|v| v.as_object()) {
            for (k, v) in vars {
                senv.insert(
                    k.clone(),
                    v.as_str().map(|s| s.to_string()).unwrap_or_else(|| v.to_string()),
                );
            }
        }
        if packages.is_some() {
            for (k, v) in MISE_ENV {
                senv.insert(k.to_string(), v.to_string());
            }
            senv.insert("PATH".into(), "/mise/shims:${PATH}".into());
        }
        let mut lowers = system.clone();
        for from in &inputs.steps {
            if let Some(i) = names.iter().position(|n| n == from)
                && !lowers.contains(&ids[i])
            {
                lowers.push(ids[i].clone());
            }
        }
        let mut deps = Vec::new();
        if inputs.tree {
            let (prev, source) = match &tree {
                Some(t) => t.clone(),
                None => {
                    let source = ensure_source(plan);
                    let anchor = plan
                        .steps
                        .iter()
                        .rev()
                        .find(|s| matches!(s.action, Action::Run { .. }) || is_build_run(s))
                        .map(|s| s.id.clone())
                        .unwrap_or_else(|| source.clone());
                    (anchor, source)
                }
            };
            deps.extend([prev, source.clone()]);
            tree = Some((id.clone(), source));
            tree_ids.push(id.clone());
        } else {
            if let Some((include, exclude)) = inputs.local {
                let files = unique_id(plan, &format!("input-{id}"));
                let what = if include.is_empty() {
                    "the app".to_string()
                } else {
                    include.join(", ")
                };
                insert_before_push(
                    plan,
                    step(
                        &files,
                        format!("files of {what} for step {name}"),
                        Action::Files { include, exclude },
                        vec![],
                    ),
                );
                lowers.push(files);
            }
            commands.insert(0, "mkdir -p /app && cd /app".to_string());
        }
        deps.extend(base_deps.iter().cloned());
        deps.extend(lowers.iter().cloned());
        deps.extend(tools.iter().map(|(_, sid)| sid.clone()));
        deps.dedup();
        if commands.is_empty() {
            commands.push("true".to_string());
        }
        let s = step(
            id,
            format!("step {name}"),
            image_run(
                image.clone(),
                commands,
                senv,
                inputs.tree,
                tools.iter().map(|(t, _)| t.clone()).collect(),
                lowers,
            ),
            deps,
        );
        insert_before_push(plan, s);
        if let Some(outputs) = cfg.get("deployOutputs").and_then(|v| v.as_array()) {
            let (in_tree, include): (Vec<String>, Vec<String>) = output_paths(outputs)
                .into_iter()
                .partition(|p| inputs.tree && (p == "app" || p.starts_with("app/")));
            if let Some(up) = in_tree.iter().find(|p| p.split('/').any(|part| part == "..")) {
                bail!(
                    "step {name:?}: the deployOutputs path {:?} has `..`, and an output of a step over the build must stay inside the app directory",
                    up.strip_prefix("app/").unwrap_or(up)
                );
            }
            if in_tree.iter().any(|p| p == "app") {
                bail!(
                    "step {name:?} takes the build as input, so /app in its deployOutputs would be the whole app: name the paths it writes"
                );
            }
            if !include.is_empty() {
                let layer = unique_id(plan, &format!("layer-{id}"));
                insert_before_push(
                    plan,
                    step(
                        &layer,
                        format!("layer outputs of {name}"),
                        Action::Layer {
                            dest: String::new(),
                            from: LayerFrom::Upper {
                                step: id.clone(),
                                include,
                                exclude: vec![],
                            },
                        },
                        vec![id.clone()],
                    ),
                );
                add_push_dep(plan, &layer);
                plan.image.layers.push(layer);
            }
            if !in_tree.is_empty() {
                let layer = unique_id(plan, &format!("layer-{id}-app"));
                let items = in_tree
                    .iter()
                    .map(|p| p.strip_prefix("app/").unwrap_or(p).to_string())
                    .collect();
                insert_before_push(
                    plan,
                    step(
                        &layer,
                        format!("layer outputs of {name} in the app"),
                        Action::Layer {
                            dest: String::new(),
                            from: LayerFrom::Outputs { items },
                        },
                        vec![id.clone()],
                    ),
                );
                add_push_dep(plan, &layer);
                plan.image.layers.push(layer);
            }
        }
        add_push_dep(plan, id);
    }
    for s in plan.steps.iter_mut() {
        if let Action::Layer {
            from: LayerFrom::WorkDir { .. } | LayerFrom::Paths { .. } | LayerFrom::Outputs { .. },
            ..
        } = &s.action
        {
            for c in &tree_ids {
                if !s.deps.contains(c) {
                    s.deps.push(c.clone());
                }
            }
        }
    }
    plan.facts.insert("custom-steps".into(), ids.join(" "));
    Ok(())
}

/// A list of inputs without `"..."` is everything the image gets, as in Railpack: what the provider would have put in
/// `/app` goes away, with the steps that only served it.
fn drop_default_app_layers(plan: &mut Plan) {
    let mut gone: Vec<String> = plan
        .steps
        .iter()
        .filter(|s| plan.image.layers.contains(&s.id))
        .filter(|s| matches!(&s.action, Action::Layer { dest, .. } if dest == "app" || dest.starts_with("app/")))
        .map(|s| s.id.clone())
        .collect();
    plan.image.layers.retain(|l| !gone.contains(l));
    loop {
        plan.steps.retain(|s| !gone.contains(&s.id));
        for s in plan.steps.iter_mut() {
            s.deps.retain(|d| !gone.contains(d));
        }
        gone = ["install-prod", "npm-fetch-prod"]
            .iter()
            .filter(|id| plan.step(id).is_some() && !plan.steps.iter().any(|s| s.deps.iter().any(|d| d == *id)))
            .map(|id| id.to_string())
            .collect();
        if gone.is_empty() {
            break;
        }
    }
}

pub fn apply_deploy_inputs(plan: &mut Plan, env: &Env) -> Result<()> {
    let Some(raw) = env.vars.get("LAYERPACK_DEPLOY_INPUTS") else {
        return Ok(());
    };
    let inputs: Vec<Value> = serde_json::from_str(raw)?;
    let keeps_default = inputs.iter().any(|i| i == "...");
    for input in inputs.into_iter().filter(|i| i.is_object()) {
        let include: Vec<String> = input
            .get("include")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        if let Some(image) = input.get("image").and_then(|v| v.as_str()) {
            if include.is_empty() {
                bail!("deploy input from image {image} needs an include list");
            }
            let id = unique_id(plan, "layer-input-image");
            insert_before_push(
                plan,
                step(
                    &id,
                    format!("layer {} from {image}", include.join(", ")),
                    Action::Layer {
                        dest: String::new(),
                        from: LayerFrom::Image {
                            image: image.into(),
                            include,
                        },
                    },
                    vec![],
                ),
            );
            add_push_dep(plan, &id);
            plan.image.layers.push(id);
        } else if input.get("local").and_then(|v| v.as_bool()).unwrap_or(false) {
            let source = ensure_source(plan);
            let items: Vec<(String, String)> = include
                .iter()
                .map(|p| {
                    let p = p.trim_start_matches("./").to_string();
                    (p.clone(), p)
                })
                .collect();
            let id = unique_id(plan, "layer-input-local");
            insert_before_push(
                plan,
                step(
                    &id,
                    format!("layer local {}", include.join(", ")),
                    Action::Layer {
                        dest: "app".into(),
                        from: LayerFrom::Paths { items },
                    },
                    vec![source],
                ),
            );
            add_push_dep(plan, &id);
            plan.image.layers.push(id);
        } else if let Some(from) = input.get("step").and_then(|v| v.as_str()) {
            let target = [from.to_string(), format!("custom-{from}")]
                .into_iter()
                .find(|id| matches!(plan.step(id).map(|s| &s.action), Some(Action::ImageRun { .. })));
            match target {
                Some(sid) => {
                    let include = output_paths(&[serde_json::json!({ "include": include })]);
                    let id = unique_id(plan, &format!("layer-input-{sid}"));
                    insert_before_push(
                        plan,
                        step(
                            &id,
                            format!("layer outputs of {sid}"),
                            Action::Layer {
                                dest: String::new(),
                                from: LayerFrom::Upper {
                                    step: sid.clone(),
                                    include,
                                    exclude: vec![],
                                },
                            },
                            vec![sid],
                        ),
                    );
                    add_push_dep(plan, &id);
                    plan.image.layers.push(id);
                }
                None if from == "build" && plan.step("build").is_some() && !include.is_empty() => {
                    if !keeps_default {
                        drop_default_app_layers(plan);
                    }
                    let member = plan.facts.get("workspace-member").cloned();
                    let items = include
                        .iter()
                        .map(|p| {
                            let p = p
                                .trim_start_matches("./")
                                .trim_start_matches("/app/")
                                .trim_end_matches('/');
                            let path = member.as_ref().map_or(p.to_string(), |rel| format!("{rel}/{p}"));
                            (path.clone(), path)
                        })
                        .collect();
                    let id = unique_id(plan, "layer-input-build");
                    insert_before_push(
                        plan,
                        step(
                            &id,
                            format!("layer {} of the build", include.join(", ")),
                            Action::Layer {
                                dest: "app".into(),
                                from: LayerFrom::Paths { items },
                            },
                            vec!["build".into()],
                        ),
                    );
                    add_push_dep(plan, &id);
                    plan.image.layers.push(id);
                }
                None => plan.warnings.push(format!(
                    "deploy input from step {from} ignored: the step does not run in an image"
                )),
            }
        }
    }
    Ok(())
}

pub fn apply_deploy_paths(plan: &mut Plan, env: &Env) {
    let Some(paths) = env.vars.get("LAYERPACK_DEPLOY_PATHS").filter(|p| !p.is_empty()) else {
        return;
    };
    match plan.image.env.iter_mut().find(|(k, _)| k == "PATH") {
        Some((_, v)) => *v = format!("{v}:{paths}"),
        None => plan.image.env.push(("PATH".into(), format!("${{PATH}}:{paths}"))),
    }
}

pub fn apply_all(plan: &mut Plan, env: &Env) -> Result<()> {
    let custom = env
        .vars
        .get("LAYERPACK_CUSTOM_STEPS")
        .and_then(|r| serde_json::from_str::<Vec<Value>>(r).ok())
        .map(|steps| {
            steps.iter().any(|c| {
                c.get("deployOutputs")
                    .and_then(|v| v.as_array())
                    .map(|a| !output_paths(a).is_empty())
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    let build_apt = apply_build_apt(plan, env, custom)?;
    let packages = apply_packages(plan, env);
    apply_custom_steps(plan, env, build_apt.as_deref(), packages.as_deref())?;
    apply_deploy_inputs(plan, env)?;
    apply_deploy_paths(plan, env);
    toposort(plan)?;
    plan.finalize();
    Ok(())
}

pub fn toposort(plan: &mut Plan) -> Result<()> {
    let mut placed: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut pending: Vec<Step> = std::mem::take(&mut plan.steps);
    let known: std::collections::HashSet<String> = pending.iter().map(|s| s.id.clone()).collect();
    while !pending.is_empty() {
        let idx = pending
            .iter()
            .position(|s| s.deps.iter().all(|d| placed.contains(d) || !known.contains(d)))
            .ok_or_else(|| anyhow::anyhow!("plan has a dependency cycle around {}", pending[0].id))?;
        let s = pending.remove(idx);
        placed.insert(s.id.clone());
        plan.steps.push(s);
    }
    Ok(())
}

pub const NATIVE_DEBS: &str = "/app/.layerpack-runtime-debs";
pub const NATIVE_DEBS_FILE: &str = ".layerpack-runtime-debs";

pub fn scan_native_libs(root: &str, out: &str) -> String {
    format!(
        "{{ find {root} -name '*.so*' -type f 2>/dev/null | xargs -r ldd 2>/dev/null | awk '/=> \\//{{print $3}}' | sort -u | while read -r f; do dpkg -S \"$f\" 2>/dev/null || dpkg -S \"$(readlink -f \"$f\")\" 2>/dev/null || dpkg -S \"/usr$f\" 2>/dev/null; done | cut -d: -f1 | sort -u > {out}; true; }}"
    )
}

pub fn install_missing_debs(list: &str, skip: &[&str]) -> String {
    let skip = if skip.is_empty() {
        String::new()
    } else {
        format!("case \" {} \" in *\" $p \"*) continue;; esac; ", skip.join(" "))
    };
    format!(
        "m=''; for p in $(cat {list} 2>/dev/null); do {skip}dpkg -s \"$p\" >/dev/null 2>&1 || m=\"$m $p\"; done; if [ -n \"$m\" ]; then echo \"installing runtime libraries:$m\"; {}; apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends $m >/dev/null && rm -rf /var/lib/apt/lists/*; fi",
        crate::providers::ruby::APT_ARCHIVE_FIX
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn inputs_of_the_build_replace_the_default_image() {
        let tmp = tempfile::tempdir().unwrap();
        let pj = serde_json::json!({
            "scripts": { "build": "node build.js", "start": "node dist/server.js" },
            "dependencies": { "ms": "2.1.3" },
        });
        std::fs::write(tmp.path().join("package.json"), pj.to_string()).unwrap();
        let layers = |inputs: Value| {
            let mut env = Env::default();
            env.vars.insert("LAYERPACK_DEPLOY_INPUTS".into(), inputs.to_string());
            let app = crate::detect::detect_node(tmp.path(), &env).unwrap();
            let mut plan = crate::providers::node::plan(&app, &env, "app").unwrap();
            apply_deploy_inputs(&mut plan, &env).unwrap();
            assert!(plan.steps.iter().all(|s| s.deps.iter().all(|d| plan.step(d).is_some())));
            plan.image.layers
        };
        let dist = serde_json::json!({ "step": "build", "include": ["dist"] });
        let only = layers(serde_json::json!([dist]));
        assert!(only.contains(&"layer-input-build".to_string()));
        assert!(!only.iter().any(|l| l == "layer-deps" || l == "layer-app"));
        let both = layers(serde_json::json!(["...", dist]));
        assert!(both.contains(&"layer-deps".to_string()) && both.contains(&"layer-input-build".to_string()));
    }

    fn planned(config: Value) -> Plan {
        planned_with(config, &Env::default())
    }

    fn planned_with(config: Value, env: &Env) -> Plan {
        let tmp = tempfile::tempdir().unwrap();
        let pj = json!({
            "scripts": { "build": "node build.js", "start": "node dist/server.js" },
            "dependencies": { "ms": "2.1.3" },
        });
        std::fs::write(tmp.path().join("package.json"), pj.to_string()).unwrap();
        std::fs::write(tmp.path().join("layerpack.json"), config.to_string()).unwrap();
        let plan = crate::plan_app(tmp.path(), env).unwrap();
        for s in &plan.steps {
            assert!(s.deps.iter().all(|d| plan.step(d).is_some()), "{s:?}");
        }
        plan
    }

    fn image_step<'a>(plan: &'a Plan, id: &str) -> (bool, &'a [String], &'a [String], &'a [String]) {
        match plan.step(id).map(|s| (&s.action, &s.deps)) {
            Some((
                Action::ImageRun {
                    mount_app,
                    commands,
                    lowers,
                    ..
                },
                deps,
            )) => (*mount_app, commands, lowers, deps),
            other => panic!("{id}: {other:?}"),
        }
    }

    fn files_of<'a>(plan: &'a Plan, id: &str) -> &'a [String] {
        match plan.step(id).map(|s| &s.action) {
            Some(Action::Files { include, .. }) => include,
            other => panic!("{id}: {other:?}"),
        }
    }

    #[test]
    fn a_step_gets_the_files_it_declares_and_no_others() {
        let plan = planned(json!({
            "buildAptPackages": ["curl"],
            "steps": {
                "download": {
                    "commands": ["curl -o /tool https://example.com/tool"],
                    "deployOutputs": ["/tool"],
                },
                "scripts": {
                    "inputs": [{ "local": true, "include": ["scripts", "./data/"] }],
                    "commands": ["sh scripts/gen.sh"],
                    "deployOutputs": ["generated"],
                },
                "copies": {
                    "commands": [
                        { "src": "tool.sh", "dest": "tool.sh" },
                        { "src": "routes/[id]", "dest": "/routes" },
                        { "src": "conf", "dest": "/etc/conf" },
                        "sh tool.sh",
                    ],
                    "deployOutputs": ["."],
                },
                "whole": {
                    "inputs": [{ "local": true, "include": ["scripts"] }, { "local": true }],
                    "commands": [{ "src": ".", "dest": "." }, "make"],
                    "deployOutputs": ["/made"],
                },
                "quiet": {
                    "inputs": [],
                    "commands": ["echo x > /quiet"],
                    "deployOutputs": ["/quiet"],
                },
            },
        }));
        let source = |deps: &[String]| deps.iter().any(|d| d == "source" || d == "build");
        let (mount_app, commands, lowers, deps) = image_step(&plan, "custom-download");
        assert!(!mount_app && !source(deps), "{deps:?}");
        assert_eq!(lowers, ["build-apt"]);
        assert_eq!(
            commands,
            ["mkdir -p /app && cd /app", "curl -o /tool https://example.com/tool"]
        );
        assert!(plan.step("input-custom-download").is_none());
        let noted = |name: &str| {
            plan.warnings
                .iter()
                .filter(|w| w.starts_with(&format!("step {name:?} declares no inputs")))
                .count()
        };
        assert_eq!(noted("download"), 1, "{:?}", plan.warnings);
        assert_eq!(noted("scripts") + noted("copies") + noted("whole") + noted("quiet"), 0);
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains(r#""inputs": [{ "step": "build" }]"#))
        );
        let (mount_app, _, lowers, _) = image_step(&plan, "custom-quiet");
        assert!(!mount_app);
        assert_eq!(lowers, ["build-apt"]);
        assert!(serde_json::to_string(&plan).unwrap().contains("declares no inputs"));

        let (mount_app, _, lowers, deps) = image_step(&plan, "custom-scripts");
        assert!(!mount_app && !source(deps), "{deps:?}");
        assert_eq!(lowers, ["build-apt", "input-custom-scripts"]);
        assert_eq!(files_of(&plan, "input-custom-scripts"), ["scripts", "./data/"]);
        assert!(matches!(
            plan.step("layer-custom-scripts").map(|s| &s.action),
            Some(Action::Layer { from: LayerFrom::Upper { include, .. }, .. }) if include == &["app/generated"]
        ));

        let (mount_app, commands, lowers, _) = image_step(&plan, "custom-copies");
        assert!(!mount_app);
        assert_eq!(lowers, ["build-apt", "input-custom-copies"]);
        assert_eq!(
            files_of(&plan, "input-custom-copies"),
            ["tool.sh", "routes/\\[id]", "conf"]
        );
        assert_eq!(
            commands,
            [
                "mkdir -p /app && cd /app",
                "mkdir -p \"$(dirname '/routes')\" && cp -a '/app/routes/[id]' '/routes'",
                "mkdir -p \"$(dirname '/etc/conf')\" && cp -a '/app/conf' '/etc/conf'",
                "sh tool.sh",
            ]
        );
        assert!(matches!(
            plan.step("layer-custom-copies").map(|s| &s.action),
            Some(Action::Layer { from: LayerFrom::Upper { include, .. }, .. }) if include == &["app"]
        ));

        assert!(files_of(&plan, "input-custom-whole").is_empty());
        assert_eq!(
            image_step(&plan, "custom-whole").1,
            ["mkdir -p /app && cd /app", "make"]
        );
        for layer in plan.steps.iter().filter(|s| {
            matches!(
                &s.action,
                Action::Layer {
                    from: LayerFrom::WorkDir { .. } | LayerFrom::Paths { .. },
                    ..
                }
            )
        }) {
            assert!(!layer.deps.iter().any(|d| d.starts_with("custom-")), "{layer:?}");
        }
        assert_eq!(
            plan.facts["custom-steps"],
            "custom-copies custom-download custom-quiet custom-scripts custom-whole"
        );
    }

    #[test]
    fn a_node_build_takes_the_build_packages_from_their_own_step() {
        let plan = planned(json!({ "buildAptPackages": ["libvips-dev", "curl"] }));
        let (mount_app, commands, lowers, deps) = image_step(&plan, "build");
        assert!(mount_app);
        assert_eq!(commands, ["node build.js"]);
        assert_eq!(lowers, ["build-apt"]);
        assert!(deps.iter().any(|d| d == "build-apt"), "{deps:?}");
        let (mount_app, commands, lowers, _) = image_step(&plan, "build-apt");
        assert!(!mount_app && lowers.is_empty());
        assert!(commands[0].contains("apt-get install -y -qq --no-install-recommends libvips-dev curl"));
        assert_eq!(plan.facts["build-apt-packages"], "libvips-dev curl");
        let installs = plan
            .steps
            .iter()
            .filter(|s| matches!(&s.action, Action::ImageRun { commands, .. } if commands.iter().any(|c| c.contains("apt-get"))))
            .count();
        assert_eq!(installs, 1);
        let same_image = |id: &str| match plan.step(id).map(|s| &s.action) {
            Some(Action::ImageRun { image, .. }) => image.clone(),
            other => panic!("{id}: {other:?}"),
        };
        assert_eq!(same_image("build"), same_image("build-apt"));
        let variables = |plan: &Plan| match plan.step("build-apt").map(|s| &s.action) {
            Some(Action::ImageRun { env, .. }) => env.clone(),
            other => panic!("{other:?}"),
        };
        assert!(variables(&plan).is_empty());
        let mut env = Env::default();
        env.vars
            .insert("https_proxy".into(), "http://proxy.internal:3128".into());
        env.vars.insert("API_TOKEN".into(), "not for apt".into());
        let proxied = planned_with(json!({ "buildAptPackages": ["curl"] }), &env);
        assert_eq!(
            variables(&proxied),
            BTreeMap::from([("https_proxy".to_string(), "{env:https_proxy}".to_string())])
        );
        assert!(!serde_json::to_string(&proxied).unwrap().contains("proxy.internal"));
    }

    #[test]
    fn steps_are_ordered_by_what_they_name_and_a_skipped_step_brings_none() {
        let plan = planned(json!({
            "steps": {
                "a": {
                    "inputs": [{ "step": "build" }, { "step": "z" }],
                    "commands": ["cat /z > /a"],
                    "deployOutputs": ["/a"],
                },
                "z": {
                    "inputs": [{ "step": "build" }],
                    "commands": ["ls > /z"],
                    "deployOutputs": ["/z"],
                },
                "unused": { "inputs": [{ "step": "only-for-unused" }], "commands": ["true"] },
                "only-for-unused": { "inputs": [], "commands": ["exit 1"] },
            },
        }));
        let (_, _, lowers, deps) = image_step(&plan, "custom-a");
        assert_eq!(lowers, ["custom-z"]);
        assert!(deps.iter().any(|d| d == "custom-z"), "{deps:?}");
        assert!(!image_step(&plan, "custom-z").3.iter().any(|d| d == "custom-a"));
        assert_eq!(plan.facts["custom-steps"], "custom-z custom-a");
        for skipped in ["unused", "only-for-unused"] {
            assert!(plan.step(&format!("custom-{skipped}")).is_none(), "{skipped}");
            assert!(
                plan.warnings
                    .iter()
                    .any(|w| w.contains(&format!("{skipped:?} is skipped")))
            );
        }
    }

    #[test]
    fn a_step_takes_the_files_of_the_steps_it_names() {
        let plan = planned(json!({
            "steps": {
                "helper": { "commands": ["echo x > /helper"] },
                "unused": { "commands": ["echo x > /unused"] },
                "over": {
                    "inputs": [{ "step": "helper" }, { "step": "packages:mise" }, "..."],
                    "commands": ["cat /helper > /report"],
                    "deployOutputs": ["/report"],
                },
                "built": {
                    "inputs": [{ "step": "build" }, { "image": "alpine:3", "include": ["/bin/busybox"] }],
                    "commands": ["node dist/post.js"],
                    "deployOutputs": [
                        "/post",
                        "public/sprite.svg",
                        "app/config.json",
                        "dist",
                        "./public/sprite.svg",
                        "/app/dist/assets",
                        "/app/public/sprite.svg",
                    ],
                },
                "after": {
                    "inputs": [{ "step": "built" }],
                    "commands": ["cat public/sprite.svg > /after"],
                    "deployOutputs": ["/after"],
                },
                "last": {
                    "inputs": [{ "step": "install" }, { "step": "over" }],
                    "commands": ["cat /report"],
                    "deployOutputs": ["/last"],
                },
            },
        }));
        assert!(plan.step("custom-unused").is_none());
        assert!(plan.warnings.iter().any(|w| w.contains("\"unused\" is skipped")));
        assert!(!plan.warnings.iter().any(|w| w.contains("\"helper\" is skipped")));
        assert!(
            plan.warnings.iter().any(|w| w.contains("alpine:3")),
            "{:?}",
            plan.warnings
        );

        let (mount_app, _, lowers, deps) = image_step(&plan, "custom-after");
        assert!(
            mount_app,
            "a step that names a step over the build does not see the app it wrote"
        );
        assert_eq!(lowers, ["custom-built"]);
        assert!(deps.iter().any(|d| d == "custom-built") && deps.iter().any(|d| d == "source"));
        let (mount_app, _, lowers, deps) = image_step(&plan, "custom-over");
        assert!(!mount_app);
        assert_eq!(lowers, ["custom-helper"]);
        assert!(deps.iter().any(|d| d == "custom-helper") && !deps.iter().any(|d| d == "source" || d == "build"));
        assert!(!image_step(&plan, "custom-helper").0);

        assert!(matches!(
            plan.step("layer-custom-built").map(|s| &s.action),
            Some(Action::Layer { from: LayerFrom::Upper { include, .. }, .. }) if include == &["post"]
        ));
        assert!(matches!(
            plan.step("layer-custom-built-app").map(|s| &s.action),
            Some(Action::Layer { dest, from: LayerFrom::Outputs { items } })
                if dest.is_empty() && items == &["public/sprite.svg", "app/config.json", "dist"]
        ));
        assert!(plan.step("layer-custom-last-app").is_none());
        let order = |id: &str| plan.image.layers.iter().position(|l| l == id).unwrap();
        assert!(order("layer-custom-built") < order("layer-custom-built-app"));
        let (mount_app, commands, lowers, deps) = image_step(&plan, "custom-built");
        assert!(mount_app && lowers.is_empty());
        assert_eq!(commands, ["node dist/post.js"]);
        assert!(
            deps.iter().any(|d| d == "source") && deps.iter().any(|d| d == "build"),
            "{deps:?}"
        );
        let (mount_app, _, lowers, deps) = image_step(&plan, "custom-last");
        assert!(mount_app);
        assert_eq!(lowers, ["custom-over"]);
        assert!(deps.iter().any(|d| d == "custom-after"), "{deps:?}");
        let app_layers: Vec<&Step> = plan
            .steps
            .iter()
            .filter(|s| {
                matches!(
                    &s.action,
                    Action::Layer {
                        from: LayerFrom::WorkDir { .. } | LayerFrom::Paths { .. },
                        ..
                    }
                )
            })
            .collect();
        assert!(!app_layers.is_empty());
        for layer in app_layers {
            let custom: Vec<&String> = layer.deps.iter().filter(|d| d.starts_with("custom-")).collect();
            assert_eq!(custom, ["custom-built", "custom-after", "custom-last"], "{layer:?}");
        }
    }

    #[test]
    fn the_whole_app_is_not_an_output_of_a_step_over_the_build() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("package.json"),
            r#"{"scripts":{"start":"node server.js"}}"#,
        )
        .unwrap();
        for outside in ["..", "x/..", "app/..", "/app/../etc", "dist/../../x"] {
            let config = json!({
                "steps": { "all": { "inputs": [{ "step": "build" }], "commands": ["true"], "deployOutputs": [outside] } },
            });
            std::fs::write(tmp.path().join("layerpack.json"), config.to_string()).unwrap();
            let err = crate::plan_app(tmp.path(), &Env::default()).unwrap_err();
            assert!(format!("{err:#}").contains("has `..`"), "{outside}: {err:#}");
            assert_eq!(crate::errors::classify(&err), crate::errors::ErrorClass::Config);
        }
        for whole in [".", "./", "/app", "/app/", "/app/."] {
            let config = json!({
                "steps": { "all": { "inputs": [{ "step": "build" }], "commands": ["true"], "deployOutputs": [whole] } },
            });
            std::fs::write(tmp.path().join("layerpack.json"), config.to_string()).unwrap();
            let err = crate::plan_app(tmp.path(), &Env::default()).unwrap_err();
            assert!(
                format!("{err:#}").contains("name the paths it writes"),
                "{whole}: {err:#}"
            );
            assert_eq!(crate::errors::classify(&err), crate::errors::ErrorClass::Config);
        }
    }

    #[test]
    fn steps_that_name_each_other_stop_the_plan() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("package.json"),
            r#"{"scripts":{"start":"node server.js"}}"#,
        )
        .unwrap();
        let config = json!({
            "steps": {
                "a": { "inputs": [{ "step": "b" }], "commands": ["cat /b > /a"], "deployOutputs": ["/a"] },
                "b": { "inputs": [{ "step": "c" }], "commands": ["cat /c > /b"] },
                "c": { "inputs": [{ "step": "a" }], "commands": ["cat /a > /c"] },
            },
        });
        std::fs::write(tmp.path().join("layerpack.json"), config.to_string()).unwrap();
        let err = crate::plan_app(tmp.path(), &Env::default()).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("steps a, b, c of the config take each other as input"),
            "{text}"
        );
        assert_eq!(crate::errors::classify(&err), crate::errors::ErrorClass::Config);
        let own = json!({ "steps": { "a": { "inputs": [{ "step": "a" }, "..."], "commands": ["true"], "deployOutputs": ["/a"] } } });
        std::fs::write(tmp.path().join("layerpack.json"), own.to_string()).unwrap();
        assert!(crate::plan_app(tmp.path(), &Env::default()).is_ok());
    }

    #[test]
    fn commands() {
        let cmds = vec![
            json!("..."),
            json!({ "path": "/usr/games" }),
            json!("cowsay hi"),
            json!({ "src": ".", "dest": "." }),
            json!({ "cmd": "echo x" }),
        ];
        assert_eq!(
            translate_commands(&cmds),
            vec!["export PATH=\"/usr/games:$PATH\"", "cowsay hi", "echo x"]
        );
    }

    #[test]
    fn outputs() {
        let outs = vec![json!({ "include": ["/hello", "dist", "..."] }), json!("./build")];
        assert_eq!(output_paths(&outs), vec!["hello", "app/dist", "app/build"]);
        let same: Vec<Value> = ["/app/", "/app/.", ".", "./", "/opt//tool/", "app/config.json", "/"]
            .iter()
            .map(|p| json!(p))
            .collect();
        assert_eq!(output_paths(&same), vec!["app", "opt/tool"]);
        let spelled: Vec<Value> = [
            "config.json",
            "./config.json",
            "/app/config.json",
            "dist/assets",
            "dist",
            "/dist",
        ]
        .iter()
        .map(|p| json!(p))
        .collect();
        assert_eq!(output_paths(&spelled), vec!["app/config.json", "app/dist", "dist"]);
    }

    #[test]
    fn topo() {
        let mut plan = crate::plan::PlanBuilder::new("x", "shell").plan;
        plan.steps = vec![
            step("b", "b".into(), Action::Push, vec!["a".into()]),
            step("a", "a".into(), Action::CopyBase, vec![]),
            step("c", "c".into(), Action::Push, vec!["b".into(), "missing".into()]),
        ];
        toposort(&mut plan).unwrap();
        let ids: Vec<&str> = plan.steps.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "b", "c"]);
        plan.steps.push(step("d", "d".into(), Action::Push, vec!["e".into()]));
        plan.steps.push(step("e", "e".into(), Action::Push, vec!["d".into()]));
        assert!(toposort(&mut plan).is_err());
    }

    #[test]
    fn mise_specs() {
        assert_eq!(mise_spec("jq"), "jq@latest");
        assert_eq!(mise_spec("pipx:httpie"), "pipx:httpie@latest");
        assert_eq!(mise_spec("node@22"), "node@22");
    }
}
