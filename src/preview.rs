//! The HTML preview: a WebView2 hosted in the main window.
//!
//! Security model (a third party's `.md` opened by double-click is a real path, and the
//! renderer passes raw HTML through):
//! 1. the CSP in `render.rs`,
//! 2. `IsScriptEnabled = false`,
//! 3. the handlers here: the request filter (`WebResourceRequested`), which is what
//!    actually keeps requests from leaving, and the navigation guard, which keeps the
//!    page from being replaced by anything but this app's own renders.
//!
//! Cancelling in NavigationStarting does NOT stop the request: the runtime has already
//! sent it by then (observed: a `<meta refresh>` to http:// reached the server while the
//! guard logged it as blocked). Only the request filter stops traffic; the guard stops
//! the page change. Downloads and frame navigations never reach NavigationStarting at
//! all and have their own handlers.
//!
//! The preview is never loaded before all of these are in place (`ready`).
//!
//! Code blocks' copy buttons are links on `render`'s own scheme; NavigationStarting
//! copies on the app's side and always cancels them (`allow_navigation`).

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_MENU, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::core::{BOOL, HSTRING, Interface, PWSTR, w};

use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_COLOR, COREWEBVIEW2_KEY_EVENT_KIND, COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN,
    COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN, COREWEBVIEW2_PROCESS_FAILED_KIND,
    COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED, COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
    COREWEBVIEW2_WEB_ERROR_STATUS, COREWEBVIEW2_WEB_RESOURCE_CONTEXT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE, COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
    CreateCoreWebView2EnvironmentWithOptions, GetAvailableCoreWebView2BrowserVersionString, ICoreWebView2,
    ICoreWebView2_4, ICoreWebView2_5, ICoreWebView2_10, ICoreWebView2_18, ICoreWebView2_22,
    ICoreWebView2AcceleratorKeyPressedEventArgs, ICoreWebView2Controller, ICoreWebView2Controller2,
    ICoreWebView2Controller4, ICoreWebView2CreateCoreWebView2ControllerCompletedHandler, ICoreWebView2Environment,
    ICoreWebView2Environment10, ICoreWebView2EnvironmentOptions, ICoreWebView2NavigationCompletedEventArgs,
    ICoreWebView2NavigationStartingEventArgs, ICoreWebView2ProcessFailedEventArgs, ICoreWebView2Settings4,
    ICoreWebView2WebResourceRequestedEventArgs,
};
use webview2_com::{
    AcceleratorKeyPressedEventHandler, BasicAuthenticationRequestedEventHandler,
    ClientCertificateRequestedEventHandler, CoreWebView2EnvironmentOptions,
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    DownloadStartingEventHandler, ExecuteScriptCompletedHandler, LaunchingExternalUriSchemeEventHandler,
    NavigationCompletedEventHandler, NavigationStartingEventHandler, NewWindowRequestedEventHandler,
    ProcessFailedEventHandler, WebResourceRequestedEventHandler, take_pwstr,
};

use crate::app::{App, app};
use crate::log;
use crate::render;
use crate::win::{WM_APP_PREVIEW_CLOSE, WM_APP_PREVIEW_FAILED};

#[derive(Default)]
pub struct Preview {
    controller: Option<ICoreWebView2Controller>,
    /// The WebView, set last in initialization and only once every protection is in
    /// place — the single gate for loading anything. There is no separate flag, so
    /// "ready without a WebView" cannot be represented.
    ready: Option<ICoreWebView2>,
    /// A protection failed to act (`stop_preview`): no document is loaded again for the
    /// rest of the session. Unlike `ready`, nothing ever clears it — not a crash restart,
    /// which would otherwise configure a fresh controller and set `ready` once more.
    stopped: bool,
    /// Counts `start` and `close` calls. Creating a controller is asynchronous, so a
    /// second start (a duplicated crash notice, say) can be in flight beside the first;
    /// only the controller of the newest one is kept, and none after a close.
    generation: u32,
    /// Navigations this app started that have not reached NavigationStarting yet — the
    /// only signal the guard trusts. A count, not a bool: a render per keystroke can put
    /// two of our own navigations in flight, and a bool would cancel the second.
    /// Unsigned and only lowered through `take_back_permission`/the guard: below zero, it
    /// would cancel our own next render (a blank preview) and never expire.
    pending_self: u32,
    /// When `pending_self` was last raised. A count still raised long after that was
    /// never consumed (see `PENDING_EXPIRY`) and is dropped rather than left to admit
    /// whatever navigates next.
    pending_since: Option<std::time::Instant>,
    /// Id of the newest navigation we started and the guard let through.
    latest_id: u64,
    /// What the guard decided about the navigations that have not completed yet, so
    /// NavigationCompleted can tell its own cancels from failures nobody caused.
    decided: DecidedNavigations,
    update_failure_reported: bool,
    navigation_failure_reported: bool,
    /// The ticket of the zoom/scroll script in flight, if any. A ticket rather than a
    /// bool: a completion that arrives after the state was reset (a crash, a close)
    /// carries an older ticket and must not mark a newer script as done.
    script_in_flight: Option<u32>,
    /// The last ticket handed out.
    script_ticket: u32,
    script_again: bool,
    bounds: RECT,
    background: COREWEBVIEW2_COLOR,
    /// Browser-process restarts so far this session; capped so a crash loop ends.
    restarts: u32,
    renderer: RendererCrashes,
}

impl Preview {
    /// Forgets everything in flight: it died with the process or the controller. One
    /// place, so a new in-flight flag cannot be reset on one path and left set on the
    /// other (a stale busy script stops zoom and scroll sync for good).
    fn reset_in_flight(&mut self) {
        self.pending_self = 0;
        self.pending_since = None;
        self.script_in_flight = None;
        self.script_again = false;
    }

    /// A zoom/scroll script may start: its ticket, or `None` when one is already in
    /// flight (the request then collapses into one re-run after it completes).
    fn begin_script(&mut self) -> Option<u32> {
        if self.script_in_flight.is_some() {
            self.script_again = true;
            return None;
        }
        self.script_ticket = self.script_ticket.wrapping_add(1);
        self.script_in_flight = Some(self.script_ticket);
        Some(self.script_ticket)
    }

    /// The script holding `ticket` completed (or failed to start). Whether to run the
    /// script again. A ticket that is no longer the one in flight — a completion from
    /// before a reset — changes nothing.
    fn finish_script(&mut self, ticket: u32) -> bool {
        if self.script_in_flight != Some(ticket) {
            log::error("ExecuteScript", format!("ignored the completion of a superseded script {ticket}"));
            return false;
        }
        self.script_in_flight = None;
        std::mem::take(&mut self.script_again)
    }

    /// Drops the controller: nothing is loaded into it again, nothing in flight is
    /// waited for, and a `start` still creating its controller is superseded (its
    /// `show` would otherwise install one after the close).
    fn forget_controller(&mut self) -> Option<ICoreWebView2Controller> {
        self.ready = None;
        self.reset_in_flight();
        // The next controller numbers its navigations afresh.
        self.decided = DecidedNavigations::default();
        self.generation = self.generation.wrapping_add(1);
        self.controller.take()
    }

    /// `pending_self`, after dropping a count that has outlived `PENDING_EXPIRY`. Only
    /// ever lowers it, so it can only make the guard deny more.
    fn pending_now(&mut self) -> u32 {
        if pending_expired(self.pending_self, self.pending_since, std::time::Instant::now()) {
            log::error("PreviewGuard", format!("dropped {} navigation permission(s) never used", self.pending_self));
            self.pending_self = 0;
            self.pending_since = None;
        }
        self.pending_self
    }

    /// Whether the controller of start `generation` may still become the preview's: not
    /// after a stop (which is never undone), nor once a newer start or a close has
    /// superseded it.
    fn admit(&self, generation: u32) -> Result<(), ConfigureError> {
        if self.stopped {
            return Err(ConfigureError::Stopped);
        }
        if generation != self.generation {
            return Err(ConfigureError::Superseded);
        }
        Ok(())
    }

