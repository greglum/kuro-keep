import { Page, Section, SubNav } from '../components/Page.tsx';
import { GuardrailsView } from './GuardrailsView.tsx';
import { AuditTable } from './AuditTable.tsx';
import { RequestsTable } from './Records.tsx';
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
  return (
    <Page title="Operations" intro={<p>Requests, spending against allowances, unresolved charges, guardrails and audit.</p>}>
      <SubNav label="Operations sections" base="operations" current={section.id} items={SECTIONS} />
      {section.id === 'requests' && (
        <Section title="Requests" panel={false}>
          <RequestsTable />
        </Section>
      )}
      {section.id === 'usage' && <UsagePanel />}
      {section.id === 'unresolved' && <UnresolvedPanel />}
      {section.id === 'guardrails' && <GuardrailsView />}
      {section.id === 'audit' && (
        <Section title="Audit log" panel={false}>
          <AuditTable />
        </Section>
      )}
    </Page>
  );
}
