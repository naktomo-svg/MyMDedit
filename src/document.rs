//! Reading and writing documents in the exact form they were found on disk.
//!
//! A read returns an [`OpenedDocument`] carrying the [`DocumentFormat`] (charset, BOM,
//! line-break style) it detected, and [`save_atomic`] requires that format back. Writing
//! a file in a different form than it was read in is how a UTF-8-with-BOM file silently
//! loses its BOM and a LF file comes back from a one-line edit with every line changed —
//! so do not add a read or save path that drops it.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};

use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, HANDLE, WIN32_ERROR,
};
use windows::Win32::Storage::FileSystem::{
    FILE_TYPE_DISK, GetFileType, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW,
};
use windows::core::HSTRING;

use crate::line_endings::{self, LineEnding};
use crate::log;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Charset {
    Utf8,
    Utf16Le,
    Utf16Be,
    Utf32Le,
    Utf32Be,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocumentFormat {
    pub charset: Charset,
    pub has_bom: bool,
    /// Defaults to CRLF, which is what a document never read from disk is saved as.
    pub line_ending: LineEnding,
}

impl Default for DocumentFormat {
    fn default() -> Self {
        Self { charset: Charset::Utf8, has_bom: false, line_ending: LineEnding::Crlf }
    }
}

impl DocumentFormat {
    fn bom_len(&self) -> usize {
        if !self.has_bom {
            return 0;
        }
        match self.charset {
            Charset::Utf8 => 3,
            Charset::Utf16Le | Charset::Utf16Be => 2,
            Charset::Utf32Le | Charset::Utf32Be => 4,
        }
    }
}

/// Identifies the charset from a BOM, or `None` when the bytes carry none.
///
/// Order matters: the UTF-32 LE BOM (FF FE 00 00) begins with the UTF-16 LE BOM
/// (FF FE), so it must be tested first or every UTF-32 LE file is misread as UTF-16.
pub fn detect_bom(bytes: &[u8]) -> Option<Charset> {
    match bytes {
        [0xFF, 0xFE, 0x00, 0x00, ..] => Some(Charset::Utf32Le),
        [0x00, 0x00, 0xFE, 0xFF, ..] => Some(Charset::Utf32Be),
        [0xEF, 0xBB, 0xBF, ..] => Some(Charset::Utf8),
        [0xFF, 0xFE, ..] => Some(Charset::Utf16Le),
        [0xFE, 0xFF, ..] => Some(Charset::Utf16Be),
        _ => None,
    }
}

#[derive(Debug)]
pub enum ReadError {
    Io(io::Error),
    /// The bytes are not valid in the detected charset (for BOM-less input, realistically
    /// a Shift-JIS file; for a BOM'd UTF-16/32 file, a damaged one).
    InvalidEncoding(Charset),
    /// Decodes fine but contains U+0000 (realistically: BOM-less UTF-16). Every Win32
    /// text API the editor uses stops at the first NUL, so the rest would be silently
    /// dropped from view — and then from the file on the next save.
    ContainsNul,
    /// Decodes fine but contains `ch` (first seen on 1-based `line`), which RichEdit swaps
    /// for another character of the same length — so the editor's length check cannot see
    /// it, and saving would write the substitute over the original.
    EditorReplaces {
        ch: char,
        line: usize,
    },
}

impl Charset {
    fn label(self) -> &'static str {
        match self {
            Charset::Utf8 => "UTF-8",
            Charset::Utf16Le | Charset::Utf16Be => "UTF-16",
            Charset::Utf32Le | Charset::Utf32Be => "UTF-32",
        }
    }
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::Io(e) => write!(f, "{e}"),
            ReadError::InvalidEncoding(Charset::Utf8) => f.write_str(
                "このファイルは UTF-8 として読み取れませんでした。Shift-JIS など、このアプリが対応していない文字コードの可能性があります。ファイルは変更していません。",
            ),
            ReadError::InvalidEncoding(c) => write!(
                f,
                "このファイルは {} として読み取れませんでした。ファイルが壊れている可能性があります。ファイルは変更していません。",
                c.label()
            ),
            ReadError::ContainsNul => f.write_str(CONTAINS_NUL_MESSAGE),
            ReadError::EditorReplaces { ch, line } => write!(
                f,
                "このファイルには {}(U+{:04X})が含まれているため開けません({line} 行目)。エディタがこの文字を別の文字に置き換えるため、保存するとファイルの中身が変わってしまいます。ファイルは変更していません。",
                replaced_char_name(*ch),
                *ch as u32
            ),
        }
    }
}

/// Whether RichEdit swaps `c` for another character of the same length when it is put in
/// with `EM_SETTEXTEX` and read back with `EM_GETTEXTEX` (plain-text mode, as `editor.rs`
/// creates it). Found by probing the real control with every code point except U+0000,
/// U+000D and surrogates (Windows 11, Msftedit.dll, 2026-12): U+2028 comes back as `\v`,
/// U+2029 as `\r`, and all the rest as a space. U+000A also comes back as `\r`, but the
/// editor never sees one — `editor::editor_units` turns every line break into `\r` first and
/// saving restores the file's own. The length is unchanged, so the editor's length check
/// cannot catch any of these; the file is refused instead.
pub fn editor_replaces(c: char) -> bool {
    matches!(c, '\u{0007}' | '\u{2028}' | '\u{2029}' | '\u{FDD0}'..='\u{FDEF}' | '\u{FFF9}'..='\u{FFFF}')
}

/// Every name is the Japanese name, a space, then the Unicode name (or alias, for BEL).
/// Noncharacters have no Unicode name; NONCHARACTER is their category.
fn replaced_char_name(c: char) -> &'static str {
    match c {
        '\u{0007}' => "ベル文字 BEL",
        '\u{2028}' => "行区切り文字 LINE SEPARATOR",
        '\u{2029}' => "段落区切り文字 PARAGRAPH SEPARATOR",
        '\u{FFF9}' => "行間注釈の始まり INTERLINEAR ANNOTATION ANCHOR",
        '\u{FFFA}' => "行間注釈の区切り INTERLINEAR ANNOTATION SEPARATOR",
        '\u{FFFB}' => "行間注釈の終わり INTERLINEAR ANNOTATION TERMINATOR",
        '\u{FFFC}' => "オブジェクト置換文字 OBJECT REPLACEMENT CHARACTER",
        '\u{FFFD}' => "置換文字 REPLACEMENT CHARACTER",
        _ => "非文字 NONCHARACTER",
    }
}

/// The first character in `text` that `editor_replaces`, with its 1-based line, counted by
/// `line_endings::count_lines` (CRLF, LF and a lone CR each end one).
fn first_editor_replaced(text: &str) -> Option<(char, usize)> {
    let (at, ch) = text.char_indices().find(|&(_, c)| editor_replaces(c))?;
    // Only on the way to refusing the file, so the UTF-16 copy of the prefix costs nothing
    // that matters. The prefix ends before `ch`, so it never splits a CRLF.
    let before: Vec<u16> = text[..at].encode_utf16().collect();
    Some((ch, line_endings::count_lines(&before)))
}

