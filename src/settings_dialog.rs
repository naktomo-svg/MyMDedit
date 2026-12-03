//! The 設定 dialog: a hand-built modal window of standard controls.

use std::cell::{Cell, RefCell};

use windows::Win32::Foundation::{COLORREF, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, COLOR_WINDOW, CreateSolidBrush, DeleteObject, EndPaint, FrameRect, HBRUSH, HDC, HFONT, HGDIOBJ,
    PAINTSTRUCT, SetBkColor, SetTextColor,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, UDM_SETBUDDY, UDM_SETPOS32, UDM_SETRANGE32, UDS_ALIGNRIGHT, UDS_ARROWKEYS, UDS_NOTHOUSANDS,
    UDS_SETBUDDYINT,
};
use windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetActiveWindow, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HRESULT, HSTRING, PCWSTR, w};

use crate::dialogs::{
    CustomColors, choose_color, custom_color_slots, custom_colors_to_save, format_hex_color, parse_hex_color,
};
use crate::log;
use crate::settings::{AppSettings, Theme, limits};
use crate::theme::{Palette, fill, set_control_theme};
use crate::win::{
    DIALOG_EX_STYLE, DIALOG_STYLE, ID_CANCEL, ID_OK, WindowData, message_font, scale, send, wide, window_text,
};

/// The crate defines this only under `Win32_System_SystemServices`, a feature enabled for
/// nothing else.
const SS_OWNERDRAW: u32 = 0x000D;
const IDC_THEME: i32 = 10;
const IDC_EDITOR_FONT: i32 = 11;
const IDC_EDITOR_SIZE: i32 = 12;
const IDC_EDITOR_SIZE_UD: i32 = 13;
const IDC_PREVIEW_FONT: i32 = 14;
const IDC_PREVIEW_SIZE: i32 = 15;
const IDC_PREVIEW_SIZE_UD: i32 = 16;
const IDC_BG_CHECK: i32 = 17;
const IDC_BG_BUTTON: i32 = 18;
const IDC_SWATCH: i32 = 19;
const IDC_TABLE_HEADER: i32 = 20;
const IDC_TABLE_STRIPE: i32 = 21;

/// The theme combo box's items, in order: both directions read this one table.
const THEMES: [(Theme, &str); 3] =
    [(Theme::System, "システムの既定"), (Theme::Light, "ライト"), (Theme::Dark, "ダーク")];

/// What the dialog edits. Applied onto the settings as of the moment 保存 was pressed
/// (see [`DialogEdits::apply`]), not as of when the dialog opened: the color dialog
/// reached from 「色を選択」 persists custom colors while this dialog is still open.
pub struct DialogEdits {
    theme: Theme,
    /// `None` when the field was left empty.
    editor_font: Option<String>,
    editor_size: Option<f64>,
    preview_font: Option<String>,
    preview_size: Option<f64>,
    background: Option<String>,
    table_header: bool,
    table_striping: bool,
}

impl DialogEdits {
    pub fn apply(self, current: &AppSettings) -> AppSettings {
        AppSettings {
            theme: self.theme,
            // A field left empty falls back to that setting's own previous value (text that
            // cannot be used never gets here: `RawFields::read` refuses it); out-of-range
            // sizes are clamped.
            editor_font_family: self.editor_font.unwrap_or_else(|| current.editor_font_family.clone()),
            editor_font_size: self.editor_size.map_or(current.editor_font_size, limits::clamp_font_size),
            preview_font_family: self.preview_font.unwrap_or_else(|| current.preview_font_family.clone()),
            preview_font_size: self.preview_size.map_or(current.preview_font_size, limits::clamp_font_size),
            preview_background_color: self.background,
            table_header_gray_background: self.table_header,
            table_row_striping: self.table_striping,
            ..current.clone()
        }
    }
}

impl Drop for DlgState {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(self.bg_brush.0));
            let _ = DeleteObject(HGDIOBJ(self.field_brush.0));
        }
    }
}

/// The dialog's regular and bold fonts at one DPI. Deleted on every exit path, including
/// the early `?` returns, and when a DPI change replaces them.
struct Fonts(HFONT, HFONT);

impl Fonts {
    fn at(dpi: u32) -> Self {
        Fonts(message_font(dpi, false), message_font(dpi, true))
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        crate::win::delete_font(self.0);
        crate::win::delete_font(self.1);
    }
}

