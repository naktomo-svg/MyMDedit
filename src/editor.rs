//! The Markdown editor: a RichEdit control in plain-text mode.
//!
//! RichEdit rather than the classic EDIT control for multi-level undo/redo, no 32K
//! limit and native zoom. In plain-text mode it stores every line break as a lone `\r`
//! — the same representation WinUI's `TextBox` used — and selection offsets are UTF-16
//! code units into that text, which is what `md_ops` and `search` operate on.

use std::cell::Cell;

use windows::Win32::Foundation::{COLORREF, ERROR_NO_SCROLLBARS, HWND, RECT};
use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::UI::Controls::RichEdit::{
    CFM_COLOR, CFM_FACE, CFM_SIZE, CHARFORMAT2W, CHARRANGE, EM_EXGETSEL, EM_EXLIMITTEXT, EM_EXSETSEL, EM_GETTEXTEX,
    EM_GETTEXTLENGTHEX, EM_REDO, EM_SETBKGNDCOLOR, EM_SETCHARFORMAT, EM_SETEVENTMASK, EM_SETTEXTEX, EM_SETTEXTMODE,
    EM_SETZOOM, ENM_CHANGE, ENM_DROPFILES, GETTEXTEX, GETTEXTLENGTHEX, GT_DEFAULT, GTL_NUMCHARS, GTL_PRECISE, SCF_ALL,
    SCF_DEFAULT, SETTEXTEX, ST_DEFAULT, TM_MULTILEVELUNDO, TM_PLAINTEXT,
};
use windows::Win32::UI::Controls::{EM_REPLACESEL, EM_SCROLLCARET, EM_SETRECT, EM_SETSEL, EM_UNDO};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, ES_AUTOVSCROLL, ES_MULTILINE, ES_NOHIDESEL, ES_WANTRETURN, GWL_STYLE, GetClientRect,
    GetScrollInfo, GetWindowLongPtrW, HMENU, SB_VERT, SCROLLINFO, SIF_ALL, WINDOW_EX_STYLE, WINDOW_STYLE, WM_COPY,
    WM_CUT, WM_PASTE, WS_CHILD, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use windows::core::{HRESULT, PCSTR, w};

use crate::line_endings::{self, LineEnding};
use crate::md_ops::Edit;
use crate::win::send;

const CP_UTF16: u32 = 1200;

/// Why text could not be handed to or taken from the editor in full. Either way the
/// caller must not go on as if it had been: a save would write an empty or cut-short
/// document over the file, an open would let the next save do the same.
#[derive(Debug, PartialEq, Eq)]
pub enum TextError {
    /// RichEdit answered this message with failure (out of memory, for one).
    Refused(&'static str),
    /// The editor holds (or handed back) `actual` UTF-16 units where `expected` were
    /// handed over (or announced).
    Length { expected: usize, actual: usize },
}

impl std::fmt::Display for TextError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TextError::Refused(message) => write!(f, "{message} failed"),
            TextError::Length { expected, actual } => {
                write!(f, "the editor text is {actual} UTF-16 units long where {expected} were expected")
            }
        }
    }
}

/// `text` as the editor stores it: every line break a lone `\r`. Normalized here rather
/// than left to RichEdit, which drops `\r\r\n` altogether (two lines become one), and so
/// that the length the editor must end up with is known exactly.
pub fn editor_units(text: &str) -> Vec<u16> {
    line_endings::normalize(text, LineEnding::Cr).encode_utf16().collect()
}

/// `EM_GETTEXTLENGTHEX`'s answer as a length; it is negative (`E_INVALIDARG`) on failure.
fn text_length(answer: isize) -> Result<usize, TextError> {
    usize::try_from(answer).map_err(|_| TextError::Refused("EM_GETTEXTLENGTHEX"))
}

/// The editor ended up holding `actual` units where `expected` were handed to it.
fn check_length(expected: usize, actual: usize) -> Result<(), TextError> {
    if expected == actual { Ok(()) } else { Err(TextError::Length { expected, actual }) }
}

/// `buf` after `EM_GETTEXTEX` copied `copied` units into it, `len` having been announced:
/// anything other than all of them is a failure, never a shorter text.
fn received_text(mut buf: Vec<u16>, len: usize, copied: isize) -> Result<Vec<u16>, TextError> {
    let copied = usize::try_from(copied).unwrap_or(0);
    check_length(len, copied)?;
    buf.truncate(len);
    Ok(buf)
}

