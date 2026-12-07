/** Shared app-mode API types re-exported by `./types.ts` to keep source files well below size limits. */
import type { StreamUsage } from './stream.ts';

export type ResourceKind = 'sql' | 'vector' | 'model';
export type Operation = 'sql.query' | 'vector.search' | 'search.query' | 'model.generate' | 'model.embed' | 'model.decide';

/** What an app sees of a decision contract: the kind, and the labels for a label decision. */
export type AppDecideOutput = { kind: 'label'; labels: string[] } | { kind: 'score' } | { kind: 'json' };

export interface SqlParam {
  name: string;
  type: 'text' | 'int' | 'bool' | 'date';
  required?: boolean;
}

export interface SqlOperation {
  name: string;
  description?: string;
  params: SqlParam[];
}

export interface AppResource {
  id: string;
  kind: ResourceKind;
  display_name: string;
  operations: Operation[];
  sql_operations?: SqlOperation[];
  corpora?: AppCorpus[];
  /** The output kind of a decision model (labels too), sent with `model.decide`. */
  decide_output?: AppDecideOutput;
  /** Granted operation limits from `GET /_mw/api/v1/app`, when the server sends them. */
  capabilities?: {
    'model.generate'?: {
      options?: { max_tokens?: { minimum?: number; maximum?: number } };
      max_input_chars?: number;
    };
    'model.decide'?: {
      max_input_chars?: number;
    };
  };
}

/** A filter field a corpus declares: its type and the ops it takes. */
export interface FilterField {
  type: 'string' | 'number' | 'integer' | 'bool';
  ops: string[];
}

export interface AppCorpus {
  id: string;
  name?: string;
  filters?: Record<string, FilterField>;
}

export interface AppInfo {
  app: { id: string; display_name: string; store_threads?: boolean };
  release: string | null;
  principal: { id: string; display_name?: string | null } | null;
  csrf_token?: string;
  stored_thread_count?: number;
  resources: AppResource[];
}

export interface ThreadSummary {
  id: string;
  title: string;
  default_model: string | null;
  has_system_prompt?: boolean;
  message_count: number;
  active_turn?: boolean;
  created_at: string;
  updated_at: string;
}

export interface ThreadMessage {
  id: string;
  parent_id: string | null;
  seq: number;
  role: 'user' | 'assistant';
  content: string;
  request_id: string | null;
  resource_id: string | null;
  finish_reason: string | null;
  input_tokens: number | null;
  output_tokens: number | null;
  created_at: string;
}

export interface ThreadDetail {
  id: string;
  title: string;
  system_prompt: string | null;
  default_model: string | null;
  active_turn?: boolean;
  created_at: string;
  updated_at: string;
  messages: ThreadMessage[];
}

export interface SqlResult {
  columns: string[];
  rows: unknown[][];
  truncated: boolean;
  request_id?: string;
}

/** One matching chunk with its source document. Stores keep no chunk number. */
export interface VectorMatch {
  document_id: string;
  title: string;
  source_ref: string;
  chunk: number | null;
  text: string;
  score: number;
}

/** How the matches were ranked: the store and which way its scores point. */
export interface SearchTrace {
  tier: string;
  adapter: string;
  score_order: 'higher_is_better' | 'lower_is_better' | 'unknown';
}

export interface VectorResult {
  matches: VectorMatch[];
  request_id?: string;
  trace?: SearchTrace;
}

/** One `search.query` result (`crates/resources/src/search/mod.rs`). */
export interface SearchResultItem {
  text: string;
  source: { document_id: string; title: string | null; uri: string | null; chunk: number | null };
  score: number;
  metadata: Record<string, string | number | boolean>;
}

export interface SearchQueryResult {
  request_id?: string;
  results: SearchResultItem[];
  trace: SearchTrace;
}

/** A decision: a label (string), a score (number in [0, 1]) or JSON matching the resource's schema. */
export interface DecideResult {
  request_id: string;
  result: unknown;
  usage: StreamUsage;
}
