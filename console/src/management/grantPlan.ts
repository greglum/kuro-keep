/**
 * What the grant form sends, as a pure function of its choices. The form shows this same list as
 * its summary, so the operator reads exactly the grants that the Grant button creates.
 *
 * Searching a corpus also embeds the query with the corpus's embedding model, which the server
 * authorizes as `model.embed` for the app and the person. A vector grant therefore brings the
 * matching `model.embed` grants with it.
 */
import { personLabel } from '../lib/format.ts';
import type { App, Corpus, Operation, Principal, Resource, ResourceKind } from '../lib/types.ts';

export type Goal = 'use' | 'user_app' | 'publisher' | 'app_resource' | 'user_resource';

export interface GoalSpec {
  id: Goal;
  label: string;
  help: string;
  person: boolean;
  app: boolean;
  resource: boolean;
}

export const USE: GoalSpec = {
  id: 'use',
  label: 'Use data or a model through an app',
  help: 'Adds every grant a request needs: the person can open the app, and both the app and the person can call the resource.',
  person: true,
  app: true,
  resource: true,
};

export const GOALS: GoalSpec[] = [
  USE,
  {
    id: 'user_app',
    label: 'Open an app',
    help: 'The person can sign in to the app and load its protected files.',
    person: true,
    app: true,
    resource: false,
  },
  {
    id: 'publisher',
    label: 'Publish an app’s releases',
    help: 'The person can upload, activate and retire releases. Publishers cannot change grants.',
    person: true,
    app: true,
    resource: false,
  },
  {
    id: 'app_resource',
    label: 'Let an app call a resource',
    help: 'Only the app’s grants. People still need their own.',
    person: false,
    app: true,
    resource: true,
  },
  {
    id: 'user_resource',
    label: 'Let a person call a resource',
    help: 'Only the person’s grants. The app still needs its own.',
    person: true,
    app: false,
    resource: true,
  },
];

export const KIND_OPS: Record<ResourceKind, Operation[]> = {
  sql: ['sql.query'],
  vector: ['search.query', 'vector.search'],
  model: ['model.generate', 'model.embed', 'model.decide'],
};

/** Operations the resource offers, limited to what its kind supports. */
export function operationsOf(resource: Resource | undefined): Operation[] {
  if (!resource) return [];
  return KIND_OPS[resource.kind].filter((op) => resource.capabilities.length === 0 || resource.capabilities.includes(op));
}

export interface Step {
  /** One line of the summary: who can do what. */
  text: string;
  path: string;
  body: Record<string, unknown>;
}

export interface Choices {
  goal: GoalSpec;
  person: Principal | undefined;
  app: App | undefined;
  resource: Resource | undefined;
  operation: Operation | undefined;
  corpus: Corpus | undefined;
  /** Every known resource and person, to name the embedding model and tell issuers apart. */
  resources: Resource[];
  manyIssuers: boolean;
}

/** The grants to send, in order, or null while a required choice is missing. */
export function planGrants(c: Choices): Step[] | null {
  const { goal } = c;
  if ((goal.person && !c.person) || (goal.app && !c.app)) return null;
  if (goal.resource && (!c.resource || !c.operation)) return null;
  const vector = goal.resource && c.resource?.kind === 'vector';
  if (vector && !c.corpus) return null;

  const who = c.person ? personLabel(c.person, c.manyIssuers) : '';
  const appName = c.app ? `${c.app.display_name} (${c.app.id})` : '';
  const resName = (id: string) => {
    const r = c.resources.find((x) => x.id === id);
    return r ? `${r.display_name} (${r.id})` : id;
  };
  const forApp = goal.id === 'use' || goal.id === 'app_resource';
  const forPerson = goal.id === 'use' || goal.id === 'user_resource';
  const out: Step[] = [];
  const grant = (text: string, body: Record<string, unknown>) => out.push({ text, path: '/admin/grants', body });
  const corpusGrant = (text: string, body: Record<string, unknown>) => out.push({ text, path: '/admin/corpus-grants', body });

  if (c.person && c.app && (goal.id === 'use' || goal.id === 'user_app'))
    grant(`${who} can open ${appName}`, { type: 'user_app', principal_id: c.person.id, app_id: c.app.id });
  if (c.person && c.app && goal.id === 'publisher')
    grant(`${who} can publish releases of ${appName}`, { type: 'publisher', principal_id: c.person.id, app_id: c.app.id });

  const callGrants = (resource: string, operation: Operation) => {
    const what = `${operation} on ${resName(resource)}`;
    if (forApp && c.app)
      grant(`${appName} can call ${what}`, { type: 'app_resource', app_id: c.app.id, resource_id: resource, operation });
    if (forPerson && c.person)
      grant(`${who} can call ${what}`, { type: 'user_resource', principal_id: c.person.id, resource_id: resource, operation });
  };
  if (c.resource && c.operation) callGrants(c.resource.id, c.operation);

  if (vector && c.resource && c.corpus) {
    const resource = c.resource.id;
    const corpus = c.corpus.id;
    const corpusName = c.corpus.title ? `${c.corpus.title} (${corpus})` : corpus;
    if (forApp && c.app)
      corpusGrant(`${appName} can search corpus ${corpusName}`, { type: 'app', resource, corpus, app: c.app.id });
    if (forPerson && c.person)
      corpusGrant(`${who} can search corpus ${corpusName}`, { type: 'user', resource, corpus, principal: c.person.id });
    if (c.corpus.embedding_resource) callGrants(c.corpus.embedding_resource, 'model.embed');
  }
  return out;
}
