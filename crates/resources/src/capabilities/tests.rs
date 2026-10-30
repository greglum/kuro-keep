use serde_json::json;

use super::*;

fn model(flags: &[&str]) -> ModelConfig {
    serde_json::from_value(json!({
        "connection": "c1",
        "generate": { "model": "m", "provider_options": flags },
        "embed": { "model": "e", "version": "1", "dimensions": 8 },
    }))
    .expect("model config")
}

fn conn(protocol: Protocol, preset: Option<Preset>) -> Shape {
    Shape::Connection { protocol, preset }
}

fn opts(v: serde_json::Value) -> ProviderOptions {
    serde_json::from_value(v).expect("options")
}

#[test]
fn provider_options_exist_only_on_their_presets() {
    use Preset::*;
    let table: &[(Protocol, Option<Preset>, &[&str])] = &[
        (Protocol::OpenaiCompatible, Some(Openai), &["reasoning_effort"]),
        (
            Protocol::OpenaiCompatible,
            Some(AzureOpenai),
            &["reasoning_effort"],
        ),
        (Protocol::OpenaiCompatible, Some(Ollama), &[]),
        (Protocol::OpenaiCompatible, Some(Vllm), &[]),
        (Protocol::OpenaiCompatible, Some(HfTgi), &[]),
        (Protocol::OpenaiCompatible, None, &[]),
        (Protocol::Anthropic, Some(Anthropic), &["thinking"]),
        (Protocol::Gemini, Some(GeminiApi), &["thinkingConfig"]),
        (Protocol::Gemini, Some(VertexAi), &["thinkingConfig"]),
        (Protocol::Cohere, Some(Cohere), &[]),
        (Protocol::Bedrock, None, &[]),
    ];
    for (protocol, preset, want) in table {
        let got: Vec<&str> = provider_options::available(*protocol, *preset)
            .map(|s| s.name)
            .collect();
        assert_eq!(&got, want, "{protocol:?} {preset:?}");
    }
    let openai = conn(Protocol::OpenaiCompatible, Some(Openai));
    assert!(check_flags(&model(&["reasoning_effort"]), openai).is_ok());
    assert!(
        check_flags(&model(&["thinking"]), openai).is_err(),
        "another protocol's option"
    );
    assert!(
        check_flags(
            &model(&["reasoning_effort"]),
            conn(Protocol::OpenaiCompatible, Some(Ollama))
        )
        .is_err()
    );
    assert!(check_flags(&model(&["reasoning_effort", "reasoning_effort"]), openai).is_err());
    assert!(check_flags(&model(&["reasoning_effort"]), Shape::Bedrock).is_err());
}

