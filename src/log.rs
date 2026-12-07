//! The single error sink. Every `Err` this app swallows must be recorded here.
//!
//! Recording is not notifying: failures the user must act on additionally go through
//! `App::report_error`, which raises the error banner under the toolbar.

use std::cell::Cell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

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

/// error.log, once `install_panic_hook` has started it. Kept open for the app's lifetime:
/// `error` runs on the UI thread, hundreds of times for one document at worst (blocked
/// requests), so a line costs one write rather than a directory check and an open.
static ERROR_LOG: OnceLock<Mutex<LogFile>> = OnceLock::new();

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

thread_local!(static WRITING: Cell<bool> = const { Cell::new(false) });

/// Clears `WRITING` however `record_error` is left, unwinding included.
struct WritingGuard;

impl Drop for WritingGuard {
    fn drop(&mut self) {
        // Fails only while the thread is torn down, when it will not write again.
        WRITING.try_with(|w| w.set(false)).ok();
    }
}

fn record_error(context: &str) {
    let Some(log) = ERROR_LOG.get() else { return };
    // Writing error.log can fail and log that failure, and the panic hook logs through
    // here too: a call made while this thread is already writing stops at the debugger,
    // or it would recurse — and wait forever on the lock below, which this thread holds.
    // Unavailable only while the thread is torn down: skip then.
    if WRITING.try_with(|w| w.replace(true)).unwrap_or(true) {
        return;
    }
    let _writing = WritingGuard;
    // Another thread holds the lock for one write at most, so a panicking thread waits
    // that long and no more. A panic while it was held leaves the file usable: no poison.
    let mut log = log.lock().unwrap_or_else(PoisonError::into_inner);
    if let Err(e) = log.append(&error_log_line(unix_secs(), context)) {
        error(&format!("append {}", log.path.display()), e);
    }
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
    LogFile::new(path.to_path_buf(), max_bytes).append(line)
}

/// Creates `path`'s folder if needed and opens it for appending. std opens with
/// FILE_SHARE_DELETE, so a log held open can still be rotated (by this instance or another).
fn open_append(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::OpenOptions::new().create(true).append(true).open(path)
}

/// Whether `file` is still the file named `path`: not deleted (nor pending deletion) and
/// not renamed away. Two queries on the open handle, no open by path, so it costs far less
/// than the open it saves. Only the file name is compared: the folder never moves, and
/// the handle's full path can legitimately spell it differently (a junction, 8.3 names).
/// A query that fails answers "no", and the log is reopened: the cost of the old way, never
/// a lost line.
fn still_at(file: &std::fs::File, path: &Path) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FILE_NAME_NORMALIZED, FILE_STANDARD_INFO, FileStandardInfo, GETFINALPATHNAMEBYHANDLE_FLAGS,
        GetFileInformationByHandleEx, GetFinalPathNameByHandleW, VOLUME_NAME_NONE,
    };
    let handle = HANDLE(file.as_raw_handle());
    let mut info = FILE_STANDARD_INFO::default();
    let size = size_of::<FILE_STANDARD_INFO>() as u32;
    if unsafe { GetFileInformationByHandleEx(handle, FileStandardInfo, (&raw mut info).cast(), size) }.is_err()
        || info.DeletePending
        || info.NumberOfLinks == 0
    {
        return false;
    }
    let mut buf = vec![0u16; 512];
    let final_path = loop {
        // Returns the length without the NUL, or the size needed (with it) when too small.
        // FILE_NAME_NORMALIZED is 0 (the default), so the flags are just VOLUME_NAME_NONE.
        let flags = GETFINALPATHNAMEBYHANDLE_FLAGS(FILE_NAME_NORMALIZED.0 | VOLUME_NAME_NONE.0);
        let n = unsafe { GetFinalPathNameByHandleW(handle, &mut buf, flags) };
        match n as usize {
            0 => return false,
            n if n < buf.len() => break String::from_utf16_lossy(&buf[..n]),
            n => buf.resize(n, 0),
        }
    };
    let name = final_path.rsplit('\\').next().unwrap_or("");
    path.file_name().is_some_and(|want| want.to_string_lossy().to_lowercase() == name.to_lowercase())
}

/// A capped log: opened on its first line and kept open until it is rotated.
struct LogFile {
    path: PathBuf,
    max_bytes: u64,
    file: Option<std::fs::File>,
}

