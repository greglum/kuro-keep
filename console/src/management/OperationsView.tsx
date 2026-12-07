import { Page, Section, SubNav } from '../components/Page.tsx';
import { GuardrailsView } from './GuardrailsView.tsx';
import { AuditTable } from './AuditTable.tsx';
import { RequestsTable } from './Records.tsx';
import { RequestDetail, RequestLookup } from './RequestDetail.tsx';
import { auditTargetPreset } from './recordFilters.ts';
import { href } from '../lib/router.ts';
import { UsagePanel } from './Usage.tsx';
import { UnresolvedPanel } from './Unresolved.tsx';

const SECTIONS = [
  { id: 'requests', label: 'Requests' },
  { id: 'usage', label: 'Usage' },
  { id: 'unresolved', label: 'Unresolved' },
  { id: 'guardrails', label: 'Guardrails' },
  { id: 'audit', label: 'Audit' },
];

export function OperationsView({ route }: { route: string[] }) {
  const section = SECTIONS.find((s) => s.id === route[0]) ?? SECTIONS[0];
  if (!section) return null;
  const auditTarget = section.id === 'audit' ? auditTargetPreset(route.slice(1)) : null;
  return (
    <Page title="Operations" intro={<p>Requests, spending against allowances, unresolved charges, guardrails and audit.</p>}>
      <SubNav label="Operations sections" base="operations" current={section.id} items={SECTIONS} />
      {section.id === 'requests' && (
        <>
          <Section title="Requests" panel={false}>
            <RequestLookup key={route[1] ?? ''} id={route[1]} />
            {!route[1] && <RequestsTable />}
          </Section>
          {route[1] && <RequestDetail id={route[1]} />}
        </>
      )}
      {section.id === 'usage' && <UsagePanel />}
      {section.id === 'unresolved' && <UnresolvedPanel />}
      {section.id === 'guardrails' && <GuardrailsView />}
      {section.id === 'audit' && (
        <Section title="Audit log" panel={false}>
          {auditTarget ? (
            <AuditTable key={href(...route)} target={auditTarget} />
          ) : (
            <div class="notice notice-error" role="alert">
              <p>This audit history link needs a valid target kind and ID.</p>
              <a href={href('operations', 'audit')}>Open the audit log</a>
            </div>
          )}
        </Section>
      )}
    </Page>
  );
}