/// A RichEdit selection as (start, length), kept inside the text. RichEdit can report
/// a position past the last character (its final paragraph mark), and slicing the text
/// with it would panic inside a window procedure — which aborts the process.
pub fn clamp_selection(a: i32, b: i32, len: usize) -> (usize, usize) {
    let a = (a.max(0) as usize).min(len);
    let b = (b.max(0) as usize).min(len);
    (a.min(b), a.abs_diff(b))
}

/// `face` as the UTF-16 for a face-name field of `field_len` units (NUL included), or
/// `None` when it does not fit whole. Never cut short: a name cut short is some other font
/// or none, and cutting can split a surrogate pair. A NUL inside would cut it just the same.
fn face_name(face: &str, field_len: usize) -> Option<Vec<u16>> {
    let units: Vec<u16> = face.encode_utf16().collect();
    (units.len() < field_len && !units.contains(&0)).then_some(units)
}

/// A change the app makes to the editor on its own behalf (loading a file, putting text
/// back, applying the font), in progress: the `flag` it was begun with is set until it
/// drops, then put back as it was (so scopes nest). The owner of the flag reads it when
/// `EN_CHANGE` arrives, and a change made inside the scope is not the user's edit.
///
/// `set_text`, `set_units` and `set_font` — the calls whose `EM_SETTEXTEX` and
/// `EM_SETCHARFORMAT` send `EN_CHANGE` back synchronously — require one, so a new caller
/// cannot leave it out and mark the document modified by a change of the app's own. The
/// app makes it through `App::suppress_dirty`. That the flag is the one `EN_CHANGE` is
/// checked against is not enforced: `begin` takes any `Cell<bool>`.
pub struct OwnChange<'a> {
    flag: &'a Cell<bool>,
    before: bool,
}

impl<'a> OwnChange<'a> {
    pub fn begin(flag: &'a Cell<bool>) -> Self {
        OwnChange { flag, before: flag.replace(true) }
    }
}

impl Drop for OwnChange<'_> {
    fn drop(&mut self) {
        self.flag.set(self.before);
    }
}

#[derive(Clone, Copy)]
pub struct Editor(pub HWND);

impl Editor {
    pub fn create(parent: HWND, id: usize) -> windows::core::Result<Self> {
        unsafe {
            LoadLibraryExW(w!("Msftedit.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
            let style = WS_CHILD
                | WS_VISIBLE
                | WS_VSCROLL
                | WS_TABSTOP
                | WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN | ES_NOHIDESEL) as u32);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("RICHEDIT50W"),
                w!(""),
                style,
                0,
                0,
                0,
                0,
                Some(parent),
                Some(HMENU(id as *mut _)),
                None,
                None,
            )?;
            let editor = Editor(hwnd);
            // Must be set while the control is empty. Everything here assumes plain text
            // (lone `\r` breaks, no formatting runs), so a refusal is recorded.
            if send(hwnd, EM_SETTEXTMODE, (TM_PLAINTEXT.0 | TM_MULTILEVELUNDO.0) as usize, 0) != 0 {
                crate::log::error("EM_SETTEXTMODE", "RichEdit refused plain-text mode");
                debug_assert!(false, "EM_SETTEXTMODE failed on an empty control");
            }
            // The default limit is 32K characters.
            send(hwnd, EM_EXLIMITTEXT, 0, 0x7FFF_FFFE);
            // ENM_DROPFILES: a file dropped on the editor comes to the main window as
            // EN_DROPFILES (and is opened there), never into the text.
            send(hwnd, EM_SETEVENTMASK, 0, (ENM_CHANGE | ENM_DROPFILES) as isize);
            Ok(editor)
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.0
    }

    /// The text's length in UTF-16 units.
    fn len(&self) -> Result<usize, TextError> {
        let gtl = GETTEXTLENGTHEX { flags: GTL_NUMCHARS | GTL_PRECISE, codepage: CP_UTF16 };
        text_length(send(self.0, EM_GETTEXTLENGTHEX, &gtl as *const _ as usize, 0))
    }

