//! Storage redaction and app-access / opt-in consent guards shared across thread CRUD and turns.

use kernel::{ApiError, ApiResult, Code};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::{
    guardrails::engine::{
        EvalStage, GuardrailAction, GuardrailRule, GuardrailStage, MAX_EVAL_BYTES, PiiKind, PolicySpec,
        evaluate_text_bounded,
    },
    state::State,
};

pub(crate) fn threads_disabled_error() -> ApiError {
    ApiError::with_message(
        Code::Forbidden,
        "conversation thread storage is disabled for this app",
    )
    .fix("Ask an operator to enable conversation threads on this app.")
}

const MAX_STORAGE_JSON_DEPTH: usize = 64;

fn storage_pii_policy() -> &'static [PolicySpec; 1] {
    static POLICY: std::sync::OnceLock<[PolicySpec; 1]> = std::sync::OnceLock::new();
    POLICY.get_or_init(|| {
        [PolicySpec::new(
            "storage-pii".to_owned(),
            "Storage PII Redaction".to_owned(),
            GuardrailStage::Both,
            GuardrailAction::Redact,
            true,
            vec![GuardrailRule::Pii {
                kinds: PiiKind::ALL.to_vec(),
            }],
            None,
        )]
    })
}

fn redact_bounded(text: &str, remaining: &mut usize) -> Result<String, ApiError> {
    if text.is_empty() {
        return Ok(String::new());
    }
    let out = evaluate_text_bounded(storage_pii_policy(), EvalStage::Input, text, *remaining);
    if out.blocked {
        return Err(
            ApiError::validation("content exceeds maximum storage evaluation size")
                .fix("Shorten the message or start a new thread."),
        );
    }
    *remaining = remaining.saturating_sub(text.len().max(out.text.len()));
    Ok(out.text)
}

/// Mandatory storage redaction pass applied to every persisted thread title, system prompt,
/// user message, and assistant reply, independent of optional provider guardrail policies.
pub(crate) fn redact_for_storage(text: &str) -> Result<String, ApiError> {
    let mut rem = MAX_EVAL_BYTES;
    redact_bounded(text, &mut rem)
}

fn redact_value_inner(
    value: &serde_json::Value,
    parse_nested_json: bool,
    depth: usize,
    remaining: &mut usize,
) -> Result<serde_json::Value, ApiError> {
    if depth > MAX_STORAGE_JSON_DEPTH {
        return Err(ApiError::validation("Stored JSON exceeds maximum depth."));
    }
    match value {
        serde_json::Value::Null | serde_json::Value::Bool(_) => Ok(value.clone()),
        serde_json::Value::Number(n) => {
            let raw = n.to_string();
            let clean = redact_bounded(&raw, remaining)?;
            if clean != raw {
                return Err(ApiError::validation(
                    "Stored numeric value matched mandatory PII/secret redaction.",
                )
                .field("guardrail"));
            }
            Ok(value.clone())
        }
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if parse_nested_json
                && ((trimmed.starts_with('{') && trimmed.ends_with('}'))
                    || (trimmed.starts_with('[') && trimmed.ends_with(']')))
            {
                if crate::model::tools::has_reserved_serde_json_key(trimmed) {
                    return Err(
                        ApiError::validation("Stored JSON string contains a reserved key.")
                            .field("guardrail"),
                    );
                }
                if let Ok(inner) = serde_json::from_str::<serde_json::Value>(trimmed) {
                    let sanitized = redact_value_inner(&inner, true, depth + 1, remaining)?;
                    let encoded = serde_json::to_string(&sanitized).map_err(ApiError::internal)?;
                    return redact_bounded(&encoded, remaining).map(serde_json::Value::String);
                }
            }
            redact_bounded(s, remaining).map(serde_json::Value::String)
        }
        serde_json::Value::Array(items) => items
            .iter()
            .map(|v| redact_value_inner(v, parse_nested_json, depth + 1, remaining))
            .collect::<Result<Vec<_>, _>>()
            .map(serde_json::Value::Array),
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let clean_key = redact_bounded(k, remaining)?;
                if clean_key != *k {
                    return Err(ApiError::validation(
                        "Stored JSON key matched mandatory PII/secret redaction.",
                    )
                    .field("guardrail"));
                }
                out.insert(
                    clean_key,
                    redact_value_inner(v, parse_nested_json, depth + 1, remaining)?,
                );
            }
            Ok(serde_json::Value::Object(out))
        }
    }
}

/// Sanitize a JSON value before storage: redacts strings and fails closed if any JSON object
/// key or numeric scalar matches mandatory PII/secret patterns.
pub(crate) fn redact_json_for_storage(value: &serde_json::Value) -> Result<serde_json::Value, ApiError> {
    let mut rem = MAX_EVAL_BYTES;
    redact_value_inner(value, false, 0, &mut rem)
}

/// Sanitize a JSON value before storage while also decoding and re-serializing JSON-encoded
/// string leaves (e.g. tool call arguments and structured JSON outputs).
pub(crate) fn redact_json_with_nested_for_storage(
    value: &serde_json::Value,
) -> Result<serde_json::Value, ApiError> {
    let mut rem = MAX_EVAL_BYTES;
    redact_value_inner(value, true, 0, &mut rem)
}

