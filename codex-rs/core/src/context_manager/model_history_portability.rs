//! Keeps model-specific opaque payloads in durable history and scopes their request projection.

use codex_history::CodexHarnessMetadata;
use codex_history::ModelHistoryOrigin;
use codex_history::ResponseItemEnvelope;
use codex_history::RolloutItem;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;

pub(crate) fn annotate_opaque_item(
    item: &ResponseItem,
    metadata: &mut Option<CodexHarnessMetadata>,
    model_provider: &str,
    model: &str,
) {
    if has_opaque_payload(item) {
        metadata.get_or_insert_default().opaque_model_origin = Some(Box::new(ModelHistoryOrigin {
            model_provider: model_provider.to_owned(),
            model: model.to_owned(),
        }));
    }
}

fn has_opaque_payload(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::Message {
            encrypted_content, ..
        }
        | ResponseItem::Reasoning {
            encrypted_content, ..
        }
        | ResponseItem::LocalShellCall {
            encrypted_content, ..
        }
        | ResponseItem::FunctionCall {
            encrypted_content, ..
        }
        | ResponseItem::ToolSearchCall {
            encrypted_content, ..
        }
        | ResponseItem::CustomToolCall {
            encrypted_content, ..
        }
        | ResponseItem::WebSearchCall {
            encrypted_content, ..
        }
        | ResponseItem::ImageGenerationCall {
            encrypted_content, ..
        }
        | ResponseItem::ContextCompaction {
            encrypted_content, ..
        } => encrypted_content.is_some(),
        ResponseItem::Compaction { .. } => true,
        _ => false,
    }
}

pub(super) fn project_opaque_items(
    items: &mut Vec<ResponseItemEnvelope>,
    legacy_origin: Option<&LegacyOpaqueModelOrigin>,
    model_provider: &str,
    model: &str,
    native_openai: bool,
) {
    items.retain_mut(|envelope| {
        if !has_opaque_payload(&envelope.item) {
            return true;
        }
        let native_checkpoint = native_openai
            && model_provider == OPENAI_PROVIDER_ID
            && matches!(envelope.item, ResponseItem::Compaction { .. });
        let origin = envelope
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.opaque_model_origin.as_deref())
            .map(|origin| (origin.model_provider.as_str(), Some(origin.model.as_str())))
            .or_else(|| {
                legacy_origin
                    .map(|origin| (origin.model_provider.as_str(), origin.model.as_deref()))
            });
        let keep_for_route = origin.is_some_and(|(provider, producer_model)| {
            provider == model_provider && (native_checkpoint || producer_model == Some(model))
        });
        if matches!(
            envelope.item,
            ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }
        )
            && std::env::var_os("CODEX_GUARDIAN_CHECKPOINT_DIAGNOSTICS").is_some()
        {
            let origin_matches_provider =
                origin.is_some_and(|(provider, _)| provider == model_provider);
            let producer_model_matches =
                origin.is_some_and(|(_, producer_model)| producer_model == Some(model));
            tracing::warn!(
                target: "codex_guardian_checkpoint_diagnostic",
                stage = "opaque_checkpoint_projection",
                item_kind = if matches!(envelope.item, ResponseItem::Compaction { .. }) {
                    "compaction"
                } else {
                    "context_compaction"
                },
                checkpoint_tag = ?envelope
                    .item
                    .id()
                    .map(|id| crate::guardian::guardian_checkpoint_diagnostic_tag(id.as_str())),
                origin_present = origin.is_some(),
                origin_matches_provider,
                producer_model_matches,
                native_openai,
                native_checkpoint,
                kept = keep_for_route,
            );
        }
        if keep_for_route {
            return true;
        }
        let keep_visible_item = match &envelope.item {
            ResponseItem::Reasoning {
                summary, content, ..
            } => !summary.is_empty() || content.as_ref().is_some_and(|content| !content.is_empty()),
            ResponseItem::Message { content, .. } => !content.is_empty(),
            ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. } => false,
            // Preserve the identifiers, schema and ordering of tool calls and their outputs.
            _ => true,
        };
        if keep_visible_item {
            envelope.item.clear_encrypted_content();
        }
        keep_visible_item
    });
}

fn record_unambiguous<'a>(field: &mut Option<&'a str>, value: &'a str) -> Option<()> {
    if value.is_empty() || field.is_some_and(|previous| previous != value) {
        return None;
    }
    *field = Some(value);
    Some(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LegacyOpaqueModelOrigin {
    model_provider: String,
    model: Option<String>,
}

fn record_sidecar_provider<'a>(
    provider: &mut Option<&'a str>,
    envelope: &'a ResponseItemEnvelope,
) -> Option<()> {
    if let Some(origin) = envelope
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.opaque_model_origin.as_deref())
    {
        record_unambiguous(provider, &origin.model_provider)?;
    }
    Some(())
}

