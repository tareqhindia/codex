use super::*;
use anyhow::Context;
use codex_app_server_protocol::ModelListResponse;
use codex_app_server_protocol::ThreadCompactStartParams;
use codex_app_server_protocol::ThreadCompactStartResponse;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::TurnToolOutput;
use codex_config::types::AuthCredentialsStoreMode;
use codex_login::AuthKeyringBackendKind;
use codex_login::login_with_api_key;
use codex_protocol::models::FunctionCallOutputBody;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::Mutex;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::Request;
use wiremock::Respond;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

const WAIT: Duration = Duration::from_secs(60);

#[derive(Clone)]
struct PortableProvider(String);

impl Respond for PortableProvider {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = request.body_json().expect("Responses JSON");
        for item in body["input"].as_array().expect("Responses input array") {
            if let Some(encrypted) = item["encrypted_content"].as_str()
                && encrypted != format!("opaque-{}", self.0)
            {
                return ResponseTemplate::new(400).set_body_json(json!({"error": {
                        "code": "invalid_encrypted_content", "message": "fixture rejected foreign ciphertext"
                    }}));
            }
        }
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(responses::sse(vec![
                json!({"type": "response.output_item.done", "item": {
                    "type": "reasoning", "id": "opaque", "summary": [],
                    "encrypted_content": format!("opaque-{}", self.0),
                }}),
                responses::ev_assistant_message("reply", &format!("KEEP_SENTINEL {}", self.0)),
                responses::ev_completed("response"),
            ]))
    }
}

async fn fixture_server(label: &str) -> wiremock::MockServer {
    // This test mounts a provider-specific model catalog below. The shared
    // helper installs a one-shot empty /models response, which would win the
    // first catalog lookup and hide this provider's fixture.
    let server = MockServer::start().await;
    // Parse the rich fixture at runtime instead of expanding one deeply
    // recursive json! macro for all native ModelInfo fields.
    let mut catalog: Value = serde_json::from_str(
        r#"{
            "models": [{
                "slug": "mock-model",
                "display_name": "fixture model",
                "description": "fixture model",
                "default_reasoning_level": null,
                "supported_reasoning_levels": [],
                "shell_type": "shell_command",
                "visibility": "list",
                "supported_in_api": true,
                "priority": 0,
                "additional_speed_tiers": [],
                "service_tiers": [],
                "default_service_tier": null,
                "availability_nux": null,
                "upgrade": null,
                "model_messages": null,
                "include_skills_usage_instructions": false,
                "include_plugin_usage_instructions": false,
                "include_apps_usage_instructions": true,
                "supports_reasoning_summary_parameter": true,
                "default_reasoning_summary": "auto",
                "support_verbosity": false,
                "default_verbosity": null,
                "apply_patch_tool_type": null,
                "web_search_tool_type": "text",
                "truncation_policy": {"mode": "bytes", "limit": 10000},
                "supports_image_detail_original": false,
                "context_window": 100000,
                "max_context_window": 100000,
                "auto_compact_token_limit": null,
                "comp_hash": null,
                "effective_context_window_percent": 95,
                "experimental_supported_tools": [],
                "input_modalities": ["text"],
                "supports_search_tool": false,
                "use_responses_lite": false,
                "node_repl_auto_review_required": false,
                "node_repl_disabled": false,
                "auto_review_model_override": null,
                "model_specialty": null,
                "tool_mode": null,
                "multi_agent_version": null,
                "multi_agent_reasoning_effort": null
            }]
        }"#,
    )
    .expect("valid rich model catalog fixture");
    catalog["models"][0]["display_name"] = json!(format!("{label} model"));
    if label == "future" {
        catalog = json!({"data": [{"id": "future-model-only"}]});
    }
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(catalog))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(PortableProvider(label.to_owned()))
        .mount(&server)
        .await;
    server
}

