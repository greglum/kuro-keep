import { useState } from 'preact/hooks';
import { useAction } from '../lib/hooks.ts';
import type { AppResource, VectorMatch } from '../lib/types.ts';
import { ActionStatus, Empty } from '../components/State.tsx';
import { runSearch } from './calls.ts';

export interface CorpusChoice {
  resource: string;
  corpus: string;
  label: string;
}

export function corpusChoices(resources: AppResource[]): CorpusChoice[] {
  return resources
    .filter((r) => r.kind === 'vector' && r.operations.includes('vector.search'))
    .flatMap((r) =>
      (r.corpora ?? []).map((c) => ({ resource: r.id, corpus: c.id, label: `${c.name ?? c.id} (${r.display_name})` })),
    );
}

const key = (c: CorpusChoice) => `${c.resource}/${c.corpus}`;

export function CorpusSelect({
  choices,
  value,
  onChange,
}: {
  choices: CorpusChoice[];
  value: CorpusChoice;
  onChange: (c: CorpusChoice) => void;
}) {
  return (
    <label class="field">
      <span>Corpus</span>
      <select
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
    </label>
  );
}

/** Matches with their sources, numbered so an answer can cite them. */
export function Matches({ matches, idPrefix }: { matches: VectorMatch[]; idPrefix?: string }) {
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
          key={`${m.document_id}/${m.chunk}`}
          id={idPrefix ? `${idPrefix}-${i + 1}` : undefined}
          tabIndex={idPrefix ? -1 : undefined}
        >
          <p class="match-source">
            <strong>{m.title || m.document_id}</strong>
            <span class="dim"> · {m.source_ref}</span>
            <span class="dim"> · match {m.score.toFixed(3)}</span>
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
  const [state, run] = useAction((c: CorpusChoice, query: string, k: number) => runSearch(c.resource, c.corpus, query, k));
  if (!choice)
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
          void run(choice, String(f.get('q') ?? '').trim(), Number(f.get('k') ?? 5));
        }}
      >
        <div class="searchbar">
          <label class="field">
            <span>Query</span>
            <input name="q" type="search" required maxLength={2000} autocomplete="off" enterKeyHint="search" />
          </label>
          <button class="button button-primary" type="submit" disabled={state.status === 'pending'}>
            {state.status === 'pending' ? 'Searching…' : 'Search'}
          </button>
        </div>
        <div class="form-row">
          <CorpusSelect choices={choices} value={choice} onChange={setChoice} />
          <label class="field field-narrow">
            <span>Matches</span>
            <input name="k" type="number" min={1} max={20} step={1} defaultValue="5" />
          </label>
        </div>
      </form>
      <ActionStatus
        state={state}
        pending="Searching"
        announce={(r) => `${r.matches.length} ${r.matches.length === 1 ? 'match' : 'matches'}`}
        success={(r) => (
          <>
            <p class="result-count">
              {r.matches.length} {r.matches.length === 1 ? 'match' : 'matches'}
            </p>
            <Matches matches={r.matches} />
          </>
        )}
      />
    </>
  );
}
