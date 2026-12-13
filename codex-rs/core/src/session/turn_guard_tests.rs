use super::*;
use pretty_assertions::assert_eq;

#[test]
fn turn_guard_uses_code_and_not_localized_or_quoted_message() {
    for message in ["run /compact", "请压缩对话", "100", "105"] {
        let error = CodexErr::InvalidRequest(
            serde_json::json!({
                "error": {"code": "session_turn_limit_exceeded", "message": message}
            })
            .to_string(),
        );
        assert!(is_session_turn_limit(&error));
    }
    assert!(!is_session_turn_limit(&CodexErr::InvalidRequest(
        r#"{"error":{"code":"invalid_request","message":"session_turn_limit_exceeded"}}"#.into(),
    )));
}

#[test]
fn turn_guard_no_invented_limit_and_no_official_provider() {
    for provider in ["xingchi", "omniai", "agentrouter"] {
        assert!(enabled(provider, false, false));
        let mut guard = SessionTurnGuard::default();
        guard.select(provider, "test-model", false);
        for _ in 0..320 {
            guard.record_request();
        }
        assert!(!guard.due(None));
        guard.learn();
        assert_eq!(guard.learned_interval, Some(256));
        assert!(guard.due(None));
        guard.compacted();
        assert!(!guard.due(None));
    }
    assert!(!enabled("openai", true, false));
    assert!(!enabled("OPENAI", true, true));
    assert!(!enabled("azure", false, false));
    assert!(!enabled("custom-alias", true, true));
    assert!(enabled("future-provider", false, true));
    assert!(!enabled("future-provider", false, false));
}

#[test]
fn turn_guard_repeated_cycles_and_unknown_resume_are_conservative() {
    let mut guard = SessionTurnGuard::default();
    guard.select("xingchi", "test-model", true);
    assert!(guard.due(Some(85)));
    guard.learn();
    assert_eq!(guard.learned_interval, None);
    for _ in 0..4 {
        guard.compacted();
        for _ in 1..85 {
            assert!(!guard.due(Some(85)));
            guard.record_request();
        }
        assert!(guard.due(Some(85)));
    }
    guard.select("omniai", "other-model", true);
    assert!(guard.due(Some(85)));
    assert_eq!(guard.learned_interval, None);
}

