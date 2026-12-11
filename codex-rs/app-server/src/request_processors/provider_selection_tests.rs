use super::*;
use pretty_assertions::assert_eq;

#[test]
fn provider_selection_decodes_only_explicit_selectors() {
    assert_eq!(decode("gpt-test").unwrap(), None);
    for provider in [
        "openai",
        "xingchi",
        "omniai",
        "agentrouter",
        "future-provider",
        "future.provider",
    ] {
        assert_eq!(
            decode(&format!("codex-provider:{provider}:model:version")).unwrap(),
            Some((Cow::Borrowed(provider), "model:version"))
        );
    }
    for value in [
        "codex-provider::model",
        "codex-provider:future-provider:",
        "codex-provider:xingchi:",
        "codex-provider:omniai:model\n",
    ] {
        assert!(decode(value).is_err());
    }
}

#[test]
fn provider_selection_normalizes_native_model() {
    let mut model = Some("codex-provider:agentrouter:gpt-test".to_owned());
    let mut mode = None;
    assert_eq!(
        normalize(&mut model, &mut mode).unwrap(),
        Some(("agentrouter".into(), "gpt-test".into()))
    );
    assert_eq!(model.as_deref(), Some("gpt-test"));
}

#[test]
fn provider_selection_normalizes_openai_return_from_mixed_catalog() {
    let mut model = Some("codex-provider:openai:gpt-test".to_owned());
    let mut mode = None;

    assert_eq!(
        normalize(&mut model, &mut mode).unwrap(),
        Some(("openai".into(), "gpt-test".into()))
    );
    assert_eq!(model.as_deref(), Some("gpt-test"));
}

#[test]
fn provider_selection_round_trips_quoted_provider_keys() {
    let provider = "team:provider%3A";
    let selector = encode(provider, "model:revision");
    assert_eq!(
        decode(&selector).expect("the emitted selector must parse"),
        Some((Cow::Borrowed(provider), "model:revision"))
    );
}
