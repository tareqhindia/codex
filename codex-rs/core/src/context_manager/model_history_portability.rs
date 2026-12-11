//! Keeps model-specific opaque payloads in durable history and scopes their request projection.

use codex_history::CodexHarnessMetadata;
use codex_history::ModelHistoryOrigin;
use codex_history::ResponseItemEnvelope;
use codex_history::RolloutItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;

pub(crate) fn annotate_opaque_item(
    item: &ResponseItem,
    metadata: &mut Option<CodexHarnessMetadata>,
    model_provider: &str,
    model: &str,
) {
    if has_opaque_payload(item) {
        metadata.get_or_insert_default().opaque_model_origin = Some(ModelHistoryOrigin {
            model_provider: model_provider.to_owned(),
            model: model.to_owned(),
        });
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
    legacy_origin: Option<&ModelHistoryOrigin>,
    model_provider: &str,
    model: &str,
) {
    items.retain_mut(|envelope| {
        if !has_opaque_payload(&envelope.item) {
            return true;
        }
        let origin = envelope
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.opaque_model_origin.as_ref())
            .or(legacy_origin);
        if origin
            .is_some_and(|origin| origin.model_provider == model_provider && origin.model == model)
        {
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

/// Infer an older single-route history only from consistent provenance. Run27
/// recorded version 0.0.0 and could change providers without a settings snapshot.
/// Its unannotated ciphertext therefore has no provable single producer here.
pub(crate) fn legacy_model_history_origin(rollout: &[RolloutItem]) -> Option<ModelHistoryOrigin> {
    let mut has_versioned_session_meta = false;
    let mut provider = None;
    let mut model = None;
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
                record_unambiguous(&mut model, &settings.model)?;
            }
            RolloutItem::TurnContext(context) => record_unambiguous(&mut model, &context.model)?,
            _ => {}
        }
    }
    if !has_versioned_session_meta {
        return None;
    }
    Some(ModelHistoryOrigin {
        model_provider: provider?.to_owned(),
        model: model?.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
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
        project_opaque_items(&mut request, None, "beta", "shared-model");
        assert_eq!(
            request,
            vec![expected_reasoning, expected_call, output, current]
        );
        assert_eq!(retained.len(), 6);
        assert!(has_opaque_payload(&retained[3].item));
    }
}
