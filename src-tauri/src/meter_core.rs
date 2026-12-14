//! What the meters share: the snapshot, the refresh gates, how a read's
//! outcome becomes the connection state, and the event that tells the
//! renderer and the menu bar.
//!
//! Cursor, Devin and OpenCode Go run entirely on [`PolledMeter`]: each is a
//! [`Fetch`] impl that reads its login and asks for usage. Claude and
//! Antigravity use [`shown`] and [`publish`] only; their status-line and
//! probe logic stays their own.

use std::{future::Future, sync::Arc};

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::{Mutex, RwLock};

use crate::accounts::{self, AccountContext, ActiveSource, Source};
use crate::codex::process::ConnectionState;
use crate::provider::{now_unix_seconds, ProviderState};
use crate::registry::Provider;

/// What one read of a provider found.
pub enum Outcome {
    /// Fresh quota windows.
    Usage(Usage),
    /// No login for this tool here: the meter hides, keeping this note.
    Missing(String),
    /// The vendor refused the login. The meter keeps its last numbers.
    SignedOut(String),
    /// The read failed. The meter keeps its last numbers, and a Retry click
    /// gets the message back.
    Failed(String),
    /// The login could not be read right now (a file mid-rewrite, a busy
    /// database). A meter with numbers keeps them, as for `Failed`; one
    /// without hides with `hide_with`, or fails when that is `None`.
    Unreadable {
        message: String,
        hide_with: Option<String>,
    },
}

/// A successful read.
pub struct Usage {
    pub context: AccountContext,
    /// `account.type` in the snapshot (`oauth`, `api`).
    pub account_type: &'static str,
    pub plan: Option<String>,
    pub rate_limits: Value,
    /// When the numbers were read, if not now (a file a tool saved earlier).
    pub at: Option<u64>,
}

/// One provider's read: its login, its request, its parsing.
pub trait Fetch: Default + Send + Sync + 'static {
    const PROVIDER: Provider;
    /// Fills "The selected … profile is unavailable".
    const PROFILE_NAME: &'static str;

    /// The snapshot before the first read (the demo fixture in demo mode).
    fn initial_state() -> ProviderState;

    /// One read. `user` is set for a user action, which may check sooner
    /// than the background pace.
    fn fetch(&self, source: &ActiveSource, user: bool) -> impl Future<Output = Outcome> + Send;

    /// Whether what the provider reads changed since the last call (a file
    /// the tool saved), so the watchdog reads it now. Metadata only.
    fn changed(&self) -> impl Future<Output = bool> + Send {
        async { false }
    }
}

/// Whether a provider's backend may be read: never in demo mode, which shows
/// fixtures, and never while the user has the tool switched off.
pub fn shown(app: &AppHandle, provider: Provider) -> bool {
    !crate::demo::enabled()
        && app
            .state::<crate::prefs::PrefsStore>()
            .get()
            .is_visible(provider.key())
}

/// Sends a provider's snapshot to the renderer and repaints the menu bar,
/// which reads every provider.
pub async fn publish(app: &AppHandle, provider: Provider, state: &ProviderState) {
    let _ = app.emit(&format!("{}://state", provider.key()), state);
    crate::tray::refresh_unified_tray(app).await;
}

/// Decides an unreadable login: `keep` says the meter has numbers worth
/// keeping. Every other outcome passes through.
fn settle(outcome: Outcome, keep: bool) -> Outcome {
    match outcome {
        Outcome::Unreadable { message, hide_with } => match hide_with {
            Some(note) if !keep => Outcome::Missing(note),
            _ => Outcome::Failed(message),
        },
        other => other,
    }
}

/// A meter that reads one provider through its [`Fetch`].
pub struct PolledMeter<F: Fetch> {
    app: AppHandle,
    state: Arc<RwLock<ProviderState>>,
    refresh_lock: Arc<Mutex<()>>,
    fetch: Arc<F>,
}

impl<F: Fetch> Clone for PolledMeter<F> {
    fn clone(&self) -> Self {
        Self {
            app: self.app.clone(),
            state: self.state.clone(),
            refresh_lock: self.refresh_lock.clone(),
            fetch: self.fetch.clone(),
        }
    }
}

impl<F: Fetch> PolledMeter<F> {
    pub fn new(app: AppHandle) -> Self {
        Self {
            app,
            state: Arc::new(RwLock::new(F::initial_state())),
            refresh_lock: Arc::new(Mutex::new(())),
            fetch: Arc::new(F::default()),
        }
    }

    pub async fn snapshot(&self) -> ProviderState {
        self.state.read().await.clone()
    }

