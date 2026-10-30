/**
 * Response shapes the console reads. Field names follow the control schema
 * (migrations/0001_control.sql) and docs/ARCHITECTURE.md. Optional fields are ones the console
 * shows when present and leaves out when the server does not send them.
 */

export interface Me {
  principal: { id: string; display_name?: string | null; issuer?: string; subject?: string };
  is_operator: boolean;
  publisher_apps: string[];
  csrf_token: string;
}

export interface App {
  id: string;
  display_name: string;
  enabled: boolean;
  asset_visibility: 'public' | 'protected';
  active_release: string | null;
  release_version: number;
  public_url?: string;
}

export type ReleaseState = 'staged' | 'validated' | 'active' | 'retired' | 'rejected';

/** One upload as `GET /admin/apps/{app}/releases` lists it. Times are Unix seconds. */
export interface Release {
  upload_id: string;
  /** Null only when a rejected archive named no readable release id. */
  release: string | null;
  state: ReleaseState;
  active?: boolean;
  created_at?: number | null;
  validated_at?: number | null;
  retired_at?: number | null;
  reason?: string | null;
  file_count?: number | null;
  unpacked_bytes?: number | null;
  uploaded_by?: string | null;
}

export type ResourceKind = 'sql' | 'vector' | 'model';
export type Operation = 'sql.query' | 'vector.search' | 'model.generate' | 'model.embed';
export const OPERATIONS: Operation[] = ['sql.query', 'vector.search', 'model.generate', 'model.embed'];

/** A credential as the server shows it: the reference and whether it resolves. Never a value. */
export interface CredentialView {
  ref: string;
  set: boolean;
}

export interface Resource {
  id: string;
  kind: ResourceKind;
  display_name: string;
  enabled: boolean;
  current_revision: number;
  capabilities: string[];
  config?: Record<string, unknown>;
  credentials?: Record<string, CredentialView>;
}

export interface Corpus {
  id: string;
  name?: string;
  embedding_model: string;
  model_version: string;
  dimension: number;
  document_count?: number;
}

export interface Principal {
  id: string;
  issuer: string;
  subject: string;
  display_name?: string | null;
  is_operator: boolean;
  last_login_at?: string | null;
}

export type GrantType = 'user_app' | 'app_resource' | 'user_resource' | 'publisher';

export interface Grant {
  type: GrantType;
  principal_id?: string;
  app_id?: string;
  resource_id?: string;
  operation?: Operation;
  granted_at?: string;
}

export interface CorpusGrant {
  principal_id: string;
  resource_id: string;
  corpus_id: string;
  granted_at?: string;
}

export interface RequestRecord {
  id: string;
  at: string;
  app_id?: string | null;
  release?: string | null;
  principal_id?: string | null;
  route?: string;
  status: number;
  latency_ms?: number;
  resource_id?: string | null;
  operation?: string | null;
  billing_state?: string | null;
}

export interface UsageRow {
  app_id: string;
  requests: number;
  input_tokens: number;
  output_tokens: number;
  settled_micros: number;
  reserved_micros: number;
  unresolved_micros: number;
}

export interface Usage {
  period: { start: string; end: string };
  apps: UsageRow[];
}

export interface Budget {
  app_id: string;
  max_requests: number | null;
  max_concurrency: number | null;
  max_tokens: number | null;
  max_cost_micros: number | null;
}

export interface PaidOperation {
  id: string;
  request_id: string;
  app_id: string;
  resource_id: string;
  operation: string;
  state: string;
  reserved_micros: number;
  created_at: string;
}

export interface AuditEvent {
  id: number;
  at: string;
  actor_principal: string | null;
  action: string;
  target_kind: string;
  target_id: string;
  outcome: 'success' | 'refused' | 'failed';
  request_id: string | null;
}

export interface Preview {
  url: string;
  expires_at?: string;
}

/* App mode. */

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
  corpora?: { id: string; name?: string }[];
}

export interface AppInfo {
  app: { id: string; display_name: string };
  release: string | null;
  principal: { id: string; display_name?: string | null } | null;
  csrf_token?: string;
  resources: AppResource[];
}

export interface SqlResult {
  columns: string[];
  rows: unknown[][];
  truncated: boolean;
  request_id?: string;
}

/** One matching chunk with its source document. */
export interface VectorMatch {
  document_id: string;
  title: string;
  source_ref: string;
  chunk: number;
  text: string;
  score: number;
}

export interface VectorResult {
  matches: VectorMatch[];
  request_id?: string;
}