/// The editor's UTF-16 as a String. A lone surrogate (pasteable, already corrupt) cannot
/// be represented in any charset this app writes, so it becomes U+FFFD — but the caller
/// is told, so the substitution is never silent.
pub fn text_from_editor(units: &[u16]) -> (String, bool) {
    match String::from_utf16(units) {
        Ok(s) => (s, false),
        Err(_) => (String::from_utf16_lossy(units), true),
    }
}

pub const CONTAINS_NUL_MESSAGE: &str = "このファイルには NUL 文字が含まれているため開けません。BOM のない UTF-16 など、このアプリが対応していない形式の可能性があります。ファイルは変更していません。";

/// Strictly decodes `bytes`. Strictness is the point: substituting U+FFFD for
/// undecodable input is what destroys non-UTF-8 files, because saving then writes the
/// replacement characters over the original bytes irreversibly. Refusing to open
/// leaves the file untouched.
///
/// Takes the buffer by value so UTF-8 — nearly every file — becomes the String in place:
/// at `MAX_DOCUMENT_BYTES`, a copy would hold the file in memory twice.
pub fn decode(mut bytes: Vec<u8>) -> Result<(String, DocumentFormat), ReadError> {
    let (charset, has_bom) = match detect_bom(&bytes) {
        Some(c) => (c, true),
        None => (Charset::Utf8, false),
    };
    let mut format = DocumentFormat { charset, has_bom, line_ending: LineEnding::Crlf };
    let body = &bytes[format.bom_len()..];

    let invalid = || ReadError::InvalidEncoding(charset);
    let text = match charset {
        Charset::Utf8 => {
            bytes.drain(..format.bom_len());
            String::from_utf8(bytes).map_err(|_| invalid())?
        }
        Charset::Utf16Le | Charset::Utf16Be => {
            let (chunks, rest) = body.as_chunks::<2>();
            if !rest.is_empty() {
                return Err(invalid());
            }
            let units: Vec<u16> = chunks
                .iter()
                .map(|&c| if charset == Charset::Utf16Le { u16::from_le_bytes(c) } else { u16::from_be_bytes(c) })
                .collect();
            String::from_utf16(&units).map_err(|_| invalid())?
        }
        Charset::Utf32Le | Charset::Utf32Be => {
            let (chunks, rest) = body.as_chunks::<4>();
            if !rest.is_empty() {
                return Err(invalid());
            }
            chunks
                .iter()
                .map(|&c| {
                    let v = if charset == Charset::Utf32Le { u32::from_le_bytes(c) } else { u32::from_be_bytes(c) };
                    char::from_u32(v).ok_or_else(invalid)
                })
                .collect::<Result<String, _>>()?
        }
    };

    // Checked after decoding, so it covers every charset — UTF-16/32 decode NUL too.
    if text.contains('\0') {
        return Err(ReadError::ContainsNul);
    }
    if let Some((ch, line)) = first_editor_replaced(&text) {
        return Err(ReadError::EditorReplaces { ch, line });
    }
    format.line_ending = line_endings::detect(&text);
    Ok((text, format))
}

/// Encodes `text` (whose line breaks must already be normalized) in `format`,
/// BOM included when the format had one.
pub fn encode(text: &str, format: &DocumentFormat) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 4);
    match format.charset {
        Charset::Utf8 => {
            if format.has_bom {
                out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
            }
            out.extend_from_slice(text.as_bytes());
        }
        Charset::Utf16Le | Charset::Utf16Be => {
            let le = format.charset == Charset::Utf16Le;
            let iter = format.has_bom.then_some(0xFEFFu16).into_iter().chain(text.encode_utf16());
            for unit in iter {
                out.extend_from_slice(&if le { unit.to_le_bytes() } else { unit.to_be_bytes() });
            }
        }
        Charset::Utf32Le | Charset::Utf32Be => {
            let le = format.charset == Charset::Utf32Le;
            let iter = format.has_bom.then_some(0xFEFFu32).into_iter().chain(text.chars().map(u32::from));
            for v in iter {
                out.extend_from_slice(&if le { v.to_le_bytes() } else { v.to_be_bytes() });
            }
        }
    }
    out
}

pub struct OpenedDocument {
    pub path: PathBuf,
    pub content: String,
    pub format: DocumentFormat,
    /// How the file looked just before it was read; `None` if that could not be told.
    pub stamp: Option<FileStamp>,
}

/// The largest document `read` accepts. Far past anything the editor handles well (and
/// the preview stops at ~2MB anyway), but small enough that reading, decoding and the
/// editor's UTF-16 copy cannot exhaust memory — an allocation failure aborts the
/// process, with no panic and no crash log.
pub const MAX_DOCUMENT_BYTES: u64 = 64 * 1024 * 1024;

/// Reads the whole file, or fails with `FileTooLarge` past `max` bytes. Counts what is
/// actually read rather than trusting the file's reported length, which can grow while
/// it is read (or be meaningless, as for a device or a pipe).
///
/// The reported length still sizes the buffer, capped at one byte past `max` (all the
/// limit check ever reads): grown while reading instead, it doubled its way to about twice
/// the file. The allocation is a fallible one, so running out of memory is an error, not
/// an abort.
pub fn read_at_most(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let file = open_disk_file(path)?;
    let expected = file.metadata().map_or(0, |m| m.len()).min(max + 1);
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(usize::try_from(expected).unwrap_or(usize::MAX)).map_err(|e| {
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            format!("ファイルを読み込むためのメモリを確保できませんでした（{e}）。ファイルは変更していません。"),
        )
    })?;
    file.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!(
                "ファイルが大きすぎるため開けません（上限は {} MB です）。ファイルは変更していません。",
                max / (1024 * 1024)
            ),
        ));
    }
    Ok(bytes)
}

/// Opens `path` for reading, refusing anything that is not a file on disk. Every read of a
/// path the app did not create itself goes through this.
pub fn open_disk_file(path: &Path) -> io::Result<fs::File> {
    let file = fs::File::open(path)?;
    // Checked on the opened handle, not the path: CreateFile happily opens CON, NUL, COM
    // ports and (remote) named pipes, and reading one can block until its writer goes away.
    if unsafe { GetFileType(HANDLE(file.as_raw_handle())) } != FILE_TYPE_DISK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "通常のファイルではないため開けません（デバイスやパイプは開けません）。",
        ));
    }
    Ok(file)
}

/// What a file looked like on disk at one moment, to notice another program changing it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStamp {
    modified: std::time::SystemTime,
    len: u64,
}

pub fn stamp(path: &Path) -> io::Result<FileStamp> {
    let meta = fs::metadata(path)?;
    Ok(FileStamp { modified: meta.modified()?, len: meta.len() })
}

#[derive(Debug, PartialEq, Eq)]
pub enum DiskChange {
    Unchanged,
    /// Differs from the recorded stamp; holds the new one.
    Modified(FileStamp),
    Missing,
}

/// Whether `e` is the OS saying "no such file or folder" (ERROR_FILE_NOT_FOUND,
/// ERROR_PATH_NOT_FOUND). `ErrorKind::NotFound` is wider: std maps ERROR_BAD_NETPATH (an
/// unreachable server), ERROR_BAD_NET_NAME (a share that does not answer) and
/// ERROR_INVALID_DRIVE to it as well, and those say nothing about the path itself. Without
/// an OS code, the kind is all there is.
///
/// Not the whole answer to "is it gone": a drive letter with no drive behind it (removed,
/// or a mapped drive that is disconnected) also answers ERROR_PATH_NOT_FOUND. That is
/// `is_gone`.
pub fn says_not_there(e: &io::Error) -> bool {
    match e.raw_os_error() {
        Some(code) => matches!(WIN32_ERROR(code as u32), ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND),
        None => e.kind() == io::ErrorKind::NotFound,
    }
}

