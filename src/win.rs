//! Small Win32 helpers shared by the windows of this app.

use windows::Win32::Foundation::{
    COLORREF, GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, RECT, SetLastError, WIN32_ERROR, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CreateFontIndirectW, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
    DRAW_TEXT_FORMAT, DeleteObject, DrawTextW, FW_BOLD, FW_NORMAL, GetMonitorInfoW, HBRUSH, HDC, HFONT, HGDIOBJ,
    LOGFONTW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SelectObject,
    SetBkColor, SetTextColor,
};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow, SystemParametersInfoForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, GetFocus, SetActiveWindow, SetFocus};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    GWLP_USERDATA, GetClientRect, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW, IDCANCEL, IDOK,
    MESSAGEBOX_RESULT, MESSAGEBOX_STYLE, MessageBoxW, NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS, SWP_NOACTIVATE,
    SWP_NOZORDER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendMessageW, SetWindowLongPtrW, SetWindowPos, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_SETFONT, WS_CAPTION, WS_EX_CONTROLPARENT, WS_EX_DLGMODALFRAME, WS_POPUP, WS_SYSMENU,
};
use windows::core::{HSTRING, PCWSTR};

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

/// The window style of the app's hand-built modal dialogs (設定, 行へ移動). Both the
/// window's creation and the sizing of its frame (`AdjustWindowRectExForDpi`) read these,
/// so the client area cannot come out a different size from what was laid out.
pub const DIALOG_STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_POPUP.0 | WS_CAPTION.0 | WS_SYSMENU.0);
/// The extended style that goes with [`DIALOG_STYLE`].
pub const DIALOG_EX_STYLE: WINDOW_EX_STYLE = WINDOW_EX_STYLE(WS_EX_DLGMODALFRAME.0 | WS_EX_CONTROLPARENT.0);
/// `IDOK` / `IDCANCEL` as the control ids (and `WM_COMMAND` ids) a dialog's buttons
/// carry: the crate types them as `MESSAGEBOX_RESULT`, which a `match` cannot take.
pub const ID_OK: i32 = IDOK.0;
pub const ID_CANCEL: i32 = IDCANCEL.0;

/// A hand-built dialog's state, reachable from its window procedure through
/// `GWLP_USERDATA` for exactly as long as this value lives. Dropping it clears the
/// pointer before freeing the state, whether or not the window was destroyed: a window
/// that outlived a failed `DestroyWindow` then falls through to `DefWindowProc` instead
/// of reading freed memory. The pointer is only cleared while it is still ours, so a
/// handle reused by another window after a real destroy is left alone.
///
/// The state is held as the pointer `Box::into_non_null` gave, not as a `Box`: moving or
/// reborrowing a `Box` asserts unique access, which would invalidate the copy of the
/// pointer the window procedure reads. Everything, here and there, only ever reads it
/// shared (`&T`).
pub struct WindowData<T> {
    hwnd: HWND,
    data: std::ptr::NonNull<T>,
}

impl<T> WindowData<T> {
    pub fn attach(hwnd: HWND, data: Box<T>) -> Self {
        // Non-null, aligned and live until Drop turns it back into the Box.
        let data = Box::into_non_null(data);
        // A failure (in practice, a window that is gone) leaves the window procedure
        // without its state, so it falls through to DefWindowProc: logged, as nothing
        // else would show why the dialog does nothing.
        crate::log::if_err("WindowData::attach", set_user_data(hwnd, data.as_ptr() as isize));
        Self { hwnd, data }
    }
}