    /// Makes a fully protected controller the preview's, deciding `admit` in the same
    /// borrow that sets `ready` — not on an answer from before WebView2 was called. The
    /// controller it replaces, for the caller to close outside the borrow.
    fn install(
        &mut self,
        controller: &ICoreWebView2Controller,
        webview: ICoreWebView2,
        generation: u32,
    ) -> Result<Option<ICoreWebView2Controller>, ConfigureError> {
        self.admit(generation)?;
        // A new WebView numbers its navigations afresh, and the controller it replaces
        // need not have gone through `forget_controller`.
        self.decided = DecidedNavigations::default();
        self.ready = Some(webview);
        Ok(self.controller.replace(controller.clone()))
    }

    /// Stops the preview for good (`stop_preview`). Whether this is the first stop: only
    /// that one hides the preview and tells the user — a hostile document can make a
    /// protection fail once per request, and each would otherwise raise the banner again
    /// (after the user dismissed it, too) and post another close.
    fn stop(&mut self) -> bool {
        self.ready = None;
        !std::mem::replace(&mut self.stopped, true)
    }

    /// A navigation we counted will never reach the guard (NavigateToString failed).
    /// Never below zero: a reset in between may already have dropped the count.
    fn take_back_permission(&mut self) {
        self.pending_self = self.pending_self.saturating_sub(1);
    }
}

/// Renderer crashes, counted per rendered content: a document that kills the renderer
/// is not re-rendered forever, even when it only does so after loading (a lazy https
/// image that runs out of memory, say). A successful load proves nothing about that.
#[derive(Default)]
struct RendererCrashes {
    /// `content_hash` of the HTML last handed to NavigateToString.
    content: Option<u64>,
    /// Crashes since `content` was first rendered.
    count: u32,
    /// The give-up has been reported in the current streak of content that gave up, so
    /// edits to a document that keeps killing the renderer raise the banner once.
    reported: bool,
}

impl RendererCrashes {
    /// `content` was handed to the WebView. The same content again (a re-render after a
    /// crash, a restart) keeps the count; different content starts it afresh, and if
    /// the previous content never gave up, the streak — and its banner — ends too.
    fn rendering(&mut self, content: u64) {
        if self.content == Some(content) {
            return;
        }
        if self.count <= MAX_CRASH_RETRIES {
            self.reported = false;
        }
        self.content = Some(content);
        self.count = 0;
    }

    /// The renderer died: what to do, and whether this give-up is the streak's first
    /// (the one to put up the banner for).
    fn crashed(&mut self) -> (CrashResponse, bool) {
        let response = crash_response(CrashedProcess::Renderer, self.count, 0);
        self.count = self.count.saturating_add(1);
        let report = response == CrashResponse::GiveUp && !std::mem::replace(&mut self.reported, true);
        (response, report)
    }
}

/// Identifies rendered HTML for `RendererCrashes`. Only compared within one process.
fn content_hash(html: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    html.hash(&mut h);
    h.finish()
}

/// How long a navigation we started may take to reach NavigationStarting. WebView2 is
/// not documented to raise NavigationStarting for every NavigateToString (one superseded
/// by the next may never get there); a count left raised by such a one would admit the
/// document's own next navigation. Generous, because expiring too early cancels one of
/// our own renders (the next edit renders again): NavigationStarting normally follows
/// within milliseconds.
const PENDING_EXPIRY: std::time::Duration = std::time::Duration::from_secs(10);

/// Whether a raised count is stale. Expiry never resets the counter early when a new
/// navigation was issued: `since` is the time of the newest one.
fn pending_expired(pending: u32, since: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    pending > 0 && since.is_some_and(|t| now.saturating_duration_since(t) > PENDING_EXPIRY)
}

const MAX_CRASH_RETRIES: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CrashedProcess {
    Renderer,
    Browser,
    Other,
}

#[derive(Debug, PartialEq, Eq)]
enum CrashResponse {
    Rerender,
    Restart,
    GiveUp,
    Ignore,
}

/// What to do about a dead WebView2 process, given how many times that has already
/// happened. Bounded both ways: a document that reliably kills the renderer, or a
/// runtime that keeps dying, must not turn into an endless respawn loop.
fn crash_response(process: CrashedProcess, renderer_crashes: u32, browser_restarts: u32) -> CrashResponse {
    match process {
        CrashedProcess::Renderer if renderer_crashes < MAX_CRASH_RETRIES => CrashResponse::Rerender,
        CrashedProcess::Browser if browser_restarts < MAX_CRASH_RETRIES => CrashResponse::Restart,
        CrashedProcess::Renderer | CrashedProcess::Browser => CrashResponse::GiveUp,
        CrashedProcess::Other => CrashResponse::Ignore,
    }
}

/// Recovers from a dead process, on the main window's own message (never inside the
/// WebView2 callback that reported it).
pub fn on_process_failed(app: &App, browser: bool, generation: u32) {
    let process = if browser { CrashedProcess::Browser } else { CrashedProcess::Renderer };
    let (response, report) = {
        let mut p = app.preview.borrow_mut();
        if p.stopped {
            // Recovery would bring the preview back; it stays stopped.
            log::error("PreviewProcessFailed", "preview is stopped; not recovering");
            return;
        }
        // About a controller already replaced (a duplicated notice, or one that arrived
        // after a restart): counting it would use up a retry and start yet another browser.
        if generation != p.generation {
            log::error(
                "PreviewProcessFailed",
                format!("ignored a notice from start {generation} (now {})", p.generation),
            );
            return;
        }
        // Whatever was in flight died with the process.
        p.reset_in_flight();
        match process {
            CrashedProcess::Renderer => p.renderer.crashed(),
            _ => {
                let response = crash_response(process, 0, p.restarts);
                p.restarts += 1;
                (response, true)
            }
        }
    };
    match response {
        CrashResponse::Rerender => {
            log::error("PreviewProcessFailed", "render process exited; re-rendering");
            app.refresh_preview();
        }
        CrashResponse::Restart => {
            log::error("PreviewProcessFailed", "browser process exited; restarting");
            close(app);
            start(app, app.main_hwnd());
        }
        CrashResponse::GiveUp if browser => {
            close(app);
            app.report_error(
                "PreviewProcessFailed",
                "プレビューの処理が繰り返し停止したため、再起動をやめました。編集と保存は引き続き行えます。",
                None,
            );
        }
        // Not re-rendered automatically; the next edit renders different content, which
        // starts the count afresh. Reported once per streak: every edit can land here again.
        CrashResponse::GiveUp => {
            if !report {
                log::error("PreviewProcessFailed", "render process exited again; still not re-rendering");
            } else {
                app.report_error(
                    "PreviewProcessFailed",
                    "この文書を表示するとプレビューの処理が停止するため、自動での再表示をやめました。編集と保存は引き続き行えます。",
                    None,
                );
            }
        }
        CrashResponse::Ignore => {}
    }
}

/// Schemes NavigateToString can never produce, so a navigation carrying one can only
/// have come from the document itself. Deliberately a denylist ANDed onto the counter,
/// never an allowlist on the URI's shape: NavigateToString's URI is
/// `data:text/html;...`, not `about:blank`, and an allowlist that guessed wrong once
/// cancelled every render and left the preview blank.
const BLOCKED_SCHEMES: [&str; 6] = ["http:", "https:", "file:", "ftp:", "ws:", "wss:"];

fn uses_blocked_scheme(uri: &str) -> bool {
    BLOCKED_SCHEMES.iter().any(|s| render::has_scheme(uri, s))
}

/// The guard, as a pure decision. Both conditions only ever deny; neither can admit a
/// navigation the counter would not.
///
/// Deliberately NOT a condition: IsUserInitiated. WebView2 documents navigations
/// started through its APIs — NavigateToString included — as user initiated, so gating
/// on it would cancel every render as soon as a runtime behaves as documented: the
/// blank-preview failure MyWinApp already had once.
fn navigation_allowed(pending_self: u32, uri: &str) -> bool {
    pending_self > 0 && !uses_blocked_scheme(uri)
}

