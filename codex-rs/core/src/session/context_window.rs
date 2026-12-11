use super::session::Session;
use super::turn_context::TurnContext;
use crate::config::Config;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::openai_models::ModelInfo;

#[derive(Debug)]
pub(crate) struct ContextWindowTokenStatus {
    // Full active context usage, independent of the configured auto-compact scope.
    pub(crate) active_context_tokens: i64,
    // Usage counted against `model_auto_compact_token_limit` for the current scope.
    pub(crate) auto_compact_scope_tokens: i64,
    pub(crate) auto_compact_scope_limit: Option<i64>,
    pub(crate) full_context_window_limit: Option<i64>,
    pub(crate) base_window_tokens_remaining: Option<i64>,
    pub(crate) auto_compact_window_prefill_tokens: Option<i64>,
    pub(crate) full_context_window_limit_reached: bool,
    pub(crate) token_limit_reached: bool,
    pub(crate) turn_end_compaction_threshold_reached: bool,
}

fn tokens_remaining(limit: Option<i64>, used: i64) -> Option<i64> {
    limit.map(|limit| limit.saturating_sub(used).max(0))
}

pub(crate) async fn context_window_token_status(
    sess: &Session,
    turn_context: &TurnContext,
) -> ContextWindowTokenStatus {
    context_window_token_status_with_config(
        sess,
        turn_context.config.as_ref(),
        turn_context.model_info().as_ref(),
        external_compact_percent(turn_context),
    )
    .await
}

pub(crate) async fn context_window_token_status_for_model(
    sess: &Session,
    config: &Config,
    actor_turn: Option<&TurnContext>,
    model_info: &ModelInfo,
) -> ContextWindowTokenStatus {
    let Some(actor_turn) = actor_turn else {
        return context_window_token_status_with_config(
            sess, config, model_info, /*external_compact_percent*/ None,
        )
        .await;
    };
    let mut config = config.clone();
    config.token_budget = super::token_budget::resolve_token_budget(
        actor_turn.configured_token_budget.as_ref(),
        actor_turn.use_model_token_budget_defaults,
        model_info,
    );
    context_window_token_status_with_config(
        sess,
        &config,
        model_info,
        external_compact_percent(actor_turn),
    )
    .await
}

fn external_compact_percent(turn_context: &TurnContext) -> Option<u8> {
    // Keep the official OpenAI behavior on its existing threshold path.
    provider_compact_percent(
        &turn_context.config.model_provider_id,
        turn_context.provider.info().is_openai(),
        turn_context.provider.info().auto_compact_context_percent,
    )
}

fn provider_compact_percent(
    provider_id: &str,
    native_openai_provider: bool,
    configured_percent: Option<u8>,
) -> Option<u8> {
    (!native_openai_provider && !provider_id.eq_ignore_ascii_case("openai"))
        .then_some(configured_percent)
        .flatten()
}

async fn context_window_token_status_with_config(
    sess: &Session,
    config: &Config,
    model_info: &ModelInfo,
    external_compact_percent: Option<u8>,
) -> ContextWindowTokenStatus {
    let active_context_tokens = sess.get_total_token_usage().await;

    // Count either the full active context or only the tokens added after the initial prefix.
    let (
        auto_compact_scope_tokens,
        mut auto_compact_scope_limit,
        auto_compact_window_prefill_tokens,
    ) = match config.model_auto_compact_token_limit_scope {
        AutoCompactTokenLimitScope::Total => (
            active_context_tokens,
            model_info.auto_compact_token_limit(),
            None,
        ),
        AutoCompactTokenLimitScope::BodyAfterPrefix => {
            let window = sess.auto_compact_window_snapshot().await;
            let baseline = window.prefill_input_tokens.unwrap_or(active_context_tokens);

            let scope_limit = config
                .model_auto_compact_token_limit
                .or_else(|| model_info.auto_compact_token_limit());
            (
                active_context_tokens.saturating_sub(baseline),
                scope_limit,
                window.prefill_input_tokens,
            )
        }
    };

    if config.model_auto_compact_token_limit_scope == AutoCompactTokenLimitScope::Total {
        auto_compact_scope_limit = compact_limit_at_provider_percent(
            auto_compact_scope_limit,
            model_info.resolved_context_window(),
            external_compact_percent,
        );
    }

    // The model's full context window is a hard cap, independent of the auto-compaction scope.
    let full_context_window_limit = model_info.resolved_context_window().map(|context_window| {
        context_window.saturating_mul(model_info.effective_context_window_percent) / 100
    });

    // Report remaining tokens against the base (unbuffered) window, capped by the full context.
    let base_window_tokens_remaining = [
        tokens_remaining(auto_compact_scope_limit, auto_compact_scope_tokens),
        tokens_remaining(full_context_window_limit, active_context_tokens),
    ]
    .into_iter()
    .flatten()
    .min();

    // Only reserve the fallback buffer when there is a fallback prompt to use it.
    let auto_compact_fallback_buffer_tokens = config
        .token_budget
        .as_ref()
        .map_or(0, crate::config::TokenBudgetConfig::fallback_buffer_tokens);
    let buffered_auto_compact_limit = auto_compact_scope_limit
        .map(|limit| limit.saturating_add(auto_compact_fallback_buffer_tokens));

    // Force compaction once the buffered window or the model's full context window is reached.
    let full_context_window_limit_reached =
        full_context_window_limit.is_some_and(|limit| active_context_tokens >= limit);
    let token_limit_reached = buffered_auto_compact_limit
        .is_some_and(|limit| auto_compact_scope_tokens >= limit)
        || full_context_window_limit_reached;
    let post_turn_percent = config.model_post_turn_compact_threshold_percent;
    let turn_end_compaction_threshold_reached = post_turn_percent > 0
        && (token_limit_reached
            || full_context_window_limit.is_some_and(|limit| {
                i128::from(active_context_tokens) * 100
                    >= i128::from(limit) * i128::from(post_turn_percent)
            }));

    ContextWindowTokenStatus {
        active_context_tokens,
        auto_compact_scope_tokens,
        auto_compact_scope_limit,
        full_context_window_limit,
        base_window_tokens_remaining,
        auto_compact_window_prefill_tokens,
        full_context_window_limit_reached,
        token_limit_reached,
        turn_end_compaction_threshold_reached,
    }
}

fn compact_limit_at_provider_percent(
    existing_limit: Option<i64>,
    context_window: Option<i64>,
    percent: Option<u8>,
) -> Option<i64> {
    let (Some(context_window), Some(percent)) = (context_window, percent) else {
        return existing_limit;
    };
    let provider_limit = context_window.saturating_mul(i64::from(percent)) / 100;
    Some(existing_limit.map_or(provider_limit, |existing| existing.min(provider_limit)))
}

#[cfg(test)]
#[path = "context_window_tests.rs"]
mod tests;
