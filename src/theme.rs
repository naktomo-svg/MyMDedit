//! Light/dark theming for a plain Win32 window.
//!
//! Win32 has no single "dark mode" switch. The title bar is a documented DWM attribute;
//! popup menus and scrollbars follow the (undocumented but long-stable, used by Notepad++
//! and others) uxtheme `SetPreferredAppMode`; and the menu bar itself has to be painted
//! by hand through the undocumented `WM_UAHDRAWMENU*` messages, because no theme
//! covers it.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Foundation::{COLORREF, E_FAIL, ERROR_FILE_NOT_FOUND, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWINDOWATTRIBUTE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CreateSolidBrush, DT_CENTER, DT_HIDEPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteObject, FillRect,
    FrameRect, GetWindowDC, HDC, HFONT, HGDIOBJ, ReleaseDC, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, ODS_DISABLED, ODS_GRAYED, ODS_HOTLIGHT, ODS_INACTIVE, ODS_NOACCEL, ODS_SELECTED, SetWindowTheme,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GetClientRect, GetMenuBarInfo, GetMenuItemInfoW, GetWindowRect, HMENU, MENUBARINFO, MENUITEMINFOW,
    MIIM_STRING, OBJID_MENU, WM_NCACTIVATE, WM_NCPAINT,
};
use windows::core::{BOOL, HSTRING, PCSTR, PWSTR, w};

use crate::win::rgb;

#[derive(Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    pub window_bg: COLORREF,
    pub text: COLORREF,
    pub subtle_text: COLORREF,
    pub divider: COLORREF,
    pub editor_bg: COLORREF,
    pub editor_text: COLORREF,
    pub footer_bg: COLORREF,
    pub hover_bg: COLORREF,
    pub pressed_bg: COLORREF,
    pub error_bg: COLORREF,
    pub error_icon: COLORREF,
    pub swatch_border: COLORREF,
}

impl Palette {
    pub fn new(dark: bool) -> Self {
        if dark {
            Self {
                dark,
                window_bg: rgb(0x20, 0x20, 0x20),
                text: rgb(0xFF, 0xFF, 0xFF),
                subtle_text: rgb(0xC8, 0xC8, 0xC8),
                divider: rgb(0x3A, 0x3A, 0x3A),
                editor_bg: rgb(0x1E, 0x1E, 0x1E),
                editor_text: rgb(0xE6, 0xE6, 0xE6),
                footer_bg: rgb(0x2B, 0x2B, 0x2B),
                hover_bg: rgb(0x3A, 0x3A, 0x3A),
                pressed_bg: rgb(0x30, 0x30, 0x30),
                error_bg: rgb(0x44, 0x27, 0x26),
                error_icon: rgb(0xFF, 0x99, 0xA4),
                swatch_border: rgb(0x80, 0x80, 0x80),
            }
        } else {
            Self {
                dark,
                window_bg: rgb(0xF3, 0xF3, 0xF3),
                text: rgb(0x1A, 0x1A, 0x1A),
                subtle_text: rgb(0x5C, 0x5C, 0x5C),
                divider: rgb(0xE0, 0xE0, 0xE0),
                editor_bg: rgb(0xFF, 0xFF, 0xFF),
                editor_text: rgb(0x1A, 0x1A, 0x1A),
                footer_bg: rgb(0xF9, 0xF9, 0xF9),
                hover_bg: rgb(0xE5, 0xE5, 0xE5),
                pressed_bg: rgb(0xD8, 0xD8, 0xD8),
                error_bg: rgb(0xFD, 0xE7, 0xE9),
                error_icon: rgb(0xC4, 0x2B, 0x1C),
                swatch_border: rgb(0x80, 0x80, 0x80),
            }
        }
    }
}