/// What the guard did with a navigation. Recorded only after deciding, and read only by
/// NavigationCompleted's logging: it never feeds back into the guard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GuardDecision {
    Allowed,
    /// A copy button, or a navigation the guard blocked (and recorded as blocked).
    Cancelled,
}

/// How many decisions are kept. A navigation normally completes within moments and
/// leaves the list then; this only bounds the ones that never do.
const DECIDED_KEPT: usize = 32;

/// The guard's decisions about navigations that have not completed yet, by id.
#[derive(Default)]
struct DecidedNavigations(std::collections::VecDeque<(u64, GuardDecision)>);

impl DecidedNavigations {
    /// A second decision about the same id (a redirect raises NavigationStarting again
    /// with it) replaces the first: only the latest says how the navigation ends.
    fn record(&mut self, id: u64, decision: GuardDecision) {
        self.take(id);
        if self.0.len() >= DECIDED_KEPT {
            self.0.pop_front();
        }
        self.0.push_back((id, decision));
    }

    /// The decision about `id`, which leaves the list: a navigation completes once.
    fn take(&mut self, id: u64) -> Option<GuardDecision> {
        let at = self.0.iter().position(|&(i, _)| i == id)?;
        self.0.remove(at).map(|(_, d)| d)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.len()
    }
}

#[derive(Debug, PartialEq, Eq)]
enum FailedNavigation {
    /// Routine, so not recorded: the guard cancelled it (WebView2 reports every cancel
    /// as a failed completion, a copy button's on every click; a blocked one was already
    /// recorded as `PreviewNavigationBlocked`), or a newer render of ours overtook it.
    Expected,
    /// The newest render of ours: the user is told (once).
    Newest,
    /// Neither let through nor cancelled by the guard: not routine, so recorded.
    Unknown,
}

/// Sorts a failed NavigationCompleted. `newest`: it carries the id of the newest render
/// the guard let through, and no newer one is on its way.
fn classify_failed_navigation(decision: Option<GuardDecision>, newest: bool) -> FailedNavigation {
    match decision {
        Some(GuardDecision::Cancelled) => FailedNavigation::Expected,
        _ if newest => FailedNavigation::Newest,
        Some(GuardDecision::Allowed) => FailedNavigation::Expected,
        None => FailedNavigation::Unknown,
    }
}

/// Whether a request the preview makes may go out. The same denylist as the guard
/// (our own document is a `data:` URI and never matches), with one exception: https
/// images, the risk accepted in `render.rs`'s CSP comment. Everything else on a
/// network scheme — navigations, prefetches, frames, CSP-exempt fetches — is answered
/// locally and never sent.
fn request_allowed(context: COREWEBVIEW2_WEB_RESOURCE_CONTEXT, uri: &str) -> bool {
    !uses_blocked_scheme(uri)
        || (context == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE && render::has_scheme(uri, "https:"))
}

/// The request filter's decision for one request; every `Err` becomes a denial.
fn allow_request(args: &ICoreWebView2WebResourceRequestedEventArgs) -> windows::core::Result<bool> {
    let mut uri = PWSTR::null();
    let mut context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
    unsafe {
        args.Request()?.Uri(&mut uri)?;
        args.ResourceContext(&mut context)?;
    }
    let uri = take_pwstr(uri);
    let allowed = request_allowed(context, &uri);
    if !allowed {
        log::error("PreviewRequestBlocked", format!("blocked request to {}", describe_uri(&uri)));
    }
    Ok(allowed)
}

const STOPPED: &str = "プレビューの安全確認に失敗したため、プレビューを停止しました。編集と保存は引き続き行えます。";

/// The guard could not enforce a denial. Fail closed: no further document is ever
/// loaded, and the preview is hidden so whatever got through cannot be seen or used.
/// Should even hiding fail, the controller is closed, taking the content with it —
/// from the main window's message, as this runs inside a WebView2 handler.
/// Only the first call acts; later ones are logged (`Preview::stop`).
fn stop_preview(context: &str, e: &windows::core::Error) {
    let app = app();
    let controller = {
        let mut p = app.preview.borrow_mut();
        if !p.stop() {
            log::error(context, format!("preview already stopped: {e}"));
            return;
        }
        p.controller.clone()
    };
    if let Some(c) = controller
        && let Err(hide) = unsafe { c.SetIsVisible(false) }
    {
        log::error("stop_preview SetIsVisible", &hide);
        let posted = unsafe { PostMessageW(Some(app.main_hwnd()), WM_APP_PREVIEW_CLOSE, WPARAM(0), LPARAM(0)) };
        log::if_err("stop_preview PostMessage", posted);
    }
    app.report_error(context, STOPPED, Some(e));
}

/// The guard's decision for one NavigationStarting. Every way of failing to decide is
/// an `Err`, which the caller turns into a cancel — the guard must fail closed.
fn allow_navigation(args: &ICoreWebView2NavigationStartingEventArgs) -> windows::core::Result<bool> {
    let mut uri = PWSTR::null();
    let mut id = 0u64;
    unsafe {
        args.Uri(&mut uri)?;
        args.NavigationId(&mut id)?;
    }
    let uri = take_pwstr(uri);
    let app = app();
    // A code block's copy button. Never a navigation, and decided before the counter so
    // a click cannot consume the permission of a render in flight. No borrow is held:
    // copying can put up the error banner.
    if render::is_copy_link(&uri) {
        app.copy_code_block(&uri);
        app.preview.borrow_mut().decided.record(id, GuardDecision::Cancelled);
        return Ok(false);
    }
    let mut p = app.preview.borrow_mut();
    if !navigation_allowed(p.pending_now(), &uri) {
        log::error("PreviewNavigationBlocked", format!("blocked navigation to {}", describe_uri(&uri)));
        p.decided.record(id, GuardDecision::Cancelled);
        return Ok(false);
    }
    p.pending_self -= 1;
    p.latest_id = id;
    p.decided.record(id, GuardDecision::Allowed);
    Ok(true)
}

/// A guard's own action (cancel, handled) failed: what it was meant to stop may get
/// through, so the preview stops. Whether it took effect, so the caller logs "blocked"
/// only for what was (the failure is logged by `stop_preview`).
#[must_use]
fn enforce(context: &str, result: windows::core::Result<()>) -> bool {
    match result {
        Ok(()) => true,
        Err(e) => {
            stop_preview(context, &e);
            false
        }
    }
}

/// The URI an event names, for the log. One that cannot be read says why, rather than
/// passing for an event that named none.
fn event_uri(read: impl FnOnce(&mut PWSTR) -> windows::core::Result<()>) -> String {
    let mut uri = PWSTR::null();
    match read(&mut uri) {
        Ok(()) => describe_uri(&take_pwstr(uri)),
        Err(e) => format!("(uri を取得できませんでした: {e})"),
    }
}

fn describe_uri(uri: &str) -> String {
    const LIMIT: usize = 200;
    match uri.char_indices().nth(LIMIT) {
        _ if uri.is_empty() => "(uri なし)".into(),
        Some((i, _)) => format!("{}…(以下省略)", &uri[..i]),
        None => uri.to_string(),
    }
}

/// Why a creation callback brought no object: its error, or — when it reported success
/// anyway — that, rather than a bare `Ok(())` in the log.
fn init_failure(result: windows::core::Result<()>, what: &str) -> String {
    match result {
        Err(e) => e.to_string(),
        Ok(()) => format!("reported success but returned no {what}"),
    }
}

const INIT_FAILED: &str = "プレビューを初期化できませんでした。WebView2 ランタイムがインストールされているか確認してください。編集は引き続き行えます。";

