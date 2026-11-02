/**
 * Connection presets as the console offers them. A preset only fills defaults and narrows
 * choices; the server validates every save. What the server also knows about each preset (the
 * protocol, default endpoint and API version, auth kinds, default header, and which model
 * capabilities it serves) lives in connectionPresets.json, which a Rust test checks against the
 * server's preset rules (crates/resources/src/connection/settings/presets.rs). This file adds
 * the labels, help and form defaults.
 */
import type { AuthKind, Connection, ConnectionPreset, ConnectionProtocol } from '../lib/types.ts';
import shared from './connectionPresets.json' with { type: 'json' };

export type PresetId = ConnectionPreset | 'generic' | 'bedrock';

export interface PresetSpec {
  id: PresetId;
  label: string;
  protocol: ConnectionProtocol;
  /** The `preset` value sent to the server; null for a plain protocol. */
  preset: ConnectionPreset | null;
  /** Filled in by the server when base_url is left empty. */
  defaultBaseUrl?: string;
  /** Bedrock takes a region and nothing else. */
  regionOnly?: boolean;
  /** Show the API version field (Azure OpenAI's dated API, Anthropic's `anthropic-version`). */
  apiVersion?: boolean;
  /** Stored by the server when the API version is left empty. */
  defaultApiVersion?: string;
  /** The base URL's required shape, shown as help and checked before saving. */
  baseUrlShape?: string;
  /** An example base URL when the preset has no default. */
  urlPlaceholder?: string;
  /** The transport rule shown under the base URL, when it is not the https one. */
  schemeNote?: string;
  /** Said beside the key reference: how the provider's credential behaves. */
  keyNote?: string;
  auth: AuthKind[];
  defaultAuth: AuthKind;
  defaultHeader?: string;
  allowPrivateNetwork?: boolean;
  generate: boolean;
  embed: boolean;
  /** A vector store: serves `search.query` to search resources and no model capability. */
  search?: boolean;
  hint: string;
}

const ANY: AuthKind[] = ['none', 'bearer', 'api_key_header'];

/** One entry of connectionPresets.json. `auth` is in the order the form lists it. */
interface ServerPreset {
  preset: ConnectionPreset;
  protocol: ConnectionProtocol;
  default_base_url?: string;
  default_api_version?: string;
  auth: AuthKind[];
  default_header?: string;
  generate: boolean;
  embed: boolean;
}

const SERVER = shared as ServerPreset[];

/** The shared part of a preset's spec, from connectionPresets.json. */
function server(id: ConnectionPreset) {
  const s = SERVER.find((p) => p.preset === id);
  if (!s) throw new Error(`connectionPresets.json has no ${id}`);
  return {
    id,
    preset: id,
    protocol: s.protocol,
    auth: s.auth,
    generate: s.generate,
    embed: s.embed,
    ...(s.default_base_url ? { defaultBaseUrl: s.default_base_url } : {}),
    ...(s.default_api_version ? { defaultApiVersion: s.default_api_version } : {}),
    ...(s.default_header ? { defaultHeader: s.default_header } : {}),
  };
}

