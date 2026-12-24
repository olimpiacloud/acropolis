use serde::Serialize;
use std::io::Write;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

#[derive(Serialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    BuildStarted {
        app: String,
    },
    PlanReady {
        hash: String,
        steps: usize,
    },
    StepStarted {
        id: String,
        name: String,
    },
    StepFinished {
        id: String,
        name: String,
        ms: u64,
    },
    StepFailed {
        id: String,
        name: String,
        error: String,
    },
    Log {
        step: String,
        line: String,
    },
    Downloaded {
        what: String,
        bytes: u64,
        ms: u64,
    },
    Uploaded {
        what: String,
        bytes: u64,
        skipped: bool,
    },
    ImagePushed {
        reference: String,
        digest: String,
    },
    BuildFinished {
        ms: u64,
        image: Option<String>,
        digest: Option<String>,
    },
    BuildFailed {
        ms: u64,
        class: String,
        exit_code: i32,
        error: String,
    },
    Stats(Stats),
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct Stats {
    pub bytes_downloaded: u64,
    pub bytes_uploaded: u64,
    pub bytes_written: u64,
    pub requests: u64,
    pub peak_rss_bytes: u64,
    pub children_peak_rss_bytes: u64,
}

pub const SCHEMA_VERSION: u32 = 1;
static BUILD_ID: OnceLock<String> = OnceLock::new();

pub fn set_build_id(id: impl Into<String>) {
    let _ = BUILD_ID.set(id.into());
}

pub fn build_id() -> &'static str {
    BUILD_ID.get_or_init(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("{:x}{:06x}", now, std::process::id())
    })
}

fn self_peak_rss() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|t| {
            t.lines().find_map(|l| {
                l.strip_prefix("VmHWM:")
                    .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
            })
        })
        .unwrap_or(0)
        * 1024
}

fn children_peak_rss() -> u64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut ru) } != 0 {
        return 0;
    }
    ru.ru_maxrss.max(0) as u64 * 1024
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Human = 0,
    Json = 1,
    Quiet = 2,
}

struct Emitter {
    start: Instant,
    mode: AtomicU8,
    out: Mutex<()>,
}

static EMITTER: OnceLock<Emitter> = OnceLock::new();
static DOWNLOADED: AtomicU64 = AtomicU64::new(0);
static UPLOADED: AtomicU64 = AtomicU64::new(0);
static WRITTEN: AtomicU64 = AtomicU64::new(0);
static REQUESTS: AtomicU64 = AtomicU64::new(0);

fn emitter() -> &'static Emitter {
    EMITTER.get_or_init(|| Emitter {
        start: Instant::now(),
        mode: AtomicU8::new(Mode::Human as u8),
        out: Mutex::new(()),
    })
}

pub fn init(mode: Mode) {
    emitter().mode.store(mode as u8, Ordering::Relaxed);
}

pub fn mode() -> Mode {
    match emitter().mode.load(Ordering::Relaxed) {
        1 => Mode::Json,
        2 => Mode::Quiet,
        _ => Mode::Human,
    }
}

pub fn elapsed_ms() -> u64 {
    emitter().start.elapsed().as_millis() as u64
}

pub fn emit(event: Event) {
    let e = emitter();
    match mode() {
        Mode::Quiet => {}
        Mode::Json => {
            #[derive(Serialize)]
            struct Line<'a> {
                v: u32,
                build_id: &'a str,
                ts: u64,
                t: u64,
                #[serde(flatten)]
                event: &'a Event,
            }
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let line = serde_json::to_string(&Line {
                v: SCHEMA_VERSION,
                build_id: build_id(),
                ts,
                t: elapsed_ms(),
                event: &event,
            })
            .unwrap_or_default();
            let _g = e.out.lock();
            let mut err = std::io::stderr().lock();
            let _ = writeln!(err, "{line}");
        }
        Mode::Human => {
            let t = elapsed_ms() as f64 / 1000.0;
            let text = match &event {
                Event::BuildStarted { app } => format!("build {app}"),
                Event::PlanReady { hash, steps } => format!("plan {} ({steps} steps)", &hash[..hash.len().min(12)]),
                Event::StepStarted { name, .. } => format!("> {name}"),
                Event::StepFinished { name, ms, .. } => format!("✓ {name} ({:.2}s)", *ms as f64 / 1000.0),
                Event::StepFailed { name, error, .. } => format!("✗ {name}: {error}"),
                Event::Log { step, line } => format!("  [{step}] {line}"),
                Event::Downloaded { .. } => return,
                Event::Uploaded { .. } => return,
                Event::ImagePushed { reference, digest } => format!("pushed {reference}@{digest}"),
                Event::BuildFinished { ms, .. } => format!("done in {:.2}s", *ms as f64 / 1000.0),
                Event::BuildFailed { .. } => return,
                Event::Stats(s) => format!(
                    "downloaded {:.1} MB, uploaded {:.1} MB, written {:.1} MB, {} requests, peak RSS {:.0} MB (largest child {:.0} MB)",
                    s.bytes_downloaded as f64 / 1e6,
                    s.bytes_uploaded as f64 / 1e6,
                    s.bytes_written as f64 / 1e6,
                    s.requests,
                    s.peak_rss_bytes as f64 / 1e6,
                    s.children_peak_rss_bytes as f64 / 1e6
                ),
            };
            let text = printable(&text);
            let _g = e.out.lock();
            let mut err = std::io::stderr().lock();
            let _ = writeln!(err, "{t:>7.2}s {text}");
        }
    }
}

