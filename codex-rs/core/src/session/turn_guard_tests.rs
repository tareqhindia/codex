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
