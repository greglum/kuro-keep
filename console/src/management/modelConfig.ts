/**
 * The config a model resource form saves, as a pure function of the form and its choices, or the
 * first problem to show. The server checks every save again; its refusal shows as is.
 */
import { typedUsdToMicros } from './accountingBody.ts';
import { buildOutput, type DecideDraft } from './decideContract.ts';

export type Cap = 'model.generate' | 'model.embed' | 'model.decide';
export const CAPS: { id: Cap; label: string }[] = [
  { id: 'model.generate', label: 'Generate text' },
  { id: 'model.embed', label: 'Embeddings' },
  { id: 'model.decide', label: 'Decisions' },
];

export const text = (f: FormData, name: string) => String(f.get(name) ?? '').trim();
/**
 * USD per million tokens to micro-dollars per million tokens, from the typed decimal digits like the
 * accounting forms. NaN for text that is not a number or a negative amount; the check below also
 * refuses a result past Number.MAX_SAFE_INTEGER, the most the server's i64 price can hold exactly here.
 */
const micros = (usd: string) => (Number(usd) >= 0 ? typedUsdToMicros(usd) : NaN);

export interface ModelChoices {
  caps: Cap[];
  /** The chosen connection that serves every checked capability, when using one. */
  connection: string | undefined;
  /** Inline settings instead of a connection; null when using a connection. */
  provider: 'bedrock' | 'http_fixture' | null;
  decide: DecideDraft;
  /** The pricing rule for this source says pricing must be set. */
  needsPricing: boolean;
}

export function modelConfig(f: FormData, c: ModelChoices): { config: Record<string, unknown> } | { problem: string } {
  if (c.caps.length === 0) return { problem: 'Choose at least one capability.' };
  const config: Record<string, unknown> = {};
  if (c.provider === null) {
    if (!c.connection) return { problem: 'Choose a connection that serves the checked capabilities.' };
    config['connection'] = c.connection;
  } else {
    config['provider'] = c.provider;
    if (c.provider === 'bedrock') config['region'] = text(f, 'region');
    else config['endpoint'] = text(f, 'endpoint');
  }
  if (c.caps.includes('model.generate')) config['generate'] = { model: text(f, 'generate_model') };
  if (c.caps.includes('model.embed'))
    config['embed'] = {
      model: text(f, 'embed_model'),
      version: text(f, 'embed_version'),
      dimensions: Number(text(f, 'embed_dimensions')),
    };
  if (c.caps.includes('model.decide')) {
    const built = buildOutput(c.decide);
    if (built.error) return { problem: built.error };
    const cap = text(f, 'decide_max_tokens');
    config['decide'] = { model: text(f, 'decide_model'), ...(cap ? { max_tokens: Number(cap) } : {}), output: built.output };
  }
  const input = text(f, 'price_in');
  const output = text(f, 'price_out');
  const cacheRead = text(f, 'price_cache_read');
  const cacheWrite = text(f, 'price_cache_write');
  const reasoning = text(f, 'price_reasoning');
  if (input || output || cacheRead || cacheWrite || reasoning) {
    if (!input || !output) return { problem: 'Pricing needs both the input and the output price.' };
    const pricing: Record<string, number> = {
      input_micros_per_mtok: micros(input),
      output_micros_per_mtok: micros(output),
    };
    if (cacheRead) pricing['cache_read_micros_per_mtok'] = micros(cacheRead);
    if (cacheWrite) pricing['cache_write_micros_per_mtok'] = micros(cacheWrite);
    if (reasoning) pricing['reasoning_micros_per_mtok'] = micros(reasoning);
    if (Object.values(pricing).some((v) => !Number.isSafeInteger(v) || v < 0)) {
      return { problem: 'Pricing values must be zero or positive numbers of at most 9,007,199,254.740991 US dollars.' };
    }
    config['pricing'] = pricing;
  } else if (c.needsPricing)
    return {
      problem:
        c.provider !== null
          ? 'An inline Bedrock resource needs pricing.'
          : 'This connection sends a key, reaches a public address or goes to a paid provider, so the resource needs pricing.',
    };
  const timeout = text(f, 'timeout_secs');
  if (timeout) config['timeout_secs'] = Number(timeout);
  return { config };
}
