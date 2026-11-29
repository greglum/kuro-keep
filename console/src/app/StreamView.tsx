/**
 * A streamed answer and its honest end state: finished, stopped by the person, ended with an
 * error, or cut off without a terminal event. Text received so far stays visible in every case,
 * with the billing state the server reported.
 */
import type { ComponentChildren } from 'preact';
import { useLayoutEffect, useRef } from 'preact/hooks';
import { billing, count, dollars } from '../lib/format.ts';
import type { StreamState } from '../lib/stream.ts';
import { CopyButton } from '../components/Controls.tsx';

const ending: Record<StreamState['phase'], string> = {
  idle: '',
  streaming: 'Receiving the answer',
  done: 'Finished',
  cancelled: 'Stopped. This is what arrived before you stopped it.',
  error: 'Stopped by an error. This is what arrived first.',
  cut_off: 'The connection ended before the answer finished. This is what arrived.',
};

/** Turn "[2]" into a link to source 2, when the sources are on the page. */
function cite(text: string, sources: number, prefix: string): ComponentChildren {
  if (!sources) return text;
  return text.split(/(\[\d+\])/).map((part, i) => {
    const m = /^\[(\d+)\]$/.exec(part);
    const n = m ? Number(m[1]) : 0;
    return n >= 1 && n <= sources ? (
      <a key={i} class="cite" href={`#${prefix}-${n}`} aria-label={`source ${n}`}>
        {part}
      </a>
    ) : (
      part
    );
  });
}

/** Move focus back to the form only if the disappearing Stop button held it. */
export function StopButton({ onStop, children = 'Stop' }: { onStop: () => void; children?: ComponentChildren }) {
  const ref = useRef<HTMLButtonElement>(null);
  useLayoutEffect(() => {
    const stop = ref.current;
    return () => {
      if (!stop || document.activeElement !== stop) return;
      const form = stop.form;
      // A saved turn may clear its draft and disable its submit button.
      const target =
        form?.querySelector<HTMLElement>('button[type="submit"]:not(:disabled)') ??
        form?.querySelector<HTMLElement>('textarea[required]');
      target?.focus({ preventScroll: true });
    };
  }, []);
  return (
    <button ref={ref} class="button" type="button" onClick={onStop}>
      {children}
    </button>
  );
}

export function StreamView({
  s,
  label,
  sources = 0,
  sourcePrefix = 'src',
  announceStatus = true,
}: {
  s: StreamState;
  label: string;
  sources?: number;
  sourcePrefix?: string;
  announceStatus?: boolean;
}) {
  if (s.phase === 'idle') return null;
  const streaming = s.phase === 'streaming';
  const partial = s.phase !== 'done' && !streaming;
  return (
    <div class="stream">
      <div class="stream-head">
        <p class={`stream-status is-${s.phase}`}>
          {streaming && <span class="pulse" aria-hidden="true" />}
          <span role={announceStatus ? 'status' : undefined}>{ending[s.phase]}</span>
          {streaming && s.text && (
            <span class="dim" aria-hidden="true">
              {' '}
              · {count(s.text.length)} characters
            </span>
          )}
        </p>
        {!streaming && s.text && <CopyButton text={s.text} label="Copy text" />}
      </div>
      <div class={`stream-text${partial ? ' is-partial' : ''}`} role="region" aria-label={label} aria-busy={streaming}>
        {s.text ? (
          cite(s.text, sources, sourcePrefix)
        ) : streaming ? (
          <span class="dim">Waiting for the first words…</span>
        ) : (
          <span class="dim">No text arrived.</span>
        )}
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
          <dd>{s.usage?.state ? billing(s.usage.state) : streaming ? 'Pending' : 'Not reported. Check the request status.'}</dd>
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
          <dd>{s.requestId ? <code>{s.requestId}</code> : <span class="dim">Not assigned yet</span>}</dd>
        </div>
      </dl>
    </div>
  );
}