/// Whether Windows is set to dark mode for apps.
pub fn system_prefers_dark() -> bool {
    let mut value: u32 = 1;
    let mut size = size_of::<u32>() as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut c_void),
            Some(&mut size),
        )
    };
    // No value is the ordinary answer on a system that never changed the setting; any
    // other failure (wrong type, access denied) is not, and is recorded. Both read as light.
    if r.is_err() && r != ERROR_FILE_NOT_FOUND {
        crate::log::error("system_prefers_dark", windows::core::Error::from(r));
    }
    r.is_ok() && value == 0
}

/// What uxtheme's undocumented ordinal 135 is on a given build: its meaning changed in
/// 1903, and calling it with the other signature would pass the wrong argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AppModeApi {
    /// 1903 (18362) and later: SetPreferredAppMode(AppMode); 2 = ForceDark, 3 = ForceLight.
    PreferredAppMode,
    /// 1809 (17763): AllowDarkModeForApp(bool).
    AllowDarkModeForApp,
    /// Older, or unknown: the ordinals are not the functions this code means.
    None,
}

fn app_mode_api(build: u32) -> AppModeApi {
    match build {
        18362.. => AppModeApi::PreferredAppMode,
        17763.. => AppModeApi::AllowDarkModeForApp,
        _ => AppModeApi::None,
    }
}

/// The `DwmSetWindowAttribute` attribute that darkens the title bar on a given build, or
/// `None` before 1809 (17763), which has none. Insider build 18985 renumbered it from the
/// undocumented 19 to 20 (`DWMWA_USE_IMMERSIVE_DARK_MODE`, the first release with it 20H1, 19041);
/// 1809 to 1909 (17763 to 18363) only know 19 and fail on 20.
fn title_bar_dark_attribute(build: u32) -> Option<DWMWINDOWATTRIBUTE> {
    match build {
        18985.. => Some(DWMWA_USE_IMMERSIVE_DARK_MODE),
        17763.. => Some(DWMWINDOWATTRIBUTE(19)),
        _ => None,
    }
}

/// The Windows build number, read once for the process.
fn windows_build() -> Option<u32> {
    static BUILD: OnceLock<Option<u32>> = OnceLock::new();
    *BUILD.get_or_init(read_windows_build)
}

/// The Windows build number, from the registry (GetVersionEx's answer depends on the
/// manifest, and RtlGetVersion would need ntdll bindings for one number).
fn read_windows_build() -> Option<u32> {
    let mut buf = [0u16; 32];
    let mut size = size_of_val(&buf) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"),
            w!("CurrentBuildNumber"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if let Err(e) = r.ok() {
        crate::log::error("windows_build", &e);
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len]).parse().ok()
}

/// Ordinal 135, typed as what it is on the running build. The C++ declarations (as
/// reverse-engineered in ysc3839/win32-darkmode's `DarkMode.h`, which Notepad++ and others
/// follow) are `PreferredAppMode SetPreferredAppMode(PreferredAppMode)` (an `int`-sized
/// enum) and `bool AllowDarkModeForApp(bool)` (a one-byte C++ `bool`, which is Rust's
/// `bool` on the same ABI — not the four-byte Win32 `BOOL`).
#[derive(Clone, Copy)]
enum AppModeFn {
    /// 1903 and later: SetPreferredAppMode(AppMode) -> previous AppMode.
    PreferredAppMode(SetPreferredAppModeFn),
    /// 1809: AllowDarkModeForApp(bool) -> bool.
    AllowDarkModeForApp(AllowDarkModeForAppFn),
}

type SetPreferredAppModeFn = unsafe extern "system" fn(i32) -> i32;
type AllowDarkModeForAppFn = unsafe extern "system" fn(bool) -> bool;
type ProcAddress = unsafe extern "system" fn() -> isize;

/// uxtheme's dark-mode ordinals, resolved once for the process — only on builds where
/// they are known to be the functions they are called as.
struct DarkModeApi {
    /// 135: SetPreferredAppMode or AllowDarkModeForApp, as the build says.
    set_app_mode: Option<AppModeFn>,
    /// 136: void FlushMenuThemes().
    flush_menu_themes: Option<unsafe extern "system" fn()>,
    /// 133: bool AllowDarkModeForWindow(HWND, bool), C++ `bool` both ways.
    allow_for_window: Option<unsafe extern "system" fn(HWND, bool) -> bool>,
}

