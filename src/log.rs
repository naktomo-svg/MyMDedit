//! The single error sink. Every `Err` this app swallows must be recorded here.
//!
//! Recording is not notifying: failures the user must act on additionally go through
//! `App::report_error`, which raises the error banner under the toolbar.

use std::cell::Cell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
use windows::core::HSTRING;

/// `context` says where it failed and also goes to error.log, so it must never carry the
/// document's content (a path is fine); `message` stays off the disk and may.
pub fn error(context: &str, message: impl std::fmt::Display) {
    let line = format!("[MyMDedit] ERROR {context}: {message}\n");
    // OutputDebugString rather than a debug-only channel, so release builds still leave
    // a trail that DebugView / a debugger can pick up.
    unsafe { OutputDebugStringW(&HSTRING::from(line.as_str())) };
    #[cfg(debug_assertions)]
    eprint!("{line}");
    record_error(context);
}

/// Where error.log goes once `install_panic_hook` has started it.
static ERROR_LOG: OnceLock<PathBuf> = OnceLock::new();

/// `%LOCALAPPDATA%\MyMDedit\error.log`: without a debugger attached, OutputDebugString
/// goes nowhere, and a release build would keep no record of what it swallowed.
pub fn error_log_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("MyMDedit").join("error.log"))
}

/// error.log's line for a failure at `context`: where and when, never the message.
/// Messages carry URIs from the document (a blocked request, a link) and the like, and
/// the document's content must not end up in a file it was never saved to.
fn error_log_line(secs: u64, context: &str) -> String {
    format!("[{secs}] ERROR {context}")
}

fn record_error(context: &str) {
    thread_local!(static WRITING: Cell<bool> = const { Cell::new(false) });
    let Some(path) = ERROR_LOG.get() else { return };
    // Writing error.log can fail and log that failure: that one stops at the debugger,
    // or it would recurse. Unavailable only while the thread is torn down: skip then.
    if WRITING.try_with(|w| w.replace(true)).unwrap_or(true) {
        return;
    }
    if let Err(e) = append_line_capped(path, &error_log_line(unix_secs(), context), LOG_MAX_BYTES) {
        error(&format!("append {}", path.display()), e);
    }
    // Fails only while the thread is torn down, when it will not write again.
    WRITING.try_with(|w| w.set(false)).ok();
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Records `result`'s error, if any: for calls whose failure the app cannot do anything
/// about, but which must not fail without a trace.
pub fn if_err<T, E: std::fmt::Display>(context: &str, result: Result<T, E>) {
    if let Err(e) = result {
        error(context, e);
    }
}

/// `%LOCALAPPDATA%\MyMDedit\crash.log`. Release builds have no console and are
/// stripped, so a panic would otherwise leave nothing behind.
pub fn crash_log_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("MyMDedit").join("crash.log"))
}

/// Each log's size limit (crash.log, error.log): past it, the log becomes `<name>.old.log`
/// (replacing the one before) and starts afresh, so a failure that recurs every launch
/// cannot grow it forever.
const LOG_MAX_BYTES: u64 = 256 * 1024;

pub fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    append_line_capped(path, line, LOG_MAX_BYTES)
}

fn append_line_capped(path: &Path, line: &str, max_bytes: u64) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Rotating is housekeeping; the line is the point. A rotation that fails (the old log
    // held open by another program, two instances panicking at once) must not cost the
    // line, so the log just runs over its cap this time.
    if std::fs::metadata(path).is_ok_and(|m| m.len() >= max_bytes)
        && let Err(e) = std::fs::rename(path, path.with_extension("old.log"))
    {
        error(&format!("rotate {}", path.display()), e);
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{line}")
}

/// Records every panic before it unwinds. Most panics here happen inside an
/// `extern "system"` callback, where unwinding aborts the process: the hook runs first,
/// so this is the only trace the user (and the next developer) gets.
///
/// Also starts error.log (`error` records to it from then on). Only the app calls this,
/// so the unit tests and the fuzz crate, which compile this module too, never write to
/// the user's log.
pub fn install_panic_hook() {
    if let Some(path) = error_log_path() {
        ERROR_LOG.get_or_init(|| path);
    }
    // Debug builds have a console: there the default hook still prints the message and,
    // with RUST_BACKTRACE set, the backtrace.
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let line = format!("[{}] panic: {info}", unix_secs());
        error("panic", &line);
        if let Some(path) = crash_log_path()
            && let Err(e) = append_line(&path, &line)
        {
            error("crash.log", e);
        }
        if cfg!(debug_assertions) {
            default(info);
        }
    }));
}

#[cfg(test)]
mod tests {
    #[test]
    fn append_line_creates_and_appends() {
        let dir = std::env::temp_dir().join(format!("mymdedit-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("crash.log");
        super::append_line(&path, "one").unwrap();
        super::append_line(&path, "two").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        // Past the cap the log moves aside and starts again; only one old copy is kept.
        super::append_line_capped(&path, "three", 4).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "three\n");
        assert_eq!(std::fs::read_to_string(path.with_extension("old.log")).unwrap(), "one\ntwo\n");
        super::append_line_capped(&path, "four", 4).unwrap();
        assert_eq!(std::fs::read_to_string(path.with_extension("old.log")).unwrap(), "three\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn error_log_keeps_where_and_when_never_the_message() {
        assert_eq!(
            super::error_log_line(1_700_000_000, "PreviewRequestBlocked"),
            "[1700000000] ERROR PreviewRequestBlocked"
        );
    }

    #[test]
    fn error_log_is_capped_like_crash_log() {
        let dir = std::env::temp_dir().join(format!("mymdedit-errlog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("error.log");
        super::append_line_capped(&path, &super::error_log_line(1, "a"), 16).unwrap();
        super::append_line_capped(&path, &super::error_log_line(2, "b"), 16).unwrap();
        // Over the cap: moved aside to error.old.log, and the log starts again.
        super::append_line_capped(&path, &super::error_log_line(3, "c"), 16).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[3] ERROR c\n");
        assert_eq!(std::fs::read_to_string(dir.join("error.old.log")).unwrap(), "[1] ERROR a\n[2] ERROR b\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_line_is_written_even_when_the_log_cannot_be_rotated() {
        let dir = std::env::temp_dir().join(format!("mymdedit-log-rotate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("crash.log");
        super::append_line(&path, "one").unwrap();
        // A directory where crash.old.log should go: the rename cannot succeed.
        std::fs::create_dir_all(path.with_extension("old.log")).unwrap();
        super::append_line_capped(&path, "panic line", 4).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\npanic line\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