#[tokio::test]
async fn turn_guard_compacts_at_85_over_two_seeded_windows() {
    use std::sync::Mutex;

    use codex_login::CodexAuth;
    use codex_protocol::protocol::EventMsg;
    use codex_protocol::turn_input::TurnInputSubmission;
    use codex_user_input::ResolvedUserInput;
    use core_test_support::responses;
    use serde_json::Value;
    use tempfile::TempDir;

    use crate::session::TurnInput;
    use crate::tasks::RegularTask;

    const THRESHOLD: u64 = 85;
    const SUMMARY: &str = "The original synthetic marker survives compaction.";
    const REPLY: &str = "The synthetic thread continues.";

    let server = responses::start_mock_server().await;
    let fake_counter = Arc::new(Mutex::new(0_u64));
    let resets = Arc::new(Mutex::new(Vec::new()));
    let requests = responses::mount_response_handler(&server, {
        let fake_counter = Arc::clone(&fake_counter);
        let resets = Arc::clone(&resets);
        move |request| {
            let body = request.body_json();
            let metadata: Value = serde_json::from_str(
                body["client_metadata"]["x-codex-turn-metadata"]
                    .as_str()
                    .expect("turn metadata"),
            )
            .expect("decode metadata");
            let mut count = fake_counter.lock().expect("mock counter");
            if metadata["request_kind"] == "compaction" {
                assert_eq!(*count, THRESHOLD);
                assert_eq!(metadata["compaction"]["phase"], "standalone_turn");
                assert_eq!(metadata["compaction"]["trigger"], "manual");
                let previous = *count;
                *count = 0;
                resets
                    .lock()
                    .expect("mock reset ledger")
                    .push((previous, *count));
                responses::sse_response(responses::sse(vec![
                    responses::ev_assistant_message("summary", SUMMARY),
                    responses::ev_completed("compact"),
                ]))
            } else {
                if *count == 0 {
                    assert!(
                        request.body_contains_text(SUMMARY),
                        "retain the checkpoint on continuation"
                    );
                }
                *count += 1;
                responses::sse_response(responses::sse(vec![
                    responses::ev_assistant_message("answer", REPLY),
                    responses::ev_completed("turn"),
                ]))
            }
        }
    })
    .await;
    let mut provider =
        codex_model_provider_info::built_in_model_providers(/*openai_base_url*/ None)["openai"]
            .clone();
    provider.name = "Request-budget fixture".to_string();
    provider.base_url = Some(format!("{}/v1", server.uri()));
    provider.supports_websockets = false;
    provider.auto_compact_request_interval = std::num::NonZeroU64::new(THRESHOLD);
    let home = TempDir::new().expect("isolated home");
    let (session, initial_turn, events) =
        crate::session::tests::make_session_and_context_with_auth_config_home_and_rx(
            CodexAuth::from_api_key("offline-fixture"),
            Vec::new(),
            home.path(),
            move |config| {
                config.model_provider = provider;
                config.model_provider_id = "xingchi".to_string();
                config.model_auto_compact_token_limit = Some(10_000_000);
                config.model_post_turn_compact_threshold_percent = 0;
                config.async_compaction_threshold_percent = 0;
                config.analytics_enabled = Some(false);
                config
                    .features
                    .disable(Feature::TokenBudget)
                    .expect("disable token budgeting");
                config.compact_prompt = Some("Summarize the synthetic thread.".to_string());
            },
        )
        .await;
    initialize(&session, &initial_turn).await;
    let thread_id = session.thread_id().to_string();
    let send = |text: String| {
        let session = &session;
        let events = &events;
        async move {
            let turn = session.new_default_turn().await;
            let submission = session
                .spawn_task(
                    turn,
                    vec![TurnInput::UserInput {
                        metadata: Default::default(),
                        content: vec![ResolvedUserInput::text(text)],
                        client_id: None,
                    }],
                    RegularTask::new(),
                )
                .await;
            let TurnInputSubmission::Started { turn_id, .. } = submission else {
                panic!("expected a started turn, got {submission:?}");
            };
            tokio::time::timeout(std::time::Duration::from_secs(15), async {
                loop {
                    let event = events.recv().await.expect("session event");
                    if let EventMsg::TurnComplete(completed) = event.msg
                        && completed.turn_id == turn_id
                    {
                        assert!(completed.error.is_none(), "{:?}", completed.error);
                        assert_eq!(completed.last_agent_message.as_deref(), Some(REPLY));
                        break;
                    }
                }
            })
            .await
            .expect("mock model turn completed");
        }
    };

    for cycle in 0..2 {
        // Seed just the two counter values. The sampler still owns threshold checks,
        // request counting, checkpoint installation and the continuation.
        session.state.lock().await.session_turn_guard.requests = 83;
        *fake_counter.lock().expect("mock counter") = 83;
        send(format!("Cycle {cycle}, request one.")).await;
        {
            let state = session.state.lock().await;
            assert_eq!(state.session_turn_guard.requests, 84);
            assert!(!state.session_turn_guard.due(Some(THRESHOLD)));
        }
        assert_eq!(requests.requests().len(), cycle * 4 + 1);

        send(format!("Cycle {cycle}, request two.")).await;
        {
            let state = session.state.lock().await;
            assert_eq!(state.session_turn_guard.requests, THRESHOLD);
            assert!(state.session_turn_guard.due(Some(THRESHOLD)));
        }
        assert_eq!(requests.requests().len(), cycle * 4 + 2);

        // The threshold is reached by the previous sample. Prevention must
        // install Compact before any further ordinary sampling.
        send(format!("Cycle {cycle}, continue with the same work.")).await;
        let wire = requests.requests();
        assert_eq!(wire.len(), cycle * 4 + 4);
        assert_eq!(session.state.lock().await.session_turn_guard.requests, 2);
        assert_eq!(*fake_counter.lock().expect("mock counter"), 1);
        assert_eq!(resets.lock().expect("mock reset ledger").len(), cycle + 1);
        for request in &wire[cycle * 4..] {
            let body = request.body_json();
            let metadata: Value = serde_json::from_str(
                body["client_metadata"]["x-codex-turn-metadata"]
                    .as_str()
                    .expect("turn metadata"),
            )
            .expect("decode metadata");
            assert_eq!(metadata["thread_id"].as_str(), Some(thread_id.as_str()));
        }
    }
    assert_eq!(
        *resets.lock().expect("mock reset ledger"),
        [(85, 0), (85, 0)]
    );
}
