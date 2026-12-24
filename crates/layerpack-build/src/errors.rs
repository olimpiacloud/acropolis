#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    User,
    Infra,
    Config,
    Internal,
}

impl ErrorClass {
    pub fn name(self) -> &'static str {
        match self {
            ErrorClass::User => "user",
            ErrorClass::Infra => "infra",
            ErrorClass::Config => "config",
            ErrorClass::Internal => "internal",
        }
    }

    pub fn exit_code(self) -> i32 {
        match self {
            ErrorClass::User => 1,
            ErrorClass::Internal => 70,
            ErrorClass::Infra => 75,
            ErrorClass::Config => 78,
        }
    }
}

const INFRA: &[&str] = &[
    "is unreachable",
    "rate limited",
    "429 too many requests",
    "500 internal server error",
    "502 bad gateway",
    "503 service unavailable",
    "504 gateway timeout",
    "error sending request",
    "connection refused",
    "connection reset",
    "operation timed out",
    "timed out waiting for response",
    "stalled at",
    "upload side closed",
    "no space left on device",
    "dns error",
    "failed to lookup address",
    "get blob sha256:",
    "falling back to mirror",
    "is on overlayfs",
];

const CONFIG: &[&str] = &[
    "could not detect how to build",
    "no start command found",
    "not supported yet",
    "is not valid json",
    "does not match the config schema",
    "out of sync with package.json",
    "requires credentials",
    "manifest_unknown",
    "has no manifest for",
    "unknown package manager",
    "invalid env",
    "version matches",
    "not found in",
    "does not exist",
    "must stay inside the app directory",
    "must stay inside the build directory",
    "must be a relative path",
    "unsafe install path",
    "resolves outside",
    ", outside of ",
    "points outside",
    "refusing to write outside",
    "over plain http",
    "private or link-local",
    "invalid toolchain version",
    "is not valid utf-8; rename it",
    "limit for files of the app",
    "is not a regular file",
    "invalid apt package",
    "holds an {env:} placeholder",
    "archive has more than",
    "uv wheel",
    "which build steps do not see",
    "take each other as input",
    "would be the whole app",
    "in that step and a",
    "has no mount_setattr",
];

#[derive(Debug)]
pub struct Interrupted(pub String);

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Interrupted {}

fn typed_infra(err: &anyhow::Error) -> bool {
    use std::io::ErrorKind as K;
    err.chain().any(|e| {
        if e.is::<Interrupted>() || e.is::<layerpack_oci::registry::Unreachable>() {
            return true;
        }
        if let Some(r) = e.downcast_ref::<reqwest::Error>() {
            let busy = r
                .status()
                .is_some_and(|s| s.is_server_error() || s == reqwest::StatusCode::TOO_MANY_REQUESTS);
            return busy || r.is_timeout() || r.is_connect() || r.is_body() || (r.is_request() && !r.is_builder());
        }
        e.downcast_ref::<std::io::Error>().is_some_and(|io| {
            io.raw_os_error() == Some(libc::ENOSPC)
                || matches!(
                    io.kind(),
                    K::ConnectionRefused | K::ConnectionReset | K::ConnectionAborted | K::TimedOut | K::StorageFull
                )
        })
    })
}

fn unquoted(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut chars = msg.chars();
    while let Some(c) = chars.next() {
        if !matches!(c, '"' | '`') {
            out.push(c);
            continue;
        }
        let after = chars.as_str();
        let (mut escaped, mut closed) = (false, false);
        for q in chars.by_ref() {
            if escaped {
                escaped = false;
            } else if q == '\\' {
                escaped = true;
            } else if q == c {
                closed = true;
                break;
            }
        }
        if closed {
            out.push(' ');
        } else {
            out.push(c);
            chars = after.chars();
        }
    }
    out
}

