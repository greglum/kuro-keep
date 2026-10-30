import { runtime } from '../lib/api.ts';
import { Page, Section } from '../components/Page.tsx';
import { Empty } from '../components/State.tsx';
import { RequestsTable } from './Records.tsx';

/** The governed Workbench runs on its own app origin, with an app session and the three grants.
 *  The console links out to it and shows its recent request metadata. */
export function WorkbenchView() {
  const wb = runtime().workbench;
  return (
    <Page
      title="Workbench"
      intro={
        <p>
          The Workbench runs SQL operations, corpus searches and model answers as an ordinary app, under the same grants and
          allowances as any other. It opens on its own origin with its own sign-in.
        </p>
      }
    >
      {wb ? (
        <>
          <p class="page-cta">
            <a class="button button-primary" href={wb.url} target="_blank" rel="noopener noreferrer">
              Open the Workbench
              <span class="visually-hidden"> (opens in a new tab)</span>
            </a>
          </p>
          <Section title="Recent Workbench requests" panel={false}>
            <RequestsTable app={wb.app} limit={20} label="Recent Workbench requests" />
          </Section>
        </>
      ) : (
        <Empty>
          <p>
            No Workbench app is configured. Add <code>workbench</code> with its app ID and URL to the console’s{' '}
            <code>config.json</code>.
          </p>
        </Empty>
      )}
    </Page>
  );
}
