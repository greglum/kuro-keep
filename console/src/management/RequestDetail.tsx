import { useEffect, useRef } from 'preact/hooks';
import { Time } from '../components/Controls.tsx';
import { Section } from '../components/Page.tsx';
import { Show } from '../components/State.tsx';
import { DataTable } from '../components/Table.tsx';
import { billing, count } from '../lib/format.ts';
import { useLoad } from '../lib/hooks.ts';
import { href } from '../lib/router.ts';
import type { LedgerDetail } from '../lib/types.ts';
import { safeExactDollars } from './accountingBody.ts';
import { formatRequestOutcome } from './recordFilters.ts';
import { loadRequestDetail, requestDetailHref } from './requestDiagnostics.ts';

export function RequestLookup({ id }: { id?: string | undefined }) {
  const inputRef = useRef<HTMLInputElement>(null);
  useEffect(() => {
    if (!inputRef.current) return;
    inputRef.current.value = id ?? '';
    inputRef.current.setCustomValidity('');
  }, [id]);
  return (
    <form
      class="form"
      role="search"
      aria-label="Look up request"
      onSubmit={(e) => {
        e.preventDefault();
        const field = inputRef.current;
        if (!field) return;
        if (!field.value.trim()) {
          field.setCustomValidity('Enter a request ID.');
          field.reportValidity();
          return;
        }
        location.hash = requestDetailHref(field.value);
      }}
    >
      <label class="field">
        <span>Request ID</span>
        <input
          ref={inputRef}
          defaultValue={id ?? ''}
          required
          autoComplete="off"
          spellcheck={false}
          onInput={(e) => e.currentTarget.setCustomValidity('')}
        />
      </label>
      <div class="form-actions">
        <button type="submit" class="button button-small">Look up request</button>
      </div>
    </form>
  );
}

const money = (value: number) => safeExactDollars(value, 'Amount too large to display');

function Ledger({ ledger, id }: { ledger: LedgerDetail; id: string }) {
  return (
    <>
      <strong>{billing(ledger.state) || ledger.state}</strong>
      {ledger.unresolved_reason && <div>{ledger.unresolved_reason.replace(/_/g, ' ')}</div>}
      <div>
        Estimated {count(ledger.est_tokens)} tokens
        {ledger.est_cost_micros !== null && ` · ${money(ledger.est_cost_micros)}`}
      </div>
      {(ledger.input_tokens !== null || ledger.output_tokens !== null) && (
        <div>Settled {count(ledger.input_tokens ?? 0)} input / {count(ledger.output_tokens ?? 0)} output tokens</div>
      )}
      {ledger.cost_micros !== null && <div>Charged {money(ledger.cost_micros)}</div>}
      <a href={href('operations', 'audit', 'paid_operation', id)}>Billing audit</a>
    </>
  );
}

export function RequestDetail({ id }: { id: string }) {
  const [load, reload] = useLoad(id, (signal) => loadRequestDetail(id, signal));
  useEffect(() => {
    document.getElementById('s-request-details')?.focus({ preventScroll: true });
  }, [id]);
  return (
    <Section title="Request details" panel={false} aside={<a href={href('operations', 'requests')}>All requests</a>}>
      <Show load={load} label="Loading request details" retry={reload}>
        {(detail) => (
          <>
            <dl class="facts">
              <div>
                <dt>Root request</dt>
                <dd><code>{detail.root_request_id}</code></dd>
              </div>
              <div>
                <dt>Model route</dt>
                <dd>{detail.route_id ? <code>{detail.route_id}</code> : 'Unavailable'}</dd>
              </div>
            </dl>
            {!detail.attempt_history_available && <p class="small dim">Linked attempt history is unavailable for this request.</p>}
            <DataTable
              label="Request attempts in chronological order"
              rows={detail.attempts}
              rowKey={(a) => a.id}
              columns={[
                {
                  label: 'Attempt', head: true, wrap: true,
                  cell: (a) => (
                    <>
                      <div><code>{a.id}</code>{a.id === id.toLowerCase() && ' (selected)'}</div>
                      <div>{a.operation} on <code>{a.resource_id}</code></div>
                      <div>{a.app_id}{a.key_prefix && <> · <code>{a.key_prefix}</code></>}</div>
                    </>
                  ),
                },
                {
                  label: 'Outcome', cell: (a) => (
                    <>
                      <div>{formatRequestOutcome(a.outcome)}</div>
                      <Time value={a.started_at} />
                      {a.duration_ms !== null && <div>{count(a.duration_ms)} ms</div>}
                    </>
                  ),
                },
                {
                  label: 'Billing', wrap: true,
                  cell: (a) => a.ledger ? <Ledger ledger={a.ledger} id={a.id} /> : 'No ledger entry',
                },
                {
                  label: 'Guardrail hits', wrap: true,
                  cell: (a) => a.guardrail_hits.length === 0 ? 'None recorded' : (
                    <ul class="rows">
                      {a.guardrail_hits.map((hit, i) => (
                        <li key={i}>
                          <code>{hit.policy_id}</code> · {hit.stage} · {hit.action} · <Time value={hit.created_at} />
                        </li>
                      ))}
                    </ul>
                  ),
                },
              ]}
            />
            <p><a href={href('operations', 'unresolved')}>Unresolved charges</a></p>
          </>
        )}
      </Show>
    </Section>
  );
}
