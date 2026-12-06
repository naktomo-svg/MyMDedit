//! 最近使ったフォルダ: the File menu's recent-folder items, and opening from one — first
//! a background probe that the folder can be listed, then the prompt and the picker.
//!
//! A module of its own, like `doc_state`, so that the probe's state is private to it: the
//! rest of `app` reaches it only through `RecentState`'s methods and the `App` methods
//! defined here.

use std::cell::RefCell;
use std::path::Path;
use std::sync::mpsc::{Receiver, Sender};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMenuItemCount, GetMenuItemID, InsertMenuItemW, MENUITEMINFOW, MF_BYCOMMAND, MFT_SEPARATOR, MFT_STRING,
    MIIM_FTYPE, MIIM_ID, MIIM_STRING, PostMessageW, RemoveMenu,
};
use windows::core::PWSTR;

use super::{
    App, ID_EXIT, ID_RECENT_BASE, ID_RECENT_END, ID_RECENT_SEPARATOR, ModalScope, beep, deliver, spawn_worker,
};
use crate::dialogs;
use crate::document;
use crate::log;
use crate::settings;
use crate::win::{WM_APP_FOLDER_PROBED, menu_text, wide};

/// A probe's result: the folder it listed, and whether that worked.
type ProbeResult = (String, Result<(), ProbeFailure>);

/// Why a folder could not be checked.
pub(super) enum ProbeFailure {
    /// It could not be listed, and whether that means it is gone. Decided on the probe's
    /// thread: telling "gone" from "out of reach" can mean looking at the drive or share
    /// as well, which blocks just as the listing does.
    Listing { error: std::io::Error, gone: bool },
    /// The probe ended without a result (it panicked; the panic hook has recorded why).
    /// Nothing is known about the folder itself.
    NoResult,
}

/// Lists `folder` far enough to know it can be listed: one entry is enough, and an empty
/// folder is a perfectly good folder; only the error matters. Blocks for as long as an
/// unreachable network path takes, so never on the UI thread.
fn probe_folder(folder: &Path) -> Result<(), ProbeFailure> {
    std::fs::read_dir(folder)
        .and_then(|mut it| it.next().transpose().map(|_| ()))
        .map_err(|error| ProbeFailure::Listing { gone: document::is_gone(&error, folder), error })
}

/// A recent folder's menu item text: its name, then the full path in the right-hand
/// column (Win32 menus have no per-item tooltip); the full path alone when there is no
/// name (a drive's root). Both are the user's text, made menu text by `win::menu_text`;
/// only the tab between them is meant as one.
fn recent_label(folder: &str) -> String {
    let name = Path::new(folder).file_name().map(|n| n.to_string_lossy().into_owned()).filter(|n| !n.is_empty());
    match name {
        Some(n) => format!("{}\t{}", menu_text(&n), menu_text(folder)),
        None => menu_text(folder),
    }
}

/// The probe worker's body: `probe` the folder, send the result through `tx`, then ring
/// `doorbell`. A result is sent however the body ends (`deliver`) — on a panic anywhere in
/// it, `ProbeFailure::NoResult`, so the entry stays — because the result is the only
/// thing that ends `probing`: without one, every later click on that folder only beeps.
fn run_probe(
    folder: String,
    tx: &Sender<ProbeResult>,
    probe: impl FnOnce(&Path) -> Result<(), ProbeFailure>,
    doorbell: impl FnOnce(),
) {
    let probed = folder.clone();
    deliver(
        "FolderProbe",
        tx,
        move || (probed, Err(ProbeFailure::NoResult)),
        move || {
            let result = probe(Path::new(&folder));
            (folder, result)
        },
        doorbell,
    );
}

/// The background folder probe.
pub(super) struct RecentState {
    /// The folder a recent-folder click is waiting on the background probe for.
    probing: RefCell<Option<String>>,
    /// Results of the background folder probe. The window message is only a doorbell:
    /// the payload never travels in lparam, so a forged or duplicated message can't hand
    /// the UI thread a pointer to free.
    tx: Sender<ProbeResult>,
    rx: Receiver<ProbeResult>,
    /// A probe result waiting for the current modal dialog to close, with the folder it
    /// is about (the folder being probed may have changed by the time it is delivered).
    pending: RefCell<Option<ProbeResult>>,
}

impl Default for RecentState {
    fn default() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        RecentState { probing: RefCell::new(None), tx, rx, pending: RefCell::new(None) }
    }
}

impl RecentState {
    /// The probe result waiting for a modal to close, if any; it is no longer waiting.
    pub(super) fn take_pending(&self) -> Option<ProbeResult> {
        self.pending.borrow_mut().take()
    }
}

impl App {
    pub(super) fn record_recent_folder(&self, file: &Path) {
        let Some(folder) = file.parent().map(|p| p.to_string_lossy().into_owned()) else {
            return;
        };
        if folder.is_empty() {
            return;
        }
        let current = self.current_settings().recent_folders;
        if settings::add_recent_folder(&current, &folder) == current {
            return; // Saving the same file again changes nothing worth a settings write.
        }
        // persist_settings rebuilds the menu.
        self.persist_settings(|s| s.recent_folders = settings::add_recent_folder(&s.recent_folders, &folder));
    }