export const PRESETS: PresetSpec[] = [
  {
    ...server('openai'),
    label: 'OpenAI',
    defaultAuth: 'bearer',
    hint: 'The OpenAI API with an API key.',
  },
  {
    ...server('azure_openai'),
    label: 'Azure OpenAI',
    apiVersion: true,
    defaultAuth: 'api_key_header',
    hint: 'An Azure OpenAI resource. The key goes in the api-key header by default.',
  },
  {
    ...server('ollama'),
    label: 'Ollama',
    defaultAuth: 'none',
    allowPrivateNetwork: true,
    hint: 'A self-hosted Ollama server. Its default address is on this machine, so private network access starts on.',
  },
  {
    ...server('vllm'),
    label: 'vLLM',
    defaultAuth: 'none',
    hint: 'A self-hosted vLLM server.',
  },
  {
    ...server('hf_tgi'),
    label: 'Hugging Face TGI',
    defaultAuth: 'none',
    hint: 'Text Generation Inference. Language models only.',
  },
  {
    ...server('hf_tei'),
    label: 'Hugging Face TEI',
    defaultAuth: 'none',
    hint: 'Text Embeddings Inference. Embedding models only.',
  },
  {
    id: 'generic',
    label: 'Other OpenAI-compatible',
    protocol: 'openai_compatible',
    preset: null,
    auth: ANY,
    defaultAuth: 'none',
    generate: true,
    embed: true,
    hint: 'Any server that speaks the OpenAI chat completions and embeddings API.',
  },
  {
    ...server('anthropic'),
    label: 'Anthropic',
    apiVersion: true,
    defaultAuth: 'api_key_header',
    hint: 'The Anthropic Messages API with an API key. Language models only: Anthropic has no embeddings API.',
  },
  {
    ...server('gemini_api'),
    label: 'Gemini API',
    defaultAuth: 'api_key_header',
    hint: 'Google’s Gemini API with an API key.',
  },
  {
    ...server('vertex_ai'),
    label: 'Vertex AI',
    baseUrlShape: 'https://{location}-aiplatform.googleapis.com/v1/projects/{project}/locations/{location}',
    defaultAuth: 'bearer',
    keyNote:
      'Vertex AI takes a Google OAuth access token, which expires, normally after an hour. The server reads it once, so a refreshed token takes effect only after an edit to this connection or a server restart. For unattended use, prefer the Gemini API with an API key.',
    hint: 'Gemini models on Google Cloud Vertex AI, for one project and location, with a short-lived access token.',
  },
  {
    ...server('cohere'),
    label: 'Cohere',
    defaultAuth: 'bearer',
    hint: 'The Cohere API with an API key.',
  },
  {
    ...server('qdrant'),
    label: 'Qdrant',
    defaultAuth: 'api_key_header',
    search: true,
    hint: 'A Qdrant server or cluster. Search resources map corpora onto its collections; the middleware embeds queries.',
  },
  {
    ...server('opensearch'),
    label: 'OpenSearch',
    defaultAuth: 'basic',
    search: true,
    keyNote:
      'Basic sends the referenced user:password. Index filters need the faiss or lucene k-NN engine. AWS SigV4 is not supported.',
    hint: 'An OpenSearch cluster with k-NN indexes.',
  },
  {
    ...server('elasticsearch'),
    label: 'Elasticsearch',
    defaultAuth: 'api_key',
    search: true,
    keyNote: 'An API key is sent as Authorization: ApiKey with the encoded key the reference holds.',
    hint: 'An Elasticsearch cluster with dense_vector indexes.',
  },
  {
    ...server('chroma'),
    label: 'Chroma',
    defaultAuth: 'api_key_header',
    search: true,
    hint: 'A Chroma server (HTTP API v2). Corpora name collections by id.',
  },
  {
    ...server('weaviate'),
    label: 'Weaviate',
    defaultAuth: 'bearer',
    search: true,
    keyNote: 'The API key is sent as a bearer token.',
    hint: 'A Weaviate server, 1.39.8 or later, through its REST search API (a Weaviate preview). Corpora name collections.',
  },
  {
    ...server('milvus'),
    label: 'Milvus',
    defaultAuth: 'bearer',
    search: true,
    urlPlaceholder: 'https://milvus.example.com:19530',
    keyNote: 'The reference holds user:password or an API key, sent as a bearer token.',
    hint: 'A Milvus 3.0 or later server through its REST API v2 (filters use exprParams). Corpora name collections.',
  },
  {
    ...server('pinecone'),
    label: 'Pinecone',
    defaultAuth: 'api_key_header',
    search: true,
    urlPlaceholder: 'https://my-index-abc123.svc.us-east-1-aws.pinecone.io',
    hint: 'One Pinecone index: the base URL is its host. Corpora name namespaces (__default__ for the default).',
  },
  {
    ...server('redis'),
    label: 'Redis',
    defaultAuth: 'basic',
    search: true,
    urlPlaceholder: 'rediss://cache.example.com:6380',
    schemeNote: 'Use rediss:// (TLS); redis:// needs private network access, and with a password only a loopback IP.',
    keyNote: 'The reference holds user:password, sent as AUTH (use default as the user for a plain password).',
    hint: 'Redis 8 or Redis Stack with a vector index (FT.SEARCH). Corpora name indexes.',
  },
  {
    ...server('azure_ai_search'),
    label: 'Azure AI Search',
    apiVersion: true,
    defaultAuth: 'api_key_header',
    search: true,
    urlPlaceholder: 'https://my-service.search.windows.net',
    hint: 'Searches an existing Azure AI Search index. The service ranks the query; an index vectorizer is optional.',
  },
  {
    ...server('bedrock_kb'),
    label: 'Amazon Bedrock Knowledge Bases',
    regionOnly: true,
    defaultAuth: 'none',
    search: true,
    hint: 'Retrieves chunks from an existing knowledge base. Requests use the server host role and the selected region.',
  },
  {
    ...server('vertex_ai_search'),
    label: 'Vertex AI Search',
    defaultAuth: 'bearer',
    search: true,
    urlPlaceholder:
      'https://discoveryengine.googleapis.com/v1/projects/my-project/locations/global/collections/default_collection/engines/my-engine',
    keyNote: 'The reference holds an OAuth access token. Refresh an expired token outside the middleware.',
    hint: 'Retrieves chunks through an existing engine serving configuration. The base URL ends at the engine.',
  },
  {
    id: 'bedrock',
    label: 'Amazon Bedrock',
    protocol: 'bedrock',
    preset: null,
    regionOnly: true,
    auth: ['none'],
    defaultAuth: 'none',
    generate: true,
    embed: true,
    hint: 'Bedrock in one region. Credentials come from the server’s host role.',
  },
];

