//! Modal UI of ours, one at a time: the re-entrancy guard, the `ModalScope` that holds
//! it, and the delivery of what waited for the modal to close.
//!
//! A module of its own so that the rules are kept by visibility, not by counting strings
//! in the source: the guard's flag and `Busy` are private here, so nothing outside can
//! take or free the guard except through a `ModalScope`; and `deliver_deferred` is
//! private here, so what waited is delivered only by a scope ending (or the folder
//! probe's doorbell, `on_folder_probe_doorbell`) — never by a call written after a modal
//! by hand, and forgotten after the next one.

use std::cell::Cell;

use super::{App, beep};

/// The guard: whether a modal of ours is up.
#[derive(Default)]
pub(super) struct ModalState {
    busy: Cell<bool>,
}

impl ModalState {
    /// Whether a modal of ours is up now.
    pub(super) fn is_up(&self) -> bool {
        self.busy.get()
    }
}

/// The guard held (inside a `ModalScope`) until dropped, so no early return or `?` can
/// leave it set — a stuck guard refuses every later modal command and every close.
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
/// Dropping it frees the guard first and then runs `then` (`App::deliver_deferred`: what
/// arrived while the modal was up), once, on every way out of the scope.
pub(super) struct ModalScope<'a> {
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
    pub(super) fn release_without_delivering(mut self) {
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

impl App {
    /// Takes the modal re-entrancy guard; `None` when a modal of ours is already up. When
    /// the scope ends, what waited for it is delivered (`deliver_deferred`).
    pub(super) fn modal(&self) -> Option<ModalScope<'_>> {
        ModalScope::try_take(&self.modal_state.busy, || self.deliver_deferred())
    }

    /// `modal` for something the user just asked for: refused, it beeps rather than
    /// doing nothing without a word.
    pub(super) fn modal_or_beep(&self) -> Option<ModalScope<'_>> {
        let modal = self.modal();
        if modal.is_none() {
            beep();
        }
        modal
    }

    /// `WM_APP_FOLDER_PROBED`: a probe result arrived. It has no modal of its own to wait
    /// for, so it is delivered now — unless a modal is up, and then as that one ends.
    pub(super) fn on_folder_probe_doorbell(&self) {
        if self.collect_probe_result() {
            self.deliver_deferred();
        }
    }

    /// Handles what waited for a modal dialog to close, unless one is up; then it runs
    /// again when that modal's `ModalScope` ends: a waiting probe result (it opens a
    /// discard prompt and a file picker, which must never stack on another modal) and a
    /// disk check whose result was dropped.
    ///
    /// Private to this module: called only as a scope's follow-up (`modal`) and from the
    /// doorbell above.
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
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// `is_up` follows the guard a scope holds.
    #[test]
    fn the_state_reports_a_scope_while_it_is_held() {
        let state = ModalState::default();
        assert!(!state.is_up());
        let scope = ModalScope::try_take(&state.busy, || {}).expect("free");
        assert!(state.is_up());
        drop(scope);
        assert!(!state.is_up());
    }
}