/// The root `path` lives under: `C:\`, `\\server\share\`, `\\?\C:\`, `\\?\UNC\server\share\`.
/// `None` when there is no root to look at: a relative path, a drive-relative one (`C:d`)
/// or a root-relative one (`\d`), whose root depends on the working directory.
pub fn path_root(path: &Path) -> Option<PathBuf> {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else { return None };
    // `\\?\UNC\server\share` with no trailing separator has no RootDir, yet names a share.
    let share = matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..));
    if !share && parts.next() != Some(Component::RootDir) {
        return None;
    }
    let mut root = PathBuf::from(prefix.as_os_str());
    root.push(Component::RootDir);
    Some(root)
}

/// `is_gone`, with the look at the root handed in (`root_reachable`), so the decision can
/// be tested without a drive or a network. The root is looked at only when `e` says "not
/// there": every other error is decided without it, and a share that is down blocks.
pub fn is_gone_with(e: &io::Error, path: &Path, root_reachable: impl FnOnce(&Path) -> bool) -> bool {
    if !says_not_there(e) {
        return false;
    }
    match path_root(path) {
        Some(root) => root_reachable(&root),
        None => true,
    }
}

/// Whether the failure `e` on `path` means the path does not exist, as opposed to its
/// drive or share being out of reach right now. Callers act on it destructively (drop a
/// recent folder, report the document deleted, take settings as never written), so
/// anything that may well pass must not count: only the OS saying "no such file or
/// folder" (`says_not_there`), and then only if the root of `path` — the drive or the
/// share — answers. A drive letter with nothing behind it answers ERROR_PATH_NOT_FOUND
/// for everything on it, deleted or not.
///
/// May touch the disk (the root), and only for "not there" errors; on a local drive that
/// is quick, but call it where the failed access itself was acceptable to block on.
pub fn is_gone(e: &io::Error, path: &Path) -> bool {
    is_gone_with(e, path, root_reachable)
}

/// Whether the drive or share at `root` answers at all. Access denied is an answer.
fn root_reachable(root: &Path) -> bool {
    match fs::metadata(root) {
        Ok(_) => true,
        Err(e) => e.kind() == io::ErrorKind::PermissionDenied,
    }
}

/// Compares the file with `recorded`. A file that cannot be inspected for any reason but
/// being gone (a dropped network drive, a sharing violation) counts as unchanged: there
/// is nothing the user could do about it, and asking again on every activation would nag.
/// "Gone" is `is_gone`, not `ErrorKind::NotFound`, which an unreachable share also reports.
/// Runs on a worker thread (`app/disk_check.rs`): the stat, and the look at the root
/// `is_gone` may add, can block.
pub fn check_disk(path: &Path, recorded: FileStamp) -> DiskChange {
    match stamp(path) {
        Ok(now) if now == recorded => DiskChange::Unchanged,
        Ok(now) => DiskChange::Modified(now),
        Err(e) if is_gone(&e, path) => DiskChange::Missing,
        Err(e) => {
            log::error(&format!("check_disk({})", path.display()), &e);
            DiskChange::Unchanged
        }
    }
}

pub fn read(path: &Path) -> Result<OpenedDocument, ReadError> {
    // Every document enters the app here, so this is where its path becomes absolute. A
    // relative one (`MyMDedit.exe docs\a.md`) would otherwise be kept as is: recorded as a
    // recent folder that means something else from another working directory, and saved
    // relative to whatever the working directory is at save time.
    let path = &std::path::absolute(path).map_err(ReadError::Io)?;
    // Taken before reading: a change that lands mid-read then still shows up later as a
    // difference, rather than being folded into the stamp unseen.
    // Without one, the external-change check and the overwrite check before saving are
    // off for this document until it is next read or saved: logged here, and the user is
    // told once the document is open (`App::warn_if_untracked`).
    let stamp = stamp(path).inspect_err(|e| log::error(&format!("read stamp({})", path.display()), e)).ok();
    let bytes = read_at_most(path, MAX_DOCUMENT_BYTES).map_err(ReadError::Io)?;
    let (content, format) = decode(bytes).inspect_err(|e| {
        if !matches!(e, ReadError::Io(_)) {
            log::error(&format!("read({})", path.display()), e);
        }
    })?;
    Ok(OpenedDocument { path: path.to_path_buf(), content, format, stamp })
}

/// Writes `content` to `path` in `format` without ever leaving `path` half-written.
///
/// The bytes go to a sibling temp file first (a sibling, not %TEMP%, so the swap stays
/// on one volume) and are then swapped in. A disk-full, a dropped network drive or a
/// crash midway leaves the original intact rather than truncated.
///
/// Returns the stamp of the version written, for the external-change check to compare the
/// disk with, or `None` (logged) when it could not be taken — the caller must then let
/// the user know that check is off. Taken as part of writing (`stamp_after_swap`), so a
/// write by another program that lands right after the swap is not taken for ours.
pub fn save_atomic(path: &Path, content: &str, format: &DocumentFormat) -> io::Result<Option<FileStamp>> {
    save_atomic_with(path, content, format, &SYSTEM_FILE_OPS)
}

