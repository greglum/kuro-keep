import { useState } from 'preact/hooks';
import { useAction } from '../lib/hooks.ts';
import type { AppResource, SearchTrace, VectorMatch } from '../lib/types.ts';
import { ActionStatus, Empty, useFieldFeedback } from '../components/State.tsx';
import { positiveInt, runSearch, type SearchTarget } from './calls.ts';
import { SubmitButton } from '../components/Controls.tsx';

export interface CorpusChoice extends SearchTarget {
  label: string;
}

/** Every granted corpus on every search resource. `search.query` (any store) is preferred; the
 * original route serves pgvector resources granted only `vector.search`. */
export function corpusChoices(resources: AppResource[]): CorpusChoice[] {
  return resources.flatMap((r) => {
    const contract = r.operations.includes('search.query')
      ? 'search.query'
      : r.operations.includes('vector.search')
        ? 'vector.search'
        : null;
    if (r.kind !== 'vector' || !contract) return [];
    return (r.corpora ?? []).map((c) => ({
      resource: r.id,
      corpus: c.id,
      contract,
      legacy: r.operations.includes('vector.search'),
      label: `${c.name ?? c.id} (${r.display_name})`,
    }));
  });
}

/** How a score reads: a distance when lower is better, a match otherwise. */
function scoreLabel(trace: SearchTrace | undefined, score: number): string {
  return `${trace?.score_order === 'lower_is_better' ? 'distance' : 'match'} ${score.toFixed(3)}`;
}

const key = (c: CorpusChoice) => `${c.resource}/${c.corpus}`;

export function CorpusSelect({
  choices,
  value,
  onChange,
  fields,
}: {
  choices: CorpusChoice[];
  value: CorpusChoice;
  onChange: (c: CorpusChoice) => void;
  fields?: ReturnType<typeof useFieldFeedback>;
}) {
  return (
    <label class="field">
      <span>Corpus</span>
      <select
        {...fields?.props('corpus')}
        value={key(value)}
        onChange={(e) => {
          const next = choices.find((c) => key(c) === e.currentTarget.value);
          if (next) onChange(next);
        }}
      >
        {choices.map((c) => (
          <option key={key(c)} value={key(c)}>
            {c.label}
          </option>
        ))}
      </select>
      {fields?.error('corpus')}
    </label>
  );
}

/** Matches with their sources, numbered so an answer can cite them. */
export function Matches({ matches, idPrefix, trace }: { matches: VectorMatch[]; idPrefix?: string; trace?: SearchTrace }) {
  if (matches.length === 0)
    return (
      <Empty>
        <p>No matches in the documents you can see. Try other words.</p>
      </Empty>
    );
  return (
    <ol class="matches">
      {matches.map((m, i) => (
        <li
          key={`${m.document_id}/${m.chunk ?? i}`}
          id={idPrefix ? `${idPrefix}-${i + 1}` : undefined}
          tabIndex={idPrefix ? -1 : undefined}
        >
          <p class="match-source">
            <strong>{m.title || m.document_id}</strong>
            {m.source_ref && <span class="dim"> · {m.source_ref}</span>}
            <span class="dim"> · {scoreLabel(trace, m.score)}</span>
          </p>
          <blockquote>{m.text}</blockquote>
        </li>
      ))}
    </ol>
  );
}

export function SearchPanel({ resources }: { resources: AppResource[] }) {
  const choices = corpusChoices(resources);
  const [choice, setChoice] = useState<CorpusChoice | null>(choices[0] ?? null);
  const activeChoice = choice
    ? (choices.find((c) => key(c) === key(choice)) ?? choices[0] ?? null)
    : (choices[0] ?? null);
  const [problem, setProblem] = useState('');
  const [state, run] = useAction((c: CorpusChoice, query: string, k: number) => runSearch(c, query, k));
  const fields = useFieldFeedback(state);
  if (!activeChoice)
    return (
      <Empty>
        <p>No corpora are granted to you through this app.</p>
      </Empty>
    );
  return (
    <>
      <h2>Search a corpus</h2>
      <p class="small">
        Only documents you may see are ranked. Each search embeds your query, which counts against the app’s allowance.
      </p>
      <form
        class="form"
        onSubmit={(e) => {
          e.preventDefault();
          const f = new FormData(e.currentTarget);
          const q = String(f.get('q') ?? '').trim();
          if (!q) {
            setProblem('Enter a query.');
            return;
          }
          setProblem('');
          void run(activeChoice, q, positiveInt(f.get('k'), 5, 1, 20));
        }}
      >
        <div class="searchbar">
          <label class="field">
            <span>Query</span>
            <input
              {...fields.props('query')}
              name="q"
              type="search"
              required
              maxLength={2000}
              autocomplete="off"
              enterKeyHint="search"
              onInput={() => {
                if (problem) setProblem('');
              }}
            />
            {fields.error('query')}
          </label>
          <SubmitButton busy={state.status === 'pending'}>{state.status === 'pending' ? 'Searching…' : 'Search'}</SubmitButton>
        </div>
        <div class="form-row">
          <CorpusSelect choices={choices} value={activeChoice} onChange={setChoice} fields={fields} />
          <label class="field field-narrow">
            <span>Matches</span>
            <input {...fields.props('k')} name="k" type="number" min={1} max={20} step={1} defaultValue="5" />
            {fields.error('k')}
          </label>
        </div>
        {problem && (
          <p class="field-error" role="alert">
            {problem}
          </p>
        )}
      </form>
      <ActionStatus
        state={state} inline={['query', 'k', 'corpus']}
        pending="Searching"
        announce={(r) => `${r.matches.length} ${r.matches.length === 1 ? 'match' : 'matches'}`}
        success={(r) => (
          <>
            <p class="result-count">
              {r.matches.length} {r.matches.length === 1 ? 'match' : 'matches'}
              {r.trace && <span class="dim"> · ranked by {r.trace.adapter}</span>}
            </p>
            <Matches matches={r.matches} {...(r.trace ? { trace: r.trace } : {})} />
          </>
        )}
      />
    </>
  );
}
