/**
 * Unresolved paid operations: work that may have reached the provider without a known outcome.
 * Only an operator, with a written reason, can settle one or release it as no charge. The reason
 * goes to the audit log. The form opens in place under the charge it settles, and nothing is sent
 * until a review of the exact request is confirmed.
 */
import { useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import { request, requestAll, type ApiError } from '../lib/api.ts';
import { billing, count, dollars, isoOf, tail, when } from '../lib/format.ts';
import { useAction, useLoad, type ActionState } from '../lib/hooks.ts';
import { asApiError } from '../lib/loadState.ts';
import type { PaidOperation } from '../lib/types.ts';

const REASONS: Record<string, string> = { client_disconnect: 'the client disconnected' };
const reasonText = (r: string) => REASONS[r] ?? r.replace(/_/g, ' ');
import { Section } from '../components/Page.tsx';
import { CopyButton, SubmitButton } from '../components/Controls.tsx';
import { ActionStatus, Announce, Empty, ErrorNotice, Show, useFieldFeedback } from '../components/State.tsx';
import { Dialog } from '../components/Dialog.tsx';
import { AuditHistoryLink } from './AuditTable.tsx';
import { exactDollars, MAX_COST_DOLLARS, reconcileBody, type Outcome, type ReconcileBody } from './accountingBody.ts';

const IDLE: ActionState<never> = { status: 'idle' };

/** The success line, from the state the server answered with. */
const resultText = (state: string) =>
  state === 'settled' ? 'is settled' : state === 'released_no_charge' ? 'is released with no charge' : `is now ${billing(state)}`;

export function UnresolvedPanel() {
  const [list, reload] = useLoad('unresolved', (signal) =>
    requestAll<PaidOperation>('/admin/operations', { signal, query: { state: 'unresolved' } }),
  );
  const [open, setOpen] = useState<string | null>(null);
  const openRef = useRef(open);
  useLayoutEffect(() => {
    openRef.current = open;
  });
  // `late`: it finished while another row's form was open, so it is announced without taking focus.
  const [done, setDone] = useState<{ id: string; text: string; late: boolean } | null>(null);
  // Settled here, or refused as no longer unresolved: hidden at once, so a stale list can never offer
  // them again while it reloads.
  const [gone, setGone] = useState<string[]>([]);
  // Kept here, not in the form, so closing and reopening a row cannot send it again.
  const [sending, setSending] = useState<string[]>([]);
  const [conflicts, setConflicts] = useState<Record<string, ApiError | undefined>>({});
  const history = done && <AuditHistoryLink kind="paid_operation" id={done.id} label={tail(done.id)} />;
  return (
    <Section title="Unresolved charges" panel={false}>
      <p class="small">
        These were sent to a provider, but the outcome was lost (a restart, a dropped connection, missing usage). Each reserved
        amount counts against its app’s allowance until you check the provider’s records and settle it here.
      </p>
      <Announce text={done && !done.late ? done.text : ''}>{history}</Announce>
      <div aria-live="polite">{done?.late && <p class="notice notice-ok">{done.text} {history}</p>}</div>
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
                        <p class="op-meta">
                          {op.resource_revision != null && <>Resource revision {op.resource_revision}</>}
                          {op.period && <> · budget period starting {op.period} (UTC)</>}
                          {op.finished_at && (
                            <>
                              {' '}
                              · marked unresolved <time dateTime={isoOf(op.finished_at)}>{when(op.finished_at)}</time>
                            </>
                          )}
                        </p>
                      </div>
                      <p class="op-amount">
                        {op.est_cost_micros != null
                          ? dollars(op.est_cost_micros)
                          : op.est_tokens != null ? `${count(op.est_tokens)} tokens` : 'No estimate'}
                        <span class="dim">
                          {' '}
                          {op.est_cost_micros != null || op.est_tokens != null ? 'estimated hold' : ''}
                          {op.est_cost_micros != null && op.est_tokens != null && <>, {count(op.est_tokens)} tokens</>}
                        </span>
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
                      <AuditHistoryLink kind="paid_operation" id={op.request_id} label={tail(op.request_id)} />
                    </div>
                    {open === op.request_id && (
                      <ReconcileForm
                        op={op}
                        sending={sending.includes(op.request_id)}
                        onSending={(on) =>
                          setSending((s) => (on ? [...s, op.request_id] : s.filter((id) => id !== op.request_id)))
                        }
                        conflict={conflicts[op.request_id]}
                        onConflict={(error) => setConflicts((c) => ({ ...c, [op.request_id]: error }))}
                        onReload={() => {
                          setGone((g) => [...g, op.request_id]);
                          setOpen(null);
                          reload();
                        }}
                        onDone={({ request_id, state }) => {
                          // A late answer closes only its own row, never a form opened since.
                          const late = openRef.current !== null && openRef.current !== op.request_id;
                          setOpen((current) => (current === op.request_id ? null : current));
                          setGone((g) => [...g, op.request_id]);
                          setDone({
                            id: request_id,
                            text: `${op.operation} for ${op.app_id}, request ${tail(request_id)}, ${resultText(state)}.`,
                            late,
                          });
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

interface ReconcileResult {
  request_id: string;
  state: string;
}

function ReconcileForm({
  op,
  sending,
  onSending,
  conflict,
  onConflict,
  onReload,
  onDone,
}: {
  op: PaidOperation;
  sending: boolean;
  onSending: (on: boolean) => void;
  conflict: ApiError | undefined;
  onConflict: (error: ApiError) => void;
  onReload: () => void;
  onDone: (result: ReconcileResult) => void;
}) {
  const [outcome, setOutcome] = useState<Outcome>('settled');
  // The exact request under review. Confirm sends this object; the inputs are not read again.
  const [review, setReview] = useState<Readonly<ReconcileBody> | null>(null);
  const firstRef = useRef<HTMLInputElement>(null);
  useEffect(() => firstRef.current?.focus(), []);
  const [state, run, reset] = useAction(
    async (body: Readonly<ReconcileBody>) => {
      onSending(true);
      try {
        return await request<ReconcileResult>(
          `/admin/operations/${encodeURIComponent(op.request_id)}/reconcile`,
          { method: 'POST', body },
        );
      } catch (err) {
        const error = asApiError(err);
        if (error.kind === 'conflict') onConflict(error);
        throw error;
      } finally {
        onSending(false);
      }
    },
    onDone,
  );
  // A refusal shows in the form once the dialog has closed: a field behind a modal cannot take focus.
  const shown: typeof state = review ? IDLE : state;
  const fields = useFieldFeedback(shown);
  const busy = sending || state.status === 'pending';
  return (
    <>
      <form
        id={`rec-${op.request_id}`}
        class="form reconcile"
        onSubmit={(e) => {
          e.preventDefault();
          if (busy || conflict) return;
          const body = reconcileBody(outcome, new FormData(e.currentTarget));
          if (body.reason.length < 10) {
            const reason = e.currentTarget.elements.namedItem('reason');
            if (reason instanceof HTMLTextAreaElement) {
              reason.setCustomValidity('Enter at least 10 characters for the reason.');
              reason.reportValidity();
            }
            return;
          }
          // Not every browser focuses a clicked button; the dialog returns focus to what had it.
          e.submitter?.focus();
          reset();
          setReview(Object.freeze(body));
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
        <div hidden={outcome !== 'settled'}>
          <div class="form-row">
            <label class="field">
              <span>Input tokens</span>
              <input
                name="input_tokens"
                type="number"
                min={0}
                max={Number.MAX_SAFE_INTEGER}
                step={1}
                required
                disabled={outcome !== 'settled'}
                inputMode="numeric"
              />
            </label>
            <label class="field">
              <span>Output tokens</span>
              <input
                name="output_tokens"
                type="number"
                min={0}
                max={Number.MAX_SAFE_INTEGER}
                step={1}
                required
                disabled={outcome !== 'settled'}
                inputMode="numeric"
              />
            </label>
            <label class="field">
              <span>Charged, US dollars</span>
              <input
                {...fields.props('cost_micros', `cost-${op.request_id}`)}
                name="cost"
                type="number"
                min={0}
                max={MAX_COST_DOLLARS}
                step={0.000001}
                disabled={outcome !== 'settled'}
                inputMode="decimal"
              />
              <small id={`cost-${op.request_id}`}>
                Leave blank to use the recorded rate or estimate. Models with separate cache or reasoning rates need the billed amount.
              </small>
              {fields.error('cost_micros')}
            </label>
          </div>
        </div>
        <label class="field">
          <span>Reason</span>
          <textarea name="reason" rows={2} required minLength={10} maxLength={500} onInput={(e) => e.currentTarget.setCustomValidity('')} />
          <small>What you checked, such as the provider’s usage page and its request ID. It goes in the audit log.</small>
        </label>
        {conflict ? (
          !review && <ConflictNotice error={conflict} onReload={onReload} />
        ) : (
          <>
            <ActionStatus state={shown} inline={outcome === 'settled' ? ['cost_micros'] : []} pending="Reconciling" />
            <div class="form-actions">
              <SubmitButton busy={busy}>{outcome === 'settled' ? 'Review settlement' : 'Review release'}</SubmitButton>
            </div>
          </>
        )}
      </form>
      <Dialog
        open={review !== null && !conflict && state.status !== 'error'}
        title={review?.to === 'released_no_charge' ? 'Review release' : 'Review settlement'}
        onClose={() => setReview(null)}
      >
        {review && (
          <form
            class="form"
            onSubmit={(e) => {
              e.preventDefault();
              if (!sending) void run(review);
            }}
          >
            <ReviewFacts op={op} body={review} />
            <p>This cannot be undone. The reason goes to the audit log.</p>
            <ActionStatus state={state} pending="Reconciling" />
            <div class="form-actions">
              <SubmitButton busy={busy} class="button button-danger">
                {review.to === 'settled' ? 'Settle charge' : 'Release with no charge'}
              </SubmitButton>
              <button type="button" class="button" data-autofocus onClick={() => setReview(null)}>
                {state.status === 'pending' ? 'Close' : 'Back'}
              </button>
            </div>
          </form>
        )}
      </Dialog>
    </>
  );
}

/** What will be sent, beside the estimate held when the list was loaded. */
function ReviewFacts({ op, body }: { op: PaidOperation; body: Readonly<ReconcileBody> }) {
  const heldCost = op.est_cost_micros;
  const estimate = heldCost == null
    ? 'no cost estimate'
    : Number.isSafeInteger(heldCost)
      ? exactDollars(heldCost)
      : 'cost estimate cannot be shown exactly';
  const facts: [string, string][] = [
    ['App', op.app_id],
    ['Operation', `${op.operation} on ${op.resource_id}`],
    ['Request ID', op.request_id],
    ['Caller ID', op.principal_id ?? 'Unknown'],
    ['Reserved', when(op.reserved_at) || 'Unknown'],
    ['Dispatch recorded', when(op.dispatched_at) || 'Unknown'],
    [
      'Estimated hold, as loaded',
      [
        estimate,
        op.est_tokens != null ? `${count(op.est_tokens)} tokens` : 'no token estimate',
      ].join(', '),
    ],
    ['Result', body.to === 'settled' ? 'It was charged' : 'No charge. The hold is released.'],
  ];
  if (body.to === 'settled') {
    const revision = op.resource_revision != null ? `resource revision ${op.resource_revision}` : 'the recorded resource revision';
    facts.push(
      ['Input tokens', count(body.input_tokens)],
      ['Output tokens', count(body.output_tokens)],
      [
        'Charge',
        body.cost_micros !== undefined
          ? exactDollars(body.cost_micros)
          : `Left blank. The server prices it from ${revision}, or uses the held cost estimate if that revision sets no price. A model with special cache or reasoning rates needs an entered amount.`,
      ],
    );
  }
  facts.push(['Reason', body.reason]);
  return (
    <dl class="facts">
      {facts.map(([term, value]) => (
        <div key={term}>
          <dt>{term}</dt>
          <dd>{value}</dd>
        </div>
      ))}
    </dl>
  );
}

/** The row changed elsewhere: only a reload is offered. It takes focus only from its own row, or from
 *  where the closing dialog leaves it once the review button is gone (the page heading). */
function ConflictNotice({ error, onReload }: { error: ApiError; onReload: () => void }) {
  const ref = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const active = document.activeElement;
    const free = active === document.body || active === document.querySelector('main h1');
    if (free || ref.current?.closest('li')?.contains(active)) ref.current?.focus();
  }, []);
  return (
    <div ref={ref} tabIndex={-1}>
      <ErrorNotice error={error} retry={onReload} />
    </div>
  );
}