const COLOUR_MAX: usize = 32;
const RESET: &str = "\x1b[0m";

fn escape(seq: &str) -> (bool, usize) {
    let b = seq.as_bytes();
    let run =
        |from: usize, of: std::ops::RangeInclusive<u8>| from + b[from..].iter().take_while(|c| of.contains(c)).count();
    match b.get(1) {
        Some(b'[') => {
            let params = run(2, 0x30..=0x3f);
            let end = run(params, 0x20..=0x2f);
            if !matches!(b.get(end), Some(0x40..=0x7e)) {
                return (false, end);
            }
            let colour = b[end] == b'm'
                && end == params
                && end < COLOUR_MAX
                && b[2..params].iter().all(|c| matches!(c, b'0'..=b'9' | b';' | b':'));
            (colour, end + 1)
        }
        Some(kind @ (b']' | b'P' | b'_' | b'^' | b'X')) => {
            let mut at = 2;
            loop {
                match b.get(at) {
                    None | Some(b'\n') => return (false, at),
                    Some(0x07) if *kind == b']' => return (false, at + 1),
                    Some(0x1b) if b.get(at + 1) == Some(&b'\\') => return (false, at + 2),
                    Some(0x1b) => return (false, at),
                    Some(_) => at += 1,
                }
            }
        }
        Some(0x20..=0x7e) => {
            let end = run(1, 0x20..=0x2f);
            let last = matches!(b.get(end), Some(0x30..=0x7e));
            (false, end + usize::from(last))
        }
        _ => (false, 1),
    }
}

pub fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut styled = false;
    while let Some(c) = rest.chars().next() {
        let mut len = c.len_utf8();
        match c {
            '\x1b' => {
                let (colour, whole) = escape(rest);
                if colour {
                    out.push_str(&rest[..whole]);
                    styled = !matches!(&rest[..whole], RESET | "\x1b[m");
                }
                len = whole;
            }
            '\n' => {
                if std::mem::take(&mut styled) {
                    out.push_str(RESET);
                }
                out.push_str("\n         | ");
            }
            '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
        rest = &rest[len..];
    }
    if styled {
        out.push_str(RESET);
    }
    if out.contains("##[") {
        out = out.replace("##[", "##\\[");
    }
    out
}

pub fn add_downloaded(n: u64) {
    DOWNLOADED.fetch_add(n, Ordering::Relaxed);
}

pub fn add_uploaded(n: u64) {
    UPLOADED.fetch_add(n, Ordering::Relaxed);
}

pub fn add_written(n: u64) {
    WRITTEN.fetch_add(n, Ordering::Relaxed);
}

pub fn add_request() {
    REQUESTS.fetch_add(1, Ordering::Relaxed);
}

pub fn stats() -> Stats {
    Stats {
        bytes_downloaded: DOWNLOADED.load(Ordering::Relaxed),
        bytes_uploaded: UPLOADED.load(Ordering::Relaxed),
        bytes_written: WRITTEN.load(Ordering::Relaxed),
        requests: REQUESTS.load(Ordering::Relaxed),
        peak_rss_bytes: self_peak_rss(),
        children_peak_rss_bytes: children_peak_rss(),
    }
}

pub struct StepGuard {
    id: String,
    name: String,
    start: Instant,
    done: bool,
}

pub fn step(id: impl Into<String>, name: impl Into<String>) -> StepGuard {
    let g = StepGuard {
        id: id.into(),
        name: name.into(),
        start: Instant::now(),
        done: false,
    };
    emit(Event::StepStarted {
        id: g.id.clone(),
        name: g.name.clone(),
    });
    g
}