/// Whether the target or one of its siblings exists is asked through `ops.exists`, which
/// can answer "cannot tell" (`Err`). Every decision taken on it leans the safe way then:
/// nothing is overwritten or created on a guess, and nothing that may be the only copy of
/// something is deleted.
fn save_atomic_with(
    path: &Path,
    content: &str,
    format: &DocumentFormat,
    ops: &FileOps,
) -> io::Result<Option<FileStamp>> {
    let full = resolve_symlink(&std::path::absolute(path)?)?;
    let dir = full
        .parent()
        .ok_or_else(|| io::Error::other(format!("保存先のフォルダを特定できませんでした: {}", path.display())))?;
    let file_name = full.file_name().unwrap_or_default();
    let temp = dir.join(sibling_name(file_name, &format!(".{:016x}.tmp", random_u64())));

    let backup = dir.join(sibling_name(file_name, &format!(".{:016x}.bak", random_u64())));

    let bytes = encode(&line_endings::normalize(content, format.line_ending), format);
    // Not knowing whether the target exists is not knowing which way to write it: taken
    // for "no", the save would fail on the existing file with a misleading error. Stop
    // here, before anything is created.
    let existed = (ops.exists)(&full)?;
    // Set once the temp file is complete: a failure before that (disk full while writing)
    // left the target untouched, and the temp file holds nothing worth keeping.
    let mut swapping = false;
    let result = (|| -> io::Result<Option<FileStamp>> {
        {
            let mut file = fs::File::create_new(&temp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        // Nobody else knows the temp file's name, so this is the version we wrote.
        let written =
            stamp(&temp).inspect_err(|e| log::error(&format!("save_atomic stamp({})", temp.display()), e)).ok();
        swapping = true;
        if existed {
            swap_into_place(&full, &temp, &backup, ops)?
        } else {
            (ops.rename)(&temp, &full, false)?
        }
        Ok(stamp_after_swap(&full, &bytes, written))
    })();

    match &result {
        // The target was there before and is gone now (or cannot be told to be there): the
        // temp file may be the only copy of the document on disk, so it must survive —
        // unless it is known to be gone — and the user must learn where it is.
        Err(e)
            if swapping
                && existed
                && !matches!((ops.exists)(&full), Ok(true))
                && !matches!((ops.exists)(&temp), Ok(false)) =>
        {
            return Err(io::Error::new(
                e.kind(),
                format!("{e}（保存しようとした内容は {} に残しています）", temp.display()),
            ));
        }
        // Otherwise the target holds either the original or the new content, so a
        // leftover temp file is debris. Never let cleanup replace the real outcome.
        _ => remove_if_exists(&temp),
    }
    result
}

/// The stamp to record for the version just swapped in at `full`, `written` being the temp
/// file's just before the swap.
///
/// Usually the two match and that is the end of it: nothing touched the file in between.
/// They do not when ReplaceFile copied the original's alternate streams onto it (the
/// Zone.Identifier a browser gives a download), which moves its last-write time on — and
/// recording `written` then made every save end in a false 上書きしますか / 読み込み直しますか.
/// Nor do they when another program wrote the file in between; recording the disk's stamp
/// then would take its version for ours, and the next save would overwrite it unasked.
/// Reading the file back tells the two apart (only in this case, so an ordinary save never
/// pays for it): our bytes, still at the same stamp, are ours.
///
/// `None` (logged) when that cannot be settled; the caller tells the user the check is off.
fn stamp_after_swap(full: &Path, bytes: &[u8], written: Option<FileStamp>) -> Option<FileStamp> {
    let now = stamp(full)
        .inspect_err(|e| log::error(&format!("save_atomic stamp after the swap({})", full.display()), e))
        .ok()?;
    if written == Some(now) {
        return Some(now);
    }
    match read_at_most(full, bytes.len() as u64) {
        Ok(on_disk) if on_disk == bytes && stamp(full).is_ok_and(|again| again == now) => Some(now),
        // Someone else's version: record ours, so the difference shows.
        Ok(_) => written,
        Err(e) if e.kind() == io::ErrorKind::FileTooLarge => written,
        Err(e) => {
            log::error(&format!("save_atomic read back({})", full.display()), &e);
            None
        }
    }
}

/// The longest a single path component may be (NTFS, FAT32, exFAT), in UTF-16 units.
/// `longPathAware` lifts the limit on the whole path only, not this one.
const MAX_COMPONENT_UNITS: usize = 255;

/// `file_name` followed by `suffix`, as the name of a file next to it. The original name
/// is cut short (counted in UTF-16 units, never between the halves of a surrogate pair) so
/// the result never exceeds a path component's limit: a name that is already near the
/// limit must still be savable, and appending to it in full made that impossible.
fn sibling_name(file_name: &OsStr, suffix: &str) -> OsString {
    let suffix: Vec<u16> = suffix.encode_utf16().collect();
    let mut units: Vec<u16> = file_name.encode_wide().collect();
    units.truncate(MAX_COMPONENT_UNITS.saturating_sub(suffix.len()));
    if units.last().is_some_and(|u| (0xD800..0xDC00).contains(u)) {
        units.pop();
    }
    units.extend(suffix);
    OsString::from_wide(&units)
}

/// The file a symbolic link at `full` points to, or `full` itself. The save swaps a new
/// file in at the path it is given: given the link, ReplaceFile refuses
/// (ERROR_NOT_SUPPORTED_ON_SYMLINK) and the fallback rename replaced the link with a plain
/// file, leaving the real document untouched. A hard link is a different matter: every
/// atomic save breaks it, which is accepted (docs/spec.md 4.12).
fn resolve_symlink(full: &Path) -> io::Result<PathBuf> {
    match fs::symlink_metadata(full) {
        Ok(m) if m.file_type().is_symlink() => {
            let target = fs::canonicalize(full)?;
            // canonicalize answers with a \\?\ path; a drive path reads better in messages.
            let s = target.to_string_lossy();
            Ok(match s.strip_prefix(r"\\?\") {
                Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
                _ => target,
            })
        }
        _ => Ok(full.to_path_buf()),
    }
}

/// The file-system calls `swap_into_place` makes, injectable so its recovery paths can
/// be exercised by tests without provoking real ReplaceFile failures.
struct FileOps {
    replace: fn(target: &Path, replacement: &Path, backup: &Path) -> io::Result<()>,
    rename: fn(from: &Path, to: &Path, overwrite: bool) -> io::Result<()>,
    exists: fn(&Path) -> io::Result<bool>,
}

const SYSTEM_FILE_OPS: FileOps = FileOps { replace: replace_file, rename: move_file, exists: Path::try_exists };

/// Replaces existing `full` with `temp`, keeping the original recoverable at every step.
///
/// ReplaceFile can fail after it has already moved the original aside
/// (ERROR_UNABLE_TO_MOVE_REPLACEMENT_2). Without a backup name the original then sits
/// under a name nobody knows — and if the fallback also fails, the target is simply
/// gone. Passing `backup` makes that location known, so it can be put back.
fn swap_into_place(full: &Path, temp: &Path, backup: &Path, ops: &FileOps) -> io::Result<()> {
    // Preferred: ReplaceFile keeps the original's attributes and ACLs.
    let replaced = (ops.replace)(full, temp, backup);
    if let Err(e) = replaced {
        log::error(&format!("save_atomic({}) ReplaceFile failed", full.display()), &e);
        // Restore the original before trying anything else, unless that is known to be
        // unneeded (the target is there) or impossible (there is no backup). When either
        // cannot be told, try: the rename never overwrites, so at worst it fails.
        let (full_there, backup_there) = ((ops.exists)(full), (ops.exists)(backup));
        if !matches!(full_there, Ok(true)) && !matches!(backup_there, Ok(false)) {
            let sure = full_there.is_ok() && backup_there.is_ok();
            match (ops.rename)(backup, full, false) {
                Ok(()) => {}
                // Only a try: "no such file" (no backup) or "already exists" (the target is
                // there) settles what could not be looked at — nothing was moved aside.
                Err(restore) if !sure && nothing_was_moved_aside(&restore) => {}
                Err(restore) => {
                    let note = if sure {
                        "に退避されています"
                    } else {
                        "に退避されている可能性があります"
                    };
                    return Err(io::Error::new(
                        restore.kind(),
                        format!("{e}（元のファイルは {}{note}）", backup.display()),
                    ));
                }
            }
        }
        // Not every file system supports ReplaceFile (notably some network shares).
        // MoveFileEx with REPLACE_EXISTING is still an atomic swap; it just doesn't
        // carry the original's attributes over.
        (ops.rename)(temp, full, true)?;
    }
    // The original's content has been superseded by a successful swap.
    remove_if_exists(backup);
    Ok(())
}

/// Whether a failed restore (backup → target, no overwrite) shows there was nothing to
/// restore: ERROR_FILE_NOT_FOUND (no backup) or ERROR_ALREADY_EXISTS (the target is there).
fn nothing_was_moved_aside(e: &io::Error) -> bool {
    e.raw_os_error().is_some_and(|code| matches!(WIN32_ERROR(code as u32), ERROR_FILE_NOT_FOUND | ERROR_ALREADY_EXISTS))
}

/// Removes `path` if it is there. Asked of the removal itself rather than of
/// `Path::exists`, which answers "no" for "cannot tell" and so skipped it silently.
fn remove_if_exists(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if says_not_there(&e) => {}
        Err(e) => log::error(&format!("remove {}", path.display()), e),
    }
}

fn replace_file(target: &Path, replacement: &Path, backup: &Path) -> io::Result<()> {
    unsafe {
        ReplaceFileW(
            &HSTRING::from(target.as_os_str()),
            &HSTRING::from(replacement.as_os_str()),
            &HSTRING::from(backup.as_os_str()),
            REPLACEFILE_IGNORE_MERGE_ERRORS,
            None,
            None,
        )
    }
    .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))
}

