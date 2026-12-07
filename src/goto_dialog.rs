//! The 行へ移動 dialog: a hand-built modal window with one number field.

use std::cell::{Cell, RefCell};

use windows::Win32::Foundation::{ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{BeginPaint, COLOR_WINDOW, EndPaint, HBRUSH, HDC, PAINTSTRUCT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::EM_SETSEL;
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HRESULT, HSTRING, PCWSTR, w};

use crate::log;
use crate::theme::{Palette, erase_background, set_control_theme};
use crate::win::{
    DIALOG_EX_STYLE, DIALOG_STYLE, DipRect, ID_CANCEL, ID_OK, OwnedFont, WindowData, ctl_color, dialog_brush,
    dialog_window_size, message_font, scale, send, window_text,
};

const IDC_LINE: i32 = 10;

/// The 1-based line `input` names, clamped to `1..=line_count`; `None` unless it is a
/// whole number (ASCII or full-width digits, surrounding spaces allowed).
pub fn parse_line_number(input: &str, line_count: usize) -> Option<usize> {
    let digits: String = input
        .trim()
        .chars()
        .map(|c| match c {
            '０'..='９' => char::from_u32(c as u32 - '０' as u32 + '0' as u32).unwrap_or(c),
            c => c,
        })
        .collect();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Too many digits for usize is still "past the end", not an error.
    let n = digits.parse::<usize>().unwrap_or(usize::MAX);
    Some(n.clamp(1, line_count.max(1)))
}

/// The client area's size in DIPs.
const CLIENT: (i32, i32) = (300, 118);

struct DlgState {
    palette: Palette,
    line_count: usize,
    done: Cell<bool>,
    result: RefCell<Option<usize>>,
    bg_brush: HBRUSH,
    field_brush: HBRUSH,
    /// Every control and its rectangle in DIPs, for placing it again when the DPI
    /// changes.
    layout: RefCell<Vec<(HWND, DipRect)>>,
    /// The font the controls use now; `None` until the dialog is built. Deleted after
    /// the window, and when a DPI change replaces it.
    font: RefCell<Option<OwnedFont>>,
}

impl Drop for DlgState {
    fn drop(&mut self) {
        crate::win::delete_brush(self.bg_brush, "GotoDialog background brush");
        crate::win::delete_brush(self.field_brush, "GotoDialog field brush");
    }
}

fn item(dlg: HWND, id: i32) -> HWND {
    unsafe { GetDlgItem(Some(dlg), id).unwrap_or_default() }
}

/// Asks for a line number; `Some` holds the chosen 1-based line, already clamped.
pub fn show(
    owner: HWND,
    current_line: usize,
    line_count: usize,
    palette: Palette,
) -> windows::core::Result<Option<usize>> {
    let state = Box::new(DlgState {
        palette,
        line_count,
        done: Cell::new(false),
        result: RefCell::new(None),
        bg_brush: dialog_brush(palette.window_bg, "GotoDialog background brush"),
        field_brush: dialog_brush(palette.editor_bg, "GotoDialog field brush"),
        layout: RefCell::new(Vec::new()),
        font: RefCell::new(None),
    });

    let dpi = crate::win::dpi_of(owner);
    let s = |v: i32| scale(v, dpi);
    // Deleted on every exit path, including the early `?` returns.
    let dlg_font = message_font(dpi, false);
    let ui_font = dlg_font.handle();

    let hwnd = unsafe {
        let instance = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: w!("MyMDeditGotoDialog"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as usize as *mut _),
            ..Default::default()
        };
        // Registered on first use; every later call fails with "already exists", which is
        // fine. Any other failure is the real reason CreateWindowExW would then fail with.
        if RegisterClassW(&wc) == 0 {
            let e = windows::core::Error::from_thread();
            if e.code() != HRESULT::from_win32(ERROR_CLASS_ALREADY_EXISTS.0) {
                log::error("GotoDialog RegisterClassW", &e);
                return Err(e);
            }
        }

        let (w, h) = dialog_window_size(CLIENT, dpi);
        let (x, y) = crate::win::centered_over(owner, w, h);

        CreateWindowExW(
            DIALOG_EX_STYLE,
            w!("MyMDeditGotoDialog"),
            w!("行へ移動"),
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
    *state.font.borrow_mut() = Some(dlg_font);
    crate::theme::set_title_bar_dark(hwnd, palette.dark);

    // The first control that could not be created: a dialog without its input field
    // cannot do its job, so it is not shown (the caller reports it).
    let failed: RefCell<Option<windows::core::Error>> = RefCell::new(None);
    // Each control's DIP rectangle, for placing it again when the DPI changes.
    let placed: RefCell<Vec<(HWND, DipRect)>> = RefCell::new(Vec::new());
    let make = |class: PCWSTR, text: &str, style: u32, ex: u32, id: i32, x: i32, y: i32, cx: i32, cy: i32| -> HWND {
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
            send(h, WM_SETFONT, ui_font.0 as usize, 1);
            placed.borrow_mut().push((h, (x, y, cx, cy)));
            h
        }
    };
    let tab = WS_TABSTOP.0;
    make(w!("STATIC"), &format!("行番号 (1 - {line_count})"), 0, 0, -1, 16, 14, 268, 20);
    let edit = make(
        w!("EDIT"),
        &current_line.to_string(),
        tab | ES_AUTOHSCROLL as u32,
        WS_EX_CLIENTEDGE.0,
        IDC_LINE,
        16,
        38,
        268,
        24,
    );
    let ok = make(w!("BUTTON"), "移動", tab | BS_DEFPUSHBUTTON as u32, 0, ID_OK, 84, 76, 96, 30);
    let cancel = make(w!("BUTTON"), "キャンセル", tab | BS_PUSHBUTTON as u32, 0, ID_CANCEL, 188, 76, 96, 30);
    if let Some(e) = failed.take() {
        unsafe {
            log::if_err("GotoDialog DestroyWindow", DestroyWindow(hwnd));
        }
        return Err(e);
    }
    *state.layout.borrow_mut() = placed.take();
    set_control_theme(edit, palette.dark, "DarkMode_CFD");
    for h in [ok, cancel] {
        set_control_theme(h, palette.dark, "DarkMode_Explorer");
    }

    unsafe {
        // Answers whether it was visible before, not whether it worked.
        let _ = ShowWindow(hwnd, SW_SHOW);
    }
    log::if_err("SetFocus goto dialog", crate::win::set_focus(edit));
    send(edit, EM_SETSEL, 0, -1);

    // ---- modal loop ----
    unsafe {
        // EnableWindow answers whether the window was disabled before, not whether it worked.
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
                        // Neither answer is a failure (a WM_CHAR queued; the procedure's answer).
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
        }
        let _ = EnableWindow(owner, true);
        log::if_err("SetActiveWindow goto dialog owner", crate::win::set_active_window(owner));
        crate::log::if_err("DestroyWindow", DestroyWindow(hwnd));
        if let Some(e) = loop_error {
            return Err(e);
        }
    }
    Ok(state.result.borrow_mut().take())
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const DlgState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let state = unsafe { &*ptr };
    let p = &state.palette;
    let parsed = || parse_line_number(&window_text(item(hwnd, IDC_LINE)), state.line_count);
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as i32;
            let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
            match id {
                // IsDialogMessage sends IDOK for Enter even while the button is disabled.
                ID_OK => {
                    if let Some(line) = parsed() {
                        *state.result.borrow_mut() = Some(line);
                        state.done.set(true);
                    }
                }
                ID_CANCEL => state.done.set(true),
                IDC_LINE if code == EN_CHANGE => unsafe {
                    // The previous state, not whether it worked.
                    let _ = EnableWindow(item(hwnd, ID_OK), parsed().is_some());
                },
                _ => {}
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            // Moved to a monitor of another DPI: as in the 設定 dialog, keep the top-left the
            // system suggests, size the frame for the content at the new DPI, then place
            // the controls again (the field keeps the text being typed).
            let dpi = u32::from(crate::win::hiword(wparam.0));
            let Some(suggested) = (unsafe { crate::win::lparam_ref::<RECT>(lparam) }).copied() else {
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            };
            let new_font = message_font(dpi, false);
            // Copied out: placing sends messages that come back to this procedure.
            let controls = state.layout.borrow().clone();
            crate::win::move_dialog_for_dpi(hwnd, &suggested, CLIENT, dpi, "GotoDialog DPI SetWindowPos");
            for (h, rect) in controls {
                crate::win::place_control(h, rect, dpi, &new_font, "GotoDialog place");
            }
            // The old font is deleted only now that no control uses it.
            let old = state.font.replace(Some(new_font));
            drop(old);
            LRESULT(0)
        }
        DM_GETDEFID => LRESULT(((DC_HASDEFID as isize) << 16) | ID_OK as isize),
        WM_CLOSE => {
            state.done.set(true);
            LRESULT(0)
        }
        WM_ERASEBKGND => {
            erase_background(hwnd, HDC(wparam.0 as *mut _), p.window_bg, "GotoDialog background");
            LRESULT(1)
        }
        // A brush that could not be created leaves the control to DefWindowProc's colors.
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => ctl_color(HDC(wparam.0 as *mut _), p.text, p.window_bg, state.bg_brush)
            .unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }),
        WM_CTLCOLOREDIT => ctl_color(HDC(wparam.0 as *mut _), p.editor_text, p.editor_bg, state.field_brush)
            .unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }),
        WM_PAINT => unsafe {
            let mut ps = PAINTSTRUCT::default();
            BeginPaint(hwnd, &mut ps);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        },
        WM_NCDESTROY => unsafe {
            // Recorded: a pointer left behind is read by any message that comes after.
            log::if_err("WM_NCDESTROY set_user_data", crate::win::set_user_data(hwnd, 0));
            DefWindowProcW(hwnd, msg, wparam, lparam)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_number_is_parsed_and_clamped() {
        assert_eq!(parse_line_number(" 12 ", 50), Some(12));
        // Full-width digits, as an IME left on types them.
        assert_eq!(parse_line_number("１２", 50), Some(12));
        assert_eq!(parse_line_number("0", 50), Some(1));
        assert_eq!(parse_line_number("51", 50), Some(50));
        assert_eq!(parse_line_number("99999999999999999999999", 50), Some(50));
    }

    #[test]
    fn line_number_rejects_non_numbers() {
        for input in ["", "  ", "abc", "-3", "1.5", "1 2"] {
            assert_eq!(parse_line_number(input, 50), None, "{input:?}");
        }
    }
}