fn dark_mode_api() -> &'static DarkModeApi {
    static API: OnceLock<DarkModeApi> = OnceLock::new();
    API.get_or_init(|| {
        let build = windows_build();
        let app_mode = build.map_or(AppModeApi::None, app_mode_api);
        let none = DarkModeApi { set_app_mode: None, flush_menu_themes: None, allow_for_window: None };
        if app_mode == AppModeApi::None {
            let why = match build {
                Some(b) => format!("Windows build {b} predates 1809 (17763)"),
                None => "the Windows build number could not be read".to_owned(),
            };
            crate::log::error("dark_mode_api", format!("{why}; menus and scrollbars stay light"));
            return none;
        }
        // Never freed: the pointers are used for the life of the process.
        let module = match unsafe { LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) } {
            Ok(m) => m,
            Err(e) => {
                crate::log::error("dark_mode_api LoadLibraryExW", &e);
                return none;
            }
        };
        let ordinal = |n: u16| {
            let f = unsafe { GetProcAddress(module, PCSTR(n as usize as *const u8)) };
            if f.is_none() {
                crate::log::error("dark_mode_api", format!("uxtheme ordinal {n} is missing"));
            }
            f
        };
        // SAFETY: on the builds `app_mode_api` admits, each ordinal is transmuted to its own
        // signature on that build (see `AppModeFn` and the fields of `DarkModeApi`): 135 is
        // `int SetPreferredAppMode(int)` from 1903 and `bool AllowDarkModeForApp(bool)` in
        // 1809; 133 is `bool AllowDarkModeForWindow(HWND, bool)` and 136 is
        // `void FlushMenuThemes()` on both.
        unsafe {
            DarkModeApi {
                set_app_mode: ordinal(135).and_then(|f| match app_mode {
                    AppModeApi::PreferredAppMode => {
                        Some(AppModeFn::PreferredAppMode(std::mem::transmute::<ProcAddress, SetPreferredAppModeFn>(f)))
                    }
                    AppModeApi::AllowDarkModeForApp => Some(AppModeFn::AllowDarkModeForApp(std::mem::transmute::<
                        ProcAddress,
                        AllowDarkModeForAppFn,
                    >(f))),
                    AppModeApi::None => None,
                }),
                flush_menu_themes: ordinal(136).map(|f| std::mem::transmute(f)),
                allow_for_window: ordinal(133).map(|f| std::mem::transmute(f)),
            }
        }
    })
}

/// Makes popup menus, context menus and scrollbars of this process follow `dark`.
pub fn set_app_dark_mode(dark: bool) {
    let api = dark_mode_api();
    unsafe {
        // Both return the previous state, which nothing here needs.
        match api.set_app_mode {
            Some(AppModeFn::PreferredAppMode(set)) => {
                set(if dark { 2 } else { 3 });
            }
            Some(AppModeFn::AllowDarkModeForApp(allow)) => {
                allow(dark);
            }
            None => {}
        }
        if let Some(flush) = api.flush_menu_themes {
            flush();
        }
    }
}

pub fn allow_dark_for_window(hwnd: HWND, dark: bool) {
    if let Some(allow) = dark_mode_api().allow_for_window {
        // Returns whether it applied, which the window's own theme call then shows anyway.
        let _ = unsafe { allow(hwnd, dark) };
    }
}