pub fn start(this: &App, parent: HWND) {
    let generation = {
        let mut p = this.preview.borrow_mut();
        p.generation = p.generation.wrapping_add(1);
        p.generation
    };
    let data_dir = std::env::var_os("LOCALAPPDATA")
        .map(|d| std::path::PathBuf::from(d).join("MyMDedit").join("WebView2"))
        .unwrap_or_else(|| std::env::temp_dir().join("MyMDedit-WebView2"));

    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |result, env| {
        let env = match (result, env) {
            (Ok(()), Some(env)) => env,
            (r, _) => {
                app().report_error("CreateCoreWebView2Environment", INIT_FAILED, Some(&init_failure(r, "environment")));
                return Ok(());
            }
        };
        let env_for_configure = env.clone();
        let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |result, controller| {
            match (result, controller) {
                (Ok(()), Some(controller)) => {
                    if let Err(e) = configure(&controller, &env_for_configure, generation) {
                        // Never stored, so nothing else would close it: its child window
                        // would linger over the preview's area.
                        log::if_err("ConfigureWebView2 Close", unsafe { controller.Close() });
                        match e {
                            // On purpose: nothing failed that the user has not already
                            // been told about.
                            ConfigureError::Superseded => {
                                log::error("ConfigureWebView2", "superseded by a newer start")
                            }
                            ConfigureError::Stopped => log::error("ConfigureWebView2", "the preview was stopped"),
                            ConfigureError::WebView(e) => {
                                app().report_error("ConfigureWebView2", INIT_FAILED, Some(&e))
                            }
                        }
                    }
                }
                (r, _) => app().report_error(
                    "CreateCoreWebView2Controller",
                    INIT_FAILED,
                    Some(&init_failure(r, "controller")),
                ),
            }
            Ok(())
        }));
        if let Err(e) = create_controller(&env, parent, &handler) {
            app().report_error("CreateCoreWebView2Controller", INIT_FAILED, Some(&e));
        }
        Ok(())
    }));

    let options: ICoreWebView2EnvironmentOptions = CoreWebView2EnvironmentOptions::default().into();
    let created = unsafe {
        CreateCoreWebView2EnvironmentWithOptions(None, &HSTRING::from(data_dir.as_os_str()), &options, &handler)
    };
    if let Err(e) = created {
        this.report_error("CreateCoreWebView2EnvironmentWithOptions", INIT_FAILED, Some(&e));
    }
}

/// The preview runs InPrivate: its profile keeps history, downloads and cache in memory
/// only. The page is a `data:` URI holding the whole rendered document, and a normal
/// profile wrote it to disk — every download the preview cancelled still left a
/// History row whose `tab_url` was that URI, long after the document itself was gone.
fn create_controller(
    env: &ICoreWebView2Environment,
    parent: HWND,
    handler: &ICoreWebView2CreateCoreWebView2ControllerCompletedHandler,
) -> windows::core::Result<()> {
    unsafe {
        if let Ok(env10) = env.cast::<ICoreWebView2Environment10>() {
            let options = env10.CreateCoreWebView2ControllerOptions()?;
            options.SetIsInPrivateModeEnabled(true)?;
            return env10.CreateCoreWebView2ControllerWithOptions(parent, &options, handler);
        }
        log::error(
            "CreateCoreWebView2Controller",
            "ICoreWebView2Environment10 unavailable; the preview profile is persistent",
        );
        env.CreateCoreWebView2Controller(parent, handler)
    }
}

/// Why `configure` did not install a controller. Its own decisions to stop are not
/// errors from WebView2: a dedicated type, rather than an HRESULT such as E_ABORT that
/// a WebView2 call could also return, keeps a real failure from passing for one.
#[derive(Debug)]
enum ConfigureError {
    /// A newer `start` is under way.
    Superseded,
    /// The preview was stopped (`stop_preview`) and stays stopped.
    Stopped,
    WebView(windows::core::Error),
}

impl From<windows::core::Error> for ConfigureError {
    fn from(e: windows::core::Error) -> Self {
        ConfigureError::WebView(e)
    }
}

fn configure(
    controller: &ICoreWebView2Controller,
    env: &ICoreWebView2Environment,
    generation: u32,
) -> Result<(), ConfigureError> {
    let webview = install_protections(controller, env, generation)?;
    show(controller, webview, generation)
}

