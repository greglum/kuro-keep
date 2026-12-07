use super::*;
use crate::connection::{Auth, Settings};

fn secret() -> Option<kernel::secret::SecretRef> {
    kernel::secret::SecretRef::try_from("env:TEST_KEY".to_owned()).ok()
}

#[test]
fn presets_narrow_capabilities() {
    let open = Protocol::OpenaiCompatible;
    assert!(supports(open, None, "model.generate") && supports(open, None, "model.embed"));
    assert!(!supports(open, Some(Preset::HfTei), "model.generate"));
    assert!(!supports(open, Some(Preset::HfTgi), "model.embed"));
    assert!(!supports(open, None, "sql.query"));
    assert!(!supports(open, None, "search.query"));
    assert!(supports(Protocol::Qdrant, Some(Preset::Qdrant), "search.query"));
    assert!(!supports(Protocol::Chroma, None, "model.embed"));
    assert!(!supports(Protocol::Anthropic, None, "model.embed"));
    assert!(!supports(
        Protocol::Anthropic,
        Some(Preset::Anthropic),
        "model.embed"
    ));
    assert!(supports(
        Protocol::Anthropic,
        Some(Preset::Anthropic),
        "model.generate"
    ));
    for (protocol, p) in [
        (Protocol::Gemini, Preset::GeminiApi),
        (Protocol::Gemini, Preset::VertexAi),
        (Protocol::Cohere, Preset::Cohere),
    ] {
        assert!(supports(protocol, Some(p), "model.generate") && supports(protocol, Some(p), "model.embed"));
    }
}

