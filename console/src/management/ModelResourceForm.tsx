/**
 * Create a model resource or a new revision of one. It uses a connection (offered only when the
 * connection serves every checked capability) or inline settings. With a connection the saved
 * config carries no provider, region or endpoint: those live on the connection. Pricing follows
 * the server's rule (`pricingRule.ts`): required unless the connection is an OpenAI-compatible one
 * that allows private networks, sends no key and reaches only private addresses; always required
 * for inline Bedrock. For a host name the server decides on save, and its refusal shows as is.
 */
import { useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction } from '../lib/hooks.ts';
import { href } from '../lib/router.ts';
import type { Connection, Resource } from '../lib/types.ts';
import { ActionStatus, FieldError, fieldError, fieldProps } from '../components/State.tsx';
import { presetOf, supports } from './connectionPresets.ts';
import { modelSettings } from './catalog.ts';
import { pricingRule, type PricingRule } from './pricingRule.ts';
import { DecideFields } from './DecideFields.tsx';
import { buildOutput, draftOf } from './decideContract.ts';
import { SubmitButton } from '../components/Controls.tsx';

type Cap = 'model.generate' | 'model.embed' | 'model.decide';
const CAPS: { id: Cap; label: string }[] = [
  { id: 'model.generate', label: 'Generate text' },
  { id: 'model.embed', label: 'Embeddings' },
  { id: 'model.decide', label: 'Decisions' },
];

const text = (f: FormData, name: string) => String(f.get(name) ?? '').trim();
/** USD per million tokens to micro-dollars per million tokens. */
const micros = (usd: string) => Math.round(Number(usd) * 1_000_000);
const usd = (m: number | undefined) => (m == null ? '' : String(m / 1_000_000));

/** Why pricing is required or not, shown above the price fields. */
const PRICING_NOTE: Record<PricingRule, string> = {
  required:
    'Required because this connection sends a key, reaches a public address or goes to a paid provider. Only an OpenAI-compatible connection to a private address without a key may serve unpriced models.',
  server:
    'This connection names its server by host name. When you save, the server looks it up: if it resolves only to private addresses, pricing is optional; if not, the save is refused with the reason.',
  optional: 'Optional: this connection reaches a private address without a key.',
};

/** The connection list failed to load: say so, with a way to load it again. */
export function ConnectionsFailed({ retry }: { retry: () => void }) {
  return (
    <div class="notice notice-warn">
      <p class="notice-title">Connections did not load</p>
      <p>Providers and connection choices show once they load.</p>
      <button type="button" class="button button-small" onClick={retry}>
        Retry
      </button>
    </div>
  );
}

