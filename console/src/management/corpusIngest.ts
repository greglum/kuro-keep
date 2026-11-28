/**
 * Pure helpers for runtime pgvector document ingestion in the Console:
 * retains one Idempotency-Key across retries of an unchanged payload unless the server explicitly
 * indicates that the key itself is expired or conflicted (never clearing on 404/422, which can
 * happen after embedding billing if a corpus disappears or writer verification fails).
 */
import type { ApiError } from '../lib/api.ts';

export interface PendingIngestKey {
  fingerprint: string;
  key: string;
}

/** Return the retained key when `fingerprint` is unchanged, else generate and record a new one. */
export function keyForSubmit(
  current: PendingIngestKey | null,
  fingerprint: string,
  generateKey: () => string,
): PendingIngestKey {
  if (current && current.fingerprint === fingerprint) return current;
  return { fingerprint, key: generateKey() };
}

/** Clear the retained key only when the server explicitly rejects the key itself (`key_expired` or
 * `idempotency_conflict`). All other errors keep the key pinned to the unchanged payload so
 * retrying resumes or deduplicates without a second embedding charge, while editing any form field
 * changes the fingerprint and automatically mints a fresh key. */
export function shouldClearKeyOnError(err: Pick<ApiError, 'code'>): boolean {
  return err.code === 'key_expired' || err.code === 'idempotency_conflict';
}

export interface IngestOutcome {
  corpus?: string;
  document_id?: string;
  chunks?: number;
  visibility?: string;
  duplicate?: boolean;
  resumed?: boolean;
}

export function ingestSuccessMessage(res: IngestOutcome, fallbackCorpus: string, fallbackDoc: string): string {
  const corpus = res.corpus || fallbackCorpus;
  const doc = res.document_id || fallbackDoc;
  if (res.resumed) return `Resumed and saved ${doc} (${res.chunks ?? 0} chunks) into ${corpus} without recharging.`;
  if (res.duplicate) return `Already ingested ${doc} into ${corpus} (no second charge).`;
  return `Ingested ${doc} (${res.chunks ?? 0} chunks) into ${corpus}.`;
}