/// Where a control goes, in DIPs, so that it can be placed again at another DPI.
#[derive(Clone, Copy)]
struct Placed {
    hwnd: HWND,
    /// x, y, width, height.
    rect: (i32, i32, i32, i32),
    bold: bool,
    /// For an up-down control: the edit it sits beside, which places it (and narrows the
    /// edit) when attached; `rect` is unused.
    buddy: Option<HWND>,
}

struct DlgState {
    palette: Palette,
    done: Cell<bool>,
    result: RefCell<Option<DialogEdits>>,
    bg_color: Cell<COLORREF>,
    custom: RefCell<CustomColors>,
    on_custom_colors: Box<dyn Fn(Vec<String>)>,
    bg_brush: HBRUSH,
    field_brush: HBRUSH,
    /// Every control, in creation order (a buddy edit before its up-down).
    layout: RefCell<Vec<Placed>>,
    /// The client area's size in DIPs.
    client: Cell<(i32, i32)>,
    /// The fonts the controls use now; `None` until the dialog is built.
    fonts: RefCell<Option<Fonts>>,
}

/// Moves and resizes every control for `dpi` and gives it `fonts`: what `WM_DPICHANGED`
/// does, as the controls of a hand-built window are not scaled by the system. Called with
/// no borrow of the state held.
fn place(controls: &[Placed], dpi: u32, fonts: &Fonts) {
    let s = |v: i32| scale(v, dpi);
    let font = |p: &Placed| if p.bold { fonts.1 } else { fonts.0 };
    for p in controls.iter().filter(|p| p.buddy.is_none()) {
        let (x, y, cx, cy) = p.rect;
        unsafe {
            log::if_err(
                "SettingsDialog place",
                SetWindowPos(p.hwnd, None, s(x), s(y), s(cx), s(cy), SWP_NOZORDER | SWP_NOACTIVATE),
            );
        }
        send(p.hwnd, WM_SETFONT, font(p).0 as usize, 1);
    }
    for p in controls {
        if let Some(buddy) = p.buddy {
            send(p.hwnd, WM_SETFONT, font(p).0 as usize, 1);
            // Attaching again puts the up-down beside the moved edit and narrows the edit
            // to make room; UDS_SETBUDDYINT also rewrites the edit's text as an integer on
            // attach, so the text (perhaps a fractional size, perhaps mid-edit) is put back.
            let text = wide(&window_text(buddy));
            send(p.hwnd, UDM_SETBUDDY, buddy.0 as usize, 0);
            send(buddy, WM_SETTEXT, 0, text.as_ptr() as isize);
        }
    }
}

/// The outer window size whose client area is `client` DIPs at `dpi`.
fn window_size(client: (i32, i32), dpi: u32) -> (i32, i32) {
    let mut rc = RECT { left: 0, top: 0, right: scale(client.0, dpi), bottom: scale(client.1, dpi) };
    unsafe {
        log::if_err(
            "AdjustWindowRectExForDpi",
            AdjustWindowRectExForDpi(&mut rc, DIALOG_STYLE, false, DIALOG_EX_STYLE, dpi),
        );
    }
    (rc.right - rc.left, rc.bottom - rc.top)
}

fn item(dlg: HWND, id: i32) -> HWND {
    unsafe { GetDlgItem(Some(dlg), id).unwrap_or_default() }
}

fn checked(dlg: HWND, id: i32) -> bool {
    send(item(dlg, id), BM_GETCHECK, 0, 0) == 1
}

/// A field whose text cannot be used: 保存 is refused and the field focused, rather than
/// quietly keeping the previous value as if the user had typed nothing.
#[derive(Debug, PartialEq)]
struct InvalidField;

/// A size field: `Ok(None)` when empty (the previous value is kept), the number otherwise.
/// Full-width digits, period and minus count as their ASCII forms, as an IME left on
/// types them; out-of-range numbers are clamped later, by `apply`.
fn parse_size(text: &str) -> Result<Option<f64>, InvalidField> {
    let text: String = text
        .trim()
        .chars()
        .map(|c| match c {
            '０'..='９' => char::from_u32(c as u32 - '０' as u32 + '0' as u32).unwrap_or(c),
            '．' => '.',
            '－' | '−' => '-',
            c => c,
        })
        .collect();
    if text.is_empty() {
        return Ok(None);
    }
    // `parse` alone would take "inf" and "NaN".
    if !text.bytes().all(|b| b.is_ascii_digit() || b == b'.' || b == b'-') {
        return Err(InvalidField);
    }
    text.parse::<f64>().ok().filter(|v| v.is_finite()).map(Some).ok_or(InvalidField)
}