/// The console reads its preset defaults from this file; they must be the server's.
#[test]
fn console_presets_match_server_rules() {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum RegionEndpoint {
        RegionOnly,
        OptionalOverride,
    }
    #[derive(serde::Deserialize)]
    struct Shared {
        preset: Preset,
        protocol: Protocol,
        default_base_url: Option<String>,
        default_api_version: Option<String>,
        region_endpoint: Option<RegionEndpoint>,
        auth: Vec<AuthKind>,
        default_header: Option<String>,
        generate: bool,
        embed: bool,
    }
    let json = include_str!("../../../../../console/src/management/connectionPresets.json");
    let shared: Vec<Shared> = serde_json::from_str(json).expect("console presets parse");
    // Exhaustive, so a new preset does not compile until it is counted here and in the file.
    let _ = |p: Preset| match p {
        Preset::Openai | Preset::AzureOpenai | Preset::Ollama | Preset::Vllm | Preset::HfTgi => (),
        Preset::HfTei | Preset::Anthropic | Preset::GeminiApi | Preset::VertexAi => (),
        Preset::Cohere | Preset::Qdrant | Preset::Opensearch | Preset::Elasticsearch => (),
        Preset::Chroma | Preset::Weaviate | Preset::Milvus | Preset::Pinecone | Preset::Redis => (),
        Preset::AzureAiSearch | Preset::BedrockKb | Preset::VertexAiSearch => (),
    };
    assert_eq!(shared.len(), 21, "one entry per preset");
    for (i, s) in shared.iter().enumerate() {
        let p = s.preset;
        assert!(shared[..i].iter().all(|t| t.preset != p), "{p:?} listed twice");
        let r = rules(p);
        let version = match r.protocol {
            Protocol::Anthropic => Some(crate::model::anthropic::DEFAULT_VERSION),
            Protocol::AzureAiSearch => Some(crate::search::managed::azure::API_VERSION),
            _ => None,
        };
        let expected_region = match r.protocol {
            Protocol::Bedrock => Some(RegionEndpoint::RegionOnly),
            Protocol::BedrockKb => Some(RegionEndpoint::OptionalOverride),
            _ => None,
        };
        assert_eq!(s.protocol, r.protocol, "{p:?} protocol");
        assert_eq!(s.region_endpoint, expected_region, "{p:?} region_endpoint");
        assert_eq!(
            s.default_base_url.as_deref(),
            r.default_base_url,
            "{p:?} base URL"
        );
        assert_eq!(s.default_api_version.as_deref(), version, "{p:?} API version");
        assert_eq!(s.default_header.as_deref(), r.default_header, "{p:?} header");
        let same_auth = s.auth.len() == r.auth.len() && s.auth.iter().all(|k| r.auth.contains(k));
        assert!(same_auth, "{p:?} auth kinds");
        let serves = |c| supports(r.protocol, Some(p), c);
        assert_eq!(
            (s.generate, s.embed),
            (serves("model.generate"), serves("model.embed")),
            "{p:?}"
        );
    }

    // Exhaustive over Protocol::ALL (generated alongside enum Protocol) so any new protocol must
    // be classified and verified against server validation and Console metadata.
    for &protocol in Protocol::ALL {
        let mode = match protocol {
            Protocol::Bedrock => Some(RegionEndpoint::RegionOnly),
            Protocol::BedrockKb => Some(RegionEndpoint::OptionalOverride),
            Protocol::OpenaiCompatible
            | Protocol::Anthropic
            | Protocol::Gemini
            | Protocol::Cohere
            | Protocol::Qdrant
            | Protocol::Opensearch
            | Protocol::Elasticsearch
            | Protocol::Chroma
            | Protocol::Weaviate
            | Protocol::Milvus
            | Protocol::Pinecone
            | Protocol::Redis
            | Protocol::AzureAiSearch
            | Protocol::VertexAiSearch => None,
        };
        match mode {
            Some(RegionEndpoint::RegionOnly) => {
                let reg = Settings {
                    protocol,
                    preset: None,
                    base_url: None,
                    region: Some("us-west-2".into()),
                    api_version: None,
                    auth: Auth::default(),
                    allow_private_network: false,
                };
                reg.clone().normalize().expect("region-only accepts region");
                let mut with_url = reg.clone();
                with_url.base_url = Some("https://bedrock-runtime.us-west-2.amazonaws.com".into());
                assert!(with_url.normalize().is_err(), "{protocol:?} rejects base_url");
                let mut with_priv = reg;
                with_priv.allow_private_network = true;
                assert!(
                    with_priv.normalize().is_err(),
                    "{protocol:?} rejects allow_private_network"
                );
            }
            Some(RegionEndpoint::OptionalOverride) => {
                let reg = Settings {
                    protocol,
                    preset: Some(Preset::BedrockKb),
                    base_url: None,
                    region: Some("us-west-2".into()),
                    api_version: None,
                    auth: Auth::default(),
                    allow_private_network: false,
                };
                reg.clone()
                    .normalize()
                    .expect("optional-override accepts region only");
                let mut priv_no_url = reg.clone();
                priv_no_url.allow_private_network = true;
                assert!(
                    priv_no_url.normalize().is_err(),
                    "{protocol:?} rejects allow_private_network without base_url"
                );
                let mut with_url = reg.clone();
                with_url.base_url = Some("https://bedrock-agent-runtime.us-west-2.amazonaws.com".into());
                with_url
                    .normalize()
                    .expect("optional-override accepts public override");
                let mut with_vpc = reg;
                with_vpc.base_url =
                    Some("https://vpce-1234.bedrock-agent-runtime.us-west-2.vpce.amazonaws.com".into());
                with_vpc.allow_private_network = true;
                with_vpc
                    .normalize()
                    .expect("optional-override accepts private override with base_url");
            }
            None => {
                // Start from a valid base_url connection so adding `region` tests region rejection
                // specifically rather than failing earlier on missing base_url.
                let (preset, base_url, auth) = match protocol {
                    Protocol::Gemini => (
                        Some(Preset::GeminiApi),
                        "https://generativelanguage.googleapis.com/v1beta",
                        Auth {
                            kind: AuthKind::ApiKeyHeader,
                            secret: secret(),
                            header: None,
                        },
                    ),
                    Protocol::Redis => (None, "rediss://cache.example.com:6380", Auth::default()),
                    Protocol::VertexAiSearch => (
                        Some(Preset::VertexAiSearch),
                        "https://discoveryengine.googleapis.com/v1/projects/p-1/locations/global/collections/default_collection/engines/eng-1",
                        Auth {
                            kind: AuthKind::Bearer,
                            secret: secret(),
                            header: None,
                        },
                    ),
                    Protocol::AzureAiSearch => (
                        Some(Preset::AzureAiSearch),
                        "https://search.example.com",
                        Auth {
                            kind: AuthKind::ApiKeyHeader,
                            secret: secret(),
                            header: None,
                        },
                    ),
                    Protocol::Pinecone => (
                        Some(Preset::Pinecone),
                        "https://idx.svc.us-east-1-aws.pinecone.io",
                        Auth {
                            kind: AuthKind::ApiKeyHeader,
                            secret: secret(),
                            header: None,
                        },
                    ),
                    _ => (None, "https://service.example.com", Auth::default()),
                };
                let valid = Settings {
                    protocol,
                    preset,
                    base_url: Some(base_url.into()),
                    region: None,
                    api_version: None,
                    auth,
                    allow_private_network: false,
                };
                valid
                    .clone()
                    .normalize()
                    .unwrap_or_else(|e| panic!("{protocol:?} baseline should be valid: {e:?}"));
                let mut with_region = valid;
                with_region.region = Some("us-west-2".into());
                let err = with_region
                    .normalize()
                    .expect_err(&format!("{protocol:?} must reject region"));
                assert!(
                    err.message.as_deref().is_some_and(|m| m.contains("region")),
                    "{protocol:?} unexpected error: {err:?}"
                );
            }
        }
    }
    let presets_ts = include_str!("../../../../../console/src/management/connectionPresets.ts");
    let bedrock_start = presets_ts
        .find("id: 'bedrock'")
        .expect("console bedrock entry exists");
    let bedrock_end = bedrock_start + presets_ts[bedrock_start..].find('}').expect("closing brace");
    let bedrock_entry = &presets_ts[bedrock_start..bedrock_end];
    assert!(
        bedrock_entry.contains("protocol: 'bedrock'")
            && bedrock_entry.contains("regionEndpoint: 'region_only'"),
        "console plain bedrock entry must declare protocol: 'bedrock' and regionEndpoint: 'region_only': {bedrock_entry}"
    );
}

