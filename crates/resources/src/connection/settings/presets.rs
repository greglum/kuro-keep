//! Presets: vendor defaults and checks over one protocol. Vendor names appear only here and in
//! the adapters; a preset never changes how its protocol's adapter speaks beyond these flags.

use kernel::ApiError;

use super::{AuthKind, Preset, Protocol};

pub(super) struct PresetRules {
    pub protocol: Protocol,
    pub default_base_url: Option<&'static str>,
    pub auth: &'static [AuthKind],
    pub default_header: Option<&'static str>,
    pub generate: bool,
    pub embed: bool,
    /// The embeddings endpoint accepts `dimensions`.
    pub sends_dimensions: bool,
    /// Chat completions take `max_completion_tokens`; reasoning models refuse `max_tokens`.
    pub completion_tokens: bool,
    /// Chat completions accept `response_format: {type: "json_schema"}` (see DECISIONS.md).
    pub structured_output: bool,
}

pub(super) fn rules(p: Preset) -> PresetRules {
    use AuthKind::*;
    let any: &'static [AuthKind] = &[None, Bearer, ApiKeyHeader];
    let base = PresetRules {
        protocol: Protocol::OpenaiCompatible,
        default_base_url: Option::None,
        auth: any,
        default_header: Option::None,
        generate: true,
        embed: true,
        sends_dimensions: false,
        completion_tokens: false,
        structured_output: false,
    };
    match p {
        Preset::Openai => PresetRules {
            default_base_url: Some("https://api.openai.com/v1"),
            auth: &[Bearer],
            sends_dimensions: true,
            completion_tokens: true,
            structured_output: true,
            ..base
        },
        Preset::AzureOpenai => PresetRules {
            auth: &[ApiKeyHeader, Bearer],
            default_header: Some("api-key"),
            sends_dimensions: true,
            completion_tokens: true,
            structured_output: true,
            ..base
        },
        Preset::Ollama => PresetRules {
            default_base_url: Some("http://127.0.0.1:11434/v1"),
            structured_output: true,
            ..base
        },
        Preset::Vllm => PresetRules {
            structured_output: true,
            ..base
        },
        Preset::HfTgi => PresetRules { embed: false, ..base },
        Preset::HfTei => PresetRules {
            generate: false,
            ..base
        },
        Preset::Anthropic => PresetRules {
            protocol: Protocol::Anthropic,
            default_base_url: Some("https://api.anthropic.com"),
            auth: &[ApiKeyHeader],
            default_header: Some("x-api-key"),
            embed: false,
            ..base
        },
        Preset::GeminiApi => PresetRules {
            protocol: Protocol::Gemini,
            default_base_url: Some("https://generativelanguage.googleapis.com/v1beta"),
            auth: &[ApiKeyHeader],
            default_header: Some("x-goog-api-key"),
            ..base
        },
        // Short-lived OAuth access token as a static bearer secret; see CONNECTIONS.md.
        Preset::VertexAi => PresetRules {
            protocol: Protocol::Gemini,
            auth: &[Bearer],
            ..base
        },
        Preset::Cohere => PresetRules {
            protocol: Protocol::Cohere,
            default_base_url: Some("https://api.cohere.com"),
            auth: &[Bearer],
            ..base
        },
        // Vector stores: self-hosted or managed, so no default endpoint (SEARCH-STORES.md).
        Preset::Qdrant => PresetRules {
            protocol: Protocol::Qdrant,
            auth: &[None, ApiKeyHeader, Bearer],
            default_header: Some("api-key"),
            ..store(base)
        },
        Preset::Opensearch => PresetRules {
            protocol: Protocol::Opensearch,
            auth: &[None, Basic, Bearer],
            ..store(base)
        },
        Preset::Elasticsearch => PresetRules {
            protocol: Protocol::Elasticsearch,
            auth: &[None, ApiKey, Basic, Bearer],
            ..store(base)
        },
        Preset::Chroma => PresetRules {
            protocol: Protocol::Chroma,
            auth: &[None, ApiKeyHeader, Bearer],
            default_header: Some("x-chroma-token"),
            ..store(base)
        },
        Preset::Weaviate => PresetRules {
            protocol: Protocol::Weaviate,
            auth: &[None, Bearer],
            ..store(base)
        },
        // A token is `user:password` or an API key, sent as a bearer token either way.
        Preset::Milvus => PresetRules {
            protocol: Protocol::Milvus,
            auth: &[None, Bearer],
            ..store(base)
        },
        // The base URL is the index host; every request needs the key.
        Preset::Pinecone => PresetRules {
            protocol: Protocol::Pinecone,
            auth: &[ApiKeyHeader],
            default_header: Some("api-key"),
            ..store(base)
        },
        // `basic` is `AUTH user password` on the connection (`search/resp.rs`).
        Preset::Redis => PresetRules {
            protocol: Protocol::Redis,
            auth: &[None, Basic],
            ..store(base)
        },
        // Managed retrieval (`search/managed/`). Azure: an admin or query key in `api-key`, or a
        // Microsoft Entra token as a static bearer secret, like Vertex AI's.
        Preset::AzureAiSearch => PresetRules {
            protocol: Protocol::AzureAiSearch,
            auth: &[ApiKeyHeader, Bearer],
            default_header: Some("api-key"),
            ..store(base)
        },
        // Signed with the host role's credentials; no secret.
        Preset::BedrockKb => PresetRules {
            protocol: Protocol::BedrockKb,
            auth: &[None],
            ..store(base)
        },
        Preset::VertexAiSearch => PresetRules {
            protocol: Protocol::VertexAiSearch,
            auth: &[Bearer],
            ..store(base)
        },
    }
}

