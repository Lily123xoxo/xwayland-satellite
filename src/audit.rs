//! Append-only audit log: X11 toplevel windows and every touch-mouse gesture with the exact
//! mouse events it produced. One file per local day in `$XWLS_AUDIT_DIR` (default
//! `$XDG_STATE_HOME/touch-mouse`, i.e. `~/.local/state/touch-mouse`). Set `XWLS_AUDIT_DIR` to an
//! empty string to disable it. Under cargo (tests, `cargo run`) it is off unless XWLS_AUDIT_DIR is set. Files from earlier days are compressed with zstd (when it is
//! installed) and never deleted.

use std::fmt::Arguments;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

struct Log {
    dir: PathBuf,
    day: String,
    file: Option<File>,
}

static LOG: Mutex<Option<Option<Log>>> = Mutex::new(None);

unsafe extern "C" {
    // POSIX; not exposed by the libc crate.
    fn tzset();
}

fn audit_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XWLS_AUDIT_DIR") {
        return (!dir.is_empty()).then(|| PathBuf::from(dir));
    }
    // `cargo test` / `cargo run` set this; never let test windows into the real log.
    if std::env::var_os("CARGO_MANIFEST_DIR").is_some() {
        return None;
    }
    let state = std::env::var_os("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(state.join("touch-mouse"))
}

/// (local date, local ISO-8601 timestamp with milliseconds and UTC offset)
fn now_local() -> (String, String) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() as libc::time_t;
    // SAFETY: localtime_r only writes into the tm we pass it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs, &mut tm) };
    let date = format!(
        "{:04}-{:02}-{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday
    );
    let off = tm.tm_gmtoff;
    let sign = if off < 0 { '-' } else { '+' };
    let off = off.abs();
    let stamp = format!(
        "{date}T{:02}:{:02}:{:02}.{:03}{sign}{:02}:{:02}",
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        now.subsec_millis(),
        off / 3600,
        (off % 3600) / 60
    );
    (date, stamp)
}

/// Compress every `*.log` in `dir` other than today's, in the background.
fn compress_old(dir: &std::path::Path, today: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let old: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension().is_some_and(|e| e == "log")
                && p.file_stem().is_some_and(|s| s != today)
        })
        .collect();
    if old.is_empty() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("audit-compress".into())
        .spawn(move || {
            for path in old {
                let _ = std::process::Command::new("zstd")
                    .args(["-q", "-19", "--rm"])
                    .arg(&path)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        });
}

impl Log {
    fn open(&mut self, day: &str) {
        self.day = day.to_string();
        self.file = std::fs::create_dir_all(&self.dir)
            .and_then(|_| {
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(self.dir.join(format!("{day}.log")))
            })
            .map_err(|e| log::warn!("audit log disabled: cannot open {:?}: {e}", self.dir))
            .ok();
        compress_old(&self.dir, day);
    }
}

pub fn write(args: Arguments) {
    let Ok(mut guard) = LOG.lock() else {
        return;
    };
    let log = guard.get_or_insert_with(|| {
        // SAFETY: called once, before any localtime_r, from the only thread that logs.
        unsafe { tzset() };
        audit_dir().map(|dir| Log {
            dir,
            day: String::new(),
            file: None,
        })
    });
    let Some(log) = log.as_mut() else {
        return;
    };
    let (day, stamp) = now_local();
    if day != log.day {
        log.open(&day);
    }
    if let Some(file) = log.file.as_mut()
        && let Err(e) = writeln!(file, "{stamp} {args}")
    {
        log::warn!("audit log write failed: {e}");
        log.file = None;
    }
}

/// Append one line to the audit log: `audit!("touch down finger={id}")`.
#[macro_export]
macro_rules! audit {
    ($($arg:tt)*) => {
        $crate::audit::write(format_args!($($arg)*))
    };
}