/// Infer legacy ownership from an unambiguous route. Native OpenAI may compact
/// with the previous model for its replacement. Other routes require an exact
/// model. Run27 version 0.0.0 could switch without a settings snapshot.
pub(crate) fn legacy_model_history_origin(
    rollout: &[RolloutItem],
) -> Option<LegacyOpaqueModelOrigin> {
    let mut has_versioned_session_meta = false;
    let mut provider = None;
    let mut model = None;
    let mut has_single_model = true;
    for item in rollout {
        match item {
            RolloutItem::SessionMeta(line) => {
                let meta = &line.meta;
                if meta.cli_version.is_empty() || meta.cli_version == "0.0.0" {
                    return None;
                }
                record_unambiguous(&mut provider, meta.model_provider.as_deref()?)?;
                has_versioned_session_meta = true;
            }
            RolloutItem::EventMsg {
                event: EventMsg::ThreadSettingsApplied(event),
                ..
            } => {
                let settings = &event.thread_settings;
                record_unambiguous(&mut provider, &settings.model_provider_id)?;
                has_single_model &= record_unambiguous(&mut model, &settings.model).is_some();
            }
            RolloutItem::TurnContext(context) => {
                has_single_model &= record_unambiguous(&mut model, &context.model).is_some();
            }
            RolloutItem::ResponseItem(envelope) => {
                record_sidecar_provider(&mut provider, envelope)?
            }
            RolloutItem::Compacted(checkpoint) => {
                for envelope in checkpoint.replacement_history.iter().flatten() {
                    record_sidecar_provider(&mut provider, envelope)?;
                }
            }
            _ => {}
        }
    }
    if !has_versioned_session_meta {
        return None;
    }
    let provider = provider?;
    let model = model.filter(|_| has_single_model).map(str::to_owned);
    if model.is_none() && provider != OPENAI_PROVIDER_ID {
        return None;
    }
    Some(LegacyOpaqueModelOrigin {
        model_provider: provider.to_owned(),
        model,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_protocol::protocol::SessionMeta;
    use codex_protocol::protocol::SessionMetaLine;
    use pretty_assertions::assert_eq;
    use serde_json::Value;
    use serde_json::json;

    fn retained(value: Value, producer: Option<(&str, &str)>) -> ResponseItemEnvelope {
        let item = serde_json::from_value(value).expect("response item fixture");
        let mut metadata = None;
        if let Some((provider, model)) = producer {
            annotate_opaque_item(&item, &mut metadata, provider, model);
        }
        ResponseItemEnvelope { item, metadata }
    }

    #[test]
    fn portability_preserves_native_compaction_across_models_without_crossing_routes() {
        let native = retained(
            json!({"type":"compaction", "encrypted_content":"producer-checkpoint"}),
            Some((OPENAI_PROVIDER_ID, "previous-model")),
        );
        let legacy = retained(
            json!({"type":"compaction", "encrypted_content":"unannotated-checkpoint"}),
            None,
        );
        let foreign = retained(
            json!({"type":"compaction", "encrypted_content":"foreign-checkpoint"}),
            Some(("external", "replacement-model")),
        );
        let native_session = RolloutItem::SessionMeta(Box::new(SessionMetaLine {
            meta: SessionMeta {
                cli_version: "0.177.1".to_string(),
                model_provider: Some(OPENAI_PROVIDER_ID.to_string()),
                ..SessionMeta::default()
            },
            git: None,
        }));
        let legacy_origin = legacy_model_history_origin(std::slice::from_ref(&native_session))
            .expect("versioned native routing provenance");
        assert_eq!(legacy_origin.model, None);

        let history = vec![native.clone(), legacy.clone(), foreign.clone()];
        let mut request = history.clone();
        project_opaque_items(
            &mut request,
            Some(&legacy_origin),
            OPENAI_PROVIDER_ID,
            "replacement-model",
            /*native_openai*/ true,
        );
        assert_eq!(request, vec![native.clone(), legacy]);

        let mixed = vec![native_session, RolloutItem::ResponseItem(foreign.clone())];
        assert!(legacy_model_history_origin(&mixed).is_none());
        let mut request = history.clone();
        project_opaque_items(
            &mut request,
            None,
            OPENAI_PROVIDER_ID,
            "replacement-model",
            /*native_openai*/ true,
        );
        assert_eq!(request, vec![native]);

        let mut request = history;
        project_opaque_items(
            &mut request,
            Some(&legacy_origin),
            "external",
            "replacement-model",
            /*native_openai*/ false,
        );
        assert_eq!(request, vec![foreign]);
    }

    #[test]
    fn request_projection_honors_producer_and_preserves_visible_tool_pair() {
        let unknown = retained(
            json!({"type":"reasoning", "summary":[], "encrypted_content":"legacy"}),
            None,
        );
        let checkpoint = retained(
            json!({"type":"compaction", "encrypted_content":"foreign-checkpoint"}),
            Some(("alpha", "shared-model")),
        );
        let reasoning = retained(
            json!({"type":"reasoning", "summary":[{"type":"summary_text", "text":"carry the context"}], "encrypted_content":"foreign-reasoning"}),
            Some(("alpha", "shared-model")),
        );
        let call = retained(
            json!({"type":"function_call", "name":"work", "arguments":"{}", "call_id":"one", "encrypted_content":"foreign-call"}),
            Some(("alpha", "shared-model")),
        );
        let output = retained(
            json!({"type":"function_call_output", "call_id":"one", "output":"keep this output"}),
            None,
        );
        let current = retained(
            json!({"type":"reasoning", "summary":[], "encrypted_content":"current"}),
            Some(("beta", "shared-model")),
        );
        let retained = vec![
            unknown,
            checkpoint,
            reasoning.clone(),
            call.clone(),
            output.clone(),
            current.clone(),
        ];
        let mut expected_reasoning = reasoning;
        expected_reasoning.item.clear_encrypted_content();
        let mut expected_call = call;
        expected_call.item.clear_encrypted_content();
        let mut request = retained.clone();
        project_opaque_items(
            &mut request,
            None,
            "beta",
            "shared-model",
            /*native_openai*/ false,
        );
        assert_eq!(
            request,
            vec![expected_reasoning, expected_call, output, current]
        );
        assert_eq!(retained.len(), 6);
        assert!(has_opaque_payload(&retained[3].item));
    }
}
