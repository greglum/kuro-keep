/**
 * The whole stored definition of one pinned upstream MCP tool, beside its approval control: the
 * title, description, input schema, annotations and full SHA-256, which together are what the hash
 * covers. A change to the schema or annotations alone changes the hash, so the operator can see
 * what Approve would accept. Upstream text renders as plain text only.
 *
 * The schema and annotations show the server's own JSON text, because the
 * browser's `JSON.parse` rounds numbers past 2^53 and would show a value the server never stored.
 */
import type { McpPinnedTool } from './McpUpstreamTools.tsx';

export function McpToolDefinition({ t }: { t: McpPinnedTool }) {
  return (
    <details class="disclosure">
      <summary>
        Definition<span class="visually-hidden"> of {t.tool_name}</span>
      </summary>
      <dl class="facts">
        <div>
          <dt>Title</dt>
          <dd>{t.title ?? <span class="dim">None</span>}</dd>
        </div>
        <div>
          <dt>Description</dt>
          <dd>{t.description || <span class="dim">None</span>}</dd>
        </div>
        <div>
          <dt>SHA-256</dt>
          <dd>
            <code>{t.definition_sha256}</code>
          </dd>
        </div>
        {t.approved_sha256 && t.approved_sha256 !== t.definition_sha256 && (
          <div>
            <dt>Approved SHA-256</dt>
            <dd>
              <code>{t.approved_sha256}</code>
            </dd>
          </div>
        )}
      </dl>
      <p class="small">Input schema</p>
      {t.input_schema_json == null ? (
        <p class="dim">Omitted: expanded schema exceeds 64 KiB.</p>
      ) : (
        <pre class="code-block">{t.input_schema_json}</pre>
      )}
      <p class="small">Annotations</p>
      {t.annotations_omitted ? (
        <p class="dim">Omitted: expanded annotations exceed 8 KiB.</p>
      ) : t.annotations_json == null ? (
        <p class="dim">None</p>
      ) : (
        <pre class="code-block">{t.annotations_json}</pre>
      )}
    </details>
  );
}
