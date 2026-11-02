import { useState } from 'preact/hooks';
import { requestAll } from '../lib/api.ts';
import { useLoad } from '../lib/hooks.ts';
import type { App, PaidOperation } from '../lib/types.ts';
import { loadReleases } from './releaseStatus.ts';
import { Page, Section, SubNav } from '../components/Page.tsx';
import { Empty, Show } from '../components/State.tsx';
import { AuditTable, RequestsTable } from './Records.tsx';
import { UsagePanel } from './Usage.tsx';
import { UnresolvedPanel } from './Unresolved.tsx';
import { PreviewLauncher } from './Preview.tsx';

const SECTIONS = [
  { id: 'requests', label: 'Requests' },
  { id: 'usage', label: 'Usage' },
  { id: 'unresolved', label: 'Unresolved' },
  { id: 'audit', label: 'Audit' },
  { id: 'preview', label: 'Preview' },
];

export function OperationsView({ route }: { route: string[] }) {
  const section = SECTIONS.find((s) => s.id === route[0]) ?? SECTIONS[0];
  const [unresolved] = useLoad(`ops-unresolved-${section?.id ?? ''}`, (signal) =>
    requestAll<PaidOperation>('/admin/operations', { signal, query: { state: 'unresolved' } }),
  );
  if (!section) return null;
  const open = unresolved.status === 'ok' ? unresolved.data.items.length : undefined;
  return (
    <Page title="Operations" intro={<p>Requests, spending against allowances, unresolved charges and the audit log.</p>}>
      <SubNav
        label="Operations sections"
        base="operations"
        current={section.id}
        items={SECTIONS.map((s) => (s.id === 'unresolved' ? Object.assign({}, s, { count: open }) : s))}
      />
      {section.id === 'requests' && (
        <Section title="Requests" panel={false}>
          <RequestsTable label="Requests" />
        </Section>
      )}
      {section.id === 'usage' && <UsagePanel />}
      {section.id === 'unresolved' && <UnresolvedPanel />}
      {section.id === 'audit' && (
        <Section title="Audit log" panel={false}>
          <AuditTable />
        </Section>
      )}
      {section.id === 'preview' && <PreviewPicker />}
    </Page>
  );
}

function PreviewPicker() {
  const [apps, reloadApps] = useLoad('preview-apps', (signal) => requestAll<App>('/admin/apps', { signal }));
  const [appId, setAppId] = useState('');
  return (
    <Section title="Choose an app to preview" panel={false}>
      <Show load={apps} label="Loading apps" retry={reloadApps}>
        {(page) =>
          page.items.length === 0 ? (
            <Empty>
              <p>No apps registered.</p>
            </Empty>
          ) : (
            <>
              <label class="field">
                <span>App</span>
                <select value={appId} onChange={(e) => setAppId(e.currentTarget.value)}>
                  <option value="">Choose an app</option>
                  {page.items.map((a) => (
                    <option key={a.id} value={a.id}>
                      {a.display_name} ({a.id})
                    </option>
                  ))}
                </select>
              </label>
              {appId && <AppPreview key={appId} appId={appId} />}
            </>
          )
        }
      </Show>
    </Section>
  );
}

function AppPreview({ appId }: { appId: string }) {
  const [list, reloadList] = useLoad(`preview-releases-${appId}`, (signal) => loadReleases(appId, signal));
  return (
    <Show load={list} label="Loading releases" retry={reloadList}>
      {(data) => {
        const ready = data.items.filter((r) => r.state === 'validated').flatMap((r) => (r.release ? [r.release] : []));
        return ready.length === 0 ? (
          <Empty>
            <p>This app has no validated releases to preview.</p>
          </Empty>
        ) : (
          <PreviewLauncher appId={appId} releases={ready} />
        );
      }}
    </Show>
  );
}