    /// The whole text, line breaks as lone `\r` — all of it, or an error: never a shorter
    /// text that a save would write over the file.
    pub fn text(&self) -> Result<Vec<u16>, TextError> {
        let len = self.len()?;
        let mut buf = vec![0u16; len + 1];
        let gt = GETTEXTEX {
            cb: (buf.len() * 2) as u32,
            flags: GT_DEFAULT,
            codepage: CP_UTF16,
            lpDefaultChar: PCSTR::null(),
            lpUsedDefChar: std::ptr::null_mut(),
        };
        let copied = send(self.0, EM_GETTEXTEX, &gt as *const _ as usize, buf.as_mut_ptr() as isize);
        received_text(buf, len, copied)
    }

    /// Replaces the whole text and clears the undo history. `Err` when the editor did not
    /// take all of it; what it then holds is unknown (none, part, or the previous text).
    /// Sends `EN_CHANGE`, inside `own`.
    pub fn set_text(&self, own: &OwnChange, text: &str) -> Result<(), TextError> {
        self.set_units(own, &editor_units(text))
    }

    /// `set_text` for text already in the editor's form (as `text` returns it), to put
    /// back what was there.
    pub fn set_units(&self, _own: &OwnChange, units: &[u16]) -> Result<(), TextError> {
        let mut buf = Vec::with_capacity(units.len() + 1);
        buf.extend_from_slice(units);
        buf.push(0);
        let st = SETTEXTEX { flags: ST_DEFAULT, codepage: CP_UTF16 };
        let set = send(self.0, EM_SETTEXTEX, &st as *const _ as usize, buf.as_ptr() as isize);
        self.set_selection(0, 0);
        if set == 0 {
            return Err(TextError::Refused("EM_SETTEXTEX"));
        }
        // A U+0000 in `units` would end the text there as far as RichEdit is concerned.
        check_length(units.len(), self.len()?)
    }

    /// The whole text and the selection as (start, length) in UTF-16 units, the selection
    /// kept inside the text actually returned. There is deliberately no way to get the
    /// selection alone: callers slice the text with it, and a selection measured against
    /// a separately taken length could overrun the text if the two ever disagreed —
    /// a panic inside a window procedure, which aborts the process.
    pub fn text_and_selection(&self) -> Result<(Vec<u16>, usize, usize), TextError> {
        let text = self.text()?;
        let mut cr = CHARRANGE::default();
        send(self.0, EM_EXGETSEL, 0, &mut cr as *mut _ as isize);
        let (start, len) = clamp_selection(cr.cpMin, cr.cpMax, text.len());
        Ok((text, start, len))
    }

    pub fn set_selection(&self, start: usize, len: usize) {
        let cr = CHARRANGE { cpMin: start as i32, cpMax: (start + len) as i32 };
        send(self.0, EM_EXSETSEL, 0, &cr as *const _ as isize);
    }

    /// Replaces the selection as one undoable step.
    pub fn replace_selection(&self, text: &[u16]) {
        let mut buf = text.to_vec();
        buf.push(0);
        send(self.0, EM_REPLACESEL, 1, buf.as_ptr() as isize);
    }

    pub fn apply(&self, edit: &Edit) {
        self.set_selection(edit.start, edit.end - edit.start);
        self.replace_selection(&edit.text);
        self.set_selection(edit.sel_start, edit.sel_len);
    }

    pub fn scroll_caret(&self) {
        send(self.0, EM_SCROLLCARET, 0, 0);
    }

    /// Called whenever the main window gets the focus and after most toolbar commands, so
    /// a failure is recorded once.
    pub fn focus(&self) {
        if let Err(e) = crate::win::set_focus(self.0) {
            crate::win::error_once("SetFocus", "editor", e);
        }
    }

    pub fn undo(&self) {
        send(self.0, EM_UNDO, 0, 0);
    }

    pub fn redo(&self) {
        send(self.0, EM_REDO, 0, 0);
    }

    pub fn cut(&self) {
        send(self.0, WM_CUT, 0, 0);
    }

    pub fn copy(&self) {
        send(self.0, WM_COPY, 0, 0);
    }

    pub fn paste(&self) {
        send(self.0, WM_PASTE, 0, 0);
    }

    pub fn select_all(&self) {
        send(self.0, EM_SETSEL, 0, -1);
    }

