use codex_app_server_protocol::Model;
use codex_app_server_protocol::ModelServiceTier;
use codex_app_server_protocol::ModelUpgradeInfo;
use codex_app_server_protocol::ReasoningEffortOption;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::openai_models::ReasoningEffortPreset;

pub fn supported_models(models: Vec<ModelPreset>, include_hidden: bool) -> Vec<Model> {
    models
        .into_iter()
        .filter(|preset| include_hidden || preset.show_in_picker)
        .map(model_from_preset)
        .collect()
}

pub(crate) fn model_from_preset(preset: ModelPreset) -> Model {
    Model {
        id: preset.id.to_string(),
        model: preset.model.to_string(),
        upgrade: preset.upgrade.as_ref().map(|upgrade| upgrade.id.clone()),
        upgrade_info: preset.upgrade.as_ref().map(|upgrade| ModelUpgradeInfo {
            model: upgrade.id.clone(),
            upgrade_copy: upgrade.upgrade_copy.clone(),
            model_link: upgrade.model_link.clone(),
            migration_markdown: upgrade.migration_markdown.clone(),
            retirement_at: upgrade
                .retirement_at
                .as_ref()
                .map(chrono::DateTime::timestamp),
        }),
        availability_nux: preset.availability_nux.map(Into::into),
        display_name: preset.display_name.to_string(),
        description: preset.description.to_string(),
        model_specialty: preset.model_specialty,
        hidden: !preset.show_in_picker,
        supported_reasoning_efforts: reasoning_efforts_from_preset(
            preset.supported_reasoning_efforts,
        ),
        default_reasoning_effort: preset.default_reasoning_effort,
        input_modalities: preset.input_modalities,
        supports_personality: false,
        multi_agent_version: preset.multi_agent_version.map(Into::into),
        additional_speed_tiers: preset.additional_speed_tiers,
        service_tiers: preset
            .service_tiers
            .into_iter()
            .map(|service_tier| ModelServiceTier {
                id: service_tier.id,
                name: service_tier.name,
                description: service_tier.description,
            })
            .collect(),
        default_service_tier: preset.default_service_tier,
        available_access_programs: preset.available_access_programs.map(Into::into),
        is_default: preset.is_default,
    }
}

/// Convert a provider-owned catalog entry into the selector understood by the
/// Desktop model picker. The qualified selector is removed before it reaches
/// the upstream Responses request.
pub(crate) fn provider_model_from_preset(provider_id: &str, preset: ModelPreset) -> Model {
    let mut model = model_from_preset(preset);
    let native_model = model.model.clone();
    let qualified = provider_model_selector(provider_id, &native_model);
    if let Some(upgrade) = model.upgrade.as_mut() {
        *upgrade = provider_model_selector(provider_id, upgrade);
    }
    if let Some(upgrade_info) = model.upgrade_info.as_mut() {
        upgrade_info.model = provider_model_selector(provider_id, &upgrade_info.model);
    }
    model.id = qualified.clone();
    model.model = qualified;
    model.display_name = format!("{} / {native_model}", model.display_name);
    model.is_default = false;
    model
}

pub(crate) fn provider_model_selector(provider_id: &str, model_id: &str) -> String {
    crate::request_processors::provider_selection::encode(provider_id, model_id)
}

fn reasoning_efforts_from_preset(
    efforts: Vec<ReasoningEffortPreset>,
) -> Vec<ReasoningEffortOption> {
    efforts
        .into_iter()
        .map(|preset| ReasoningEffortOption {
            reasoning_effort: preset.effort,
            description: preset.description,
        })
        .collect()
}