impl LogFile {
    fn new(path: PathBuf, max_bytes: u64) -> Self {
        LogFile { path, max_bytes, file: None }
    }

    fn append(&mut self, line: &str) -> std::io::Result<()> {
        self.append_with(line, open_append)
    }

    /// `append`, opening through `open` (the tests count the opens).
    fn append_with(
        &mut self,
        line: &str,
        mut open: impl FnMut(&Path) -> std::io::Result<std::fs::File>,
    ) -> std::io::Result<()> {
        // The handle can outlive the file's place at `path`: another instance rotates the
        // log (this handle is then on error.old.log), or the user deletes it. Writing on
        // would put the line where nobody looks — or, past the cap, rotate the other
        // instance's fresh log over the old one.
        if self.file.as_ref().is_some_and(|f| !still_at(f, &self.path)) {
            self.file = None;
        }
        let mut file = match &mut self.file {
            Some(f) => f,
            None => self.file.insert(open(&self.path)?),
        };
        // Rotating is housekeeping; the line is the point. A rotation that fails (the old log
        // held open by another program, two instances panicking at once) must not cost the
        // line, so the log just runs over its cap this time. The size is read from the
        // handle; only past the cap is the path looked at, in case another instance has
        // rotated it since the check above.
        if file.metadata().is_ok_and(|m| m.len() >= self.max_bytes) {
            let reopen = if std::fs::metadata(&self.path).is_ok_and(|m| m.len() >= self.max_bytes) {
                match std::fs::rename(&self.path, self.path.with_extension("old.log")) {
                    Ok(()) => true,
                    Err(e) => {
                        error(&format!("rotate {}", self.path.display()), e);
                        false
                    }
                }
            } else {
                true
            };
            if reopen {
                // Dropped before reopening: if the open fails, the next line retries it
                // instead of writing on into the old log.
                self.file = None;
                file = self.file.insert(open(&self.path)?);
            }
        }
        writeln!(file, "{line}")
    }
}

