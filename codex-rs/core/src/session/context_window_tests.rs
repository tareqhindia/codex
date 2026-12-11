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
