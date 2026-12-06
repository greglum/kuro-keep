//! Prompt template placeholder parser, variable schema resolver, and scalar renderer.

use std::collections::{HashMap, HashSet};

use kernel::{ApiError, ApiResult};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

const MAX_VARS_PER_PROMPT: usize = 50;
const MAX_VAR_NAME_LEN: usize = 64;
const MAX_VAR_DESC_CHARS: usize = 240;
const MAX_VAR_DEFAULT_CHARS: usize = 2_000;

use crate::admin_resources::yes;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptVariable {
    pub name: String,
    #[serde(default = "yes")]
    pub required: bool,
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

pub fn is_valid_var_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_VAR_NAME_LEN {
        return false;
    }
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub fn extract_placeholders(template: &str) -> ApiResult<Vec<String>> {
    let mut names = Vec::new();
    let mut seen = HashSet::<&str>::new();
    let mut cursor = 0usize;

    while cursor < template.len() {
        let rest = &template[cursor..];
        let next_open = rest.find("{{");
        let next_close = rest.find("}}");
        match (next_open, next_close) {
            (None, None) => break,
            (None, Some(_)) => {
                return Err(ApiError::validation("Unmatched '}}' in prompt template."));
            }
            (Some(o), Some(c)) if c < o => {
                return Err(ApiError::validation("Unmatched '}}' in prompt template."));
            }
            (Some(o), _) => {
                let after_open = &rest[o + 2..];
                let Some(close_rel) = after_open.find("}}") else {
                    return Err(ApiError::validation("Unclosed '{{' in prompt template."));
                };
                let inner = &after_open[..close_rel];
                if inner.contains("{{") {
                    return Err(ApiError::validation(
                        "Nested '{{' inside template placeholder is invalid.",
                    ));
                }
                let name = inner.trim();
                if !is_valid_var_name(name) {
                    return Err(ApiError::validation(format!(
                        "Invalid placeholder name '{name}'; use [A-Za-z_][A-Za-z0-9_]*."
                    )));
                }
                if seen.insert(name) {
                    names.push(name.to_owned());
                }
                cursor += o + 2 + close_rel + 2;
            }
        }
    }
    Ok(names)
}

pub fn resolve_variables(
    system: &str,
    user: &str,
    supplied: Option<Vec<PromptVariable>>,
) -> ApiResult<Vec<PromptVariable>> {
    let mut placeholders = extract_placeholders(system).map_err(|e| e.field("/system_template"))?;
    for name in extract_placeholders(user).map_err(|e| e.field("/user_template"))? {
        if !placeholders.contains(&name) {
            placeholders.push(name);
        }
    }
    if placeholders.len() > MAX_VARS_PER_PROMPT {
        return Err(ApiError::validation(format!(
            "Prompt templates may use at most {MAX_VARS_PER_PROMPT} variables."
        ))
        .field("/variables"));
    }

    match supplied {
        None => Ok(placeholders
            .into_iter()
            .map(|name| PromptVariable {
                name,
                required: true,
                default: None,
                description: None,
            })
            .collect()),
        Some(mut vars) => {
            if vars.len() > MAX_VARS_PER_PROMPT {
                return Err(ApiError::validation(format!(
                    "At most {MAX_VARS_PER_PROMPT} variables may be declared."
                ))
                .field("/variables"));
            }
            let mut declared = HashSet::new();
            for (i, v) in vars.iter_mut().enumerate() {
                v.name = v.name.trim().to_owned();
                if !is_valid_var_name(&v.name) {
                    return Err(
                        ApiError::validation("Variable name must match [A-Za-z_][A-Za-z0-9_]*.")
                            .field(format!("/variables/{i}/name")),
                    );
                }
                if !declared.insert(v.name.clone()) {
                    return Err(ApiError::validation(format!("Duplicate variable '{}'.", v.name))
                        .field(format!("/variables/{i}/name")));
                }
                if let Some(desc) = &v.description
                    && (desc.chars().count() > MAX_VAR_DESC_CHARS || desc.chars().any(char::is_control))
                {
                    return Err(ApiError::validation(
                        "Variable description is too long or has control chars.",
                    )
                    .field(format!("/variables/{i}/description")));
                }
                if let Some(def) = &v.default
                    && def.chars().count() > MAX_VAR_DEFAULT_CHARS
                {
                    return Err(ApiError::validation(format!(
                        "Variable default must be at most {MAX_VAR_DEFAULT_CHARS} characters."
                    ))
                    .field(format!("/variables/{i}/default")));
                }
            }
            for name in &placeholders {
                if !declared.contains(name) {
                    return Err(ApiError::validation(format!(
                        "Placeholder '{{{{ {name} }}}}' is missing from declared variables."
                    ))
                    .field("/variables"));
                }
            }
            Ok(vars)
        }
    }
}

fn push_bounded(out: &mut String, written_chars: &mut usize, seg: &str, max_chars: usize) -> ApiResult<()> {
    let seg_chars = seg.chars().count();
    if written_chars.saturating_add(seg_chars) > max_chars {
        return Err(ApiError::validation(format!(
            "Rendered prompt exceeds {max_chars} characters."
        )));
    }
    out.push_str(seg);
    *written_chars += seg_chars;
    Ok(())
}

#[cfg(test)]
pub fn render_template(
    template: &str,
    vars: &[PromptVariable],
    values: &Map<String, Value>,
    max_chars: usize,
) -> ApiResult<String> {
    render_template_with_limit(template, vars, values, 0, max_chars).map(|(out, _)| out)
}

pub(super) fn render_template_with_limit(
    template: &str,
    vars: &[PromptVariable],
    values: &Map<String, Value>,
    already_written: usize,
    max_chars: usize,
) -> ApiResult<(String, usize)> {
    if !template.contains("{{") {
        if template.contains("}}") {
            return Err(ApiError::validation("Unmatched '}}' in prompt template."));
        }
        let chars = template.chars().count();
        if already_written.saturating_add(chars) > max_chars {
            return Err(ApiError::validation(format!(
                "Rendered prompt exceeds {max_chars} characters."
            )));
        }
        return Ok((template.to_owned(), already_written + chars));
    }

    let var_map: HashMap<&str, &PromptVariable> = vars.iter().map(|v| (v.name.as_str(), v)).collect();
    let available_bytes = max_chars.saturating_sub(already_written).saturating_mul(4);
    let mut out = String::with_capacity(template.len().min(available_bytes));
    let mut written_chars = already_written;
    let mut cursor = 0usize;

    while cursor < template.len() {
        let rest = &template[cursor..];
        let Some(open) = rest.find("{{") else {
            if rest.contains("}}") {
                return Err(ApiError::validation("Unmatched '}}' in prompt template."));
            }
            push_bounded(&mut out, &mut written_chars, rest, max_chars)?;
            break;
        };
        if rest[..open].contains("}}") {
            return Err(ApiError::validation("Unmatched '}}' in prompt template."));
        }
        push_bounded(&mut out, &mut written_chars, &rest[..open], max_chars)?;
        let after = &rest[open + 2..];
        let Some(close) = after.find("}}") else {
            return Err(ApiError::validation("Unclosed '{{' in prompt template."));
        };
        let name = after[..close].trim();
        if !is_valid_var_name(name) {
            return Err(ApiError::validation(format!("Invalid placeholder '{name}'.")));
        }

        let owned: String;
        let val_str: &str = match values.get(name) {
            Some(Value::String(s)) => s.as_str(),
            Some(Value::Bool(b)) => {
                owned = b.to_string();
                &owned
            }
            Some(Value::Number(n)) => {
                owned = n.to_string();
                &owned
            }
            Some(Value::Array(_)) | Some(Value::Object(_)) => {
                return Err(ApiError::validation(format!(
                    "Prompt variable '{name}' must be a string, number, or boolean."
                ))
                .field(format!("/variables/{name}")));
            }
            None | Some(Value::Null) => match var_map.get(name) {
                Some(def) if def.default.is_some() => def.default.as_deref().unwrap_or_default(),
                Some(def) if def.required => {
                    return Err(
                        ApiError::validation(format!("Missing required prompt variable '{name}'."))
                            .field(format!("/variables/{name}")),
                    );
                }
                Some(_) => "",
                None => {
                    return Err(
                        ApiError::validation(format!("Missing value for prompt variable '{name}'."))
                            .field(format!("/variables/{name}")),
                    );
                }
            },
        };

        push_bounded(&mut out, &mut written_chars, val_str, max_chars)?;
        cursor += open + 2 + close + 2;
    }

    Ok((out, written_chars))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn extracts_unique_placeholders_in_order() {
        let names = extract_placeholders("{{ topic }} {{name}} {{topic}} {{ count }} {{ name }}")
            .expect("valid placeholders");
        assert_eq!(names, ["topic", "name", "count"]);
    }

    #[test]
    fn plain_templates_validate_braces_and_count_characters() {
        let values = Map::new();
        assert_eq!(
            render_template("café", &[], &values, 4).expect("four characters"),
            "café"
        );
        for (template, expected) in [
            ("café }}", "Unmatched '}}' in prompt template."),
            ("café", "Rendered prompt exceeds 3 characters."),
        ] {
            let err = render_template(template, &[], &values, 3).expect_err("invalid plain template");
            assert_eq!(err.message.as_deref(), Some(expected));
        }
    }

    #[test]
    fn rendering_counts_both_templates_against_one_limit() {
        let mut values = Map::new();
        values.insert("name".into(), json!("é"));
        let (_, system_chars) =
            render_template_with_limit("Hi", &[], &values, 0, 4).expect("system template");
        for template in ["{{name}}!", "é!"] {
            assert_eq!(
                render_template_with_limit(template, &[], &values, system_chars, 4)
                    .expect("both templates fit"),
                ("é!".to_owned(), 4)
            );
            let err = render_template_with_limit(template, &[], &values, system_chars, 3)
                .expect_err("combined limit");
            assert_eq!(
                err.message.as_deref(),
                Some("Rendered prompt exceeds 3 characters.")
            );
        }
    }

    #[test]
    fn extracts_and_renders_with_defaults_and_scalars() {
        let sys = "Help {{ user_name }} with {{ topic }}.";
        let usr = "Count {{count}} active={{ active }} {{ topic }}";
        let vars = resolve_variables(
            sys,
            usr,
            Some(vec![
                PromptVariable {
                    name: "user_name".into(),
                    required: true,
                    default: None,
                    description: None,
                },
                PromptVariable {
                    name: "topic".into(),
                    required: false,
                    default: Some("billing".into()),
                    description: None,
                },
                PromptVariable {
                    name: "count".into(),
                    required: true,
                    default: None,
                    description: None,
                },
                PromptVariable {
                    name: "active".into(),
                    required: true,
                    default: None,
                    description: None,
                },
            ]),
        )
        .expect("resolve vars");
        let mut vals = Map::new();
        vals.insert("user_name".into(), json!("Ada"));
        vals.insert("count".into(), json!(3));
        vals.insert("active".into(), json!(true));
        let rendered = render_template(usr, &vars, &vals, 1000).expect("render");
        assert_eq!(rendered, "Count 3 active=true billing");
    }

    #[test]
    fn rejects_malformed_braces_missing_required_and_objects() {
        assert!(extract_placeholders("Hello {{ unclosed").is_err());
        assert!(extract_placeholders("Hello unmatched }}").is_err());
        let vars = resolve_variables("", "Hi {{ name }}", None).expect("auto vars");
        let missing = render_template("Hi {{ name }}", &vars, &Map::new(), 1000).expect_err("missing");
        assert_eq!(missing.field.as_deref(), Some("/variables/name"));
        let mut bad = Map::new();
        bad.insert("name".into(), json!({ "nested": 1 }));
        let obj_err = render_template("Hi {{ name }}", &vars, &bad, 1000).expect_err("object");
        assert_eq!(obj_err.field.as_deref(), Some("/variables/name"));
        let mut big = Map::new();
        big.insert("name".into(), json!("abcdefgh"));
        assert!(render_template("Hi {{ name }}", &vars, &big, 5).is_err());

        // Repeated substitutions and long literals fail before over-allocating.
        let repeated = "{{ name }}".repeat(500);
        let mut chunk = Map::new();
        chunk.insert("name".into(), json!("x".repeat(500)));
        assert!(render_template(&repeated, &vars, &chunk, 64).is_err());
        assert!(render_template(&"a".repeat(128), &[], &Map::new(), 64).is_err());
    }
}
