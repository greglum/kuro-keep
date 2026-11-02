/**
 * Unresolved paid operations: work that may have reached the provider without a known outcome.
 * Only an operator, with a written reason, can settle one or release it as no charge. The reason
 * goes to the audit log. The form opens in place under the charge it settles.
 */
import { useEffect, useRef, useState } from 'preact/hooks';
import { request, requestAll } from '../lib/api.ts';
import { count, dollars, isoOf, tail, when } from '../lib/format.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { PaidOperation } from '../lib/types.ts';

const REASONS: Record<string, string> = { client_disconnect: 'the client disconnected' };
const reasonText = (r: string) => REASONS[r] ?? r.replace(/_/g, ' ');
import { Section } from '../components/Page.tsx';
import { CopyButton, SubmitButton } from '../components/Controls.tsx';
import { ActionStatus, Announce, Empty, Show } from '../components/State.tsx';

export function UnresolvedPanel() {
  const [list, reload] = useLoad('unresolved', (signal) =>
    requestAll<PaidOperation>('/admin/operations', { signal, query: { state: 'unresolved' } }),
  );
  const [open, setOpen] = useState<string | null>(null);
  const [done, setDone] = useState('');
  // Settled here: hidden at once, so a stale list can never offer them again while it reloads.
  const [gone, setGone] = useState<string[]>([]);
  return (
    <Section title="Unresolved charges" panel={false}>
      <p class="small">
        These were sent to a provider, but the outcome was lost (a restart, a dropped connection, missing usage). Each reserved
        amount counts against its app’s allowance until you check the provider’s records and settle it here.
      </p>
      <Announce text={done} />
      <Show load={list} label="Loading unresolved operations" retry={reload}>
        {(page) => {
          const items = page.items.filter((op) => !gone.includes(op.request_id));
          return items.length === 0 ? (
            <Empty>
              <p>Nothing to reconcile. Every paid operation has a known outcome.</p>
            </Empty>
          ) : (
            <ul class="ops">
              {items.map((op) => {
                // Rows from one app and operation look alike, so each names its request and start time.
                const started = op.reserved_at ?? op.dispatched_at;
                const which = `request ${tail(op.request_id)}${started ? `, started ${when(started)}` : ''}`;
                return (
                  <li key={op.request_id} class="op">
                    <div class="op-head">
                      <div>
                        <p class="op-title">
                          <code>{op.operation}</code> on {op.resource_id}
                        </p>
                        <p class="op-meta">
                          {op.app_id} · request <code title={op.request_id}>{tail(op.request_id)}</code>
                          {started && (
                            <>
                              {' '}
                              · started <time dateTime={isoOf(started)}>{when(started)}</time>
                            </>
                          )}
                          {op.unresolved_reason && <> · {reasonText(op.unresolved_reason)}</>}
                        </p>
                      </div>
                      <p class="op-amount">
                        {op.est_cost_micros != null ? dollars(op.est_cost_micros) : `${count(op.est_tokens ?? 0)} tokens`}
                        <span class="dim"> estimated</span>
                      </p>
                    </div>
                    <div class="form-actions">
                      <button
                        type="button"
                        class={`button button-small${open === op.request_id ? '' : ' button-primary'}`}
                        aria-expanded={open === op.request_id}
                        aria-controls={`rec-${op.request_id}`}
                        onClick={() => setOpen(open === op.request_id ? null : op.request_id)}
                      >
                        {open === op.request_id ? 'Close' : 'Reconcile'}
                        <span class="visually-hidden">
                          {' '}
                          {op.operation} for {op.app_id}, {which}
                        </span>
                      </button>
                      <CopyButton text={op.request_id} label="Copy request ID" detail={tail(op.request_id)} />
                    </div>
                    {open === op.request_id && (
                      <ReconcileForm
                        op={op}
                        onDone={(outcome) => {
                          setOpen(null);
                          setGone((g) => [...g, op.request_id]);
                          setDone(
                            `${op.operation} for ${op.app_id} is ${outcome === 'settled' ? 'settled' : 'released with no charge'}.`,
                          );
                          reload();
                        }}
                      />
                    )}
                  </li>
                );
              })}
            </ul>
          );
        }}
      </Show>
    </Section>
  );
}

type Outcome = 'settled' | 'released_no_charge';

function ReconcileForm({ op, onDone }: { op: PaidOperation; onDone: (outcome: Outcome) => void }) {
  const [outcome, setOutcome] = useState<Outcome>('settled');
  const firstRef = useRef<HTMLInputElement>(null);
  useEffect(() => firstRef.current?.focus(), []);
  const [state, run] = useAction(
    (body: Record<string, unknown>) =>
      request<unknown>(`/admin/operations/${encodeURIComponent(op.request_id)}/reconcile`, { method: 'POST', body }),
    () => onDone(outcome),
  );
  return (
    <form
      id={`rec-${op.request_id}`}
      class="form reconcile"
      onSubmit={(e) => {
        e.preventDefault();
        const f = new FormData(e.currentTarget);
        const body: Record<string, unknown> = { to: outcome, reason: String(f.get('reason') ?? '').trim() };
        if (outcome === 'settled') {
          body['input_tokens'] = Number(f.get('input_tokens'));
          body['output_tokens'] = Number(f.get('output_tokens'));
          const cost = String(f.get('cost') ?? '').trim();
          if (cost !== '') body['cost_micros'] = Math.round(Number(cost) * 1_000_000);
        }
        void run(body);
      }}
    >
      <fieldset class="field">
        <legend>What the provider’s records show</legend>
        <label class="check">
          <input
            ref={firstRef}
            type="radio"
            name="outcome"
            value="settled"
            checked={outcome === 'settled'}
            onChange={() => setOutcome('settled')}
          />
          It was charged
        </label>
        <label class="check">
          <input
            type="radio"
            name="outcome"
            value="released_no_charge"
            checked={outcome === 'released_no_charge'}
            onChange={() => setOutcome('released_no_charge')}
          />
          It was not charged, and I have the proof
        </label>
      </fieldset>
      {outcome === 'settled' && (
        <div class="form-row">
          <label class="field">
            <span>Input tokens</span>
            <input name="input_tokens" type="number" min={0} step={1} required inputMode="numeric" />
          </label>
          <label class="field">
            <span>Output tokens</span>
            <input name="output_tokens" type="number" min={0} step={1} required inputMode="numeric" />
          </label>
          <label class="field">
            <span>Charged, US dollars</span>
            <input
              name="cost"
              type="number"
              min={0}
              step={0.000001}
              inputMode="decimal"
              aria-describedby={`cost-${op.request_id}`}
            />
            <small id={`cost-${op.request_id}`}>Blank to price the tokens at the resource’s rates.</small>
          </label>
        </div>
      )}
      <label class="field">
        <span>Reason</span>
        <textarea name="reason" rows={2} required minLength={10} maxLength={500} />
        <small>What you checked, such as the provider’s usage page and its request ID. It goes in the audit log.</small>
      </label>
      <ActionStatus state={state} pending="Reconciling" />
      <div class="form-actions">
        <SubmitButton busy={state.status === 'pending'}>
          {outcome === 'settled' ? 'Settle charge' : 'Release with no charge'}
        </SubmitButton>
      </div>
    </form>
  );
}
