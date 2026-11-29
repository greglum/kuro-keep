/**
 * Pure line-diff and metadata comparison for immutable prompt revisions.
 */
import type { PromptRevision, PromptVariable } from '../lib/types.ts';

export interface DiffLine {
  kind: 'equal' | 'added' | 'removed';
  text: string;
  baseLine: number | null;
  compareLine: number | null;
}

export interface FieldDiff {
  lines: DiffLine[];
  added: number;
  removed: number;
  unchanged: boolean;
  truncated: boolean;
}

export interface MetadataChange {
  field: string;
  from: string;
  to: string;
}

export interface RevisionDiff {
  baseVersion: number;
  compareVersion: number;
  system: FieldDiff;
  user: FieldDiff;
  metadata: MetadataChange[];
  hasChanges: boolean;
}

export type DiffDisplayItem =
  | { kind: 'line'; line: DiffLine }
  | { kind: 'skipped'; count: number };

const DEFAULT_MAX_LCS_CELLS = 160_000;

function splitLines(text: string): string[] {
  return text === '' ? [] : text.split('\n');
}

function normalizedVarKey(v: PromptVariable): [string, boolean, string | null, string | null] {
  return [v.name, v.required, v.default ?? null, v.description ?? null];
}

function variablesEqual(a: readonly PromptVariable[], b: readonly PromptVariable[]): boolean {
  if (a.length !== b.length) return false;
  const sa = a.toSorted((x, y) => x.name.localeCompare(y.name));
  const sb = b.toSorted((x, y) => x.name.localeCompare(y.name));
  for (let i = 0; i < sa.length; i += 1) {
    const va = sa[i];
    const vb = sb[i];
    if (!va || !vb) return false;
    const ka = normalizedVarKey(va);
    const kb = normalizedVarKey(vb);
    if (ka[0] !== kb[0] || ka[1] !== kb[1] || ka[2] !== kb[2] || ka[3] !== kb[3]) return false;
  }
  return true;
}

function formatVar(v: PromptVariable): string {
  const parts: string[] = [v.required ? 'required' : 'optional'];
  if (v.default !== undefined && v.default !== null) {
    parts.push(`default: ${JSON.stringify(v.default)}`);
  }
  if (v.description !== undefined && v.description !== null) {
    parts.push(`description: ${JSON.stringify(v.description)}`);
  }
  return `${v.name} (${parts.join(', ')})`;
}

function formatVars(vars: readonly PromptVariable[]): string {
  if (vars.length === 0) return 'None';
  return vars
    .toSorted((a, b) => a.name.localeCompare(b.name))
    .map(formatVar)
    .join(', ');
}

/**
 * Compute a line-by-line diff between two strings.
 * Trims common prefix/suffix in linear time, then runs exact LCS up to `maxCells`
 * (falling back to a removed-then-added middle block when the middle exceeds `maxCells`).
 */
export function diffLines(baseText: string, compareText: string, maxCells = DEFAULT_MAX_LCS_CELLS): FieldDiff {
  const a = splitLines(baseText);
  const b = splitLines(compareText);
  if (a.length === 0 && b.length === 0) {
    return { lines: [], added: 0, removed: 0, unchanged: true, truncated: false };
  }

  let start = 0;
  while (start < a.length && start < b.length && a[start] === b[start]) {
    start += 1;
  }

  let endA = a.length;
  let endB = b.length;
  while (endA > start && endB > start && a[endA - 1] === b[endB - 1]) {
    endA -= 1;
    endB -= 1;
  }

  const lines: DiffLine[] = [];
  for (let i = 0; i < start; i += 1) {
    lines.push({ kind: 'equal', text: a[i] ?? '', baseLine: i + 1, compareLine: i + 1 });
  }

  const midA = a.slice(start, endA);
  const midB = b.slice(start, endB);
  let added = 0;
  let removed = 0;
  let truncated = false;

  if (midA.length === 0) {
    for (let j = 0; j < midB.length; j += 1) {
      lines.push({ kind: 'added', text: midB[j] ?? '', baseLine: null, compareLine: start + j + 1 });
      added += 1;
    }
  } else if (midB.length === 0) {
    for (let i = 0; i < midA.length; i += 1) {
      lines.push({ kind: 'removed', text: midA[i] ?? '', baseLine: start + i + 1, compareLine: null });
      removed += 1;
    }
  } else if (midA.length * midB.length > maxCells) {
    truncated = true;
    for (let i = 0; i < midA.length; i += 1) {
      lines.push({ kind: 'removed', text: midA[i] ?? '', baseLine: start + i + 1, compareLine: null });
      removed += 1;
    }
    for (let j = 0; j < midB.length; j += 1) {
      lines.push({ kind: 'added', text: midB[j] ?? '', baseLine: null, compareLine: start + j + 1 });
      added += 1;
    }
  } else {
    const m = midA.length;
    const n = midB.length;
    const stride = n + 1;
    const dp = new Int32Array((m + 1) * stride);
    for (let i = m - 1; i >= 0; i -= 1) {
      const row = i * stride;
      const nextRow = (i + 1) * stride;
      for (let j = n - 1; j >= 0; j -= 1) {
        if (midA[i] === midB[j]) {
          dp[row + j] = (dp[nextRow + j + 1] ?? 0) + 1;
        } else {
          const down = dp[nextRow + j] ?? 0;
          const right = dp[row + j + 1] ?? 0;
          dp[row + j] = down >= right ? down : right;
        }
      }
    }

    let i = 0;
    let j = 0;
    while (i < m && j < n) {
      if (midA[i] === midB[j]) {
        lines.push({ kind: 'equal', text: midA[i] ?? '', baseLine: start + i + 1, compareLine: start + j + 1 });
        i += 1;
        j += 1;
      } else if ((dp[(i + 1) * stride + j] ?? 0) >= (dp[i * stride + j + 1] ?? 0)) {
        lines.push({ kind: 'removed', text: midA[i] ?? '', baseLine: start + i + 1, compareLine: null });
        removed += 1;
        i += 1;
      } else {
        lines.push({ kind: 'added', text: midB[j] ?? '', baseLine: null, compareLine: start + j + 1 });
        added += 1;
        j += 1;
      }
    }
    while (i < m) {
      lines.push({ kind: 'removed', text: midA[i] ?? '', baseLine: start + i + 1, compareLine: null });
      removed += 1;
      i += 1;
    }
    while (j < n) {
      lines.push({ kind: 'added', text: midB[j] ?? '', baseLine: null, compareLine: start + j + 1 });
      added += 1;
      j += 1;
    }
  }

  for (let k = 0; k < a.length - endA; k += 1) {
    lines.push({ kind: 'equal', text: a[endA + k] ?? '', baseLine: endA + k + 1, compareLine: endB + k + 1 });
  }

  return { lines, added, removed, unchanged: added === 0 && removed === 0, truncated };
}

