//! The popover window's lifecycle. On macOS its window is built when the
//! popover opens and destroyed a while after it closes: a hidden WKWebView
//! keeps WebKit's content, GPU and networking processes running (about
//! 150 MB together, several times the app itself) for a window that is on
//! screen for seconds a day. Elsewhere the window lives as long as the app,
//! as it always has.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager, WebviewWindow, WebviewWindowBuilder};

/// The popover window's label, in `tauri.conf.json` and the capabilities.
pub const LABEL: &str = "main";

/// How long a closed popover keeps its window, so opening it again soon is
/// still instant. `None` keeps the window for the life of the app: on Windows
/// the floating Codex meter keeps WebView2 running anyway, and neither
/// Windows nor Linux has been tried without the window.
const DESTROY_AFTER: Option<Duration> = if cfg!(target_os = "macos") {
    Some(Duration::from_secs(120))
} else {
    None
};

/// How long a window built for a click waits for its page to report ready
/// before it goes on screen anyway, so a page that never does still opens.
const READY_TIMEOUT: Duration = Duration::from_millis(1_500);

/// Whether the app must outlive its last window: true where the popover's
/// window is destroyed while it is closed.
pub const OUTLIVES_WINDOWS: bool = DESTROY_AFTER.is_some();

#[derive(Default)]
pub struct Popover(Mutex<Lifecycle>);

/// What the popover's window is doing. Pure, so the transitions are tested
/// without a window; the functions below act on what these methods decide.
#[derive(Debug, Default)]
struct Lifecycle {
    /// Bumped by every show and hide. A timer armed earlier finds it changed
    /// and stands down, which is how opening again cancels a pending destroy.
    generation: u64,
    /// Asked to be on screen and not there yet.
    pending: bool,
    /// Built for a show, and its page has not reported ready.
    loading: bool,
    /// `destroy()` was sent and the window's `Destroyed` has not arrived, so
    /// the label is still taken and the window about to go.
    destroying: bool,
    /// The tray's Setup Guide item was chosen while the page could not hear
    /// it yet. Handed over when the page reports ready.
    setup_guide: bool,
}

/// What a request to show the popover does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Show {
    /// The window goes on screen now.
    Now,
    /// There is no window: build one, and show it when its page is ready.
    Build,
    /// The window goes up when its page is ready, or, if it is being
    /// destroyed, once a new one is built and ready.
    Later,
}

impl Lifecycle {
    fn request_show(&mut self, exists: bool) -> Show {
        self.generation += 1;
        if !exists {
            self.destroying = false;
            self.pending = true;
            self.loading = true;
            return Show::Build;
        }
        if self.destroying || self.loading {
            self.pending = true;
            return Show::Later;
        }
        self.pending = false;
        Show::Now
    }

    /// The page reported ready. Whether the window goes on screen now.
    fn ready(&mut self) -> bool {
        if self.destroying {
            return false;
        }
        self.loading = false;
        std::mem::take(&mut self.pending)
    }

    /// The popover was dismissed. Returns the generation a destroy timer
    /// armed now must still find when it fires.
    fn hide(&mut self) -> u64 {
        self.generation += 1;
        self.pending = false;
        self.generation
    }

    /// The destroy timer armed at `armed` fired. Whether to destroy now.
    fn destroy_due(&mut self, armed: u64, visible: bool) -> bool {
        if armed != self.generation || self.pending || self.destroying || visible {
            return false;
        }
        self.destroying = true;
        true
    }

    /// The window is gone. Whether a show asked for meanwhile still waits.
    fn destroyed(&mut self) -> bool {
        self.destroying = false;
        self.loading = false;
        self.pending
    }

    /// The ready wait armed at `armed` ran out. Whether to show the window
    /// without its page's word.
    fn ready_overdue(&mut self, armed: u64) -> bool {
        if armed != self.generation || !self.pending || self.destroying {
            return false;
        }
        self.pending = false;
        self.loading = false;
        true
    }
}

fn lifecycle(app: &AppHandle) -> MutexGuard<'_, Lifecycle> {
    app.state::<Popover>()
        .inner()
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Manages the lifecycle, and builds the window up front where it lives as
/// long as the app. On Windows Tauri has already built it from
/// `tauri.windows.conf.json`.
pub fn install(app: &tauri::App) -> tauri::Result<()> {
    app.manage(Popover::default());
    if DESTROY_AFTER.is_none() && app.get_webview_window(LABEL).is_none() {
        build(app.handle())?;
    }
    Ok(())
}

