/**
 * Token and input-size limits for a granted model. Missing or unusable capability
 * numbers fall back to the server defaults: 1 to 1024 tokens, 32000 input characters.
 */
import type { AppResource } from '../lib/types.ts';

export interface ModelLimits {
  minTokens: number;
  maxTokens: number;
  maxInputChars: number;
}

const DEFAULT_MIN_TOKENS = 1;
const DEFAULT_MAX_TOKENS = 1024;
const DEFAULT_MAX_INPUT_CHARS = 32_000;

function positiveInt(value: unknown): number | undefined {
  if (typeof value !== 'number' || !Number.isSafeInteger(value) || value <= 0) return undefined;
  return value;
}

export function modelLimits(resource?: AppResource): ModelLimits {
  const generate = resource?.capabilities?.['model.generate'];
  const minTokens = positiveInt(generate?.options?.max_tokens?.minimum) ?? DEFAULT_MIN_TOKENS;
  const maxTokens = positiveInt(generate?.options?.max_tokens?.maximum) ?? DEFAULT_MAX_TOKENS;
  const maxInputChars = positiveInt(generate?.max_input_chars) ?? DEFAULT_MAX_INPUT_CHARS;
  return {
    minTokens: Math.min(minTokens, maxTokens),
    maxTokens,
    maxInputChars,
  };
}

export function decideMaxInputChars(resource?: AppResource): number {
  return positiveInt(resource?.capabilities?.['model.decide']?.max_input_chars) ?? DEFAULT_MAX_INPUT_CHARS;
}

/** An integer in `[minTokens, maxTokens]`. Empty or unusable input uses `fallback`, itself clamped. */
export function clampTokens(
  raw: string | number | null | undefined,
  limits: { minTokens: number; maxTokens: number },
  fallback = 512,
): number {
  const fb = Math.min(Math.max(fallback, limits.minTokens), limits.maxTokens);
  const n = typeof raw === 'number' ? raw : typeof raw === 'string' && raw.trim() !== '' ? Number(raw.trim()) : Number.NaN;
  if (!Number.isSafeInteger(n)) return fb;
  return Math.min(limits.maxTokens, Math.max(limits.minTokens, n));
}

/** Unicode scalar count, the same unit as Rust `chars().count()`. */
export function inputCharCount(parts: readonly string[]): number {
  let total = 0;
  for (const part of parts) total += [...part].length;
  return total;
}

export function exceedsInputChars(parts: readonly string[], maxInputChars: number): boolean {
  return inputCharCount(parts) > maxInputChars;
}