    /// `size_px` is in device-independent pixels at 96 DPI (what the settings store);
    /// RichEdit takes twips and scales them to the monitor itself. Can send `EN_CHANGE`,
    /// inside `_own`.
    pub fn set_font(&self, _own: &OwnChange, face: &str, size_px: f64, color: COLORREF) {
        let mut cf = CHARFORMAT2W::default();
        cf.Base.cbSize = size_of::<CHARFORMAT2W>() as u32;
        cf.Base.dwMask = CFM_FACE | CFM_SIZE | CFM_COLOR;
        cf.Base.yHeight = (size_px * 15.0).round() as i32;
        cf.Base.crTextColor = color;
        match face_name(face, cf.Base.szFaceName.len()) {
            Some(units) => cf.Base.szFaceName[..units.len()].copy_from_slice(&units),
            None => {
                // A cut-down name names some other font or none, and RichEdit would quietly
                // pick a substitute: keep the current face and say why.
                crate::log::error(
                    "set_font",
                    format!("font name \"{face}\" does not fit LF_FACESIZE; keeping the current font"),
                );
                cf.Base.dwMask &= !CFM_FACE;
            }
        }
        for (scope, what) in [(SCF_DEFAULT, "EM_SETCHARFORMAT(SCF_DEFAULT)"), (SCF_ALL, "EM_SETCHARFORMAT(SCF_ALL)")] {
            if send(self.0, EM_SETCHARFORMAT, scope as usize, &cf as *const _ as isize) == 0 {
                crate::log::error(what, "RichEdit refused the editor font");
            }
        }
    }

    pub fn set_background(&self, color: COLORREF) {
        send(self.0, EM_SETBKGNDCOLOR, 0, color.0 as isize);
    }

    pub fn set_zoom(&self, percent: i32) {
        if percent == 100 {
            send(self.0, EM_SETZOOM, 0, 0);
        } else {
            send(self.0, EM_SETZOOM, percent as usize, 100);
        }
    }

    /// Inset the text from the control's edges by `padding` device pixels.
    ///
    /// Called on every layout (each step of a resize), so a failure is recorded once
    /// (`win::error_once`), not on every layout.
    pub fn set_padding(&self, padding: i32) {
        let mut rc = RECT::default();
        if let Err(e) = unsafe { GetClientRect(self.0, &mut rc) } {
            // An all-zero rectangle would shrink the text area to a single pixel; the
            // previous one is the better thing to keep.
            crate::win::error_once("GetClientRect", "editor padding", e);
            return;
        }
        let inner = RECT {
            left: rc.left + padding,
            top: rc.top + padding,
            right: (rc.right - padding).max(rc.left + padding + 1),
            bottom: (rc.bottom - padding).max(rc.top + padding + 1),
        };
        send(self.0, EM_SETRECT, 0, &inner as *const _ as isize);
    }

    /// Vertical scroll position as 0 (top) ..= 1 (bottom), or `None` when it cannot be read
    /// (the caller then leaves the preview where it is).
    pub fn scroll_ratio(&self) -> Option<f64> {
        let mut si = SCROLLINFO { cbSize: size_of::<SCROLLINFO>() as u32, fMask: SIF_ALL, ..Default::default() };
        // nPos rather than EM_GETSCROLLPOS: the latter is limited to 16 bits, so on a long
        // document the preview stopped following past ~65535 pixels.
        match unsafe { GetScrollInfo(self.0, SB_VERT, &mut si) } {
            Ok(()) => {
                // Whether the bar is shown decides whether `si` means anything (`ratio_of`).
                let raw = unsafe { GetWindowLongPtrW(self.0, GWL_STYLE) };
                let Some(style) = editor_style(raw) else {
                    // Read before anything else can overwrite the thread's last error.
                    let e = windows::core::Error::from_thread();
                    crate::win::error_once("GetWindowLongPtrW", "editor scroll ratio", e);
                    return None;
                };
                Some(ratio_of(&si, style))
            }
            Err(e) => ratio_without_scroll_info(e),
        }
    }
}

/// The editor's window style from `GetWindowLongPtrW(GWL_STYLE)`'s answer `raw`, or `None`
/// when that call failed. Failure answers 0, which would read as "no `WS_VSCROLL`" — the
/// top — so it is told apart by `WS_CHILD`, which the editor always has.
fn editor_style(raw: isize) -> Option<WINDOW_STYLE> {
    let style = WINDOW_STYLE(raw as u32);
    style.contains(WS_CHILD).then_some(style)
}

