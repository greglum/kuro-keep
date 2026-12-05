import { FormActions } from '../components/Controls.tsx';
import { ActionStatus, useFieldFeedback } from '../components/State.tsx';
import { request } from '../lib/api.ts';
import { useAction, type ActionState } from '../lib/hooks.ts';
import type { Resource, ResourceKind } from '../lib/types.ts';

/** The ID and name a new resource is created with, as the form read them. */
export type NewResource = { kind: ResourceKind; id: string; display_name: string };

/**
 * Save a resource form: create `identity` with `config`, or, when `existing` is set, add a revision
 * of it against the revision the form was opened on (the identity is then ignored). `onDone` gets
 * the saved revision. A save started while one is pending is ignored (useAction).
 */
export function useResourceSave(existing: Resource | undefined, onDone: (revision: number) => void) {
  return useAction(
    (config: Record<string, unknown>, identity: NewResource) =>
      existing
        ? request<Resource>(`/admin/resources/${encodeURIComponent(existing.id)}/revisions`, {
            method: 'POST',
            body: { config, expected_revision: existing.current_revision },
          })
        : request<Resource>('/admin/resources', { method: 'POST', body: { ...identity, config } }),
    (r) => onDone(r.current_revision),
  );
}

export function NewResourceIdentity({ formId, state }: { formId: string; state: ActionState<Resource> }) {
  const fields = useFieldFeedback(state, { id: `${formId}-id-error` });
  return (
    <div class="form-row">
      <label class="field">
        <span>Resource ID</span>
        <input
          name="id"
          required
          pattern="[a-z][a-z0-9\-]{1,39}"
          autocomplete="off"
          spellcheck={false}
          {...fields.props('id')}
        />
        {fields.error('id')}
      </label>
      <label class="field">
        <span>Name</span>
        <input {...fields.props('display_name')} name="display_name" required autocomplete="off" />
        {fields.error('display_name')}
      </label>
    </div>
  );
}

export function ResourceFormEnd({
  state,
  revising,
  createLabel,
  onCancel,
}: {
  state: ActionState<Resource>;
  revising: boolean;
  createLabel: 'Add resource' | 'Add model';
  onCancel: (() => void) | undefined;
}) {
  return (
    <>
      <ActionStatus
        state={state}
        inline={revising ? ['display_name'] : ['id', 'display_name']}
        pending="Saving"
        success={(r) => <p>Saved revision {r.current_revision}.</p>}
      />
      <FormActions busy={state.status === 'pending'} onCancel={onCancel}>
        {revising ? 'Save revision' : createLabel}
      </FormActions>
    </>
  );
}
