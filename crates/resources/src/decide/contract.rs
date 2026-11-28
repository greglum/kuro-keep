//! A decision resource's output contract: what the operator stores (`decide` in a model
//! resource's config), the prompt and response schema sent to the model, and the check of its
//! answer.
//!
//! The model always answers one envelope, `{"result": <value>}`, so every protocol gets an
//! object-rooted schema. `<value>` is a label from the closed set, a score in [0, 1], or JSON
//! matching the stored schema. The app receives `<value>` alone.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{provider_schema, schema};
use crate::model::{Message, ResponseSchema, Role};

/// Output tokens a decision may use when the resource sets none; always capped by the
/// deployment's `model_max_output_tokens`.
pub const DEFAULT_MAX_TOKENS: u32 = 512;
/// The largest `max_tokens` a decision resource may set.
pub(super) const MAX_MAX_TOKENS: u32 = 32_768;
pub(super) const MAX_LABELS: usize = 64;
pub(super) const MAX_LABEL_CHARS: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecideModel {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    pub output: Output,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Output {
    Label { labels: Vec<String> },
    // A struct variant, so `deny_unknown_fields` refuses extra keys (a unit variant ignores them).
    Score {},
    Json { schema: Value },
}

impl DecideModel {
    /// Checked when a revision is saved (`config::validate_model`).
    pub fn check(&self) -> Result<(), String> {
        if self.model.is_empty() {
            return Err("decide needs a model".into());
        }
        if self
            .max_tokens
            .is_some_and(|n| !(1..=MAX_MAX_TOKENS).contains(&n))
        {
            return Err(format!("decide.max_tokens must be 1-{MAX_MAX_TOKENS}"));
        }
        match &self.output {
            Output::Label { labels } => {
                let mut seen = std::collections::HashSet::new();
                let ok = (1..=MAX_LABELS).contains(&labels.len())
                    && labels.iter().all(|l| {
                        !l.trim().is_empty() && l.chars().count() <= MAX_LABEL_CHARS && seen.insert(l)
                    });
                if ok {
                    Ok(())
                } else {
                    Err(format!(
                        "decide labels must be 1-{MAX_LABELS} unique, non-empty labels of at most {MAX_LABEL_CHARS} characters"
                    ))
                }
            }
            Output::Score {} => Ok(()),
            Output::Json { schema } => schema::check(schema).map_err(|e| format!("decide.output.{e}")),
        }
    }

    /// Output cap for one call: the resource's value, else the default, never above `limit`.
    pub fn max_tokens(&self, limit: u32) -> u32 {
        self.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS).min(limit)
    }

    /// The schema of `result` alone.
    fn value_schema(&self) -> Value {
        match &self.output {
            Output::Label { labels } => json!({ "type": "string", "enum": labels }),
            Output::Score {} => json!({ "type": "number", "minimum": 0, "maximum": 1 }),
            Output::Json { schema } => schema.clone(),
        }
    }

    /// The envelope the model must answer: `{"result": <value>}` and nothing else.
    pub fn envelope(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "result": self.value_schema() },
            "required": ["result"],
            "additionalProperties": false,
        })
    }

    /// The schema for protocols with native structured output, without `maxLength` (no provider
    /// that receives it lists the keyword; `parse` enforces it). `strict` only when OpenAI's strict
    /// mode accepts it (every object closed and fully required, every array typed); otherwise the
    /// provider treats it as guidance and the middleware's own check still decides.
    pub fn response_schema(&self) -> ResponseSchema {
        let sent = provider_schema::without_max_length(&self.envelope());
        ResponseSchema {
            name: "decision".to_owned(),
            description: None,
            strict: provider_schema::strict_eligible(&sent),
            schema: sent,
        }
    }

    /// What an app sees of the contract (`GET /_mw/api/v1/app`): the kind, and the labels for a
    /// label decision. Never the JSON schema or its descriptions, which are operator text.
    pub fn app_view(&self) -> Value {
        match &self.output {
            Output::Label { labels } => json!({ "kind": "label", "labels": labels }),
            Output::Score {} => json!({ "kind": "score" }),
            Output::Json { .. } => json!({ "kind": "json" }),
        }
    }

    /// The fixed system instruction. It carries the contract only, never app text.
    pub fn system_prompt(&self) -> String {
        let task = match &self.output {
            Output::Label { .. } => "Classify the input: \"result\" is exactly one of the allowed labels.",
            Output::Score {} => "Score the input: \"result\" is a number from 0 to 1.",
            Output::Json { .. } => "Extract or decide from the input: \"result\" is a JSON value.",
        };
        format!(
            "You make one decision about the input. {task} Reply with JSON only: one object of the \
             form {{\"result\": ...}}, with no other keys, no code fences and no other text. \
             \"result\" must match this JSON Schema: {}",
            self.value_schema()
        )
    }
}