/// Builds the window, hidden, from its entry in `tauri.conf.json`. Runs on
/// the main thread, where AppKit views may be touched.
fn build(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|window| window.label == LABEL)
        .ok_or(tauri::Error::WindowNotFound)?;
    let window = WebviewWindowBuilder::from_config(app, config)?.build()?;
    #[cfg(target_os = "macos")]
    {
        use window_vibrancy::{apply_vibrancy, NSVisualEffectMaterial, NSVisualEffectState};
        // Minimize/zoom/closable are all set in tauri.conf.json, which
        // applies them when the window is built. They are deliberately not
        // re-set at runtime here.
        crate::hide_native_window_buttons(&window);
        #[cfg(debug_assertions)]
        if let Err(error) = apply_vibrancy(
            &window,
            NSVisualEffectMaterial::Popover,
            Some(NSVisualEffectState::Active),
            Some(16.0),
        ) {
            eprintln!("usagebar: vibrancy unavailable: {error}");
        }
        #[cfg(not(debug_assertions))]
        let _ = apply_vibrancy(
            &window,
            NSVisualEffectMaterial::Popover,
            Some(NSVisualEffectState::Active),
            Some(16.0),
        );
    }
    Ok(window)
}

/// Puts the popover on screen, building its window first if it has none.
/// Every path that opens the popover comes through here.
pub fn show(app: &AppHandle) -> tauri::Result<Show> {
    // On the click itself: macOS grants a menu-bar app activation for the
    // user's click, and a window built now only goes up once its page is
    // ready. Dismissal also hides the whole application, and a window ordered
    // in while the app is hidden stays off-screen.
    #[cfg(target_os = "macos")]
    crate::activate_app();
    let window = app.get_webview_window(LABEL);
    let (decision, generation) = {
        let mut lifecycle = lifecycle(app);
        let decision = lifecycle.request_show(window.is_some());
        (decision, lifecycle.generation)
    };
    match decision {
        Show::Now => {
            if let Some(window) = window {
                present(&window)?;
            }
        }
        Show::Build => {
            if let Err(error) = build(app) {
                // Nothing is coming, so the next click opens rather than closes.
                lifecycle(app).pending = false;
                return Err(error);
            }
            reveal_when_overdue(app, generation);
        }
        Show::Later => reveal_when_overdue(app, generation),
    }
    Ok(decision)
}

/// A click on a menu-bar item: closes the popover if it is open or about to
/// be, opens it otherwise.
pub fn toggle(app: &AppHandle) {
    let on_screen = app.get_webview_window(LABEL).is_some_and(|window| {
        window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(false)
    });
    let pending = lifecycle(app).pending;
    if on_screen || pending {
        hide(app);
    } else {
        let _ = show(app);
        crate::registry::refresh_on_open(app);
    }
}

/// The tray's Setup Guide item: opens the popover on the walkthrough.
pub fn show_setup_guide(app: &AppHandle) {
    if matches!(show(app), Ok(Show::Now)) {
        let _ = app.emit("usagebar://show-onboarding", ());
    } else {
        // A page still loading may not be listening yet; it asks on ready.
        lifecycle(app).setup_guide = true;
    }
}

/// Dismisses the popover the way the menu bar item does, and on macOS
/// destroys its window `DESTROY_AFTER` later unless it is opened again first.
pub fn hide(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(LABEL) {
        let _ = window.hide();
    }
    // Gives the menu bar and the keyboard back to whatever the user was
    // working in (see `hide_app`).
    #[cfg(target_os = "macos")]
    crate::hide_app();
    let generation = lifecycle(app).hide();
    let Some(delay) = DESTROY_AFTER else {
        return;
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(delay).await;
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            let Some(window) = handle.get_webview_window(LABEL) else {
                return;
            };
            let visible = window.is_visible().unwrap_or(false);
            let due = lifecycle(&handle).destroy_due(generation, visible);
            // Not `close()`: that asks first, and the close handler hides.
            if due && window.destroy().is_err() {
                // No `Destroyed` is coming; the window stays.
                lifecycle(&handle).destroyed();
            }
        });
    });
}

/// The window's `Destroyed` event. A show asked for while the old window was
/// going builds the new one now.
pub fn destroyed(app: &AppHandle) {
    if !lifecycle(app).destroyed() {
        return;
    }
    // Posted rather than run here, inside the old window's last event: Tauri
    // still clears that label's listeners once this handler returns.
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            let _ = show(&handle);
        });
    });
}

/// The page has drawn its first full frame: prefs and every meter's first
/// reading are in. A window built for a click goes on screen now rather than
/// as an empty pane of glass. Answers whether the tray's Setup Guide item
/// was chosen while the page could not hear it.
#[tauri::command]
pub fn popover_ready(app: AppHandle) -> bool {
    let (reveal_now, setup_guide) = {
        let mut lifecycle = lifecycle(&app);
        (
            lifecycle.ready(),
            std::mem::take(&mut lifecycle.setup_guide),
        )
    };
    if reveal_now {
        reveal(&app);
    }
    setup_guide
}

/// Shows the window anyway if its page has not reported ready in time.
fn reveal_when_overdue(app: &AppHandle, generation: u64) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(READY_TIMEOUT).await;
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            let overdue = lifecycle(&handle).ready_overdue(generation);
            if overdue {
                reveal(&handle);
            }
        });
    });
}

