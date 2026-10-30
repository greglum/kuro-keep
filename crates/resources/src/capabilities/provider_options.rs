//! Namespaced provider options on `model.generate`: `provider_options: {<protocol>: {...}}`.
//! Each option is verified against the vendor's current docs (ADAPTERS.md, "Provider options"),
//! is available only on the presets listed in `SPECS`, and runs only when the resource enables it
//! by name in `generate.provider_options` (its capability flag), since support is per model.
//! The names are the provider's own, and adapters send them unchanged.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    body::Keys,
    connection::{Preset, Protocol},
};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProviderOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_compatible: Option<OpenAiOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic: Option<AnthropicOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gemini: Option<GeminiOptions>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenAiOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AnthropicOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Thinking>,
}

/// Anthropic `thinking`. Which form a model takes is the model's: Claude 4.7 and later refuse
/// `enabled`, Claude 4.5 models refuse `adaptive` (a provider 400 stays ambiguous, as always).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Thinking {
    Enabled { budget_tokens: u32 },
    // Empty struct variants, not unit ones: serde ignores extra keys on a tagged unit variant,
    // and `{type: disabled, budget_tokens}` must be refused, not dropped.
    Adaptive {},
    Disabled {},
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GeminiOptions {
    #[serde(rename = "thinkingConfig", default, skip_serializing_if = "Option::is_none")]
    pub thinking_config: Option<ThinkingConfig>,
}

/// Gemini `generationConfig.thinkingConfig`. `includeThoughts` is not offered: thought parts are
/// never streamed, so it would spend the stream cap on bytes no caller receives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ThinkingConfig {
    #[serde(rename = "thinkingBudget", default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget: Option<i32>,
    #[serde(rename = "thinkingLevel", default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ThinkingLevel>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ThinkingLevel {
    Minimal,
    Low,
    Medium,
    High,
}

/// Anthropic's documented minimum `budget_tokens`.
pub const MIN_THINKING_BUDGET: u32 = 1024;
/// The largest Gemini `thinkingBudget` documented for any model (2.5 Pro).
pub const MAX_GEMINI_BUDGET: i32 = 32_768;

/// One option: its namespace (the protocol), its name (the capability flag) and where it exists.
pub struct Spec {
    pub namespace: &'static str,
    pub name: &'static str,
    pub protocol: Protocol,
    /// `None`: every preset of the protocol (and a connection without one).
    pub presets: Option<&'static [Preset]>,
    pub schema: fn() -> Value,
}

pub const SPECS: &[Spec] = &[
    Spec {
        namespace: "openai_compatible",
        name: "reasoning_effort",
        protocol: Protocol::OpenaiCompatible,
        presets: Some(&[Preset::Openai, Preset::AzureOpenai]),
        schema: || json!({ "type": "string", "enum": ["none", "minimal", "low", "medium", "high", "xhigh"] }),
    },
    Spec {
        namespace: "anthropic",
        name: "thinking",
        protocol: Protocol::Anthropic,
        presets: None,
        schema: || {
            json!({ "oneOf": [
                { "type": "object", "properties": { "type": { "const": "enabled" },
                  "budget_tokens": { "type": "integer", "minimum": MIN_THINKING_BUDGET } },
                  "required": ["type", "budget_tokens"], "additionalProperties": false },
                { "type": "object", "properties": { "type": { "const": "adaptive" } },
                  "required": ["type"], "additionalProperties": false },
                { "type": "object", "properties": { "type": { "const": "disabled" } },
                  "required": ["type"], "additionalProperties": false },
            ] })
        },
    },
    Spec {
        namespace: "gemini",
        name: "thinkingConfig",
        protocol: Protocol::Gemini,
        presets: None,
        schema: || {
            json!({ "type": "object", "maxProperties": 1, "additionalProperties": false, "properties": {
                "thinkingBudget": { "type": "integer", "minimum": -1, "maximum": MAX_GEMINI_BUDGET },
                "thinkingLevel": { "type": "string", "enum": ["MINIMAL", "LOW", "MEDIUM", "HIGH"] },
            } })
        },
    },
];

/// The key tree of `provider_options` for the body check (`body::Keys`).
pub const KEYS: Keys = Keys::Obj(&[
    ("openai_compatible", Keys::Obj(&[("reasoning_effort", Keys::Any)])),
    (
        "anthropic",
        Keys::Obj(&[(
            "thinking",
            Keys::Obj(&[("type", Keys::Any), ("budget_tokens", Keys::Any)]),
        )]),
    ),
    (
        "gemini",
        Keys::Obj(&[(
            "thinkingConfig",
            Keys::Obj(&[("thinkingBudget", Keys::Any), ("thinkingLevel", Keys::Any)]),
        )]),
    ),
]);

impl Spec {
    pub fn available(&self, protocol: Protocol, preset: Option<Preset>) -> bool {
        self.protocol == protocol
            && self
                .presets
                .is_none_or(|ps| preset.is_some_and(|p| ps.contains(&p)))
    }
}

/// The options a connection could enable.
pub fn available(protocol: Protocol, preset: Option<Preset>) -> impl Iterator<Item = &'static Spec> {
    SPECS.iter().filter(move |s| s.available(protocol, preset))
}

impl ProviderOptions {
    /// The options set, as (namespace, name) pairs, in a fixed order.
    pub fn set(&self) -> Vec<(&'static str, &'static str)> {
        let mut out = Vec::new();
        if self
            .openai_compatible
            .as_ref()
            .is_some_and(|o| o.reasoning_effort.is_some())
        {
            out.push(("openai_compatible", "reasoning_effort"));
        }
        if self.anthropic.as_ref().is_some_and(|o| o.thinking.is_some()) {
            out.push(("anthropic", "thinking"));
        }
        if self.gemini.as_ref().is_some_and(|o| o.thinking_config.is_some()) {
            out.push(("gemini", "thinkingConfig"));
        }
        out
    }

    /// Namespaces present, even when empty (`{"anthropic": {}}`).
    pub fn namespaces(&self) -> Vec<&'static str> {
        [
            self.openai_compatible.as_ref().map(|_| "openai_compatible"),
            self.anthropic.as_ref().map(|_| "anthropic"),
            self.gemini.as_ref().map(|_| "gemini"),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}