fn move_file(from: &Path, to: &Path, overwrite: bool) -> io::Result<()> {
    let flags = if overwrite { MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH } else { MOVEFILE_WRITE_THROUGH };
    unsafe { MoveFileExW(&HSTRING::from(from.as_os_str()), &HSTRING::from(to.as_os_str()), flags) }
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))
}

/// Unpredictable enough to keep temp-file names from colliding, nothing more: a value
/// that must not be guessed comes from `win::secure_random_u64`.
pub fn random_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    h.finish()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// std maps ERROR_BAD_NETPATH (53) and ERROR_BAD_NET_NAME (67) to `NotFound` too, so a
    /// share that cannot be reached right now must not be taken for a deleted path.
    #[test]
    fn only_no_such_file_or_folder_says_not_there() {
        for code in [2, 3] {
            assert!(says_not_there(&io::Error::from_raw_os_error(code)), "{code}");
        }
        // 15 ERROR_INVALID_DRIVE, 51 ERROR_REM_NOT_LIST, 53 ERROR_BAD_NETPATH, 54 ERROR_NETWORK_BUSY,
        // 59 ERROR_UNEXP_NET_ERR, 64 ERROR_NETNAME_DELETED, 67 ERROR_BAD_NET_NAME,
        // 1222 ERROR_NO_NETWORK, 1231 ERROR_NETWORK_UNREACHABLE, 1232 ERROR_HOST_UNREACHABLE,
        // 5 ERROR_ACCESS_DENIED, 32 ERROR_SHARING_VIOLATION.
        for code in [15, 51, 53, 54, 59, 64, 67, 1222, 1231, 1232, 5, 32] {
            assert!(!says_not_there(&io::Error::from_raw_os_error(code)), "{code}");
        }
        // No OS code to go by: the kind is all there is.
        assert!(says_not_there(&io::Error::from(io::ErrorKind::NotFound)));
        assert!(!says_not_there(&io::Error::from(io::ErrorKind::PermissionDenied)));
        assert!(!says_not_there(&io::Error::other("x")));
    }

    #[test]
    fn the_root_of_a_path() {
        let root = |p: &str| path_root(Path::new(p)).map(|r| r.to_string_lossy().into_owned());
        assert_eq!(root(r"C:\d\a.md").as_deref(), Some(r"C:\"));
        assert_eq!(root(r"C:\").as_deref(), Some(r"C:\"));
        assert_eq!(root(r"\\server\share\d\a.md").as_deref(), Some(r"\\server\share\"));
        assert_eq!(root(r"\\server\share").as_deref(), Some(r"\\server\share\"));
        assert_eq!(root(r"\\?\C:\d\a.md").as_deref(), Some(r"\\?\C:\"));
        assert_eq!(root(r"\\?\UNC\server\share\d").as_deref(), Some(r"\\?\UNC\server\share\"));
        // Verbatim UNC without a trailing separator has no RootDir component; the share is the root.
        assert_eq!(root(r"\\?\UNC\server\share").as_deref(), Some(r"\\?\UNC\server\share\"));
        // No root to look at: relative, drive-relative, root-relative.
        assert_eq!(root(r"d\a.md"), None);
        assert_eq!(root(r"C:d\a.md"), None);
        assert_eq!(root(r"\d\a.md"), None);
        assert_eq!(root(""), None);
    }

    #[test]
    fn not_there_is_gone_only_where_the_root_answers() {
        let not_there = io::Error::from_raw_os_error(3);
        let path = Path::new(r"Q:\d\a.md");
        let looked = std::cell::Cell::new(None);
        let probe = |reachable: bool| {
            let looked = &looked;
            move |root: &Path| {
                looked.set(Some(root.to_path_buf()));
                reachable
            }
        };
        assert!(is_gone_with(&not_there, path, probe(true)));
        assert_eq!(looked.take().as_deref(), Some(Path::new(r"Q:\")));
        // The whole drive (or share) is out of reach: maybe it comes back.
        assert!(!is_gone_with(&not_there, path, probe(false)));
        // No root to ask about: as before, the path is gone.
        assert!(is_gone_with(&not_there, Path::new(r"d\a.md"), probe(false)));
        // Any other error never costs a look at the root (a share that is down blocks).
        for e in [io::Error::from_raw_os_error(53), io::Error::from_raw_os_error(5), io::Error::other("x")] {
            assert!(!is_gone_with(&e, path, |_| panic!("looked at the root for {e:?}")));
        }
    }

    /// A drive letter with no drive behind it right now: Windows answers
    /// ERROR_PATH_NOT_FOUND (3) both for paths on it and for its root.
    pub(crate) fn unused_drive() -> PathBuf {
        (b'D'..=b'Z')
            .rev()
            .map(|l| PathBuf::from(format!(r"{}:\", l as char)))
            .find(|root| fs::metadata(root).is_err_and(|e| e.raw_os_error() == Some(3)))
            .expect("a drive letter not in use")
    }

    #[test]
    fn a_missing_file_is_missing() {
        let dir = std::env::temp_dir().join(format!("mymdedit-gone-{:016x}", random_u64()));
        let path = dir.join("a.md");
        assert!(is_gone(&stamp(&path).unwrap_err(), &path));
        let recorded = FileStamp { modified: std::time::SystemTime::UNIX_EPOCH, len: 0 };
        assert_eq!(check_disk(&path, recorded), DiskChange::Missing);
    }

    /// A removed drive, or a mapped one that is disconnected, says "path not found" (3),
    /// the same as a deleted folder; only its root not answering tells them apart.
    #[test]
    fn a_file_on_a_drive_that_is_not_there_is_unchanged() {
        let path = unused_drive().join(r"d\a.md");
        let e = stamp(&path).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(3));
        assert!(!is_gone(&e, &path));
        let recorded = FileStamp { modified: std::time::SystemTime::UNIX_EPOCH, len: 0 };
        assert_eq!(check_disk(&path, recorded), DiskChange::Unchanged);
    }

    #[test]
    fn utf8_bom_round_trips() {
        let bytes = b"\xEF\xBB\xBF# hi\r\nthere".to_vec();
        let (text, fmt) = decode(bytes.clone()).unwrap();
        assert_eq!(text, "# hi\r\nthere");
        assert_eq!(fmt, DocumentFormat { charset: Charset::Utf8, has_bom: true, line_ending: LineEnding::Crlf });
        assert_eq!(encode(&text, &fmt), bytes);
    }

    /// UTF-8 is decoded in the buffer it was read into: a copy would hold a file at the
    /// size limit in memory twice.
    #[test]
    fn utf8_is_decoded_without_a_copy() {
        for bytes in [b"# hi".to_vec(), b"\xEF\xBB\xBF# hi".to_vec()] {
            let buffer = bytes.as_ptr();
            let (text, _) = decode(bytes).unwrap();
            assert_eq!(text, "# hi");
            assert_eq!(text.as_ptr(), buffer);
        }
    }

    #[test]
    fn utf16_and_utf32_round_trip() {
        for charset in [Charset::Utf16Le, Charset::Utf16Be, Charset::Utf32Le, Charset::Utf32Be] {
            let fmt = DocumentFormat { charset, has_bom: true, line_ending: LineEnding::Lf };
            let bytes = encode("日本語\n😀", &fmt);
            assert_eq!(detect_bom(&bytes), Some(charset));
            let (text, back) = decode(bytes.clone()).unwrap();
            assert_eq!(text, "日本語\n😀");
            assert_eq!(back, fmt);
        }
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mymdedit-test-{:x}", random_u64()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// ERROR_UNABLE_TO_MOVE_REPLACEMENT_2: the original was moved aside, the swap did not happen.
    fn replace_moves_original_then_fails(target: &Path, _: &Path, backup: &Path) -> io::Result<()> {
        fs::rename(target, backup)?;
        Err(io::Error::from_raw_os_error(1177))
    }

    fn replace_unsupported(_: &Path, _: &Path, _: &Path) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(50))
    }

    /// A rename that is blocked (sharing violation) whenever it would move the temp file.
    fn rename_refusing_temp(from: &Path, to: &Path, overwrite: bool) -> io::Result<()> {
        if from.extension().is_some_and(|e| e == "tmp") {
            return Err(io::Error::from_raw_os_error(32));
        }
        move_file(from, to, overwrite)
    }

    #[test]
    fn saving_through_a_symlink_updates_its_target() {
        let dir = temp_dir();
        let (target, link) = (dir.join("target.md"), dir.join("link.md"));
        fs::write(&target, "old").unwrap();
        // Needs Developer Mode or the privilege; without it there is nothing to test.
        if std::os::windows::fs::symlink_file(&target, &link).is_err() {
            fs::remove_dir_all(&dir).unwrap();
            return;
        }
        save_atomic(&link, "new", &DocumentFormat::default()).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new", "the link's target was not updated");
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "the link was replaced by a file");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn partial_replace_failure_restores_the_original() {
        let dir = temp_dir();
        let (full, temp, backup) = (dir.join("a.md"), dir.join("a.md.1.tmp"), dir.join("a.md.1.bak"));
        fs::write(&full, "original").unwrap();
        fs::write(&temp, "new").unwrap();
        let ops = FileOps {
            replace: replace_moves_original_then_fails,
            rename: rename_refusing_temp,
            exists: Path::try_exists,
        };
        assert!(swap_into_place(&full, &temp, &backup, &ops).is_err());
        assert_eq!(fs::read_to_string(&full).unwrap(), "original");
        assert!(!backup.exists());
        assert_eq!(fs::read_to_string(&temp).unwrap(), "new");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unsupported_replace_falls_back_to_move() {
        let dir = temp_dir();
        let (full, temp, backup) = (dir.join("a.md"), dir.join("a.md.1.tmp"), dir.join("a.md.1.bak"));
        fs::write(&full, "original").unwrap();
        fs::write(&temp, "new").unwrap();
        let ops = FileOps { replace: replace_unsupported, rename: move_file, exists: Path::try_exists };
        swap_into_place(&full, &temp, &backup, &ops).unwrap();
        assert_eq!(fs::read_to_string(&full).unwrap(), "new");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// ERROR_BAD_NETPATH: whether the path exists cannot be told.
    fn unknown(_: &Path) -> io::Result<bool> {
        Err(io::Error::from_raw_os_error(53))
    }

    fn target_unknown(path: &Path) -> io::Result<bool> {
        if path.file_name().is_some_and(|n| n == "a.md") { unknown(path) } else { path.try_exists() }
    }

    fn temp_unknown(path: &Path) -> io::Result<bool> {
        if path.extension().is_some_and(|e| e == "tmp") { unknown(path) } else { path.try_exists() }
    }

    fn rename_refusing_all(_: &Path, _: &Path, _: bool) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(32))
    }

    /// Another program writes the file right after the swap, before anything else runs.
    fn replace_then_another_program_writes(target: &Path, replacement: &Path, backup: &Path) -> io::Result<()> {
        replace_file(target, replacement, backup)?;
        fs::OpenOptions::new().append(true).open(target)?.write_all(b" and theirs")
    }

    /// B3-5: not knowing whether the target exists is not "it does not": the save stops
    /// with that error, before anything is created or swapped.
    #[test]
    fn a_target_that_cannot_be_looked_at_is_not_saved_over() {
        let dir = temp_dir();
        let path = dir.join("a.md");
        fs::write(&path, "original").unwrap();
        let ops = FileOps { replace: replace_file, rename: move_file, exists: target_unknown };
        let e = save_atomic_with(&path, "new", &DocumentFormat::default(), &ops).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(53), "{e}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "something was left next to it");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// B3-5: ReplaceFile moved the original aside and failed, and neither the target nor
    /// the backup can be looked at. The original must be put back (a rename that never
    /// overwrites, so trying is safe), not left under the backup name unmentioned.
    #[test]
    fn an_original_moved_aside_is_put_back_when_nothing_can_be_looked_at() {
        let dir = temp_dir();
        let (full, temp, backup) = (dir.join("a.md"), dir.join("a.md.1.tmp"), dir.join("a.md.1.bak"));
        fs::write(&full, "original").unwrap();
        fs::write(&temp, "new").unwrap();
        let ops = FileOps { replace: replace_moves_original_then_fails, rename: rename_refusing_temp, exists: unknown };
        assert!(swap_into_place(&full, &temp, &backup, &ops).is_err());
        assert_eq!(fs::read_to_string(&full).unwrap(), "original");
        assert_eq!(fs::read_to_string(&temp).unwrap(), "new");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// B3-5: the target is gone and the temp file cannot be looked at. It may be the only
    /// copy of the document on disk: it is kept, and the error says where it is.
    #[test]
    fn a_temp_file_that_cannot_be_looked_at_is_kept_while_the_target_is_gone() {
        let dir = temp_dir();
        let path = dir.join("a.md");
        fs::write(&path, "original").unwrap();
        let ops =
            FileOps { replace: replace_moves_original_then_fails, rename: rename_refusing_all, exists: temp_unknown };
        let e = save_atomic_with(&path, "new", &DocumentFormat::default(), &ops).unwrap_err();
        let left: Vec<PathBuf> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
        let temp = left.iter().find(|p| p.extension().is_some_and(|x| x == "tmp")).expect("the temp file was removed");
        assert_eq!(fs::read_to_string(temp).unwrap(), "new");
        assert!(e.to_string().contains(&temp.display().to_string()), "{e}");
        let backup = left.iter().find(|p| p.extension().is_some_and(|x| x == "bak")).expect("the original");
        assert_eq!(fs::read_to_string(backup).unwrap(), "original");
        assert!(e.to_string().contains(&backup.display().to_string()), "{e}");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// B2-2: the stamp a save returns is of the version it wrote — on every way the file
    /// gets there — so the external-change check compares the disk with exactly that.
    #[test]
    fn a_save_returns_the_stamp_of_what_it_wrote() {
        let dir = temp_dir();
        let path = dir.join("a.md");
        // New file, ReplaceFile, and the MoveFileEx fallback.
        let created = save_atomic(&path, "one", &DocumentFormat::default()).unwrap().expect("a stamp");
        assert_eq!(check_disk(&path, created), DiskChange::Unchanged);
        let replaced = save_atomic(&path, "two!", &DocumentFormat::default()).unwrap().expect("a stamp");
        assert_eq!(check_disk(&path, replaced), DiskChange::Unchanged);
        let ops = FileOps { replace: replace_unsupported, rename: move_file, exists: Path::try_exists };
        let moved = save_atomic_with(&path, "three", &DocumentFormat::default(), &ops).unwrap().expect("a stamp");
        assert_eq!(check_disk(&path, moved), DiskChange::Unchanged);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// B2-2: a downloaded file carries a Zone.Identifier stream. ReplaceFile copies the
    /// original's streams onto the replacement, which moves its last-write time on: a
    /// stamp taken before the swap no longer matches, and every save was then followed by
    /// a false 上書きしますか / 読み込み直しますか.
    #[test]
    fn a_file_with_an_alternate_stream_matches_its_stamp_after_a_save() {
        let dir = temp_dir();
        let path = dir.join("a.md");
        fs::write(&path, "original").unwrap();
        fs::write(dir.join("a.md:Zone.Identifier"), "[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();
        // The copy must land on a later clock tick than the temp file's own write, as it
        // does whenever the disk is slower than a test's temp folder.
        let ops = FileOps { replace: replace_after_a_while, rename: move_file, exists: Path::try_exists };
        let ours = save_atomic_with(&path, "new", &DocumentFormat::default(), &ops).unwrap().expect("a stamp");
        assert!(
            fs::read_to_string(dir.join("a.md:Zone.Identifier")).is_ok(),
            "the stream did not come along, so this tests nothing"
        );
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(check_disk(&path, ours), DiskChange::Unchanged);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn replace_after_a_while(target: &Path, replacement: &Path, backup: &Path) -> io::Result<()> {
        std::thread::sleep(std::time::Duration::from_millis(100));
        replace_file(target, replacement, backup)
    }

    /// A restore rename that refuses with "already exists" (the target is there after all).
    fn rename_backup_already_exists(from: &Path, to: &Path, overwrite: bool) -> io::Result<()> {
        if from.extension().is_some_and(|e| e == "bak") {
            return Err(io::Error::from_raw_os_error(183));
        }
        move_file(from, to, overwrite)
    }

    /// B3-5: when nothing could be looked at, the restore is only a try. Its failing with
    /// "no such file" (there is no backup) or "already exists" (the target is there) says
    /// the original was never moved aside: the fallback swap goes ahead, and no backup that
    /// does not exist is pointed to.
    #[test]
    fn a_restore_that_finds_nothing_moved_aside_goes_on_to_the_fallback() {
        for rename in [move_file as fn(&Path, &Path, bool) -> io::Result<()>, rename_backup_already_exists] {
            let dir = temp_dir();
            let (full, temp, backup) = (dir.join("a.md"), dir.join("a.md.1.tmp"), dir.join("a.md.1.bak"));
            fs::write(&full, "original").unwrap();
            fs::write(&temp, "new").unwrap();
            let ops = FileOps { replace: replace_unsupported, rename, exists: unknown };
            swap_into_place(&full, &temp, &backup, &ops).unwrap();
            assert_eq!(fs::read_to_string(&full).unwrap(), "new");
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// B2-2: another program writing between the swap and the stamp must not have its
    /// version taken for ours (the next save would overwrite it without asking).
    #[test]
    fn a_write_right_after_the_save_is_not_taken_for_ours() {
        let dir = temp_dir();
        let path = dir.join("a.md");
        fs::write(&path, "original").unwrap();
        let ops = FileOps { replace: replace_then_another_program_writes, rename: move_file, exists: Path::try_exists };
        let ours = save_atomic_with(&path, "new", &DocumentFormat::default(), &ops).unwrap().expect("a stamp");
        assert!(matches!(check_disk(&path, ours), DiskChange::Modified(_)), "their write went unnoticed");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn disk_check_sees_unchanged_modified_and_missing() {
        let dir = temp_dir();
        let path = dir.join("a.md");
        fs::write(&path, "one").unwrap();
        let recorded = stamp(&path).unwrap();
        assert_eq!(check_disk(&path, recorded), DiskChange::Unchanged);
        fs::write(&path, "three").unwrap();
        let DiskChange::Modified(now) = check_disk(&path, recorded) else { panic!("not seen as modified") };
        assert_eq!(check_disk(&path, now), DiskChange::Unchanged);
        fs::remove_file(&path).unwrap();
        assert_eq!(check_disk(&path, now), DiskChange::Missing);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_relative_path_is_read_as_absolute() {
        // Relative to the working directory, which `cargo test` sets to the crate root.
        let rel = PathBuf::from("target").join(format!("mymdedit-rel-{:x}.md", random_u64()));
        fs::write(&rel, "x").unwrap();
        let doc = read(&rel).unwrap();
        assert!(doc.path.is_absolute(), "{}", doc.path.display());
        assert_eq!(doc.path, std::env::current_dir().unwrap().join(&rel));
        fs::remove_file(&rel).unwrap();
    }

    #[test]
    fn reads_are_capped() {
        let dir = temp_dir();
        let path = dir.join("big.md");
        fs::write(&path, vec![b'a'; 11]).unwrap();
        assert_eq!(read_at_most(&path, 11).unwrap().len(), 11);
        let e = read_at_most(&path, 10).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::FileTooLarge);
        assert!(e.to_string().contains("大きすぎる"));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// B3-7: the buffer is sized from the file up front, not grown by doubling while it is
    /// read (which at the size limit held about twice the file).
    #[test]
    fn reads_hold_no_more_than_the_file() {
        let dir = temp_dir();
        let path = dir.join("a.md");
        fs::write(&path, vec![b'a'; 100_000]).unwrap();
        let bytes = read_at_most(&path, MAX_DOCUMENT_BYTES).unwrap();
        assert_eq!((bytes.len(), bytes.capacity()), (100_000, 100_000));
        // Past the limit: only up to one byte past it is ever asked for.
        let e = read_at_most(&path, 10).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::FileTooLarge);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn devices_are_refused() {
        // A device or pipe can block the read forever (CON waits for the keyboard, a
        // pipe for its writer) — on the UI thread, before the window even appears.
        let e = read_at_most(Path::new("NUL"), 10).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert!(e.to_string().contains("通常のファイルではない"));
    }

    #[test]
    fn rejects_text_containing_nul() {
        // BOM-less UTF-16LE "ab": valid UTF-8 byte-wise, but the editor would cut it at the NUL.
        assert!(decode(b"a\0b\0".to_vec()).is_err());
        assert!(decode(b"x\0y".to_vec()).is_err());
    }

    /// Every character RichEdit was seen to swap for another of the same length (probed on
    /// the real control: EM_SETTEXTEX then EM_GETTEXTEX, every code point but U+0000/U+000D
    /// and surrogates). Opening and saving would silently write the substitute instead.
    const EDITOR_REPLACED: &[(char, char)] =
        &[('\u{0007}', '\u{0007}'), ('\u{2028}', '\u{2029}'), ('\u{FDD0}', '\u{FDEF}'), ('\u{FFF9}', '\u{FFFF}')];

    #[test]
    fn rejects_every_character_the_editor_replaces() {
        for &(lo, hi) in EDITOR_REPLACED {
            for ch in lo..=hi {
                let e = decode(format!("a{ch}b").into_bytes()).unwrap_err();
                assert!(
                    matches!(e, ReadError::EditorReplaces { ch: c, line: 1 } if c == ch),
                    "U+{:04X}: {e:?}",
                    ch as u32
                );
                assert!(e.to_string().contains(&format!("U+{:04X}", ch as u32)), "{e}");
            }
        }
    }

    #[test]
    fn keeps_the_neighbours_of_characters_the_editor_replaces() {
        // Each range's neighbours, and characters RichEdit handles in ways that look close
        // (VT is its own "line break" and comes back as itself; U+FEFF mid-text; a
        // supplementary-plane noncharacter, which it keeps).
        for ch in [
            '\u{0006}',
            '\u{0008}',
            '\u{000B}',
            '\u{2027}',
            '\u{202A}',
            '\u{FDCF}',
            '\u{FDF0}',
            '\u{FFF8}',
            '\u{FEFF}',
            '\u{1FFFE}',
            '😀',
        ] {
            let text = format!("a{ch}b");
            assert_eq!(decode(text.clone().into_bytes()).unwrap().0, text, "U+{:04X}", ch as u32);
        }
    }

    #[test]
    fn a_character_the_editor_replaces_is_found_next_to_a_surrogate_pair() {
        for text in ["😀\u{2028}", "\u{2028}😀", "😀\u{FFFC}😀"] {
            assert!(matches!(decode(text.as_bytes().to_vec()), Err(ReadError::EditorReplaces { .. })), "{text:?}");
        }
    }

    #[test]
    fn a_character_the_editor_replaces_is_refused_in_every_charset() {
        let text = "x\u{2029}y";
        for format in [
            DocumentFormat { charset: Charset::Utf8, has_bom: true, line_ending: LineEnding::Crlf },
            DocumentFormat { charset: Charset::Utf16Le, has_bom: true, line_ending: LineEnding::Crlf },
            DocumentFormat { charset: Charset::Utf16Be, has_bom: true, line_ending: LineEnding::Crlf },
            DocumentFormat { charset: Charset::Utf32Le, has_bom: true, line_ending: LineEnding::Crlf },
            DocumentFormat { charset: Charset::Utf32Be, has_bom: true, line_ending: LineEnding::Crlf },
        ] {
            let e = decode(encode(text, &format)).unwrap_err();
            assert!(matches!(e, ReadError::EditorReplaces { ch: '\u{2029}', line: 1 }), "{format:?}: {e:?}");
        }
    }

    #[test]
    fn a_character_the_editor_replaces_is_reported_with_its_line() {
        // CRLF, LF and CR each end one line; the first offending character is the one named.
        let e = decode("a\r\nb\nc\rd\u{FFFC}\u{2028}".as_bytes().to_vec()).unwrap_err();
        assert!(matches!(e, ReadError::EditorReplaces { ch: '\u{FFFC}', line: 4 }), "{e:?}");
        let message = e.to_string();
        assert!(message.contains("U+FFFC") && message.contains("4 行目"), "{message}");
        assert!(message.contains("ファイルは変更していません"), "{message}");
    }

    #[test]
    fn rejects_shift_jis() {
        // "日本" in Shift-JIS
        assert!(matches!(decode(vec![0x93, 0xFA, 0x96, 0x7B]), Err(ReadError::InvalidEncoding(_))));
    }

    #[test]
    fn encoding_errors_name_the_charset() {
        let bad_utf16 = [0xFF, 0xFE, 0x00, 0xD8]; // BOM + lone high surrogate
        let e = decode(bad_utf16.to_vec()).unwrap_err();
        assert!(matches!(e, ReadError::InvalidEncoding(Charset::Utf16Le)));
        assert!(e.to_string().contains("UTF-16"));
        assert!(decode(vec![0x93, 0xFA]).unwrap_err().to_string().contains("UTF-8"));
    }

    #[test]
    fn editor_text_with_lone_surrogate_is_flagged() {
        assert_eq!(text_from_editor(&[0x61, 0x62]), ("ab".to_string(), false));
        let (s, replaced) = text_from_editor(&[0x61, 0xD800]);
        assert_eq!(s, "a\u{FFFD}");
        assert!(replaced);
    }

    #[test]
    fn save_keeps_line_endings_and_replaces_atomically() {
        let dir = std::env::temp_dir().join(format!("mymdedit-test-{:x}", random_u64()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.md");
        fs::write(&path, b"old\nfile\n").unwrap();
        let doc = read(&path).unwrap();
        assert_eq!(doc.format.line_ending, LineEnding::Lf);
        // The editor hands back lone \r breaks.
        save_atomic(&path, "new\rfile\r", &doc.format).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new\nfile\n");
        // No temp debris left behind.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        let new_path = dir.join("b.md");
        save_atomic(&new_path, "x", &DocumentFormat::default()).unwrap();
        assert_eq!(fs::read(&new_path).unwrap(), b"x");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_with_a_long_name_can_be_saved_over() {
        // NTFS caps each path component at 255 UTF-16 units; the temp and backup names
        // used to be the whole name plus 21, so any name past 234 could not be saved.
        let dir = temp_dir();
        let path = dir.join(format!("{}.md", "a".repeat(237)));
        assert_eq!(path.file_name().unwrap().len(), 240);
        fs::write(&path, "old").unwrap();
        save_atomic(&path, "new", &DocumentFormat::default()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        // Neither the temp file nor the backup is left behind.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sibling_names_stay_within_the_component_limit() {
        let suffix = ".0123456789abcdef.tmp";
        // A short name is kept whole.
        assert_eq!(sibling_name(OsStr::new("a.md"), suffix), OsString::from(format!("a.md{suffix}")));
        // A long one is cut so the result is exactly at the limit.
        let long = sibling_name(OsStr::new(&"a".repeat(255)), suffix);
        assert_eq!(long.encode_wide().count(), MAX_COMPONENT_UNITS);
        assert!(long.to_str().unwrap().ends_with(suffix));
        // Counted in UTF-16 units: each 日 is one unit (three UTF-8 bytes).
        let cjk = sibling_name(OsStr::new(&"日".repeat(250)), suffix);
        assert_eq!(cjk.encode_wide().count(), MAX_COMPONENT_UNITS);
        // A surrogate pair straddling the cut is dropped whole, never halved.
        let cut = MAX_COMPONENT_UNITS - suffix.len();
        let name = format!("{}😀b", "a".repeat(cut - 1));
        let s = sibling_name(OsStr::new(&name), suffix).into_string().expect("a surrogate pair was split");
        assert_eq!(s, format!("{}{suffix}", "a".repeat(cut - 1)));
    }
}