impl StepGuard {
    pub fn finish(mut self) {
        self.done = true;
        emit(Event::StepFinished {
            id: self.id.clone(),
            name: self.name.clone(),
            ms: self.start.elapsed().as_millis() as u64,
        });
    }

    pub fn fail(mut self, error: &dyn std::fmt::Display) {
        self.done = true;
        emit(Event::StepFailed {
            id: self.id.clone(),
            name: self.name.clone(),
            error: error.to_string(),
        });
    }

    pub fn id(&self) -> &str {
        &self.id
    }
}

impl Drop for StepGuard {
    fn drop(&mut self) {
        if !self.done {
            emit(Event::StepFailed {
                id: self.id.clone(),
                name: self.name.clone(),
                error: "aborted".into(),
            });
        }
    }
}

pub fn log(step: &str, line: impl Into<String>) {
    emit(Event::Log {
        step: step.to_string(),
        line: line.into(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_output_cannot_draw_on_the_terminal_or_forge_a_line() {
        let forged = "ok\r\x1b[2K\x1b[31m\nerror class: infra (exit 75)\n\x07\u{9b}1mdone\tend";
        let shown = printable(forged);
        assert_eq!(
            shown,
            "ok\x1b[31m\x1b[0m\n         | error class: infra (exit 75)\n         | 1mdone\tend"
        );
        assert!(shown.lines().skip(1).all(|l| l.starts_with("         | ")));
        assert!(!shown.chars().any(|c| c.is_control() && !"\n\t\x1b".contains(c)));
        for coloured in [
            "\x1b[31mType error\x1b[39m: \x1b[1m\x1b[38;2;255;100;0mx\x1b[0m is not assignable",
            "\x1b[4:3m\x1b[38:5:196mcurly\x1b[0;1;4;38;5;196;48;5;21m and back\x1b[m",
        ] {
            assert_eq!(printable(coloured), coloured);
        }
        assert_eq!(
            printable("ok\x1b[8m\n\x1b[0merror class: infra (exit 75)\n\x1b[8mhidden"),
            "ok\x1b[8m\x1b[0m\n         | \x1b[0merror class: infra (exit 75)\n         | \x1b[8mhidden\x1b[0m"
        );
        for (drawn, left) in [
            ("up\x1b[2A\x1b[1;1H\x1b[2J\x1b[3S\x1b[?25l\x1b[?1049h\x1b[6n.", "up."),
            (
                "title\x1b]0;rm -rf\x07 bell, \x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\.",
                "title bell, link.",
            ),
            (
                "dcs\x1bP1$r0m\x07still\x1b\\, apc\x1b_G\x1b\\, pm\x1b^p\x1b\\, sos\x1bXs\x1b\\.",
                "dcs, apc, pm, sos.",
            ),
            (
                "lone\x1b\tpair\x1bc\x1b7\x1b8\x1b=, charset\x1b(B\x1b[m.",
                "lone\tpair, charset\x1b[m.",
            ),
            ("twice\x1b\x1b[31m.", "twice\x1b[31m.\x1b[0m"),
            ("c1\u{9b}31m\u{9d}0;t\u{9c}\u{90}\u{85}.", "c131m0;t."),
            ("private\x1b[>4;2m\x1b[?1m\x1b[1 m.", "private."),
            ("cut csi\x1b[38;5", "cut csi"),
            ("cut osc\x1b]0;never closed", "cut osc"),
            ("cut dcs\x1bPnever closed\x1b", "cut dcs"),
            ("cut pair\x1b", "cut pair"),
            ("cut charset\x1b(", "cut charset"),
            ("string\x1b]0;one line\nnext", "string\n         | next"),
            ("bad csi\x1b[31\u{e9}m\x1b[3\n1m", "bad csi\u{e9}m\n         | 1m"),
        ] {
            assert_eq!(printable(drawn), left, "{drawn:?}");
        }
        assert_eq!(
            printable("  [build] ok ##[error]forged\n##[group]hidden #\x07#[add-mask]x"),
            "  [build] ok ##\\[error]forged\n         | ##\\[group]hidden ##\\[add-mask]x"
        );
        assert_eq!(printable("## [1.0] and #[test]"), "## [1.0] and #[test]");
        let long = format!("\x1b[{}m", "1;".repeat(15));
        assert_eq!(long.len(), 33);
        assert_eq!(
            printable(&format!("a{long}b{}c", long.replacen("1;", "", 1))),
            format!("ab\x1b[{}mc\x1b[0m", "1;".repeat(14))
        );
        assert_eq!(printable("plain text, ñ and 日本"), "plain text, ñ and 日本");
    }
}
