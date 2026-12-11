//! Request-budget compaction for Responses providers with an independent session limit.
//!
//! Count client sampling attempts. Only an installed standalone checkpoint resets
//! this guard, leaving the first position in the next request window for Compact.

use std::sync::Arc;

use codex_features::Feature;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result;

use super::session::Session;
use super::step_context::StepContext;
use super::turn_context::TurnContext;

#[derive(Default)]
pub(crate) struct SessionTurnGuard {
    runtime: Option<(String, String)>,
    requests: u64,
    learned_interval: Option<u64>,
    unknown_history: bool,
}

impl SessionTurnGuard {
    fn select(&mut self, provider: &str, model: &str, has_history: bool) {
        let runtime = (provider.to_owned(), model.to_owned());
        if self.runtime.as_ref() != Some(&runtime) {
            *self = Self {
                runtime: Some(runtime),
                unknown_history: has_history,
                ..Self::default()
            };
        }
    }

    pub(crate) fn record_request(&mut self) {
        // Include failed attempts conservatively; a disconnected request may
        // already have consumed a provider turn. This is not a user-turn count.
        self.requests = self.requests.saturating_add(1);
    }

    pub(crate) fn compacted(&mut self) {
        // Leave room for the compaction request itself in a provider's counter.
        self.requests = 1;
        self.unknown_history = false;
    }

    fn learn(&mut self) {
        if !self.unknown_history && self.requests > 2 {
            let interval = self.requests.saturating_mul(4) / 5;
            self.learned_interval = Some(
                self.learned_interval
                    .map_or(interval, |previous| previous.min(interval)),
            );
        }
    }

    fn due(&self, configured: Option<u64>) -> bool {
        let interval = match (configured, self.learned_interval) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        interval.is_some_and(|interval| self.unknown_history || self.requests >= interval)
    }
}

pub(crate) fn enabled(
    provider: &str,
    native_openai_provider: bool,
    has_configured_interval: bool,
) -> bool {
    // Preserve the current compatibility set and let future external providers
    // opt in through their provider-local request budget. Never alter OpenAI's
    // native behavior, even if a stale config carries an interval.
    if native_openai_provider || provider.eq_ignore_ascii_case("openai") {
        return false;
    }
    has_configured_interval
        || ["xingchi", "omniai", "agentrouter"]
            .iter()
            .any(|known| provider.eq_ignore_ascii_case(known))
}

pub(crate) fn is_session_turn_limit(error: &CodexErr) -> bool {
    let body = match error.details() {
        CodexErrorDetails::InvalidRequest(body) | CodexErrorDetails::Stream(body) => body,
        CodexErrorDetails::UnexpectedStatus(error) => &error.body,
        _ => return false,
    };
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .is_some_and(|body| {
            body.pointer("/error/code")
                .and_then(serde_json::Value::as_str)
                == Some("session_turn_limit_exceeded")
        })
}

pub(crate) enum GuardTrigger {
    Prevention,
    Recovery,
}

fn enabled_for(turn: &TurnContext) -> bool {
    enabled(
        &turn.config.model_provider_id,
        turn.provider.info().is_openai(),
        turn.provider.info().auto_compact_request_interval.is_some(),
    )
}

fn allows_automatic_compaction(sess: &Session, turn: &TurnContext) -> bool {
    enabled_for(turn)
        && sess.allows_auto_compaction()
        && !turn.config.features.enabled(Feature::TokenBudget)
        && !crate::guardian::is_basic_session_source(&turn.session_source)
}

pub(crate) fn should_recover(sess: &Session, turn: &TurnContext, error: &CodexErr) -> bool {
    allows_automatic_compaction(sess, turn) && is_session_turn_limit(error)
}

pub(super) async fn initialize(sess: &Session, turn: &TurnContext) {
    if allows_automatic_compaction(sess, turn) {
        let mut state = sess.state.lock().await;
        let has_history = state.history.raw_items().len() != 0;
        state.session_turn_guard.select(
            &turn.config.model_provider_id,
            &turn.model_info().slug,
            has_history,
        );
    }
}

pub(super) async fn record_request(sess: &Session, turn: &TurnContext) {
    if allows_automatic_compaction(sess, turn) {
        sess.state.lock().await.session_turn_guard.record_request();
    }
}

pub(crate) async fn record_compacted(sess: &Session, turn: &TurnContext) {
    if enabled_for(turn) {
        let mut state = sess.state.lock().await;
        let guard = &mut state.session_turn_guard;
        guard.select(
            &turn.config.model_provider_id,
            &turn.model_info().slug,
            /*has_history*/ true,
        );
        guard.compacted();
    }
}

pub(super) async fn compact_if_needed(
    sess: &Arc<Session>,
    step: &Arc<StepContext>,
    trigger: GuardTrigger,
) -> Result<bool> {
    let turn = &step.turn;
    if !allows_automatic_compaction(sess, turn) {
        return Ok(false);
    }
    let provider = &turn.config.model_provider_id;
    let due = {
        let mut state = sess.state.lock().await;
        let has_history = state.history.raw_items().len() != 0;
        let guard = &mut state.session_turn_guard;
        guard.select(provider, &turn.model_info().slug, has_history);
        has_history
            && match trigger {
                GuardTrigger::Prevention => guard.due(
                    turn.provider
                        .info()
                        .auto_compact_request_interval
                        .map(std::num::NonZeroU64::get),
                ),
                GuardTrigger::Recovery => {
                    guard.learn();
                    true
                }
            }
    };
    if !due || !sess.inline_compaction_allowed(turn)? {
        return Ok(false);
    }
    let world_state = Arc::new(
        sess.build_world_state_for_step(step, /*new_window*/ true)
            .await?,
    );
    crate::compact::run_turn_guard_compact(Arc::clone(sess), Arc::clone(step), world_state).await
}

#[cfg(test)]
#[path = "turn_guard_tests.rs"]
mod tests;
