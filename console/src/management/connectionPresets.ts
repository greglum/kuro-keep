/**
 * Connection presets as the console offers them. Each mirrors the server's preset rules
 * (crates/resources/src/connection/settings.rs): the protocol, the default endpoint, the auth
 * kinds it accepts and which model capabilities it serves. A preset only fills defaults and
 * narrows choices; the server validates every save.
 */
import type { AuthKind, Connection, ConnectionPreset, ConnectionProtocol } from '../lib/types.ts';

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

export const PRESETS: PresetSpec[] = [
  {
    id: 'openai',
    label: 'OpenAI',
    protocol: 'openai_compatible',
    preset: 'openai',
    defaultBaseUrl: 'https://api.openai.com/v1',
    auth: ['bearer'],
    defaultAuth: 'bearer',
    generate: true,
    embed: true,
    hint: 'The OpenAI API with an API key.',
  },
  {
    id: 'azure_openai',
    label: 'Azure OpenAI',
    protocol: 'openai_compatible',
    preset: 'azure_openai',
    apiVersion: true,
    auth: ['api_key_header', 'bearer'],
    defaultAuth: 'api_key_header',
    defaultHeader: 'api-key',
    generate: true,
    embed: true,
    hint: 'An Azure OpenAI resource. The key goes in the api-key header by default.',
  },
  {
    id: 'ollama',
    label: 'Ollama',
    protocol: 'openai_compatible',
    preset: 'ollama',
    defaultBaseUrl: 'http://127.0.0.1:11434/v1',
    auth: ANY,
    defaultAuth: 'none',
    allowPrivateNetwork: true,
    generate: true,
    embed: true,
    hint: 'A self-hosted Ollama server. Its default address is on this machine, so private network access starts on.',
  },
  {
    id: 'vllm',
    label: 'vLLM',
    protocol: 'openai_compatible',
    preset: 'vllm',
    auth: ANY,
    defaultAuth: 'none',
    generate: true,
    embed: true,
    hint: 'A self-hosted vLLM server.',
  },
  {
    id: 'hf_tgi',
    label: 'Hugging Face TGI',
    protocol: 'openai_compatible',
    preset: 'hf_tgi',
    auth: ANY,
    defaultAuth: 'none',
    generate: true,
    embed: false,
    hint: 'Text Generation Inference. Language models only.',
  },
  {
    id: 'hf_tei',
    label: 'Hugging Face TEI',
    protocol: 'openai_compatible',
    preset: 'hf_tei',
    auth: ANY,
    defaultAuth: 'none',
    generate: false,
    embed: true,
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
    id: 'anthropic',
    label: 'Anthropic',
    protocol: 'anthropic',
    preset: 'anthropic',
    defaultBaseUrl: 'https://api.anthropic.com',
    apiVersion: true,
    defaultApiVersion: '2023-06-01',
    auth: ['api_key_header'],
    defaultAuth: 'api_key_header',
    defaultHeader: 'x-api-key',
    generate: true,
    embed: false,
    hint: 'The Anthropic Messages API with an API key. Language models only: Anthropic has no embeddings API.',
  },
  {
    id: 'gemini_api',
    label: 'Gemini API',
    protocol: 'gemini',
    preset: 'gemini_api',
    defaultBaseUrl: 'https://generativelanguage.googleapis.com/v1beta',
    auth: ['api_key_header'],
    defaultAuth: 'api_key_header',
    defaultHeader: 'x-goog-api-key',
    generate: true,
    embed: true,
    hint: 'Google’s Gemini API with an API key.',
  },
  {
    id: 'vertex_ai',
    label: 'Vertex AI',
    protocol: 'gemini',
    preset: 'vertex_ai',
    baseUrlShape: 'https://{location}-aiplatform.googleapis.com/v1/projects/{project}/locations/{location}',
    auth: ['bearer'],
    defaultAuth: 'bearer',
    keyNote:
      'Vertex AI takes a Google OAuth access token, which expires, normally after an hour. The server reads it once, so a refreshed token takes effect only after an edit to this connection or a server restart. For unattended use, prefer the Gemini API with an API key.',
    generate: true,
    embed: true,
    hint: 'Gemini models on Google Cloud Vertex AI, for one project and location, with a short-lived access token.',
  },
  {
    id: 'cohere',
    label: 'Cohere',
    protocol: 'cohere',
    preset: 'cohere',
    defaultBaseUrl: 'https://api.cohere.com',
    auth: ['bearer'],
    defaultAuth: 'bearer',
    generate: true,
    embed: true,
    hint: 'The Cohere API with an API key.',
  },
  {
    id: 'qdrant',
    label: 'Qdrant',
    protocol: 'qdrant',
    preset: 'qdrant',
    auth: ['none', 'api_key_header', 'bearer'],
    defaultAuth: 'api_key_header',
    defaultHeader: 'api-key',
    generate: false,
    embed: false,
    search: true,
    hint: 'A Qdrant server or cluster. Search resources map corpora onto its collections; the middleware embeds queries.',
  },
  {
    id: 'opensearch',
    label: 'OpenSearch',
    protocol: 'opensearch',
    preset: 'opensearch',
    auth: ['none', 'basic', 'bearer'],
    defaultAuth: 'basic',
    generate: false,
    embed: false,
    search: true,
    keyNote:
      'Basic sends the referenced user:password. Index filters need the faiss or lucene k-NN engine. AWS SigV4 is not supported.',
    hint: 'An OpenSearch cluster with k-NN indexes.',
  },
  {
    id: 'elasticsearch',
    label: 'Elasticsearch',
    protocol: 'elasticsearch',
    preset: 'elasticsearch',
    auth: ['api_key', 'basic', 'bearer', 'none'],
    defaultAuth: 'api_key',
    generate: false,
    embed: false,
    search: true,
    keyNote: 'An API key is sent as Authorization: ApiKey with the encoded key the reference holds.',
    hint: 'An Elasticsearch cluster with dense_vector indexes.',
  },
  {
    id: 'chroma',
    label: 'Chroma',
    protocol: 'chroma',
    preset: 'chroma',
    auth: ['none', 'api_key_header', 'bearer'],
    defaultAuth: 'api_key_header',
    defaultHeader: 'x-chroma-token',
    generate: false,
    embed: false,
    search: true,
    hint: 'A Chroma server (HTTP API v2). Corpora name collections by id.',
  },
  {
    id: 'weaviate',
    label: 'Weaviate',
    protocol: 'weaviate',
    preset: 'weaviate',
    auth: ['bearer', 'none'],
    defaultAuth: 'bearer',
    generate: false,
    embed: false,
    search: true,
    keyNote: 'The API key is sent as a bearer token.',
    hint: 'A Weaviate server, 1.39.8 or later, through its REST search API (a Weaviate preview). Corpora name collections.',
  },
  {
    id: 'milvus',
    label: 'Milvus',
    protocol: 'milvus',
    preset: 'milvus',
    auth: ['bearer', 'none'],
    defaultAuth: 'bearer',
    generate: false,
    embed: false,
    search: true,
    urlPlaceholder: 'https://milvus.example.com:19530',
    keyNote: 'The reference holds user:password or an API key, sent as a bearer token.',
    hint: 'A Milvus 3.0 or later server through its REST API v2 (filters use exprParams). Corpora name collections.',
  },
  {
    id: 'pinecone',
    label: 'Pinecone',
    protocol: 'pinecone',
    preset: 'pinecone',
    auth: ['api_key_header'],
    defaultAuth: 'api_key_header',
    defaultHeader: 'api-key',
    generate: false,
    embed: false,
    search: true,
    urlPlaceholder: 'https://my-index-abc123.svc.us-east-1-aws.pinecone.io',
    hint: 'One Pinecone index: the base URL is its host. Corpora name namespaces (__default__ for the default).',
  },
  {
    id: 'redis',
    label: 'Redis',
    protocol: 'redis',
    preset: 'redis',
    auth: ['basic', 'none'],
    defaultAuth: 'basic',
    generate: false,
    embed: false,
    search: true,
    urlPlaceholder: 'rediss://cache.example.com:6380',
    schemeNote: 'Use rediss:// (TLS); redis:// needs private network access, and with a password only a loopback IP.',
    keyNote: 'The reference holds user:password, sent as AUTH (use default as the user for a plain password).',
    hint: 'Redis 8 or Redis Stack with a vector index (FT.SEARCH). Corpora name indexes.',
  },
  {
    id: 'azure_ai_search',
    label: 'Azure AI Search',
    protocol: 'azure_ai_search',
    preset: 'azure_ai_search',
    apiVersion: true,
    defaultApiVersion: '2026-04-01',
    auth: ['api_key_header', 'bearer'],
    defaultAuth: 'api_key_header',
    defaultHeader: 'api-key',
    generate: false,
    embed: false,
    search: true,
    urlPlaceholder: 'https://my-service.search.windows.net',
    hint: 'Searches an existing Azure AI Search index. The service ranks the query; an index vectorizer is optional.',
  },
  {
    id: 'bedrock_kb',
    label: 'Amazon Bedrock Knowledge Bases',
    protocol: 'bedrock_kb',
    preset: 'bedrock_kb',
    regionOnly: true,
    auth: ['none'],
    defaultAuth: 'none',
    generate: false,
    embed: false,
    search: true,
    hint: 'Retrieves chunks from an existing knowledge base. Requests use the server host role and the selected region.',
  },
  {
    id: 'vertex_ai_search',
    label: 'Vertex AI Search',
    protocol: 'vertex_ai_search',
    preset: 'vertex_ai_search',
    auth: ['bearer'],
    defaultAuth: 'bearer',
    generate: false,
    embed: false,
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