#[test]
fn vertex_base_urls_name_project_and_location() {
    for ok in [
        "https://us-central1-aiplatform.googleapis.com/v1/projects/my-proj/locations/us-central1",
        "https://aiplatform.googleapis.com/v1beta1/projects/p1/locations/global/",
    ] {
        assert!(check_vertex(ok).is_ok(), "{ok}");
    }
    for bad in [
        "https://us-central1-aiplatform.googleapis.com/v1",
        "https://x/v1/projects/p/locations/l/publishers/google",
        "https://x/v2/projects/p/locations/l",
        "https://x/v1/projects/P_Q/locations/l",
    ] {
        assert!(check_vertex(bad).is_err(), "{bad}");
    }
}

#[test]
fn search_presets_scope_scheme_auth() {
    let key = |kind| Auth {
        kind,
        secret: secret(),
        header: None,
    };
    let store = |protocol, preset, auth| Settings {
        protocol,
        preset: Some(preset),
        base_url: Some("https://search.example.com".into()),
        region: None,
        api_version: None,
        auth,
        allow_private_network: false,
    };
    store(
        Protocol::Elasticsearch,
        Preset::Elasticsearch,
        key(AuthKind::ApiKey),
    )
    .normalize()
    .expect("elasticsearch api key");
    store(Protocol::Opensearch, Preset::Opensearch, key(AuthKind::Basic))
        .normalize()
        .expect("opensearch basic");
    for (protocol, preset, kind) in [
        (Protocol::Opensearch, Preset::Opensearch, AuthKind::ApiKey),
        (Protocol::Qdrant, Preset::Qdrant, AuthKind::Basic),
    ] {
        assert!(
            store(protocol, preset, key(kind)).normalize().is_err(),
            "{protocol:?} {kind:?}"
        );
    }
    let mut bare = store(Protocol::Qdrant, Preset::Qdrant, key(AuthKind::Basic));
    bare.preset = None;
    assert!(
        bare.normalize().is_err(),
        "basic is scoped by protocol, not only by preset"
    );
    let mut r = store(Protocol::Redis, Preset::Redis, key(AuthKind::Basic));
    assert!(r.normalize().is_err(), "redis takes a redis:// or rediss:// URL");
    r.base_url = Some("rediss://cache.example.com:6380".into());
    r.normalize().expect("redis with AUTH over TLS");
    r.base_url = Some("redis://cache.internal:6379".into());
    r.allow_private_network = true;
    assert!(r.normalize().is_err(), "AUTH needs rediss");

    let mut a = store(
        Protocol::AzureAiSearch,
        Preset::AzureAiSearch,
        key(AuthKind::ApiKeyHeader),
    );
    a.normalize().expect("azure ai search");
    assert_eq!(
        (a.auth.header.as_deref(), a.api_version.as_deref()),
        (Some("api-key"), Some(crate::search::managed::azure::API_VERSION))
    );
    for (url, version) in [
        ("https://search.example.com/indexes", "2026-04-01"),
        ("https://search.example.com", "latest"),
    ] {
        a.base_url = Some(url.into());
        a.api_version = Some(version.into());
        assert!(a.normalize().is_err(), "{url} {version}");
    }
    let mut b = store(Protocol::BedrockKb, Preset::BedrockKb, Auth::default());
    b.base_url = None;
    assert!(b.normalize().is_err(), "bedrock_kb needs a region");
    b.region = Some("us-west-2".into());
    b.normalize().expect("bedrock_kb");
    b.base_url = Some("http://10.0.0.5".into());
    b.allow_private_network = true;
    assert!(b.normalize().is_err(), "signed requests need https off loopback");
    let mut v = store(
        Protocol::VertexAiSearch,
        Preset::VertexAiSearch,
        key(AuthKind::Bearer),
    );
    assert!(v.normalize().is_err(), "vertex_ai_search names the engine");
    v.base_url = Some(
        "https://discoveryengine.googleapis.com/v1/projects/p-1/locations/global/collections/default_collection/engines/handbook_app".into(),
    );
    v.normalize().expect("vertex_ai_search");
    let mut plain = store(Protocol::Opensearch, Preset::Opensearch, key(AuthKind::Basic));
    plain.base_url = Some("http://search.internal:9200".into());
    plain.allow_private_network = true;
    assert!(plain.normalize().is_err(), "a credential needs https");
}
