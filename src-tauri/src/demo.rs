//! Demo mode for screen recordings: sample quotas and a localhost control
//! port, in `demo/sample.rs`. Compiled only with the `demo` cargo feature
//! (`npm run tauri dev -- --features demo`). Without it these stand-ins
//! report demo mode as off, so `--demo` and `USAGEBAR_DEMO` do nothing and
//! the control port is not in the binary.

#[cfg(feature = "demo")]
mod sample;
#[cfg(feature = "demo")]
pub use sample::*;

#[cfg(not(feature = "demo"))]
pub use off::*;

#[cfg(not(feature = "demo"))]
mod off {
    use tauri::AppHandle;

    use crate::codex::process::CodexState;
    use crate::provider::ProviderState;

    pub fn enabled() -> bool {
        false
    }

    pub fn log_enablement() {}

    pub fn spawn_control(_app: AppHandle) {}

    pub fn place_popover(_window: &tauri::WebviewWindow) {}

    #[cfg(target_os = "windows")]
    pub fn place_demo_windows(_app: &AppHandle) {}

    pub fn initial_codex() -> CodexState {
        CodexState::default()
    }

    pub fn initial_claude() -> crate::claude::ClaudeState {
        crate::claude::ClaudeState::default()
    }

    pub fn initial_cursor() -> ProviderState {
        ProviderState::default()
    }

    pub fn initial_opencode() -> ProviderState {
        ProviderState::default()
    }

    pub fn initial_devin() -> ProviderState {
        ProviderState::default()
    }

    pub fn initial_antigravity() -> ProviderState {
        ProviderState::default()
    }
}
