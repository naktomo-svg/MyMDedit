//! Find and replace: the modeless common dialog (検索 / 置換) and what its messages do.
//!
//! A module of its own, like `doc_state`, so that the dialog's state is private to it:
//! the rest of `app` reaches it only through `FindState`'s methods and the `App` methods
//! defined here.

use std::cell::Cell;
use std::ptr::NonNull;

use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::Controls::Dialogs::{
    CommDlgExtendedError, FINDMSGSTRINGW, FINDREPLACE_FLAGS, FINDREPLACEW, FR_DIALOGTERM, FR_DOWN, FR_FINDNEXT,
    FR_MATCHCASE, FR_REPLACE, FR_REPLACEALL, FR_WHOLEWORD, FindTextW, ReplaceTextW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{DestroyWindow, MB_ICONINFORMATION, MB_OK, RegisterWindowMessageW};
use windows::core::PWSTR;

use super::{App, ModalScope};
use crate::line_endings;
use crate::log;
use crate::search;
use crate::win;

/// Find/replace dialog data. Leaked once: the modeless common dialog keeps pointers
/// into it for as long as it is open.
struct FindData {
    fr: FINDREPLACEW,
    find: [u16; 512],
    replace: [u16; 512],
}

/// The find dialog and the data it writes into.
pub(super) struct FindState {
    /// Allocated (and leaked) with the state itself, so there is no time at which it is
    /// missing, and only ever reached through this raw pointer (see `show_find`).
    data: NonNull<FindData>,
    /// The id of `FINDMSGSTRINGW`, the message the dialog notifies through; 0 until `init`.
    message: Cell<u32>,
    /// The open dialog; invalid while none is open.
    dialog: Cell<HWND>,
    /// The open dialog is 置換 (not 検索).
    is_replace: Cell<bool>,
}

impl FindState {
    /// The app's one `FindState`, made once for its lifetime. Its data is leaked — the
    /// modeless dialog keeps pointers into it while it is open — so every call leaks
    /// another ~2KB: deliberately not `Default`, which reads as free to call anywhere.
    pub(super) fn leaked_for_app_lifetime() -> Self {
        let data = Box::new(FindData { fr: FINDREPLACEW::default(), find: [0; 512], replace: [0; 512] });
        FindState {
            data: NonNull::from(Box::leak(data)),
            message: Cell::new(0),
            dialog: Cell::new(HWND::default()),
            is_replace: Cell::new(false),
        }
    }
}

impl FindState {
    /// Registers the dialog's message. Called once, while the main window is created.
    pub(super) fn init(&self) {
        let message = unsafe { RegisterWindowMessageW(FINDMSGSTRINGW) };
        self.message.set(message);
    }

    /// The open dialog, for the message loop's `IsDialogMessageW`; invalid when none is.
    pub(super) fn dialog(&self) -> HWND {
        self.dialog.get()
    }

    /// Whether `msg` is the dialog's notification (whoever sent it).
    pub(super) fn is_message(&self, msg: u32) -> bool {
        msg == self.message.get() && msg != 0
    }

    /// Whether the notification's `lparam` is our own FINDREPLACEW: another process can
    /// post the registered message with any lparam, and it is about to be dereferenced.
    pub(super) fn is_ours(&self, lparam: LPARAM) -> bool {
        let ours = unsafe { &raw const (*self.data.as_ptr()).fr };
        lparam.0 as *const FINDREPLACEW == ours
    }
}

impl App {
    pub(super) fn show_find(&self, replace: bool) {
        let ui = self.ui.get();
        let open = self.find.dialog.get();
        if !open.is_invalid() {
            if self.find.is_replace.get() == replace {
                unsafe {
                    let _ = SetFocus(Some(open));
                }
                return;
            }
            unsafe {
                if let Err(e) = DestroyWindow(open) {
                    log::error("DestroyWindow find dialog", &e);
                }
            }
            // Forget it now: should the new dialog fail, a dead handle left here would be
            // "focused" by every later Ctrl+F instead of a new one being made.
            self.find.dialog.set(HWND::default());
        }
        // Never a reference to FindData: the dialog writes through the pointers handed to
        // it below for as long as it is open, and a `&mut` they were derived from would be
        // invalidated (under the aliasing rules) by the next read of the same memory, after
        // which the dialog's writes are undefined behaviour. Raw pointers from the one
        // allocation are all of equal standing.
        let data = self.find.data.as_ptr();
        const BUF: usize = 512;
        // Seed the search box with a short single-line selection.
        // Without the text the dialog opens unseeded, with the previous search string.
        let (text, start, len) =
            self.editor().text_and_selection().inspect_err(|e| log::error("show_find", e)).unwrap_or_default();
        if len > 0 && len < BUF {
            let sel = &text[start..start + len];
            if !sel.iter().any(|&c| line_endings::is_break(c)) {
                let mut seeded = [0u16; BUF];
                seeded[..len].copy_from_slice(sel);
                unsafe { (&raw mut (*data).find).write(seeded) };
            }
        }
        let old_flags = unsafe { (*data).fr.Flags };
        let flags = if old_flags.0 == 0 { FR_DOWN } else { old_flags & (FR_DOWN | FR_MATCHCASE | FR_WHOLEWORD) };
        let fr = unsafe { &raw mut (*data).fr };
        unsafe {
            fr.write(FINDREPLACEW {
                lStructSize: size_of::<FINDREPLACEW>() as u32,
                hwndOwner: ui.hwnd,
                Flags: flags,
                lpstrFindWhat: PWSTR((&raw mut (*data).find).cast()),
                lpstrReplaceWith: PWSTR((&raw mut (*data).replace).cast()),
                wFindWhatLen: BUF as u16,
                wReplaceWithLen: BUF as u16,
                ..Default::default()
            });
        }
        let dialog = unsafe { if replace { ReplaceTextW(fr) } else { FindTextW(fr) } };
        if dialog.is_invalid() {
            let code = unsafe { CommDlgExtendedError() };
            // The user asked for this dialog; its absence needs explaining, like the others'.
            self.report_error(
                "FindTextW",
                if replace {
                    "置換ダイアログを表示できませんでした。"
                } else {
                    "検索ダイアログを表示できませんでした。"
                },
                Some(&format!("could not create the dialog: CommDlgExtendedError={}", code.0)),
            );
            return;
        }
        self.find.is_replace.set(replace);
        self.find.dialog.set(dialog);
    }

    fn find_message_box(&self, _modal: &ModalScope, text: &str) {
        let owner = self.find.dialog.get();
        let owner = if owner.is_invalid() { self.hwnd() } else { owner };
        win::message_box(Some(owner), text, MB_OK | MB_ICONINFORMATION);
    }

    /// The dialog's notification (`FindState::is_ours` already checked).
    pub(super) fn on_find_message(&self) {
        // Copy everything out first: the message boxes below run a modal loop in which the
        // dialog (or show_find) can rewrite FindData. Read through the raw pointer, never
        // a reference (see show_find).
        let (flags, query, replacement): (FINDREPLACE_FLAGS, Vec<u16>, Vec<u16>) = unsafe {
            let data = self.find.data.as_ptr();
            let (find, replace) = ((&raw const (*data).find).read(), (&raw const (*data).replace).read());
            let cut = |b: &[u16]| b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())].to_vec();
            ((*data).fr.Flags, cut(&find), cut(&replace))
        };
        if flags.contains(FR_DIALOGTERM) {
            self.find.dialog.set(HWND::default());
            return;
        }
        // The find dialog is modeless and its own top-level window, so a modal of ours
        // does not disable it. Acting now would change the text under that modal (行へ移動
        // has already counted the lines; the reload prompt has already read `dirty`).
        // Its message boxes are modals too, so it takes the modal guard like any modal command.
        let Some(modal) = self.modal_or_beep() else { return };
        self.find_or_replace(&modal, flags, query, replacement);
    }

    fn find_or_replace(&self, modal: &ModalScope, flags: FINDREPLACE_FLAGS, query: Vec<u16>, replacement: Vec<u16>) {
        let case = flags.contains(FR_MATCHCASE);
        let whole = flags.contains(FR_WHOLEWORD);
        let editor = self.editor();
        if query.is_empty() {
            self.find_message_box(modal, "検索する文字列を入力してください");
            return;
        }

        // Matches found in part of the text would replace or select the wrong ranges:
        // without the whole text, find and replace do nothing.
        if flags.contains(FR_REPLACEALL) {
            let Ok(text) = editor.text().inspect_err(|e| log::error("find_or_replace", e)) else { return };
            let matches = search::find_all(&text, &query, case, whole);
            if matches.is_empty() {
                self.find_message_box(modal, "一致する文字列が見つかりませんでした");
                return;
            }
            // `None` from here on is find_all's list not fitting the text it came from: a
            // bug, not "not found": it is recorded, nothing is replaced, and the dialog says
            // so (like its other outcomes) rather than leaving the click unanswered.
            let Some((start, end, new)) = search::replace_all(&text, &matches, query.len(), &replacement) else {
                log::error("find_or_replace", "replace_all refused the match list find_all returned");
                self.find_message_box(modal, "置換できませんでした");
                return;
            };
            // One replacement over the span covering every match: one undo step, one
            // re-render.
            editor.set_selection(start, end - start);
            editor.replace_selection(&new);
            self.find_message_box(modal, &format!("{}件を置換しました", matches.len()));
            return;
        }

        if flags.contains(FR_REPLACE) {
            let Ok((text, start, len)) = editor.text_and_selection().inspect_err(|e| log::error("find_or_replace", e))
            else {
                return;
            };
            if len > 0 && search::is_match_at(&text, start, len, &query, case, whole) {
                editor.replace_selection(&replacement);
                editor.set_selection(start + replacement.len(), 0);
            }
        }

        let Ok((text, start, len)) = editor.text_and_selection().inspect_err(|e| log::error("find_or_replace", e))
        else {
            return;
        };
        let matches = search::find_all(&text, &query, case, whole);
        let found = if flags.contains(FR_FINDNEXT) && !flags.contains(FR_DOWN) {
            search::previous(&matches, start)
        } else {
            search::next(&matches, start + len)
        };
        match found {
            Some(i) => self.select_and_reveal(i, query.len()),
            None => self.find_message_box(modal, "見つかりませんでした"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The data exists from the start: a notification checked before `init` (or with
    /// `init` never run) compares against a real allocation, never a null one.
    #[test]
    fn the_data_is_there_before_init() {
        let find = FindState::leaked_for_app_lifetime();
        assert!(!find.is_ours(LPARAM(0)), "a null lparam is not ours");
        let ours = unsafe { &raw const (*find.data.as_ptr()).fr };
        assert!(find.is_ours(LPARAM(ours as isize)));
        assert!(!find.is_ours(LPARAM(ours as isize + 1)));
    }
}