/// `si`'s position as 0 (top) ..= 1 (bottom) for an editor of window style `style`; 0 when
/// there is nothing to scroll.
///
/// The scroll bar hidden (`WS_VSCROLL` off) means the text fits, which is the top. Its
/// numbers are not used then: when text that had scrolled is replaced by text that fits,
/// RichEdit hides the bar but `GetScrollInfo` still succeeds with the old range and
/// position — anywhere up to the bottom — until the text overflows again.
fn ratio_of(si: &SCROLLINFO, style: WINDOW_STYLE) -> f64 {
    if !style.contains(WS_VSCROLL) {
        return 0.0;
    }
    let scrollable = si.nMax - si.nMin + 1 - si.nPage as i32;
    if scrollable <= 0 { 0.0 } else { ((si.nPos - si.nMin) as f64 / scrollable as f64).clamp(0.0, 1.0) }
}

/// The ratio when `GetScrollInfo` failed with `e`.
///
/// `ERROR_NO_SCROLLBARS` is the ordinary case, not a fault: RichEdit takes `WS_VSCROLL` off
/// at creation and sets up its scroll bar only once the text first overflows, so an empty
/// or short document answers this on every poll — and is at the top. Anything else (the
/// window gone) says nothing about the position: `None` keeps the preview where it is,
/// and the failure is recorded once, as the timer asks 20 times a second.
fn ratio_without_scroll_info(e: windows::core::Error) -> Option<f64> {
    if e.code() == HRESULT::from_win32(ERROR_NO_SCROLLBARS.0) {
        return Some(0.0);
    }
    crate::win::error_once("GetScrollInfo", "editor scroll ratio", e);
    None
}

#[cfg(test)]
mod tests {
    use super::{TextError, check_length, clamp_selection, editor_units, face_name, received_text, text_length};

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    /// `set_padding` runs on every layout (each resize step): a failure there repeats with
    /// it, so it is recorded once (`win::error_once`), not on every layout.
    #[test]
    fn a_padding_failure_is_recorded_once() {
        let gone = super::Editor(windows::Win32::Foundation::HWND(0x7FFF_0000 as *mut _));
        gone.set_padding(16);
        assert!(crate::win::reported_once("GetClientRect", "editor padding"));
    }

    /// A scroll position that cannot be read is no reason to send the preview to the top:
    /// the timer asks 20 times a second, so the failure is recorded once.
    #[test]
    fn an_unreadable_scroll_position_is_recorded_once() {
        let gone = super::Editor(windows::Win32::Foundation::HWND(0x7FFF_0000 as *mut _));
        assert_eq!(gone.scroll_ratio(), None);
        assert!(crate::win::reported_once("GetScrollInfo", "editor scroll ratio"));
    }

    /// RichEdit sets up its scroll bar only once the text first overflows: until then
    /// every poll fails with ERROR_NO_SCROLLBARS, and the answer is the top, unrecorded.
    #[test]
    fn no_scroll_bar_yet_is_the_top_and_not_a_fault() {
        use windows::Win32::Foundation::{ERROR_INVALID_WINDOW_HANDLE, ERROR_NO_SCROLLBARS};
        let error = |code: windows::Win32::Foundation::WIN32_ERROR| {
            windows::core::Error::from(windows::core::HRESULT::from_win32(code.0))
        };
        assert_eq!(super::ratio_without_scroll_info(error(ERROR_NO_SCROLLBARS)), Some(0.0));
        assert!(!crate::win::reported_once("GetScrollInfo", "editor scroll ratio"));
        assert_eq!(super::ratio_without_scroll_info(error(ERROR_INVALID_WINDOW_HANDLE)), None);
        assert!(crate::win::reported_once("GetScrollInfo", "editor scroll ratio"));
    }

    fn scroll_info(min: i32, max: i32, page: u32, pos: i32) -> windows::Win32::UI::WindowsAndMessaging::SCROLLINFO {
        windows::Win32::UI::WindowsAndMessaging::SCROLLINFO {
            nMin: min,
            nMax: max,
            nPage: page,
            nPos: pos,
            ..Default::default()
        }
    }

