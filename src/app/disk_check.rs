//! External-change detection: when the window is activated, a worker thread checks
//! whether another program changed or removed the open file, and the UI thread acts on
//! its verdict (the error banner, or 読み込み直しますか).
//!
//! A module of its own, like `doc_state`, so that the check's state is private to it: the
//! rest of `app` reaches it only through `DiskCheckState`'s methods and the `App` methods
//! defined here.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use super::doc_state::DiskAction;
use super::{App, spawn_worker};
use crate::dialogs;
use crate::document::{self, DiskChange, FileStamp};
use crate::log;
use crate::win::{WM_APP_CHECK_DISK, WM_APP_DISK_CHECKED};

/// A check's result: the file, the stamp it was compared with, and the verdict.
type CheckResult = (PathBuf, FileStamp, DiskChange);

/// The external-change check.
pub(super) struct DiskCheckState {
    /// A check is queued (see `App::queue_disk_check`).
    pending: Cell<bool>,
    /// The check's results. Delivered the same way as the folder probe's: the window
    /// message is only a doorbell.
    tx: Sender<CheckResult>,
    rx: Receiver<CheckResult>,
    /// A check is running on a worker thread.
    running: Cell<bool>,
    /// A check finished while a modal of ours was up, and its result was dropped: check
    /// again once that modal is gone. Not every modal deactivates the main window (a
    /// popup menu, a message box owned by the find dialog), so the activation that
    /// follows cannot be relied on to do it.
    recheck: Cell<bool>,
}

impl Default for DiskCheckState {
    fn default() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        DiskCheckState { pending: Cell::new(false), tx, rx, running: Cell::new(false), recheck: Cell::new(false) }
    }
}

impl DiskCheckState {
    /// Whether a check was asked for again while a modal of ours was up; it no longer is.
    pub(super) fn take_recheck(&self) -> bool {
        self.recheck.take()
    }
}

impl App {
    /// The window was activated. Coming back from another program is when its changes to
    /// the file show up. Posted, not checked here: the check may show a dialog, and
    /// activation is the middle of a focus change.
    pub(super) fn queue_disk_check(&self) {
        if self.disk_check.pending.replace(true) {
            return;
        }
        unsafe {
            if let Err(e) = PostMessageW(Some(self.hwnd()), WM_APP_CHECK_DISK, WPARAM(0), LPARAM(0)) {
                log::error("WM_ACTIVATE PostMessage", &e);
                self.disk_check.pending.set(false);
            }
        }
    }

    /// `WM_APP_CHECK_DISK`: the check `queue_disk_check` posted.
    pub(super) fn on_check_disk(&self) {
        self.disk_check.pending.set(false);
        self.check_external_change();
    }

    /// The window was activated: has another program changed or removed the open file?
    /// Runs from a posted message, never inside WM_ACTIVATE. Looking is left to a worker
    /// thread, like the recent-folder probe: a file on a network drive that has dropped
    /// blocks the stat for the SMB timeout, and this runs on every activation.
    pub(super) fn check_external_change(&self) {
        if self.disk_check.running.get() {
            // One at a time. A doorbell may have been lost; pick up a result already there.
            self.on_disk_checked();
            return;
        }
        let (path, recorded) = {
            let st = self.state.borrow();
            (st.doc.path().map(Path::to_path_buf), st.doc.disk_stamp())
        };
        let (Some(path), Some(recorded)) = (path, recorded) else { return };
        self.disk_check.running.set(true);
        let hwnd = self.hwnd().0 as isize;
        let tx = self.disk_check.tx.clone();
        let spawned = spawn_worker("DiskCheck", move || {
            let change = document::check_disk(&path, recorded);
            if tx.send((path, recorded, change)).is_err() {
                return; // The app is gone.
            }
            unsafe {
                if let Err(e) = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_DISK_CHECKED, WPARAM(0), LPARAM(0)) {
                    // The result waits in the channel; the next activation collects it.
                    log::error("check_external_change PostMessage", &e);
                }
            }
        });
        if spawned.is_err() {
            // Already logged; the next activation tries again.
            self.disk_check.running.set(false);
        }
    }

    /// The worker's verdict on the open file, acted on only if it still concerns the
    /// document as it is now (another file may have been opened, or this one saved,
    /// while it looked).
    pub(super) fn on_disk_checked(&self) {
        let Some((checked_path, checked_stamp, change)) = self.disk_check.rx.try_iter().last() else { return };
        self.disk_check.running.set(false);
        // Our own modal is up: the result may be stale by the time it closes, so check
        // again then (`deliver_deferred`, as that modal's scope ends).
        let Some(_modal) = self.modal() else {
            self.disk_check.recheck.set(true);
            return;
        };
        let action = self.state.borrow_mut().doc.on_disk_checked(&checked_path, checked_stamp, change);
        match action {
            DiskAction::Nothing => {}
            DiskAction::ReportMissing(path) => self.report_error(
                "check_external_change",
                &format!("開いているファイルが見つかりません（別のアプリで削除または移動されました）: {}  保存すると作り直します。", path.display()),
                None,
            ),
            DiskAction::AskReload { path, name, dirty } => {
                // An undisplayable prompt keeps the editor's text: nothing is lost.
                let reload = dialogs::confirm_reload(self.hwnd(), &name, dirty).unwrap_or_else(|e| {
                    log::error("confirm_reload", &e);
                    false
                });
                if reload {
                    self.read_and_apply(&path, "Reload", "ファイルを読み込み直せませんでした");
                }
            }
        }
    }
}