export const AUTH_LABELS: Record<AuthKind, string> = {
  none: 'No key',
  bearer: 'Bearer token',
  api_key_header: 'Key in a header',
  basic: 'User and password (Basic)',
  api_key: 'Elasticsearch API key',
};

export function presetById(id: PresetId): PresetSpec {
  const found = PRESETS.find((p) => p.id === id) ?? PRESETS.find((p) => p.id === 'generic');
  if (!found) throw new Error(`No preset ${id}`);
  return found;
}

/** A connection made without a preset, by protocol. Gemini is absent: the server refuses a Gemini
 * connection without one. An Anthropic or Cohere connection without a preset reads as that vendor. */
const PLAIN: Partial<Record<ConnectionProtocol, PresetId>> = {
  openai_compatible: 'generic',
  anthropic: 'anthropic',
  cohere: 'cohere',
  qdrant: 'qdrant',
  opensearch: 'opensearch',
  elasticsearch: 'elasticsearch',
  chroma: 'chroma',
  weaviate: 'weaviate',
  milvus: 'milvus',
  pinecone: 'pinecone',
  redis: 'redis',
  azure_ai_search: 'azure_ai_search',
  bedrock_kb: 'bedrock_kb',
  vertex_ai_search: 'vertex_ai_search',
};

/** The preset a stored connection was made from. */
export function presetOf(c: Pick<Connection, 'protocol' | 'preset'>): PresetSpec {
  return presetById(c.protocol === 'bedrock' ? 'bedrock' : (c.preset ?? PLAIN[c.protocol] ?? 'generic'));
}

/** Whether a connection serves a model capability, as the server checks when a revision is saved:
 * the anthropic protocol never embeds, and a preset may narrow the rest. */
export function supports(c: Pick<Connection, 'protocol' | 'preset'>, capability: string): boolean {
  const p = presetOf(c);
  if (p.search) return capability === 'search.query';
  // A decision runs on the connection's generation endpoint.
  if (capability === 'model.generate' || capability === 'model.decide') return p.generate;
  if (capability === 'model.embed') return c.protocol !== 'anthropic' && p.embed;
  return false;
}

const VERTEX_ID = /^[a-z0-9-]{1,63}$/;

/** The server's Vertex AI base URL check: the path is `/v1` or `/v1beta1`, then
 * `/projects/{project}/locations/{location}` with lowercase ids. The host is not checked. */
export function baseUrlProblem(spec: PresetSpec, raw: string): string {
  if (spec.id !== 'vertex_ai') return '';
  let path = '';
  try {
    path = new URL(raw).pathname.replace(/\/+$/, '');
  } catch {
    path = '';
  }
  const [v, projects, p, locations, l, ...rest] = path.replace(/^\//, '').split('/');
  const ok =
    (v === 'v1' || v === 'v1beta1') &&
    projects === 'projects' &&
    locations === 'locations' &&
    VERTEX_ID.test(p ?? '') &&
    VERTEX_ID.test(l ?? '') &&
    rest.length === 0;
  return ok ? '' : `The Vertex AI base URL must name a project and location: ${spec.baseUrlShape ?? ''}, with lowercase IDs.`;
}

/** Secret references a connection accepts: an `MW_CONN_` variable or a file. The server also
 *  checks that a file sits inside its configured secrets directory. */
export const SECRET_REF = /^(env:MW_CONN_[A-Za-z0-9_]+|file:\/\S+)$/;
