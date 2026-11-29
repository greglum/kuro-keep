/**
 * One guided form for every grant. The operator picks what the grant should allow; only the fields
 * that goal needs are shown, operations are limited to what the chosen resource offers, and a
 * vector resource asks for the corpus. The summary lists every grant the form sends (grantPlan.ts),
 * and Grant stays off until that list is complete. Grants are idempotent on the server, so sending
 * one that exists changes nothing.
 *
 * Opened from a person's link (`#/access/grant/<id>`), the form chooses that person only when the
 * ID matches someone who has signed in, and leaves the app and resource for the operator to choose.
 */
import { useEffect, useRef, useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { manyIssuers, personLabel } from '../lib/format.ts';
import { useAction, useLoad } from '../lib/hooks.ts';
import type { App, Corpus, Operation, Principal, Resource } from '../lib/types.ts';
import { Section } from '../components/Page.tsx';
import { ActionStatus, ErrorNotice, useFieldFeedback } from '../components/State.tsx';
import { GOALS, USE, operationsOf, planGrants, type Goal, type Step } from './grantPlan.ts';
import { SubmitButton } from '../components/Controls.tsx';

export interface Options {
  principals: Principal[];
  apps: App[];
  resources: Resource[];
}

export function GrantForm({ options, preset, onDone }: { options: Options; preset?: string | undefined; onDone: () => void }) {
  const [goal, setGoal] = useState<Goal>('use');
  const firstRef = useRef<HTMLSelectElement>(null);
  useEffect(() => {
    // Opened from a person's link: land on the form.
    if (preset) firstRef.current?.focus();
  }, [preset]);
  const presetFound = Boolean(preset && options.principals.some((p) => p.id === preset));
  const [principal, setPrincipal] = useState(presetFound && preset ? preset : '');
  const [app, setApp] = useState(preset ? '' : (options.apps[0]?.id ?? ''));
  const [resourceId, setResourceId] = useState(preset ? '' : (options.resources[0]?.id ?? ''));
  const [operation, setOperation] = useState('');
  const [corpus, setCorpus] = useState('');
  const g = GOALS.find((x) => x.id === goal) ?? USE;
  const resource = options.resources.find((r) => r.id === resourceId);
  const ops = operationsOf(resource);
  const op: Operation | undefined = ops.includes(operation as Operation) ? (operation as Operation) : ops[0];
  const needsCorpus = g.resource && resource?.kind === 'vector';
  // The answer carries the resource it was loaded for. On the render after the resource changes,
  // the previous list is still loaded, and it must never pair a corpus with the new resource.
  const [corpora] = useLoad(`grant-corpora-${needsCorpus ? resourceId : ''}`, (signal) =>
    needsCorpus
      ? request<{ items: Corpus[] }>(`/admin/resources/${encodeURIComponent(resourceId)}/corpora`, { signal }).then((r) => ({
          data: { resourceId, items: r.data.items },
          requestId: r.requestId,
        }))
      : Promise.resolve({ data: { resourceId: '', items: [] as Corpus[] }, requestId: '' }),
  );
  const corporaFresh = corpora.status === 'ok' && corpora.data.resourceId === resourceId;
  const corpusList = corporaFresh ? corpora.data.items : [];
  // No default: the operator chooses the corpus.
  const chosenCorpus = corpusList.find((c) => c.id === corpus);
  const many = manyIssuers(options.principals);

  const steps = planGrants({
    goal: g,
    person: options.principals.find((p) => p.id === principal),
    app: options.apps.find((a) => a.id === app),
    resource,
    operation: op,
    corpus: needsCorpus ? chosenCorpus : undefined,
    resources: options.resources,
    manyIssuers: many,
  });
  const corporaReady = !needsCorpus || (corporaFresh && chosenCorpus !== undefined);

  const [state, run, reset] = useAction(async (list: Step[]) => {
    let requestId = '';
    for (const s of list) {
      const r = await request<unknown>(s.path, { method: 'POST', body: s.body });
      requestId = r.requestId;
    }
    return { data: list.length, requestId };
  }, onDone);

  const fields = useFieldFeedback(state);
  return (
    <Section title="Grant access" id="grant-form">
      <form
        class="form grant-form"
        onSubmit={(e) => {
          e.preventDefault();
          if (steps && corporaReady) void run(steps);
        }}
        onChange={() => {
          if (state.status !== 'pending') reset();
        }}
      >
        {preset && !presetFound && (
          <div class="notice notice-warn" role="status">
            <p class="notice-title">No signed-in person has this ID</p>
            <p>
              The link names <code>{preset}</code>. People appear here after their first sign-in. Choose the person below, or ask
              them to sign in and send the link again.
            </p>
          </div>
        )}
        <fieldset class="field goals">
          <legend>What should it allow?</legend>
          {GOALS.map((x) => (
            <label class="goal" key={x.id}>
              <input type="radio" name="goal" value={x.id} checked={goal === x.id} onChange={() => setGoal(x.id)} />
              <span>{x.label}</span>
            </label>
          ))}
        </fieldset>
        <p class="small goal-help">{g.help}</p>
        <div class="form-grid">
          {g.person && (
            <label class="field">
              <span>Person</span>
              <select
                ref={firstRef}
                name="principal"
                value={principal}
                onChange={(e) => setPrincipal(e.currentTarget.value)}
                required
              >
                <option value="">Choose a person</option>
                {options.principals.map((p) => (
                  <option key={p.id} value={p.id}>
                    {personLabel(p, many)}
                  </option>
                ))}
              </select>
            </label>
          )}
          {g.app && (
            <label class="field">
              <span>App</span>
              <select name="app" value={app} onChange={(e) => setApp(e.currentTarget.value)} required>
                <option value="">Choose an app</option>
                {options.apps.map((a) => (
                  <option key={a.id} value={a.id}>
                    {a.display_name} ({a.id})
                  </option>
                ))}
              </select>
            </label>
          )}
          {g.resource && (
            <label class="field">
              <span>Resource</span>
              <select
                name="resource"
                value={resourceId}
                onChange={(e) => {
                  setResourceId(e.currentTarget.value);
                  setCorpus('');
                }}
                required
              >
                <option value="">Choose a resource</option>
                {options.resources.map((r) => (
                  <option key={r.id} value={r.id}>
                    {r.display_name} ({r.kind.toUpperCase()})
                  </option>
                ))}
              </select>
            </label>
          )}
          {g.resource &&
            (ops.length > 1 ? (
              <label class="field">
                <span>Operation</span>
                <select name="operation" value={op} onChange={(e) => setOperation(e.currentTarget.value)}>
                  {ops.map((o) => (
                    <option key={o} value={o}>
                      {o}
                    </option>
                  ))}
                </select>
              </label>
            ) : (
              <div class="field">
                <span>Operation</span>
                <p class="field-static">
                  {op ? <code>{op}</code> : resource ? 'This resource offers no operations.' : 'Choose a resource first.'}
                </p>
              </div>
            ))}
          {needsCorpus && (
            <label class="field">
              <span>Corpus</span>
              {corpora.status === 'error' ? (
                <select disabled>
                  <option>Corpora did not load</option>
                </select>
              ) : !corporaFresh ? (
                <select disabled>
                  <option>Loading corpora…</option>
                </select>
              ) : corpusList.length === 0 ? (
                <select disabled>
                  <option>No corpora loaded</option>
                </select>
              ) : (
                <select {...fields.props('corpus')} name="corpus" value={chosenCorpus?.id ?? ''} onChange={(e) => setCorpus(e.currentTarget.value)} required>
                  <option value="">Choose a corpus</option>
                  {corpusList.map((c) => (
                    <option key={c.id} value={c.id}>
                      {c.title ? `${c.title} (${c.id})` : c.id}
                    </option>
                  ))}
                </select>
              )}
              {corporaFresh && corpusList.length > 0 && fields.error('corpus')}
            </label>
          )}
        </div>
        {needsCorpus && corpora.status === 'error' && <ErrorNotice error={corpora.error} />}
        <div class="grant-summary" id="grant-summary">
          {steps && corporaReady ? (
            <>
              <p>Grant puts these in place (any that already exist stay as they are):</p>
              <ul>
                {steps.map((s, i) => (
                  <li key={i}>{s.text}</li>
                ))}
              </ul>
              {needsCorpus && <p class="small">Search also embeds the query, so the corpus’s embedding model is granted too.</p>}
            </>
          ) : (
            <p>
              {needsCorpus && !corporaFresh && corpora.status !== 'error'
                ? 'Loading corpora…'
                : 'Choose each field to see the grants.'}
            </p>
          )}
        </div>
        <div class="form-actions grant-submit">
          <SubmitButton busy={state.status === 'pending'} disabled={!steps || !corporaReady} describedBy="grant-summary">
            Grant
          </SubmitButton>
        </div>
        <ActionStatus
          state={state} inline={needsCorpus && corporaFresh && corpusList.length > 0 ? ['corpus'] : []}
          pending="Granting"
          success={(n) => (
            <p>
              {n === 1 ? 'Granted.' : `All ${n} grants are in place.`} The next request uses {n === 1 ? 'it' : 'them'}.
            </p>
          )}
        />
        {state.status === 'error' && (
          <p class="small">Grants that went through before the error stay in place. Sending the form again is safe.</p>
        )}
      </form>
    </Section>
  );
}
