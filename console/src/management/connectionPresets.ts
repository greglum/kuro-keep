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
  /** Show the API version field (Azure OpenAI's dated API). */
  apiVersion?: boolean;
  auth: AuthKind[];
  defaultAuth: AuthKind;
  defaultHeader?: string;
  allowPrivateNetwork?: boolean;
  generate: boolean;
  embed: boolean;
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
};

export function presetById(id: PresetId): PresetSpec {
  const found = PRESETS.find((p) => p.id === id) ?? PRESETS.find((p) => p.id === 'generic');
  if (!found) throw new Error(`No preset ${id}`);
  return found;
}

/** The preset a stored connection was made from. */
export function presetOf(c: Pick<Connection, 'protocol' | 'preset'>): PresetSpec {
  const id: PresetId = c.protocol === 'bedrock' ? 'bedrock' : (c.preset ?? 'generic');
  return presetById(id);
}

/** Whether a connection serves a model capability, as the server checks when a revision is saved. */
export function supports(c: Pick<Connection, 'protocol' | 'preset'>, capability: string): boolean {
  const p = presetOf(c);
  if (capability === 'model.generate') return p.generate;
  if (capability === 'model.embed') return p.embed;
  return false;
}

/** Secret references a connection accepts: an `MW_CONN_` variable or a file. The server also
 *  checks that a file sits inside its configured secrets directory. */
export const SECRET_REF = /^(env:MW_CONN_[A-Za-z0-9_]+|file:\/\S+)$/;