/// Lock a qualifying direct or group app-access grant `FOR SHARE` inside the caller's transaction
/// so concurrent grant revocation cannot commit ahead of a persisted thread write.
/// Callers must acquire `apps FOR SHARE` first to maintain a consistent lock order.
pub(crate) async fn lock_app_access_in(
    tx: &mut Transaction<'_, Postgres>,
    principal_id: Uuid,
    app_id: &str,
) -> Result<bool, sqlx::Error> {
    let direct: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM user_app_access
          WHERE principal_id = $1 AND app_id = $2
          FOR SHARE",
    )
    .bind(principal_id)
    .bind(app_id)
    .fetch_optional(&mut **tx)
    .await?;
    if direct.is_some() {
        return Ok(true);
    }
    let via_group: Option<String> = sqlx::query_scalar(
        "SELECT ga.group_id
           FROM group_app_access ga
           JOIN group_members gm ON gm.group_id = ga.group_id
          WHERE ga.app_id = $1 AND gm.principal_id = $2
          ORDER BY ga.group_id ASC
          LIMIT 1
            FOR SHARE OF ga, gm",
    )
    .bind(app_id)
    .bind(principal_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(via_group.is_some())
}

/// Lock the app row `FOR SHARE`, lock a qualifying app-access grant `FOR SHARE`, verify the app
/// is enabled and `store_threads` is true, and return the app's current `threads_generation`.
pub(crate) async fn require_threads_enabled_in(
    tx: &mut Transaction<'_, Postgres>,
    app_id: &str,
    principal_id: Uuid,
) -> ApiResult<i64> {
    let row: Option<(bool, bool, i64)> =
        sqlx::query_as("SELECT enabled, store_threads, threads_generation FROM apps WHERE id = $1 FOR SHARE")
            .bind(app_id)
            .fetch_optional(&mut **tx)
            .await?;
    let Some((enabled, store_threads, generation)) = row else {
        return Err(ApiError::new(Code::Forbidden));
    };
    if !enabled {
        return Err(ApiError::new(Code::Forbidden));
    }
    if !lock_app_access_in(tx, principal_id, app_id).await? {
        return Err(ApiError::new(Code::Forbidden));
    }
    if !store_threads {
        return Err(threads_disabled_error());
    }
    Ok(generation)
}

/// Read-only check that the app is enabled, the principal has app access, and `store_threads`
/// is enabled.
pub(crate) async fn require_threads_enabled(
    state: &State,
    app_id: &str,
    principal_id: Uuid,
) -> ApiResult<()> {
    let mut conn = state.kernel.db.acquire().await?;
    if !kernel::authz::has_app_access(&mut conn, principal_id, app_id).await? {
        return Err(ApiError::new(Code::Forbidden));
    }
    let store_threads: Option<bool> =
        sqlx::query_scalar("SELECT store_threads FROM apps WHERE id = $1 AND enabled")
            .bind(app_id)
            .fetch_optional(&mut *conn)
            .await?;
    match store_threads {
        Some(true) => Ok(()),
        Some(false) => Err(threads_disabled_error()),
        None => Err(ApiError::new(Code::Forbidden)),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::model::tools::{generated_id, is_valid_tool_call_id};

    #[test]
    fn redact_json_for_storage_masks_nested_pii_and_preserves_non_strings() {
        let raw = json!({
            "count": 2,
            "ok": true,
            "items": [
                { "text": "Reach alice@example.com or 555-123-4567" }
            ]
        });
        let clean = redact_json_for_storage(&raw).expect("redacted");
        assert_eq!(clean["count"], 2);
        assert_eq!(clean["ok"], true);
        let text = clean["items"][0]["text"].as_str().expect("string");
        assert!(!text.contains("alice@example.com"));
        assert!(!text.contains("555-123-4567"));

        assert!(redact_json_for_storage(&json!({ "alice@example.com": "ok" })).is_err());
        assert!(redact_json_for_storage(&json!({ "card": 4532015112830366i64 })).is_err());

        let nested = json!({
            "arguments": "{\"email\":\"alice\\u0040example.com\"}"
        });
        let safe_nested = redact_json_with_nested_for_storage(&nested).expect("nested sanitized");
        let args = safe_nested["arguments"].as_str().expect("string");
        assert!(!args.contains("alice") && args.contains("[REDACTED:EMAIL]"));

        assert!(
            redact_json_with_nested_for_storage(&json!({
                "arguments": "{\"$serde_json::private::RawValue\":\"{}\"}"
            }))
            .is_err()
        );
        assert!(
            redact_json_with_nested_for_storage(&json!({
                "arguments": "{\"card\":4532015112830366}"
            }))
            .is_err()
        );
    }

    #[test]
    fn generated_ids_never_match_storage_redaction() {
        let scan = |id: &str| redact_json_with_nested_for_storage(&json!([{ "id": id }])).expect("scanned");
        let old = "fc_01a233704caa7174a71959530265017d";
        // An id in the old format, or any other card-like id, is still scanned.
        assert_ne!(scan(old), json!([{ "id": old }]));

        for hex in [&old[3..], "4532015112830366abcdef7890abcdef"] {
            let uuid = Uuid::parse_str(hex).expect("uuid");
            for prefix in ["fc", "msg", "call"] {
                // `_0` is the call index the Gemini adapter appends.
                let id = generated_id(prefix, uuid) + "_0";
                assert_eq!(scan(&id), json!([{ "id": id }]));
                assert!(is_valid_tool_call_id(&id));
            }
        }
    }
}