/// crash.log's line for a panic: where, when and how long the message was — never the
/// message. A panic message can quote the document (slicing it mid-character names the
/// character; `expect` and `assert_eq!` print the values involved), and the document must
/// not end up in a file it was never saved to. The message goes to OutputDebugString (and
/// the console in debug builds) only, as error.log's do.
fn crash_log_line(
    secs: u64,
    location: Option<&std::panic::Location<'_>>,
    payload: &(dyn std::any::Any + Send),
) -> String {
    let at = location.map_or_else(|| "<unknown>".to_owned(), ToString::to_string);
    let length = payload.downcast_ref::<String>().map(String::len).or(payload.downcast_ref::<&str>().map(|s| s.len()));
    match length {
        Some(n) => format!("[{secs}] panic at {at} (message: {n} bytes)"),
        None => format!("[{secs}] panic at {at} (message: not text)"),
    }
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
        ERROR_LOG.get_or_init(|| Mutex::new(LogFile::new(path, LOG_MAX_BYTES)));
    }
    // Debug builds have a console: there the default hook still prints the message and,
    // with RUST_BACKTRACE set, the backtrace.
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let secs = unix_secs();
        // The whole message goes to the debugger only; crash.log gets its outline.
        error("panic", format!("[{secs}] panic: {info}"));
        // crash.log is opened afresh, with no lock: a panic is rare, and this must not
        // wait on a log another frame of this thread may be holding.
        if let Some(path) = crash_log_path()
            && let Err(e) = append_line(&path, &crash_log_line(secs, info.location(), info.payload()))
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
        // A leftover from an earlier run, if any: none is the usual case, and fails.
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
        // A leftover from an earlier run, if any: none is the usual case, and fails.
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

    /// A panic slicing the document mid-character carries up to 256 bytes of it in its
    /// message; crash.log is a file the document was never saved to.
    #[test]
    fn crash_log_keeps_where_and_when_never_the_message() {
        let document = std::hint::black_box(String::from("あいう"));
        let payload = std::panic::catch_unwind(|| document[..1].len()).unwrap_err();
        let here = std::panic::Location::caller();
        let line = super::crash_log_line(1_700_000_000, Some(here), &*payload);
        assert!(!line.contains('あ'), "{line}");
        let at = format!("[1700000000] panic at {}:{}:{} (", here.file(), here.line(), here.column());
        assert!(line.starts_with(&at), "{line}");
        assert!(line.ends_with(" bytes)"), "{line}");
        let other = super::crash_log_line(1, None, &42_u32);
        assert_eq!(other, "[1] panic at <unknown> (message: not text)");
    }

    /// error.log is written from the UI thread, once per swallowed error (a document can
    /// raise hundreds of blocked requests): the file is opened once, not per line.
    #[test]
    fn error_log_is_opened_once_not_per_line() {
        let dir = std::env::temp_dir().join(format!("mymdedit-log-once-{}", std::process::id()));
        // A leftover from an earlier run, if any: none is the usual case, and fails.
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("error.log");
        let mut log = super::LogFile::new(path.clone(), 1024);
        let mut opens = 0;
        for i in 0..50 {
            log.append_with(&format!("line {i}"), |p| {
                opens += 1;
                super::open_append(p)
            })
            .unwrap();
        }
        assert_eq!(opens, 1);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 50);
        assert!(text.starts_with("line 0\n") && text.ends_with("line 49\n"));
        drop(log);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Rotating reopens the log once; the lines on either side land in the right file.
    #[test]
    fn a_kept_open_log_still_rotates() {
        let dir = std::env::temp_dir().join(format!("mymdedit-log-kept-{}", std::process::id()));
        // A leftover from an earlier run, if any: none is the usual case, and fails.
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("error.log");
        let mut log = super::LogFile::new(path.clone(), 16);
        let mut opens = 0;
        for line in ["[1] ERROR a", "[2] ERROR b", "[3] ERROR c", "[4] ERROR d"] {
            log.append_with(line, |p| {
                opens += 1;
                super::open_append(p)
            })
            .unwrap();
        }
        assert_eq!(opens, 2);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[3] ERROR c\n[4] ERROR d\n");
        assert_eq!(std::fs::read_to_string(dir.join("error.old.log")).unwrap(), "[1] ERROR a\n[2] ERROR b\n");
        drop(log);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Two instances share error.log. When one rotates it, the other's handle is left on
    /// error.old.log: writing on there and "rotating" again would rename the fresh log over
    /// the old one, and the old one's lines would be gone.
    #[test]
    fn two_instances_rotating_one_log_lose_nothing() {
        let dir = std::env::temp_dir().join(format!("mymdedit-log-two-{}", std::process::id()));
        // A leftover from an earlier run, if any: none is the usual case, and fails.
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("error.log");
        let mut a = super::LogFile::new(path.clone(), 16);
        let mut b = super::LogFile::new(path.clone(), 16);
        a.append("A1").unwrap();
        b.append("B1").unwrap();
        for line in ["A2", "A3", "A4", "A5", "A6"] {
            a.append(line).unwrap();
        }
        // A has rotated: A1..A5 (with B1) moved aside, A6 in a fresh log.
        let old = std::fs::read_to_string(dir.join("error.old.log")).unwrap();
        assert_eq!(old, "A1\nB1\nA2\nA3\nA4\nA5\n");
        b.append("B2").unwrap();
        a.append("A7").unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("error.old.log")).unwrap(), old);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "A6\nB2\nA7\n");
        drop((a, b));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Deleting the log while the app runs (to start a clean repro, say) must not leave
    /// the rest of the session writing into a file nobody can see.
    #[test]
    fn a_log_deleted_while_open_is_started_again() {
        let dir = std::env::temp_dir().join(format!("mymdedit-log-deleted-{}", std::process::id()));
        // A leftover from an earlier run, if any: none is the usual case, and fails.
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("error.log");
        let mut log = super::LogFile::new(path.clone(), 1024);
        log.append("before").unwrap();
        std::fs::remove_file(&path).unwrap();
        log.append("after 1").unwrap();
        log.append("after 2").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after 1\nafter 2\n");
        // Moved away (as the Recycle Bin does): the log starts again at its own name.
        let moved = dir.join("moved.log");
        std::fs::rename(&path, &moved).unwrap();
        log.append("after 3").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after 3\n");
        assert_eq!(std::fs::read_to_string(&moved).unwrap(), "after 1\nafter 2\n");
        drop(log);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_line_is_written_even_when_the_log_cannot_be_rotated() {
        let dir = std::env::temp_dir().join(format!("mymdedit-log-rotate-{}", std::process::id()));
        // A leftover from an earlier run, if any: none is the usual case, and fails.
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