/// Sets the window's `GWLP_USERDATA`. SetWindowLongPtrW answers the previous value, so
/// its 0 is also what a window that held 0 answers; only the last error, cleared first,
/// tells a failure.
pub fn set_user_data(hwnd: HWND, value: isize) -> windows::core::Result<()> {
    unsafe {
        SetLastError(WIN32_ERROR(0));
        if SetWindowLongPtrW(hwnd, GWLP_USERDATA, value) == 0 {
            let e = windows::core::Error::from_thread();
            if e.code().is_err() {
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Gives `hwnd` the keyboard focus. Fails for a window that is gone or not on this
/// thread; the keys then go elsewhere.
pub fn set_focus(hwnd: HWND) -> windows::core::Result<()> {
    window_change(hwnd, || unsafe { SetFocus(Some(hwnd)) }, || unsafe { GetFocus() })
}

/// Activates `hwnd` (a dialog's owner, as the dialog goes). Fails as `set_focus` does.
pub fn set_active_window(hwnd: HWND) -> windows::core::Result<()> {
    window_change(hwnd, || unsafe { SetActiveWindow(hwnd) }, || unsafe { GetActiveWindow() })
}

/// Whether `call` gave `hwnd` the focus or activation. Its answer, the window that had it
/// before, is null both on failure and when no window had it — and the crate reads either
/// as an `Err`. Neither that nor the last error can tell them apart: the window procedures,
/// IME and hooks the call runs synchronously (WM_KILLFOCUS, WM_ACTIVATE…) can leave an error
/// behind on success. So a null answer is settled by asking `now` who has it; the last
/// error then only goes with the failure as a hint.
fn window_change(
    hwnd: HWND,
    call: impl FnOnce() -> windows::core::Result<HWND>,
    now: impl FnOnce() -> HWND,
) -> windows::core::Result<()> {
    match call() {
        Ok(_) => Ok(()),
        Err(_) if now() == hwnd => Ok(()),
        Err(e) => {
            let code = if e.code().is_err() { e.code() } else { windows::Win32::Foundation::E_FAIL };
            Err(windows::core::Error::new(code, format!("not moved to the window (last error: {e})")))
        }
    }
}

impl<T> std::ops::Deref for WindowData<T> {
    type Target = T;
    fn deref(&self) -> &T {
        // Live until Drop, and only ever shared.
        unsafe { self.data.as_ref() }
    }
}

impl<T> Drop for WindowData<T> {
    fn drop(&mut self) {
        let ours = self.data.as_ptr() as isize;
        unsafe {
            if GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) == ours {
                crate::log::if_err("WindowData drop", set_user_data(self.hwnd, 0));
            }
            // Freed only now, with no window pointing at it.
            drop(Box::from_raw(self.data.as_ptr()));
        }
    }
}

/// The app's own window messages, all posted to the main window. Numbered by one enum so
/// that two cannot share a value: the compiler rejects duplicate discriminants, where two
/// hand-written `WM_APP + n` in different modules would silently run each other's
/// handler. `main.rs`'s tests fail on a `WM_APP +` written anywhere else.
#[repr(u32)]
enum AppMessage {
    FolderProbed = 1,
    Render,
    PreviewFailed,
    CheckDisk,
    PreviewClose,
    DiskChecked,
    OpenDropped,
}

const fn app_message(m: AppMessage) -> u32 {
    windows::Win32::UI::WindowsAndMessaging::WM_APP + m as u32
}

/// A recent folder's existence check finished (the result waits in a channel).
pub const WM_APP_FOLDER_PROBED: u32 = app_message(AppMessage::FolderProbed);
/// Re-render the preview (coalesces edits).
pub const WM_APP_RENDER: u32 = app_message(AppMessage::Render);
/// A WebView2 process died (wparam: 0 renderer, 1 browser; lparam: the preview
/// generation whose controller reported it).
pub const WM_APP_PREVIEW_FAILED: u32 = app_message(AppMessage::PreviewFailed);
/// The window was activated: look for changes to the open file.
pub const WM_APP_CHECK_DISK: u32 = app_message(AppMessage::CheckDisk);
/// A stopped preview could not be hidden and must be closed instead — never from inside
/// the WebView2 handler that found out.
pub const WM_APP_PREVIEW_CLOSE: u32 = app_message(AppMessage::PreviewClose);
/// The open file's disk check finished (the result waits in a channel).
pub const WM_APP_DISK_CHECKED: u32 = app_message(AppMessage::DiskChecked);
/// A file was dropped on the window (the path waits in `App`): open it — never from
/// inside the drop itself, which the dragging program is still waiting on.
pub const WM_APP_OPEN_DROPPED: u32 = app_message(AppMessage::OpenDropped);

/// 64 bits from the system's cryptographic RNG, for values that must not be guessed.
pub fn secure_random_u64() -> windows::core::Result<u64> {
    use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
    let mut bytes = [0u8; 8];
    unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }.ok()?;
    Ok(u64::from_ne_bytes(bytes))
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// A string parameter (`P: Param<PCWSTR>`) is passed as `&HSTRING`, never as a `PCWSTR`
// built by hand: the borrow keeps the string alive for the call, and HSTRING always ends
// in a NUL (an empty one too). `wide` and `as_ptr()` are only for what takes a raw pointer
// (a struct field, an LPARAM), with the buffer in a named variable that outlives its use.

/// A message box titled "MyMDedit". MessageBoxW answers 0 when it cannot show the box
/// (out of resources, owner gone), and the user then never saw `text`: that is recorded.
pub fn message_box(owner: Option<HWND>, text: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    let (text, caption) = (HSTRING::from(text), HSTRING::from("MyMDedit"));
    let answer = unsafe { MessageBoxW(owner, &text, &caption, style) };
    if answer.0 == 0 {
        crate::log::error("MessageBoxW", windows::core::Error::from_thread());
    }
    answer
}

pub const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}

pub fn send(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> isize {
    unsafe { SendMessageW(hwnd, msg, Some(WPARAM(wparam)), Some(LPARAM(lparam))).0 }
}

/// The window's DPI; 96 (and a log line) for an invalid window, the only way it fails.
pub fn dpi_of(hwnd: HWND) -> u32 {
    match unsafe { GetDpiForWindow(hwnd) } {
        0 => {
            crate::log::error("GetDpiForWindow", "invalid window; assuming 96 DPI");
            96
        }
        d => d,
    }
}

/// Device pixels for `dip` at `dpi`, rounded half away from zero as `MulDiv` (and so
/// the system's own metrics) rounds.
pub fn scale(dip: i32, dpi: u32) -> i32 {
    let n = dip as i64 * dpi as i64;
    ((n + n.signum() * 48) / 96) as i32
}

/// A control's text. Empty when it cannot be read — a failure told apart from an empty
/// control and logged. Lossy: the callers read numbers and font names from their own
/// dialog's edit boxes, where a lone surrogate is as invalid as any other wrong input.
pub fn window_text(hwnd: HWND) -> String {
    unsafe {
        // Both calls answer 0 for an empty control too; only the last error tells.
        SetLastError(WIN32_ERROR(0));
        let len = GetWindowTextLengthW(hwnd);
        let mut buf = vec![0u16; len.max(0) as usize + 1];
        let n = if len > 0 { GetWindowTextW(hwnd, &mut buf) } else { 0 };
        if n == 0 {
            let e = windows::core::Error::from_thread();
            if e.code().is_err() {
                crate::log::error("window_text", &e);
            }
        }
        String::from_utf16_lossy(&buf[..(n.max(0) as usize).min(buf.len())])
    }
}

/// Where a `w`×`h` dialog goes: centered over `owner`, then moved fully onto the work
/// area of the owner's monitor. An owner dragged mostly off screen would otherwise put
/// the dialog's title bar out of reach.
pub fn centered_over(owner: HWND, w: i32, h: i32) -> (i32, i32) {
    let mut owner_rect = RECT::default();
    let owner_rect = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(owner, &mut owner_rect) }
        .inspect_err(|e| crate::log::error("GetWindowRect", format!("{e}; the dialog is centered on the work area")))
        .ok()
        .map(|()| owner_rect);
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let monitor = unsafe { MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST) };
    let work = if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        Some(info.rcWork)
    } else {
        crate::log::error("GetMonitorInfoW", "no work area; the dialog is not moved onto it");
        None
    };
    dialog_position(owner_rect.as_ref(), work.as_ref(), w, h)
}

/// `centered_over`'s answer from what could be read: centered over the `owner`'s frame,
/// then moved onto the `work` area. A frame that could not be read is never taken as a
/// zeroed rectangle — centered on (0, 0), the dialog would hang off the screen's top-left
/// with its title bar out of reach — so the work area itself is centered on instead; with
/// neither, the dialog goes to the primary screen's top-left corner, which is on screen.
fn dialog_position(owner: Option<&RECT>, work: Option<&RECT>, w: i32, h: i32) -> (i32, i32) {
    let center = |r: &RECT| (r.left + (width(r) - w) / 2, r.top + (height(r) - h) / 2);
    let Some((x, y)) = owner.or(work).map(center) else { return (0, 0) };
    match work {
        Some(work) => fit_in(x, y, w, h, work),
        None => (x, y),
    }
}

/// The outer size of a [`DIALOG_STYLE`] window whose client area is `client` DIPs at
/// `dpi`.
pub fn dialog_window_size(client: (i32, i32), dpi: u32) -> (i32, i32) {
    let mut rc = RECT { left: 0, top: 0, right: scale(client.0, dpi), bottom: scale(client.1, dpi) };
    unsafe {
        crate::log::if_err(
            "AdjustWindowRectExForDpi",
            AdjustWindowRectExForDpi(&mut rc, DIALOG_STYLE, false, DIALOG_EX_STYLE, dpi),
        );
    }
    (width(&rc), height(&rc))
}

/// The first half of a hand-built dialog's `WM_DPICHANGED` (the system scales neither its
/// controls nor its fonts): keeps the top-left of the system's `suggested` rectangle and
/// sizes the frame so that `client` DIPs fit at the new `dpi`. The caller then places its
/// controls with [`place_control`] and only after that drops its old fonts.
pub fn move_dialog_for_dpi(hwnd: HWND, suggested: &RECT, client: (i32, i32), dpi: u32, what: &str) {
    let (w, h) = dialog_window_size(client, dpi);
    unsafe {
        crate::log::if_err(
            what,
            SetWindowPos(hwnd, None, suggested.left, suggested.top, w, h, SWP_NOZORDER | SWP_NOACTIVATE),
        );
    }
}

/// A control's rectangle in DIPs: x, y, width, height.
pub type DipRect = (i32, i32, i32, i32);

/// Moves and resizes a dialog's control to `rect` at `dpi` and gives it `font`. The
/// control keeps its text and selection.
pub fn place_control(hwnd: HWND, rect: DipRect, dpi: u32, font: &OwnedFont, what: &str) {
    let s = |v: i32| scale(v, dpi);
    let (x, y, cx, cy) = rect;
    unsafe {
        crate::log::if_err(what, SetWindowPos(hwnd, None, s(x), s(y), s(cx), s(cy), SWP_NOZORDER | SWP_NOACTIVATE));
    }
    send(hwnd, WM_SETFONT, font.handle().0 as usize, 1);
}

/// `(x, y)` moved as little as possible to put the `w`×`h` box inside `area`; a box
/// larger than `area` keeps its top-left corner (and so its title bar) inside.
fn fit_in(x: i32, y: i32, w: i32, h: i32, area: &RECT) -> (i32, i32) {
    let x = x.min(area.right - w).max(area.left);
    let y = y.min(area.bottom - h).max(area.top);
    (x, y)
}

