use super::compact_limit_at_provider_percent;
use super::provider_compact_percent;
use pretty_assertions::assert_eq;

#[test]
fn provider_context_percent_uses_known_window_and_preserves_stricter_limit() {
    assert_eq!(
        compact_limit_at_provider_percent(Some(90_000), Some(100_000), Some(50)),
        Some(50_000)
    );
    assert_eq!(
        compact_limit_at_provider_percent(Some(20_000), Some(100_000), Some(50)),
        Some(20_000)
    );
}

#[test]
fn provider_context_percent_never_invents_window_or_changes_unconfigured_path() {
    assert_eq!(
        compact_limit_at_provider_percent(Some(90_000), None, Some(50)),
        Some(90_000)
    );
    assert_eq!(
        compact_limit_at_provider_percent(None, None, Some(50)),
        None
    );
    assert_eq!(
        compact_limit_at_provider_percent(Some(90_000), Some(100_000), None),
        Some(90_000)
    );
}

#[test]
fn provider_context_percent_never_changes_official_openai_path() {
    assert_eq!(provider_compact_percent("openai", true, Some(50)), None);
    assert_eq!(provider_compact_percent("OPENAI", true, Some(50)), None);
    assert_eq!(
        provider_compact_percent("openai-alias", true, Some(50)),
        None
    );
    assert_eq!(
        provider_compact_percent("future-provider", false, Some(50)),
        Some(50)
    );
}

#[tokio::test]
async fn provider_context_percent_reaches_exactly_half_the_known_context_window() {
    use codex_features::Feature;
    use codex_login::CodexAuth;
    use codex_protocol::config_types::AutoCompactTokenLimitScope;
    use codex_protocol::protocol::TokenUsage;

    let (session, turn, _events) =
        crate::session::tests::make_session_and_context_with_auth_and_config_and_rx(
            CodexAuth::from_api_key("offline-fixture"),
            Vec::new(),
            |config| {
                config.model_provider_id = "xingchi".to_string();
                config.model_provider.name = "Context-window fixture".to_string();
                config.model_provider.auto_compact_context_percent = Some(50);
                config.model_provider.auto_compact_request_interval = None;
                config.model_context_window = Some(100_000);
                config.model_auto_compact_token_limit = Some(90_000);
                config.model_auto_compact_token_limit_scope = AutoCompactTokenLimitScope::Total;
                config
                    .features
                    .disable(Feature::TokenBudget)
                    .expect("disable token buffering");
            },
        )
        .await;

    for (tokens, reached) in [(49_999, false), (50_000, true)] {
        session
            .update_token_usage_info(
                &turn,
                TokenUsage {
                    input_tokens: tokens,
                    total_tokens: tokens,
                    ..Default::default()
                }
                .into(),
                /*includes_reasoning*/ false,
            )
            .await
            .expect("record simulated usage");
        let status = super::context_window_token_status(&session, &turn).await;
        assert_eq!(status.active_context_tokens, tokens);
        assert_eq!(status.auto_compact_scope_limit, Some(50_000));
        assert_eq!(status.token_limit_reached, reached);
        assert!(!status.full_context_window_limit_reached);
    }
}
