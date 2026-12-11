use super::*;
use crate::AuthError;
use crate::auth::AuthProvider;
use crate::provider::RetryConfig;
use codex_client::Request;
use codex_client::Response;
use codex_client::StreamResponse;
use codex_client::TransportError;
use http::StatusCode;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Clone)]
struct CatalogTransport {
    requests: Arc<Mutex<Vec<Request>>>,
    body: serde_json::Value,
}

impl HttpTransport for CatalogTransport {
    async fn execute(&self, request: Request) -> Result<Response, TransportError> {
        self.requests.lock().expect("request lock").push(request);
        let mut headers = HeaderMap::new();
        headers.insert(ETAG, http::HeaderValue::from_static("catalog-v1"));
        Ok(Response {
            status: StatusCode::OK,
            headers,
            body: serde_json::to_vec(&self.body).expect("catalog JSON").into(),
        })
    }

    async fn stream(&self, _request: Request) -> Result<StreamResponse, TransportError> {
        Err(TransportError::Build("unexpected stream".to_string()))
    }
}

struct CatalogAuth;

impl AuthProvider for CatalogAuth {
    fn add_auth_headers(&self, headers: &mut HeaderMap) -> Result<(), AuthError> {
        headers.insert(
            http::header::AUTHORIZATION,
            http::HeaderValue::from_static("Bearer fixture-key"),
        );
        Ok(())
    }
}

fn fixture_model(id: String) -> ModelInfo {
    serde_json::from_value(json!({
        "slug": id, "display_name": id, "description": null,
        "supported_reasoning_levels": [], "shell_type": "shell_command",
        "visibility": "list", "supported_in_api": true, "priority": 0,
        "availability_nux": null, "upgrade": null, "support_verbosity": false,
        "default_verbosity": null, "apply_patch_tool_type": null,
        "truncation_policy": { "mode": "bytes", "limit": 10000 },
        "experimental_supported_tools": []
    }))
    .expect("minimal rich model fixture")
}

fn client(body: serde_json::Value) -> (ModelsClient<CatalogTransport>, Arc<Mutex<Vec<Request>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let transport = CatalogTransport {
        requests: requests.clone(),
        body,
    };
    let provider = Provider {
        name: "unregistered-provider".to_string(),
        base_url: "https://fixture.invalid/v1".to_string(),
        query_params: None,
        headers: HeaderMap::new(),
        retry: RetryConfig {
            max_attempts: 1,
            base_delay: Duration::from_millis(1),
            retry_429: false,
            retry_5xx: false,
            retry_transport: false,
        },
        stream_idle_timeout: Duration::from_secs(1),
    };
    (
        ModelsClient::new(transport, provider, Arc::new(CatalogAuth)),
        requests,
    )
}

#[tokio::test]
async fn provider_selection_external_standard_catalog_preserves_ids_auth_and_etag() {
    let (client, requests) = client(json!({ "object": "list", "data": [
        { "id": "new-family/opaque:model@v2", "object": "model" },
        { "id": "added-later" }
    ] }));
    let url = "https://fixture.invalid/v1/models?tenant=fixture".to_string();
    let (models, etag) = client
        .list_external_models(url.clone(), HeaderMap::new(), fixture_model)
        .await
        .expect("standard catalog");
    assert_eq!(
        models,
        vec![
            fixture_model("new-family/opaque:model@v2".to_string()),
            fixture_model("added-later".to_string())
        ]
    );
    assert_eq!(etag.as_deref(), Some("catalog-v1"));
    let requests = requests.lock().expect("request lock");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url, url);
    assert_eq!(
        requests[0]
            .headers
            .get(http::header::AUTHORIZATION)
            .expect("auth"),
        "Bearer fixture-key"
    );
}

#[tokio::test]
async fn provider_selection_external_rich_catalog_keeps_advertised_metadata() {
    let mut expected = fixture_model("rich-fixture".to_string());
    expected.context_window = Some(123456);
    // Give the round-tripped rich fixture canonical instructions. ModelsResponse
    // also emits a legacy base_instructions field, which is promoted on decode.
    expected.model_messages = Some(
        serde_json::from_value(json!({"instructions_template": "fixture instructions"}))
            .expect("canonical model messages"),
    );
    let (models_client, _) = client(
        serde_json::to_value(ModelsResponse {
            models: vec![expected.clone()],
        })
        .expect("rich response"),
    );
    let (models, _) = models_client
        .list_external_models(
            "https://fixture.invalid/models".to_string(),
            HeaderMap::new(),
            |_| panic!("rich metadata must not use fallback"),
        )
        .await
        .expect("rich catalog");
    assert_eq!(models, vec![expected]);

    // External providers can advertise rich model metadata without the
    // Codex-specific instruction fields. That catalog remains discoverable,
    // with the same empty-instruction behavior used for ID-only entries.
    let mut expected_without_instructions = fixture_model("rich-without-instructions".to_string());
    expected_without_instructions.context_window = Some(654321);
    let mut body = serde_json::to_value(ModelsResponse {
        models: vec![expected_without_instructions.clone()],
    })
    .expect("rich response without instructions");
    body["models"][0]
        .as_object_mut()
        .expect("rich model object")
        .remove("base_instructions");
    let (client, _) = client(body);
    let (models, _) = client
        .list_external_models(
            "https://fixture.invalid/models".to_string(),
            HeaderMap::new(),
            |_| panic!("rich metadata must not use fallback"),
        )
        .await
        .expect("rich catalog without model-specific instructions");
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].slug, expected_without_instructions.slug);
    assert_eq!(models[0].context_window, Some(654321));
    assert_eq!(
        models[0]
            .model_messages
            .as_ref()
            .and_then(|messages| messages.instructions_template.as_deref()),
        Some("")
    );
}

#[tokio::test]
async fn provider_selection_official_decoder_remains_strict_and_external_rejects_invalid_ids() {
    let (models_client, _) = client(json!({"data": [{"id": "opaque-id"}]}));
    assert!(
        models_client
            .list_models(
                "https://fixture.invalid/models".to_string(),
                HeaderMap::new(),
                /*response_body_limit_bytes*/ None
            )
            .await
            .is_err()
    );

    let mut rich_without_instructions = serde_json::to_value(ModelsResponse {
        models: vec![fixture_model("strict-official-fixture".to_string())],
    })
    .expect("rich official response");
    rich_without_instructions["models"][0]
        .as_object_mut()
        .expect("rich model object")
        .remove("base_instructions");
    let (client, _) = client(rich_without_instructions);
    assert!(
        client
            .list_models(
                "https://fixture.invalid/models".to_string(),
                HeaderMap::new(),
                /*response_body_limit_bytes*/ None
            )
            .await
            .is_err()
    );

    for body in [
        json!({"data": [{"id": " "}]}),
        json!({"data": [{"id": 42}]}),
        json!({"error": "denied"}),
    ] {
        let (client, _) = self::client(body);
        assert!(
            client
                .list_external_models(
                    "https://fixture.invalid/models".to_string(),
                    HeaderMap::new(),
                    fixture_model
                )
                .await
                .is_err()
        );
    }
}
