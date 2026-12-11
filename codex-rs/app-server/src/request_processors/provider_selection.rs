//! Provider-qualified model IDs using the existing Desktop model/settings RPCs.
//! These IDs are selectors only and must never be sent upstream as model names.
use super::*;
use std::borrow::Cow;

const PREFIX: &str = "codex-provider:";

pub(crate) fn encode(provider: &str, model: &str) -> String {
    let provider = provider.replace('%', "%25").replace(':', "%3A");
    format!("{PREFIX}{provider}:{model}")
}

pub(crate) fn decode(value: &str) -> Result<Option<(Cow<'_, str>, &str)>, JSONRPCErrorError> {
    let Some(value) = value.strip_prefix(PREFIX) else {
        return Ok(None);
    };
    let (provider, model) = value
        .split_once(':')
        .ok_or_else(|| invalid_request("invalid provider-qualified model"))?;
    let provider = if provider.contains("%25") || provider.contains("%3A") {
        Cow::Owned(provider.replace("%3A", ":").replace("%25", "%"))
    } else {
        Cow::Borrowed(provider)
    };
    if provider.is_empty()
        || provider.len() > 128
        || provider.chars().any(char::is_control)
        || model.is_empty()
        || model.len() > 128
        || model.chars().any(char::is_control)
    {
        return Err(invalid_request("invalid provider-qualified model"));
    }
    Ok(Some((provider, model)))
}

pub(crate) fn normalize(
    model: &mut Option<String>,
    mode: &mut Option<codex_protocol::config_types::CollaborationMode>,
) -> Result<Option<(String, String)>, JSONRPCErrorError> {
    let selection = mode
        .as_ref()
        .map(|mode| mode.settings.model.as_str())
        .or(model.as_deref())
        .map(decode)
        .transpose()?
        .flatten()
        .map(|(provider, model)| (provider.into_owned(), model.to_owned()));
    if let Some((_, native_model)) = &selection {
        *model = Some(native_model.clone());
        if let Some(mode) = mode.as_mut() {
            mode.settings.model = native_model.clone();
        }
    }
    Ok(selection)
}

/// Unwrap a selector and retain its exact provider through runtime config resolution.
pub(super) fn normalize_thread_model(
    model: &mut Option<String>,
    provider: &mut Option<String>,
) -> Result<Option<String>, JSONRPCErrorError> {
    let Some(value) = model.as_deref() else {
        return Ok(None);
    };
    let Some((selected_provider, selected_model)) = decode(value)? else {
        return Ok(None);
    };
    if provider
        .as_deref()
        .is_some_and(|id| id != selected_provider.as_ref())
    {
        return Err(invalid_request(
            "modelProvider conflicts with the provider-qualified model",
        ));
    }
    let selected_provider = selected_provider.into_owned();
    *model = Some(selected_model.to_owned());
    *provider = Some(selected_provider.clone());
    Ok(Some(selected_provider))
}

pub(super) fn check_qualified_provider(
    requested: Option<&str>,
    config: &Config,
) -> Result<(), JSONRPCErrorError> {
    let Some(requested) = requested.filter(|id| *id != config.model_provider_id.as_str()) else {
        return Ok(());
    };
    let error = match config.config_layer_stack.required_model_provider() {
        Some(required) if required != requested => {
            codex_app_server_protocol::ModelProviderError::ModelProviderPolicyConflict {
                model_provider: requested.to_owned(),
                required_model_provider: required.to_owned(),
            }
        }
        _ => codex_app_server_protocol::ModelProviderError::ModelProviderMismatch {
            model_provider: requested.to_owned(),
            current_model_provider: config.model_provider_id.clone(),
        },
    };
    Err(config_load_error(&std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        error,
    )))
}

#[cfg(test)]
#[path = "provider_selection_tests.rs"]
mod tests;