pub fn width(r: &RECT) -> i32 {
    r.right - r.left
}

pub fn height(r: &RECT) -> i32 {
    r.bottom - r.top
}

/// The system's message and menu fonts at `dpi`. Should the query fail, both fall back
/// to Windows' documented UI font at its default 9pt (12px at 96 DPI) — logged, since a
/// zeroed LOGFONTW would quietly become GDI's System font instead.
fn nonclient_fonts(dpi: u32) -> (LOGFONTW, LOGFONTW) {
    let mut m = NONCLIENTMETRICSW { cbSize: size_of::<NONCLIENTMETRICSW>() as u32, ..Default::default() };
    let result = unsafe {
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            m.cbSize,
            Some(&mut m as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0).0,
            dpi,
        )
    };
    match result {
        Ok(()) => (m.lfMessageFont, m.lfMenuFont),
        Err(e) => {
            crate::log::error("SystemParametersInfoForDpi", &e);
            // The same character set and quality `font` asks for; zero would be
            // ANSI_CHARSET, leaving Japanese to font linking on this path alone.
            let mut lf = LOGFONTW {
                lfHeight: -scale(12, dpi),
                lfWeight: FW_NORMAL.0 as i32,
                lfCharSet: DEFAULT_CHARSET,
                lfQuality: CLEARTYPE_QUALITY,
                ..Default::default()
            };
            let face: Vec<u16> = "Segoe UI".encode_utf16().collect();
            lf.lfFaceName[..face.len()].copy_from_slice(&face);
            (lf, lf)
        }
    }
}

/// A font this app created, deleted when dropped. Windows and DCs only borrow its
/// `handle`: whoever holds the `OwnedFont` keeps it until nothing uses the handle, so a
/// replacement is given to the controls first and the old value dropped after
/// ([`place_control`] takes `&OwnedFont` for that reason). Not `Clone` or `Copy`, so a
/// font is deleted exactly once.
pub struct OwnedFont(HFONT);

impl OwnedFont {
    /// The handle to hand to `WM_SETFONT` or `SelectObject`, valid while `self` lives.
    /// Null for a font that could not be created (the System font is then used).
    pub fn handle(&self) -> HFONT {
        self.0
    }
}

impl Drop for OwnedFont {
    fn drop(&mut self) {
        // Fails for a font still selected into a DC (a leak) or a handle that is no
        // longer a font: either is worth a trace, and the log cannot tell which.
        if !self.0.is_invalid() && !unsafe { DeleteObject(HGDIOBJ(self.0.0)) }.as_bool() {
            crate::log::error("DeleteObject", "font still selected into a DC (leaked) or already deleted");
        }
    }
}

/// Deletes `brush`, one a window kept for its lifetime (a dialog's background brushes),
/// and whether it was. Runs once per window, so a failure — a brush still selected into
/// a DC (leaked) or one already deleted — is recorded every time (`log::error`) as `what`.
/// A null brush, one that could never be created, has nothing to delete.
pub fn delete_brush(brush: HBRUSH, what: &str) -> bool {
    if brush.is_invalid() {
        return false;
    }
    let deleted = unsafe { DeleteObject(HGDIOBJ(brush.0)) }.as_bool();
    if !deleted {
        crate::log::error(&format!("DeleteObject {what}"), "brush not deleted (leaked) or already deleted");
    }
    deleted
}

/// A solid brush of `color` for a window to keep for its lifetime (a dialog's background
/// brushes, deleted with `delete_brush`), or null when it cannot be created — the process
/// out of GDI objects. Made once per dialog opened, so a failure is recorded every time
/// (`log::error`) as `what`. A null brush is never handed to a control (`ctl_color`), and
/// `delete_brush` has nothing to delete for it.
pub fn dialog_brush(color: COLORREF, what: &str) -> HBRUSH {
    let brush = unsafe { CreateSolidBrush(color) };
    if brush.is_invalid() {
        crate::log::error(&format!("CreateSolidBrush {what}"), "no brush (out of GDI objects?); system colors used");
    }
    brush
}

/// The answer to a `WM_CTLCOLOR*` message: `hdc` (its wparam) given `text` on `bg`, and
/// `brush` for the control to paint the rest with. `None` for a null `brush` (one
/// `dialog_brush` could not create), with the DC untouched: the message then goes to
/// DefWindowProc and the control is drawn in the system colors throughout, rather than in
/// the palette's text on whatever a null brush leaves (light on light in dark mode).
pub fn ctl_color(hdc: HDC, text: COLORREF, bg: COLORREF, brush: HBRUSH) -> Option<LRESULT> {
    if brush.is_invalid() {
        return None;
    }
    unsafe {
        SetTextColor(hdc, text);
        SetBkColor(hdc, bg);
    }
    Some(LRESULT(brush.0 as isize))
}

/// `text`, written by the user (a heading, a folder), as menu item text that shows it as
/// written: `&` doubled (a single one marks the next character as the mnemonic) and every
/// control character a space (a tab starts the right-hand column). The one place this is
/// done, applied once where the menu is built; the app's own labels, whose tabs are
/// meant, do not go through it.
pub fn menu_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&&"),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// A font selected into a DC by [`select_font`]; dropping it puts the DC's previous font
/// back. Drop it before the DC is released (`EndPaint`, `ReleaseDC`).
pub struct SelectedFont {
    hdc: HDC,
    old: HGDIOBJ,
}

impl Drop for SelectedFont {
    fn drop(&mut self) {
        // The previous font was selected a moment ago into this same DC: putting it back
        // cannot fail in a way anything could be done about.
        unsafe { SelectObject(self.hdc, self.old) };
    }
}

/// Selects `font` into `hdc` until the guard drops. `None` leaves the DC's own font, so
/// text drawn meanwhile still appears, in the wrong face rather than not at all:
/// - for a null `font` (one that could not be created — `checked` logged that once),
///   silently: a paint runs again and again, and would log the same thing every time;
/// - for a selection that failed, logged as `what` (`error_once`).
pub fn select_font(hdc: HDC, font: HFONT, what: &str) -> Option<SelectedFont> {
    if font.is_invalid() {
        return None;
    }
    let old = unsafe { SelectObject(hdc, HGDIOBJ(font.0)) };
    if old.is_invalid() {
        error_once("SelectObject", what, "font not selected; the DC's own font is used");
        return None;
    }
    Some(SelectedFont { hdc, old })
}

/// `DrawTextW`, its failure (0) logged as `what` (`error_once`). The height drawn (or
/// measured, with `DT_CALCRECT`); 0 on failure.
pub fn draw_text(hdc: HDC, text: &mut [u16], rc: &mut RECT, format: DRAW_TEXT_FORMAT, what: &str) -> i32 {
    if text.is_empty() {
        return 0;
    }
    let height = unsafe { DrawTextW(hdc, text, rc, format) };
    if height == 0 {
        error_once("DrawTextW", what, "not drawn");
    }
    height
}

/// `BeginPaint`'s DC for `hwnd`, or `None` when it gives none (no display DC available,
/// or a window that is gone). The caller then draws nothing — on a null DC every drawing
/// call would fail and be recorded in place of the cause — but still calls `EndPaint`
/// with `ps`, as every `BeginPaint` needs. Called on every paint, so the failure is
/// recorded once (`error_once`) as `what`.
pub fn begin_paint(hwnd: HWND, ps: &mut PAINTSTRUCT, what: &str) -> Option<HDC> {
    let hdc = unsafe { BeginPaint(hwnd, ps) };
    if hdc.is_invalid() {
        error_once("BeginPaint", what, "no DC to paint with; nothing drawn");
        return None;
    }
    Some(hdc)
}