#[test]
fn unsupported_options_are_refused_by_path() {
    let openai = conn(Protocol::OpenaiCompatible, Some(Preset::Openai));
    let anthropic = conn(Protocol::Anthropic, Some(Preset::Anthropic));
    let effort = opts(json!({ "openai_compatible": { "reasoning_effort": "low" } }));
    let refused = |m: &ModelConfig, s: Shape, o: &ProviderOptions| {
        let e = check_generate(m, s, Some(o), 4096).expect_err("refused");
        (e.code.as_str(), e.field.unwrap_or_default(), e.fix.is_some())
    };
    assert!(check_generate(&model(&["reasoning_effort"]), openai, Some(&effort), 4096).is_ok());
    assert!(check_generate(&model(&[]), openai, None, 4096).is_ok());
    // Not enabled on this resource (the flag is per model).
    assert_eq!(
        refused(&model(&[]), openai, &effort),
        (
            "unsupported_option",
            "/provider_options/openai_compatible/reasoning_effort".into(),
            true
        )
    );
    // Another protocol's namespace.
    assert_eq!(
        refused(&model(&["thinking"]), anthropic, &effort),
        (
            "unsupported_option",
            "/provider_options/openai_compatible".into(),
            true
        )
    );
    // A resource without provider options at all.
    let cohere = conn(Protocol::Cohere, Some(Preset::Cohere));
    assert_eq!(
        refused(&model(&[]), cohere, &effort).1,
        "/provider_options/openai_compatible"
    );
    // Ranges.
    let thinking =
        |b: u32| opts(json!({ "anthropic": { "thinking": { "type": "enabled", "budget_tokens": b } } }));
    let m = model(&["thinking"]);
    assert!(check_generate(&m, anthropic, Some(&thinking(2048)), 4096).is_ok());
    for bad in [512, 4096] {
        let (code, field, _) = refused(&m, anthropic, &thinking(bad));
        assert_eq!(
            (code, field.as_str()),
            (
                "validation_failed",
                "/provider_options/anthropic/thinking/budget_tokens"
            )
        );
    }
    let gemini = conn(Protocol::Gemini, Some(Preset::GeminiApi));
    let g = model(&["thinkingConfig"]);
    let both =
        opts(json!({ "gemini": { "thinkingConfig": { "thinkingBudget": 0, "thinkingLevel": "LOW" } } }));
    assert_eq!(
        refused(&g, gemini, &both).1,
        "/provider_options/gemini/thinkingConfig"
    );
    let big = opts(json!({ "gemini": { "thinkingConfig": { "thinkingBudget": 40000 } } }));
    assert_eq!(
        refused(&g, gemini, &big).1,
        "/provider_options/gemini/thinkingConfig/thinkingBudget"
    );
    let level = opts(json!({ "gemini": { "thinkingConfig": { "thinkingLevel": "HIGH" } } }));
    assert!(check_generate(&g, gemini, Some(&level), 4096).is_ok());
    // Vertex AI: a budget that could pass the output cap is refused (dynamic, or >= max_tokens).
    let vertex = conn(Protocol::Gemini, Some(Preset::VertexAi));
    let budget = |b: i32| opts(json!({ "gemini": { "thinkingConfig": { "thinkingBudget": b } } }));
    for (b, ok) in [(-1, false), (4096, false), (4095, true), (0, true)] {
        assert_eq!(
            check_generate(&g, vertex, Some(&budget(b)), 4096).is_ok(),
            ok,
            "vertex {b}"
        );
        assert!(
            check_generate(&g, gemini, Some(&budget(b)), 4096).is_ok(),
            "gemini api {b}"
        );
    }
}

#[test]
fn embed_dimensions_must_match_and_the_matrix_lists_what_is_enabled() {
    let m = model(&["reasoning_effort"]);
    assert!(check_embed(&m, None).is_ok() && check_embed(&m, Some(8)).is_ok());
    let e = check_embed(&m, Some(16)).expect_err("refused");
    assert_eq!(
        (e.code.as_str(), e.field.as_deref()),
        ("unsupported_option", Some("/dimensions"))
    );
    let limits = Limits::default();
    let openai = conn(Protocol::OpenaiCompatible, Some(Preset::Openai));
    let all = matrix(&m, openai, &limits, &Operation::ALL);
    assert_eq!(
        all["model.generate"]["options"]["provider_options"]["openai_compatible"]["reasoning_effort"]["type"],
        "string"
    );
    assert_eq!(all["model.embed"]["dimensions"], 8);
    assert_eq!(all["model.embed"]["options"]["purpose"]["applied"], false);
    assert!(all.get("model.decide").is_none());
    let embed_only = matrix(&m, openai, &limits, &[Operation::ModelEmbed]);
    assert!(
        embed_only.get("model.generate").is_none(),
        "apps see only granted operations"
    );
    let none = matrix(&model(&[]), openai, &limits, &Operation::ALL);
    assert_eq!(none["model.generate"]["options"]["provider_options"], json!({}));
}

#[test]
fn thinking_forms_refuse_fields_they_do_not_take() {
    use provider_options::Thinking;
    for bad in [
        json!({ "type": "disabled", "budget_tokens": 2048 }),
        json!({ "type": "adaptive", "budget_tokens": 2048 }),
        json!({ "type": "enabled" }),
        json!({ "type": "other" }),
    ] {
        assert!(serde_json::from_value::<Thinking>(bad.clone()).is_err(), "{bad}");
    }
    let ok: Thinking =
        serde_json::from_value(json!({ "type": "enabled", "budget_tokens": 2048 })).expect("enabled");
    assert_eq!(ok, Thinking::Enabled { budget_tokens: 2048 });
    let level: provider_options::ThinkingConfig =
        serde_json::from_value(json!({ "thinkingLevel": "HIGH" })).expect("level");
    assert_eq!(
        serde_json::to_value(level).expect("json"),
        json!({ "thinkingLevel": "HIGH" })
    );
}