/// Every setting and handler the preview's security rests on, before anything is shown.
fn install_protections(
    controller: &ICoreWebView2Controller,
    env: &ICoreWebView2Environment,
    generation: u32,
) -> windows::core::Result<ICoreWebView2> {
    let webview = unsafe { controller.CoreWebView2()? };
    unsafe {
        let settings = webview.Settings()?;
        // Ctrl+wheel over the preview does nothing; zoom is driven from the editor and
        // the window-wide shortcuts only.
        settings.SetIsZoomControlEnabled(false)?;
        // Scripts in the document never run. ExecuteScript (zoom/scroll below) is
        // documented to be unaffected by this.
        settings.SetIsScriptEnabled(false)?;
        settings.SetIsStatusBarEnabled(false)?;
        // Everything the preview does not use is off rather than left at the runtime's
        // default. DevTools above all: F12 or "Inspect" opened a console on the
        // document, undoing the no-script premise with one keystroke.
        settings.SetAreDevToolsEnabled(false)?;
        settings.SetIsWebMessageEnabled(false)?;
        settings.SetAreHostObjectsAllowed(false)?;
        if let Ok(s4) = settings.cast::<ICoreWebView2Settings4>() {
            // A hostile document can contain a form; nothing of the user's may land in it.
            s4.SetIsGeneralAutofillEnabled(false)?;
            s4.SetIsPasswordAutosaveEnabled(false)?;
        } else {
            // Every protection that is skipped on an older runtime says so: a silent
            // skip looks the same as one that is in place.
            log::error(
                "ConfigureWebView2",
                "ICoreWebView2Settings4 unavailable; autofill stays at the runtime default",
            );
        }
        // A file dropped on the preview would otherwise be navigated to (a page change the
        // navigation guard then has to stop). Refused, the drop ends here: it does not
        // reach the main window either, so a file dropped on the preview is not opened.
        if let Ok(c4) = controller.cast::<ICoreWebView2Controller4>() {
            c4.SetAllowExternalDrop(false)?;
        } else {
            log::error(
                "ConfigureWebView2",
                "ICoreWebView2Controller4 unavailable; a file dropped on the preview is left to the navigation guard",
            );
        }
    }

    // Each handler is built outside any `unsafe` block and registered in one of its own:
    // a closure runs long after its enclosing block, so the FFI calls it makes carry their
    // own `unsafe`, and an outer block around it would make rustc call those unnecessary.
    let mut token = 0i64;
    let navigation_starting = NavigationStartingEventHandler::create(Box::new(|_, args| {
        let Some(args) = args else { return Ok(()) };
        let allow = allow_navigation(&args).unwrap_or_else(|e| {
            // WebView2 ignores a handler's error and lets the navigation proceed,
            // so an early `?` here would fail open.
            log::error("PreviewNavigationBlocked", format!("could not inspect navigation, cancelling: {e}"));
            false
        });
        if !allow && let Err(e) = unsafe { args.SetCancel(true) } {
            stop_preview("PreviewNavigationGuard", &e);
        }
        Ok(())
    }));
    unsafe { webview.add_NavigationStarting(&navigation_starting, &mut token)? };

    // The only layer that stops traffic (see the module comment). Every request on a
    // network scheme is filtered, from every source, and anything not allowed gets a
    // local 403 instead of going out.
    if let Ok(wv22) = webview.cast::<ICoreWebView2_22>() {
        unsafe {
            wv22.AddWebResourceRequestedFilterWithRequestSourceKinds(
                w!("*"),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
            )?
        };
    } else {
        log::error("ConfigureWebView2", "ICoreWebView2_22 unavailable; request filter covers document requests only");
        unsafe { webview.AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)? };
    }
    let env = env.clone();
    let web_resource_requested = WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else { return Ok(()) };
        let allow = allow_request(&args).unwrap_or_else(|e| {
            log::error("PreviewRequestBlocked", format!("could not inspect request, blocking: {e}"));
            false
        });
        if !allow {
            let blocked = unsafe {
                env.CreateWebResourceResponse(None, 403, w!("Blocked"), w!(""))
                    .and_then(|response| args.SetResponse(&response))
            };
            if let Err(e) = blocked {
                stop_preview("PreviewRequestFilter", &e);
            }
        }
        Ok(())
    }));
    unsafe { webview.add_WebResourceRequested(&web_resource_requested, &mut token)? };

    // Frame navigations never reach NavigationStarting. Nothing this app renders
    // needs a frame, so none may navigate.
    let frame_navigation_starting = NavigationStartingEventHandler::create(Box::new(|_, args| {
        let Some(args) = args else { return Ok(()) };
        if enforce("PreviewFrameNavigationGuard", unsafe { args.SetCancel(true) }) {
            let uri = event_uri(|uri| unsafe { args.Uri(uri) });
            log::error("PreviewFrameNavigationBlocked", format!("blocked frame navigation to {uri}"));
        }
        Ok(())
    }));
    unsafe { webview.add_FrameNavigationStarting(&frame_navigation_starting, &mut token)? };

    // `<a href="data:…" download>` starts a download without any NavigationStarting
    // and, for file types the runtime does not warn about, saves it to the user's
    // Downloads folder unasked. Required, not best-effort: nothing else sees this
    // path, so a runtime without the event must not show the preview at all.
    let download_starting = DownloadStartingEventHandler::create(Box::new(|_, args| {
        let Some(args) = args else { return Ok(()) };
        if enforce("PreviewDownloadGuard", unsafe { args.SetCancel(true).and_then(|()| args.SetHandled(true)) }) {
            log::error("PreviewDownloadBlocked", "blocked a download");
        }
        Ok(())
    }));
    let wv4 = webview.cast::<ICoreWebView2_4>()?;
    unsafe { wv4.add_DownloadStarting(&download_starting, &mut token)? };

    // An https image is the one request allowed out, and its server can ask for a
    // client certificate; unhandled, WebView2 shows the certificate picker, and the
    // one the user picks (a corporate certificate names its owner) goes to the
    // document's author. Required for the same reason as DownloadStarting.
    let client_certificate_requested = ClientCertificateRequestedEventHandler::create(Box::new(|_, args| {
        let Some(args) = args else { return Ok(()) };
        if enforce("PreviewClientCertificateGuard", unsafe { args.SetCancel(true) }) {
            log::error("PreviewClientCertificateBlocked", "refused a client certificate request");
        }
        Ok(())
    }));
    let wv5 = webview.cast::<ICoreWebView2_5>()?;
    unsafe { wv5.add_ClientCertificateRequested(&client_certificate_requested, &mut token)? };

    // Ctrl/Shift/middle-click, target="_blank" and the context menu's "open in new
    // window" bypass NavigationStarting entirely: WebView2 opens a popup that inherits
    // neither IsScriptEnabled=false nor the CSP. Never let one be created.
    let new_window_requested = NewWindowRequestedEventHandler::create(Box::new(|_, args| {
        let Some(args) = args else { return Ok(()) };
        if enforce("PreviewNewWindowGuard", unsafe { args.SetHandled(true) }) {
            let uri = event_uri(|uri| unsafe { args.Uri(uri) });
            log::error("PreviewNewWindowBlocked", format!("blocked new window for {uri}"));
        }
        Ok(())
    }));
    unsafe { webview.add_NewWindowRequested(&new_window_requested, &mut token)? };

    // mailto:, ms-settings: and other OS protocols leave through this event, which a
    // navigation that slipped into the counter's window would otherwise reach.
    if let Ok(wv18) = webview.cast::<ICoreWebView2_18>() {
        let launching_external_uri_scheme = LaunchingExternalUriSchemeEventHandler::create(Box::new(|_, args| {
            let Some(args) = args else { return Ok(()) };
            if enforce("PreviewExternalSchemeGuard", unsafe { args.SetCancel(true) }) {
                log::error("PreviewExternalSchemeBlocked", "blocked an external URI scheme launch");
            }
            Ok(())
        }));
        unsafe { wv18.add_LaunchingExternalUriScheme(&launching_external_uri_scheme, &mut token)? };
    } else {
        log::error(
            "ConfigureWebView2",
            "ICoreWebView2_18 unavailable; external URI schemes are stopped by the navigation guard alone",
        );
    }

    // The other way an https image's server can ask the user for something: a 401
    // with Basic/NTLM authentication. Unhandled, the runtime decides whether to show a
    // credential prompt — answered, the user's name and password would go to the
    // document's author. Refused like the client certificate above.
    if let Ok(wv10) = webview.cast::<ICoreWebView2_10>() {
        let basic_authentication_requested = BasicAuthenticationRequestedEventHandler::create(Box::new(|_, args| {
            let Some(args) = args else { return Ok(()) };
            if enforce("PreviewBasicAuthenticationGuard", unsafe { args.SetCancel(true) }) {
                let uri = event_uri(|uri| unsafe { args.Uri(uri) });
                log::error("PreviewBasicAuthenticationBlocked", format!("refused authentication for {uri}"));
            }
            Ok(())
        }));
        unsafe { wv10.add_BasicAuthenticationRequested(&basic_authentication_requested, &mut token)? };
    } else {
        log::error(
            "ConfigureWebView2",
            "ICoreWebView2_10 unavailable; authentication requests are left to the runtime",
        );
    }

    let process_failed = ProcessFailedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else { return Ok(()) };
        // WebView2 drops a handler's Err without a word; a failure here would stop
        // crash recovery silently, so it is logged instead.
        log::if_err("PreviewProcessFailed", on_process_failed_event(&args, generation));
        Ok(())
    }));
    unsafe { webview.add_ProcessFailed(&process_failed, &mut token)? };

    let navigation_completed = NavigationCompletedEventHandler::create(Box::new(|_, args| {
        let Some(args) = args else { return Ok(()) };
        log::if_err("PreviewNavigationCompleted", on_navigation_completed(&args));
        Ok(())
    }));
    unsafe { webview.add_NavigationCompleted(&navigation_completed, &mut token)? };

    // Keyboard focus inside the WebView never reaches the main window's accelerator
    // table, so forward the app's shortcuts from here.
    let accelerator_key_pressed = AcceleratorKeyPressedEventHandler::create(Box::new(|_, args| {
        let Some(args) = args else { return Ok(()) };
        log::if_err("PreviewAcceleratorKeyPressed", on_accelerator_key(&args));
        Ok(())
    }));
    unsafe { controller.add_AcceleratorKeyPressed(&accelerator_key_pressed, &mut token)? };
    Ok(webview)
}

/// Shows a fully protected controller and makes it the preview's — unless the preview
/// was stopped or a newer start superseded this one meanwhile.
fn show(controller: &ICoreWebView2Controller, webview: ICoreWebView2, generation: u32) -> Result<(), ConfigureError> {
    let app = app();
    // Stopped: only a restart gets here after a stop, and on_process_failed refuses those;
    // should another path appear, it still never brings the preview back. Superseded: a
    // newer start or a close is under way. Either way the caller closes this controller.
    let (bounds, background) = {
        let p = app.preview.borrow();
        p.admit(generation)?;
        (p.bounds, p.background)
    };
    unsafe {
        log::if_err("ConfigureWebView2 SetBounds", controller.SetBounds(bounds));
        apply_background(controller, background);
        controller.SetIsVisible(true)?;
    }
    // Asked again: the calls above hand control to WebView2, and a stop or close that
    // got in meanwhile must not be undone by setting `ready` on the answer from before.
    let previous = app.preview.borrow_mut().install(controller, webview, generation)?;
    // A controller from an earlier start that nobody closed: its child window would
    // otherwise linger. (No borrow is held: Close can call back into the app.)
    if let Some(old) = previous {
        log::if_err("ConfigureWebView2 Close previous", unsafe { old.Close() });
    }
    app.refresh_preview();
    Ok(())
}