    fn remove_recent_folder(&self, folder: &str) {
        self.persist_settings(|s| s.recent_folders = settings::remove_recent_folder(&s.recent_folders, folder));
    }

    /// The recent-folder items (and the separator above them) are found by their ids,
    /// never by position or count: an insert that failed, or a File menu item added later,
    /// cannot make the next rebuild remove the wrong item.
    pub(super) fn rebuild_recent_menu(&self) {
        let menu = self.ui.get().file_menu;
        let folders = self.current_settings().recent_folders;
        unsafe {
            // Whatever is there now goes; ids that are not present simply fail.
            for id in std::iter::once(ID_RECENT_SEPARATOR).chain(ID_RECENT_BASE..ID_RECENT_END) {
                let _ = RemoveMenu(menu, id as u32, MF_BYCOMMAND);
            }
            if folders.is_empty() {
                return;
            }
            // Each insert goes just above the separator over 終了, so they line up in order.
            let insert = |item: &MENUITEMINFOW| {
                let count = u32::try_from(GetMenuItemCount(Some(menu))).unwrap_or(0);
                let Some(exit) = (0..count).find(|&i| GetMenuItemID(menu, i as i32) == ID_EXIT as u32) else {
                    log::error("rebuild_recent_menu", "終了 is not in the File menu");
                    return;
                };
                log::if_err("InsertMenuItemW", InsertMenuItemW(menu, exit.saturating_sub(1), true, item));
            };
            insert(&MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_FTYPE | MIIM_ID,
                fType: MFT_SEPARATOR,
                wID: ID_RECENT_SEPARATOR as u32,
                ..Default::default()
            });
            // The cap keeps every id inside its reserved range, whatever the list holds.
            for (i, folder) in folders.iter().take(settings::limits::RECENT_FOLDER_COUNT).enumerate() {
                let mut t = wide(&recent_label(folder));
                insert(&MENUITEMINFOW {
                    cbSize: size_of::<MENUITEMINFOW>() as u32,
                    fMask: MIIM_FTYPE | MIIM_ID | MIIM_STRING,
                    fType: MFT_STRING,
                    wID: (ID_RECENT_BASE + i as u16) as u32,
                    dwTypeData: PWSTR(t.as_mut_ptr()),
                    ..Default::default()
                });
            }
        }
    }

    /// Step 1 of opening from a recent folder: confirm the folder can be listed, off the
    /// UI thread — an unreachable network drive blocks for the SMB/DNS timeout.
    /// Taken under `ModalScope` like the modal commands, though it shows nothing itself:
    /// a result it picks up is delivered (with its prompt and picker) as the scope ends.
    pub(super) fn open_from_recent(&self, _modal: &ModalScope, index: usize) {
        let Some(folder) = self.current_settings().recent_folders.get(index).cloned() else {
            return;
        };
        let probing = self.recent.probing.borrow().clone();
        if probing.as_deref() == Some(folder.as_str()) {
            // The same folder again. A doorbell may have been lost; pick up a result that
            // is already there (delivered when `_modal` ends).
            if !self.collect_probe_result() {
                // Still checking (an unreachable network drive takes a while).
                beep();
            }
            return;
        }
        // Another folder (or none): this click is what counts now. An earlier probe still
        // running reports a folder nobody is waiting for, and its result is dropped.
        *self.recent.probing.borrow_mut() = Some(folder.clone());
        let hwnd = self.hwnd().0 as isize;
        let tx = self.recent.tx.clone();
        let shown = folder.clone();
        let spawned = spawn_worker("FolderProbe", move || {
            run_probe(folder, &tx, probe_folder, || unsafe {
                if let Err(e) = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_FOLDER_PROBED, WPARAM(0), LPARAM(0)) {
                    // The result waits in the channel; the next click on a recent folder collects it.
                    log::error("open_from_recent PostMessage", &e);
                }
            });
        });
        if let Err(e) = spawned {
            *self.recent.probing.borrow_mut() = None;
            self.report_error("OpenFromFolder", &format!("このフォルダを確認できませんでした: {shown}"), Some(&e));
        }
    }

    /// Moves the result for the folder being probed now from the channel to
    /// `pending`, dropping results for folders clicked before it. Whether one was
    /// found.
    pub(super) fn collect_probe_result(&self) -> bool {
        let probing = self.recent.probing.borrow().clone();
        let mut found = false;
        while let Ok((folder, result)) = self.recent.rx.try_recv() {
            if probing.as_deref() == Some(folder.as_str()) {
                *self.recent.pending.borrow_mut() = Some((folder, result));
                found = true;
            } else {
                log::error("FolderProbe", format!("dropped the result for {folder}: another folder was clicked since"));
            }
        }
        found
    }

    /// Step 2: the probe's verdict. Only "gone" (`document::is_gone`, decided by the probe)
    /// drops the entry; access denied or an unreachable drive or share are likely
    /// temporary and the entry is the way back. A verdict on a folder that is no longer
    /// the one being probed is stale and dropped.
    pub(super) fn on_folder_probed(&self, modal: &ModalScope, probed: &str, result: Result<(), ProbeFailure>) {
        let folder = {
            let mut probing = self.recent.probing.borrow_mut();
            if probing.as_deref() != Some(probed) {
                drop(probing);
                log::error("FolderProbe", format!("dropped a stale result for {probed}"));
                return;
            }
            probing.take()
        };
        let Some(folder) = folder else {
            return;
        };
        match result {
            Ok(()) => {}
            // Not `ErrorKind::NotFound`: an unreachable UNC path (ERROR_BAD_NETPATH) is one too.
            Err(ProbeFailure::Listing { error, gone: true }) => {
                self.report_error(
                    "OpenFromFolder",
                    &format!("このフォルダは見つかりません: {folder}（最近使ったフォルダから削除しました）"),
                    Some(&error),
                );
                self.remove_recent_folder(&folder);
                return;
            }
            Err(ProbeFailure::Listing { error, .. }) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                self.report_error(
                    "OpenFromFolder",
                    &format!("このフォルダにアクセスする権限がありません: {folder}"),
                    Some(&error),
                );
                return;
            }
            Err(ProbeFailure::Listing { error, .. }) => {
                self.report_error(
                    "OpenFromFolder",
                    &format!("このフォルダを読み取れませんでした: {folder}（ネットワークドライブが切断されている可能性があります）"),
                    Some(&error),
                );
                return;
            }
            // Nothing is known about the folder: no cause is guessed at, and the entry
            // stays (the panic itself is already recorded).
            Err(ProbeFailure::NoResult) => {
                self.show_in_banner(&format!("このフォルダを確認できませんでした: {folder}"));
                return;
            }
        }
        // The discard prompt comes after the probe, so a stale entry never asks
        // 「保存しますか」 only to abort; and before the picker, so a save it triggers is
        // never followed by loading a pre-save snapshot of that file.
        if !self.confirm_discard(modal, false) {
            return;
        }
        match dialogs::open_file(self.hwnd(), Some(Path::new(&folder))) {
            Ok(Some(path)) => self.read_and_apply(&path, "OpenFromFolder", "ファイルを開けませんでした"),
            Ok(None) => {}
            Err(e) => self.report_error(
                "OpenFromFolder",
                &format!("ファイルを開けませんでした。 ({})", e.message()),
                Some(&e),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A probe that panics still delivers a result for its folder and rings the doorbell:
    /// without one, `probing` stays set and every later click on that folder only beeps.
    #[test]
    fn a_probe_that_panics_still_reports() {
        let (tx, rx) = std::sync::mpsc::channel();
        let rang = std::cell::Cell::new(false);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_probe("C:\\notes".into(), &tx, |_| panic!("the probe panicked"), || rang.set(true));
        }));
        assert!(outcome.is_err());
        let (folder, result) = rx.try_recv().expect("a result");
        assert_eq!(folder, "C:\\notes");
        // Marked as no result at all: not "gone", so the entry stays, and the banner says
        // the folder could not be checked rather than guessing at a cause.
        assert!(matches!(result, Err(ProbeFailure::NoResult)));
        assert!(rang.get());
    }

    #[test]
    fn a_probe_reports_its_result() {
        let (tx, rx) = std::sync::mpsc::channel();
        let rang = std::cell::Cell::new(false);
        run_probe("C:\\notes".into(), &tx, |_| Ok(()), || rang.set(true));
        let (folder, result) = rx.try_recv().expect("a result");
        assert_eq!(folder, "C:\\notes");
        assert!(result.is_ok());
        assert!(rang.get());
    }

    #[test]
    fn a_recent_folder_label_shows_its_name_and_path_as_written() {
        assert_eq!(recent_label(r"C:\Q&A\notes"), "notes\tC:\\Q&&A\\notes");
        assert_eq!(recent_label(r"C:\R&D"), "R&&D\tC:\\R&&D");
        assert_eq!(recent_label(r"C:\"), r"C:\");
    }

    #[test]
    fn a_folder_that_lists_passes_the_probe() {
        assert!(probe_folder(&std::env::temp_dir()).is_ok());
    }

    #[test]
    fn a_deleted_folder_is_gone() {
        let folder = std::env::temp_dir().join(format!("mymdedit-recent-gone-{}", std::process::id()));
        assert!(matches!(probe_folder(&folder), Err(ProbeFailure::Listing { gone: true, .. })));
    }

    /// The probe says 3 (path not found) here, as for a deleted folder; the entry must stay.
    #[test]
    fn a_folder_on_a_drive_that_is_not_there_is_not_gone() {
        let folder = document::tests::unused_drive().join("notes");
        let Err(ProbeFailure::Listing { error, gone }) = probe_folder(&folder) else { panic!("no drive, no listing") };
        assert_eq!(error.raw_os_error(), Some(3));
        assert!(!gone);
    }
}