/// A font field: `Ok(None)` when empty (the previous value is kept), otherwise the name if
/// it passes the same check as a loaded one (`settings::is_valid_font_family`).
fn parse_font(text: &str) -> Result<Option<String>, InvalidField> {
    let text = text.trim();
    if text.is_empty() {
        Ok(None)
    } else if crate::settings::is_valid_font_family(text) {
        Ok(Some(text.to_string()))
    } else {
        Err(InvalidField)
    }
}

/// Which control holds unusable text, and what the user is told about it.
#[derive(Debug)]
struct FieldError {
    id: i32,
    message: &'static str,
}

/// The dialog's fields as read from its controls, before they are checked.
struct RawFields {
    theme: Theme,
    editor_font: String,
    editor_size: String,
    preview_font: String,
    preview_size: String,
    background: Option<String>,
    table_header: bool,
    table_striping: bool,
}

const SIZE_MESSAGE: &str = "サイズを数値として読めませんでした。数値を入力してください(全角の数字も使えます。8 より小さい値は 8 に、48 より大きい値は 48 にします)。";
const FONT_MESSAGE: &str = "このフォント名は使えません。名前はカンマで区切り、1つの名前は31文字(絵文字などは2文字と数える)以内にしてください。名前全体を \" か ' で囲むことはできますが、それ以外に記号 \" ' \\ ; { } < > は使えません。";

impl RawFields {
    /// The edits, or the first field (in tab order) that cannot be used.
    fn read(self) -> Result<DialogEdits, FieldError> {
        let font = |text: &str, id| parse_font(text).map_err(|_| FieldError { id, message: FONT_MESSAGE });
        let size = |text: &str, id| parse_size(text).map_err(|_| FieldError { id, message: SIZE_MESSAGE });
        Ok(DialogEdits {
            theme: self.theme,
            editor_font: font(&self.editor_font, IDC_EDITOR_FONT)?,
            editor_size: size(&self.editor_size, IDC_EDITOR_SIZE)?,
            preview_font: font(&self.preview_font, IDC_PREVIEW_FONT)?,
            preview_size: size(&self.preview_size, IDC_PREVIEW_SIZE)?,
            background: self.background,
            table_header: self.table_header,
            table_striping: self.table_striping,
        })
    }
}

fn format_size(v: f64) -> String {
    if v.fract() == 0.0 { format!("{}", v as i64) } else { format!("{v}") }
}