/// A vector store preset serves no model capability (`supports`).
fn store(base: PresetRules) -> PresetRules {
    PresetRules {
        generate: false,
        embed: false,
        ..base
    }
}

/// Whether the preset's embeddings endpoint accepts `dimensions`.
pub fn sends_dimensions(preset: Option<Preset>) -> bool {
    preset.is_some_and(|p| rules(p).sends_dimensions)
}

/// Whether the preset's chat endpoint takes `max_completion_tokens` instead of `max_tokens`.
pub fn completion_tokens(preset: Option<Preset>) -> bool {
    preset.is_some_and(|p| rules(p).completion_tokens)
}

/// Whether the preset's chat endpoint accepts a `json_schema` response format.
pub fn structured_output(preset: Option<Preset>) -> bool {
    preset.is_some_and(|p| rules(p).structured_output)
}

/// Whether a connection can serve a capability. Vector stores serve `search.query` only. Of the
/// model protocols, Anthropic has no embeddings API; every other one serves both model
/// capabilities, and a preset may narrow them.
pub fn supports(protocol: Protocol, preset: Option<Preset>, capability: &str) -> bool {
    let rules = preset.map(rules);
    if protocol.is_store() {
        return capability == "search.query";
    }
    match capability {
        // A decision runs on the connection's generation endpoint.
        "model.generate" | "model.decide" => rules.is_none_or(|r| r.generate),
        "model.embed" => protocol != Protocol::Anthropic && rules.is_none_or(|r| r.embed),
        _ => false,
    }
}

/// Vertex AI's base URL names the project and location:
/// `https://{host}/v1/projects/{project}/locations/{location}` (`v1beta1` also accepted). The
/// adapter appends `/publishers/google/models/{model}:{method}`.
pub(super) fn check_vertex(base_url: &str) -> Result<(), ApiError> {
    let path = url::Url::parse(base_url)
        .map(|u| u.path().trim_end_matches('/').to_owned())
        .unwrap_or_default();
    let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let id = |s: &str| {
        !s.is_empty()
            && s.len() <= 63
            && s.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    };
    let ok = matches!(segs.as_slice(), [v, "projects", p, "locations", l]
        if matches!(*v, "v1" | "v1beta1") && id(p) && id(l));
    if ok {
        Ok(())
    } else {
        Err(ApiError::validation(
            "vertex_ai base_url must be https://{host}/v1/projects/{project}/locations/{location}",
        ))
    }
}