pub fn set_title_bar_dark(hwnd: HWND, dark: bool) {
    // An unreadable build number tries the documented attribute, as before there was a choice.
    let Some(attribute) = windows_build().map_or(Some(DWMWA_USE_IMMERSIVE_DARK_MODE), title_bar_dark_attribute) else {
        return; // Before 1809 there is no dark title bar to ask for.
    };
    let value = BOOL::from(dark);
    let r = unsafe {
        DwmSetWindowAttribute(hwnd, attribute, &value as *const BOOL as *const c_void, size_of::<BOOL>() as u32)
    };
    crate::log::if_err("DwmSetWindowAttribute", r);
}

/// Explorer-style visual theme for a control, in the dark variant when `dark`.
pub fn set_control_theme(hwnd: HWND, dark: bool, dark_class: &str) {
    let class = HSTRING::from(if dark { dark_class } else { "Explorer" });
    allow_dark_for_window(hwnd, dark);
    unsafe {
        crate::log::if_err("SetWindowTheme", SetWindowTheme(hwnd, &class, None));
    }
}

/// Fills `rect` with `color`. Called many times on every paint, so a failure, which tends
/// to repeat on every paint after, is recorded once (`win::error_once`) for `what`, the
/// place filled: one place's failure (a DC of its own) does not hide another's.
///
/// A brush that cannot be created is the whole process running out of GDI objects, not
/// something about one place, so it is recorded once under a single key.
pub fn fill(hdc: HDC, rect: &RECT, color: COLORREF, what: &str) {
    unsafe {
        let brush = CreateSolidBrush(color);
        if brush.is_invalid() {
            crate::win::error_once("CreateSolidBrush", "fill", "no brush (out of GDI objects?)");
            return;
        }
        if FillRect(hdc, rect, brush) == 0 {
            crate::win::error_once("FillRect", what, windows::core::Error::from_thread());
        }
        // A brush not deleted is a GDI object leaked on every paint, until the process
        // runs out of them. Like a brush that cannot be created, it is about the process,
        // not the place filled: recorded once under the single key ("DeleteObject", "fill").
        if !DeleteObject(HGDIOBJ(brush.0)).as_bool() {
            crate::win::error_once("DeleteObject", "fill", "brush not deleted (GDI object leaked)");
        }
    }
}

/// Draws a one-pixel border around `rect` in `color`. Called on every owner-drawn paint,
/// so its failures are recorded once, like `fill`'s: a border not drawn under `what`, the
/// place framed; a brush not created or not deleted, being about the process, under the
/// single key "frame".
pub fn frame(hdc: HDC, rect: &RECT, color: COLORREF, what: &str) {
    unsafe {
        let brush = CreateSolidBrush(color);
        if brush.is_invalid() {
            crate::win::error_once("CreateSolidBrush", "frame", "no brush (out of GDI objects?)");
            return;
        }
        if FrameRect(hdc, rect, brush) == 0 {
            crate::win::error_once("FrameRect", what, windows::core::Error::from_thread());
        }
        if !DeleteObject(HGDIOBJ(brush.0)).as_bool() {
            crate::win::error_once("DeleteObject", "frame", "brush not deleted (GDI object leaked)");
        }
    }
}

/// Paints `hwnd`'s whole client area with `color`, for its `WM_ERASEBKGND` (`hdc` is
/// that message's wparam). Runs on every erase, so a failure is recorded once
/// (`win::error_once`) as `what`. A client area that cannot be read is left unpainted
/// rather than filled from a zeroed rectangle.
pub fn erase_background(hwnd: HWND, hdc: HDC, color: COLORREF, what: &str) {
    if let Some(rc) = crate::win::client_rect(hwnd, what) {
        fill(hdc, &rc, color, what);
    }
}

// ---- Menu bar painting (dark mode only) -------------------------------------------

const WM_UAHDRAWMENU: u32 = 0x0091;
const WM_UAHDRAWMENUITEM: u32 = 0x0092;

#[repr(C)]
struct UahMenu {
    hmenu: HMENU,
    hdc: HDC,
    flags: u32,
}

#[repr(C)]
struct UahMenuItem {
    position: i32,
    metrics: [u32; 8],
    popup_metrics: [u32; 5],
}

