use super::*;
use pretty_assertions::assert_eq;
use std::sync::Mutex;
use wiremock::Mock;
use wiremock::Request;
use wiremock::Respond;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

#[derive(Default)]
struct ProviderState {
    count: u64,
    resets: u64,
    inline_compacts: u64,
    rejected: u64,
    request_thread_id: Option<String>,
    summary_expected: bool,
    requests: u64,
    compact_positions: Vec<u64>,
    retry_on_request: Option<u64>,
}

#[derive(Clone)]
struct LimitedProvider {
    state: Arc<Mutex<ProviderState>>,
    limit: u64,
    reject_compact: bool,
    http_error: bool,
}

impl Respond for LimitedProvider {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = request.body_json().expect("Responses JSON");
        let metadata: Value = serde_json::from_str(
            body["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .expect("metadata"),
        )
        .expect("metadata JSON");
        let mut state = self.state.lock().expect("provider state lock");
        state.requests += 1;
        let request_number = state.requests;
        let thread_id = metadata["thread_id"]
            .as_str()
            .expect("thread id")
            .to_owned();
        assert_eq!(
            state.request_thread_id.get_or_insert(thread_id.clone()),
            &thread_id
        );
        let compact = metadata["request_kind"] == "compaction";
        if compact {
            // Simulate a provider where inline Auto Compact does not reset the
            // turn budget, but the standalone manual-compatible request does.
            let standalone = metadata["compaction"]["phase"] == "standalone_turn"
                && metadata["compaction"]["trigger"] == "manual";
            if standalone && !self.reject_compact {
                assert!(
                    metadata["turn_id"]
                        .as_str()
                        .expect("standalone compaction turn id")
                        .starts_with("turn-guard-")
                );
                state.count = 0;
                state.resets += 1;
                state.compact_positions.push(request_number);
                state.summary_expected = true;
                return ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse(vec![
                        ev_assistant_message(
                            "summary",
                            "KEEP_SENTINEL: resumable work and tool receipts",
                        ),
                        ev_completed("compact-ok"),
                    ]));
            }
            if self.reject_compact {
                state.rejected += 1;
                return ResponseTemplate::new(400).set_body_json(json!({"error": {
                    "code": "session_turn_limit_exceeded", "message": "fixture rejects compaction",
                }}));
            }
            state.inline_compacts += 1;
            return ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse(vec![
                    ev_assistant_message("inline-summary", "KEEP_SENTINEL inline summary"),
                    ev_completed("inline-ok"),
                ]));
        }
        if state.count >= self.limit {
            state.rejected += 1;
            let message = format!(
                "This conversation has reached {} model turns. Run /compact to continue with a summarized context, or /new to start a new session.",
                self.limit
            );
            if self.http_error {
                return ResponseTemplate::new(400).set_body_json(json!({"error": {
                    "code": "session_turn_limit_exceeded", "message": message,
                }}));
            }
            return ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_failed(
                    "limited",
                    "session_turn_limit_exceeded",
                    &message,
                ));
        }
        if state.summary_expected {
            assert!(body["input"].to_string().contains("KEEP_SENTINEL"));
            state.summary_expected = false;
        }
        state.count += 1;
        if state.retry_on_request == Some(request_number) {
            return ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_failed(
                    "retry-on-threshold",
                    "server_error",
                    "the fixture requests a stream retry",
                ));
        }
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(sse(vec![
                ev_assistant_message("reply", "KEEP_SENTINEL"),
                ev_completed("ok"),
            ]))
    }
}

