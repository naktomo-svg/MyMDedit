//! File commands: 新規, 開く (from the picker, the command line or a drop), 保存, 名前を付けて
//! 保存, and the read that 読み込み直し and 最近使ったフォルダ end in — with the discard prompt
//! before any of them replaces the document.
//!
//! A module of its own, like `doc_state`, so that its state (the drop waiting to be opened)
//! is private to it: the rest of `app` reaches it only through the `App` methods defined
//! here.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use super::{App, ModalScope, SAMPLE_CONTENT, beep};
use crate::dialogs::{self, DiscardChoice};
use crate::document::{self, DiskChange, DocumentFormat, FileStamp, OpenedDocument, ReadError};
use crate::log;
use crate::win::WM_APP_OPEN_DROPPED;

/// The file commands' own state.
#[derive(Default)]
pub(super) struct FileState {
    /// The dropped file waiting for `WM_APP_OPEN_DROPPED`. Only a slot, not a queue: a
    /// second drop before it is opened is refused (`hold_drop`).
    dropped: RefCell<Option<PathBuf>>,
}

impl FileState {
    /// Keeps `path` until `take_drop`; handed back when a drop is already waiting.
    fn hold_drop(&self, path: PathBuf) -> Result<(), PathBuf> {
        let mut dropped = self.dropped.borrow_mut();
        if dropped.is_some() {
            return Err(path);
        }
        *dropped = Some(path);
        Ok(())
    }

    /// The waiting drop, if any; the slot is free again.
    fn take_drop(&self) -> Option<PathBuf> {
        self.dropped.borrow_mut().take()
    }
}

impl App {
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

    /// Makes `content` the document's text and `file` (path, format, stamp) its file, clean
    /// (after the caller has confirmed discarding). The text goes in first: when the editor
    /// does not take all of it, the document's path and format are not switched to a file
    /// whose text the editor does not hold — a save would write part of it over the file.
    /// The failure is reported as `message` under `context`.
    pub(super) fn load_document(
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

    /// True when it is safe to replace the document. A save that fails or whose picker
    /// is cancelled leaves the document dirty, which reads as "not safe".
    /// `fail_open` decides what an undisplayable prompt means (true only for closing
    /// the window, so it can never become unclosable).
    pub(super) fn confirm_discard(&self, modal: &ModalScope, fail_open: bool) -> bool {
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

    pub(super) fn new_document(&self, modal: &ModalScope) {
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

    pub(super) fn open(&self, modal: &ModalScope) {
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

    pub(super) fn open_path(&self, modal: &ModalScope, path: &Path) {
        if !self.confirm_discard(modal, false) {
            return;
        }
        self.read_and_apply(path, "OpenFile", "ファイルを開けませんでした");
    }

    /// A file dropped on the window. Opened later, from `WM_APP_OPEN_DROPPED`: an editor
    /// drop arrives from inside the dragging program's drag loop, which must not wait on
    /// the discard prompt. A drop while a modal of ours is up is refused, not deferred —
    /// the user can drop it again once the dialog is gone. So is a drop while an earlier
    /// one is still waiting to be opened: the first is the file the user is about to see.
    /// Every refusal goes through `refuse_drop`, so the user hears it, as for any other
    /// refused click or key.
    pub(super) fn on_file_dropped(&self, path: Option<PathBuf>) {
        let Some(path) = path else {
            return refuse_drop("could not read the dropped file's name");
        };
        if self.modal_state.is_up() {
            return refuse_drop(format!("ignored a drop while a dialog is open: {}", path.display()));
        }
        if let Err(path) = self.file.hold_drop(path) {
            return refuse_drop(format!("ignored a drop while an earlier one waits to be opened: {}", path.display()));
        }
        unsafe {
            if let Err(e) = PostMessageW(Some(self.hwnd()), WM_APP_OPEN_DROPPED, WPARAM(0), LPARAM(0)) {
                self.file.take_drop();
                refuse_drop(format!("PostMessage: {e}"));
            }
        }
    }

    /// Opens the dropped file the way 開く does (`open_path`): the same discard prompt
    /// and the same read, so the same errors.
    pub(super) fn open_dropped(&self) {
        let Some(path) = self.file.take_drop() else { return };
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
    pub(super) fn read_and_apply(&self, path: &Path, context: &str, what: &str) {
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
    ///
    /// Shown, not recorded: `document::read` and `document::save_atomic` record why the
    /// stamp could not be taken (with the OS error) where it failed, and a second record
    /// here would only repeat it without the cause.
    fn warn_if_untracked(&self, what: Untracked, path: &Path, stamp: Option<FileStamp>) {
        if stamp.is_none() {
            self.show_in_banner(&untracked_message(what, path));
        }
    }

    pub(super) fn save(&self, modal: &ModalScope) {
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

    pub(super) fn save_as(&self, _modal: &ModalScope) {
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
}

/// The banner for a failed read: `message` (which names the file) and then the cause.
fn file_error_message(message: &str, e: &ReadError) -> String {
    format!("{message} ({e})")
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A drop while an earlier one is still waiting to be opened is refused, not put in
    /// its place: the first file is the one the user is about to see opened.
    #[test]
    fn a_second_drop_waits_for_the_first_to_be_opened() {
        let state = FileState::default();
        assert!(state.hold_drop(PathBuf::from(r"C:\a.md")).is_ok());
        assert_eq!(state.hold_drop(PathBuf::from(r"C:\b.md")), Err(PathBuf::from(r"C:\b.md")));
        assert_eq!(state.take_drop(), Some(PathBuf::from(r"C:\a.md")));
        assert_eq!(state.take_drop(), None);
        assert!(state.hold_drop(PathBuf::from(r"C:\b.md")).is_ok(), "taken, the slot is free again");
    }

    /// A file whose stamp could not be taken is named, with what did succeed, whichever
    /// way it came in: the external-change check is off for it either way.
    #[test]
    fn an_untracked_file_is_reported_on_read_and_on_save() {
        let path = Path::new(r"C:\d\a.md");
        let tail = r"の更新日時とサイズを記録できませんでした: C:\d\a.md  次に開くか保存するまで、別のアプリによる変更を検知できません。";
        assert_eq!(untracked_message(Untracked::Saved, path), format!("保存しましたが、保存したファイル{tail}"));
        assert_eq!(untracked_message(Untracked::Read, path), format!("読み込みましたが、読み込んだファイル{tail}"));
    }

    /// B2-9: an encoding error names the file too, not only what went wrong with it.
    #[test]
    fn a_file_error_names_the_file() {
        let message = r"ファイルを開けませんでした: C:\d\sjis.md";
        for e in [
            ReadError::ContainsNul,
            ReadError::EditorReplaces { ch: '\u{2028}', line: 3 },
            ReadError::Io(std::io::Error::from(std::io::ErrorKind::NotFound)),
        ] {
            let banner = file_error_message(message, &e);
            assert!(banner.starts_with(message), "{banner}");
            assert!(banner.contains(&e.to_string()), "{banner}");
        }
    }
}