#[repr(C)]
struct UahDrawMenuItem {
    dis: DRAWITEMSTRUCT,
    um: UahMenu,
    umi: UahMenuItem,
}

fn menu_bar_rect_in_window(hwnd: HWND) -> windows::core::Result<RECT> {
    unsafe {
        let mut mbi = MENUBARINFO { cbSize: size_of::<MENUBARINFO>() as u32, ..Default::default() };
        GetMenuBarInfo(hwnd, OBJID_MENU, 0, &mut mbi)?;
        let mut win = RECT::default();
        GetWindowRect(hwnd, &mut win)?;
        let mut r = mbi.rcBar;
        r.left -= win.left;
        r.right -= win.left;
        r.top -= win.top;
        r.bottom -= win.top;
        Ok(r)
    }
}

/// The 1px line just above the client area, in window coordinates. An `Err` when any of
/// the three rectangles cannot be read: a line placed from a zeroed one would be painted
/// somewhere else in the frame.
fn menu_bar_bottom_line(hwnd: HWND) -> windows::core::Result<RECT> {
    unsafe {
        let mut client = RECT::default();
        GetClientRect(hwnd, &mut client)?;
        let mut origin = POINT { x: client.left, y: client.top };
        if !ClientToScreen(hwnd, &mut origin).as_bool() {
            return Err(windows::core::Error::new(E_FAIL, "ClientToScreen failed"));
        }
        let mut win = RECT::default();
        GetWindowRect(hwnd, &mut win)?;
        let top = origin.y - win.top;
        Ok(RECT { left: origin.x - win.left, top: top - 1, right: origin.x - win.left + client.right, bottom: top })
    }
}