/// Records the failure of a call made on every paint or layout — `context` the call,
/// `what` the place it was made for — the first time for that place only. A failure there
/// tends to repeat on every paint after, and each record is a write to error.log on the UI
/// thread; once says all there is to say.
///
/// Once per process: nothing is forgotten when the call later succeeds, so a failure that
/// clears up and comes back at the same place is not recorded again until the app
/// restarts. The first record is the trail; look for it, not for the latest.
pub fn error_once(context: &str, what: &str, message: impl std::fmt::Display) {
    if first_report(context, what) {
        crate::log::error(context, format!("{what}: {message} (recorded once; repeats are not)"));
    }
}

/// Whether `context` at `what` has not been recorded before (on this thread: painting is
/// on the UI thread); from now on it has.
fn first_report(context: &str, what: &str) -> bool {
    REPORTED.with_borrow_mut(|reported| reported.insert((context.to_owned(), what.to_owned())))
}

thread_local!(static REPORTED: std::cell::RefCell<std::collections::HashSet<(String, String)>> = Default::default());

/// Whether `error_once` has recorded `context` at `what` on this thread: lets a test check
/// that a failure on a paint or layout path goes through it (each test runs on its own
/// thread, so this sees only what that test did).
#[cfg(test)]
pub fn reported_once(context: &str, what: &str) -> bool {
    REPORTED.with_borrow(|reported| reported.contains(&(context.to_owned(), what.to_owned())))
}

/// `hwnd`'s client area, or `None` when it cannot be read — never the zeroed rectangle
/// GetClientRect leaves behind on failure, which laid out or painted from would collapse
/// everything into the corner. Callers run on every layout or paint, so the failure is
/// recorded once (`error_once`) as `what`.
pub fn client_rect(hwnd: HWND, what: &str) -> Option<RECT> {
    let mut rc = RECT::default();
    match unsafe { GetClientRect(hwnd, &mut rc) } {
        Ok(()) => Some(rc),
        Err(e) => {
            error_once("GetClientRect", what, e);
            None
        }
    }
}

/// A created font, or the failure logged (a null HFONT makes the control fall back to
/// the System font, which is all that can be done about it).
fn checked(f: HFONT, what: &str) -> OwnedFont {
    // CreateFont(Indirect) does not set the thread's last error, so there is no reason
    // to give beyond which font it was.
    if f.is_invalid() {
        crate::log::error("CreateFont", format!("{what}: could not be created"));
    }
    OwnedFont(f)
}

/// The system message font (what dialogs use) at `dpi`, optionally bold.
pub fn message_font(dpi: u32, bold: bool) -> OwnedFont {
    let mut lf = nonclient_fonts(dpi).0;
    if bold {
        lf.lfWeight = FW_BOLD.0 as i32;
    }
    checked(unsafe { CreateFontIndirectW(&lf) }, "message font")
}

pub fn menu_font(dpi: u32) -> OwnedFont {
    let lf = nonclient_fonts(dpi).1;
    checked(unsafe { CreateFontIndirectW(&lf) }, "menu font")
}

/// A font of `face` whose em height is `px` device pixels.
pub fn font(face: &str, px: i32, bold: bool) -> OwnedFont {
    let what = format!("{face} {px}px");
    let face = HSTRING::from(face);
    let f = unsafe {
        CreateFontW(
            -px,
            0,
            0,
            0,
            if bold { FW_BOLD.0 as i32 } else { FW_NORMAL.0 as i32 },
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            Default::default(),
            CLEARTYPE_QUALITY,
            0,
            &face,
        )
    };
    checked(f, &what)
}

/// `1234567` → `1,234,567` (what the original's `N0` format produced in ja-JP).
pub fn group_thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Puts `text` on the clipboard as CF_UNICODETEXT, owned by `hwnd`.
pub fn set_clipboard_text(hwnd: HWND, text: &str) -> windows::core::Result<()> {
    let units = wide(text);
    unsafe {
        // Everything that can fail for lack of memory happens before the clipboard is
        // opened and emptied, so such a failure leaves what the user had there; and the
        // clipboard is held only as long as the hand-over takes. The one exception is
        // SetClipboardData failing after EmptyClipboard: taking ownership requires the
        // emptying, so the clipboard is then left empty (the error says the copy failed).
        let memory = GlobalAlloc(GMEM_MOVEABLE, units.len() * size_of::<u16>())?;
        let free = |e: windows::core::Error| {
            crate::log::if_err("GlobalFree", global_free(memory));
            e
        };
        let target = GlobalLock(memory).cast::<u16>();
        if target.is_null() {
            return Err(free(windows::core::Error::from_thread()));
        }
        std::ptr::copy_nonoverlapping(units.as_ptr(), target, units.len());
        // FALSE with no error is the normal "no longer locked" answer.
        let _ = GlobalUnlock(memory);
        open_clipboard(hwnd).map_err(free)?;
        // On success the clipboard owns the memory; on failure it is still ours.
        let result = EmptyClipboard()
            .and_then(|()| SetClipboardData(CF_UNICODETEXT.0.into(), Some(HANDLE(memory.0))).map(|_| ()))
            .map_err(free);
        if let Err(e) = CloseClipboard() {
            crate::log::error("CloseClipboard", &e);
        }
        result
    }
}

/// Frees memory from `GlobalAlloc`. GlobalFree answers NULL on success and the handle
/// back on failure; the crate's wrapper reads that NULL as an invalid handle and so
/// returns `Err` for every success, which this turns the right way round.
fn global_free(memory: HGLOBAL) -> windows::core::Result<()> {
    match unsafe { GlobalFree(Some(memory)) } {
        Err(_) => Ok(()),
        // Nothing has run since the call: the last error is still GlobalFree's.
        Ok(_) => Err(windows::core::Error::from_thread()),
    }
}

/// OpenClipboard fails while any other program has the clipboard open, which clipboard
/// managers and remote-desktop clients do for a moment after every change. A few short
/// retries ride that out; the wait is bounded (about 100 ms) since this is the UI thread.
fn open_clipboard(hwnd: HWND) -> windows::core::Result<()> {
    let mut last = None;
    for attempt in 0..5 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        match unsafe { OpenClipboard(Some(hwnd)) } {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(windows::core::Error::from_thread))
}

/// The file to open out of a drop: the first name, as the dragging program listed them.
/// The others are ignored (one window, one document). `None` when there is no first name
/// or it could not be read (an empty name). `names` is consumed lazily, so only the first
/// name is ever fetched.
pub fn pick_dropped(names: impl IntoIterator<Item = Vec<u16>>) -> Option<PathBuf> {
    let name = names.into_iter().next()?;
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    if len == 0 {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(&name[..len])))
}

/// The first file named in a drop (`pick_dropped`). The caller still owns `hdrop`.
pub fn dropped_file(hdrop: HDROP) -> Option<PathBuf> {
    let names = (0..unsafe { DragQueryFileW(hdrop, u32::MAX, None) }).map(|i| {
        // The length without the NUL; 0 is also what a failure answers.
        let len = unsafe { DragQueryFileW(hdrop, i, None) } as usize;
        let mut buf = vec![0u16; len + 1];
        let copied = if len > 0 { unsafe { DragQueryFileW(hdrop, i, Some(&mut buf)) as usize } } else { 0 };
        buf.truncate(copied.min(len));
        buf
    });
    pick_dropped(names)
}