    #[test]
    fn the_ratio_is_the_position_over_what_can_scroll() {
        use windows::Win32::UI::WindowsAndMessaging::WS_VSCROLL;
        let ratio = |min, max, page, pos| super::ratio_of(&scroll_info(min, max, page, pos), WS_VSCROLL);
        // 0..=999 with a 200 page scrolls 800.
        assert_eq!(ratio(0, 999, 200, 0), 0.0);
        assert_eq!(ratio(0, 999, 200, 400), 0.5);
        assert_eq!(ratio(0, 999, 200, 800), 1.0);
        assert_eq!(ratio(100, 1099, 200, 500), 0.5);
        // Out of range positions are clamped; nothing to scroll is the top.
        assert_eq!(ratio(0, 999, 200, 900), 1.0);
        assert_eq!(ratio(0, 999, 200, -5), 0.0);
        assert_eq!(ratio(0, 99, 200, 0), 0.0);
        assert_eq!(ratio(0, 0, 0, 0), 0.0);
    }

    /// A long document scrolled down and then replaced with a short one: RichEdit takes
    /// `WS_VSCROLL` off, yet `GetScrollInfo` still succeeds with the old range and position
    /// (observed: max 8421, page 200, pos 8222 — the bottom — after select-all and typing
    /// at the top). The text fits, so it is at the top, whatever the stale numbers say.
    #[test]
    fn a_hidden_scroll_bar_is_the_top_whatever_it_still_reports() {
        use windows::Win32::UI::WindowsAndMessaging::{WINDOW_STYLE, WS_CHILD, WS_VISIBLE};
        assert_eq!(super::ratio_of(&scroll_info(0, 8421, 200, 8222), WS_CHILD | WS_VISIBLE), 0.0);
        assert_eq!(super::ratio_of(&scroll_info(0, 2961, 200, 1470), WINDOW_STYLE(0)), 0.0);
    }

    /// `GetWindowLongPtrW` answers 0 when it fails, which must not read as "no scroll bar"
    /// (the top): the editor always has `WS_CHILD`, so a style without it is a failure.
    #[test]
    fn a_style_that_could_not_be_read_is_not_a_hidden_scroll_bar() {
        use windows::Win32::UI::WindowsAndMessaging::{WS_CHILD, WS_VISIBLE, WS_VSCROLL};
        assert_eq!(super::editor_style(0), None);
        assert_eq!(super::editor_style((WS_VISIBLE | WS_VSCROLL).0 as isize), None);
        assert_eq!(super::editor_style((WS_CHILD | WS_VISIBLE).0 as isize), Some(WS_CHILD | WS_VISIBLE));
        let shown = WS_CHILD | WS_VISIBLE | WS_VSCROLL;
        assert_eq!(super::editor_style(shown.0 as isize), Some(shown));
    }

    /// Destroys the window (and its children) when dropped, so a failed assertion still
    /// cleans up.
    struct DestroyOnDrop(windows::Win32::Foundation::HWND);

    impl Drop for DestroyOnDrop {
        fn drop(&mut self) {
            let destroyed = unsafe { windows::Win32::UI::WindowsAndMessaging::DestroyWindow(self.0) };
            // A second panic while unwinding would abort the test run.
            if !std::thread::panicking() {
                destroyed.unwrap();
            }
        }
    }