/// Puts a window that waited on its page on screen. The app may have been
/// hidden or left inactive while it waited.
fn reveal(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    crate::activate_app();
    if let Some(window) = app.get_webview_window(LABEL) {
        let _ = present(&window);
    }
}

fn present(window: &WebviewWindow) -> tauri::Result<()> {
    if crate::demo::enabled() {
        crate::demo::place_popover(window);
        let _ = window.set_always_on_top(true);
    }
    window.show()?;
    window.unminimize()?;
    window.set_focus()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_again_before_the_delay_keeps_the_window() {
        let mut lifecycle = Lifecycle::default();
        let armed = lifecycle.hide();
        assert_eq!(lifecycle.request_show(true), Show::Now);
        assert!(!lifecycle.destroy_due(armed, true));
        // Closed again: only the newest timer may destroy.
        let newer = lifecycle.hide();
        assert!(!lifecycle.destroy_due(armed, false));
        assert!(lifecycle.destroy_due(newer, false));
    }

    #[test]
    fn a_window_still_on_screen_is_never_destroyed() {
        let mut lifecycle = Lifecycle::default();
        let armed = lifecycle.hide();
        assert!(!lifecycle.destroy_due(armed, true));
    }

    #[test]
    fn a_new_window_waits_for_its_page() {
        let mut lifecycle = Lifecycle::default();
        assert_eq!(lifecycle.request_show(false), Show::Build);
        // A second open while it loads still waits.
        assert_eq!(lifecycle.request_show(true), Show::Later);
        assert!(lifecycle.ready());
        // The page reports ready once; nothing repeats the show.
        assert!(!lifecycle.ready());
        lifecycle.hide();
        assert_eq!(lifecycle.request_show(true), Show::Now);
    }

    #[test]
    fn closed_while_loading_it_stays_closed_and_opens_once_ready() {
        let mut lifecycle = Lifecycle::default();
        lifecycle.request_show(false);
        lifecycle.hide();
        assert!(!lifecycle.ready());
        assert_eq!(lifecycle.request_show(true), Show::Now);

        let mut lifecycle = Lifecycle::default();
        lifecycle.request_show(false);
        lifecycle.hide();
        // Opened again before the page is ready: still waits for it.
        assert_eq!(lifecycle.request_show(true), Show::Later);
        assert!(lifecycle.ready());
    }

    #[test]
    fn a_page_that_never_reports_ready_opens_anyway() {
        let mut lifecycle = Lifecycle::default();
        lifecycle.request_show(false);
        let first = lifecycle.generation;
        lifecycle.hide();
        lifecycle.request_show(true);
        let second = lifecycle.generation;
        // The wait from the first open was superseded.
        assert!(!lifecycle.ready_overdue(first));
        assert!(lifecycle.ready_overdue(second));
        // Shown once: a late ready changes nothing, the next open is instant.
        assert!(!lifecycle.ready());
        lifecycle.hide();
        assert_eq!(lifecycle.request_show(true), Show::Now);
    }

    #[test]
    fn an_open_while_the_window_is_being_destroyed_builds_a_new_one() {
        let mut lifecycle = Lifecycle::default();
        let armed = lifecycle.hide();
        assert!(lifecycle.destroy_due(armed, false));
        // The label is still taken until `Destroyed` arrives.
        assert_eq!(lifecycle.request_show(true), Show::Later);
        assert!(!lifecycle.ready());
        assert!(!lifecycle.ready_overdue(lifecycle.generation));
        assert!(lifecycle.destroyed());
        assert_eq!(lifecycle.request_show(false), Show::Build);
        assert!(lifecycle.ready());
    }

    #[test]
    fn a_destroy_nobody_waits_on_builds_nothing() {
        let mut lifecycle = Lifecycle::default();
        let armed = lifecycle.hide();
        assert!(lifecycle.destroy_due(armed, false));
        assert!(!lifecycle.destroy_due(armed, false));
        assert!(!lifecycle.destroyed());
        assert_eq!(lifecycle.request_show(false), Show::Build);
    }

    #[test]
    fn tauri_builds_the_popover_at_launch_only_on_windows() {
        let popover = |config: &str| -> serde_json::Value {
            let config: serde_json::Value = serde_json::from_str(config).expect("config");
            config["app"]["windows"]
                .as_array()
                .and_then(|windows| windows.iter().find(|window| window["label"] == LABEL))
                .cloned()
                .expect("popover window")
        };
        // `install` and `show` build it on macOS and Linux.
        assert_eq!(popover(include_str!("../tauri.conf.json"))["create"], false);
        // Windows' config replaces the window list whole, so Tauri builds
        // its popover at launch as before.
        assert!(popover(include_str!("../tauri.windows.conf.json"))
            .get("create")
            .is_none());
    }
}