pub fn show(
    owner: HWND,
    current: &AppSettings,
    fonts: &[String],
    palette: Palette,
    on_custom_colors: Box<dyn Fn(Vec<String>)>,
) -> windows::core::Result<Option<DialogEdits>> {
    let custom = custom_color_slots(&current.custom_colors);
    let state = Box::new(DlgState {
        palette,
        done: Cell::new(false),
        result: RefCell::new(None),
        bg_color: Cell::new(
            current
                .preview_background_color
                .as_deref()
                .and_then(parse_hex_color)
                .unwrap_or(crate::win::rgb(255, 255, 255)),
        ),
        custom: RefCell::new(custom),
        on_custom_colors,
        bg_brush: unsafe { CreateSolidBrush(palette.window_bg) },
        field_brush: unsafe { CreateSolidBrush(palette.editor_bg) },
        layout: RefCell::new(Vec::new()),
        client: Cell::new((420, 560)),
        fonts: RefCell::new(None),
    });

    let dpi = crate::win::dpi_of(owner);
    let s = |v: i32| scale(v, dpi);
    let dlg_fonts = Fonts::at(dpi);
    let (ui_font, bold_font) = (dlg_fonts.0, dlg_fonts.1);

    let hwnd = unsafe {
        let instance = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: w!("MyMDeditSettingsDialog"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as usize as *mut _),
            ..Default::default()
        };
        // Registered on first use; every later call fails with "already exists", which is
        // fine. Any other failure is the real reason CreateWindowExW would then fail with.
        if RegisterClassW(&wc) == 0 {
            let e = windows::core::Error::from_thread();
            if e.code() != HRESULT::from_win32(ERROR_CLASS_ALREADY_EXISTS.0) {
                log::error("SettingsDialog RegisterClassW", &e);
                return Err(e);
            }
        }

        let mut outer = RECT { left: 0, top: 0, right: s(420), bottom: s(560) };
        crate::log::if_err(
            "AdjustWindowRectExForDpi",
            AdjustWindowRectExForDpi(&mut outer, DIALOG_STYLE, false, DIALOG_EX_STYLE, dpi),
        );
        let (w, h) = (outer.right - outer.left, outer.bottom - outer.top);
        let (x, y) = crate::win::centered_over(owner, w, h);

        CreateWindowExW(
            DIALOG_EX_STYLE,
            w!("MyMDeditSettingsDialog"),
            w!("設定"),
            DIALOG_STYLE,
            x,
            y,
            w,
            h,
            Some(owner),
            None,
            Some(instance.into()),
            None,
        )?
    };
    // Cleared again before the state is freed, on every way out of this function.
    let state = WindowData::attach(hwnd, state);
    // Owned by the state from here: deleted after the window, and replaceable on a DPI
    // change.
    *state.fonts.borrow_mut() = Some(dlg_fonts);
    crate::theme::set_title_bar_dark(hwnd, palette.dark);

    // ---- controls ----
    // The first control that could not be created. A missing control reads back as an
    // empty font name, システムの既定 and unchecked boxes, which 保存 would then store; so
    // a dialog missing any is not shown at all.
    let failed: RefCell<Option<windows::core::Error>> = RefCell::new(None);
    // Each control's DIP rectangle, for placing it again when the DPI changes.
    let placed: RefCell<Vec<Placed>> = RefCell::new(Vec::new());
    let make =
        |class: PCWSTR, text: &str, style: u32, ex: u32, id: i32, x: i32, y: i32, cx: i32, cy: i32, f: HFONT| -> HWND {
            let text = HSTRING::from(text);
            unsafe {
                let created = CreateWindowExW(
                    WINDOW_EX_STYLE(ex),
                    class,
                    &text,
                    WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
                    s(x),
                    s(y),
                    s(cx),
                    s(cy),
                    Some(hwnd),
                    Some(HMENU(id as isize as *mut _)),
                    None,
                    None,
                );
                let h = created.unwrap_or_else(|e| {
                    failed.borrow_mut().get_or_insert(e);
                    HWND::default()
                });
                send(h, WM_SETFONT, f.0 as usize, 1);
                placed.borrow_mut().push(Placed { hwnd: h, rect: (x, y, cx, cy), bold: f == bold_font, buddy: None });
                h
            }
        };
    let label = |text: &str, x: i32, y: i32, cx: i32, bold: bool| {
        make(w!("STATIC"), text, 0, 0, -1, x, y, cx, 20, if bold { bold_font } else { ui_font })
    };
    let tab = WS_TABSTOP.0;
    let left = 20;
    let full = 380;
    let mut y = 16;

    label("テーマ", left, y, full, true);
    y += 22;
    let theme = make(
        w!("COMBOBOX"),
        "",
        tab | CBS_DROPDOWNLIST as u32 | WS_VSCROLL.0,
        0,
        IDC_THEME,
        left,
        y,
        full,
        200,
        ui_font,
    );
    for (_, t) in THEMES {
        let t = wide(t);
        send(theme, CB_ADDSTRING, 0, t.as_ptr() as isize);
    }
    send(theme, CB_SETCURSEL, THEMES.iter().position(|(t, _)| *t == current.theme).unwrap_or(0), 0);
    y += 30 + 14;

    let font_section =
        |title: &str, (font_id, size_id, updown_id): (i32, i32, i32), family: &str, size: f64, y: &mut i32| {
            label(title, left, *y, full, true);
            *y += 22;
            let combo = make(
                w!("COMBOBOX"),
                "",
                tab | (CBS_DROPDOWN | CBS_AUTOHSCROLL) as u32 | WS_VSCROLL.0,
                0,
                font_id,
                left,
                *y,
                full,
                300,
                ui_font,
            );
            for f in fonts {
                let f = wide(f);
                send(combo, CB_ADDSTRING, 0, f.as_ptr() as isize);
            }
            let family_w = wide(family);
            send(combo, WM_SETTEXT, 0, family_w.as_ptr() as isize);
            *y += 32;
            label("サイズ", left, *y + 3, 50, false);
            let edit = make(
                w!("EDIT"),
                &format_size(size),
                tab | ES_AUTOHSCROLL as u32,
                WS_EX_CLIENTEDGE.0,
                size_id,
                left + 56,
                *y,
                80,
                24,
                ui_font,
            );
            let updown = make(
                w!("msctls_updown32"),
                "",
                UDS_SETBUDDYINT | UDS_ALIGNRIGHT | UDS_ARROWKEYS | UDS_NOTHOUSANDS,
                0,
                updown_id,
                0,
                0,
                0,
                0,
                ui_font,
            );
            if let Some(p) = placed.borrow_mut().last_mut() {
                p.buddy = Some(edit);
            }
            send(updown, UDM_SETBUDDY, edit.0 as usize, 0);
            send(updown, UDM_SETRANGE32, limits::MIN_FONT_SIZE as usize, limits::MAX_FONT_SIZE as isize);
            send(updown, UDM_SETPOS32, 0, size.round() as isize);
            // Set after attaching: UDS_SETBUDDYINT rewrites the buddy as an integer on
            // attach, which would round a fractional size loaded from settings.
            let text = wide(&format_size(size));
            send(edit, WM_SETTEXT, 0, text.as_ptr() as isize);
            *y += 24 + 18;
            (combo, edit, updown)
        };
    let (efont, esize, eud) = font_section(
        "エディタのフォント",
        (IDC_EDITOR_FONT, IDC_EDITOR_SIZE, IDC_EDITOR_SIZE_UD),
        &current.editor_font_family,
        current.editor_font_size,
        &mut y,
    );
    let (pfont, psize, pud) = font_section(
        "プレビューのフォント",
        (IDC_PREVIEW_FONT, IDC_PREVIEW_SIZE, IDC_PREVIEW_SIZE_UD),
        &current.preview_font_family,
        current.preview_font_size,
        &mut y,
    );

    label("プレビュー背景色", left, y, full, true);
    y += 22;
    let bg_check = make(
        w!("BUTTON"),
        "背景色をカスタマイズする",
        tab | BS_AUTOCHECKBOX as u32,
        0,
        IDC_BG_CHECK,
        left,
        y,
        full,
        22,
        ui_font,
    );
    let use_bg = current.preview_background_color.is_some();
    send(bg_check, BM_SETCHECK, use_bg as usize, 0);
    y += 26;
    let bg_button =
        make(w!("BUTTON"), "色を選択", tab | BS_PUSHBUTTON as u32, 0, IDC_BG_BUTTON, left, y, 100, 28, ui_font);
    unsafe {
        let _ = EnableWindow(bg_button, use_bg);
    }
    make(w!("STATIC"), "", SS_OWNERDRAW, 0, IDC_SWATCH, left + 110, y, 28, 28, ui_font);
    y += 28 + 18;

    label("表(テーブル)", left, y, full, true);
    y += 22;
    let header = make(
        w!("BUTTON"),
        "ヘッダー行をグレー背景にする",
        tab | BS_AUTOCHECKBOX as u32,
        0,
        IDC_TABLE_HEADER,
        left,
        y,
        full,
        22,
        ui_font,
    );
    send(header, BM_SETCHECK, current.table_header_gray_background as usize, 0);
    y += 26;
    let stripe = make(
        w!("BUTTON"),
        "データ行を1行おきにグレー背景にする(縞模様)",
        tab | BS_AUTOCHECKBOX as u32,
        0,
        IDC_TABLE_STRIPE,
        left,
        y,
        full,
        22,
        ui_font,
    );
    send(stripe, BM_SETCHECK, current.table_row_striping as usize, 0);
    y += 26 + 22;

    let ok = make(w!("BUTTON"), "保存", tab | BS_DEFPUSHBUTTON as u32, 0, ID_OK, left + full - 200, y, 96, 30, ui_font);
    let cancel = make(
        w!("BUTTON"),
        "キャンセル",
        tab | BS_PUSHBUTTON as u32,
        0,
        ID_CANCEL,
        left + full - 96,
        y,
        96,
        30,
        ui_font,
    );
    y += 30 + 18;

    if let Some(e) = failed.take() {
        unsafe {
            log::if_err("SettingsDialog DestroyWindow", DestroyWindow(hwnd));
        }
        return Err(e);
    }

    // Theme the controls.
    for h in [theme, efont, pfont] {
        set_control_theme(h, palette.dark, "DarkMode_CFD");
    }
    for h in [bg_button, ok, cancel, eud, pud] {
        set_control_theme(h, palette.dark, "DarkMode_Explorer");
    }
    for h in [esize, psize] {
        set_control_theme(h, palette.dark, "DarkMode_CFD");
    }
    if palette.dark {
        // A visual-styled checkbox draws its label in the theme's (black) text color and
        // ignores WM_CTLCOLORBTN; unthemed, it honours the color we hand it.
        for h in [bg_check, header, stripe] {
            unsafe {
                crate::log::if_err("SetWindowTheme", windows::Win32::UI::Controls::SetWindowTheme(h, w!(""), w!("")));
            }
        }
    }

    *state.layout.borrow_mut() = placed.take();
    state.client.set((420, y));

    // Fit the window to the content.
    unsafe {
        let (w, h) = window_size(state.client.get(), dpi);
        crate::log::if_err("SetWindowPos", SetWindowPos(hwnd, None, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER));
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetFocus(Some(theme));
    }

    // ---- modal loop ----
    unsafe {
        let _ = EnableWindow(owner, false);
        let mut msg = MSG::default();
        // Set when the loop could not go on: told to the caller rather than passed off as
        // キャンセル.
        let mut loop_error = None;
        while !state.done.get() {
            match GetMessageW(&mut msg, None, 0, 0).0 {
                0 => {
                    // Re-post WM_QUIT so the main loop sees it too.
                    PostQuitMessage(msg.wParam.0 as i32);
                    break;
                }
                -1 => {
                    loop_error = Some(windows::core::Error::from_thread());
                    break;
                }
                _ => {
                    if !IsDialogMessageW(hwnd, &msg).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
        }
        let _ = EnableWindow(owner, true);
        let _ = SetActiveWindow(owner);
        crate::log::if_err("DestroyWindow", DestroyWindow(hwnd));
        if let Some(e) = loop_error {
            return Err(e);
        }
    }
    Ok(state.result.borrow_mut().take())
}

fn collect(dlg: HWND, state: &DlgState) -> Result<DialogEdits, FieldError> {
    let index = usize::try_from(send(item(dlg, IDC_THEME), CB_GETCURSEL, 0, 0)).ok();
    let theme = index.and_then(|i| THEMES.get(i)).map_or(Theme::System, |(t, _)| *t);
    let text = |id| window_text(item(dlg, id));
    RawFields {
        theme,
        editor_font: text(IDC_EDITOR_FONT),
        editor_size: text(IDC_EDITOR_SIZE),
        preview_font: text(IDC_PREVIEW_FONT),
        preview_size: text(IDC_PREVIEW_SIZE),
        background: checked(dlg, IDC_BG_CHECK).then(|| format_hex_color(state.bg_color.get())),
        table_header: checked(dlg, IDC_TABLE_HEADER),
        table_striping: checked(dlg, IDC_TABLE_STRIPE),
    }
    .read()
}

/// Tells the user why 保存 did nothing, then puts them in the field with its text
/// selected. Called with no borrow of the state held: the message box is modal.
fn refuse(dlg: HWND, error: &FieldError) {
    crate::win::message_box(Some(dlg), error.message, MB_OK | MB_ICONWARNING);
    let field = item(dlg, error.id);
    unsafe {
        let _ = SetFocus(Some(field));
    }
    if matches!(error.id, IDC_EDITOR_FONT | IDC_PREVIEW_FONT) {
        // A combo box's edit part: (start, end) packed in lparam; -1 is "to the end".
        send(field, CB_SETEDITSEL, 0, 0xFFFF_0000);
    } else {
        send(field, windows::Win32::UI::Controls::EM_SETSEL, 0, -1);
    }
}

/// The custom colors to save once the color dialog closed, if any: only when it was shown
/// (`shown`: `choose_color` answered `Ok`, for OK and キャンセル alike) and left the palette
/// different. Anything else would be a settings write — up to the lock wait on the UI
/// thread, and a second error after "could not open" — that changes nothing.
fn custom_colors_to_persist(before: &CustomColors, after: &CustomColors, shown: bool) -> Option<Vec<String>> {
    (shown && before != after).then(|| custom_colors_to_save(after))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const DlgState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let state = unsafe { &*ptr };
    let p = &state.palette;
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as i32;
            match id {
                ID_OK => match collect(hwnd, state) {
                    Ok(edits) => {
                        *state.result.borrow_mut() = Some(edits);
                        state.done.set(true);
                    }
                    // The dialog stays open on the field to fix.
                    Err(e) => refuse(hwnd, &e),
                },
                ID_CANCEL => state.done.set(true),
                IDC_BG_CHECK => unsafe {
                    let _ = EnableWindow(item(hwnd, IDC_BG_BUTTON), checked(hwnd, IDC_BG_CHECK));
                },
                IDC_BG_BUTTON => {
                    let before = *state.custom.borrow();
                    let mut custom = before;
                    let chosen = choose_color(hwnd, state.bg_color.get(), &mut custom);
                    *state.custom.borrow_mut() = custom;
                    // Persisted the moment the color dialog closes, OK or キャンセル and
                    // whatever the outcome of this dialog — matching the native dialog
                    // keeping its palette; but only when the palette changed.
                    if let Some(colors) = custom_colors_to_persist(&before, &custom, chosen.is_ok()) {
                        (state.on_custom_colors)(colors);
                    }
                    let chosen = match chosen {
                        Ok(c) => c,
                        Err(e) => {
                            log::error("choose_color", &e);
                            crate::win::message_box(
                                Some(hwnd),
                                "色の選択画面を開けませんでした。",
                                MB_OK | MB_ICONERROR,
                            );
                            None
                        }
                    };
                    if let Some(c) = chosen {
                        state.bg_color.set(c);
                        unsafe {
                            let _ =
                                windows::Win32::Graphics::Gdi::InvalidateRect(Some(item(hwnd, IDC_SWATCH)), None, true);
                        }
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            // Moved to a monitor of another DPI: a hand-built window's controls and fonts
            // are not scaled by the system. Keep the top-left the system suggests, size the
            // frame for the content at the new DPI, then place the controls again.
            let dpi = u32::from(crate::win::hiword(wparam.0));
            let Some(suggested) = (unsafe { crate::win::lparam_ref::<RECT>(lparam) }).copied() else {
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            };
            let new_fonts = Fonts::at(dpi);
            // Copied out: placing sends messages that come back to this procedure.
            let controls = state.layout.borrow().clone();
            let (w, h) = window_size(state.client.get(), dpi);
            unsafe {
                log::if_err(
                    "SettingsDialog DPI SetWindowPos",
                    SetWindowPos(hwnd, None, suggested.left, suggested.top, w, h, SWP_NOZORDER | SWP_NOACTIVATE),
                );
            }
            place(&controls, dpi, &new_fonts);
            // The old fonts are deleted only now that no control uses them.
            let old = state.fonts.replace(Some(new_fonts));
            drop(old);
            LRESULT(0)
        }
        DM_GETDEFID => LRESULT(((DC_HASDEFID as isize) << 16) | ID_OK as isize),
        WM_CLOSE => {
            state.done.set(true);
            LRESULT(0)
        }
        WM_ERASEBKGND => {
            let mut rc = RECT::default();
            unsafe {
                crate::log::if_err("GetClientRect", GetClientRect(hwnd, &mut rc));
            }
            fill(HDC(wparam.0 as *mut _), &rc, p.window_bg);
            LRESULT(1)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => unsafe {
            let hdc = HDC(wparam.0 as *mut _);
            SetTextColor(hdc, p.text);
            SetBkColor(hdc, p.window_bg);
            LRESULT(state.bg_brush.0 as isize)
        },
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => unsafe {
            let hdc = HDC(wparam.0 as *mut _);
            SetTextColor(hdc, p.editor_text);
            SetBkColor(hdc, p.editor_bg);
            LRESULT(state.field_brush.0 as isize)
        },
        WM_DRAWITEM => {
            let Some(dis) = (unsafe { crate::win::lparam_ref::<DRAWITEMSTRUCT>(lparam) }) else {
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            };
            if dis.CtlID == IDC_SWATCH as u32 {
                fill(dis.hDC, &dis.rcItem, state.bg_color.get());
                unsafe {
                    let border = CreateSolidBrush(p.swatch_border);
                    FrameRect(dis.hDC, &dis.rcItem, border);
                    let _ = DeleteObject(HGDIOBJ(border.0));
                }
            }
            LRESULT(1)
        }
        WM_PAINT => unsafe {
            let mut ps = PAINTSTRUCT::default();
            BeginPaint(hwnd, &mut ps);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        },
        WM_NCDESTROY => unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_size_falls_back_to_previous_value_and_clamps() {
        let current = AppSettings::default();
        let edits = DialogEdits {
            theme: Theme::Dark,
            editor_font: Some("Consolas".into()),
            editor_size: None,
            preview_font: Some("Meiryo".into()),
            preview_size: Some(100.0),
            background: Some("#112233".into()),
            table_header: true,
            table_striping: false,
        };
        let s = edits.apply(&AppSettings { recent_folders: vec!["C:\\x".into()], ..current.clone() });
        assert_eq!(s.editor_font_size, current.editor_font_size);
        assert_eq!(s.preview_font_size, 48.0);
        assert_eq!(s.recent_folders, vec!["C:\\x"]);
        assert_eq!(s.theme, Theme::Dark);
        assert_eq!(s.editor_font_family, "Consolas");
    }

    #[test]
    fn sizes_typed_in_full_width_are_read() {
        assert_eq!(parse_size("１４"), Ok(Some(14.0)));
        assert_eq!(parse_size("１２．５"), Ok(Some(12.5)));
        assert_eq!(parse_size(" 12.5 "), Ok(Some(12.5)));
        // Negative sizes are read (and clamped to the minimum by `apply`), whichever minus.
        assert_eq!(parse_size("－３"), Ok(Some(-3.0)));
        assert_eq!(parse_size("−３"), Ok(Some(-3.0)));
        assert_eq!(parse_size("　"), Ok(None), "an ideographic space is still empty");
        assert_eq!(parse_size(""), Ok(None));
    }

    #[test]
    fn a_size_that_is_not_a_number_is_refused_not_dropped() {
        for bad in ["abc", "inf", "NaN", "1e999", "１４px", "1,5"] {
            assert_eq!(parse_size(bad), Err(InvalidField), "{bad:?}");
        }
    }

    #[test]
    fn font_names_go_through_the_settings_check() {
        assert_eq!(parse_font("  Meiryo UI "), Ok(Some("Meiryo UI".to_string())));
        assert_eq!(parse_font("'Yu Gothic UI', serif"), Ok(Some("'Yu Gothic UI', serif".to_string())));
        assert_eq!(parse_font("A'B"), Err(InvalidField));
        assert_eq!(parse_font(" "), Ok(None));
        assert_eq!(parse_font("a; } body {"), Err(InvalidField));
        assert_eq!(parse_font(&"a".repeat(limits::MAX_FONT_FACE_LEN + 1)), Err(InvalidField));
    }

    #[test]
    fn the_first_bad_field_is_named() {
        let raw = |editor_size: &str, preview_font: &str| RawFields {
            theme: Theme::Dark,
            editor_font: "Consolas".into(),
            editor_size: editor_size.into(),
            preview_font: preview_font.into(),
            preview_size: "16".into(),
            background: None,
            table_header: false,
            table_striping: true,
        };
        let edits = raw("１８", "Meiryo").read().unwrap();
        assert_eq!(edits.editor_size, Some(18.0));
        assert_eq!(edits.preview_font.as_deref(), Some("Meiryo"));
        assert!(edits.table_striping);
        assert_eq!(raw("abc", "a{").read().err().map(|e| e.id), Some(IDC_EDITOR_SIZE));
        assert_eq!(raw("12", "a{").read().err().map(|e| e.id), Some(IDC_PREVIEW_FONT));
    }

    #[test]
    fn custom_colors_are_saved_only_when_changed_by_a_dialog_that_was_shown() {
        let before = custom_color_slots(&["#112233".to_string()]);
        let mut after = before;
        assert_eq!(custom_colors_to_persist(&before, &after, true), None, "closed without a change");
        after[1] = crate::win::rgb(1, 2, 3);
        assert_eq!(custom_colors_to_persist(&before, &after, false), None, "the dialog could not be opened");
        let saved = custom_colors_to_persist(&before, &after, true).expect("changed, OK or キャンセル");
        assert_eq!(saved, custom_colors_to_save(&after));
    }

    #[test]
    fn empty_font_falls_back_to_previous_value() {
        let current = AppSettings { editor_font_family: "Consolas".into(), ..AppSettings::default() };
        let edits = DialogEdits {
            theme: Theme::System,
            editor_font: None,
            editor_size: None,
            preview_font: None,
            preview_size: None,
            background: None,
            table_header: false,
            table_striping: false,
        };
        let s = edits.apply(&current);
        assert_eq!(s.editor_font_family, "Consolas");
        assert_eq!(s.preview_font_family, current.preview_font_family);
    }
}
