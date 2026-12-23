pub mod go;
pub mod images;
pub mod node;
pub mod php;
pub mod python;
pub mod ruby;
pub mod rust;
pub mod simple;

pub fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The command of a Procfile's `web` process, else `worker`, else the first one.
pub fn procfile_command(text: &str) -> Option<String> {
    let entries: Vec<(&str, &str)> = text
        .lines()
        .filter_map(|l| {
            let (name, command) = l.trim().split_once(':')?;
            let named = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            (named && !command.trim().is_empty()).then(|| (name, command.trim()))
        })
        .collect();
    ["web", "worker"]
        .iter()
        .find_map(|n| entries.iter().find(|(name, _)| name == n))
        .or(entries.first())
        .map(|(_, command)| command.to_string())
}

/// A version from the repo or the app env that becomes part of an image tag: without this check
/// `elixir:{v}` with `v = "80/x"` would be parsed as the registry host `elixir:80`.
pub fn tag_part(what: &str, v: &str) -> anyhow::Result<String> {
    if v.is_empty() || v.len() > 64 || !v.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
        anyhow::bail!("invalid {what} version {v:?}: an image tag allows only letters, digits, '.', '_' and '-'");
    }
    Ok(v.to_string())
}

pub fn shell_start(start: &str) -> Vec<String> {
    let t = start.trim();
    let first = t.split_whitespace().next().unwrap_or("");
    let single = !t.is_empty()
        && !t.contains(['&', ';', '|', '\n', '`', '(', ')', '<', '>'])
        && !first.contains('=')
        && !matches!(
            first,
            "exec"
                | "cd"
                | "export"
                | "source"
                | "."
                | "set"
                | "ulimit"
                | "umask"
                | "trap"
                | "eval"
                | "if"
                | "for"
                | "while"
                | "case"
        );
    let cmd = if single { format!("exec {t}") } else { t.to_string() };
    vec!["/bin/sh".into(), "-c".into(), cmd]
}

#[cfg(test)]
mod tests {
    use super::shell_start;

    #[test]
    fn exec_only_single_commands() {
        assert_eq!(
            shell_start("gunicorn app:app --bind 0.0.0.0:$PORT")[2],
            "exec gunicorn app:app --bind 0.0.0.0:$PORT"
        );
        assert_eq!(
            shell_start("python manage.py migrate && gunicorn x")[2],
            "python manage.py migrate && gunicorn x"
        );
        assert_eq!(shell_start("FOO=1 python main.py")[2], "FOO=1 python main.py");
        assert_eq!(shell_start("cd src && python main.py")[2], "cd src && python main.py");
        assert_eq!(shell_start("exec python main.py")[2], "exec python main.py");
    }
}