/// The one user turn: optional context first, then the input.
pub fn user_message(input: &str, context: Option<&str>) -> Vec<Message> {
    let content = match context {
        Some(c) => format!("Context:\n{c}\n\nInput:\n{input}"),
        None => input.to_owned(),
    };
    vec![Message::text(Role::User, content)]
}

/// The decision in the model's text, or `None` when it is not valid JSON matching the envelope.
/// One surrounding Markdown code fence is tolerated, since prompt-only models often add one.
pub fn parse(d: &DecideModel, text: &str) -> Option<Value> {
    let t = text.trim();
    let t = t
        .strip_prefix("```json")
        .or_else(|| t.strip_prefix("```"))
        .and_then(|rest| rest.trim_end().strip_suffix("```"))
        .unwrap_or(t);
    let v: Value = serde_json::from_str(t.trim()).ok()?;
    if !schema::valid(&d.envelope(), &v) {
        return None;
    }
    v.get("result").cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decide(output: Value) -> DecideModel {
        serde_json::from_value(json!({ "model": "m", "output": output })).expect("decide")
    }

    #[test]
    fn config_checks_labels_and_schemas() {
        assert!(
            decide(json!({ "kind": "label", "labels": ["spam", "ham"] }))
                .check()
                .is_ok()
        );
        assert!(decide(json!({ "kind": "score" })).check().is_ok());
        for bad in [
            json!({ "kind": "label", "labels": [] }),
            json!({ "kind": "label", "labels": ["a", "a"] }),
            json!({ "kind": "label", "labels": ["x".repeat(65)] }),
            json!({ "kind": "label", "labels": (0..65).map(|i| i.to_string()).collect::<Vec<_>>() }),
            json!({ "kind": "json", "schema": { "type": "string", "pattern": "x" } }),
        ] {
            assert!(decide(bad.clone()).check().is_err(), "{bad}");
        }
        let unknown = serde_json::from_value::<DecideModel>(
            json!({ "model": "m", "output": { "kind": "score", "labels": ["a"] } }),
        );
        assert!(unknown.is_err(), "unknown output fields are refused");
        assert_eq!(decide(json!({ "kind": "score" })).max_tokens(100), 100);
    }

    #[test]
    fn parse_validates_the_envelope() {
        let label = decide(json!({ "kind": "label", "labels": ["spam", "ham"] }));
        assert_eq!(parse(&label, r#"{"result":"spam"}"#), Some(json!("spam")));
        assert_eq!(
            parse(&label, "```json\n{\"result\": \"ham\"}\n```"),
            Some(json!("ham"))
        );
        for bad in [
            r#"{"result":"eggs"}"#,
            r#"{"result":"spam","why":"x"}"#,
            "spam",
            r#""spam""#,
        ] {
            assert_eq!(parse(&label, bad), None, "{bad}");
        }
        let score = decide(json!({ "kind": "score" }));
        assert_eq!(parse(&score, r#"{"result":0.25}"#), Some(json!(0.25)));
        assert_eq!(parse(&score, r#"{"result":1.5}"#), None);
        assert!(score.response_schema().strict);
        let open = decide(json!({ "kind": "json", "schema": { "type": "object", "description": "op" } }));
        assert!(
            !open.response_schema().strict,
            "an open object is not strict-eligible"
        );
        assert_eq!(open.app_view(), json!({ "kind": "json" }), "no schema for apps");
        assert_eq!(
            label.app_view(),
            json!({ "kind": "label", "labels": ["spam", "ham"] })
        );
    }
}