// ---- lparam as a pointer ------------------------------------------------------------
//
// Every window procedure that reads a message's lparam as a pointer goes through these,
// so a null lparam falls back to the message's default handling instead of crashing:
// another process of the same user can SendMessage any message with lparam 0. Only null
// is caught — a non-null address that points nowhere cannot be told from a real one, and
// for messages Windows does not marshal across processes there is no way to check it.

/// The `T` a message's lparam points at; `None` for a null lparam.
///
/// # Safety
/// A non-null `lparam` must point at a valid `T` for `'a` (in practice, the window
/// procedure call that received it).
pub unsafe fn lparam_ref<'a, T>(lparam: LPARAM) -> Option<&'a T> {
    unsafe { (lparam.0 as *const T).as_ref() }
}

/// `lparam_ref` for a struct the message expects to be filled in.
///
/// # Safety
/// As `lparam_ref`, and nothing else may refer to the `T` during `'a`.
pub unsafe fn lparam_mut<'a, T>(lparam: LPARAM) -> Option<&'a mut T> {
    unsafe { (lparam.0 as *mut T).as_mut() }
}

/// The NUL-terminated UTF-16 string a message's lparam points at; empty for a null
/// lparam or text that is not valid UTF-16.
///
/// # Safety
/// A non-null `lparam` must point at a NUL-terminated UTF-16 string.
pub unsafe fn lparam_string(lparam: LPARAM) -> String {
    if lparam.0 == 0 {
        return String::new();
    }
    unsafe { PCWSTR(lparam.0 as *const u16).to_string() }.unwrap_or_default()
}

pub fn loword(v: usize) -> u16 {
    (v & 0xFFFF) as u16
}

pub fn hiword(v: usize) -> u16 {
    ((v >> 16) & 0xFFFF) as u16
}

#[cfg(test)]
mod tests {
    /// A client area that cannot be read is `None`, not a zeroed rectangle to lay out or
    /// paint from; the callers run on every resize step or paint, so it is recorded once.
    #[test]
    fn an_unreadable_client_area_is_none_and_recorded_once() {
        let gone = windows::Win32::Foundation::HWND(0x7FFF_0000 as *mut _);
        assert_eq!(super::client_rect(gone, "some layout"), None);
        assert!(super::reported_once("GetClientRect", "some layout"));
    }

    /// A paint that gets no DC is `None`, for the caller to draw nothing (rather than
    /// draw on a null DC and record each drawing call's failure instead of the cause);
    /// it runs on every paint, so it is recorded once.
    #[test]
    fn a_paint_without_a_dc_is_none_and_recorded_once() {
        use windows::Win32::Graphics::Gdi::{EndPaint, PAINTSTRUCT};
        let gone = windows::Win32::Foundation::HWND(0x7FFF_0000 as *mut _);
        let mut ps = PAINTSTRUCT::default();
        assert_eq!(super::begin_paint(gone, &mut ps, "some paint"), None);
        // As the caller must, even when no DC was given. (For a window that is gone it
        // answers FALSE, whatever the docs say about "always nonzero".)
        let _ = unsafe { EndPaint(gone, &ps) };
        assert!(super::reported_once("BeginPaint", "some paint"));
    }

    /// Calls that fill in a rectangle or point leave it zeroed when they fail; dropping
    /// their error lays out, paints or opens a menu at the screen's corner. Their result
    /// must be checked (`win::client_rect`, `popup_origin`, `?`).
    ///
    /// Not exhaustive: it catches the typical ways of dropping the result (see
    /// `discards_call`), not every way Rust can discard a value.
    #[test]
    fn rectangle_and_point_reads_are_not_discarded() {
        const READS: [&str; 5] = ["GetClientRect", "GetWindowRect", "ClientToScreen", "ScreenToClient", "GetCursorPos"];
        // Built from pieces so that these lines do not trip the scan below themselves.
        let ok = [").ok", "();"].concat();
        for caught in [
            "let _ = GetClientRect(h, &mut rc);".to_owned(),
            "let _ = unsafe { GetWindowRect(h, &mut rc) };".to_owned(),
            "_ = ClientToScreen(h, &mut p);".to_owned(),
            ["GetCursorPos(&mut p", &ok].concat(),
            statement_at(&["let _ =", "ScreenToClient(h, &mut p);"], 0),
        ] {
            assert!(discards_call(&caught, &READS), "not caught: {caught}");
        }
        for checked in ["let Some(rc) = win::client_rect(h, \"x\") else { return };", "GetWindowRect(h, &mut rc)?;"] {
            assert!(!discards_call(checked, &READS), "caught by mistake: {checked}");
        }
        assert_no_discarded_call(&READS, "a rectangle or point read's error is dropped");
    }

    /// GDI objects and DCs given back to the system report whether they were: a failure
    /// is a handle leaked (once per dialog, or once per paint until the process runs out
    /// of GDI objects), so it must be recorded, not dropped (`log::error`, or
    /// `win::error_once` on a paint path, as `theme::fill` does).
    ///
    /// The same scan as `rectangle_and_point_reads_are_not_discarded`, with its limits.
    /// Unlike a `Result`, which the compiler warns about, an `i32` or `BOOL` answer can also
    /// be dropped as a bare statement (`ReleaseDC(h, dc);`), which is caught too.
    #[test]
    fn gdi_releases_are_not_discarded() {
        const RELEASES: [&str; 4] = ["DeleteObject", "DeleteDC", "DestroyIcon", "ReleaseDC"];
        for caught in [
            "let _ = DeleteObject(HGDIOBJ(b.0));".to_owned(),
            "let _ = unsafe { DeleteDC(hdc) };".to_owned(),
            "_ = DestroyIcon(icon);".to_owned(),
            statement_at(&["let _ =", "ReleaseDC(Some(hwnd), hdc);"], 0),
            "ReleaseDC(None, hdc);".to_owned(),
            "unsafe { ReleaseDC(Some(ui.hwnd), hdc) };".to_owned(),
            "DeleteObject(HGDIOBJ(b.0));".to_owned(),
            "ReleaseDC(None, hdc); // trailing comment".to_owned(),
            "unsafe { ReleaseDC(None, hdc) }; // c".to_owned(),
            "ReleaseDC(None, hdc); // a \"quoted\" note".to_owned(),
            "Gdi::ReleaseDC(None, hdc);".to_owned(),
            "windows::Win32::Graphics::Gdi::ReleaseDC(None, hdc);".to_owned(),
            "unsafe { Gdi::ReleaseDC(None, hdc) } ;".to_owned(),
            "ReleaseDC(None, hdc) ;".to_owned(),
            // `//` or `)` inside a string is not a comment or the call's end.
            "DeleteObject(obj(\"a)//b\"));".to_owned(),
            "DeleteObject(obj(\"a\\\"//b\"));".to_owned(),
        ] {
            assert!(discards_call(&caught, &RELEASES), "not caught: {caught}");
        }
        for checked in [
            "if !DeleteObject(HGDIOBJ(b.0)).as_bool() {",
            "if ReleaseDC(Some(hwnd), hdc) == 0 {",
            "let released = unsafe { ReleaseDC(None, hdc) };",
            "unsafe { ReleaseDC(None, hdc) } != 0",
            "DeleteObject(HGDIOBJ(b.0)).as_bool()",
            "assert!(DeleteObject(HGDIOBJ(b.0)).as_bool());",
            "DeleteDC(hdc).ok()?;",
            "crate::win::error_once(\"ReleaseDC\", \"x\", \"not released\");",
            "MyReleaseDC(None, hdc);",
            "ReleaseDCs(None, hdc);",
            "Gdi::MyReleaseDC(None, hdc);",
            "dc.ReleaseDC(None, hdc);",
            "unsafe { ReleaseDC(None, hdc) } != 0 // released",
            "if ReleaseDC(None, hdc) == 0 { // not released",
            "ReleaseDC(None, hdc) // the block's value; then a ;",
            "let s = \"ReleaseDC(None, hdc);\";",
        ] {
            assert!(!discards_call(checked, &RELEASES), "caught by mistake: {checked}");
        }
        assert_no_discarded_call(&RELEASES, "a GDI release's failure is dropped");
    }

