/**
 * Unresolved paid operations: work that may have reached the provider without a known outcome.
 * Only an operator, with a written reason, can settle one or release it as no charge. The reason
 * goes to the audit log.
 */
import { useState } from 'preact/hooks';
import { request, type Page as ListPage } from '../lib/api.ts';
import { dollars, short, when } from '../lib/format.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { PaidOperation } from '../lib/types.ts';
import { Section } from '../components/Page.tsx';
import { ActionStatus, Empty, Show } from '../components/State.tsx';
import { Dialog } from '../components/Dialog.tsx';

export function UnresolvedPanel() {
  const [list, reload] = useLoad('unresolved', (signal) =>
    request<ListPage<PaidOperation>>('/admin/operations', { signal, query: { state: 'unresolved', limit: 200 } }),
  );
  const [target, setTarget] = useState<PaidOperation | null>(null);
  return (
    <Section title="Unresolved charges">
      <p class="small">
        These operations were sent to a provider, but the outcome was lost (a restart, a dropped connection, missing usage). Their
        reserved amount still counts against the app’s allowance until you reconcile them with the provider’s records.
      </p>
      <Show load={list} label="Loading unresolved operations">
        {(page) =>
          page.items.length === 0 ? (
            <Empty>
              <p>Nothing to reconcile. Every paid operation has a known outcome.</p>
            </Empty>
          ) : (
            <div class="table-wrap" role="region" aria-label="Unresolved operations table" tabIndex={0}>
              <table>
                <thead>
                  <tr>
                    <th scope="col">Started</th>
                    <th scope="col">Operation</th>
                    <th scope="col">App</th>
                    <th scope="col">Reserved</th>
                    <th scope="col">Request</th>
                    <th scope="col">
                      <span class="visually-hidden">Actions</span>
                    </th>
                  </tr>
                </thead>
                <tbody>
                  {page.items.map((op) => (
                    <tr key={op.id}>
                      <td>{when(op.created_at)}</td>
                      <th scope="row">
                        <code>{op.operation}</code> <span class="dim">on {op.resource_id}</span>
                      </th>
                      <td>{op.app_id}</td>
                      <td>{dollars(op.reserved_micros)}</td>
                      <td>
                        <code title={op.request_id}>{short(op.request_id)}</code>
                      </td>
                      <td>
                        <button type="button" class="button button-small" onClick={() => setTarget(op)}>
                          Reconcile<span class="visually-hidden"> operation {short(op.id)}</span>
                        </button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )
        }
      </Show>
      <Dialog open={target != null} title="Reconcile operation" onClose={() => setTarget(null)}>
        {target && (
          <ReconcileForm
            op={target}
            onDone={() => {
              setTarget(null);
              reload();
            }}
            onCancel={() => setTarget(null)}
          />
        )}
      </Dialog>
    </Section>
  );
}

function ReconcileForm({ op, onDone, onCancel }: { op: PaidOperation; onDone: () => void; onCancel: () => void }) {
  const [outcome, setOutcome] = useState<'settled' | 'released_no_charge'>('settled');
  const [state, run] = useAction(
    (body: Record<string, unknown>) =>
      request<PaidOperation>(`/admin/operations/${encodeURIComponent(op.id)}/reconcile`, { method: 'POST', body }),
    onDone,
  );
  return (
    <form
      class="form"
      onSubmit={(e) => {
        e.preventDefault();
        const f = new FormData(e.currentTarget);
        const body: Record<string, unknown> = { outcome, reason: String(f.get('reason') ?? '').trim() };
        if (outcome === 'settled') body['cost_micros'] = Math.round(Number(f.get('cost')) * 1_000_000);
        void run(body);
      }}
    >
      <p>
        <code>{op.operation}</code> for {op.app_id}, reserved {dollars(op.reserved_micros)}, request <code>{op.request_id}</code>.
      </p>
      <fieldset class="field">
        <legend>What the provider’s records show</legend>
        <label class="check">
          <input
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
          It was not charged (I have proof)
        </label>
      </fieldset>
      {outcome === 'settled' && (
        <label class="field">
          <span>Charged amount, US dollars</span>
          <input name="cost" type="number" min={0} step={0.000001} inputMode="decimal" required />
        </label>
      )}
      <label class="field">
        <span>Reason</span>
        <textarea name="reason" rows={3} required minLength={10} />
        <small>
          Required. Say what you checked, such as the provider’s usage page and its request ID. It goes in the audit log.
        </small>
      </label>
      <ActionStatus state={state} pending="Reconciling" />
      <div class="form-actions">
        <button type="submit" class="button button-primary" disabled={state.status === 'pending'}>
          Reconcile
        </button>
        <button type="button" class="button" onClick={onCancel}>
          Cancel
        </button>
      </div>
    </form>
  );
}
