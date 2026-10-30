/**
 * A streamed answer and its honest end state: finished, stopped by the person, ended with an
 * error, or cut off without a terminal event. Text received so far stays visible in every case,
 * with the billing state the server reported.
 */
import { billing, count, dollars } from '../lib/format.ts';
import type { StreamState } from '../lib/stream.ts';

const ending: Record<StreamState['phase'], string> = {
  idle: '',
  streaming: 'Streaming the answer…',
  done: 'Finished.',
  cancelled: 'Stopped. The text below is what arrived before you stopped it.',
  error: 'The answer stopped with an error. The text below is what arrived first.',
  cut_off: 'The connection ended before the answer finished. The text below is what arrived.',
};

export function StreamView({ s, label }: { s: StreamState; label: string }) {
  if (s.phase === 'idle') return null;
  const partial = s.phase !== 'done' && s.phase !== 'streaming';
  return (
    <div class="stream">
      <p class={`stream-status ${partial ? 'is-partial' : ''}`} role="status">
        {ending[s.phase]}
      </p>
      <div class="stream-text" aria-label={label} aria-live="polite" aria-busy={s.phase === 'streaming'}>
        {s.text || (s.phase === 'streaming' ? '' : <span class="dim">No text arrived.</span>)}
      </div>
      {s.error && (
        <div class="notice notice-error">
          <p class="notice-title">{s.error.message}</p>
          {s.error.code && (
            <p class="notice-meta">
              Code <code>{s.error.code}</code>
            </p>
          )}
        </div>
      )}
      <dl class="facts facts-inline">
        <div>
          <dt>Billing</dt>
          <dd>
            {s.usage?.billing_state
              ? billing(s.usage.billing_state)
              : s.phase === 'streaming'
                ? 'Pending'
                : 'Not reported. Check the request status.'}
          </dd>
        </div>
        {s.usage && (
          <div>
            <dt>Tokens</dt>
            <dd>
              {count(s.usage.input_tokens ?? 0)} in, {count(s.usage.output_tokens ?? 0)} out
              {s.usage.cost_micros != null && `, ${dollars(s.usage.cost_micros)}`}
            </dd>
          </div>
        )}
        {s.model && (
          <div>
            <dt>Model</dt>
            <dd>
              <code>{s.model}</code>
            </dd>
          </div>
        )}
        <div>
          <dt>Request</dt>
          <dd>{s.requestId ? <code>{s.requestId}</code> : <span class="dim">Not assigned</span>}</dd>
        </div>
      </dl>
    </div>
  );
}