/** Compare two immutable prompt revisions across templates and defaults. */
export function diffRevisions(base: PromptRevision, compare: PromptRevision): RevisionDiff {
  const system = diffLines(base.system_template, compare.system_template);
  const user = diffLines(base.user_template, compare.user_template);
  const metadata: MetadataChange[] = [];

  const baseModel = base.default_model ?? 'Caller';
  const compareModel = compare.default_model ?? 'Caller';
  if (baseModel !== compareModel) {
    metadata.push({ field: 'Default model', from: baseModel, to: compareModel });
  }

  const baseTokens = base.default_max_tokens != null ? String(base.default_max_tokens) : 'Caller';
  const compareTokens = compare.default_max_tokens != null ? String(compare.default_max_tokens) : 'Caller';
  if (baseTokens !== compareTokens) {
    metadata.push({ field: 'Default max tokens', from: baseTokens, to: compareTokens });
  }

  if (!variablesEqual(base.variables, compare.variables)) {
    metadata.push({
      field: 'Variables',
      from: formatVars(base.variables),
      to: formatVars(compare.variables),
    });
  }

  return {
    baseVersion: base.version,
    compareVersion: compare.version,
    system,
    user,
    metadata,
    hasChanges: !system.unchanged || !user.unchanged || metadata.length > 0,
  };
}

/**
 * Collapse long runs of unchanged context lines while keeping `context` lines around every edit.
 */
export function collapseContext(lines: readonly DiffLine[], context = 3): DiffDisplayItem[] {
  if (lines.length === 0) return [];
  const keep = new Uint8Array(lines.length);
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i];
    if (line && line.kind !== 'equal') {
      const from = Math.max(0, i - context);
      const to = Math.min(lines.length - 1, i + context);
      for (let k = from; k <= to; k += 1) keep[k] = 1;
    }
  }
  const out: DiffDisplayItem[] = [];
  let i = 0;
  while (i < lines.length) {
    if (keep[i] === 1) {
      const line = lines[i];
      if (line) out.push({ kind: 'line', line });
      i += 1;
    } else {
      let end = i;
      while (end < lines.length && keep[end] === 0) end += 1;
      const count = end - i;
      if (count === 1) {
        const line = lines[i];
        if (line) out.push({ kind: 'line', line });
      } else {
        out.push({ kind: 'skipped', count });
      }
      i = end;
    }
  }
  return out;
}

/**
 * Return the default `(baseVersion, compareVersion)` pair (previous -> latest) for a revision list
 * sorted newest-first, or `null` when fewer than two revisions exist.
 */
export function defaultComparisonPair(revisions: readonly PromptRevision[]): [number, number] | null {
  const sorted = revisions.toSorted((a, b) => b.version - a.version);
  const [latest, previous] = sorted;
  if (!latest || !previous) return null;
  return [previous.version, latest.version];
}

/**
 * Keep valid user-selected revision numbers when present in `revisions`, otherwise reset to the
 * default previous-vs-latest pair.
 */
export function reconcileComparisonPair(
  revisions: readonly PromptRevision[],
  current: [number, number] | null,
): [number, number] | null {
  const fallback = defaultComparisonPair(revisions);
  if (!fallback) return null;
  if (!current) return fallback;
  const versions = new Set(revisions.map((r) => r.version));
  if (versions.has(current[0]) && versions.has(current[1])) return current;
  return fallback;
}
