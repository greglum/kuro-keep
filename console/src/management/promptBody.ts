/**
 * Prompt template placeholder detection and payload builders.
 */
import type { PromptVariable } from '../lib/types.ts';
import { hasControlChar, ID_RULE_TEXT, parseBoundedInt, VALID_ID } from '../lib/validate.ts';

const VALID_VAR = /^[A-Za-z_][A-Za-z0-9_]{0,63}$/;

export function extractPlaceholders(template: string): { ok: true; names: string[] } | { ok: false; error: string } {
  const names: string[] = [];
  let cursor = 0;
  while (cursor < template.length) {
    const open = template.indexOf('{{', cursor);
    const closeFirst = template.indexOf('}}', cursor);
    if (open === -1) {
      if (closeFirst !== -1) return { ok: false, error: "Unmatched '}}' in template." };
      break;
    }
    if (closeFirst !== -1 && closeFirst < open) return { ok: false, error: "Unmatched '}}' in template." };
    const close = template.indexOf('}}', open + 2);
    if (close === -1) return { ok: false, error: "Unclosed '{{' in template." };
    const inner = template.slice(open + 2, close);
    if (inner.includes('{{')) return { ok: false, error: "Nested '{{' inside placeholder is invalid." };
    const name = inner.trim();
    if (!VALID_VAR.test(name)) {
      return { ok: false, error: `Invalid variable name '${name}'; use [A-Za-z_][A-Za-z0-9_]*.` };
    }
    if (!names.includes(name)) names.push(name);
    cursor = close + 2;
  }
  return { ok: true, names };
}

export function parseTags(raw: string): { ok: true; tags: string[] } | { ok: false; error: string } {
  const seen = new Set<string>();
  const tags: string[] = [];
  for (const part of raw.split(',')) {
    const t = part.trim();
    if (!t) continue;
    if (t.length > 32 || hasControlChar(t)) {
      return { ok: false, error: 'Each tag must be 1 to 32 non-control characters.' };
    }
    if (!seen.has(t)) {
      seen.add(t);
      tags.push(t);
    }
  }
  if (tags.length > 20) return { ok: false, error: 'At most 20 tags allowed.' };
  return { ok: true, tags };
}

export interface RevisionDraft {
  system_template: string;
  user_template: string;
  default_model: string;
  default_max_tokens: string;
  defaults?: Record<string, string>;
}

export interface PromptDraft extends RevisionDraft {
  id: string;
  display_name: string;
  description: string;
  app_id: string;
  tags: string;
}

export function extractAllPlaceholders(
  system: string,
  user: string,
): { ok: true; names: string[] } | { ok: false; error: string } {
  const sys = extractPlaceholders(system);
  if (!sys.ok) return sys;
  const usr = extractPlaceholders(user);
  if (!usr.ok) return usr;
  const names = [...sys.names];
  for (const n of usr.names) if (!names.includes(n)) names.push(n);
  return { ok: true, names };
}

export function buildRevisionBody(
  draft: RevisionDraft,
): { ok: true; body: Record<string, unknown>; placeholders: string[] } | { ok: false; error: string } {
  if (!draft.system_template.trim() && !draft.user_template.trim()) {
    return { ok: false, error: 'Enter a system template or user template.' };
  }
  const merged = extractAllPlaceholders(draft.system_template, draft.user_template);
  if (!merged.ok) return merged;
  const placeholders = merged.names;

  const defaults = draft.defaults ?? {};
  const variables: PromptVariable[] = placeholders.map((name) => {
    const def = defaults[name] ?? '';
    return def !== '' ? { name, required: false, default: def } : { name, required: true };
  });

  const body: Record<string, unknown> = {
    system_template: draft.system_template,
    user_template: draft.user_template,
    variables,
  };
  const model = draft.default_model.trim();
  if (model) {
    if (!VALID_ID.test(model)) return { ok: false, error: 'Default model must be a valid resource ID.' };
    body['default_model'] = model;
  }
  const toksText = draft.default_max_tokens.trim();
  if (toksText) {
    const n = parseBoundedInt(toksText, 'Default max tokens', 1, Number.MAX_SAFE_INTEGER);
    if (typeof n === 'string') return { ok: false, error: n };
    body['default_max_tokens'] = n;
  }
  return { ok: true, body, placeholders };
}

export function buildPromptBody(
  draft: PromptDraft,
): { ok: true; body: Record<string, unknown> } | { ok: false; error: string } {
  const id = draft.id.trim();
  if (!VALID_ID.test(id)) {
    return { ok: false, error: ID_RULE_TEXT };
  }
  const name = draft.display_name.trim();
  if (!name || name.length > 80 || hasControlChar(name)) {
    return { ok: false, error: 'Display name must be 1 to 80 non-control characters.' };
  }
  const desc = draft.description.trim();
  if (desc.length > 500 || hasControlChar(desc)) {
    return { ok: false, error: 'Description must be at most 500 non-control characters.' };
  }
  const parsedTags = parseTags(draft.tags);
  if (!parsedTags.ok) return parsedTags;
  const rev = buildRevisionBody(draft);
  if (!rev.ok) return rev;

  const body: Record<string, unknown> = {
    id,
    display_name: name,
    description: desc,
    tags: parsedTags.tags,
    enabled: true,
    ...rev.body,
  };
  if (draft.app_id) body['app_id'] = draft.app_id;
  return { ok: true, body };
}
