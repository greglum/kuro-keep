import { FormActions } from '../components/Controls.tsx';
import { ActionStatus, useFieldFeedback } from '../components/State.tsx';
import type { ActionState } from '../lib/hooks.ts';
import type { Resource } from '../lib/types.ts';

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