/// A segment of a resource path: 1-63 lowercase letters, digits, `-` or `_`.
fn is_path_id(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
}

fn url_path(base_url: &str) -> Option<String> {
    url::Url::parse(base_url)
        .ok()
        .filter(|u| u.query().is_none() && u.fragment().is_none())
        .map(|u| u.path().trim_end_matches('/').to_owned())
}

/// Azure AI Search: the service endpoint (`https://{service}.search.windows.net`, no path) and a
/// dated `api_version` (`YYYY-MM-DD` or `YYYY-MM-DD-preview`).
pub(super) fn check_azure_search(base_url: &str, api_version: &str) -> Result<(), ApiError> {
    let (date, rest) = api_version.split_at_checked(10).unwrap_or((api_version, "x"));
    let dated = date.char_indices().all(|(i, c)| {
        if i == 4 || i == 7 {
            c == '-'
        } else {
            c.is_ascii_digit()
        }
    }) && (rest.is_empty() || rest == "-preview");
    if !dated {
        return Err(ApiError::validation(
            "azure_ai_search needs a dated api_version (YYYY-MM-DD or YYYY-MM-DD-preview)",
        ));
    }
    if url_path(base_url).as_deref() != Some("") {
        return Err(ApiError::validation(
            "azure_ai_search base_url is the service endpoint, https://{service}.search.windows.net, with no path",
        ));
    }
    Ok(())
}

/// Vertex AI Search: the engine the corpora's serving configs belong to,
/// `https://{host}/v1/projects/{project}/locations/{location}/collections/{collection}/engines/{engine}`.
/// The adapter appends `/servingConfigs/{collection}:search`.
pub(super) fn check_vertex_search(base_url: &str) -> Result<(), ApiError> {
    let path = url_path(base_url).unwrap_or_default();
    let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let ok = matches!(segs.as_slice(), ["v1", "projects", p, "locations", l, "collections", c, "engines", e]
        if [p, l, c, e].iter().all(|s| is_path_id(s)));
    if ok {
        Ok(())
    } else {
        Err(ApiError::validation(
            "vertex_ai_search base_url must be https://{host}/v1/projects/{project}/locations/{location}/collections/{collection}/engines/{engine}",
        ))
    }
}

#[cfg(test)]
mod tests {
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
            assert!(
                supports(protocol, Some(p), "model.generate") && supports(protocol, Some(p), "model.embed")
            );
        }
    }

    /// The console reads its preset defaults from this file; they must be the server's.
    #[test]
    fn console_presets_match_server_rules() {
        #[derive(serde::Deserialize)]
        struct Shared {
            preset: Preset,
            protocol: Protocol,
            default_base_url: Option<String>,
            default_api_version: Option<String>,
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
            assert_eq!(s.protocol, r.protocol, "{p:?} protocol");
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
    fn search_presets_fill_headers_and_scope_scheme_auth() {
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
        let mut q = store(Protocol::Qdrant, Preset::Qdrant, key(AuthKind::ApiKeyHeader));
        q.normalize().expect("qdrant");
        assert_eq!(q.auth.header.as_deref(), Some("api-key"));
        let mut c = store(Protocol::Chroma, Preset::Chroma, key(AuthKind::ApiKeyHeader));
        c.normalize().expect("chroma");
        assert_eq!(c.auth.header.as_deref(), Some("x-chroma-token"));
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
        let mut p = store(Protocol::Pinecone, Preset::Pinecone, key(AuthKind::ApiKeyHeader));
        p.normalize().expect("pinecone");
        assert_eq!(p.auth.header.as_deref(), Some("api-key"));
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
}
