//! The main window: menu bar, Markdown toolbar, error banner, editor, preview, footer —
//! and every command behind them.
//!
//! State lives in `RefCell`s borrowed only for short, local scopes. The rule that keeps
//! that sound: never hold a borrow across a call that can pump messages or send
//! notifications back into this window (any modal dialog, any message sent to the
//! editor, any WebView2 call), because the handlers it re-enters borrow again.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::Sender;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, DT_CALCRECT, DT_CENTER, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, EndPaint, GetDC,
    HFONT, InvalidateRect, PAINTSTRUCT, ReleaseDC, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows::Win32::UI::Controls::RichEdit::{EN_DROPFILES, ENDROPFILES};
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, NMHDR, ODS_SELECTED, TOOLTIPS_CLASSW, TTF_IDISHWND, TTF_SUBCLASS, TTM_ADDTOOLW, TTM_SETMAXTIPWIDTH,
    TTTOOLINFOW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ADD, VK_CONTROL, VK_MENU, VK_NUMPAD0,
    VK_OEM_MINUS, VK_OEM_PLUS, VK_RETURN, VK_SHIFT, VK_SUBTRACT, VK_TAB,
};
use windows::Win32::UI::Shell::{
    DefSubclassProc, DragAcceptFiles, DragFinish, HDROP, RemoveWindowSubclass, SetWindowSubclass,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

use crate::dialogs::{self, DiscardChoice, ProjectPage};
use crate::document::{self, DiskChange, DocumentFormat, FileStamp, OpenedDocument, ReadError};
use crate::editor::{Editor, OwnChange};
use crate::goto_dialog;
use crate::line_endings;
use crate::log;
use crate::md_ops::{self, Edit};
use crate::preview::{self, Preview};
use crate::render;
use crate::settings::{self, AppSettings, SettingsStore, Theme};
use crate::settings_dialog;
use crate::theme::{self, Palette, fill};
use crate::win::{
    self, WM_APP_CHECK_DISK, WM_APP_DISK_CHECKED, WM_APP_FOLDER_PROBED, WM_APP_OPEN_DROPPED, WM_APP_PREVIEW_CLOSE,
    WM_APP_PREVIEW_FAILED, WM_APP_RENDER, group_thousands, hiword, loword, scale, send, wide,
};

const SAMPLE_CONTENT: &str = "# Hello, Markdown!\n\nここに Markdown を入力すると、右側にプレビューが表示されます。\n\n- リスト項目 1\n- リスト項目 2\n\n```csharp\nConsole.WriteLine(\"Hello, world!\");\n```";
const UNTITLED: &str = "無題.md";

// ---- command ids ----
const ID_NEW: u16 = 100;
const ID_OPEN: u16 = 101;
const ID_SAVE: u16 = 102;
const ID_SAVE_AS: u16 = 103;
const ID_EXIT: u16 = 104;
const ID_UNDO: u16 = 110;
const ID_REDO: u16 = 111;
const ID_CUT: u16 = 112;
const ID_COPY: u16 = 113;
const ID_PASTE: u16 = 114;
const ID_SELECT_ALL: u16 = 115;
const ID_FIND: u16 = 120;
const ID_REPLACE: u16 = 121;
const ID_GOTO_LINE: u16 = 122;
const ID_OUTLINE: u16 = 123;
const ID_SETTINGS: u16 = 130;
const ID_ZOOM_IN: u16 = 140;
const ID_ZOOM_OUT: u16 = 141;
const ID_ZOOM_RESET: u16 = 142;
const ID_BOLD: u16 = 150;
const ID_ITALIC: u16 = 151;
const ID_HEADING: u16 = 152;
const ID_BULLET: u16 = 153;
const ID_NUMBERED: u16 = 154;
const ID_LINK: u16 = 155;
const ID_CODE: u16 = 156;
const ID_MORE: u16 = 157;
const ID_H1: u16 = 160;
const ID_H2: u16 = 161;
const ID_H3: u16 = 162;
const ID_QUOTE: u16 = 170;
const ID_RULE: u16 = 171;
const ID_IMAGE: u16 = 172;
const ID_TABLE: u16 = 173;
const ID_STRIKE: u16 = 174;
const ID_CODE_BLOCK: u16 = 175;
const ID_TASK: u16 = 176;
const ID_ERROR_CLOSE: u16 = 180;
const ID_SHORTCUTS: u16 = 190;
const ID_HELP_GITHUB: u16 = 191;
const ID_HELP_RELEASES: u16 = 192;
const ID_ABOUT: u16 = 193;
const ID_RECENT_SEPARATOR: u16 = 199;
const ID_RECENT_BASE: u16 = 200;
/// One command id per recent-folder slot, derived from the cap so the two can't drift.
const ID_RECENT_END: u16 = ID_RECENT_BASE + settings::limits::RECENT_FOLDER_COUNT as u16;
const ID_EDITOR: usize = 300;
// The recent-folder ids grow with RECENT_FOLDER_COUNT; they must stay clear of the editor's.
const _: () = assert!((ID_RECENT_END as usize) <= ID_EDITOR, "recent-folder ids run into ID_EDITOR");

const TIMER_SCROLL_SYNC: usize = 1;

/// Starts a worker thread. `std::thread::spawn` panics when the OS cannot create one, and
/// every caller here runs inside a window procedure, where a panic aborts the process and
/// takes the unsaved document with it; this hands the failure back (already logged).
/// clippy.toml disallows `std::thread::spawn` so that nothing bypasses it.
fn spawn_worker(name: &str, f: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(f)
        .map(|_| ())
        .inspect_err(|e| log::error(&format!("spawn {name}"), e))
}

/// A worker's body: `work`'s result is sent through `tx`, then `doorbell` rings. A result
/// is sent however the body ends — should `work` panic, `fallback()` (the panic hook has
/// already recorded what and where; `context` says whose worker it was) — because the
/// result is the only thing that tells the UI thread the worker is done (the disk check's
/// `running`, the folder probe's `probing`): without one it would wait for good, and
/// nobody would know. Sending is `Delivery`'s drop, so no early exit or panic can skip it.
fn deliver<T>(
    context: &str,
    tx: &Sender<T>,
    fallback: impl FnOnce() -> T,
    work: impl FnOnce() -> T,
    doorbell: impl FnOnce(),
) {
    let mut delivery = Delivery { context, tx, result: None, fallback: Some(fallback), doorbell: Some(doorbell) };
    delivery.result = Some(work());
}

/// Sends a worker's result when dropped (see `deliver`).
struct Delivery<'a, T, G: FnOnce() -> T, F: FnOnce()> {
    context: &'a str,
    tx: &'a Sender<T>,
    /// `None` until the work has answered: dropped without one, it panicked.
    result: Option<T>,
    fallback: Option<G>,
    doorbell: Option<F>,
}

impl<T, G: FnOnce() -> T, F: FnOnce()> Drop for Delivery<'_, T, G, F> {
    fn drop(&mut self) {
        let result = match self.result.take() {
            Some(result) => Some(result),
            None => {
                log::error(self.context, "the worker ended without a result; sending the fallback");
                self.fallback.take().map(|fallback| fallback())
            }
        };
        let Some(result) = result else { return };
        if self.tx.send(result).is_err() {
            return; // The app is gone.
        }
        if let Some(doorbell) = self.doorbell.take() {
            doorbell();
        }
    }
}

const ZOOM_STEP: i32 = 10;
const ZOOM_MIN: i32 = 50;
const ZOOM_MAX: i32 = 200;

/// Window-wide shortcuts: (virtual key, ctrl, shift, command). Also consulted when the
/// keyboard focus is inside the WebView, which the accelerator table never sees.
const ACCELERATORS: &[(u16, bool, bool, u16)] = &[
    (b'N' as u16, true, false, ID_NEW),
    (b'O' as u16, true, false, ID_OPEN),
    (b'S' as u16, true, false, ID_SAVE),
    (b'S' as u16, true, true, ID_SAVE_AS),
    (b'F' as u16, true, false, ID_FIND),
    (b'H' as u16, true, false, ID_REPLACE),
    (b'G' as u16, true, false, ID_GOTO_LINE),
    (b'O' as u16, true, true, ID_OUTLINE),
    (VK_RETURN.0, true, false, ID_TASK),
    (VK_ADD.0, true, false, ID_ZOOM_IN),
    // Main-row "+": on some layouts (Japanese included) it needs Shift, and accelerator
    // modifier matching is exact, so register both.
    (VK_OEM_PLUS.0, true, false, ID_ZOOM_IN),
    (VK_OEM_PLUS.0, true, true, ID_ZOOM_IN),
    (VK_SUBTRACT.0, true, false, ID_ZOOM_OUT),
    (VK_OEM_MINUS.0, true, false, ID_ZOOM_OUT),
    (b'0' as u16, true, false, ID_ZOOM_RESET),
    (VK_NUMPAD0.0, true, false, ID_ZOOM_RESET),
];

pub fn accelerator_command(vk: u16, ctrl: bool, shift: bool) -> Option<u16> {
    ACCELERATORS.iter().find(|a| a.0 == vk && a.1 == ctrl && a.2 == shift).map(|a| a.3)
}

/// How a shortcut is written for people: `Ctrl+Shift+S`. `None` for a key not named
/// here — never a guess: any other code read as a character (F3 is 0x72, "r") would
/// label a menu with the wrong key. A test checks every key in ACCELERATORS has a name.
fn key_text(vk: u16, ctrl: bool, shift: bool) -> Option<String> {
    let key = match vk {
        v if v == VK_RETURN.0 => "Enter".to_string(),
        v if v == VK_OEM_PLUS.0 || v == VK_ADD.0 => "+".to_string(),
        v if v == VK_OEM_MINUS.0 || v == VK_SUBTRACT.0 => "-".to_string(),
        v if v == VK_NUMPAD0.0 => "0".to_string(),
        // Letters and digits, and only they, are their own virtual-key codes.
        v @ (0x30..=0x39 | 0x41..=0x5A) => char::from(v as u8).to_string(),
        _ => return None,
    };
    Some(format!("{}{}{key}", if ctrl { "Ctrl+" } else { "" }, if shift { "Shift+" } else { "" }))
}

/// The shortcut shown for `cmd`: its first entry in ACCELERATORS, so menus and the
/// shortcut list name the key that actually works.
fn shortcut_of(cmd: u16) -> Option<String> {
    ACCELERATORS.iter().find(|a| a.3 == cmd).and_then(|&(vk, ctrl, shift, _)| key_text(vk, ctrl, shift))
}

/// Where 行へ移動 puts the caret for the 1-based `line` the dialog returned. The dialog
/// never returns 0, but that bound is its module's promise, not this one's: 0 reads as
/// the first line rather than panicking (or wrapping) inside a window procedure.
fn goto_target(text: &[u16], line: usize) -> usize {
    md_ops::line_start_of(text, line.saturating_sub(1))
}