export function ModelResourceForm({
  capability,
  connections,
  retryConnections,
  existing,
  onDone,
  onCancel,
}: {
  /** The group's capability, checked when creating. */
  capability: string;
  connections: Connection[];
  /** Set when the connection list did not load. */
  retryConnections?: () => void;
  existing?: Resource;
  onDone: (revision: number) => void;
  onCancel?: () => void;
}) {
  const m = modelSettings(existing);
  const [caps, setCaps] = useState<Cap[]>(
    existing ? CAPS.map((c) => c.id).filter((c) => existing.capabilities.includes(c)) : [capability as Cap],
  );
  const [source, setSource] = useState<'connection' | 'inline'>(existing && !m.connection ? 'inline' : 'connection');
  const [connId, setConnId] = useState(m.connection ?? '');
  const [provider, setProvider] = useState<'bedrock' | 'http_fixture'>(m.provider ?? 'bedrock');
  const [problem, setProblem] = useState('');
  const [decide, setDecide] = useState(() => draftOf(m.decide?.output));
  const [tried, setTried] = useState(false);
  const [state, run] = useAction(
    (body: Record<string, unknown>) => {
      const path = existing ? `/admin/resources/${encodeURIComponent(existing.id)}/revisions` : '/admin/resources';
      return request<Resource>(path, { method: 'POST', body });
    },
    (r) => onDone(r.current_revision),
  );
  const formId = existing ? `mrev-${existing.id}` : `mnew-${capability}`;
  const usable = connections.filter((c) => caps.every((cap) => supports(c, cap)));
  const chosen = usable.find((c) => c.id === connId);
  const rule: PricingRule | null =
    source === 'inline' ? (provider === 'bedrock' ? 'required' : null) : chosen ? pricingRule(chosen) : null;
  const needsPricing = rule === 'required';

  const toggleCap = (cap: Cap, on: boolean) => setCaps(on ? [...caps, cap] : caps.filter((c) => c !== cap));

  const submit = (form: HTMLFormElement) => {
    const f = new FormData(form);
    const fail = (msg: string) => setProblem(msg);
    setTried(true);
    if (caps.length === 0) return fail('Choose at least one capability.');
    const config: Record<string, unknown> = {};
    if (source === 'connection') {
      if (!chosen) return fail('Choose a connection that serves the checked capabilities.');
      config['connection'] = chosen.id;
    } else {
      config['provider'] = provider;
      if (provider === 'bedrock') config['region'] = text(f, 'region');
      else config['endpoint'] = text(f, 'endpoint');
    }
    if (caps.includes('model.generate')) config['generate'] = { model: text(f, 'generate_model') };
    if (caps.includes('model.embed'))
      config['embed'] = {
        model: text(f, 'embed_model'),
        version: text(f, 'embed_version'),
        dimensions: Number(text(f, 'embed_dimensions')),
      };
    if (caps.includes('model.decide')) {
      const built = buildOutput(decide);
      if (built.error) return fail(built.error);
      const cap = text(f, 'decide_max_tokens');
      config['decide'] = { model: text(f, 'decide_model'), ...(cap ? { max_tokens: Number(cap) } : {}), output: built.output };
    }
    const input = text(f, 'price_in');
    const output = text(f, 'price_out');
    if (input || output) {
      if (!input || !output) return fail('Pricing needs both the input and the output price.');
      config['pricing'] = { input_micros_per_mtok: micros(input), output_micros_per_mtok: micros(output) };
    } else if (needsPricing)
      return fail(
        source === 'inline'
          ? 'An inline Bedrock resource needs pricing.'
          : 'This connection sends a key, reaches a public address or goes to a paid provider, so the resource needs pricing.',
      );
    const timeout = text(f, 'timeout_secs');
    if (timeout) config['timeout_secs'] = Number(timeout);
    setProblem('');
    void run(
      existing
        ? { config, expected_revision: existing.current_revision }
        : { id: text(f, 'id'), kind: 'model', display_name: text(f, 'display_name'), config },
    );
  };

  return (
    <form
      class="form"
      aria-describedby={problem ? `${formId}-problem` : undefined}
      onSubmit={(e) => {
        e.preventDefault();
        submit(e.currentTarget);
      }}
    >
      {!existing && (
        <div class="form-row">
          <label class="field">
            <span>Resource ID</span>
            <input
              name="id"
              required
              pattern="[a-z][a-z0-9\-]{1,39}"
              autocomplete="off"
              spellcheck={false}
              {...fieldProps(fieldError(state, 'id'), `${formId}-id-error`)}
            />
            <FieldError id={`${formId}-id-error`} message={fieldError(state, 'id')} />
          </label>
          <label class="field">
            <span>Name</span>
            <input name="display_name" required autocomplete="off" />
          </label>
        </div>
      )}
      <fieldset class="field">
        <legend>Capabilities</legend>
        {CAPS.map((c) => (
          <label key={c.id} class="check">
            <input type="checkbox" checked={caps.includes(c.id)} onChange={(e) => toggleCap(c.id, e.currentTarget.checked)} />
            <span>
              {c.label} <code class="dim">{c.id}</code>
            </span>
          </label>
        ))}
      </fieldset>
      <fieldset class="field">
        <legend>Reached through</legend>
        <label class="check">
          <input type="radio" name="source" checked={source === 'connection'} onChange={() => setSource('connection')} />
          <span>A connection</span>
        </label>
        <label class="check">
          <input type="radio" name="source" checked={source === 'inline'} onChange={() => setSource('inline')} />
          <span>Inline settings</span>
        </label>
      </fieldset>
      {source === 'connection' ? (
        retryConnections ? (
          <ConnectionsFailed retry={retryConnections} />
        ) : usable.length === 0 ? (
          <p class="small">
            No connection serves {caps.join(' and ') || 'these capabilities'}.{' '}
            <a href={href('resources', 'connections')}>Add a connection</a> first.
          </p>
        ) : (
          <label class="field">
            <span>Connection</span>
            <select name="connection" value={chosen ? connId : ''} onChange={(e) => setConnId(e.currentTarget.value)} required>
              <option value="">Choose a connection</option>
              {usable.map((c) => (
                <option key={c.id} value={c.id}>
                  {c.display_name} ({presetOf(c).label}){c.enabled ? '' : ', disabled'}
                </option>
              ))}
            </select>
            <small>Endpoint, region and key come from the connection.</small>
          </label>
        )
      ) : (
        <div class="form-row">
          <label class="field">
            <span>Provider</span>
            <select value={provider} onChange={(e) => setProvider(e.currentTarget.value as 'bedrock' | 'http_fixture')}>
              <option value="bedrock">Amazon Bedrock</option>
              <option value="http_fixture">Test fixture</option>
            </select>
          </label>
          {provider === 'bedrock' ? (
            <label class="field">
              <span>Region</span>
              <input name="region" required autocomplete="off" spellcheck={false} defaultValue={m.region ?? ''} />
            </label>
          ) : (
            <label class="field">
              <span>Endpoint</span>
              <input name="endpoint" type="url" required autocomplete="off" spellcheck={false} defaultValue={m.endpoint ?? ''} />
            </label>
          )}
        </div>
      )}
      {caps.includes('model.generate') && (
        <label class="field">
          <span>Language model</span>
          <input name="generate_model" required autocomplete="off" spellcheck={false} defaultValue={m.generate?.model ?? ''} />
          <small>The provider’s model name or ID.</small>
        </label>
      )}
      {caps.includes('model.embed') && (
        <div class="form-row">
          <label class="field">
            <span>Embedding model</span>
            <input name="embed_model" required autocomplete="off" spellcheck={false} defaultValue={m.embed?.model ?? ''} />
          </label>
          <label class="field">
            <span>Model version</span>
            <input name="embed_version" required autocomplete="off" spellcheck={false} defaultValue={m.embed?.version ?? ''} />
          </label>
          <label class="field">
            <span>Dimensions</span>
            <input
              name="embed_dimensions"
              type="number"
              required
              min={1}
              max={16000}
              inputMode="numeric"
              defaultValue={m.embed ? String(m.embed.dimensions) : ''}
            />
          </label>
        </div>
      )}
      {caps.includes('model.decide') && (
        <DecideFields
          formId={formId}
          draft={decide}
          onChange={setDecide}
          model={m.decide?.model ?? ''}
          maxTokens={m.decide?.max_tokens}
          submitted={tried}
        />
      )}
      <fieldset class="field" aria-describedby={rule ? `${formId}-pricing` : undefined}>
        <legend>Pricing, USD per million tokens{rule === 'required' || rule === 'server' ? '' : ' (optional)'}</legend>
        {rule && (
          <p class="small" id={`${formId}-pricing`}>
            {source === 'inline' ? 'Required: Bedrock is a paid service.' : PRICING_NOTE[rule]} Calls are charged to each app’s
            allowance at these prices.
          </p>
        )}
        <div class="form-row">
          <label class="field">
            <span>Input</span>
            <input
              name="price_in"
              type="number"
              min={0}
              step="any"
              inputMode="decimal"
              required={needsPricing}
              defaultValue={usd(m.pricing?.input_micros_per_mtok)}
            />
          </label>
          <label class="field">
            <span>Output</span>
            <input
              name="price_out"
              type="number"
              min={0}
              step="any"
              inputMode="decimal"
              required={needsPricing}
              defaultValue={usd(m.pricing?.output_micros_per_mtok)}
            />
          </label>
        </div>
      </fieldset>
      <label class="field field-narrow">
        <span>Timeout in seconds (optional)</span>
        <input
          name="timeout_secs"
          type="number"
          min={1}
          inputMode="numeric"
          defaultValue={m.timeout_secs ? String(m.timeout_secs) : ''}
        />
        <small>Capped by the server’s own limit.</small>
      </label>
      {problem && (
        <p id={`${formId}-problem`} class="field-error" role="alert">
          {problem}
        </p>
      )}
      <ActionStatus
        state={state}
        inline={existing ? [] : ['id']}
        pending="Saving"
        success={(r) => <p>Saved revision {r.current_revision}.</p>}
      />
      <div class="form-actions">
        <SubmitButton busy={state.status === 'pending'}>{existing ? 'Save revision' : 'Add model'}</SubmitButton>
        {onCancel && (
          <button type="button" class="button" onClick={onCancel}>
            Cancel
          </button>
        )}
      </div>
    </form>
  );
}