async fn exercise_provider(provider_id: &str, limit: u64, interval: Option<u64>, http_error: bool) {
    let server = start_mock_server().await;
    let state = Arc::new(Mutex::new(ProviderState::default()));
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(LimitedProvider {
            state: Arc::clone(&state),
            limit,
            reject_compact: false,
            http_error,
        })
        .mount(&server)
        .await;
    let mut provider = non_openai_model_provider(&server);
    provider.auto_compact_request_interval = interval.and_then(std::num::NonZeroU64::new);
    let id = provider_id.to_owned();
    let test = test_codex()
        .with_config(move |config| {
            config.model_provider = provider;
            config.model_provider_id = id;
            config.model_auto_compact_token_limit = Some(10_000_000);
            set_test_compact_prompt(config);
        })
        .build_with_auto_env(&server)
        .await
        .expect("test Codex");
    for i in 0..(limit * 3 + 20) {
        test.codex
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: format!("KEEP_SENTINEL; continue step {i}"),
                text_elements: Vec::new(),
            }]))
            .await
            .expect("submit turn");
        wait_for_event(&test.codex, |event| {
            assert!(
                !matches!(event, EventMsg::Error(_)),
                "unexpected error: {event:?}"
            );
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
    }
    let state = state.lock().expect("provider state lock");
    assert!(state.resets >= 3, "multiple resets required");
    if interval.is_some() {
        assert_eq!(state.rejected, 0);
    } else {
        assert!(state.rejected > 0);
    }
    assert!(state.request_thread_id.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_guard_multiple_100_105_cycles_recover_without_user_input() {
    // These are fixture limits, not assertions about real provider contracts.
    for (provider, limit, http_error, interval) in [
        ("xingchi", 100, true, None),
        ("omniai", 105, false, None),
        ("agentrouter", 73, true, None),
        ("future-provider", 61, true, Some(50)),
    ] {
        exercise_provider(provider, limit, interval, http_error).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_guard_prevention_multiple_cycles_below_distinct_fixture_limits() {
    for (provider, limit) in [
        ("xingchi", 100),
        ("omniai", 105),
        ("agentrouter", 73),
        ("future-provider", 61),
    ] {
        exercise_provider(provider, limit, Some(50), true).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_guard_compacts_before_retrying_after_request_85() -> anyhow::Result<()> {
    let server = start_mock_server().await;
    let state = Arc::new(Mutex::new(ProviderState {
        retry_on_request: Some(85),
        ..ProviderState::default()
    }));
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(LimitedProvider {
            state: Arc::clone(&state),
            limit: 100,
            reject_compact: false,
            http_error: true,
        })
        .mount(&server)
        .await;
    let mut provider = non_openai_model_provider(&server);
    provider.auto_compact_request_interval = std::num::NonZeroU64::new(85);
    let test = test_codex()
        .with_config(move |config| {
            config.model_provider = provider;
            config.model_provider_id = "xingchi".to_string();
            config.model_auto_compact_token_limit = Some(10_000_000);
            set_test_compact_prompt(config);
        })
        .build_with_auto_env(&server)
        .await?;
    for turn in 1..=85 {
        test.submit_text_turn(&format!("KEEP_SENTINEL; turn {turn}"))
            .await?;
    }
    let state = state.lock().expect("provider state lock");
    assert_eq!(state.requests, 87);
    assert_eq!(state.compact_positions, vec![86]);
    assert_eq!(state.count, 1);
    assert_eq!(state.rejected, 0);
    assert!(!state.summary_expected);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_guard_failed_compaction_is_bounded_and_history_remains_usable() {
    let server = start_mock_server().await;
    let state = Arc::new(Mutex::new(ProviderState::default()));
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(LimitedProvider {
            state: Arc::clone(&state),
            limit: 0,
            reject_compact: true,
            http_error: true,
        })
        .mount(&server)
        .await;
    let mut provider = non_openai_model_provider(&server);
    provider.stream_max_retries = Some(0);
    let test = test_codex()
        .with_config(move |config| {
            config.model_provider = provider;
            config.model_provider_id = "agentrouter".into();
        })
        .build_with_auto_env(&server)
        .await
        .unwrap();
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "KEEP_SENTINEL".into(),
            text_elements: Vec::new(),
        }]))
        .await
        .unwrap();
    wait_for_event(&test.codex, |event| matches!(event, EventMsg::Error(_))).await;
    assert_eq!(state.lock().unwrap().rejected, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_guard_official_provider_does_not_opt_in() {
    let server = start_mock_server().await;
    let replies = (0..110)
        .map(|_| {
            sse(vec![
                ev_assistant_message("reply", "official path"),
                ev_completed("ok"),
            ])
        })
        .collect();
    let requests = mount_sse_sequence(&server, replies).await;
    let mut provider = openai_model_provider(&server);
    provider.auto_compact_request_interval = std::num::NonZeroU64::new(1);
    let test = test_codex()
        .with_config(move |config| {
            config.model_provider = provider;
            config.model_provider_id = "openai".into();
            config.model_auto_compact_token_limit = Some(10_000_000);
        })
        .build_with_auto_env(&server)
        .await
        .unwrap();
    for _ in 0..110 {
        test.codex
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: "continue".into(),
                text_elements: Vec::new(),
            }]))
            .await
            .unwrap();
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
    }
    assert_eq!(requests.requests().len(), 110);
}

#[derive(Clone)]
struct TokenPressure(LimitedProvider);

impl Respond for TokenPressure {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = request.body_json().expect("Responses JSON");
        let metadata: Value = serde_json::from_str(
            body["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .expect("turn metadata"),
        )
        .expect("turn metadata JSON");
        let response = self.0.respond(request);
        if metadata["request_kind"] == "turn"
            && self.0.state.lock().expect("provider state lock").count < self.0.limit
        {
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse(vec![
                    ev_assistant_message("reply", "KEEP_SENTINEL"),
                    ev_completed_with_tokens("token-pressure", 10_000),
                ]))
        } else {
            response
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_guard_inline_token_compacts_do_not_replace_standalone_turn_reset() {
    let server = start_mock_server().await;
    let state = Arc::new(Mutex::new(ProviderState::default()));
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(TokenPressure(LimitedProvider {
            state: Arc::clone(&state),
            limit: 5,
            reject_compact: false,
            http_error: true,
        }))
        .mount(&server)
        .await;
    let provider = non_openai_model_provider(&server);
    let test = test_codex()
        .with_config(move |config| {
            config.model_provider = provider;
            config.model_provider_id = "xingchi".into();
            config.model_auto_compact_token_limit = Some(9_000);
            set_test_compact_prompt(config);
        })
        .build_with_auto_env(&server)
        .await
        .unwrap();
    for _ in 0..18 {
        test.codex
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: "KEEP_SENTINEL".into(),
                text_elements: Vec::new(),
            }]))
            .await
            .unwrap();
        wait_for_event(&test.codex, |event| {
            assert!(!matches!(event, EventMsg::Error(_)), "{event:?}");
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
    }
    let state = state.lock().unwrap();
    assert!(state.inline_compacts > 1);
    assert!(state.resets > 1);
}

#[derive(Clone)]
struct ToolRecovery(Arc<Mutex<u64>>);

impl Respond for ToolRecovery {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = request.body_json().expect("Responses JSON");
        let mut step = self.0.lock().expect("tool recovery step lock");
        let response = match *step {
            0 => ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse(vec![
                    ev_exec_command_call("once", "echo TOOL_RECEIPT_ONCE"),
                    ev_completed("tool"),
                ])),
            1 => {
                assert!(body["input"].to_string().contains("TOOL_RECEIPT_ONCE"));
                ResponseTemplate::new(400).set_body_json(json!({"error": {
                    "code": "session_turn_limit_exceeded", "message": "compact required",
                }}))
            }
            2 => {
                assert!(body["input"].to_string().contains("TOOL_RECEIPT_ONCE"));
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse(vec![
                        ev_assistant_message(
                            "summary",
                            "TOOL_RECEIPT_ONCE completed; do not execute again",
                        ),
                        ev_completed("compacted"),
                    ]))
            }
            3 => {
                assert!(body["input"].to_string().contains("TOOL_RECEIPT_ONCE"));
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse(vec![
                        ev_assistant_message("final", "done"),
                        ev_completed("done"),
                    ]))
            }
            _ => panic!("unexpected request after recovery"),
        };
        *step += 1;
        response
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_guard_recovery_does_not_execute_completed_tool_twice() {
    let server = start_mock_server().await;
    let steps = Arc::new(Mutex::new(0));
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ToolRecovery(Arc::clone(&steps)))
        .mount(&server)
        .await;
    let provider = non_openai_model_provider(&server);
    let test = test_codex()
        .with_config(move |config| {
            config.model_provider = provider;
            config.model_provider_id = "agentrouter".into();
            config.model_auto_compact_token_limit = Some(10_000_000);
        })
        .build_with_auto_env(&server)
        .await
        .unwrap();
    test.codex
        .start_or_steer_turn(disabled_permission_user_turn(
            "run the requested tool once",
            test.config.cwd.as_path().to_path_buf(),
            test.session_configured.model.clone(),
        ))
        .await
        .unwrap();
    let mut executions = 0;
    loop {
        let event = test.codex.next_event().await.unwrap();
        assert!(!matches!(event.msg, EventMsg::Error(_)), "{event:?}");
        if matches!(event.msg, EventMsg::ExecCommandEnd(_)) {
            executions += 1;
        }
        if matches!(event.msg, EventMsg::TurnComplete(_)) {
            break;
        }
    }
    assert_eq!(executions, 1);
    assert_eq!(*steps.lock().unwrap(), 4);
}