/// A row of ヘルプ → ショートカット一覧.
enum ShortcutRow {
    /// An accelerator: its keys come from ACCELERATORS.
    Command(u16, &'static str),
    /// Keys the system or RichEdit handle, written out by hand.
    Other(&'static str, &'static str),
}

/// Every command in ACCELERATORS has a row (a test checks), so a new shortcut cannot go
/// unlisted.
const SHORTCUT_HELP: &[ShortcutRow] = &[
    ShortcutRow::Command(ID_NEW, "新規"),
    ShortcutRow::Command(ID_OPEN, "開く"),
    ShortcutRow::Command(ID_SAVE, "保存"),
    ShortcutRow::Command(ID_SAVE_AS, "名前を付けて保存"),
    ShortcutRow::Command(ID_FIND, "検索"),
    ShortcutRow::Command(ID_REPLACE, "置換"),
    ShortcutRow::Command(ID_GOTO_LINE, "行へ移動"),
    ShortcutRow::Command(ID_OUTLINE, "見出しへ移動"),
    ShortcutRow::Command(ID_TASK, "タスクの切り替え"),
    ShortcutRow::Command(ID_ZOOM_IN, "ズームイン"),
    ShortcutRow::Command(ID_ZOOM_OUT, "ズームアウト"),
    ShortcutRow::Command(ID_ZOOM_RESET, "ズームを100%に戻す"),
    ShortcutRow::Other("終了", "Alt+F4"),
    ShortcutRow::Other("元に戻す / やり直し", "Ctrl+Z / Ctrl+Y"),
    ShortcutRow::Other("切り取り / コピー / 貼り付け", "Ctrl+X / Ctrl+C / Ctrl+V"),
    ShortcutRow::Other("すべて選択", "Ctrl+A"),
    ShortcutRow::Other("ズーム(エディタ上)", "Ctrl+マウスホイール"),
    ShortcutRow::Other("リストの自動継続", "Enter"),
    ShortcutRow::Other("リストの字下げ / 字下げを戻す", "Tab / Shift+Tab"),
];

fn shortcut_help_text() -> String {
    SHORTCUT_HELP
        .iter()
        .map(|row| match *row {
            ShortcutRow::Command(id, what) => format!("{what}: {}", shortcut_of(id).unwrap_or_default()),
            ShortcutRow::Other(what, keys) => format!("{what}: {keys}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

struct ToolButton {
    id: u16,
    label: &'static str,
    font: ButtonFont,
    /// Draws a chevron and opens a menu.
    dropdown: bool,
    width: i32,
    tip: &'static str,
}

#[derive(Clone, Copy, PartialEq)]
enum ButtonFont {
    Icon,
    Bold,
    Normal,
}

const TOOL_BUTTON_COUNT: usize = 8;

const TOOL_BUTTONS: [ToolButton; TOOL_BUTTON_COUNT] = [
    ToolButton {
        id: ID_BOLD,
        label: "\u{E8DD}",
        font: ButtonFont::Icon,
        dropdown: false,
        width: 32,
        tip: "太字 (**太字**)",
    },
    ToolButton {
        id: ID_ITALIC,
        label: "\u{E8DB}",
        font: ButtonFont::Icon,
        dropdown: false,
        width: 32,
        tip: "斜体 (*斜体*)",
    },
    ToolButton { id: ID_HEADING, label: "H", font: ButtonFont::Bold, dropdown: true, width: 44, tip: "見出し" },
    ToolButton {
        id: ID_BULLET,
        label: "\u{E8FD}",
        font: ButtonFont::Icon,
        dropdown: false,
        width: 32,
        tip: "箇条書きリスト (- 項目)",
    },
    ToolButton {
        id: ID_NUMBERED,
        label: "1.",
        font: ButtonFont::Bold,
        dropdown: false,
        width: 32,
        tip: "番号付きリスト (1. 項目)",
    },
    ToolButton {
        id: ID_LINK,
        label: "\u{E71B}",
        font: ButtonFont::Icon,
        dropdown: false,
        width: 32,
        tip: "リンク ([テキスト](URL))",
    },
    ToolButton {
        id: ID_CODE,
        label: "\u{E943}",
        font: ButtonFont::Icon,
        dropdown: false,
        width: 32,
        tip: "コード (`code`)",
    },
    ToolButton {
        id: ID_MORE,
        label: "その他",
        font: ButtonFont::Normal,
        dropdown: true,
        width: 72,
        tip: "その他の記法",
    },
];

/// The handles of the window's fonts, lent by [`FontOwners`].
#[derive(Clone, Copy, Default)]
struct Fonts {
    ui: HFONT,
    bold: HFONT,
    icon: HFONT,
    icon_small: HFONT,
    menu: HFONT,
}

/// The window's fonts, deleted when dropped. `create_fonts` replaces them whole, and only
/// after `ui` holds the new handles, so no handle in `Ui::fonts` outlives its font.
struct FontOwners {
    ui: win::OwnedFont,
    bold: win::OwnedFont,
    icon: win::OwnedFont,
    icon_small: win::OwnedFont,
    menu: win::OwnedFont,
}

impl FontOwners {
    fn handles(&self) -> Fonts {
        Fonts {
            ui: self.ui.handle(),
            bold: self.bold.handle(),
            icon: self.icon.handle(),
            icon_small: self.icon_small.handle(),
            menu: self.menu.handle(),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct Ui {
    hwnd: HWND,
    editor: HWND,
    tooltip: HWND,
    error_close: HWND,
    buttons: [HWND; TOOL_BUTTON_COUNT],
    file_menu: HMENU,
    accel: HACCEL,
    dpi: u32,
    fonts: Fonts,
}

#[derive(Clone, Copy, Default)]
struct Layout {
    toolbar: RECT,
    error: RECT,
    divider: RECT,
    preview: RECT,
    footer: RECT,
}

pub struct State {
    /// The open document and what is known about its file (`doc_state`).
    doc: DocState,
    zoom: i32,
    settings: SettingsStore,
    /// What the error banner shows, oldest first.
    errors: Vec<String>,
    /// The rendered page. Shared, not cloned, with the preview call that follows each
    /// render (which must not hold `state` borrowed): up to a few MB per keystroke.
    /// `Rc<String>`, not `Rc<str>`: building an `Rc<str>` from the renderer's `String`
    /// would copy it all over again.
    html: Rc<String>,
    /// What the preview's copy buttons copy, by index, and the token their links carry
    /// (`render::parse_copy_link`).
    code_blocks: Vec<String>,
    copy_token: u64,
    lines: usize,
    /// The text's length in UTF-16 units (`\r` breaks included, a surrogate pair as 2):
    /// what the footer's 文字 shows, as the spec says — not a count of characters.
    utf16_units: usize,
    scroll_ratio: f64,
    layout: Layout,
    installed_fonts: Vec<String>,
    icon_face: &'static str,
}

/// The open document and its file. A module of its own so that its fields are private to
/// it: `App` and `State` live in the same module and could otherwise write them directly,
/// bypassing the methods that keep them consistent (a direct `disk_stamp` write once left
/// `missing_reported` set, so a second deletion went unreported).
mod doc_state {
    use std::path::{Path, PathBuf};

    use super::UNTITLED;
    use crate::document::{DiskChange, DocumentFormat, FileStamp};

    pub(super) struct DocState {
        path: Option<PathBuf>,
        format: DocumentFormat,
        /// What the title shows: `path`'s file name, or `UNTITLED`.
        name: String,
        dirty: bool,
        /// The open file as last read, saved or acknowledged, to notice another program
        /// changing it. `None` for an untitled document.
        disk_stamp: Option<FileStamp>,
        /// The file's disappearance has been reported; don't repeat it on every activation.
        missing_reported: bool,
        /// The on-disk version the user just declined to overwrite. Closing that prompt
        /// reactivates the window; asking 読み込み直しますか about the very same change right
        /// after would be a second prompt for one decision.
        declined_overwrite: Option<FileStamp>,
    }

    /// What `DocState::on_disk_checked` leaves for the caller to do (the state is already
    /// updated).
    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum DiskAction {
        Nothing,
        /// Tell the user the file at this path is gone.
        ReportMissing(PathBuf),
        /// Ask whether to reload the file at `path` (already acknowledged either way).
        AskReload {
            path: PathBuf,
            name: String,
            dirty: bool,
        },
    }

    impl Default for DocState {
        fn default() -> Self {
            DocState {
                path: None,
                format: DocumentFormat::default(),
                name: UNTITLED.into(),
                dirty: false,
                disk_stamp: None,
                missing_reported: false,
                declined_overwrite: None,
            }
        }
    }

    impl DocState {
        pub(super) fn path(&self) -> Option<&Path> {
            self.path.as_deref()
        }

        pub(super) fn format(&self) -> DocumentFormat {
            self.format
        }

        pub(super) fn name(&self) -> &str {
            &self.name
        }

        pub(super) fn dirty(&self) -> bool {
            self.dirty
        }

        pub(super) fn disk_stamp(&self) -> Option<FileStamp> {
            self.disk_stamp
        }

        /// The document is now `path` (`None`: untitled) in `format`, as on disk at `stamp`.
        /// Everything that described the previous document goes with it.
        pub(super) fn set_document(&mut self, path: Option<PathBuf>, format: DocumentFormat, stamp: Option<FileStamp>) {
            self.name = path
                .as_deref()
                .and_then(Path::file_name)
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| UNTITLED.into());
            self.path = path;
            self.format = format;
            self.set_disk_stamp(stamp);
        }

        /// What is on disk is now known to be ours (read or just written): what was said
        /// about the earlier version — gone, or declined to overwrite — no longer applies.
        pub(super) fn set_disk_stamp(&mut self, stamp: Option<FileStamp>) {
            self.disk_stamp = stamp;
            self.missing_reported = false;
            self.declined_overwrite = None;
        }

        /// The user declined to overwrite the on-disk version `now`.
        pub(super) fn decline_overwrite(&mut self, now: FileStamp) {
            self.declined_overwrite = Some(now);
        }

        /// The user edited the text. True when that is the change from clean to dirty.
        pub(super) fn mark_dirty(&mut self) -> bool {
            !std::mem::replace(&mut self.dirty, true)
        }

        /// The text no longer has unsaved changes (read, saved, or replaced). True when
        /// that is the change from dirty to clean.
        pub(super) fn mark_clean(&mut self) -> bool {
            std::mem::replace(&mut self.dirty, false)
        }

        /// A worker found `change` comparing `checked_path` with `checked_stamp`. Acted on
        /// only if that still describes the document (another file may have been opened,
        /// or this one saved, while it looked).
        pub(super) fn on_disk_checked(
            &mut self,
            checked_path: &Path,
            checked_stamp: FileStamp,
            change: DiskChange,
        ) -> DiskAction {
            let (Some(path), Some(recorded)) = (self.path.clone(), self.disk_stamp) else {
                return DiskAction::Nothing;
            };
            if path != checked_path || recorded != checked_stamp {
                return DiskAction::Nothing;
            }
            match change {
                DiskChange::Unchanged => DiskAction::Nothing,
                DiskChange::Missing if !self.missing_reported => {
                    self.missing_reported = true;
                    DiskAction::ReportMissing(path)
                }
                DiskChange::Missing => DiskAction::Nothing,
                DiskChange::Modified(now) if self.declined_overwrite == Some(now) => DiskAction::Nothing,
                DiskChange::Modified(now) => {
                    // Acknowledged either way: a reload that fails (say, the file is no
                    // longer UTF-8) must not ask again on every activation. Through
                    // `set_disk_stamp`: this is a new version, so a later deletion is news.
                    self.set_disk_stamp(Some(now));
                    DiskAction::AskReload { path, name: self.name.clone(), dirty: self.dirty }
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{DiskAction, DocState};
        use crate::document::{self, DiskChange, DocumentFormat, FileStamp};
        use std::path::{Path, PathBuf};

        /// Two different stamps of a real file (`FileStamp` has no public constructor).
        fn two_stamps() -> (PathBuf, FileStamp, FileStamp) {
            let dir = std::env::temp_dir().join(format!(
                "mymdedit-docstate-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("a.md");
            std::fs::write(&path, "a").unwrap();
            let first = document::stamp(&path).unwrap();
            std::fs::write(&path, "abc").unwrap();
            let second = document::stamp(&path).unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
            assert_ne!(first, second);
            (path, first, second)
        }

        fn opened(path: &Path, stamp: FileStamp) -> DocState {
            let mut d = DocState::default();
            d.set_document(Some(path.to_path_buf()), DocumentFormat::default(), Some(stamp));
            d
        }

        #[test]
        fn missing_is_reported_once_per_disappearance() {
            let (path, first, _) = two_stamps();
            let mut d = opened(&path, first);
            assert_eq!(d.on_disk_checked(&path, first, DiskChange::Missing), DiskAction::ReportMissing(path.clone()));
            assert_eq!(d.on_disk_checked(&path, first, DiskChange::Missing), DiskAction::Nothing);
        }

        /// B2-1: kept after a reload prompt, then deleted again — the second deletion
        /// must be reported too.
        #[test]
        fn acknowledging_a_change_rearms_the_missing_report() {
            let (path, first, second) = two_stamps();
            let mut d = opened(&path, first);
            assert_eq!(d.on_disk_checked(&path, first, DiskChange::Missing), DiskAction::ReportMissing(path.clone()));
            let action = d.on_disk_checked(&path, first, DiskChange::Modified(second));
            assert_eq!(action, DiskAction::AskReload { path: path.clone(), name: "a.md".into(), dirty: false });
            assert_eq!(d.disk_stamp(), Some(second));
            assert_eq!(d.on_disk_checked(&path, second, DiskChange::Missing), DiskAction::ReportMissing(path.clone()));
        }

        #[test]
        fn a_declined_version_is_not_asked_about_until_it_changes_again() {
            let (path, first, second) = two_stamps();
            let mut d = opened(&path, first);
            d.decline_overwrite(second);
            assert_eq!(d.on_disk_checked(&path, first, DiskChange::Modified(second)), DiskAction::Nothing);
            assert_eq!(d.disk_stamp(), Some(first));
            // Saving over it makes the disk ours again; the decline no longer applies.
            d.set_disk_stamp(Some(first));
            assert!(matches!(
                d.on_disk_checked(&path, first, DiskChange::Modified(second)),
                DiskAction::AskReload { .. }
            ));
        }

        #[test]
        fn a_stale_result_is_ignored() {
            let (path, first, second) = two_stamps();
            let mut d = opened(&path, second);
            assert_eq!(d.on_disk_checked(&path, first, DiskChange::Missing), DiskAction::Nothing);
            assert_eq!(
                d.on_disk_checked(&path.with_file_name("b.md"), second, DiskChange::Missing),
                DiskAction::Nothing
            );
            let mut untitled = DocState::default();
            assert_eq!(untitled.on_disk_checked(&path, first, DiskChange::Missing), DiskAction::Nothing);
        }

        /// B2-10: a path without a file name still titles the document, never as "".
        #[test]
        fn name_follows_the_path_or_falls_back_to_untitled() {
            let mut d = DocState::default();
            assert_eq!(d.name(), super::UNTITLED);
            d.set_document(Some(PathBuf::from(r"C:\notes\a.md")), DocumentFormat::default(), None);
            assert_eq!(d.name(), "a.md");
            d.set_document(Some(PathBuf::from(r"C:\")), DocumentFormat::default(), None);
            assert_eq!(d.name(), super::UNTITLED);
            d.set_document(None, DocumentFormat::default(), None);
            assert_eq!((d.name(), d.path()), (super::UNTITLED, None));
        }

        /// B2-3: the caller releases the shutdown block on the dirty-to-clean change only.
        #[test]
        fn dirty_transitions_are_reported_once() {
            let mut d = DocState::default();
            assert!(!d.mark_clean());
            assert!(d.mark_dirty());
            assert!(!d.mark_dirty());
            assert!(d.dirty());
            assert!(d.mark_clean());
            assert!(!d.mark_clean());
            assert!(!d.dirty());
        }
    }
}

use doc_state::DocState;

/// The window's handles. A module of its own so that `Cell::set` is out of reach: `ui` is
/// written back only through `update` (`App::update_ui`), never as a get/set pair between
/// which a re-entrant call could change a field that the `set` then overwrites.
mod ui_cell {
    use std::cell::Cell;

    use super::Ui;

    #[derive(Default)]
    pub(super) struct UiCell(Cell<Ui>);

    impl UiCell {
        pub(super) fn get(&self) -> Ui {
            self.0.get()
        }

        /// `f` gets the current value, and what it leaves is the new one.
        pub(super) fn update(&self, f: impl FnOnce(&mut Ui)) {
            let mut ui = self.0.get();
            f(&mut ui);
            self.0.set(ui);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::UiCell;

        #[test]
        fn an_update_keeps_what_it_does_not_change() {
            let cell = UiCell::default();
            cell.update(|ui| ui.dpi = 144);
            cell.update(|ui| ui.fonts = Default::default());
            assert_eq!(cell.get().dpi, 144);
        }
    }
}
use ui_cell::UiCell;

mod find;
use find::FindState;

mod recent;
use recent::RecentState;

mod disk_check;
use disk_check::DiskCheckState;

/// `App::busy` held (inside a `ModalScope`) until dropped, so no early return or `?` can
/// leave it set — a stuck `busy` refuses every later modal command and every close.
struct Busy<'a>(&'a Cell<bool>);

impl<'a> Busy<'a> {
    /// `None` when `flag` is already held.
    fn try_take(flag: &'a Cell<bool>) -> Option<Self> {
        // Not `then_some`: that would build (and drop) a guard even when already held,
        // and dropping it would clear the other holder's flag.
        if flag.replace(true) { None } else { Some(Busy(flag)) }
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// Proof that a modal of ours may be shown now, from `App::modal` until dropped. Every
/// `App` method that shows modal UI (a prompt, a picker, a dialog, a popup menu, a
/// browser launch that can pump DDE messages) takes `&ModalScope`, so none can be called
/// without one — which method is modal is stated by its signature, not by a list.
///
/// Dropping it frees `busy` first and then runs `then` (`App::deliver_deferred`: what
/// arrived while the modal was up), once, on every way out of the scope.
struct ModalScope<'a> {
    busy: Option<Busy<'a>>,
    then: Option<Box<dyn FnOnce() + 'a>>,
}

impl<'a> ModalScope<'a> {
    /// `None` when `flag` is already held (another modal is up); `then` is not run.
    fn try_take(flag: &'a Cell<bool>, then: impl FnOnce() + 'a) -> Option<Self> {
        let busy = Busy::try_take(flag)?;
        Some(ModalScope { busy: Some(busy), then: Some(Box::new(then)) })
    }

    /// Ends the scope without running `then`: what waited stays queued for the end of
    /// the next modal (when the session is about to end, nothing new may appear).
    fn release_without_delivering(mut self) {
        self.then = None;
    }
}

impl Drop for ModalScope<'_> {
    fn drop(&mut self) {
        // Freed first: what `then` delivers takes it again for its own prompts.
        drop(self.busy.take());
        let then = self.then.take();
        // Unwinding from a panic: no prompts now, and a second panic would abort.
        if let Some(then) = then
            && !std::thread::panicking()
        {
            then();
        }
    }
}

pub struct App {
    ui: UiCell,
    /// The fonts whose handles `ui.fonts` holds; `None` until the window is built.
    fonts: Cell<Option<FontOwners>>,
    /// The current theme's colors. A `Cell`, not part of `state`: `main_proc` reads it for
    /// every message (the menu bar's painting), and a `state` borrow there would panic on
    /// any message that arrives while `state` is mutably borrowed.
    palette: Cell<Palette>,
    state: RefCell<State>,
    pub preview: RefCell<Preview>,
    /// Set while the app itself replaces the text, so the change is not "dirty".
    suppress_dirty: Cell<bool>,
    close_confirmed: Cell<bool>,
    /// The character (`\r` or `\t`) whose key was consumed on key-down, to drop the
    /// WM_CHAR that follows; 0 for none.
    swallow_char: Cell<u16>,
    /// Re-entrancy guard for commands that show a modal dialog.
    busy: Cell<bool>,
    hovered: Cell<HWND>,
    /// A render request is queued (see `request_render`).
    render_pending: Cell<bool>,
    /// The scroll-sync timer is running (it is stopped while the window is minimized).
    scroll_timer_on: Cell<bool>,
    /// Ctrl+wheel movement not yet worth a whole zoom step.
    wheel_accum: Cell<i32>,
    /// The find/replace dialog (`find`).
    find: FindState,
    /// The recent-folder probe (`recent`).
    recent: RecentState,
    /// The external-change check (`disk_check`).
    disk_check: DiskCheckState,
    /// The file of the last drop, waiting for `WM_APP_OPEN_DROPPED`. Only a slot, not a
    /// queue: a second drop before it is opened replaces the first.
    dropped: RefCell<Option<PathBuf>>,
}

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

pub fn app() -> Rc<App> {
    APP.with(|a| a.borrow().clone()).expect("app not initialized")
}

fn try_app() -> Option<Rc<App>> {
    APP.with(|a| a.borrow().clone())
}

/// Runs the app until the main window closes. `launch_file` is a path given on the
/// command line (how Explorer passes the double-clicked `.md`).
pub fn run(launch_file: Option<PathBuf>) -> windows::core::Result<()> {
    let settings = SettingsStore::load();
    let installed_fonts = dialogs::installed_fonts();
    let icon_face = if installed_fonts.iter().any(|f| f == "Segoe Fluent Icons") {
        "Segoe Fluent Icons"
    } else {
        "Segoe MDL2 Assets"
    };
    let dark = is_dark(settings.current().theme);
    theme::set_app_dark_mode(dark);

    let app = Rc::new(App {
        ui: UiCell::default(),
        fonts: Cell::new(None),
        palette: Cell::new(Palette::new(dark)),
        state: RefCell::new(State {
            doc: DocState::default(),
            zoom: 100,
            settings,
            errors: Vec::new(),
            html: Rc::default(),
            code_blocks: Vec::new(),
            copy_token: 0,
            lines: 1,
            utf16_units: 0,
            scroll_ratio: 0.0,
            layout: Layout::default(),
            installed_fonts,
            icon_face,
        }),
        preview: RefCell::new(Preview::default()),
        suppress_dirty: Cell::new(false),
        close_confirmed: Cell::new(false),
        swallow_char: Cell::new(0),
        busy: Cell::new(false),
        hovered: Cell::new(HWND::default()),
        wheel_accum: Cell::new(0),
        render_pending: Cell::new(false),
        scroll_timer_on: Cell::new(false),
        find: FindState::leaked_for_app_lifetime(),
        recent: RecentState::default(),
        disk_check: DiskCheckState::default(),
        dropped: RefCell::new(None),
    });
    APP.with(|a| *a.borrow_mut() = Some(app.clone()));

    app.create_window()?;
    let ui = app.ui.get();
    // Settings load before any UI exists; tell the user now that the banner does.
    let warning = app.state.borrow_mut().settings.take_load_warning();
    if let Some(warning) = warning {
        app.report_error("SettingsStore.load", &warning, None);
    }

    app.load_document(
        SAMPLE_CONTENT,
        (None, DocumentFormat::default(), None),
        "Startup",
        "サンプル文書を表示できませんでした。",
    );
    if let Some(path) = launch_file
        && let Some(modal) = app.modal()
    {
        // Falls back to the sample document (with the error banner) if unreadable.
        app.open_path(&modal, &path);
    }
    app.rebuild_recent_menu();
    preview::start(&app, ui.hwnd);

    unsafe {
        let _ = ShowWindow(ui.hwnd, SW_SHOWDEFAULT);
        let _ = SetFocus(Some(ui.editor));
        // Started minimized, WM_SIZE has already come and gone: ask the window itself.
        app.set_scroll_timer(!IsIconic(ui.hwnd).as_bool());

        let mut msg = MSG::default();
        loop {
            // BOOL with three values: 0 is WM_QUIT, -1 an error that would repeat forever.
            match GetMessageW(&mut msg, None, 0, 0).0 {
                0 => break,
                -1 => {
                    log::error("GetMessageW", windows::core::Error::from_thread());
                    break;
                }
                _ => {}
            }
            let find = app.find.dialog();
            if !find.is_invalid() && IsDialogMessageW(find, &msg).as_bool() {
                continue;
            }
            if TranslateAcceleratorW(ui.hwnd, ui.accel, &msg) != 0 {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    APP.with(|a| *a.borrow_mut() = None);
    Ok(())
}

const BANNER_MAX_MESSAGES: usize = 3;

/// Adds a message to the banner without losing the ones before it: two failures in a
/// row (a removed folder, then the settings write about it) are both worth reading.
fn push_banner_message(messages: &mut Vec<String>, message: &str) {
    if messages.last().is_some_and(|m| m == message) {
        return;
    }
    messages.push(message.to_string());
    if messages.len() > BANNER_MAX_MESSAGES {
        messages.remove(0);
    }
}

/// The banner for a failed read: `message` (which names the file) and then the cause.
fn file_error_message(message: &str, e: &ReadError) -> String {
    format!("{message} ({e})")
}

/// The 見出しへ移動 menu's items for `entries`: (flags, id, menu text). A heading's id is
/// its index + 1 (TrackPopupMenu returns 0 for "none chosen"); its label, plain text from
/// `md_ops`, becomes menu text here, once (`win::menu_text`).
fn outline_items(entries: &[md_ops::OutlineEntry]) -> Vec<(MENU_ITEM_FLAGS, usize, String)> {
    entries
        .iter()
        .map(|e| match e.heading {
            Some(i) => (MF_STRING, i + 1, win::menu_text(&e.label)),
            None => (MF_STRING | MF_GRAYED, 0, win::menu_text(&e.label)),
        })
        .collect()
}

/// What had just happened to a file whose stamp could not be taken.
#[derive(Clone, Copy)]
enum Untracked {
    Read,
    Saved,
}

/// The banner for a file whose stamp could not be taken (`App::warn_if_untracked`).
fn untracked_message(what: Untracked, path: &Path) -> String {
    let done = match what {
        Untracked::Read => "読み込みましたが、読み込んだ",
        Untracked::Saved => "保存しましたが、保存した",
    };
    format!(
        "{done}ファイルの更新日時とサイズを記録できませんでした: {}  次に開くか保存するまで、別のアプリによる変更を検知できません。",
        path.display()
    )
}

/// A dropped file that will not be opened: recorded, and the user hears it (`beep`)
/// rather than dropping it and seeing nothing happen.
fn refuse_drop(why: impl std::fmt::Display) {
    log::error("FileDrop", why);
    beep();
}

/// The "can't do that now" answer to a click or a key.
fn beep() {
    unsafe {
        let _ = MessageBeep(MB_OK);
    }
}

fn is_dark(theme: Theme) -> bool {
    match theme {
        Theme::System => theme::system_prefers_dark(),
        Theme::Light => false,
        Theme::Dark => true,
    }
}

fn menu_label(text: &str) -> HSTRING {
    HSTRING::from(text)
}

impl App {
    fn editor(&self) -> Editor {
        Editor(self.ui.get().editor)
    }

    fn hwnd(&self) -> HWND {
        self.ui.get().hwnd
    }

    /// The only way `ui` changes (`UiCell` has no other). `f` gets the current value and
    /// nothing can run between the read and the write back, so a field another path
    /// changed in the meantime (the find dialog's handle, cleared by FR_DIALOGTERM) is
    /// never overwritten with a stale copy. `f` must not call into `App` or Win32.
    fn update_ui(&self, f: impl FnOnce(&mut Ui)) {
        self.ui.update(f);
    }

    pub fn main_hwnd(&self) -> HWND {
        self.hwnd()
    }

    pub fn post_command(&self, cmd: u16) {
        unsafe {
            let _ = PostMessageW(Some(self.hwnd()), WM_COMMAND, WPARAM(cmd as usize), LPARAM(0));
        }
    }

    // ---- window construction ----------------------------------------------------

    fn create_window(&self) -> windows::core::Result<()> {
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let class = w!("MyMDeditMainWindow");
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(main_proc),
                hInstance: instance.into(),
                // MAKEINTRESOURCE(1): an integer resource id smuggled in a pointer, not an address.
                hIcon: LoadIconW(Some(instance.into()), PCWSTR(std::ptr::without_provenance(1))).unwrap_or_default(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: class,
                ..Default::default()
            };
            // Unchecked, a failure here surfaced as CreateWindowExW's "class not found"
            // (1407), hiding the real cause.
            if RegisterClassExW(&wc) == 0 {
                return Err(windows::core::Error::from_thread());
            }

            let menu = self.build_menu()?;
            let title = HSTRING::from(UNTITLED);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                &title,
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                None,
                Some(menu),
                Some(instance.into()),
                None,
            )?;
            // A comfortable default size for a split editor, centered on the primary screen.
            // The window may have been created on another monitor (Explorer passes the one
            // it was launched from); moving it across a DPI boundary sends WM_DPICHANGED
            // before main_proc knows this window, so it is lost. Hence the DPI is read
            // again once the window has arrived, and the size redone if it changed.
            let mut dpi = win::dpi_of(hwnd);
            for _ in 0..2 {
                let (w, h) = (scale(1200, dpi), scale(800, dpi));
                let x = (GetSystemMetrics(SM_CXSCREEN) - w).max(0) / 2;
                let y = (GetSystemMetrics(SM_CYSCREEN) - h).max(0) / 2;
                if let Err(e) = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER) {
                    log::error("SetWindowPos", &e);
                }
                let arrived = win::dpi_of(hwnd);
                if arrived == dpi {
                    break;
                }
                dpi = arrived;
            }

            let editor = Editor::create(hwnd, ID_EDITOR)?;
            // Without it list continuation, Tab indenting and the app-wide Ctrl+wheel zoom are
            // silently gone; the log says why.
            install_subclass(editor.hwnd(), editor_proc, "editor");
            // Files dropped anywhere on the window but the editor (which reports its own
            // as EN_DROPFILES) arrive as WM_DROPFILES. Not those dropped on the preview:
            // WebView2 takes the drop in its own process and refuses it (AllowExternalDrop
            // is off), so nothing reaches this window and nothing is opened.
            DragAcceptFiles(hwnd, true);

            let mut buttons = [HWND::default(); TOOL_BUTTON_COUNT];
            for (slot, b) in buttons.iter_mut().zip(TOOL_BUTTONS.iter()) {
                *slot = self.create_owner_draw_button(hwnd, b.id)?;
                // The window text is never drawn (owner-draw) but is the button's
                // accessible name for screen readers and UI automation.
                let name = HSTRING::from(b.tip);
                let _ = SetWindowTextW(*slot, &name);
            }
            let error_close = self.create_owner_draw_button(hwnd, ID_ERROR_CLOSE)?;
            let close_name = HSTRING::from("閉じる");
            let _ = SetWindowTextW(error_close, &close_name);
            let _ = ShowWindow(error_close, SW_HIDE);

            let tooltip = CreateWindowExW(
                WS_EX_TOPMOST,
                TOOLTIPS_CLASSW,
                None,
                WS_POPUP | WINDOW_STYLE(0x01 | 0x02), // TTS_ALWAYSTIP | TTS_NOPREFIX
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                Some(hwnd),
                None,
                Some(instance.into()),
                None,
            )?;
            send(tooltip, TTM_SETMAXTIPWIDTH, 0, tooltip_width(dpi));
            for (h, b) in buttons.iter().zip(TOOL_BUTTONS.iter()) {
                let mut text = wide(b.tip);
                let ti = TTTOOLINFOW {
                    cbSize: size_of::<TTTOOLINFOW>() as u32,
                    uFlags: TTF_IDISHWND | TTF_SUBCLASS,
                    hwnd,
                    uId: h.0 as usize,
                    lpszText: PWSTR(text.as_mut_ptr()),
                    ..Default::default()
                };
                send(tooltip, TTM_ADDTOOLW, 0, &ti as *const _ as isize);
            }

            let accels: Vec<ACCEL> = ACCELERATORS
                .iter()
                .map(|&(key, ctrl, shift, cmd)| {
                    let mut f = FVIRTKEY;
                    if ctrl {
                        f |= FCONTROL;
                    }
                    if shift {
                        f |= FSHIFT;
                    }
                    ACCEL { fVirt: f, key, cmd }
                })
                .collect();
            let accel = CreateAcceleratorTableW(&accels)?;

            self.find.init();

            let built = Ui {
                hwnd,
                editor: editor.hwnd(),
                tooltip,
                error_close,
                buttons,
                file_menu: GetSubMenu(menu, 0),
                accel,
                dpi,
                fonts: Fonts::default(),
            };
            self.update_ui(|ui| *ui = built);
            self.create_fonts();
            // `reapply_display` minus the render: there is no preview yet, and the first
            // render follows the document's load.
            self.apply_theme();
            self.apply_editor_font();
            self.layout();
        }
        Ok(())
    }

    fn create_owner_draw_button(&self, parent: HWND, id: u16) -> windows::core::Result<HWND> {
        unsafe {
            let h = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                None,
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_OWNERDRAW as u32),
                0,
                0,
                0,
                0,
                Some(parent),
                Some(HMENU(id as usize as *mut _)),
                None,
                None,
            )?;
            install_subclass(h, button_proc, "toolbar button");
            Ok(h)
        }
    }

    fn build_menu(&self) -> windows::core::Result<HMENU> {
        unsafe {
            let bar = CreateMenu()?;
            // A command with an accelerator gets its keys from ACCELERATORS; the others
            // (RichEdit's own keys, Alt+F4) write theirs after a tab.
            let add = |menu: HMENU, id: u16, text: &str| {
                debug_assert!(shortcut_of(id).is_none() || !text.contains('\t'), "{text}: keys come from ACCELERATORS");
                let label = match shortcut_of(id) {
                    Some(keys) => format!("{text}\t{keys}"),
                    None => text.to_string(),
                };
                let t = menu_label(&label);
                log::if_err("AppendMenuW", AppendMenuW(menu, MF_STRING, id as usize, &t));
            };
            let sep = |menu: HMENU| {
                log::if_err("AppendMenuW separator", AppendMenuW(menu, MF_SEPARATOR, 0, None));
            };
            let popup = |title: &str, sub: HMENU| {
                let t = menu_label(title);
                log::if_err("AppendMenuW popup", AppendMenuW(bar, MF_POPUP, sub.0 as usize, &t));
            };

            let file = CreatePopupMenu()?;
            add(file, ID_NEW, "新規");
            add(file, ID_OPEN, "開く");
            sep(file);
            add(file, ID_SAVE, "保存");
            add(file, ID_SAVE_AS, "名前を付けて保存");
            sep(file); // Recent folders go just above this (rebuild_recent_menu).
            add(file, ID_EXIT, "終了\tAlt+F4");
            popup("ファイル", file);

            let edit = CreatePopupMenu()?;
            add(edit, ID_UNDO, "元に戻す\tCtrl+Z");
            add(edit, ID_REDO, "やり直し\tCtrl+Y");
            sep(edit);
            add(edit, ID_CUT, "切り取り\tCtrl+X");
            add(edit, ID_COPY, "コピー\tCtrl+C");
            add(edit, ID_PASTE, "貼り付け\tCtrl+V");
            sep(edit);
            add(edit, ID_SELECT_ALL, "すべて選択\tCtrl+A");
            sep(edit);
            add(edit, ID_TASK, "タスクの切り替え");
            popup("編集", edit);

            let find = CreatePopupMenu()?;
            add(find, ID_FIND, "検索...");
            add(find, ID_REPLACE, "置換...");
            sep(find);
            add(find, ID_OUTLINE, "見出しへ移動...");
            add(find, ID_GOTO_LINE, "行へ移動...");
            popup("検索", find);

            let settings = CreatePopupMenu()?;
            add(settings, ID_SETTINGS, "設定を開く...");
            popup("設定", settings);

            let help = CreatePopupMenu()?;
            add(help, ID_SHORTCUTS, "ショートカット一覧...");
            sep(help);
            add(help, ID_HELP_GITHUB, "GitHub のページを開く");
            add(help, ID_HELP_RELEASES, "最新版を確認");
            sep(help);
            add(help, ID_ABOUT, "バージョン情報...");
            popup("ヘルプ", help);
            Ok(bar)
        }
    }

    fn create_fonts(&self) {
        let dpi = self.ui.get().dpi;
        let icon_face = self.state.borrow().icon_face;
        let fonts = FontOwners {
            ui: win::message_font(dpi, false),
            bold: win::message_font(dpi, true),
            icon: win::font(icon_face, scale(16, dpi), false),
            icon_small: win::font(icon_face, scale(10, dpi), false),
            menu: win::menu_font(dpi),
        };
        let handles = fonts.handles();
        self.update_ui(|ui| ui.fonts = handles);
        // The old fonts are deleted only now, with `ui` no longer holding their handles.
        drop(self.fonts.replace(Some(fonts)));
    }

    // ---- theme, fonts, layout -----------------------------------------------------

    /// After any change to how things look (theme, fonts, colors): every part follows.
    /// `apply_theme` alone would change the palette but leave the editor's text color
    /// (set by `apply_editor_font`) and the preview (`rerender`) on the old one.
    fn reapply_display(&self) {
        self.apply_theme();
        self.apply_editor_font();
        self.rerender();
    }

    fn apply_theme(&self) {
        let ui = self.ui.get();
        let dark = is_dark(self.state.borrow().settings.current().theme);
        let palette = Palette::new(dark);
        self.palette.set(palette);
        theme::set_app_dark_mode(dark);
        theme::allow_dark_for_window(ui.hwnd, dark);
        theme::set_title_bar_dark(ui.hwnd, dark);
        theme::set_control_theme(ui.editor, dark, "DarkMode_Explorer");
        theme::set_control_theme(ui.tooltip, dark, "DarkMode_Explorer");
        self.editor().set_background(palette.editor_bg);
        preview::set_background(self, palette.editor_bg);
        self.repaint_chrome();
    }

    /// Repaints what the app draws itself — the menu bar, the window, the toolbar buttons —
    /// after their colors or fonts changed.
    fn repaint_chrome(&self) {
        let ui = self.ui.get();
        unsafe {
            let _ = DrawMenuBar(ui.hwnd);
            // Repaint the non-client area too: the menu bar is painted there.
            let _ = SetWindowPos(ui.hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
            let _ = InvalidateRect(Some(ui.hwnd), None, true);
            for b in ui.buttons.iter().chain([&ui.error_close]) {
                let _ = InvalidateRect(Some(*b), None, true);
            }
        }
    }

    fn apply_editor_font(&self) {
        let (face, size, color) = {
            let st = self.state.borrow();
            let s = st.settings.current();
            (
                dialogs::resolve_font(&s.editor_font_family, &st.installed_fonts, "Consolas"),
                s.editor_font_size,
                self.palette.get().editor_text,
            )
        };
        let own = self.suppress_dirty();
        self.editor().set_font(&own, &face, size, color);
    }

    fn layout(&self) {
        let ui = self.ui.get();
        // A minimized client area is 0x0: laid out, the panes would get negative sizes
        // (handed to WebView2 as such). Restoring sends WM_SIZE, which lays out then.
        // Checked here, not in WM_SIZE, because an error banner lays out too.
        if unsafe { IsIconic(ui.hwnd) }.as_bool() {
            return;
        }
        let s = |v: i32| scale(v, ui.dpi);
        let mut client = RECT::default();
        unsafe {
            let _ = GetClientRect(ui.hwnd, &mut client);
        }
        let (w, h) = (client.right, client.bottom);

        let toolbar = RECT { left: 0, top: 0, right: w, bottom: s(40) };
        let error_text = {
            let st = self.state.borrow();
            (!st.errors.is_empty()).then(|| st.errors.join("\n"))
        };
        let error_h = match &error_text {
            Some(text) => self.measure_error_height(text, w),
            None => 0,
        };
        let error = RECT { left: 0, top: toolbar.bottom, right: w, bottom: toolbar.bottom + error_h };
        let footer = RECT { left: 0, top: (h - s(28)).max(error.bottom), right: w, bottom: h };
        let body_top = error.bottom;
        let body_bottom = footer.top;
        let half = (w - 1).max(0) / 2;
        let editor = RECT { left: 0, top: body_top, right: half, bottom: body_bottom };
        let divider = RECT { left: half, top: body_top, right: half + 1, bottom: body_bottom };
        let preview_rect = RECT { left: half + 1, top: body_top, right: w, bottom: body_bottom };

        unsafe {
            // Toolbar buttons, after a short vertical separator.
            let mut x = s(8) + s(1) + s(8);
            let bh = s(30);
            let by = (toolbar.bottom - bh) / 2;
            for (hb, b) in ui.buttons.iter().zip(TOOL_BUTTONS.iter()) {
                let bw = s(b.width);
                let _ = MoveWindow(*hb, x, by, bw, bh, true);
                x += bw + s(4);
            }
            let _ = MoveWindow(ui.editor, editor.left, editor.top, win::width(&editor), win::height(&editor), true);
            if error_h > 0 {
                let size = s(32);
                let _ = MoveWindow(ui.error_close, w - size - s(8), error.top + (error_h - size) / 2, size, size, true);
                let _ = ShowWindow(ui.error_close, SW_SHOW);
            } else {
                let _ = ShowWindow(ui.error_close, SW_HIDE);
            }
        }
        self.editor().set_padding(s(16));
        preview::set_bounds(self, preview_rect);
        self.state.borrow_mut().layout = Layout { toolbar, error, divider, preview: preview_rect, footer };
        unsafe {
            let _ = InvalidateRect(Some(ui.hwnd), None, false);
        }
    }

    fn error_text_rect(&self, width: i32) -> RECT {
        let s = |v: i32| scale(v, self.ui.get().dpi);
        RECT { left: s(44), top: 0, right: (width - s(52)).max(s(44) + 1), bottom: 0 }
    }

    fn measure_error_height(&self, text: &str, width: i32) -> i32 {
        let ui = self.ui.get();
        let s = |v: i32| scale(v, ui.dpi);
        let mut rc = self.error_text_rect(width);
        let mut buf: Vec<u16> = text.encode_utf16().collect();
        let hdc = unsafe { GetDC(Some(ui.hwnd)) };
        if hdc.is_invalid() {
            // Unmeasured, the banner gets its minimum height: some of the text may be cut.
            log::error("GetDC", "no DC to measure the error banner");
        } else {
            let font = win::select_font(hdc, ui.fonts.ui, "error banner measure");
            let flags = DT_WORDBREAK | DT_NOPREFIX | DT_CALCRECT;
            if win::draw_text(hdc, &mut buf, &mut rc, flags, "error banner measure") == 0 {
                rc.bottom = rc.top;
            }
            drop(font);
            unsafe { ReleaseDC(Some(ui.hwnd), hdc) };
        }
        (win::height(&rc) + s(24)).max(s(48))
    }

    // ---- painting ---------------------------------------------------------------

    fn paint(&self) {
        let ui = self.ui.get();
        let s = |v: i32| scale(v, ui.dpi);
        let palette = self.palette.get();
        let (layout, error, footer_texts) = {
            let st = self.state.borrow();
            (
                st.layout,
                (!st.errors.is_empty()).then(|| st.errors.join("\n")),
                [
                    format!("行: {}", group_thousands(st.lines)),
                    format!("文字: {}", group_thousands(st.utf16_units)),
                    format!("ズーム: {}%", st.zoom),
                ],
            )
        };
        // Fonts are selected through `win::select_font` (one that cannot be leaves the text
        // in the DC's own font), and every guard is dropped before `EndPaint`.
        let mut ps = PAINTSTRUCT::default();
        let hdc = unsafe { BeginPaint(ui.hwnd, &mut ps) };
        unsafe { SetBkMode(hdc, TRANSPARENT) };

        // Toolbar + its bottom border + the separator before the buttons.
        fill(hdc, &layout.toolbar, palette.window_bg);
        let border = RECT { top: layout.toolbar.bottom - 1, ..layout.toolbar };
        fill(hdc, &border, palette.divider);
        let sep_h = s(20);
        let sep_top = (layout.toolbar.bottom - sep_h) / 2;
        fill(hdc, &RECT { left: s(8), top: sep_top, right: s(8) + s(1), bottom: sep_top + sep_h }, palette.divider);

        if let Some(text) = error {
            fill(hdc, &layout.error, palette.error_bg);
            {
                let _font = win::select_font(hdc, ui.fonts.icon, "error banner icon");
                unsafe { SetTextColor(hdc, palette.error_icon) };
                let mut icon = "\u{EA39}".encode_utf16().collect::<Vec<_>>();
                let mut icon_rc =
                    RECT { left: s(12), top: layout.error.top, right: s(40), bottom: layout.error.bottom };
                let flags = DT_SINGLELINE | DT_VCENTER | DT_CENTER;
                win::draw_text(hdc, &mut icon, &mut icon_rc, flags, "error banner icon");
            }
            let _font = win::select_font(hdc, ui.fonts.ui, "error banner");
            unsafe { SetTextColor(hdc, palette.text) };
            let mut rc = self.error_text_rect(layout.error.right);
            let mut buf: Vec<u16> = text.encode_utf16().collect();
            let mut measure = rc;
            let flags = DT_WORDBREAK | DT_NOPREFIX;
            // Unmeasured (0), the text gets the whole banner rather than none of it.
            let text_h = match win::draw_text(hdc, &mut buf, &mut measure, flags | DT_CALCRECT, "error banner") {
                0 => win::height(&layout.error),
                _ => win::height(&measure),
            };
            rc.top = layout.error.top + (win::height(&layout.error) - text_h) / 2;
            rc.bottom = rc.top + text_h;
            win::draw_text(hdc, &mut buf, &mut rc, flags, "error banner");
        }

        fill(hdc, &layout.divider, palette.divider);
        // Under the WebView until it exists (and if it never does).
        fill(hdc, &layout.preview, palette.editor_bg);

        fill(hdc, &layout.footer, palette.footer_bg);
        fill(hdc, &RECT { bottom: layout.footer.top + 1, ..layout.footer }, palette.divider);
        {
            let _font = win::select_font(hdc, ui.fonts.ui, "footer");
            unsafe { SetTextColor(hdc, palette.text) };
            let mut x = s(12);
            for t in footer_texts {
                let mut buf: Vec<u16> = t.encode_utf16().collect();
                let mut measure = RECT::default();
                // Unmeasured (0), the item still gets a place of its own.
                if win::draw_text(hdc, &mut buf, &mut measure, DT_SINGLELINE | DT_NOPREFIX | DT_CALCRECT, "footer") == 0
                {
                    measure = RECT { right: s(120), ..RECT::default() };
                }
                let mut rc = RECT {
                    left: x,
                    top: layout.footer.top + 1,
                    right: x + win::width(&measure),
                    bottom: layout.footer.bottom,
                };
                win::draw_text(hdc, &mut buf, &mut rc, DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_NOPREFIX, "footer");
                x = rc.right + s(16);
            }
        }
        unsafe {
            let _ = EndPaint(ui.hwnd, &ps);
        }
    }

    fn draw_button(&self, dis: &DRAWITEMSTRUCT) {
        let ui = self.ui.get();
        let palette = self.palette.get();
        let hovered = self.hovered.get() == dis.hwndItem;
        let pressed = dis.itemState.0 & ODS_SELECTED.0 != 0;
        let is_error_close = dis.CtlID == ID_ERROR_CLOSE as u32;
        let base = if is_error_close { palette.error_bg } else { palette.window_bg };
        let bg = if pressed {
            palette.pressed_bg
        } else if hovered {
            palette.hover_bg
        } else {
            base
        };
        let s = |v: i32| scale(v, ui.dpi);
        fill(dis.hDC, &dis.rcItem, bg);

        let (label, font, dropdown) = if is_error_close {
            ("\u{E711}", ButtonFont::Icon, false)
        } else {
            match TOOL_BUTTONS.iter().find(|b| b.id as u32 == dis.CtlID) {
                Some(b) => (b.label, b.font, b.dropdown),
                None => return,
            }
        };
        unsafe {
            SetBkMode(dis.hDC, TRANSPARENT);
            SetTextColor(dis.hDC, palette.text);
        }
        let font = match font {
            ButtonFont::Icon => ui.fonts.icon,
            ButtonFont::Bold => ui.fonts.bold,
            ButtonFont::Normal => ui.fonts.ui,
        };
        {
            let _font = win::select_font(dis.hDC, font, "toolbar button");
            let mut rc = dis.rcItem;
            if dropdown {
                rc.right -= s(12);
            }
            let mut buf: Vec<u16> = label.encode_utf16().collect();
            let flags = DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_NOPREFIX;
            win::draw_text(dis.hDC, &mut buf, &mut rc, flags, "toolbar button");
        }
        if dropdown {
            let _font = win::select_font(dis.hDC, ui.fonts.icon_small, "toolbar chevron");
            let mut chevron: Vec<u16> = "\u{E70D}".encode_utf16().collect();
            let mut crc = RECT { left: dis.rcItem.right - s(16), right: dis.rcItem.right - s(2), ..dis.rcItem };
            let flags = DT_SINGLELINE | DT_VCENTER | DT_CENTER;
            win::draw_text(dis.hDC, &mut chevron, &mut crc, flags, "toolbar chevron");
        }
    }

    fn invalidate_footer(&self) {
        let footer = self.state.borrow().layout.footer;
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd()), Some(&footer), false);
        }
    }

    fn update_title(&self) {
        let title = {
            let st = self.state.borrow();
            if st.doc.dirty() { format!("{} *", st.doc.name()) } else { st.doc.name().to_owned() }
        };
        let t = HSTRING::from(&title);
        unsafe {
            let _ = SetWindowTextW(self.hwnd(), &t);
        }
    }

    // ---- errors --------------------------------------------------------------------

    /// Records a failure and shows it in the banner under the toolbar — the app's only
    /// user-visible error surface. Stays until the user closes it.
    pub fn report_error(&self, context: &str, message: &str, cause: Option<&dyn std::fmt::Display>) {
        match cause {
            Some(c) => log::error(context, c),
            None => log::error(context, message),
        }
        push_banner_message(&mut self.state.borrow_mut().errors, message);
        self.layout();
    }

    /// `message` names the file (`read_and_apply` builds it); the cause follows it. An
    /// encoding error's text is written for the user but does not say which file it is
    /// about — a file opened from the command line or a drop shows it over the sample.
    fn report_file_error(&self, context: &str, message: &str, e: &ReadError) {
        let cause: Option<&dyn std::fmt::Display> = match e {
            ReadError::Io(io) => Some(io),
            ReadError::InvalidEncoding(_) | ReadError::ContainsNul | ReadError::EditorReplaces { .. } => None,
        };
        self.report_error(context, &file_error_message(message, e), cause);
    }

    fn dismiss_error(&self) {
        self.state.borrow_mut().errors.clear();
        self.layout();
    }

    // ---- text & preview ------------------------------------------------------------

    fn on_text_changed(&self) {
        self.request_render();
        if !self.suppress_dirty.get() {
            let became_dirty = self.state.borrow_mut().doc.mark_dirty();
            if became_dirty {
                self.update_title();
            }
        }
    }

    /// Renders once the queue is drained of the edits that are already waiting, instead of
    /// once per edit. Nothing is delayed when typing is slower than rendering, which keeps
    /// the spec's "no debounce" behaviour; only bursts (a paste, key repeat) coalesce.
    fn request_render(&self) {
        if self.render_pending.replace(true) {
            return;
        }
        unsafe {
            if PostMessageW(Some(self.hwnd()), WM_APP_RENDER, WPARAM(0), LPARAM(0)).is_err() {
                self.render_pending.set(false);
                self.rerender();
            }
        }
    }

    /// Re-renders the preview from the editor's text without touching the dirty flag.
    fn rerender(&self) {
        // The preview (and the footer's counts) keep showing the last text read in full.
        let text = match self.editor().text() {
            Ok(text) => text,
            Err(e) => return log::error("rerender", &e),
        };
        let markdown = String::from_utf16_lossy(&text);
        // A fresh token per render: the document cannot learn it, so it cannot forge a
        // copy button, and a click on a page already replaced names nothing.
        // Must be unguessable to the document (render::to_html_document): the system RNG,
        // falling back to the keyed hash only if that fails.
        let copy_token = win::secure_random_u64()
            .inspect_err(|e| log::error("secure_random_u64", e))
            .unwrap_or_else(|_| document::random_u64());
        let rendered = render::to_html_document(&markdown, self.state.borrow().settings.current(), copy_token);
        {
            let mut st = self.state.borrow_mut();
            st.lines = line_endings::count_lines(&text);
            st.utf16_units = text.len();
            st.html = Rc::new(rendered.html);
            st.code_blocks = rendered.code_blocks;
            st.copy_token = copy_token;
        }
        self.invalidate_footer();
        self.refresh_preview();
    }

    pub fn refresh_preview(&self) {
        // A second handle on the page, not a copy of it; the borrow ends here, before
        // WebView2 is called.
        let html = Rc::clone(&self.state.borrow().html);
        preview::navigate(self, &html);
    }

    /// A copy button in the preview was clicked: `uri` is its link.
    pub fn copy_code_block(&self, uri: &str) {
        let text = {
            let st = self.state.borrow();
            render::parse_copy_link(uri, st.copy_token).and_then(|i| st.code_blocks.get(i).cloned())
        };
        let Some(text) = text else {
            log::error("PreviewCopyIgnored", "copy link does not name a code block of the current render");
            return;
        };
        if let Err(e) = win::set_clipboard_text(self.hwnd(), &text) {
            self.report_error("CopyCodeBlock", "コードをクリップボードにコピーできませんでした。", Some(&e));
        }
    }

    pub fn view_state(&self) -> (i32, f64) {
        let st = self.state.borrow();
        (st.zoom, st.scroll_ratio)
    }

    /// Takes the modal re-entrancy guard; `None` when a modal of ours is already up. When
    /// the scope ends, what waited for it is delivered (`deliver_deferred`).
    fn modal(&self) -> Option<ModalScope<'_>> {
        ModalScope::try_take(&self.busy, || self.deliver_deferred())
    }

    /// `modal` for something the user just asked for: refused, it beeps rather than
    /// doing nothing without a word.
    fn modal_or_beep(&self) -> Option<ModalScope<'_>> {
        let modal = self.modal();
        if modal.is_none() {
            beep();
        }
        modal
    }

    /// Changes the editor makes until the guard drops are the app's own, not the user's.
    /// The editor's calls that send `EN_CHANGE` take this scope (`editor::OwnChange`).
    fn suppress_dirty(&self) -> OwnChange<'_> {
        OwnChange::begin(&self.suppress_dirty)
    }

    /// Makes `content` the document's text and `file` (path, format, stamp) its file, clean
    /// (after the caller has confirmed discarding). The text goes in first: when the editor
    /// does not take all of it, the document's path and format are not switched to a file
    /// whose text the editor does not hold — a save would write part of it over the file.
    /// The failure is reported as `message` under `context`.
    fn load_document(
        &self,
        content: &str,
        file: (Option<PathBuf>, DocumentFormat, Option<FileStamp>),
        context: &str,
        message: &str,
    ) -> bool {
        let editor = self.editor();
        let suppress = self.suppress_dirty();
        // Kept to put back if the new text does not go in whole. The undo history and the
        // scroll position cannot be put back; the text, the selection and dirty can.
        let previous = editor.text_and_selection();
        let result = editor.set_text(&suppress, content);
        let restored = result.is_err()
            && match previous {
                Ok((previous, start, len)) => {
                    let back =
                        editor.set_units(&suppress, &previous).inspect_err(|e| log::error("load_document restore", e));
                    if back.is_ok() {
                        editor.set_selection(start, len);
                        editor.scroll_caret();
                    }
                    back.is_ok()
                }
                Err(e) => {
                    log::error("load_document restore", &e);
                    false
                }
            };
        // EN_CHANGE from set_text has already asked for this; it coalesces, so asking again
        // only covers the case where no notification came.
        self.request_render();
        drop(suppress);
        match result {
            Ok(()) => {
                let (path, format, stamp) = file;
                self.state.borrow_mut().doc.set_document(path, format, stamp);
                self.mark_clean();
                self.update_title();
                true
            }
            Err(e) => {
                let outcome = if restored {
                    "今の文書の本文はそのまま残っていますが、元に戻す履歴は消えました。"
                } else {
                    // What the editor holds now is in no file: untitled, so no save can
                    // put it over one without the picker, and unsaved, so closing asks.
                    {
                        let mut st = self.state.borrow_mut();
                        st.doc.set_document(None, DocumentFormat::default(), None);
                        st.doc.mark_dirty();
                    }
                    self.update_title();
                    "エディタの内容は無題の文書として残しています。"
                };
                self.report_error(context, &format!("{message} (エディタに読み込めませんでした。{outcome})"), Some(&e));
                false
            }
        }
    }

    /// The document no longer has unsaved changes (read, saved, or replaced). Every such
    /// change comes through here, so a shutdown block reason registered while it was
    /// dirty (`on_query_end_session`) never outlives the changes it was about.
    fn mark_clean(&self) {
        let was_dirty = self.state.borrow_mut().doc.mark_clean();
        if was_dirty {
            self.release_shutdown_block();
        }
    }

    fn set_zoom(&self, zoom: i32) {
        let zoom = zoom.clamp(ZOOM_MIN, ZOOM_MAX);
        self.state.borrow_mut().zoom = zoom;
        self.editor().set_zoom(zoom);
        self.invalidate_footer();
        preview::sync_view(self);
    }

    fn zoom_by(&self, delta: i32) {
        let z = self.state.borrow().zoom;
        self.set_zoom(z + delta);
    }

    /// Runs the scroll-sync timer only while there is something on screen to follow: a
    /// minimized window would otherwise still wake the CPU 20 times a second.
    fn set_scroll_timer(&self, on: bool) {
        if self.scroll_timer_on.replace(on) == on {
            return;
        }
        unsafe {
            if on {
                if SetTimer(Some(self.hwnd()), TIMER_SCROLL_SYNC, 50, None) == 0 {
                    log::error("SetTimer", windows::core::Error::from_thread());
                    self.scroll_timer_on.set(false);
                }
            } else if let Err(e) = KillTimer(Some(self.hwnd()), TIMER_SCROLL_SYNC) {
                log::error("KillTimer", &e);
            }
        }
    }

    fn poll_scroll(&self) {
        let ratio = self.editor().scroll_ratio();
        let changed = {
            let mut st = self.state.borrow_mut();
            let changed = (st.scroll_ratio - ratio).abs() > 1e-4;
            st.scroll_ratio = ratio;
            changed
        };
        if changed {
            preview::sync_view(self);
        }
    }

    // ---- settings --------------------------------------------------------------------

    fn current_settings(&self) -> AppSettings {
        self.state.borrow().settings.current().clone()
    }

    /// The single place a settings write's failure, or its notice (a backup made, or a
    /// write not serialized with other instances'), becomes visible to the user.
    ///
    /// The write re-reads the file, so it can bring in another instance's changes (a
    /// theme switched over there). Whatever now differs on screen is re-applied here, so
    /// the window, the editor and the preview never show a mix of old and new settings.
    ///
    /// `change` runs while `state` is mutably borrowed (inside `SettingsStore::update`):
    /// it may only assign to the settings it is given, never call into `App`, Win32 or
    /// WebView2 — anything that can re-enter a window procedure panics there.
    fn persist_settings(&self, change: impl FnOnce(&mut AppSettings)) {
        let before = self.current_settings();
        let result = self.state.borrow_mut().settings.update(change);
        match result {
            Ok(None) => {}
            // Saved, with something the user should hear (see `SettingsStore::update`): the
            // file had gone bad since startup and was backed up first (as at startup, what
            // was lost and where the original went), and/or the write was not serialized
            // with other instances' (the lock wait ran out, or the lock was unusable).
            Ok(Some(notice)) => self.report_error("SettingsStore.save notice", &notice, None),
            Err(e) => self.report_error(
                "SettingsStore.save",
                "設定を保存できませんでした。この変更は次回の起動時には元に戻ります。",
                Some(&e),
            ),
        }
        let after = self.current_settings();
        if settings::display_differs(&before, &after) {
            self.reapply_display();
        }
        // The recent-folder items are looked up by position in the current list, so the
        // menu is rebuilt whenever that list changes — including when the write brought in
        // another instance's list, whatever this write was about.
        if before.recent_folders != after.recent_folders {
            self.rebuild_recent_menu();
        }
    }

    pub fn update_custom_colors(&self, colors: Vec<String>) {
        self.persist_settings(|s| s.custom_colors = colors);
    }

    fn open_settings(&self, _modal: &ModalScope) {
        let (current, fonts) = {
            let st = self.state.borrow();
            (st.settings.current().clone(), st.installed_fonts.clone())
        };
        let palette = self.palette.get();
        let fonts = if fonts.is_empty() { vec!["Segoe UI".into(), "Consolas".into()] } else { fonts };
        let edits = match settings_dialog::show(
            self.hwnd(),
            &current,
            &fonts,
            palette,
            Box::new(|colors| {
                if let Some(app) = try_app() {
                    app.update_custom_colors(colors);
                }
            }),
        ) {
            Ok(Some(edits)) => edits,
            Ok(None) => return,
            Err(e) => {
                // The user asked for this dialog; its absence needs explaining.
                self.report_error("SettingsDialog", "設定ダイアログを表示できませんでした。", Some(&e));
                return;
            }
        };
        // Applied onto the settings as of now, not as of when the dialog opened.
        // Re-applies the theme, fonts and preview itself when they changed.
        self.persist_settings(|s| *s = edits.apply(s));
    }

    // ---- recent folders: `recent` ----------------------------------------------------

    /// Handles what waited for a modal dialog to close, unless one is up; then it runs
    /// again when that modal's `ModalScope` ends: a waiting probe result (it opens a
    /// discard prompt and a file picker, which must never stack on another modal) and a
    /// disk check whose result was dropped.
    fn deliver_deferred(&self) {
        // Once closing is decided the window may already be destroyed (終了 runs
        // DestroyWindow inside its command): a prompt owned by it must not appear.
        if self.close_confirmed.get() {
            return;
        }
        let Some(modal) = self.modal() else { return };
        let pending = self.recent.take_pending();
        match pending {
            // When `modal` ends this runs again for the rest: the disk recheck, and a
            // newer probe result that arrived while this one's prompts were up.
            Some((folder, result)) => self.on_folder_probed(&modal, &folder, result),
            None => {
                // Nothing of its own was shown: coming back here would only loop.
                modal.release_without_delivering();
                if self.disk_check.take_recheck() {
                    self.check_external_change();
                }
            }
        }
    }

    // ---- file commands ---------------------------------------------------------------

    /// True when it is safe to replace the document. A save that fails or whose picker
    /// is cancelled leaves the document dirty, which reads as "not safe".
    /// `fail_open` decides what an undisplayable prompt means (true only for closing
    /// the window, so it can never become unclosable).
    fn confirm_discard(&self, modal: &ModalScope, fail_open: bool) -> bool {
        if !self.state.borrow().doc.dirty() {
            return true;
        }
        match dialogs::confirm_discard(self.hwnd()) {
            Ok(DiscardChoice::Save) => {
                self.save(modal);
                !self.state.borrow().doc.dirty()
            }
            Ok(DiscardChoice::Discard) => true,
            Ok(DiscardChoice::Cancel) => false,
            Err(e) => {
                log::error("confirm_discard", &e);
                fail_open
            }
        }
    }

    fn new_document(&self, modal: &ModalScope) {
        if !self.confirm_discard(modal, false) {
            return;
        }
        self.load_document(
            SAMPLE_CONTENT,
            (None, DocumentFormat::default(), None),
            "New",
            "新しい文書を作れませんでした。",
        );
    }

    fn open(&self, modal: &ModalScope) {
        // Gate before the picker: a save the gate triggers must never be followed by
        // loading a pre-save snapshot of the file it just wrote.
        if !self.confirm_discard(modal, false) {
            return;
        }
        match dialogs::open_file(self.hwnd(), None) {
            Ok(Some(path)) => self.read_and_apply(&path, "Open", "ファイルを開けませんでした"),
            Ok(None) => {}
            Err(e) => self.report_error("Open", &format!("ファイルを開けませんでした。 ({})", e.message()), Some(&e)),
        }
    }

    fn open_path(&self, modal: &ModalScope, path: &Path) {
        if !self.confirm_discard(modal, false) {
            return;
        }
        self.read_and_apply(path, "OpenFile", "ファイルを開けませんでした");
    }

    /// A file dropped on the window. Opened later, from `WM_APP_OPEN_DROPPED`: an editor
    /// drop arrives from inside the dragging program's drag loop, which must not wait on
    /// the discard prompt. A drop while a modal of ours is up is refused, not deferred —
    /// the user can drop it again once the dialog is gone. Every refusal goes through
    /// `refuse_drop`, so the user hears it, as for any other refused click or key.
    fn on_file_dropped(&self, path: Option<PathBuf>) {
        let Some(path) = path else {
            return refuse_drop("could not read the dropped file's name");
        };
        if self.busy.get() {
            return refuse_drop(format!("ignored a drop while a dialog is open: {}", path.display()));
        }
        *self.dropped.borrow_mut() = Some(path);
        unsafe {
            if let Err(e) = PostMessageW(Some(self.hwnd()), WM_APP_OPEN_DROPPED, WPARAM(0), LPARAM(0)) {
                self.dropped.borrow_mut().take();
                refuse_drop(format!("PostMessage: {e}"));
            }
        }
    }

    /// Opens the dropped file the way 開く does (`open_path`): the same discard prompt
    /// and the same read, so the same errors.
    fn open_dropped(&self) {
        let Some(path) = self.dropped.borrow_mut().take() else { return };
        if self.close_confirmed.get() {
            return;
        }
        let Some(modal) = self.modal() else {
            return refuse_drop(format!("ignored a drop while a dialog is open: {}", path.display()));
        };
        self.open_path(&modal, &path);
    }

    /// On failure the current document is deliberately left untouched. `what` is the
    /// failure without the file (「ファイルを開けませんでした」); the message adds the path,
    /// so every way in names the file it is about.
    fn read_and_apply(&self, path: &Path, context: &str, what: &str) {
        let message = format!("{what}: {}", path.display());
        match document::read(path) {
            Ok(doc) => self.apply_opened(doc, context, &message),
            Err(e) => self.report_file_error(context, &message, &e),
        }
    }

    /// Every read funnels through here, so the path, the on-disk format and the text
    /// can never describe different files.
    fn apply_opened(&self, doc: OpenedDocument, context: &str, message: &str) {
        if self.load_document(&doc.content, (Some(doc.path.clone()), doc.format, doc.stamp), context, message) {
            self.warn_if_untracked(Untracked::Read, &doc.path, doc.stamp);
            self.record_recent_folder(&doc.path);
        }
    }

    /// The document is now `path`, recorded at `stamp`. Without a stamp, neither the
    /// external-change check nor the overwrite check before saving has anything to compare
    /// with, for this document, until it is next read or saved: a protection the user
    /// relies on must not go away silently, whichever way the file came in.
    fn warn_if_untracked(&self, what: Untracked, path: &Path, stamp: Option<FileStamp>) {
        if stamp.is_none() {
            let context = match what {
                Untracked::Read => "Read stamp",
                Untracked::Saved => "Save stamp",
            };
            self.report_error(context, &untracked_message(what, path), None);
        }
    }

    fn save(&self, modal: &ModalScope) {
        let (path, format, recorded, name) = {
            let st = self.state.borrow();
            (st.doc.path().map(Path::to_path_buf), st.doc.format(), st.doc.disk_stamp(), st.doc.name().to_owned())
        };
        let Some(path) = path else {
            self.save_as(modal);
            return;
        };
        if let Some(recorded) = recorded
            && let DiskChange::Modified(now) = document::check_disk(&path, recorded)
        {
            // An undisplayable prompt saves anyway: refusing would leave the document
            // with no way to be saved to its own file.
            let overwrite = dialogs::confirm_overwrite(self.hwnd(), &name).unwrap_or_else(|e| {
                log::error("confirm_overwrite", &e);
                true
            });
            if !overwrite {
                self.state.borrow_mut().doc.decline_overwrite(now);
                return; // Still dirty, so a discard gate reads this as "not safe".
            }
        }
        self.write_to("Save", &path, format);
    }

    fn save_as(&self, _modal: &ModalScope) {
        let (name, format) = {
            let st = self.state.borrow();
            (st.doc.name().to_owned(), st.doc.format())
        };
        let path = match dialogs::save_file(self.hwnd(), &name) {
            Ok(Some(p)) => p,
            Ok(None) => return,
            Err(e) => {
                self.report_error(
                    "SaveAs picker",
                    &format!("保存先を選択できませんでした。 ({})", e.message()),
                    Some(&e),
                );
                return;
            }
        };
        self.write_to("SaveAs", &path, format);
    }

    /// The part of `save` and `save_as` after the destination is settled: write the
    /// editor's text to `path` in `format`, and on success make the document that file.
    /// On failure nothing about the document changes: the dirty flag stays (a failed save
    /// can never pass for a successful one), and a save as does not claim a path it never
    /// wrote.
    fn write_to(&self, context: &str, path: &Path, format: DocumentFormat) {
        let Some((text, replaced)) = self.text_to_save(context, path) else { return };
        let stamp = match document::save_atomic(path, &text, &format) {
            Ok(stamp) => stamp,
            Err(e) => {
                self.report_error(context, &format!("保存できませんでした: {} ({e})", path.display()), Some(&e));
                return;
            }
        };
        self.record_saved(path, format, stamp);
        self.warn_if_replaced(replaced);
        self.update_title();
        self.record_recent_folder(path);
    }

    /// The editor's whole text as it is to be written to `path` (and whether U+FFFD had to
    /// stand in for a lone surrogate), or `None` — reported, nothing written, the dirty
    /// flag kept — when the editor did not hand all of it over: an empty or cut-short text
    /// would be written over the file.
    fn text_to_save(&self, context: &str, path: &Path) -> Option<(String, bool)> {
        match self.editor().text() {
            Ok(units) => Some(document::text_from_editor(&units)),
            Err(e) => {
                self.report_error(
                    context,
                    &format!("保存できませんでした: {} (エディタから本文を取り出せませんでした。ファイルは変更していません。)", path.display()),
                    Some(&e),
                );
                None
            }
        }
    }

    /// A save that had to substitute U+FFFD succeeded, but the user must not learn of the
    /// substitution only by noticing it in the file later.
    fn warn_if_replaced(&self, replaced: bool) {
        if replaced {
            self.report_error(
                "Save",
                "保存しましたが、ファイルに書けない文字（壊れたサロゲート）が含まれていたため U+FFFD（�）に置き換えました。",
                None,
            );
        }
    }

    /// After a successful write to `path` in `format`: the document is that file (a save
    /// as switches to it; a save names the same one again), clean, and what is on disk
    /// is now ours — the version `save_atomic` stamped as it wrote it (without one, the
    /// user is told: `warn_if_untracked`).
    fn record_saved(&self, path: &Path, format: DocumentFormat, stamp: Option<FileStamp>) {
        self.state.borrow_mut().doc.set_document(Some(path.to_path_buf()), format, stamp);
        self.mark_clean();
        self.warn_if_untracked(Untracked::Saved, path, stamp);
    }

    // ---- external changes: `disk_check` ---------------------------------------------

    fn exit(&self, modal: &ModalScope) {
        if !self.confirm_discard(modal, false) {
            return;
        }
        // Set before the scope ends: what it would deliver must not appear any more.
        self.close_confirmed.set(true);
        unsafe {
            let _ = DestroyWindow(self.hwnd());
        }
    }

    /// Whether the session may end. With unsaved changes, the shutdown screen is given a
    /// reason (so it explains what is holding it up) and the user gets the same
    /// 保存する / 保存しない / キャンセル prompt as closing the window.
    fn on_query_end_session(&self) -> bool {
        if self.close_confirmed.get() || !self.state.borrow().doc.dirty() {
            return true;
        }
        let reason = HSTRING::from("保存されていない変更があります");
        unsafe {
            let _ = ShutdownBlockReasonCreate(self.hwnd(), &reason)
                .inspect_err(|e| log::error("ShutdownBlockReasonCreate", e));
        }
        // Another modal dialog is already up: don't stack a prompt on it. The block
        // reason stays, so the user sees why and can choose there; it goes once the
        // document is clean again (`mark_clean`) or the session is cancelled.
        let Some(modal) = self.modal() else { return false };
        // An undisplayable prompt blocks rather than discards: the shutdown screen still
        // lets the user end the session deliberately.
        let ok = self.confirm_discard(&modal, false);
        if ok {
            // The session is about to end: no prompt or picker for what waited (it stays
            // queued, should the session be cancelled after all).
            modal.release_without_delivering();
            self.release_shutdown_block();
        }
        // Otherwise the session continues: as `modal` ends, what waited for this prompt
        // is handed over.
        ok
    }

    fn release_shutdown_block(&self) {
        unsafe {
            let _ = ShutdownBlockReasonDestroy(self.hwnd());
        }
    }

    fn on_close_request(&self) {
        // A modal dialog of ours is up (its own loop delivered this, e.g. from the taskbar).
        // Closing under it would stack a second prompt; the user can close once it's gone.
        let Some(modal) = self.modal() else { return };
        // The prompt below is itself a modal: while it is up, a second WM_CLOSE or a
        // folder-probe result must wait like they do for any other modal.
        let close = self.close_confirmed.get() || self.confirm_discard(&modal, true);
        if close {
            // Set before the scope ends, so it delivers nothing to a closing window.
            self.close_confirmed.set(true);
            drop(modal);
            unsafe {
                let _ = DestroyWindow(self.hwnd());
            }
        }
        // Otherwise what waited for the prompt is handed over as `modal` ends.
    }

    // ---- editing -------------------------------------------------------------------

    fn apply_op(&self, op: impl FnOnce(&[u16], usize, usize) -> Edit) {
        let editor = self.editor();
        // Every edit below is computed from the whole text; from part of it, it would
        // replace the wrong range. Without the text, the action does nothing.
        let Ok((text, start, len)) = editor.text_and_selection().inspect_err(|e| log::error("apply_op", e)) else {
            return;
        };
        let edit = op(&text, start, len);
        editor.apply(&edit);
        editor.focus();
    }

    /// Enter in the editor: list continuation. Returns true when it consumed the key.
    fn on_editor_enter(&self) -> bool {
        let editor = self.editor();
        // Without the text, Enter is left to the editor: a plain line break.
        let Ok((text, start, len)) = editor.text_and_selection().inspect_err(|e| log::error("on_editor_enter", e))
        else {
            return false;
        };
        match md_ops::on_enter(&text, start, len) {
            Some(edit) => {
                editor.apply(&edit);
                editor.scroll_caret();
                true
            }
            None => false,
        }
    }

    /// Tab / Shift+Tab in the editor: list indentation. Returns true when it consumed the
    /// key; outside a list the key keeps inserting a tab.
    fn on_editor_tab(&self, outdent: bool) -> bool {
        let editor = self.editor();
        // Without the text, the key is left to the editor (a tab), as outside a list.
        let Ok((text, start, len)) = editor.text_and_selection().inspect_err(|e| log::error("on_editor_tab", e)) else {
            return false;
        };
        let Some(edit) = md_ops::indent_lines(&text, start, len, outdent) else {
            return false;
        };
        // Shift+Tab on an unindented item changes nothing: no empty undo step for it.
        if edit.text[..] != text[edit.start..edit.end] {
            editor.apply(&edit);
        }
        editor.scroll_caret();
        true
    }

    /// 見出しへ移動: the document's headings as a popup menu at the editor's top-left.
    fn show_outline(&self, _modal: &ModalScope) {
        let editor = self.editor();
        let Ok(text) = editor.text().inspect_err(|e| log::error("show_outline", e)) else { return };
        let headings = md_ops::headings(&text);
        let entries = md_ops::outline_entries(&headings, md_ops::OUTLINE_MENU_MAX);
        let items = outline_items(&entries);
        let Some(menu) = self.popup_menu(items.iter().map(|(flags, id, label)| (*flags, *id, label.as_str()))) else {
            return;
        };
        let cmd = unsafe {
            let mut origin = POINT::default();
            let _ = windows::Win32::Graphics::Gdi::ClientToScreen(editor.hwnd(), &mut origin);
            let cmd = TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
                origin.x,
                origin.y,
                None,
                self.hwnd(),
                None,
            );
            let _ = DestroyMenu(menu);
            cmd.0 as usize
        };
        if let Some(h) = cmd.checked_sub(1).and_then(|i| headings.get(i)) {
            self.select_and_reveal(h.line_start, 0);
        }
        editor.focus();
    }

    /// 行へ移動: asks for a line number and puts the caret at that line's start.
    fn goto_line(&self, _modal: &ModalScope) {
        let editor = self.editor();
        let Ok((text, start, _)) = editor.text_and_selection().inspect_err(|e| log::error("goto_line", e)) else {
            return;
        };
        let current = md_ops::line_index_at(&text, start) + 1;
        let palette = self.palette.get();
        match goto_dialog::show(self.hwnd(), current, line_endings::count_lines(&text), palette) {
            Ok(Some(line)) => self.select_and_reveal(goto_target(&text, line), 0),
            Ok(None) => {}
            Err(e) => self.report_error(
                "GotoLine",
                &format!("行へ移動のダイアログを開けませんでした。 ({})", e.message()),
                Some(&e),
            ),
        }
        editor.focus();
    }

    /// A popup menu of (flags, id, label). A menu that cannot be created is reported —
    /// the click would otherwise do nothing — and an item that cannot be added is recorded.
    fn popup_menu<'a>(&self, items: impl IntoIterator<Item = (MENU_ITEM_FLAGS, usize, &'a str)>) -> Option<HMENU> {
        let menu = match unsafe { CreatePopupMenu() } {
            Ok(m) => m,
            Err(e) => {
                self.report_error("CreatePopupMenu", "メニューを表示できませんでした。", Some(&e));
                return None;
            }
        };
        for (flags, id, label) in items {
            let t = HSTRING::from(label);
            log::if_err("AppendMenuW", unsafe { AppendMenuW(menu, flags, id, &t) });
        }
        Some(menu)
    }

    /// The toolbar button's menu, and the command chosen from it, run here: inside the
    /// scope (this method holds `&ModalScope`, so the scope cannot end before the command
    /// has run), before what waited on the menu is delivered — a probe result delivered
    /// first could open another file, and 見出し1 would then land on that file. Every
    /// item is a command without modal UI (one that had it would be refused, with a beep).
    fn run_dropdown(&self, _modal: &ModalScope, button_id: u16) {
        let choice = || -> Option<u16> {
            let ui = self.ui.get();
            let index = TOOL_BUTTONS.iter().position(|b| b.id == button_id)?;
            let button = ui.buttons[index];
            let items: &[(u16, &str)] = if button_id == ID_HEADING {
                &[(ID_H1, "見出し1\t# 見出し"), (ID_H2, "見出し2\t## 見出し"), (ID_H3, "見出し3\t### 見出し")]
            } else {
                &[
                    (ID_QUOTE, "引用\t> 引用文"),
                    (ID_RULE, "水平線\t---"),
                    (ID_IMAGE, "画像\t![代替テキスト](URL)"),
                    (ID_TABLE, "テーブル"),
                    (ID_STRIKE, "取り消し線\t~~取り消し線~~"),
                    (ID_CODE_BLOCK, "コードブロック\t```"),
                    (ID_TASK, "タスクリスト\t- [ ] タスク"),
                ]
            };
            let menu = self.popup_menu(items.iter().map(|(id, text)| (MF_STRING, *id as usize, *text)))?;
            let cmd = unsafe {
                let mut rc = RECT::default();
                let _ = GetWindowRect(button, &mut rc);
                let cmd = TrackPopupMenu(
                    menu,
                    TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
                    rc.left,
                    rc.bottom,
                    None,
                    ui.hwnd,
                    None,
                );
                let _ = DestroyMenu(menu);
                cmd.0
            };
            // TrackPopupMenu answers 0 for "none chosen"; the ids are this menu's own u16s.
            u16::try_from(cmd).ok().filter(|&c| c != 0)
        };
        match choice() {
            Some(cmd) => self.command(cmd),
            None => self.editor().focus(),
        }
    }

    // ---- help ------------------------------------------------------------------------

    fn show_shortcuts(&self, _modal: &ModalScope) {
        if let Err(e) = dialogs::show_shortcuts(self.hwnd(), &shortcut_help_text()) {
            self.report_error("Shortcuts", "ショートカット一覧を表示できませんでした。", Some(&e));
        }
        self.editor().focus();
    }

    fn show_about(&self, _modal: &ModalScope) {
        let text = dialogs::about_text(
            env!("CARGO_PKG_VERSION"),
            env!("MYMDEDIT_COPYRIGHT"),
            preview::runtime_version().as_deref(),
        );
        match dialogs::show_about(self.hwnd(), &text) {
            Ok(None) => {}
            // Its link failed: told the same way as the menu's 「GitHub のページを開く」.
            Ok(Some(e)) => self.report_open_failure(ProjectPage::Repository, &e),
            Err(e) => self.report_error("About", "バージョン情報を表示できませんでした。", Some(&e)),
        }
        self.editor().focus();
    }

    /// Modal too: ShellExecuteEx can pump messages (DDE) while it starts the browser.
    fn open_project_page(&self, _modal: &ModalScope, page: ProjectPage) {
        if let Err(e) = dialogs::open_project_page(self.hwnd(), page) {
            self.report_open_failure(page, &e);
        }
    }

    fn report_open_failure(&self, page: ProjectPage, e: &windows::core::Error) {
        self.report_error("OpenUrl", &format!("ブラウザでページを開けませんでした: {}", page.url()), Some(e));
    }

    // ---- find / replace: `find` ------------------------------------------------------

    fn select_and_reveal(&self, start: usize, len: usize) {
        let editor = self.editor();
        editor.set_selection(start, len);
        editor.scroll_caret();
    }

    // ---- dispatch --------------------------------------------------------------------

    /// Commands that show no modal UI run here; the others go to `modal_command`. Which
    /// is which is not a list: a method that shows modal UI takes `&ModalScope`, and none
    /// can be had in this function.
    fn command(&self, id: u16) {
        let editor = self.editor();
        match id {
            ID_UNDO => editor.undo(),
            ID_REDO => editor.redo(),
            ID_CUT => editor.cut(),
            ID_COPY => editor.copy(),
            ID_PASTE => editor.paste(),
            ID_SELECT_ALL => editor.select_all(),
            ID_FIND => self.show_find(false),
            ID_REPLACE => self.show_find(true),
            ID_ZOOM_IN => self.zoom_by(ZOOM_STEP),
            ID_ZOOM_OUT => self.zoom_by(-ZOOM_STEP),
            ID_ZOOM_RESET => self.set_zoom(100),
            ID_ERROR_CLOSE => self.dismiss_error(),
            ID_BOLD => self.apply_op(|t, s, l| md_ops::wrap_selection(t, s, l, "**", "**", "太字")),
            ID_ITALIC => self.apply_op(|t, s, l| md_ops::wrap_selection(t, s, l, "*", "*", "斜体")),
            ID_H1 | ID_H2 | ID_H3 => {
                let level = (id - ID_H1 + 1) as usize;
                self.apply_op(|t, s, _| md_ops::set_heading(t, s, level));
            }
            ID_BULLET => self.apply_op(|t, s, l| md_ops::prefix_lines(t, s, l, false, |_| "- ".into())),
            ID_NUMBERED => self.apply_op(|t, s, l| md_ops::prefix_lines(t, s, l, false, |i| format!("{}. ", i + 1))),
            ID_LINK => self.apply_op(|t, s, l| md_ops::insert_link(t, s, l, "[", "リンクテキスト", "url")),
            ID_CODE => self.apply_op(md_ops::inline_code),
            ID_QUOTE => self.apply_op(|t, s, l| md_ops::prefix_lines(t, s, l, false, |_| "> ".into())),
            ID_RULE => self.apply_op(|t, s, l| md_ops::insert_block(t, s, l, "---", true)),
            ID_IMAGE => self.apply_op(|t, s, l| md_ops::insert_link(t, s, l, "![", "代替テキスト", "url")),
            ID_TABLE => self.apply_op(|t, s, l| {
                md_ops::insert_block(t, s, l, "| 見出し1 | 見出し2 |\r| --- | --- |\r| セル1 | セル2 |", true)
            }),
            ID_STRIKE => self.apply_op(|t, s, l| md_ops::wrap_selection(t, s, l, "~~", "~~", "取り消し線")),
            ID_CODE_BLOCK => self.apply_op(md_ops::code_block),
            ID_TASK => self.apply_op(md_ops::toggle_task),
            ID_HEADING | ID_MORE => return self.dropdown_command(id),
            _ => return self.modal_command(id),
        }
        if matches!(id, ID_UNDO | ID_REDO | ID_CUT | ID_COPY | ID_PASTE | ID_SELECT_ALL | ID_ERROR_CLOSE) {
            editor.focus();
        }
    }

    /// Commands that show modal UI. They must not nest (e.g. a shortcut forwarded from the
    /// WebView while a dialog is already up): one refused beeps. When the scope ends, what
    /// arrived meanwhile (a folder-probe result, a disk check) is delivered.
    fn modal_command(&self, id: u16) {
        let index = id.wrapping_sub(ID_RECENT_BASE) as usize;
        let action: fn(&App, &ModalScope, usize) = match id {
            ID_NEW => |app, modal, _| app.new_document(modal),
            ID_OPEN => |app, modal, _| app.open(modal),
            ID_SAVE => |app, modal, _| app.save(modal),
            ID_SAVE_AS => |app, modal, _| app.save_as(modal),
            ID_EXIT => |app, modal, _| app.exit(modal),
            ID_SETTINGS => |app, modal, _| app.open_settings(modal),
            ID_GOTO_LINE => |app, modal, _| app.goto_line(modal),
            ID_OUTLINE => |app, modal, _| app.show_outline(modal),
            ID_SHORTCUTS => |app, modal, _| app.show_shortcuts(modal),
            ID_ABOUT => |app, modal, _| app.show_about(modal),
            ID_HELP_GITHUB => |app, modal, _| app.open_project_page(modal, ProjectPage::Repository),
            ID_HELP_RELEASES => |app, modal, _| app.open_project_page(modal, ProjectPage::LatestRelease),
            id if (ID_RECENT_BASE..ID_RECENT_END).contains(&id) => {
                |app, modal, index| app.open_from_recent(modal, index)
            }
            _ => return, // Not a command (nothing to refuse, so no beep).
        };
        let Some(modal) = self.modal_or_beep() else { return };
        action(self, &modal, index);
    }

    /// A toolbar button's menu (a popup menu is a modal loop too). The chosen command runs
    /// inside the menu's scope, before what waited on it is delivered.
    fn dropdown_command(&self, id: u16) {
        let Some(modal) = self.modal_or_beep() else { return };
        self.run_dropdown(&modal, id);
    }

    /// The system's UI fonts changed (設定 → アクセシビリティ → テキストのサイズ, or the
    /// message/menu font). The toolbar, banner, footer and menu bar draw with fonts made
    /// from them, which otherwise stay as they were until the app restarts.
    fn on_system_fonts_changed(&self) {
        self.create_fonts();
        self.layout();
        self.repaint_chrome();
    }

    fn on_dpi_changed(&self, dpi: u32, suggested: &RECT) {
        self.update_ui(|ui| ui.dpi = dpi);
        let ui = self.ui.get();
        self.create_fonts();
        send(ui.tooltip, TTM_SETMAXTIPWIDTH, 0, tooltip_width(dpi));
        unsafe {
            let _ = SetWindowPos(
                ui.hwnd,
                None,
                suggested.left,
                suggested.top,
                win::width(suggested),
                win::height(suggested),
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        self.layout();
    }
}

// ---- window procedures ------------------------------------------------------------

unsafe extern "system" fn main_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(app) = try_app() else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    if app.ui.get().hwnd != hwnd {
        // Messages during CreateWindowEx, before the handles are recorded.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    // Nothing here may borrow `state`: this runs for every message, including one that
    // arrives while `state` is mutably borrowed further up the stack.
    if let Some(r) =
        theme::handle_menu_bar_message(hwnd, msg, wparam, lparam, &app.palette.get(), app.ui.get().fonts.menu)
    {
        return r;
    }
    if app.find.is_message(msg) {
        // Only our own FINDREPLACEW (`FindState::is_ours`).
        if app.find.is_ours(lparam) {
            app.on_find_message();
        }
        return LRESULT(0);
    }

    match msg {
        WM_COMMAND => {
            let id = loword(wparam.0);
            let code = hiword(wparam.0) as u32;
            if lparam.0 == app.ui.get().editor.0 as isize {
                if code == windows::Win32::UI::WindowsAndMessaging::EN_CHANGE {
                    app.on_text_changed();
                }
                return LRESULT(0);
            }
            // 0: menu / button click, 1: accelerator, 5: BN_DOUBLECLICKED (an owner-drawn
            // button reports a fast second click this way).
            if matches!(code, 0 | 1 | 5) {
                app.command(id);
            }
            LRESULT(0)
        }
        WM_DRAWITEM => match unsafe { win::lparam_ref::<DRAWITEMSTRUCT>(lparam) } {
            Some(dis) => {
                app.draw_button(dis);
                LRESULT(1)
            }
            None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        },
        WM_PAINT => {
            app.paint();
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_SIZE => {
            app.set_scroll_timer(wparam.0 as u32 != SIZE_MINIMIZED);
            app.layout();
            LRESULT(0)
        }
        WM_MOVE | WM_MOVING => {
            preview::notify_moved(&app);
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_GETMINMAXINFO => match unsafe { win::lparam_mut::<MINMAXINFO>(lparam) } {
            Some(info) => {
                let dpi = app.ui.get().dpi.max(96);
                info.ptMinTrackSize = POINT { x: scale(640, dpi), y: scale(400, dpi) };
                LRESULT(0)
            }
            None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        },
        WM_SETFOCUS => {
            app.editor().focus();
            LRESULT(0)
        }
        WM_ACTIVATE => {
            // Coming back from another program is when its changes to the file show up.
            if loword(wparam.0) as u32 != WA_INACTIVE {
                app.queue_disk_check();
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_APP_DISK_CHECKED => {
            app.on_disk_checked();
            LRESULT(0)
        }
        WM_APP_CHECK_DISK => {
            app.on_check_disk();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_SCROLL_SYNC => {
            app.poll_scroll();
            LRESULT(0)
        }
        WM_APP_PREVIEW_FAILED => {
            // lparam: the preview generation the notice is about (`preview::on_process_failed_event`).
            preview::on_process_failed(&app, wparam.0 == 1, lparam.0 as u32);
            LRESULT(0)
        }
        WM_APP_PREVIEW_CLOSE => {
            preview::close(&app);
            LRESULT(0)
        }
        WM_APP_RENDER => {
            app.render_pending.set(false);
            app.rerender();
            LRESULT(0)
        }
        WM_DROPFILES => {
            let hdrop = HDROP(wparam.0 as *mut _);
            let path = win::dropped_file(hdrop);
            // Ours to free (the editor's EN_DROPFILES handle is not).
            unsafe { DragFinish(hdrop) };
            app.on_file_dropped(path);
            LRESULT(0)
        }
        WM_NOTIFY => {
            let header = unsafe { win::lparam_ref::<NMHDR>(lparam) };
            if header.is_some_and(|h| h.hwndFrom == app.ui.get().editor && h.code == EN_DROPFILES)
                && let Some(info) = unsafe { win::lparam_ref::<ENDROPFILES>(lparam) }
            {
                // The editor's handle, freed by the editor: no DragFinish here.
                app.on_file_dropped(win::dropped_file(HDROP(info.hDrop.0)));
                // 0: the editor does nothing with the files itself (no text inserted).
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_APP_OPEN_DROPPED => {
            app.open_dropped();
            LRESULT(0)
        }
        WM_APP_FOLDER_PROBED => {
            if app.collect_probe_result() {
                app.deliver_deferred();
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            // Follow the OS light/dark switch when the theme is システムの既定.
            let area = unsafe { win::lparam_string(lparam) };
            if area == "ImmersiveColorSet" && app.current_settings().theme == Theme::System {
                app.reapply_display();
            }
            // wparam: the SystemParametersInfo action that changed. The message and menu
            // fonts live in the non-client metrics.
            if wparam.0 == SPI_SETNONCLIENTMETRICS.0 as usize {
                app.on_system_fonts_changed();
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_DPICHANGED => match unsafe { win::lparam_ref::<RECT>(lparam) } {
            Some(rect) => {
                app.on_dpi_changed(hiword(wparam.0) as u32, rect);
                LRESULT(0)
            }
            None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        },
        WM_CLOSE => {
            app.on_close_request();
            LRESULT(0)
        }
        // Sign-out, shutdown and Restart Manager (installers, Windows Update) end the app
        // through these, never through WM_CLOSE — so the discard prompt must live here too.
        WM_QUERYENDSESSION => LRESULT(app.on_query_end_session() as isize),
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                // The session really is ending; the process is terminated after this.
                app.close_confirmed.set(true);
            } else {
                app.release_shutdown_block();
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_SCROLL_SYNC);
            }
            preview::close(&app);
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

const MK_CONTROL_BIT: usize = 0x0008;
const WHEEL_DELTA: i32 = 120;

/// Zoom steps for a wheel `delta` on top of the `accum`ulated remainder, and the new
/// remainder. High-resolution touchpads send many deltas well under 120; each used to
/// move the zoom a full 10%. A direction change discards the old remainder.
fn wheel_steps(accum: i32, delta: i32) -> (i32, i32) {
    let accum = if accum.signum() * delta.signum() < 0 { 0 } else { accum };
    let total = accum + delta;
    (total / WHEEL_DELTA, total % WHEEL_DELTA)
}
const WM_MOUSELEAVE: u32 = 0x02A3;

type SubclassProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM, usize, usize) -> LRESULT;

fn install_subclass(hwnd: HWND, proc: SubclassProc, what: &str) {
    // FALSE is all it reports: no last error is documented, so none is quoted.
    if !unsafe { SetWindowSubclass(hwnd, Some(proc), 1, 0) }.as_bool() {
        log::error("SetWindowSubclass", format!("{what}: could not be installed"));
    }
}

/// The tooltips' wrap width, which tracks the window's DPI like everything else drawn.
fn tooltip_width(dpi: u32) -> isize {
    scale(400, dpi) as isize
}

/// SetWindowSubclass's contract: the subclass goes before its window does. WM_NCDESTROY
/// is the last message the window gets; DefSubclassProc still forwards it afterwards.
fn remove_subclass(hwnd: HWND, proc: SubclassProc, id: usize) {
    if !unsafe { RemoveWindowSubclass(hwnd, Some(proc), id) }.as_bool() {
        log::error("RemoveWindowSubclass", "subclass was not installed");
    }
}

unsafe extern "system" fn editor_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _data: usize,
) -> LRESULT {
    if msg == WM_NCDESTROY {
        remove_subclass(hwnd, editor_proc, id);
    }
    if let Some(app) = try_app() {
        match msg {
            // Ctrl+wheel drives the app-wide zoom (editor + preview together) instead of
            // RichEdit's own editor-only zoom.
            WM_MOUSEWHEEL if wparam.0 & MK_CONTROL_BIT != 0 => {
                let delta = hiword(wparam.0) as i16 as i32;
                let (steps, rest) = wheel_steps(app.wheel_accum.get(), delta);
                app.wheel_accum.set(rest);
                if steps != 0 {
                    app.zoom_by(steps * ZOOM_STEP);
                }
                return LRESULT(0);
            }
            // RichEdit inserts the line break on the key-down itself, so list continuation
            // has to act there. While an IME is composing, its confirming Enter arrives
            // as VK_PROCESSKEY, never VK_RETURN, so it is left alone.
            WM_KEYDOWN => {
                // The flag only ever covers the character of the key-down that set it.
                app.swallow_char.set(0);
                // Modified Enter / Tab are not plain line breaks or tabs; leave them to
                // RichEdit. (Ctrl+Enter never gets here: it is the タスク accelerator.)
                let modified = unsafe { GetKeyState(VK_CONTROL.0 as i32) < 0 || GetKeyState(VK_MENU.0 as i32) < 0 };
                let consumed = match wparam.0 {
                    _ if modified => None,
                    k if k == VK_RETURN.0 as usize => app.on_editor_enter().then_some(0x0D),
                    k if k == VK_TAB.0 as usize => {
                        let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) < 0 };
                        app.on_editor_tab(shift).then_some(0x09)
                    }
                    _ => None,
                };
                if let Some(ch) = consumed {
                    // TranslateMessage has already queued the matching character.
                    app.swallow_char.set(ch);
                    return LRESULT(0);
                }
            }
            WM_CHAR if wparam.0 != 0 && wparam.0 == app.swallow_char.get() as usize => {
                app.swallow_char.set(0);
                return LRESULT(0);
            }
            _ => {}
        }
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

unsafe extern "system" fn button_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _data: usize,
) -> LRESULT {
    if msg == WM_NCDESTROY {
        remove_subclass(hwnd, button_proc, id);
    }
    if let Some(app) = try_app() {
        match msg {
            WM_MOUSEMOVE if app.hovered.get() != hwnd => {
                let previous = app.hovered.replace(hwnd);
                unsafe {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut tme);
                    if !previous.is_invalid() {
                        let _ = InvalidateRect(Some(previous), None, false);
                    }
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            WM_MOUSELEAVE if app.hovered.get() == hwnd => {
                app.hovered.set(HWND::default());
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            _ => {}
        }
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::{Busy, ModalScope, push_banner_message};
    use std::cell::Cell;

    /// `app.rs` and the files of its child modules (`src/app/`): the source checks below
    /// count across all of them, so moving code into a child module cannot hide it.
    fn all_sources() -> String {
        std::iter::once(include_str!("app.rs")).chain(CHILD_SOURCES.iter().map(|&(_, source)| source)).collect()
    }

    /// Every `.rs` file under `src/app/` (path relative to it, `/`-separated) and its text.
    /// `every_child_module_file_is_in_the_source_checks` fails when a file is missing here.
    const CHILD_SOURCES: &[(&str, &str)] = &[
        ("find.rs", include_str!("app/find.rs")),
        ("recent.rs", include_str!("app/recent.rs")),
        ("disk_check.rs", include_str!("app/disk_check.rs")),
    ];

    /// A file added under `src/app/` but not to `CHILD_SOURCES` would go uncounted by the
    /// source checks, and they would pass without a word.
    #[test]
    fn every_child_module_file_is_in_the_source_checks() {
        fn walk(dir: &std::path::Path, prefix: &str, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).expect("read src/app") {
                let entry = entry.expect("read src/app entry");
                let name = entry.file_name().into_string().expect("UTF-8 file name");
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, &format!("{prefix}{name}/"), out);
                } else if name.ends_with(".rs") {
                    out.push(format!("{prefix}{name}"));
                }
            }
        }
        let mut on_disk = Vec::new();
        walk(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join("app"), "", &mut on_disk);
        on_disk.sort();
        let mut listed: Vec<String> = CHILD_SOURCES.iter().map(|&(name, _)| name.to_string()).collect();
        listed.sort();
        assert_eq!(on_disk, listed, "add every file under src/app/ to CHILD_SOURCES");
    }

    /// B2-4: the scope's follow-up runs exactly once, after the guard is free again (it
    /// takes the guard itself), however the scope ends; a refused scope runs nothing.
    #[test]
    fn modal_scope_frees_the_guard_then_delivers_once() {
        let flag = Cell::new(false);
        let runs = Cell::new(0);
        let then = || {
            assert!(!flag.get(), "the guard is free when the follow-up runs");
            runs.set(runs.get() + 1);
        };
        let scope = ModalScope::try_take(&flag, then).expect("free");
        assert!(ModalScope::try_take(&flag, || runs.set(100)).is_none(), "a second modal is refused");
        assert!(flag.get(), "refusing leaves the first scope's guard in place");
        assert_eq!(runs.get(), 0, "neither has delivered yet");
        drop(scope);
        assert_eq!((flag.get(), runs.get()), (false, 1));

        // An early return (here, `?`) ends the scope the same way.
        let early = || -> Option<()> {
            let _scope = ModalScope::try_take(&flag, || runs.set(runs.get() + 1))?;
            None?
        };
        assert_eq!(early(), None);
        assert_eq!((flag.get(), runs.get()), (false, 2));

        // Ended without delivering: the guard is freed, the follow-up never runs.
        ModalScope::try_take(&flag, || runs.set(100)).expect("free").release_without_delivering();
        assert_eq!((flag.get(), runs.get()), (false, 2));
    }

    /// A scope left by a panic frees the guard but delivers nothing: no prompt while
    /// unwinding, and no second panic (an abort) from inside the follow-up.
    #[test]
    fn modal_scope_delivers_nothing_while_unwinding() {
        let flag = Cell::new(false);
        let runs = Cell::new(0);
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _scope = ModalScope::try_take(&flag, || runs.set(runs.get() + 1)).expect("free");
            panic!("inside the modal");
        }));
        assert!(unwound.is_err());
        assert_eq!((flag.get(), runs.get()), (false, 0));
    }

    /// The toolbar menu's choice runs inside its scope, before what waited on the menu
    /// is delivered (a delivered probe result can open another file under the choice).
    /// Enforced by `run_dropdown` holding `&ModalScope` while it runs the command; this
    /// only checks, as a second line, that the command is still run there.
    #[test]
    fn a_dropdown_choice_runs_before_the_scope_delivers() {
        let source = include_str!("app.rs");
        let start = source.find(concat!("fn run_", "dropdown(&self, _modal: &ModalScope")).expect("run_dropdown");
        let body = &source[start..];
        let body = &body[..body[3..].find("\n    fn ").map_or(body.len(), |e| e + 3)];
        assert!(body.contains("self.command(cmd)"), "{body}");
    }

    /// B2-4: what waited for a modal is delivered by `ModalScope`'s drop, not by a
    /// `deliver_deferred()` written after each modal by hand (and forgotten in the next).
    #[test]
    fn deferred_work_is_delivered_by_the_scope_only() {
        let source = &all_sources();
        let by_hand = source.matches(concat!("drop(", "busy)")).count();
        assert_eq!(by_hand, 0, "end the modal by dropping its ModalScope");
        let calls = source.matches(concat!(".deliver_", "deferred()")).count();
        // `App::modal`'s follow-up and the folder-probe doorbell (no modal of its own).
        assert_eq!(calls, 2, "a new deliver_deferred() call: should it be a ModalScope instead?");
    }

    /// A file whose stamp could not be taken is named, with what did succeed, whichever
    /// way it came in: the external-change check is off for it either way.
    #[test]
    fn an_untracked_file_is_reported_on_read_and_on_save() {
        use super::{Untracked, untracked_message};
        let path = std::path::Path::new(r"C:\d\a.md");
        let tail = r"の更新日時とサイズを記録できませんでした: C:\d\a.md  次に開くか保存するまで、別のアプリによる変更を検知できません。";
        assert_eq!(untracked_message(Untracked::Saved, path), format!("保存しましたが、保存したファイル{tail}"));
        assert_eq!(untracked_message(Untracked::Read, path), format!("読み込みましたが、読み込んだファイル{tail}"));
    }

    /// A heading reaches the 見出しへ移動 menu escaped exactly once: `Q&A` shows as `Q&A`
    /// (menu text `Q&&A`), not as `QA` (never escaped) or `Q&&A` (escaped twice).
    #[test]
    fn outline_labels_are_escaped_once() {
        let text: Vec<u16> = "# Q&A\r## a\tb".encode_utf16().collect();
        let headings = crate::md_ops::headings(&text);
        let entries = crate::md_ops::outline_entries(&headings, crate::md_ops::OUTLINE_MENU_MAX);
        let items = super::outline_items(&entries);
        let labels: Vec<(usize, &str)> = items.iter().map(|(_, id, label)| (*id, label.as_str())).collect();
        // A heading's id is its index + 1 (0 is TrackPopupMenu's "none chosen").
        assert_eq!(labels, [(1, "Q&&A"), (2, "\u{3000}a b")]);
    }

    #[test]
    fn banner_keeps_recent_messages() {
        let mut m = Vec::new();
        push_banner_message(&mut m, "a");
        push_banner_message(&mut m, "a");
        push_banner_message(&mut m, "b");
        push_banner_message(&mut m, "c");
        push_banner_message(&mut m, "d");
        assert_eq!(m, vec!["b", "c", "d"]);
    }

    #[test]
    fn every_shortcut_is_in_the_help_list() {
        use super::ShortcutRow;
        for &(_, _, _, cmd) in super::ACCELERATORS {
            assert!(
                super::SHORTCUT_HELP.iter().any(|row| matches!(row, ShortcutRow::Command(id, _) if *id == cmd)),
                "command {cmd} has no help row"
            );
        }
        let text = super::shortcut_help_text();
        assert!(text.starts_with("新規: Ctrl+N\n開く: Ctrl+O"));
        assert!(text.contains("名前を付けて保存: Ctrl+Shift+S\n"));
        assert!(text.contains("タスクの切り替え: Ctrl+Enter\n"));
        assert!(text.contains("ズームイン: Ctrl++\nズームアウト: Ctrl+-\nズームを100%に戻す: Ctrl+0\n"));
        assert_eq!(text.lines().count(), super::SHORTCUT_HELP.len());
    }

    /// B2-7: every accelerator's key has a name, and a key with none is not guessed at.
    #[test]
    fn every_accelerator_key_has_a_name() {
        use super::key_text;
        for &(vk, ctrl, shift, cmd) in super::ACCELERATORS {
            let text = key_text(vk, ctrl, shift).unwrap_or_else(|| panic!("vk {vk:#x} (command {cmd}) has no name"));
            let key = text.rsplit('+').next().filter(|k| !k.is_empty()).unwrap_or("+");
            assert!(
                matches!(key, "Enter" | "+" | "-") || key.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()),
                "vk {vk:#x} named {text:?}"
            );
        }
        use windows::Win32::UI::Input::KeyboardAndMouse::{VK_F3, VK_OEM_COMMA};
        // F3 is 0x72, which `as u8` used to turn into "r"; VK_OEM_COMMA into "¼".
        assert_eq!(key_text(VK_F3.0, true, false), None);
        assert_eq!(key_text(VK_OEM_COMMA.0, true, false), None);
        assert_eq!(key_text(b'S' as u16, true, true).as_deref(), Some("Ctrl+Shift+S"));
    }

    /// B2-9: an encoding error names the file too, not only what went wrong with it.
    #[test]
    fn a_file_error_names_the_file() {
        use crate::document::ReadError;
        let message = r"ファイルを開けませんでした: C:\d\sjis.md";
        for e in [
            ReadError::ContainsNul,
            ReadError::EditorReplaces { ch: '\u{2028}', line: 3 },
            ReadError::Io(std::io::Error::from(std::io::ErrorKind::NotFound)),
        ] {
            let banner = super::file_error_message(message, &e);
            assert!(banner.starts_with(message), "{banner}");
            assert!(banner.contains(&e.to_string()), "{banner}");
        }
    }

    /// B2-6: the dialog promises 1 or more, but that promise lives in another module; a 0
    /// must not panic (debug) or wrap to usize::MAX (release) inside the window procedure.
    #[test]
    fn goto_line_zero_is_the_first_line() {
        let text: Vec<u16> = "a\rb\rc".encode_utf16().collect();
        assert_eq!(super::goto_target(&text, 0), 0);
        assert_eq!(super::goto_target(&text, 1), 0);
        assert_eq!(super::goto_target(&text, 3), 4);
    }

    #[test]
    fn wheel_steps_accumulate_small_deltas() {
        assert_eq!(super::wheel_steps(0, 40), (0, 40));
        assert_eq!(super::wheel_steps(80, 40), (1, 0));
        assert_eq!(super::wheel_steps(0, 240), (2, 0));
        assert_eq!(super::wheel_steps(40, -60), (0, -60)); // direction change drops the remainder
        assert_eq!(super::wheel_steps(-90, -40), (-1, -10));
    }

    #[test]
    fn busy_is_held_once_and_released_however_the_holder_leaves() {
        let flag = Cell::new(false);
        let held = Busy::try_take(&flag).expect("free");
        assert!(Busy::try_take(&flag).is_none(), "a second modal is refused");
        assert!(flag.get(), "refusing must not release the first holder's guard");
        drop(held);
        assert!(!flag.get());
        // An early return (here, `?`) releases it too.
        let early = || -> Option<()> {
            let _busy = Busy::try_take(&flag)?;
            None?
        };
        assert_eq!(early(), None);
        assert!(!flag.get());
    }
}