    /// See [`Fetch::changed`].
    pub async fn source_changed(&self) -> bool {
        shown(&self.app, F::PROVIDER) && self.fetch.changed().await
    }

    /// A background check: startup and the watchdog. Skipped while the user
    /// is away.
    pub async fn refresh(&self) -> Result<ProviderState, String> {
        self.refresh_inner(false).await
    }

    /// A user action (Retry, opening the popover, the tray's Refresh), which
    /// runs even while the user is away.
    pub async fn refresh_from_user(&self) -> Result<ProviderState, String> {
        self.refresh_inner(true).await
    }

    async fn refresh_inner(&self, user: bool) -> Result<ProviderState, String> {
        if !shown(&self.app, F::PROVIDER) {
            return Ok(self.snapshot().await);
        }
        // Nobody is looking: wait until they are back, as Claude and
        // Antigravity do, or until they act.
        if !user && crate::platform::user_away() {
            return Ok(self.snapshot().await);
        }

        let _guard = self.refresh_lock.lock().await;
        let source = accounts::active(&self.app, F::PROVIDER.key());
        if source.source == Source::Unavailable {
            let note = source.problem.clone().unwrap_or_else(|| {
                format!("The selected {} profile is unavailable", F::PROFILE_NAME)
            });
            self.set_connection(ConnectionState::CliNotFound, Some(note))
                .await;
            return Ok(self.snapshot().await);
        }
        let outcome = self.fetch.fetch(&source, user).await;
        self.apply(&source, outcome).await
    }

    async fn apply(
        &self,
        source: &ActiveSource,
        outcome: Outcome,
    ) -> Result<ProviderState, String> {
        let snapshot = self.snapshot().await;
        let keep =
            crate::provider::keep_last_meter(snapshot.connection, snapshot.updated_at.is_some());
        match settle(outcome, keep) {
            Outcome::Usage(usage) => {
                self.record(source, usage).await;
                Ok(self.snapshot().await)
            }
            Outcome::Missing(note) => {
                self.set_connection(ConnectionState::CliNotFound, Some(note))
                    .await;
                Ok(self.snapshot().await)
            }
            Outcome::SignedOut(note) => {
                self.set_connection(ConnectionState::NotAuthenticated, Some(note))
                    .await;
                Ok(self.snapshot().await)
            }
            Outcome::Failed(message) | Outcome::Unreadable { message, .. } => {
                // `settle` leaves no `Unreadable`; it is matched for completeness.
                self.set_connection(ConnectionState::Error, Some(message.clone()))
                    .await;
                Err(message)
            }
        }
    }

    async fn record(&self, source: &ActiveSource, usage: Usage) {
        {
            let mut state = self.state.write().await;
            state.connection = ConnectionState::Connected;
            state.diagnostic = None;
            state.account = Some(usage.context.apply(json!({
                "type": usage.account_type,
                "planType": usage.plan,
            })));
            state.rate_limits = Some(usage.rate_limits.clone());
            state.updated_at = Some(usage.at.unwrap_or_else(now_unix_seconds));
        }
        if let Some(alerts) = self.app.try_state::<crate::alerts::UsageAlerts>() {
            alerts
                .observe_for(
                    &self.app,
                    F::PROVIDER.display_name(),
                    source,
                    &usage.context,
                    &usage.rate_limits,
                )
                .await;
        }
        self.emit_state().await;
    }

    async fn set_connection(&self, connection: ConnectionState, diagnostic: Option<String>) {
        {
            let mut state = self.state.write().await;
            if connection == ConnectionState::CliNotFound {
                crate::provider::conceal_provider(&mut state, diagnostic);
            } else {
                state.connection = connection;
                state.diagnostic = diagnostic;
            }
        }
        self.emit_state().await;
    }

    async fn emit_state(&self) {
        let state = self.snapshot().await;
        publish(&self.app, F::PROVIDER, &state).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unreadable(hide_with: Option<&str>) -> Outcome {
        Outcome::Unreadable {
            message: "busy".to_owned(),
            hide_with: hide_with.map(str::to_owned),
        }
    }

    #[test]
    fn an_unreadable_login_keeps_a_meter_with_numbers_and_hides_one_without() {
        assert!(
            matches!(settle(unreadable(Some("none")), true), Outcome::Failed(m) if m == "busy")
        );
        assert!(
            matches!(settle(unreadable(Some("none")), false), Outcome::Missing(m) if m == "none")
        );
        // A chosen profile that cannot be read says why instead of hiding.
        assert!(matches!(settle(unreadable(None), false), Outcome::Failed(m) if m == "busy"));
        assert!(matches!(
            settle(Outcome::SignedOut("x".into()), false),
            Outcome::SignedOut(_)
        ));
    }
}