    /// The same with a real RichEdit (in a hidden window): scrolled down, then all of it
    /// replaced by a line that fits, as select-all and typing would.
    #[test]
    fn a_long_text_replaced_by_one_that_fits_is_back_at_the_top() {
        use windows::Win32::UI::Controls::EM_LINESCROLL;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, MoveWindow, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW,
        };
        let parent = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("STATIC"),
                None,
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                600,
                400,
                None,
                None,
                None,
                None,
            )
        }
        .unwrap();
        // Destroying the parent destroys the editor with it.
        let parent = DestroyOnDrop(parent);
        let editor = super::Editor::create(parent.0, 300).unwrap();
        unsafe { MoveWindow(editor.hwnd(), 0, 0, 400, 200, false) }.unwrap();
        assert_eq!(editor.scroll_ratio(), Some(0.0));

        let flag = std::cell::Cell::new(false);
        let long: String = (0..400).map(|i| format!("line {i}\n")).collect();
        editor.set_text(&super::OwnChange::begin(&flag), &long).unwrap();
        crate::win::send(editor.hwnd(), EM_LINESCROLL, 0, 80);
        assert!(editor.scroll_ratio().is_some_and(|r| r > 0.0));

        editor.select_all();
        editor.replace_selection(&w("short"));
        assert_eq!(editor.scroll_ratio(), Some(0.0));
    }

    #[test]
    fn text_goes_in_with_lone_cr_breaks() {
        // RichEdit drops "\r\r\n" entirely; normalized first it is two breaks, as
        // line_endings counts it.
        assert_eq!(editor_units("a\r\r\nb"), w("a\r\rb"));
        assert_eq!(editor_units("a\r\nb\nc\rd\n\re"), w("a\rb\rc\rd\r\re"));
        assert_eq!(editor_units("😀\r\n"), w("😀\r"));
        assert_eq!(editor_units(""), w(""));
    }

    #[test]
    fn a_text_set_short_is_an_error() {
        assert_eq!(check_length(5, 5), Ok(()));
        assert_eq!(check_length(0, 0), Ok(()));
        // "a\0b" stops at the NUL; a refused or partial set leaves less (or the old text).
        assert_eq!(check_length(3, 1), Err(TextError::Length { expected: 3, actual: 1 }));
        assert_eq!(check_length(3, 0), Err(TextError::Length { expected: 3, actual: 0 }));
        assert_eq!(check_length(3, 7), Err(TextError::Length { expected: 3, actual: 7 }));
    }

    #[test]
    fn a_failed_length_is_not_an_empty_text() {
        assert_eq!(text_length(0), Ok(0));
        assert_eq!(text_length(42), Ok(42));
        // E_INVALIDARG and friends come back negative.
        assert_eq!(text_length(-2_147_024_809), Err(TextError::Refused("EM_GETTEXTLENGTHEX")));
        assert_eq!(text_length(-1), Err(TextError::Refused("EM_GETTEXTLENGTHEX")));
    }

    #[test]
    fn a_text_received_short_is_an_error() {
        let buf = vec![b'a' as u16, b'b' as u16, b'c' as u16, 0];
        assert_eq!(received_text(buf.clone(), 3, 3), Ok(w("abc")));
        // EM_GETTEXTEX answers 0 on failure: not an empty document.
        assert_eq!(received_text(buf.clone(), 3, 0), Err(TextError::Length { expected: 3, actual: 0 }));
        assert_eq!(received_text(buf.clone(), 3, 2), Err(TextError::Length { expected: 3, actual: 2 }));
        assert_eq!(received_text(buf, 3, -1), Err(TextError::Length { expected: 3, actual: 0 }));
        // An empty document copies nothing, and that is all of it.
        assert_eq!(received_text(vec![0], 0, 0), Ok(vec![]));
    }

    #[test]
    fn a_face_name_is_used_whole_or_not_at_all() {
        const FIELD: usize = 32; // LF_FACESIZE
        assert_eq!(face_name("Consolas", FIELD), Some(w("Consolas")));
        assert_eq!(face_name("", FIELD), Some(vec![]));
        let longest = "x".repeat(31);
        assert_eq!(face_name(&longest, FIELD), Some(w(&longest)));
        assert_eq!(face_name(&"x".repeat(32), FIELD), None);
        // 30 units, then a surrogate pair across the 31-unit limit: never half of it.
        let split = format!("{}😀", "x".repeat(30));
        assert_eq!(split.encode_utf16().count(), 32);
        assert_eq!(face_name(&split, FIELD), None);
        let fits = format!("{}😀", "x".repeat(29));
        assert_eq!(face_name(&fits, FIELD), Some(w(&fits)));
        assert_eq!(face_name("Cons\0olas", FIELD), None);
    }

    /// The scope that `set_text`, `set_units` and `set_font` require: the flag is set while
    /// it lives and put back as it was after, so scopes nest.
    #[test]
    fn own_change_scopes_nest() {
        use super::OwnChange;
        let flag = std::cell::Cell::new(false);
        let outer = OwnChange::begin(&flag);
        {
            let _inner = OwnChange::begin(&flag);
            assert!(flag.get());
        }
        assert!(flag.get(), "the inner scope leaves the outer one in force");
        drop(outer);
        assert!(!flag.get());
    }

    #[test]
    fn selection_never_exceeds_text() {
        assert_eq!(clamp_selection(2, 5, 10), (2, 3));
        assert_eq!(clamp_selection(5, 2, 10), (2, 3));
        assert_eq!(clamp_selection(0, 11, 10), (0, 10)); // RichEdit's final EOP
        assert_eq!(clamp_selection(-1, 3, 10), (0, 3));
    }
}
