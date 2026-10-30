import { useState } from 'preact/hooks';
import { request, type Page as ListPage } from '../lib/api.ts';
import { useLoad } from '../lib/hooks.ts';
import type { App, Release } from '../lib/types.ts';
import { Page, Section, SubNav } from '../components/Page.tsx';
import { Empty, Show } from '../components/State.tsx';
import { AuditTable, RequestsTable } from './Records.tsx';
import { UsagePanel } from './Usage.tsx';
import { UnresolvedPanel } from './Unresolved.tsx';
import { PreviewLauncher } from './Preview.tsx';

const SECTIONS = [
  { id: 'requests', label: 'Requests' },
  { id: 'usage', label: 'Usage and allowances' },
  { id: 'unresolved', label: 'Unresolved charges' },
  { id: 'audit', label: 'Audit log' },
  { id: 'preview', label: 'Preview' },
];

export function OperationsView({ route }: { route: string[] }) {
  const section = SECTIONS.find((s) => s.id === route[0]) ?? SECTIONS[0];
  if (!section) return null;
  return (
    <Page title="Operations" intro={<p>Request metadata, spending against allowances, reconciliation and the audit log.</p>}>
      <SubNav label="Operations sections" base="operations" current={section.id} items={SECTIONS} />
      {section.id === 'requests' && (
        <Section title="Requests">
          <RequestsTable label="Requests" />
        </Section>
      )}
      {section.id === 'usage' && <UsagePanel />}
      {section.id === 'unresolved' && <UnresolvedPanel />}
      {section.id === 'audit' && (
        <Section title="Audit log">
          <AuditTable />
        </Section>
      )}
      {section.id === 'preview' && <PreviewPicker />}
    </Page>
  );
}

function PreviewPicker() {
  const [apps] = useLoad('preview-apps', (signal) => request<ListPage<App>>('/admin/apps', { signal, query: { limit: 200 } }));
  const [appId, setAppId] = useState('');
  return (
    <Section title="Choose an app to preview">
      <Show load={apps} label="Loading apps">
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
  const [list] = useLoad(`preview-releases-${appId}`, (signal) =>
    request<{ items: Release[] }>(`/admin/apps/${encodeURIComponent(appId)}/releases`, { signal, query: { limit: 200 } }),
  );
  return (
    <Show load={list} label="Loading releases">
      {(data) => {
        const ready = data.items.filter((r) => r.state === 'validated' || r.state === 'active').flatMap((r) => (r.release ? [r.release] : []));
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
