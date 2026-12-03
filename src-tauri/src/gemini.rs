//! Gemini CLI meter, retired.
//!
//! The Gemini CLI has no status line, hook or command that reports quota. The
//! only way to read it was to send the CLI's stored Google login to Google's
//! private Cloud Code Assist API, which Google's terms forbid for third-party
//! tools and which has led to suspended accounts. Google also stopped serving
//! that login to consumer (individual, AI Pro, Ultra) accounts in June 2026.
//!
//! So this meter never reads the login and never sends anything. Turning it on
//! shows where Gemini quota can be tracked instead: the Antigravity meter,
//! which reads Google's own app and CLI.

use std::sync::Arc;

use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::RwLock;

use crate::codex::process::ConnectionState;
use crate::provider::ProviderState;
use crate::tray;

pub const RETIRED_MESSAGE: &str = "UsageBar no longer reads Gemini CLI quota: the only source is your Google login sent to a private Google API, which Google forbids for third-party tools. Turn on Antigravity to track Gemini models from Google's own app and CLI.";

#[derive(Clone)]
pub struct GeminiManager {
    app: AppHandle,
    state: Arc<RwLock<ProviderState>>,
}

impl GeminiManager {
    pub fn new(app: AppHandle) -> Self {
        Self {
            app,
            state: Arc::new(RwLock::new(crate::demo::initial_gemini())),
        }
    }

    pub async fn snapshot(&self) -> ProviderState {
        self.state.read().await.clone()
    }

    pub async fn refresh(&self) -> Result<ProviderState, String> {
        if crate::demo::enabled()
            || !self
                .app
                .state::<crate::prefs::PrefsStore>()
                .get()
                .is_visible(crate::prefs::PROVIDER_GEMINI)
        {
            return Ok(self.snapshot().await);
        }
        {
            let mut state = self.state.write().await;
            if state.connection == ConnectionState::CliNotFound
                && state.diagnostic.as_deref() == Some(RETIRED_MESSAGE)
            {
                return Ok(state.clone());
            }
            crate::provider::conceal_provider(&mut state, Some(RETIRED_MESSAGE.to_owned()));
        }
        let state = self.snapshot().await;
        let _ = self.app.emit("gemini://state", &state);
        tray::refresh_unified_tray(&self.app).await;
        Ok(state)
    }
}