/// `generation` is the `start` whose controller raised the event: carried with the notice,
/// so one about a controller already replaced cannot count as a crash of the current one.
fn on_process_failed_event(args: &ICoreWebView2ProcessFailedEventArgs, generation: u32) -> windows::core::Result<()> {
    let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
    unsafe { args.ProcessFailedKind(&mut kind)? };
    let process = if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED {
        CrashedProcess::Renderer
    } else if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED {
        CrashedProcess::Browser
    } else {
        CrashedProcess::Other
    };
    if process == CrashedProcess::Other {
        log::error("PreviewProcessFailed", format!("ignored process failure kind {}", kind.0));
        return Ok(());
    }
    // Handled after this callback returns: recovery closes the controller that is
    // raising this very event, which must not happen from inside it.
    let wparam = WPARAM(if process == CrashedProcess::Browser { 1 } else { 0 });
    unsafe { PostMessageW(Some(app().main_hwnd()), WM_APP_PREVIEW_FAILED, wparam, LPARAM(generation as isize)) }
}

fn on_navigation_completed(args: &ICoreWebView2NavigationCompletedEventArgs) -> windows::core::Result<()> {
    let mut ok = BOOL::default();
    let mut id = 0u64;
    let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
    unsafe {
        args.IsSuccess(&mut ok)?;
        args.NavigationId(&mut id)?;
        args.WebErrorStatus(&mut status)?;
    }
    let app = app();
    let decision = app.preview.borrow_mut().decided.take(id);
    if !ok.as_bool() {
        // Every navigation the guard cancels lands here (a copy button on every click),
        // as does a render a newer one overtook: routine, and not recorded. Only the
        // newest render we started is worth telling the user about.
        let report = {
            let mut p = app.preview.borrow_mut();
            let newest = p.pending_now() == 0 && id == p.latest_id;
            match classify_failed_navigation(decision, newest) {
                FailedNavigation::Expected => false,
                FailedNavigation::Unknown => {
                    log::error(
                        "PreviewNavigationCompleted",
                        format!("navigation {id} the guard never decided on failed: {}", status.0),
                    );
                    false
                }
                FailedNavigation::Newest if p.navigation_failure_reported => {
                    log::error("PreviewNavigationCompleted", format!("navigation failed: {}", status.0));
                    false
                }
                FailedNavigation::Newest => {
                    p.navigation_failure_reported = true;
                    true
                }
            }
        };
        if report {
            app.report_error(
                "PreviewNavigationCompleted",
                &format!("プレビューを表示できませんでした。({}) 編集は引き続き行えます。", status.0),
                None,
            );
        }
        return Ok(());
    }
    {
        // Not a reason to reset the renderer-crash count: a document can kill the
        // renderer after loading (`RendererCrashes`).
        app.preview.borrow_mut().navigation_failure_reported = false;
    }
    sync_view(&app);
    Ok(())
}

fn on_accelerator_key(args: &ICoreWebView2AcceleratorKeyPressedEventArgs) -> windows::core::Result<()> {
    let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
    let mut vk = 0u32;
    unsafe {
        args.KeyEventKind(&mut kind)?;
        args.VirtualKey(&mut vk)?;
    }
    if kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN && kind != COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN {
        return Ok(());
    }
    // The accelerator table never matches with Alt held (no entry has FALT), so neither
    // does this: AltGr is Ctrl+Alt, and AltGr+S must not save.
    if unsafe { GetKeyState(VK_MENU.0 as i32) } < 0 {
        return Ok(());
    }
    let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
    let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
    if let Some(cmd) = crate::app::accelerator_command(vk as u16, ctrl, shift) {
        unsafe { args.SetHandled(true)? };
        app().post_command(cmd);
    }
    Ok(())
}

/// Pushes `html` into the preview. The single place that calls NavigateToString.
pub fn navigate(app: &App, html: &str) {
    // Security: `ready` only holds the WebView once every protection is in place — a
    // half-configured WebView must never load a hostile document.
    let Some(webview) = app.preview.borrow().ready.clone() else { return };

    // Counted immediately before the call; the guard consumes it.
    {
        let mut p = app.preview.borrow_mut();
        p.pending_self = p.pending_self.saturating_add(1);
        p.pending_since = Some(std::time::Instant::now());
    }
    let result = unsafe { webview.NavigateToString(&HSTRING::from(html)) };
    let mut p = app.preview.borrow_mut();
    match result {
        Ok(()) => {
            p.update_failure_reported = false;
            p.renderer.rendering(content_hash(html));
        }
        Err(e) => {
            // No navigation will start, so nothing would consume the count — leaving it
            // raised would hand the permission to whatever navigates next.
            p.take_back_permission();
            // NavigateToString rejects strings over ~2MB. Report once per failing
            // streak: this runs per keystroke.
            if p.update_failure_reported {
                log::error("NavigateToString", &e);
                return;
            }
            p.update_failure_reported = true;
            drop(p);
            let message = if e.code() == windows::Win32::Foundation::E_INVALIDARG {
                "プレビューを更新できませんでした。文書が大きすぎる可能性があります（プレビューの上限は約2MBです）。編集内容は保持されています。".to_string()
            } else {
                format!("プレビューを更新できませんでした。({}) 編集内容は保持されています。", e.message())
            };
            app.report_error("NavigateToString", &message, Some(&e));
        }
    }
}

/// Applies the zoom and then the editor's scroll ratio to the preview, in one script
/// so the order (zoom first — it changes the document height) can never invert.
///
/// While a script is in flight, further requests collapse into one re-run after it
/// completes, which paces the updates to whatever the WebView can absorb.
pub fn sync_view(this: &App) {
    let (webview, ticket) = {
        let mut p = this.preview.borrow_mut();
        let Some(webview) = p.ready.clone() else { return };
        let Some(ticket) = p.begin_script() else { return };
        (webview, ticket)
    };
    let (zoom, ratio) = this.view_state();
    let script = format!(
        "document.body.style.zoom='{zoom}%';(function(){{var e=document.scrollingElement||document.documentElement;\
         var m=e.scrollHeight-e.clientHeight;e.scrollTop=m>0?m*{ratio}:0;}})()"
    );
    // The ticket travels with the completion, as the generation does with ProcessFailed:
    // one that arrives after a crash or close is about a script already forgotten.
    let handler = ExecuteScriptCompletedHandler::create(Box::new(move |result, _| {
        record_script(SCRIPT_COMPLETION, result);
        let app = app();
        let again = app.preview.borrow_mut().finish_script(ticket);
        if again {
            sync_view(&app);
        }
        Ok(())
    }));
    // Recorded, not shown: a preview that fails to zoom/scroll degrades visibly on its
    // own, and a banner per scroll tick would be noise.
    let result = unsafe { webview.ExecuteScript(&HSTRING::from(script), &handler) };
    if result.is_err() {
        let mut p = this.preview.borrow_mut();
        if p.script_in_flight == Some(ticket) {
            p.script_in_flight = None;
        }
    }
    record_script(SCRIPT_CALL, result);
}

/// The scroll-sync script's call to `ExecuteScript` (`what` for `record_script`).
const SCRIPT_CALL: &str = "scroll sync call";
/// The scroll-sync script's completion (`what` for `record_script`).
const SCRIPT_COMPLETION: &str = "scroll sync completion";

/// Records a failure of the scroll-sync script, at `SCRIPT_CALL` or `SCRIPT_COMPLETION`.
/// The script runs on every scroll tick and zoom step, so a failure is recorded once per
/// place (`win::error_once`), not on every run.
fn record_script(what: &str, result: windows::core::Result<()>) {
    if let Err(e) = result {
        crate::win::error_once("ExecuteScript", what, e);
    }
}

/// The installed WebView2 Runtime's version (バージョン情報), or `None` without one.
pub fn runtime_version() -> Option<String> {
    let mut version = PWSTR::null();
    match unsafe { GetAvailableCoreWebView2BrowserVersionString(None, &mut version) } {
        Ok(()) if !version.is_null() => Some(take_pwstr(version)),
        Ok(()) => None,
        Err(e) => {
            log::error("GetAvailableCoreWebView2BrowserVersionString", &e);
            None
        }
    }
}

