/**
 * The whole stored definition of one pinned upstream MCP tool, beside its approval control: the
 * title, description, input schema, annotations and full SHA-256, which together are what the hash
 * covers. A change to the schema or annotations alone changes the hash, so the operator can see
 * what Approve would accept. Upstream text renders as plain text only.
 */
import type { McpPinnedTool } from './McpUpstreamTools.tsx';

const pretty = (v: unknown) => JSON.stringify(v, null, 2);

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
      <pre class="code-block">{pretty(t.input_schema)}</pre>
      <p class="small">Annotations</p>
      {t.annotations == null ? <p class="dim">None</p> : <pre class="code-block">{pretty(t.annotations)}</pre>}
    </details>
  );
}
