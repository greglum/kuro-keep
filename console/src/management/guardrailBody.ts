/**
 * Validation, request builders, and summaries for guardrail policies.
 */
import type { GuardrailAction, GuardrailRule, GuardrailStage, PiiKind } from '../lib/types.ts';

export interface GuardrailDraft {
  id: string;
  display_name: string;
  app_id: string;
  stage: GuardrailStage;
  action: GuardrailAction;
  priority: string;
  piiKinds: PiiKind[];
  promptInjection: boolean;
  regexName: string;
  regexPattern: string;
  regexReplacement: string;
  enableHitLimit: boolean;
  maxHits: string;
  windowMinutes: string;
  lockMinutes: string;
  lockMessage: string;
}

const VALID_ID = /^[a-z0-9][a-z0-9_-]{0,63}$/;

function hasControlChar(value: string): boolean {
  for (let i = 0; i < value.length; i += 1) {
    const c = value.charCodeAt(i);
    if (c <= 0x1f || c === 0x7f) return true;
  }
  return false;
}

function positiveInt(text: string, label: string, max: number): number | string {
  if (!/^\d+$/.test(text.trim())) return `${label} must be a whole number from 1 to ${max}.`;
  const n = Number(text.trim());
  if (!Number.isSafeInteger(n) || n < 1 || n > max) return `${label} must be from 1 to ${max}.`;
  return n;
}

export function buildGuardrailBody(
  draft: GuardrailDraft,
): { ok: true; body: Record<string, unknown> } | { ok: false; error: string } {
  const id = draft.id.trim();
  if (!VALID_ID.test(id)) {
    return { ok: false, error: 'ID must start with a-z or 0-9 and use 1 to 64 lowercase letters, digits, _ or -.' };
  }
  const name = draft.display_name.trim();
  if (!name || name.length > 80 || hasControlChar(name)) {
    return { ok: false, error: 'Display name must be 1 to 80 non-control characters.' };
  }
  if (!/^\d+$/.test(draft.priority.trim())) {
    return { ok: false, error: 'Priority must be a whole number from 0 to 10000.' };
  }
  const priority = Number(draft.priority.trim());
  if (!Number.isSafeInteger(priority) || priority < 0 || priority > 10_000) {
    return { ok: false, error: 'Priority must be from 0 to 10000.' };
  }

  const rules: GuardrailRule[] = [];
  if (draft.piiKinds.length > 0) rules.push({ kind: 'pii', kinds: draft.piiKinds });
  if (draft.promptInjection) rules.push({ kind: 'prompt_injection' });

  const pat = draft.regexPattern;
  if (pat !== '') {
    const rname = draft.regexName.trim() || 'custom';
    if (rname.length > 64 || hasControlChar(rname)) {
      return { ok: false, error: 'Custom regex name must be 1 to 64 non-control characters.' };
    }
    if (pat.length > 512) return { ok: false, error: 'Custom regex pattern must be at most 512 characters.' };
    try {
      void new RegExp(pat);
    } catch {
      return { ok: false, error: 'Custom regex pattern is not valid regular expression syntax.' };
    }
    const repl = draft.regexReplacement;
    if (repl && (repl.length > 128 || hasControlChar(repl))) {
      return { ok: false, error: 'Replacement text must be at most 128 non-control characters.' };
    }
    rules.push({ kind: 'regex', name: rname, pattern: pat, replacement: repl || null });
  }
  if (rules.length === 0) return { ok: false, error: 'Enable at least one rule (PII, injection, or custom regex).' };

  const body: Record<string, unknown> = {
    id,
    display_name: name,
    stage: draft.stage,
    action: draft.action,
    priority,
    enabled: true,
    rules,
  };
  if (draft.app_id) body['app_id'] = draft.app_id;

  if (draft.enableHitLimit) {
    const maxHits = positiveInt(draft.maxHits, 'Max hits', 10_000);
    if (typeof maxHits === 'string') return { ok: false, error: maxHits };
    const win = positiveInt(draft.windowMinutes, 'Window (minutes)', 43_200);
    if (typeof win === 'string') return { ok: false, error: win };
    const lock = positiveInt(draft.lockMinutes, 'Lock duration (minutes)', 43_200);
    if (typeof lock === 'string') return { ok: false, error: lock };
    const msg = draft.lockMessage.trim();
    if (msg.length > 240 || hasControlChar(msg)) {
      return { ok: false, error: 'Lock message must be at most 240 non-control characters.' };
    }
    body['hit_limit'] = {
      max_hits: maxHits,
      window_minutes: win,
      lock_minutes: lock,
      message: msg || null,
    };
  }
  return { ok: true, body };
}

export function summarizeRules(rules: GuardrailRule[]): string {
  return rules
    .map((r) => {
      if (r.kind === 'pii') return `PII (${r.kinds.join(', ')})`;
      if (r.kind === 'prompt_injection') return 'Prompt injection';
      return `Regex: ${r.name}`;
    })
    .join(' + ');
}