async fn completed(mcp: &mut TestAppServer) -> Result<()> {
    let notification = timeout(
        WAIT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;
    let params = serde_json::to_value(notification)?;
    assert_eq!(
        params
            .pointer("/params/turn/status")
            .and_then(Value::as_str),
        Some("completed"),
        "turn failed: {params}"
    );
    assert_eq!(
        params.pointer("/params/turn/error"),
        Some(&Value::Null),
        "turn failed: {params}"
    );
    Ok(())
}

async fn compact(mcp: &mut TestAppServer, thread_id: &str) -> Result<()> {
    let id = mcp
        .send_thread_compact_start_request(ThreadCompactStartParams {
            thread_id: thread_id.to_owned(),
        })
        .await?;
    let _: ThreadCompactStartResponse = timeout(WAIT, mcp.read_response(id)).await??;
    completed(mcp).await
}

async fn wait_for_active_turn(mcp: &mut TestAppServer) -> Result<()> {
    loop {
        let notification = timeout(
            WAIT,
            mcp.read_stream_until_notification_message("thread/status/changed"),
        )
        .await??;
        let notification = serde_json::to_value(notification)?;
        if notification
            .pointer("/params/status/type")
            .and_then(Value::as_str)
            == Some("active")
        {
            return Ok(());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn provider_selection_same_thread_round_trips_compact_and_restart() -> Result<()> {
    let official = fixture_server("openai").await;
    let xingchi = fixture_server("xingchi").await;
    let omniai = fixture_server("omniai").await;
    let agentrouter = fixture_server("agentrouter").await;
    let future = fixture_server("future").await;
    let codex_home = TempDir::new()?;
    let mut extra = String::new();
    for (id, server) in [
        ("omniai", &omniai),
        ("agentrouter", &agentrouter),
        ("future-provider", &future),
    ] {
        extra.push_str(&format!(
            "\n[model_providers.{id}]\nname = '{id}'\nbase_url = '{}/v1'\nwire_api = 'responses'\nexperimental_bearer_token = 'fixture-{id}'\n",
            server.uri(),
        ));
    }
    MockResponsesConfig::new(&xingchi.uri())
        .with_model_provider("xingchi")
        .with_provider_name("xingchi")
        .with_root_config(&format!("compact_prompt = 'compact'\nmodel_auto_compact_token_limit = 10000000\nopenai_base_url = '{}/v1'", official.uri()))
        .with_provider_config("experimental_bearer_token = 'fixture-xingchi'")
        .with_extra_config(&extra).write(codex_home.path())?;
    login_with_api_key(
        codex_home.path(),
        "fixture-openai",
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )?;
    write_models_cache(codex_home.path()).await?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&[
            ("OPENAI_API_KEY", None),
            ("CODEX_RESCUE_MIXED_MODEL_PICKER", Some("1")),
        ])
        .build_initialized_with_timeout(WAIT)
        .await?;
    // TestAppServer may normalize attribution settings when it sees auth.json.
    // Capture the comparison point after that startup-only fixture behavior.
    let config_before = std::fs::read(codex_home.path().join("config.toml"))?;
    let thread = start_thread(&mut mcp).await?.thread;
    start_text_turn(&mut mcp, thread.id.clone()).await?;
    completed(&mut mcp).await?;
    let list_id = mcp
        .send_raw_request("model/list", Some(json!({"includeHidden": true})))
        .await?;
    let models: ModelListResponse = timeout(WAIT, mcp.read_response(list_id)).await??;
    let qualified = models
        .data
        .iter()
        .find(|model| model.model == "codex-provider:xingchi:mock-model")
        .expect("dynamic provider model entry");
    assert!(qualified.supported_reasoning_efforts.is_empty());
    assert_eq!(
        qualified.input_modalities,
        vec![codex_protocol::openai_models::InputModality::Text]
    );
    for provider in ["omniai", "agentrouter"] {
        assert!(
            models
                .data
                .iter()
                .any(|model| model.model == format!("codex-provider:{provider}:mock-model"))
        );
    }
    assert!(
        models
            .data
            .iter()
            .any(|model| model.model == "codex-provider:future-provider:future-model-only")
    );
    let official_selector = models
        .data
        .iter()
        .find(|model| model.model.starts_with("codex-provider:openai:"))
        .expect("native OpenAI picker entry")
        .model
        .clone();
    let official_model = official_selector
        .strip_prefix("codex-provider:openai:")
        .expect("native model selector");

    let rejected_settings = mcp
        .send_thread_settings_update_request(ThreadSettingsUpdateParams {
            thread_id: thread.id.clone(),
            model: Some(official_selector.clone()),
            permissions: Some("default".to_string()),
            sandbox_policy: Some(SandboxPolicy::ReadOnly {
                network_access: false,
            }),
            ..Default::default()
        })
        .await?;
    let error = timeout(
        WAIT,
        mcp.read_stream_until_error_message(RequestId::Integer(rejected_settings)),
    )
    .await??;
    assert!(
        error
            .error
            .message
            .contains("`permissions` cannot be combined")
    );

    let rejected_turn = mcp
        .send_turn_start_request(TurnStartParams {
            thread_id: thread.id.clone(),
            model: Some(official_selector.clone()),
            input: vec![V2UserInput::Text {
                text: "rejected input".to_string(),
                text_elements: Vec::new(),
            }],
            tool_output: Some(Box::new(TurnToolOutput {
                name: "fixture_tool".to_string(),
                namespace: None,
                output: FunctionCallOutputBody::Text("unexpected tool output".to_string()),
                retain: false,
            })),
            ..Default::default()
        })
        .await?;
    let error = timeout(
        WAIT,
        mcp.read_stream_until_error_message(RequestId::Integer(rejected_turn)),
    )
    .await??;
    assert!(
        error
            .error
            .message
            .contains("`toolOutput` cannot be combined")
    );
    let id = mcp
        .send_thread_read_request(ThreadReadParams {
            thread_id: thread.id.clone(),
            include_turns: true,
        })
        .await?;
    let read: ThreadReadResponse = timeout(WAIT, mcp.read_response(id)).await??;
    assert_eq!(read.thread.model_provider, thread.model_provider);
    assert_eq!(read.thread.turns.len(), 1);

    for _ in 0..3 {
        for (provider, native_model) in [
            ("omniai", "mock-model"),
            ("agentrouter", "mock-model"),
            ("future-provider", "future-model-only"),
            ("xingchi", "mock-model"),
        ] {
            let id = mcp
                .send_thread_settings_update_request(ThreadSettingsUpdateParams {
                    thread_id: thread.id.clone(),
                    model: Some(format!("codex-provider:{provider}:{native_model}")),
                    ..Default::default()
                })
                .await?;
            let _: ThreadSettingsUpdateResponse = timeout(WAIT, mcp.read_response(id)).await??;
            // Compact must work as the FIRST operation on the alternative
            // provider, before any regular turn establishes portability debt.
            compact(&mut mcp, &thread.id).await?;
            start_text_turn(&mut mcp, thread.id.clone()).await?;
            completed(&mut mcp).await?;
            let id = mcp
                .send_thread_read_request(ThreadReadParams {
                    thread_id: thread.id.clone(),
                    include_turns: true,
                })
                .await?;
            let read: ThreadReadResponse = timeout(WAIT, mcp.read_response(id)).await??;
            assert_eq!(read.thread.id, thread.id);
            assert_eq!(read.thread.model_provider, provider);
            assert!(
                read.thread.turns.len() >= 2,
                "transcript must survive compaction"
            );
        }
        // Use the exact selector returned by the Desktop model/list API to
        // return to native OpenAI, rather than hand-constructing an alias.
        let id = mcp
            .send_thread_settings_update_request(ThreadSettingsUpdateParams {
                thread_id: thread.id.clone(),
                model: Some(official_selector.clone()),
                ..Default::default()
            })
            .await?;
        let _: ThreadSettingsUpdateResponse = timeout(WAIT, mcp.read_response(id)).await??;
        start_text_turn(&mut mcp, thread.id.clone()).await?;
        completed(&mut mcp).await?;
        let id = mcp
            .send_thread_read_request(ThreadReadParams {
                thread_id: thread.id.clone(),
                include_turns: true,
            })
            .await?;
        let read: ThreadReadResponse = timeout(WAIT, mcp.read_response(id)).await??;
        assert_eq!(read.thread.id, thread.id);
        assert_eq!(read.thread.model_provider, "openai");
    }
    // Restart while a different provider is active, rather than returning to
    // the process default first.
    let id = mcp
        .send_thread_settings_update_request(ThreadSettingsUpdateParams {
            thread_id: thread.id.clone(),
            model: Some("codex-provider:agentrouter:mock-model".into()),
            ..Default::default()
        })
        .await?;
    let _: ThreadSettingsUpdateResponse = timeout(WAIT, mcp.read_response(id)).await??;
    start_text_turn(&mut mcp, thread.id.clone()).await?;
    completed(&mut mcp).await?;
    assert!(mcp.shutdown_gracefully().await?.success());
    drop(mcp);
    let mut restarted = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&[
            ("OPENAI_API_KEY", None),
            ("CODEX_RESCUE_MIXED_MODEL_PICKER", Some("1")),
        ])
        .build_initialized_with_timeout(WAIT)
        .await?;
    let id = restarted
        .send_thread_resume_request(ThreadResumeParams {
            thread_id: thread.id.clone(),
            ..Default::default()
        })
        .await?;
    let resumed: ThreadResumeResponse = timeout(WAIT, restarted.read_response(id)).await??;
    assert_eq!(resumed.thread.id, thread.id);
    assert_eq!(resumed.thread.model_provider, "agentrouter");
    start_text_turn(&mut restarted, thread.id.clone()).await?;
    completed(&mut restarted).await?;
    for (provider, native_model, server, minimum_requests) in [
        ("xingchi", "mock-model", &xingchi, 6),
        ("omniai", "mock-model", &omniai, 6),
        ("agentrouter", "mock-model", &agentrouter, 6),
        ("future-provider", "future-model-only", &future, 6),
        ("openai", official_model, &official, 3),
    ] {
        let requests = server.received_requests().await.unwrap();
        let requests = requests
            .iter()
            .filter(|request| request.method == "POST" && request.url.path() == "/v1/responses")
            .collect::<Vec<_>>();
        assert!(
            requests.len() >= minimum_requests,
            "missing requests at {provider}"
        );
        for request in requests {
            let body: Value = request.body_json()?;
            assert_eq!(body["model"], native_model);
            let metadata: Value = serde_json::from_str(
                body["client_metadata"]["x-codex-turn-metadata"]
                    .as_str()
                    .expect("turn metadata"),
            )?;
            assert_eq!(metadata["thread_id"], thread.id);
            let authorization = request.headers.get("authorization").ok_or_else(|| {
                anyhow::anyhow!("missing authorization header for {provider} Responses POST")
            })?;
            assert_eq!(
                authorization.to_str()?,
                format!("Bearer fixture-{provider}")
            );
        }
    }
    assert_eq!(
        std::fs::read(codex_home.path().join("config.toml"))?,
        config_before
    );
    Ok(())
}

#[derive(Clone)]
struct Stuck105(Arc<Mutex<(u64, bool)>>);

impl Respond for Stuck105 {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = request.body_json().expect("Responses JSON");
        let mut state = self.0.lock().expect("stuck provider state lock");
        // Only a summary from the alternate provider releases the simulated
        // stuck history. A compact on the original provider is rejected.
        if body["input"].to_string().contains("KEEP_SENTINEL omniai") {
            state.1 = true;
        }
        if state.0 >= 105 && !state.1 {
            return ResponseTemplate::new(400).set_body_json(json!({"error": {
                "code": "session_turn_limit_exceeded",
                "message": "This conversation has reached 105 model turns. Run /compact to continue with a summarized context, or /new to start a new session."
            }}));
        }
        state.0 += 1;
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(responses::sse(vec![
                responses::ev_assistant_message("reply", "KEEP_SENTINEL xingchi"),
                responses::ev_completed("ok"),
            ]))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn provider_selection_recovers_stuck_105_with_alternative_compact_same_thread() -> Result<()>
{
    let original = responses::start_mock_server().await;
    let alternate = fixture_server("omniai").await;
    let state = Arc::new(Mutex::new((0, false)));
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(Stuck105(Arc::clone(&state)))
        .mount(&original)
        .await;
    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&original.uri()).with_model_provider("xingchi")
        .with_provider_name("xingchi")
        .with_provider_config("experimental_bearer_token = 'fixture-xingchi'")
        .with_root_config("compact_prompt = 'compact'\nmodel_auto_compact_token_limit = 10000000")
        .with_extra_config(&format!("[model_providers.omniai]\nname = 'omniai'\nbase_url = '{}/v1'\nwire_api = 'responses'\nexperimental_bearer_token = 'fixture-omniai'", alternate.uri()))
        .write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized_with_timeout(WAIT)
        .await?;
    let thread = start_thread(&mut mcp).await?.thread;
    for _ in 0..105 {
        start_text_turn(&mut mcp, thread.id.clone()).await?;
        completed(&mut mcp).await?;
    }
    start_text_turn(&mut mcp, thread.id.clone()).await?;
    let failed = timeout(
        WAIT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;
    let failed = serde_json::to_value(failed)?;
    assert_eq!(
        failed
            .pointer("/params/turn/status")
            .and_then(Value::as_str),
        Some("failed")
    );
    assert!(!state.lock().unwrap().1);
    for provider in ["omniai", "xingchi"] {
        let id = mcp
            .send_thread_settings_update_request(ThreadSettingsUpdateParams {
                thread_id: thread.id.clone(),
                model: Some(format!("codex-provider:{provider}:mock-model")),
                ..Default::default()
            })
            .await?;
        let _: ThreadSettingsUpdateResponse = timeout(WAIT, mcp.read_response(id)).await??;
        if provider == "omniai" {
            compact(&mut mcp, &thread.id).await?;
        }
        start_text_turn(&mut mcp, thread.id.clone()).await?;
        completed(&mut mcp).await?;
    }
    assert!(state.lock().unwrap().1);
    let id = mcp
        .send_thread_read_request(ThreadReadParams {
            thread_id: thread.id.clone(),
            include_turns: true,
        })
        .await?;
    let read: ThreadReadResponse = timeout(WAIT, mcp.read_response(id)).await??;
    assert_eq!(read.thread.id, thread.id);
    assert_eq!(read.thread.model_provider, "xingchi");
    assert!(read.thread.turns.len() >= 105);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn provider_selection_rejects_active_turn_without_losing_work() -> Result<()> {
    let original = responses::start_mock_server().await;
    let alternate = fixture_server("omniai").await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(responses::sse(vec![
                    responses::ev_assistant_message(
                        "reply",
                        "KEEP_SENTINEL completed original work",
                    ),
                    responses::ev_completed("ok"),
                ]))
                .set_delay(Duration::from_secs(2)),
        )
        .mount(&original)
        .await;
    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&original.uri()).with_model_provider("xingchi")
        .with_provider_name("xingchi")
        .with_provider_config("experimental_bearer_token = 'fixture-xingchi'")
        .with_extra_config(&format!("[model_providers.omniai]\nname = 'omniai'\nbase_url = '{}/v1'\nwire_api = 'responses'\nexperimental_bearer_token = 'fixture-omniai'", alternate.uri()))
        .write(codex_home.path())?;
    write_models_cache(codex_home.path()).await?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized_with_timeout(WAIT)
        .await?;
    let thread = start_thread(&mut mcp).await?.thread;
    start_text_turn(&mut mcp, thread.id.clone()).await?;
    // Switch immediately after admission, before waiting for the asynchronous
    // status notification. A stale idle notification must not permit shutdown.
    let id = mcp
        .send_thread_settings_update_request(ThreadSettingsUpdateParams {
            thread_id: thread.id.clone(),
            model: Some("codex-provider:omniai:mock-model".into()),
            ..Default::default()
        })
        .await?;
    let error = timeout(
        WAIT,
        mcp.read_stream_until_error_message(codex_app_server_protocol::RequestId::Integer(id)),
    )
    .await??;
    assert!(error.error.message.contains("wait for the active turn"));
    wait_for_active_turn(&mut mcp).await?;
    // Selecting the current provider uses the existing settings path and must
    // not be rejected as a runtime replacement while the turn is active.
    let id = mcp
        .send_thread_settings_update_request(ThreadSettingsUpdateParams {
            thread_id: thread.id.clone(),
            model: Some("codex-provider:xingchi:mock-model".into()),
            ..Default::default()
        })
        .await?;
    let _: ThreadSettingsUpdateResponse = timeout(WAIT, mcp.read_response(id)).await??;
    completed(&mut mcp).await?;
    assert!(alternate.received_requests().await.unwrap().is_empty());
    let id = mcp
        .send_thread_read_request(ThreadReadParams {
            thread_id: thread.id.clone(),
            include_turns: true,
        })
        .await?;
    let read: ThreadReadResponse = timeout(WAIT, mcp.read_response(id)).await??;
    assert_eq!(read.thread.id, thread.id);
    assert_eq!(read.thread.model_provider, "xingchi");
    assert!(serde_json::to_string(&read)?.contains("completed original work"));
    Ok(())
}

#[tokio::test]
async fn provider_selection_turn_commits_with_native_settings() -> Result<()> {
    let original = fixture_server("xingchi").await;
    let alternate = fixture_server("omniai").await;
    let home = TempDir::new()?;
    write_provider_transaction_config(&home, &original, &alternate).await?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized_with_timeout(WAIT)
        .await?;
    let thread = start_thread(&mut mcp).await?.thread;
    let seed = "provider transaction seed";
    let accepted = "admitted alongside the switch";
    let id = mcp
        .send_raw_request(
            "turn/start",
            Some(transaction_turn(&thread.id, seed, "mock-model", "never")),
        )
        .await?;
    let _: TurnStartResponse = timeout(WAIT, mcp.read_response(id)).await??;
    completed(&mut mcp).await?;

    let id = mcp
        .send_raw_request(
            "turn/start",
            Some(transaction_turn(
                &thread.id,
                accepted,
                "codex-provider:omniai:mock-model",
                "on-request",
            )),
        )
        .await?;
    let response: TurnStartResponse = timeout(WAIT, mcp.read_response(id)).await??;
    completed(&mut mcp).await?;
    let active = read_provider_transaction_thread(&mut mcp, &thread.id).await?;
    assert_eq!(active.thread.model_provider, "omniai");
    assert_eq!(active.thread.turns.len(), 2);
    assert_eq!(active.thread.turns[1].id, response.turn.id);
    let observed = alternate
        .received_requests()
        .await
        .context("request recording enabled")?;
    let posts = observed
        .iter()
        .filter(|request| request.method == "POST" && request.url.path() == "/v1/responses")
        .collect::<Vec<_>>();
    assert_eq!(posts.len(), 1);
    let body: Value = posts[0].body_json()?;
    assert_eq!(body["model"], "mock-model");
    let input = serde_json::to_string(&body["input"])?;
    assert!(input.contains(seed));
    assert!(input.contains(accepted));

    let cold = cold_resume_provider_transaction(mcp, &home, &thread.id).await?;
    assert_eq!(cold.thread.id, thread.id);
    assert_eq!(cold.thread.model_provider, "omniai");
    assert_eq!(cold.model, "mock-model");
    assert_eq!(
        serde_json::to_value(cold.approval_policy)?,
        json!("on-request")
    );
    assert_eq!(cold.thread.turns.len(), 2);
    assert_eq!(cold.thread.turns[1].id, response.turn.id);
    Ok(())
}

#[tokio::test]
async fn provider_selection_native_rejection_keeps_cold_route() -> Result<()> {
    let original = fixture_server("xingchi").await;
    let alternate = fixture_server("omniai").await;
    let home = TempDir::new()?;
    write_provider_transaction_config(&home, &original, &alternate).await?;
    std::fs::write(
        home.path().join("requirements.toml"),
        "allowed_approval_policies = ['never']\n",
    )?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized_with_timeout(WAIT)
        .await?;
    let thread = start_thread(&mut mcp).await?.thread;
    start_text_turn(&mut mcp, thread.id.clone()).await?;
    completed(&mut mcp).await?;
    let before = read_provider_transaction_thread(&mut mcp, &thread.id).await?;

    let selector = "codex-provider:omniai:mock-model";
    for (method, params) in [
        (
            "turn/start",
            transaction_turn(&thread.id, "discard this input", selector, "on-request"),
        ),
        (
            "thread/settings/update",
            json!({
                "threadId": thread.id, "model": selector, "approvalPolicy": "on-request",
            }),
        ),
    ] {
        let id = mcp.send_raw_request(method, Some(params)).await?;
        let error = timeout(
            WAIT,
            mcp.read_stream_until_error_message(RequestId::Integer(id)),
        )
        .await??;
        assert!(error.error.message.contains("approval_policy"), "{error:?}");
        let after = read_provider_transaction_thread(&mut mcp, &thread.id).await?;
        assert_eq!(after.thread.id, thread.id);
        assert_eq!(after.thread.model_provider, "xingchi");
        assert_eq!(after.thread.turns, before.thread.turns);
    }
    assert!(
        alternate
            .received_requests()
            .await
            .context("request recording enabled")?
            .iter()
            .all(|request| request.method != "POST")
    );
    let cold = cold_resume_provider_transaction(mcp, &home, &thread.id).await?;
    assert_eq!(cold.thread.id, thread.id);
    assert_eq!(cold.thread.model_provider, "xingchi");
    assert_eq!(cold.thread.turns, before.thread.turns);
    Ok(())
}

async fn write_provider_transaction_config(
    home: &TempDir,
    original: &MockServer,
    alternate: &MockServer,
) -> Result<()> {
    MockResponsesConfig::new(&original.uri())
        .with_model_provider("xingchi")
        .with_provider_name("xingchi")
        .with_provider_config("experimental_bearer_token = 'fixture-xingchi'")
        .with_extra_config(&format!(
            "[model_providers.omniai]\nname = 'omniai'\nbase_url = '{}/v1'\nwire_api = 'responses'\nexperimental_bearer_token = 'fixture-omniai'",
            alternate.uri()
        ))
        .write(home.path())?;
    write_models_cache(home.path()).await?;
    Ok(())
}

fn transaction_turn(thread_id: &str, text: &str, model: &str, approval_policy: &str) -> Value {
    json!({
        "threadId": thread_id,
        "input": [{"type":"text", "text":text, "textElements":[]}],
        "model": model,
        "approvalPolicy": approval_policy,
    })
}

async fn read_provider_transaction_thread(
    mcp: &mut TestAppServer,
    thread_id: &str,
) -> Result<ThreadReadResponse> {
    let id = mcp
        .send_thread_read_request(ThreadReadParams {
            thread_id: thread_id.to_owned(),
            include_turns: true,
        })
        .await?;
    Ok(timeout(WAIT, mcp.read_response(id)).await??)
}

async fn cold_resume_provider_transaction(
    mut mcp: TestAppServer,
    home: &TempDir,
    thread_id: &str,
) -> Result<ThreadResumeResponse> {
    assert!(mcp.shutdown_gracefully().await?.success());
    drop(mcp);
    let mut restarted = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized_with_timeout(WAIT)
        .await?;
    let id = restarted
        .send_thread_resume_request(ThreadResumeParams {
            thread_id: thread_id.to_owned(),
            ..Default::default()
        })
        .await?;
    let mut response: ThreadResumeResponse = timeout(WAIT, restarted.read_response(id)).await??;
    let verified = read_provider_transaction_thread(&mut restarted, thread_id).await?;
    assert_eq!(
        response.thread.model_provider,
        verified.thread.model_provider
    );
    response.thread = verified.thread;
    assert!(restarted.shutdown_gracefully().await?.success());
    Ok(response)
}