    /// Moving the keyboard focus or activation reports whether it was moved: a failure
    /// leaves the keys going to another window (or none), with nothing on screen saying
    /// why, so it must be recorded. The crate's `Err` for these also covers "nothing had
    /// it before", which is no failure: they go through `win::set_focus` /
    /// `win::set_active_window`, which tell the two apart.
    ///
    /// The same scan as `rectangle_and_point_reads_are_not_discarded`, with its limits.
    #[test]
    fn focus_and_activation_changes_are_not_discarded() {
        const CHANGES: [&str; 4] = ["SetFocus", "SetActiveWindow", "set_focus", "set_active_window"];
        for caught in [
            "let _ = SetFocus(Some(edit));".to_owned(),
            "let _ = SetActiveWindow(owner);".to_owned(),
            "let _ = win::set_focus(edit);".to_owned(),
            statement_at(&["let _ =", "SetFocus(Some(field));"], 0),
        ] {
            assert!(discards_call(&caught, &CHANGES), "not caught: {caught}");
        }
        for checked in ["log::if_err(\"SetFocus\", win::set_focus(edit));", "set_focus(hwnd)?;"] {
            assert!(!discards_call(checked, &CHANGES), "caught by mistake: {checked}");
        }
        assert_no_discarded_call(&CHANGES, "a focus or activation change's failure is dropped");
    }

    /// A dialog's brush is deleted; a handle that is no brush is reported as not deleted,
    /// and a brush never created has nothing to delete. (Not the same brush twice: tests
    /// run in parallel, and the freed handle could by then name another test's object.)
    #[test]
    fn a_brush_is_deleted_or_reported() {
        use windows::Win32::Foundation::COLORREF;
        use windows::Win32::Graphics::Gdi::{CreateSolidBrush, HBRUSH};
        let brush = unsafe { CreateSolidBrush(COLORREF(0x00FF_8000)) };
        assert!(!brush.is_invalid());
        assert!(super::delete_brush(brush, "test brush"));
        assert!(!super::delete_brush(HBRUSH(0x7FFF_0000 as *mut _), "test brush"), "no such brush");
        assert!(!super::delete_brush(HBRUSH::default(), "test brush"));
    }

    /// A dialog's brush is created in the color asked for; failing that, it is null.
    #[test]
    fn a_dialog_brush_is_created_in_its_color() {
        use windows::Win32::Foundation::COLORREF;
        use windows::Win32::Graphics::Gdi::{GetObjectW, HGDIOBJ, LOGBRUSH};
        let brush = super::dialog_brush(COLORREF(0x0012_3456), "test brush");
        assert!(!brush.is_invalid());
        let mut lb = LOGBRUSH::default();
        let read = unsafe { GetObjectW(HGDIOBJ(brush.0), size_of::<LOGBRUSH>() as i32, Some(&raw mut lb as *mut _)) };
        assert!(read > 0);
        assert_eq!(lb.lbColor, COLORREF(0x0012_3456));
        assert!(super::delete_brush(brush, "test brush"));
    }

    /// A control is given its colors only together with a brush to paint the rest with. A
    /// null brush (one that could not be created) leaves the DC as it was and answers
    /// `None`, for the message to go to DefWindowProc: the palette's text on whatever a null
    /// brush paints could be unreadable (light on light).
    #[test]
    fn a_control_gets_its_colors_only_with_a_brush() {
        use windows::Win32::Foundation::{COLORREF, LRESULT};
        use windows::Win32::Graphics::Gdi::{CreateCompatibleDC, DeleteDC, GetBkColor, GetTextColor, HBRUSH};
        let hdc = unsafe { CreateCompatibleDC(None) };
        assert!(!hdc.is_invalid());
        let (text, bg) = (COLORREF(0x00F0_F0F0), COLORREF(0x0020_2020));
        let before = unsafe { (GetTextColor(hdc), GetBkColor(hdc)) };
        assert_eq!(super::ctl_color(hdc, text, bg, HBRUSH::default()), None);
        assert_eq!(unsafe { (GetTextColor(hdc), GetBkColor(hdc)) }, before, "the DC is untouched");
        let brush = super::dialog_brush(bg, "test brush");
        assert_eq!(super::ctl_color(hdc, text, bg, brush), Some(LRESULT(brush.0 as isize)));
        assert_eq!(unsafe { (GetTextColor(hdc), GetBkColor(hdc)) }, (text, bg));
        assert!(super::delete_brush(brush, "test brush"));
        assert!(unsafe { DeleteDC(hdc) }.as_bool());
    }

    /// Whether `stmt` (a trimmed line, joined with the next when it ends in `=`) drops the
    /// result of one of `calls`.
    ///
    /// Not exhaustive: it catches the typical ways of dropping the result — `let _ =` or
    /// `_ =` in front (also with the call on the next line), `.ok();` after it on the
    /// same line, or the call and nothing else as a statement on one line (`Call(…);`, also
    /// `unsafe { Call(…) };`, with a path in front (`Gdi::Call`), spaces before the `;` or a
    /// `//` comment after it) — not every way Rust can discard a value. Missed: a bare call
    /// that rustfmt splits over several lines; one with a method after it
    /// (`Call(…).as_bool();`), as the method may be the check (`.unwrap()`, `?`); one after a
    /// `/* */` comment or another statement on the same line; and one whose arguments hold a
    /// raw string or a char literal of `"`, `(` or `)`, which the lexing here does not know.
    fn discards_call(stmt: &str, calls: &[&str]) -> bool {
        let dropped = stmt.starts_with("let _ =") || stmt.starts_with("_ =") || stmt.contains(").ok();");
        calls.iter().any(|c| (dropped && stmt.contains(c)) || is_bare_call(stmt, c))
    }