/// Called on every layout (each step of a resize), so a failure is recorded once
/// (`win::error_once`), not on every layout.
pub fn set_bounds(app: &App, bounds: RECT) {
    let controller = {
        let mut p = app.preview.borrow_mut();
        p.bounds = bounds;
        p.controller.clone()
    };
    if let Some(c) = controller
        && let Err(e) = unsafe { c.SetBounds(bounds) }
    {
        crate::win::error_once("Preview SetBounds", "preview bounds", e);
    }
}

pub fn set_background(app: &App, color: COLORREF) {
    let c = COREWEBVIEW2_COLOR {
        A: 255,
        R: (color.0 & 0xFF) as u8,
        G: ((color.0 >> 8) & 0xFF) as u8,
        B: ((color.0 >> 16) & 0xFF) as u8,
    };
    let controller = {
        let mut p = app.preview.borrow_mut();
        p.background = c;
        p.controller.clone()
    };
    if let Some(controller) = controller {
        apply_background(&controller, c);
    }
}

/// Sets the color the preview shows before (and around) the document. The one place
/// for it, so a failure is recorded the same way from `show` and `set_background`.
fn apply_background(controller: &ICoreWebView2Controller, color: COREWEBVIEW2_COLOR) {
    match controller.cast::<ICoreWebView2Controller2>() {
        Ok(c2) => log::if_err("Preview SetDefaultBackgroundColor", unsafe { c2.SetDefaultBackgroundColor(color) }),
        Err(e) => log::error("Preview ICoreWebView2Controller2", e),
    }
}

/// Called on every WM_MOVE / WM_MOVING (each step of a drag), so a failure is recorded
/// once (`win::error_once`), not on every step.
pub fn notify_moved(app: &App) {
    let controller = app.preview.borrow().controller.clone();
    if let Some(c) = controller {
        record_moved(unsafe { c.NotifyParentWindowPositionChanged() });
    }
}

fn record_moved(result: windows::core::Result<()>) {
    if let Err(e) = result {
        crate::win::error_once("Preview NotifyParentWindowPositionChanged", "preview position", e);
    }
}