/// Paints the menu bar in `palette` when it is dark. Returns `Some` when the message
/// was fully handled.
///
/// Every message here comes on each redraw of the bar or the frame, so a failure is
/// recorded once (`win::error_once`), not on every redraw.
pub fn handle_menu_bar_message(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    palette: &Palette,
    font: HFONT,
) -> Option<LRESULT> {
    if !palette.dark {
        return None;
    }
    unsafe {
        match msg {
            WM_UAHDRAWMENU => {
                // None: left to the default painting, as for any unhandled message.
                let um = crate::win::lparam_ref::<UahMenu>(lparam)?;
                match menu_bar_rect_in_window(hwnd) {
                    Ok(r) => {
                        fill(um.hdc, &r, palette.window_bg, "menu bar");
                        Some(LRESULT(0))
                    }
                    // Unpainted is worse than light: let the default painting draw it.
                    Err(e) => {
                        crate::win::error_once("menu_bar_rect", "menu bar", e);
                        None
                    }
                }
            }
            WM_UAHDRAWMENUITEM => {
                let item = crate::win::lparam_ref::<UahDrawMenuItem>(lparam)?;
                let mut buf = [0u16; 256];
                let mut mii = MENUITEMINFOW {
                    cbSize: size_of::<MENUITEMINFOW>() as u32,
                    fMask: MIIM_STRING,
                    dwTypeData: PWSTR(buf.as_mut_ptr()),
                    cch: (buf.len() - 1) as u32,
                    ..Default::default()
                };
                // Without its text the item would be painted as an empty box: like the
                // bar above, it is left to the default painting instead.
                if let Err(e) = GetMenuItemInfoW(item.um.hmenu, item.umi.position as u32, true, &mut mii) {
                    crate::win::error_once("GetMenuItemInfoW", "menu bar item", e);
                    return None;
                }
                let text_len = buf.iter().position(|&c| c == 0).unwrap_or(0);

                let state = item.dis.itemState.0;
                let bg =
                    if state & (ODS_HOTLIGHT.0 | ODS_SELECTED.0) != 0 { palette.hover_bg } else { palette.window_bg };
                let fg = if state & (ODS_INACTIVE.0 | ODS_GRAYED.0 | ODS_DISABLED.0) != 0 {
                    palette.subtle_text
                } else {
                    palette.text
                };
                let mut rc = item.dis.rcItem;
                fill(item.um.hdc, &rc, bg, "menu bar item");
                // A font that could not be selected (a null menu font) leaves the DC's
                // own: the text is still drawn, in the wrong face rather than not at all.
                // A null one is not logged again on every paint (`win::select_font`).
                let selected = crate::win::select_font(item.um.hdc, font, "menu bar item");
                SetBkMode(item.um.hdc, TRANSPARENT);
                SetTextColor(item.um.hdc, fg);
                let mut flags = DT_CENTER | DT_SINGLELINE | DT_VCENTER;
                if state & ODS_NOACCEL.0 != 0 {
                    flags |= DT_HIDEPREFIX;
                }
                crate::win::draw_text(item.um.hdc, &mut buf[..text_len], &mut rc, flags, "menu bar item");
                drop(selected);
                Some(LRESULT(0))
            }
            // The non-client painter draws a 1px light line under the menu bar that no
            // UAH message covers; paint over it after the default painting.
            WM_NCPAINT | WM_NCACTIVATE => {
                let result = DefWindowProcW(hwnd, msg, wparam, lparam);
                // Unplaced, the line is left as the default painting drew it.
                let line = match menu_bar_bottom_line(hwnd) {
                    Ok(line) => line,
                    Err(e) => {
                        crate::win::error_once("menu_bar_bottom_line", "menu bar bottom line", e);
                        return Some(result);
                    }
                };
                let hdc = GetWindowDC(Some(hwnd));
                if hdc.is_invalid() {
                    crate::win::error_once("GetWindowDC", "menu bar bottom line", "no DC to paint with");
                } else {
                    fill(hdc, &line, palette.window_bg, "menu bar bottom line");
                    if ReleaseDC(Some(hwnd), hdc) == 0 {
                        crate::win::error_once("ReleaseDC", "menu bar bottom line", "the window DC was not released");
                    }
                }
                Some(result)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dark_mode_ordinals_are_only_trusted_on_known_builds() {
        assert_eq!(app_mode_api(17762), AppModeApi::None);
        assert_eq!(app_mode_api(17763), AppModeApi::AllowDarkModeForApp); // 1809
        assert_eq!(app_mode_api(18361), AppModeApi::AllowDarkModeForApp);
        assert_eq!(app_mode_api(18362), AppModeApi::PreferredAppMode); // 1903
        assert_eq!(app_mode_api(26100), AppModeApi::PreferredAppMode);
        assert_eq!(app_mode_api(26300), AppModeApi::PreferredAppMode);
        assert_eq!(app_mode_api(u32::MAX), AppModeApi::PreferredAppMode); // no upper bound
    }

    #[test]
    fn a_menu_item_without_its_text_is_left_to_the_default_painting() {
        // No such menu: GetMenuItemInfoW fails, and the item must not be reported as
        // painted with only its background (an empty item on the bar).
        let item = UahDrawMenuItem {
            dis: DRAWITEMSTRUCT::default(),
            um: UahMenu { hmenu: HMENU(0x7FFF_0000 as *mut _), hdc: HDC::default(), flags: 0 },
            umi: UahMenuItem { position: 0, metrics: [0; 8], popup_metrics: [0; 5] },
        };
        let r = handle_menu_bar_message(
            HWND::default(),
            WM_UAHDRAWMENUITEM,
            WPARAM(0),
            LPARAM(&raw const item as isize),
            &Palette::new(true),
            HFONT::default(),
        );
        assert_eq!(r, None);
        // Painted again on every redraw of the bar: recorded once, not each time.
        assert!(crate::win::reported_once("GetMenuItemInfoW", "menu bar item"));
    }

    /// The bar of a window that is gone cannot be placed: left to the default painting,
    /// and recorded once rather than on every redraw of the bar.
    #[test]
    fn an_unplaced_menu_bar_is_left_to_the_default_painting() {
        let um = UahMenu { hmenu: HMENU::default(), hdc: HDC::default(), flags: 0 };
        let r = handle_menu_bar_message(
            HWND(0x7FFF_0000 as *mut _),
            WM_UAHDRAWMENU,
            WPARAM(0),
            LPARAM(&raw const um as isize),
            &Palette::new(true),
            HFONT::default(),
        );
        assert_eq!(r, None);
        assert!(crate::win::reported_once("menu_bar_rect", "menu bar"));
    }

    /// `fill` runs many times on every paint: a failure is recorded once, not each time,
    /// under the place it was filling for, so that one place's failure does not hide
    /// another's.
    #[test]
    fn a_fill_failure_is_recorded_once_per_place() {
        // No DC to fill: FillRect fails.
        let rect = RECT { left: 0, top: 0, right: 10, bottom: 10 };
        fill(HDC::default(), &rect, COLORREF(0), "first place");
        assert!(crate::win::reported_once("FillRect", "first place"));
        assert!(!crate::win::reported_once("FillRect", "second place"));
        fill(HDC::default(), &rect, COLORREF(0), "second place");
        assert!(crate::win::reported_once("FillRect", "second place"));
    }

    /// `frame` runs on every owner-drawn paint (the settings dialog's color swatch): a
    /// border that cannot be drawn is recorded once for its place, like `fill`.
    #[test]
    fn a_frame_failure_is_recorded_once_per_place() {
        // No DC to draw on: FrameRect fails.
        let rect = RECT { left: 0, top: 0, right: 10, bottom: 10 };
        frame(HDC::default(), &rect, COLORREF(0), "some swatch");
        assert!(crate::win::reported_once("FrameRect", "some swatch"));
        // The brush itself was created and deleted: nothing to record about it.
        assert!(!crate::win::reported_once("CreateSolidBrush", "frame"));
        assert!(!crate::win::reported_once("DeleteObject", "frame"));
    }

    /// A dialog's background is erased on every repaint: a client area that cannot be read
    /// is recorded once, not on each erase.
    #[test]
    fn an_unreadable_background_is_recorded_once() {
        let gone = HWND(0x7FFF_0000 as *mut _);
        erase_background(gone, HDC::default(), COLORREF(0), "some dialog background");
        assert!(crate::win::reported_once("GetClientRect", "some dialog background"));
        // Nothing is filled from the zeroed rectangle.
        assert!(!crate::win::reported_once("FillRect", "some dialog background"));
    }

    #[test]
    fn the_menu_bar_line_is_not_placed_for_a_window_that_is_gone() {
        let gone = HWND(0x7FFF_0000 as *mut _);
        assert!(menu_bar_bottom_line(gone).is_err());
    }

    #[test]
    fn title_bar_attribute_follows_the_build() {
        assert_eq!(title_bar_dark_attribute(17762), None);
        assert_eq!(title_bar_dark_attribute(17763), Some(DWMWINDOWATTRIBUTE(19))); // 1809
        assert_eq!(title_bar_dark_attribute(18362), Some(DWMWINDOWATTRIBUTE(19))); // 1903
        assert_eq!(title_bar_dark_attribute(18363), Some(DWMWINDOWATTRIBUTE(19))); // 1909
        assert_eq!(title_bar_dark_attribute(18984), Some(DWMWINDOWATTRIBUTE(19)));
        assert_eq!(title_bar_dark_attribute(18985), Some(DWMWINDOWATTRIBUTE(20)));
        assert_eq!(title_bar_dark_attribute(19041), Some(DWMWINDOWATTRIBUTE(20))); // 20H1
        assert_eq!(title_bar_dark_attribute(26300), Some(DWMWA_USE_IMMERSIVE_DARK_MODE));
        assert_eq!(title_bar_dark_attribute(u32::MAX), Some(DWMWA_USE_IMMERSIVE_DARK_MODE));
    }
}