pub fn classify(err: &anyhow::Error) -> ErrorClass {
    // A layer with a path twice is Layerpack's fault whatever the path says (it may contain "not found").
    if format!("{err:#}").contains("(overlay2 refuses such layers)")
        || err.chain().any(|e| {
            e.downcast_ref::<layerpack_oci::tar::DuplicatePath>().is_some()
                || e.downcast_ref::<std::io::Error>()
                    .and_then(|io| io.get_ref())
                    .is_some_and(|inner| inner.is::<layerpack_oci::tar::DuplicatePath>())
        })
    {
        return ErrorClass::Internal;
    }
    if let Some(cf) = err
        .chain()
        .find_map(|e| e.downcast_ref::<layerpack_exec::CommandFailed>())
    {
        // What a step prints never changes its class: only the way it ended does.
        return if cf.killed() {
            ErrorClass::Infra
        } else {
            ErrorClass::User
        };
    }
    if typed_infra(err) {
        return ErrorClass::Infra;
    }
    if err.chain().any(|e| e.is::<layerpack_fetch::TooLarge>()) {
        return ErrorClass::Config;
    }
    let msg = format!("{err:#}").to_ascii_lowercase();
    if msg.contains("failed with exit status") || msg.contains("script of ") {
        return ErrorClass::User;
    }
    if msg.contains("timed out after") && msg.contains("layerpack_") {
        return ErrorClass::User;
    }
    let plain = unquoted(&msg);
    if INFRA.iter().any(|m| plain.contains(m)) {
        return ErrorClass::Infra;
    }
    if CONFIG.iter().any(|m| msg.contains(m)) {
        return ErrorClass::Config;
    }
    ErrorClass::Internal
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    #[test]
    fn classes() {
        assert_eq!(
            classify(&anyhow!(
                "step build (run next build): `/bin/sh -c next build` failed with exit status: 1"
            )),
            ErrorClass::User
        );
        assert_eq!(
            classify(&anyhow!("registry-1.docker.io is unreachable")),
            ErrorClass::Infra
        );
        assert_eq!(
            classify(&anyhow!(
                "could not detect how to build /app: no file of a supported language, such as package.json, go.mod or requirements.txt"
            )),
            ErrorClass::Config
        );
        assert_eq!(classify(&anyhow!("index out of bounds")), ErrorClass::Internal);
        assert_eq!(
            classify(&anyhow!(
                "step packages: GET blob sha256:d4c4 from docker.io/library/debian@sha256:a467: 404 Not Found"
            )),
            ErrorClass::Infra
        );
        assert_eq!(classify(&anyhow!("no Node version matches \"99\"")), ErrorClass::Config);
        assert_eq!(
            classify(&anyhow!(
                "step build: preparing the sandbox of step build: the working directory /var/tmp/x is inside /var/tmp, which build steps do not see"
            )),
            ErrorClass::Config
        );
        let failed = |code: i32, tail: &str| {
            use std::os::unix::process::ExitStatusExt;
            anyhow::Error::new(layerpack_exec::CommandFailed::new(
                &["/bin/sh".into(), "-c".into(), "vite build".into()],
                std::process::ExitStatus::from_raw(code << 8),
                vec![tail.into()],
            ))
            .context("step build (run vite build)")
        };
        assert_eq!(
            classify(&failed(
                1,
                "error: zoom.tsx: room not found, connection refused, 503 Service Unavailable"
            )),
            ErrorClass::User
        );
        assert_eq!(classify(&failed(137, "")), ErrorClass::Infra);
        for line in [
            "status code: 429, reason phrase: Too Many Requests (429)",
            "maven-clean-plugin-2.5.pom, status: 429",
            "429 Too Many Requests",
            "registry-1.docker.io is unreachable",
            "out of memory",
        ] {
            assert_eq!(classify(&failed(1, line)), ErrorClass::User, "{line}");
        }
        // A duplicate layer path is a Layerpack bug (exit 70), even when the path reads like a config error.
        let dup = anyhow::Error::new(std::io::Error::other(layerpack_oci::tar::DuplicatePath(
            "app/not found in/x".into(),
        )))
        .context("step layer-deps (layer node_modules)");
        assert_eq!(classify(&dup), ErrorClass::Internal);
        assert_eq!(classify(&dup).exit_code(), 70);
    }

    #[test]
    fn text_of_the_app_cannot_choose_the_infra_class() {
        for (text, class) in [
            ("no Node version matches \"x is unreachable\"", ErrorClass::Config),
            (
                "no Node version matches \"503 service unavailable \\\" rate limited\"",
                ErrorClass::Config,
            ),
            (
                "invalid apt package name \"connection refused\" in LAYERPACK_BUILD_APT_PACKAGES",
                ErrorClass::Config,
            ),
            ("step build: `out of memory` printed by nobody", ErrorClass::Internal),
            ("parsing the name \"oom-kill\"", ErrorClass::Internal),
            ("image env PATH holds an {env:} placeholder", ErrorClass::Config),
        ] {
            assert_eq!(classify(&anyhow!("{text}")), class, "{text}");
        }
        assert_eq!(unquoted("a \"b \\\" c\" d `e` f"), "a   d   f");
        assert_eq!(unquoted("a \"b\" c \"d `e"), "a   c \"d `e");
        assert_eq!(unquoted("a `b \\"), "a `b \\");
        assert_eq!(unquoted("x \"y `z` w"), "x \"y   w");
        for home in ["/srv/5\" disk/work", "/srv/it`s/work"] {
            let on_overlay =
                anyhow!("step build: {home} is on overlayfs, which can't hold the upper dir of an image step");
            assert_eq!(classify(&on_overlay), ErrorClass::Infra, "{home}");
        }
    }

    #[test]
    fn infra_failures_are_known_by_their_type() {
        let unreachable = anyhow::Error::new(layerpack_oci::registry::Unreachable("ghcr.io".into()))
            .context("step base (resolve \"x\")");
        assert_eq!(classify(&unreachable), ErrorClass::Infra);
        let full = anyhow::Error::new(std::io::Error::from_raw_os_error(libc::ENOSPC)).context("writing a layer");
        assert_eq!(classify(&full), ErrorClass::Infra);
        let refused = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
        assert_eq!(classify(&refused), ErrorClass::Infra);
        let stopped = anyhow::Error::new(Interrupted("build interrupted (SIGTERM)".into()));
        assert_eq!(classify(&stopped), ErrorClass::Infra);
        assert_eq!(classify(&anyhow!("build interrupted (SIGTERM)")), ErrorClass::Internal);
        let large = anyhow::Error::new(layerpack_fetch::TooLarge { limit: 64 << 20 }).context("fetching left-pad");
        assert_eq!(classify(&large), ErrorClass::Config);
        assert_eq!(
            classify(&anyhow!("unpacking the cache: archive has more than 2000000 entries")),
            ErrorClass::Config
        );
        assert_eq!(
            classify(&anyhow!("uv wheel unpacks to more than 512 MB")),
            ErrorClass::Config
        );
    }
}