    /// Whether `stmt` is `call(…);` or `unsafe { call(…) };` and nothing more, the call
    /// optionally with a path (`Gdi::call`), spaces allowed before `}` and `;`, and a
    /// trailing `//` comment ignored.
    fn is_bare_call(stmt: &str, call: &str) -> bool {
        let (inner, end) = match stmt.strip_prefix("unsafe {") {
            Some(inner) => (inner.trim_start(), "};"),
            None => (stmt, ";"),
        };
        let Some(open) = inner.find('(') else {
            return false;
        };
        let name = &inner[..open];
        let path_ok = |p: &str| p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':');
        let named = name == call || name.strip_suffix(call).is_some_and(|p| p.ends_with("::") && path_ok(p));
        if !named {
            return false;
        }
        // Past the parenthesis that closes the call's own (parentheses in strings do not
        // count), up to a `//` comment outside a string.
        let rest = &inner[open + 1..];
        let mut depth = 1;
        let mut in_string = false;
        let mut chars = rest.char_indices().peekable();
        let mut after = None;
        while let Some((i, ch)) = chars.next() {
            match (in_string, ch) {
                (true, '\\') => {
                    chars.next();
                }
                (_, '"') => in_string = !in_string,
                (false, '(') => depth += 1,
                (false, ')') => {
                    depth -= 1;
                    if depth == 0 {
                        after = Some(&rest[i + 1..]);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(after) = after else {
            return false;
        };
        let code = after.find("//").map_or(after, |c| &after[..c]);
        code.chars().filter(|c| !c.is_whitespace()).eq(end.chars())
    }

    /// The trimmed line `n` of `lines`, with the next appended when it ends in `=`
    /// (`let _ =` alone on its line is rustfmt's break before a long call).
    fn statement_at(lines: &[&str], n: usize) -> String {
        match lines.get(n + 1) {
            Some(next) if lines[n].ends_with('=') => format!("{} {}", lines[n], next.trim()),
            _ => lines[n].trim().to_owned(),
        }
    }

    /// Fails at the first line under `src/` that drops the result of one of `calls`.
    fn assert_no_discarded_call(calls: &[&str], what: &str) {
        fn rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    rs_files(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        let mut files = Vec::new();
        rs_files(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        assert!(files.len() > 10, "the source tree was not found");
        for path in files {
            let code = std::fs::read_to_string(&path).unwrap();
            let lines: Vec<&str> = code.lines().map(str::trim).collect();
            for (n, line) in lines.iter().enumerate() {
                if line.starts_with("//") {
                    continue;
                }
                assert!(!discards_call(&statement_at(&lines, n), calls), "{}:{}: {what}", path.display(), n + 1);
            }
        }
    }

    /// An owner whose frame cannot be read is not a zeroed rectangle: the dialog is centered
    /// on the work area instead, and with nothing read it stays on screen at (0, 0).
    #[test]
    fn a_dialog_without_its_owners_frame_is_centered_on_the_work_area() {
        use super::dialog_position;
        use windows::Win32::Foundation::RECT;
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        let owner = RECT { left: 100, top: 100, right: 900, bottom: 700 };
        assert_eq!(dialog_position(Some(&owner), Some(&work), 400, 300), (300, 250));
        assert_eq!(dialog_position(Some(&owner), None, 400, 300), (300, 250));
        assert_eq!(dialog_position(None, Some(&work), 400, 300), (760, 370));
        assert_eq!(dialog_position(None, None, 400, 300), (0, 0));
    }

    #[test]
    fn a_dialog_is_moved_onto_the_work_area() {
        use super::fit_in;
        use windows::Win32::Foundation::RECT;
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        assert_eq!(fit_in(100, 100, 400, 300, &work), (100, 100), "already inside: unchanged");
        assert_eq!(fit_in(1800, -50, 400, 300, &work), (1520, 0));
        assert_eq!(fit_in(-300, 900, 400, 300, &work), (0, 740));
        // Taller than the screen: the top (title bar) stays reachable.
        assert_eq!(fit_in(10, 500, 400, 2000, &work), (10, 0));
        let second = RECT { left: 1920, top: 0, right: 3840, bottom: 1040 };
        assert_eq!(fit_in(1700, 100, 400, 300, &second), (1920, 100), "a monitor to the right");
    }

    #[test]
    fn an_hstring_parameter_reads_as_the_old_nul_terminated_buffer_did() {
        use windows::core::{HSTRING, PCWSTR};
        // What `impl Param<PCWSTR> for &HSTRING` hands the API: `PCWSTR(h.as_ptr())`.
        let read = |s: &str| {
            let h = HSTRING::from(s);
            unsafe { PCWSTR(h.as_ptr()).to_string() }.unwrap()
        };
        assert_eq!(read("保存されていない変更があります"), "保存されていない変更があります");
        assert_eq!(read(""), "", "an empty string still points at a NUL");
        // Cut at an inner NUL, as the `wide` buffer it replaces was.
        assert_eq!(read("a\0b"), "a");
        let old = super::wide("a\0b");
        assert_eq!(unsafe { PCWSTR(old.as_ptr()).to_string() }.unwrap(), "a");
    }

    #[test]
    fn window_text_of_a_window_that_is_gone_is_empty() {
        // Not a window at all: GetWindowText fails, which reads as empty (and is logged).
        let gone = windows::Win32::Foundation::HWND(0x7FFF_0000 as *mut _);
        assert_eq!(super::window_text(gone), "");
    }

    #[test]
    fn groups_thousands() {
        assert_eq!(super::group_thousands(0), "0");
        assert_eq!(super::group_thousands(999), "999");
        assert_eq!(super::group_thousands(1234567), "1,234,567");
    }

    #[test]
    fn a_drop_opens_its_first_file_only() {
        use super::pick_dropped;
        use std::path::PathBuf;
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert_eq!(pick_dropped(Vec::new()), None, "nothing dropped");
        assert_eq!(pick_dropped(vec![w(r"C:\d\a.md"), w(r"C:\d\b.md")]), Some(PathBuf::from(r"C:\d\a.md")));
        assert_eq!(pick_dropped(vec![w("C:\\d\\a.md\0junk")]), Some(PathBuf::from(r"C:\d\a.md")), "cut at the NUL");
        // An unreadable first name is not replaced by the second: the user dropped the first.
        assert_eq!(pick_dropped(vec![Vec::new(), w(r"C:\d\b.md")]), None);
        assert_eq!(pick_dropped(vec![vec![0u16, 0x41]]), None, "empty before the NUL");
        // Only the first name is fetched.
        let mut fetched = 0;
        let names = (0..3).map(|i| {
            fetched += 1;
            w(&format!(r"C:\d\{i}.md"))
        });
        assert_eq!(pick_dropped(names), Some(PathBuf::from(r"C:\d\0.md")));
        assert_eq!(fetched, 1);
    }

    #[test]
    fn a_null_lparam_is_none() {
        use super::{lparam_mut, lparam_ref, lparam_string};
        use windows::Win32::Foundation::{LPARAM, RECT};
        let null = LPARAM(0);
        assert!(unsafe { lparam_ref::<RECT>(null) }.is_none());
        assert!(unsafe { lparam_mut::<RECT>(null) }.is_none());
        assert_eq!(unsafe { lparam_string(null) }, "", "null reads as no text");

        let mut rect = RECT { left: 1, top: 2, right: 3, bottom: 4 };
        let lparam = LPARAM(&raw mut rect as isize);
        assert_eq!(unsafe { lparam_ref::<RECT>(lparam) }.map(|r| r.right), Some(3));
        if let Some(r) = unsafe { lparam_mut::<RECT>(lparam) } {
            r.bottom = 40;
        }
        assert_eq!(rect.bottom, 40);

        let text = super::wide("ImmersiveColorSet");
        assert_eq!(unsafe { lparam_string(LPARAM(text.as_ptr() as isize)) }, "ImmersiveColorSet");
    }

    #[test]
    fn window_data_clears_the_pointer_even_when_the_window_lives_on() {
        use super::WindowData;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, GWLP_USERDATA, GetWindowLongPtrW, HWND_MESSAGE, WINDOW_EX_STYLE,
            WINDOW_STYLE,
        };
        // A message-only window of a system class: alive after the guard goes, as one whose
        // DestroyWindow failed would be.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("STATIC"),
                None,
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .unwrap();
        let data = WindowData::attach(hwnd, Box::new(7u32));
        assert_eq!(*data, 7);
        assert_eq!(unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) }, &*data as *const u32 as isize);
        drop(data);
        assert_eq!(unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) }, 0);
        // A value someone else put there since is not ours to clear.
        let data = WindowData::attach(hwnd, Box::new(8u32));
        unsafe { windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(hwnd, GWLP_USERDATA, 42) };
        drop(data);
        assert_eq!(unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) }, 42);
        unsafe { DestroyWindow(hwnd) }.unwrap();
    }

    #[test]
    fn an_owned_font_is_deleted_when_dropped() {
        use windows::Win32::Graphics::Gdi::{GetObjectW, HGDIOBJ, LOGFONTW};
        let font = super::font("Segoe UI", 12, false);
        let handle = font.handle();
        let read = || {
            let mut lf = LOGFONTW::default();
            unsafe { GetObjectW(HGDIOBJ(handle.0), size_of::<LOGFONTW>() as i32, Some(&raw mut lf as *mut _)) }
        };
        assert!(read() > 0, "a live font");
        drop(font);
        assert_eq!(read(), 0, "deleted with its owner");
    }

    /// A font is selected for as long as its guard lives, and the DC's previous font is
    /// put back after. A null font (one that could not be created) is not selected at all:
    /// the DC keeps its own, and nothing is logged on every paint for it.
    #[test]
    fn a_selected_font_is_put_back_when_dropped() {
        use windows::Win32::Graphics::Gdi::{CreateCompatibleDC, DeleteDC, GetCurrentObject, HDC, HFONT, OBJ_FONT};
        let hdc = unsafe { CreateCompatibleDC(None) };
        assert!(!hdc.is_invalid());
        let before = unsafe { GetCurrentObject(hdc, OBJ_FONT) };
        let font = super::font("Segoe UI", 12, false);
        {
            let selected = super::select_font(hdc, font.handle(), "test");
            assert!(selected.is_some());
            assert_eq!(unsafe { GetCurrentObject(hdc, OBJ_FONT) }.0, font.handle().0);
        }
        assert_eq!(unsafe { GetCurrentObject(hdc, OBJ_FONT) }, before);
        assert!(super::select_font(hdc, HFONT::default(), "test").is_none());
        assert_eq!(unsafe { GetCurrentObject(hdc, OBJ_FONT) }, before);
        // No DC to select into: a failure, not a guard that would "restore" nothing.
        assert!(super::select_font(HDC::default(), font.handle(), "test").is_none());
        assert!(unsafe { DeleteDC(hdc) }.as_bool());
    }

    /// A drawing failure runs again on every paint; it is recorded the first time for
    /// each place (context and `what`), not on every paint after (each record is a write
    /// to error.log on the UI thread).
    #[test]
    fn a_drawing_failure_is_recorded_once_per_place() {
        assert!(super::first_report("DrawTextW", "footer"));
        assert!(!super::first_report("DrawTextW", "footer"));
        assert!(super::first_report("DrawTextW", "error banner"), "another place is news");
        assert!(super::first_report("SelectObject", "footer"), "another failure is news");
        assert!(!super::first_report("SelectObject", "footer"));
    }

    /// DrawTextW's 0 is its failure; it comes back as 0, recorded, never as a height.
    #[test]
    fn draw_text_reports_a_failure_as_zero() {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Gdi::HDC;
        let mut text: Vec<u16> = "abc".encode_utf16().collect();
        let mut rc = RECT { left: 0, top: 0, right: 100, bottom: 100 };
        let flags = windows::Win32::Graphics::Gdi::DT_CALCRECT;
        assert_eq!(super::draw_text(HDC::default(), &mut text, &mut rc, flags, "test"), 0);
    }

    /// User text in a menu reads as written: `&` is doubled (else a mnemonic), a tab or
    /// any other control character becomes a space (a tab starts the shortcut column).
    #[test]
    fn menu_text_escapes_ampersands_and_control_characters() {
        assert_eq!(super::menu_text("Q&A"), "Q&&A");
        assert_eq!(super::menu_text("a&&b"), "a&&&&b", "each & as written, once");
        assert_eq!(super::menu_text("x\ty\rz\u{7}"), "x y z ");
        assert_eq!(super::menu_text("見出し"), "見出し");
    }

    #[test]
    fn global_free_success_is_ok() {
        use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc};
        // The crate's own wrapper reads GlobalFree's NULL (success) as an error. Should a
        // crate update change that, `global_free` has to follow.
        let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, 16) }.unwrap();
        assert!(unsafe { windows::Win32::Foundation::GlobalFree(Some(memory)) }.is_err());
        let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, 16) }.unwrap();
        assert!(super::global_free(memory).is_ok());
    }

    /// A focus or activation change fails for a window that is gone. A null answer (the
    /// crate's `Err`) is settled by who has the focus now, whatever the last error says:
    /// moved there is no failure, even with an error some handler left behind; not moved
    /// is one, even with no error set.
    #[test]
    fn a_focus_change_is_settled_by_where_the_focus_went() {
        use super::{set_active_window, set_focus, window_change};
        use windows::Win32::Foundation::{E_FAIL, ERROR_INVALID_WINDOW_HANDLE, HWND, SetLastError};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
        };
        // A window that was real and is gone.
        let gone = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("STATIC"),
                None,
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .unwrap();
        unsafe { DestroyWindow(gone) }.unwrap();
        assert!(set_focus(gone).is_err(), "a window that is gone");
        assert!(set_active_window(gone).is_err(), "a window that is gone");

        let target = HWND(0x1234 as *mut _);
        let other = HWND(0x5678 as *mut _);
        let null_answer = |error: Option<windows::Win32::Foundation::WIN32_ERROR>| {
            move || {
                unsafe { SetLastError(error.unwrap_or_default()) };
                Err(windows::core::Error::from_thread())
            }
        };
        // Null answer, focus moved: no failure, with or without a leftover error.
        assert!(window_change(target, null_answer(None), || target).is_ok());
        assert!(window_change(target, null_answer(Some(ERROR_INVALID_WINDOW_HANDLE)), || target).is_ok());
        // Null answer, focus not moved: a failure, with or without an error to go with it.
        let failed = window_change(target, null_answer(Some(ERROR_INVALID_WINDOW_HANDLE)), || other).unwrap_err();
        assert_eq!(failed.code(), windows::core::HRESULT::from_win32(ERROR_INVALID_WINDOW_HANDLE.0));
        let failed = window_change(target, null_answer(None), HWND::default).unwrap_err();
        assert_eq!(failed.code(), E_FAIL);
        // A previous window answered: the call worked, and nobody is asked.
        assert!(window_change(target, || Ok(other), || unreachable!()).is_ok());
    }

    #[test]
    fn user_data_tells_a_failure_from_a_previous_zero() {
        use super::set_user_data;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, GWLP_USERDATA, GetWindowLongPtrW, HWND_MESSAGE, WINDOW_EX_STYLE,
            WINDOW_STYLE,
        };
        let gone = windows::Win32::Foundation::HWND(0x7FFF_0000 as *mut _);
        assert!(set_user_data(gone, 1).is_err(), "not a window");
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("STATIC"),
                None,
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .unwrap();
        // The previous value is 0 here: SetWindowLongPtrW answers 0, which is no failure.
        assert!(set_user_data(hwnd, 5).is_ok());
        assert_eq!(unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) }, 5);
        assert!(set_user_data(hwnd, 0).is_ok());
        unsafe { DestroyWindow(hwnd) }.unwrap();
    }

    #[test]
    fn scale_rounds_like_muldiv() {
        assert_eq!(super::scale(1, 144), 2);
        assert_eq!(super::scale(-1, 144), -2);
        assert_eq!(super::scale(10, 120), 13);
        assert_eq!(super::scale(16, 96), 16);
        assert_eq!(super::scale(0, 144), 0);
    }
}
