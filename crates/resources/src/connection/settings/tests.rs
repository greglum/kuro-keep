use super::*;

fn openai(preset: Option<Preset>, auth: Auth) -> Settings {
    Settings {
        protocol: Protocol::OpenaiCompatible,
        preset,
        base_url: None,
        region: None,
        api_version: None,
        auth,
        allow_private_network: false,
    }
}

fn secret() -> Option<SecretRef> {
    SecretRef::try_from("env:TEST_KEY".to_owned()).ok()
}

#[test]
fn presets_fill_defaults_and_check_auth() {
    let mut s = openai(
        Some(Preset::Openai),
        Auth {
            kind: AuthKind::Bearer,
            secret: secret(),
            header: None,
        },
    );
    s.normalize().expect("openai preset");
    assert_eq!(s.base_url.as_deref(), Some("https://api.openai.com/v1"));

    let mut s = openai(Some(Preset::Openai), Auth::default());
    assert!(s.normalize().is_err(), "openai needs bearer");

    let mut s = openai(
        Some(Preset::AzureOpenai),
        Auth {
            kind: AuthKind::ApiKeyHeader,
            secret: secret(),
            header: None,
        },
    );
    s.base_url = Some("https://example.openai.azure.com/openai/deployments/d".into());
    assert!(
        s.normalize().is_err(),
        "a deployment URL needs a dated api_version"
    );
    s.api_version = Some("2024-10-21".into());
    s.normalize().expect("azure preset");
    assert_eq!(s.auth.header.as_deref(), Some("api-key"));
    s.api_version = Some("v1".into());
    assert!(s.normalize().is_err(), "v1 is not a dated version");
    s.base_url = Some("https://example.openai.azure.com/openai/v1".into());
    assert!(s.normalize().is_ok(), "the v1 path takes v1");
    for v in ["2024-10-21", "2025-04-01-preview"] {
        s.api_version = Some(v.into());
        assert!(s.normalize().is_err(), "the v1 path refuses {v}");
    }
    s.api_version = None;
    s.normalize().expect("the v1 path without a version");

    // Ollama defaults to a loopback URL, which needs the private-network flag.
    let mut s = openai(Some(Preset::Ollama), Auth::default());
    assert!(s.normalize().is_err());
    s.allow_private_network = true;
    s.normalize().expect("ollama with the flag");
}

#[test]
fn auth_and_protocol_fields_are_checked() {
    let mut s = openai(
        None,
        Auth {
            kind: AuthKind::Bearer,
            secret: None,
            header: None,
        },
    );
    s.base_url = Some("https://llm.example.com/v1".into());
    assert!(s.normalize().is_err(), "bearer without a secret");
    for reserved in [
        "host",
        "proxy-authorization",
        "keep-alive",
        "expect",
        "trailer",
        "http2-settings",
    ] {
        s.auth = Auth {
            kind: AuthKind::ApiKeyHeader,
            secret: secret(),
            header: Some(reserved.into()),
        };
        assert!(s.normalize().is_err(), "reserved header {reserved}");
    }
    s.auth.header = Some("x-api-key".into());
    s.normalize().expect("custom header");
    s.region = Some("us-west-2".into());
    assert!(s.normalize().is_err(), "region on openai_compatible");

    let mut b = openai(None, Auth::default());
    b.protocol = Protocol::Bedrock;
    assert!(b.normalize().is_err(), "bedrock without a region");
    b.region = Some("us-west-2".into());
    b.normalize().expect("bedrock");
    b.allow_private_network = true;
    assert!(b.normalize().is_err(), "bedrock is never private");
    b.allow_private_network = false;
    b.preset = Some(Preset::Vllm);
    assert!(b.normalize().is_err(), "preset on bedrock");
}

#[test]
fn vendor_presets_fill_defaults_and_check_protocol() {
    let key = |kind| Auth {
        kind,
        secret: secret(),
        header: None,
    };
    let mut s = openai(Some(Preset::Anthropic), key(AuthKind::ApiKeyHeader));
    assert!(s.normalize().is_err(), "anthropic preset on openai_compatible");
    s.protocol = Protocol::Anthropic;
    s.normalize().expect("anthropic preset");
    assert_eq!(
        (
            s.base_url.as_deref(),
            s.auth.header.as_deref(),
            s.api_version.as_deref()
        ),
        (
            Some("https://api.anthropic.com"),
            Some("x-api-key"),
            Some("2023-06-01")
        )
    );

    let mut bare = openai(None, key(AuthKind::Bearer));
    bare.protocol = Protocol::Anthropic;
    bare.base_url = Some("https://llm-gateway.example.com".into());
    bare.normalize().expect("anthropic without a preset");
    assert_eq!(bare.api_version.as_deref(), Some("2023-06-01"), "stored on save");

    let mut g = openai(Some(Preset::GeminiApi), key(AuthKind::ApiKeyHeader));
    g.protocol = Protocol::Gemini;
    g.normalize().expect("gemini_api preset");
    assert_eq!(g.auth.header.as_deref(), Some("x-goog-api-key"));
    g.api_version = Some("v1".into());
    assert!(g.normalize().is_err(), "gemini takes no api_version");
    g.api_version = None;
    g.preset = None;
    assert!(g.normalize().is_err(), "gemini needs a preset");

    let mut v = openai(Some(Preset::VertexAi), key(AuthKind::Bearer));
    v.protocol = Protocol::Gemini;
    assert!(v.normalize().is_err(), "vertex has no default base_url");
    v.base_url =
        Some("https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1".into());
    v.normalize().expect("vertex_ai preset");
    v.auth = key(AuthKind::ApiKeyHeader);
    assert!(v.normalize().is_err(), "vertex takes bearer only");

    let mut c = openai(Some(Preset::Cohere), key(AuthKind::Bearer));
    c.protocol = Protocol::Cohere;
    c.normalize().expect("cohere preset");
    assert_eq!(c.base_url.as_deref(), Some("https://api.cohere.com"));
}