pub fn close(app: &App) {
    // Whatever was in flight goes with the controller, including a start still creating
    // its own.
    let controller = app.preview.borrow_mut().forget_controller();
    if let Some(c) = controller {
        unsafe {
            log::if_err("Preview Close", c.Close());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Told on every WM_MOVE / WM_MOVING (each step of a drag): a failure is recorded once,
    /// not on every step.
    #[test]
    fn a_failed_move_notification_is_recorded_once() {
        record_moved(Err(windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "test")));
        assert!(crate::win::reported_once("Preview NotifyParentWindowPositionChanged", "preview position"));
    }

    /// `sync_view` runs on every scroll tick and zoom step: a failing script would
    /// otherwise write to error.log each time. The call and the completion are separate
    /// places, so that one's failure does not hide the other's.
    #[test]
    fn a_failed_scroll_sync_script_is_recorded_once_per_place() {
        let failed = || Err(windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "test"));
        record_script(SCRIPT_CALL, failed());
        assert!(crate::win::reported_once("ExecuteScript", SCRIPT_CALL));
        assert!(!crate::win::reported_once("ExecuteScript", SCRIPT_COMPLETION));
        record_script(SCRIPT_COMPLETION, failed());
        assert!(crate::win::reported_once("ExecuteScript", SCRIPT_COMPLETION));
    }

    #[test]
    fn a_successful_scroll_sync_script_records_nothing() {
        record_script(SCRIPT_CALL, Ok(()));
        record_script(SCRIPT_COMPLETION, Ok(()));
        assert!(!crate::win::reported_once("ExecuteScript", SCRIPT_CALL));
        assert!(!crate::win::reported_once("ExecuteScript", SCRIPT_COMPLETION));
    }

    #[test]
    fn blocks_remote_and_file_schemes_only() {
        assert!(uses_blocked_scheme("HTTPS://evil/"));
        assert!(uses_blocked_scheme("file:///C:/x"));
        assert!(!uses_blocked_scheme("data:text/html;charset=utf-8;base64,AAA"));
        assert!(!uses_blocked_scheme("about:blank"));
    }

    #[test]
    fn scheme_check_does_not_panic_on_non_ascii() {
        assert!(!uses_blocked_scheme("日本語"));
        assert!(!uses_blocked_scheme("ab日"));
    }

    #[test]
    fn guard_denies_unexpected_navigations() {
        assert!(navigation_allowed(1, "data:text/html;base64,AA"));
        assert!(!navigation_allowed(0, "data:text/html;base64,AA")); // not ours
        assert!(!navigation_allowed(1, "https://evil/")); // scheme we never produce
    }

    #[test]
    fn an_unused_navigation_permission_expires_and_only_ever_denies() {
        let t0 = std::time::Instant::now();
        let later = |s| t0 + std::time::Duration::from_secs(s);
        // Fresh: kept, so our own render in flight still gets through.
        assert!(!pending_expired(1, Some(t0), later(1)));
        // Never used, long after the newest navigation we issued: dropped.
        assert!(pending_expired(2, Some(t0), later(11)));
        // Nothing raised: nothing to drop (and expiry can never raise it).
        assert!(!pending_expired(0, Some(t0), later(11)));
        assert!(!pending_expired(1, None, later(11)));
        let mut p = Preview { pending_self: 1, pending_since: Some(t0 - PENDING_EXPIRY * 2), ..Default::default() };
        assert_eq!(p.pending_now(), 0);
        assert!(!navigation_allowed(p.pending_now(), "data:text/html;base64,AA"));
        let mut p = Preview { pending_self: 1, pending_since: Some(std::time::Instant::now()), ..Default::default() };
        assert_eq!(p.pending_now(), 1);
    }

    #[test]
    fn taking_back_a_permission_never_goes_below_zero() {
        // A reset (a crash) between counting a navigation and its NavigateToString failing:
        // below zero, the next render of ours would be cancelled.
        let mut p = Preview { pending_self: 1, ..Default::default() };
        p.reset_in_flight();
        p.take_back_permission();
        assert_eq!(p.pending_self, 0);
        p.pending_self = 2;
        p.take_back_permission();
        assert_eq!(p.pending_self, 1);
    }

    #[test]
    fn crashes_are_retried_a_bounded_number_of_times() {
        assert_eq!(crash_response(CrashedProcess::Renderer, 0, 0), CrashResponse::Rerender);
        assert_eq!(crash_response(CrashedProcess::Renderer, 2, 0), CrashResponse::Rerender);
        // A document that kills the renderer must not loop render → crash → render.
        assert_eq!(crash_response(CrashedProcess::Renderer, 3, 0), CrashResponse::GiveUp);
        assert_eq!(crash_response(CrashedProcess::Browser, 0, 2), CrashResponse::Restart);
        assert_eq!(crash_response(CrashedProcess::Browser, 0, 3), CrashResponse::GiveUp);
        // GPU/utility exits and a hung renderer leave our navigations alive: touch nothing.
        assert_eq!(crash_response(CrashedProcess::Other, 0, 0), CrashResponse::Ignore);
    }

    #[test]
    fn a_document_that_crashes_after_loading_still_hits_the_cap() {
        // load succeeds → renderer dies → re-render (same content) → load succeeds → …
        // A successful load is not a reason to start counting again (B3-1).
        let mut r = RendererCrashes::default();
        let doc = content_hash("<p>huge lazy image</p>");
        r.rendering(doc);
        for _ in 0..MAX_CRASH_RETRIES {
            assert_eq!(r.crashed(), (CrashResponse::Rerender, false));
            r.rendering(doc); // the re-render hands over the very same HTML
        }
        assert_eq!(r.crashed(), (CrashResponse::GiveUp, true));
        // Still the same content: no more re-renders, and the banner is not raised again.
        r.rendering(doc);
        assert_eq!(r.crashed(), (CrashResponse::GiveUp, false));
    }

    #[test]
    fn changed_content_is_rendered_again_without_a_second_banner() {
        let mut r = RendererCrashes::default();
        let a = content_hash("a");
        r.rendering(a);
        for _ in 0..=MAX_CRASH_RETRIES {
            r.crashed();
        }
        assert!(r.reported);
        // An edit: new content gets its retries back, but the streak's banner was shown.
        let b = content_hash("ab");
        r.rendering(b);
        assert_eq!(r.crashed(), (CrashResponse::Rerender, false));
        for _ in 1..MAX_CRASH_RETRIES {
            r.crashed();
        }
        assert_eq!(r.crashed(), (CrashResponse::GiveUp, false));
        // Content that did not give up ends the streak: the next give-up is reported.
        let c = content_hash("abc");
        r.rendering(c);
        let d = content_hash("abcd");
        r.rendering(d);
        assert!(!r.reported);
        for _ in 0..MAX_CRASH_RETRIES {
            assert_eq!(r.crashed().0, CrashResponse::Rerender);
        }
        assert_eq!(r.crashed(), (CrashResponse::GiveUp, true));
    }

    #[test]
    fn a_stale_script_completion_leaves_the_current_script_alone() {
        let mut p = Preview::default();
        let old = p.begin_script().unwrap();
        // A crash or close forgets it; a script on the new state is started.
        p.reset_in_flight();
        let new = p.begin_script().unwrap();
        // The old one's completion arrives late: the new script is still in flight.
        assert!(!p.finish_script(old));
        assert!(p.begin_script().is_none(), "busy must not be lowered by a stale completion");
        // The current one completes: the request collapsed meanwhile runs once more.
        assert!(p.finish_script(new));
        assert!(p.begin_script().is_some());
    }

    #[test]
    fn closing_supersedes_a_start_in_flight() {
        let mut p = Preview { generation: 7, ..Default::default() };
        let in_flight = p.generation;
        let ticket = p.begin_script().unwrap();
        assert!(p.forget_controller().is_none());
        assert_ne!(p.generation, in_flight, "show() of the start in flight must see Superseded");
        assert!(!p.finish_script(ticket));
    }

    #[test]
    fn a_controller_is_admitted_only_while_its_start_is_current_and_not_stopped() {
        // `show` asks before its WebView2 calls and again when it installs (B4-3): a stop
        // or close in between must still keep the controller out.
        let mut p = Preview { generation: 4, ..Default::default() };
        assert!(p.admit(4).is_ok());
        assert!(matches!(p.admit(3), Err(ConfigureError::Superseded)));
        p.forget_controller(); // a close (or a newer start) meanwhile
        assert!(matches!(p.admit(4), Err(ConfigureError::Superseded)));
        let current = p.generation;
        assert!(p.admit(current).is_ok());
        p.stop();
        assert!(matches!(p.admit(current), Err(ConfigureError::Stopped)));
    }

    #[test]
    fn only_the_first_stop_hides_and_reports() {
        // A hostile document can make the request filter fail once per request: the
        // banner (and the hide/close) belong to the first failure only (B4-5).
        let mut p = Preview::default();
        assert!(p.stop(), "the first stop must hide the preview and raise the banner");
        assert!(p.stopped && p.ready.is_none());
        assert!(!p.stop(), "a second stop must not raise the banner again");
        assert!(!p.stop());
        assert!(p.stopped, "nothing ever clears stopped");
    }

    #[test]
    fn requests_leave_only_as_https_images() {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_OTHER,
        };
        let image = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE;
        let document = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT;
        // The accepted risk (render.rs's CSP comment), and nothing wider.
        assert!(request_allowed(image, "https://example.com/a.png"));
        assert!(request_allowed(image, "HTTPS://example.com/a.png"));
        assert!(!request_allowed(image, "http://192.168.0.1/a.png"));
        // A <meta refresh> or a clicked link: the guard cancels the page change, but only
        // this filter keeps the request itself from being sent.
        assert!(!request_allowed(document, "http://192.168.0.1/reboot"));
        assert!(!request_allowed(document, "https://evil/"));
        assert!(!request_allowed(COREWEBVIEW2_WEB_RESOURCE_CONTEXT_OTHER, "https://evil/prefetch"));
        assert!(!request_allowed(image, "file:///C:/x.png"));
        // Our own render is a data: URI and must never be filtered out.
        assert!(request_allowed(document, "data:text/html;charset=utf-8;base64,AAA"));
        // Byte-wise prefix check: a multi-byte character at the cut must not panic (a
        // panic here aborts the process). Not a network scheme, so the denylist passes it.
        assert!(request_allowed(image, "ht日"));
    }

    #[test]
    fn own_render_is_allowed_even_if_reported_user_initiated() {
        // WebView2 documents API-initiated navigations as user initiated; gating on that
        // flag would cancel every NavigateToString the moment a runtime follows its docs.
        assert!(navigation_allowed(1, "data:text/html;base64,AA"));
    }

    #[test]
    fn truncates_long_uris() {
        assert_eq!(describe_uri(""), "(uri なし)");
        assert!(describe_uri(&"a".repeat(500)).ends_with("…(以下省略)"));
    }

    /// Every navigation the guard cancels comes back through NavigationCompleted as a
    /// failure (status 14, OPERATION_CANCELED): a copy button's on every click. The
    /// guard's own cancels and renders a newer one overtook are routine, and recording
    /// them filled error.log; a failure the guard never decided on still is recorded.
    #[test]
    fn only_failures_the_guard_did_not_cause_are_recorded() {
        use FailedNavigation::*;
        use GuardDecision::*;
        // A copy button, or a hostile navigation (already recorded as blocked).
        assert_eq!(classify_failed_navigation(Some(Cancelled), false), Expected);
        // Never the newest render, even should its id match: the guard cancelled it.
        assert_eq!(classify_failed_navigation(Some(Cancelled), true), Expected);
        // A render of ours a newer one overtook.
        assert_eq!(classify_failed_navigation(Some(Allowed), false), Expected);
        // The newest render failing is what the user is told about.
        assert_eq!(classify_failed_navigation(Some(Allowed), true), Newest);
        assert_eq!(classify_failed_navigation(None, true), Newest);
        // Nothing the guard let through or cancelled: not routine, so recorded.
        assert_eq!(classify_failed_navigation(None, false), Unknown);
    }

    #[test]
    fn decided_navigations_are_found_once_and_bounded() {
        let mut d = DecidedNavigations::default();
        d.record(3, GuardDecision::Cancelled);
        d.record(4, GuardDecision::Allowed);
        assert_eq!(d.take(3), Some(GuardDecision::Cancelled));
        // Each navigation completes once; a second completion for it is not the guard's.
        assert_eq!(d.take(3), None);
        assert_eq!(d.take(4), Some(GuardDecision::Allowed));
        // A navigation that never completes cannot grow it forever: the oldest go first.
        for id in 0..(DECIDED_KEPT as u64 + 5) {
            d.record(id, GuardDecision::Cancelled);
        }
        assert_eq!(d.len(), DECIDED_KEPT);
        assert_eq!(d.take(0), None);
        assert_eq!(d.take(DECIDED_KEPT as u64 + 4), Some(GuardDecision::Cancelled));
    }

    /// A new controller numbers its navigations afresh: the old one's decisions must not
    /// silence (or explain) the new one's failures.
    #[test]
    fn forgetting_the_controller_forgets_its_decisions() {
        let mut p = Preview::default();
        p.decided.record(1, GuardDecision::Cancelled);
        p.forget_controller();
        assert_eq!(p.decided.take(1), None);
    }

    /// The guard can decide about one id twice (a redirect raises NavigationStarting
    /// again with the same id). Only the latest decision holds: a stale Cancelled would
    /// silence the newest render's failure.
    #[test]
    fn deciding_an_id_again_replaces_the_earlier_decision() {
        let mut d = DecidedNavigations::default();
        d.record(7, GuardDecision::Cancelled);
        d.record(7, GuardDecision::Allowed);
        assert_eq!(d.take(7), Some(GuardDecision::Allowed));
        assert_eq!(d.take(7), None);
    }
}
