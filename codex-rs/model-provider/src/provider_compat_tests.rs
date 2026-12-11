use super::*;
use codex_protocol::error::CodexErrorDetails;

#[test]
fn turn_guard_official_provider_keeps_original_stream_error_text() {
    let provider = create_model_provider(
        ModelProviderInfo::create_openai_provider(/*base_url*/ None),
        /*auth_manager*/ None,
    );
    let error = provider.map_api_error(ApiError::Retryable {
        message: serde_json::json!({"error": {
            "code": "session_turn_limit_exceeded", "message": "original message",
        }})
        .to_string(),
        retry_after: None,
    });
    assert!(
        matches!(error.details(), CodexErrorDetails::Stream(message) if message == "original message")
    );
    let ordinary = provider.map_api_error(ApiError::Retryable {
        message: "ordinary reconnect".into(),
        retry_after: None,
    });
    assert!(
        matches!(ordinary.details(), CodexErrorDetails::Stream(message) if message == "ordinary reconnect")
    );
}
