/**
 * Disclosure form to create a new versioned prompt template.
 */
import { useState } from 'preact/hooks';
import { request } from '../lib/api.ts';
import { useAction } from '../lib/hooks.ts';
import type { App, PromptDetail } from '../lib/types.ts';
import { SubmitButton } from '../components/Controls.tsx';
import { ActionStatus, useFieldFeedback } from '../components/State.tsx';
import { buildPromptBody, extractAllPlaceholders } from './promptBody.ts';

function detectAllVars(system: string, user: string): string[] {
  const res = extractAllPlaceholders(system, user);
  return res.ok ? res.names : [];
}

export function CreatePromptForm({
  apps,
  onCreated,
}: {
  apps: App[];
  onCreated: (createdId: string) => void;
}) {
  const [id, setId] = useState('');
  const [name, setName] = useState('');
  const [description, setDescription] = useState('');
  const [appId, setAppId] = useState('');
  const [tags, setTags] = useState('');
  const [sysTpl, setSysTpl] = useState('');
  const [usrTpl, setUsrTpl] = useState('');
  const [defaultModel, setDefaultModel] = useState('');
  const [defaultMaxTokens, setDefaultMaxTokens] = useState('');

  const builtCreate = buildPromptBody({
    id,
    display_name: name,
    description,
    app_id: appId,
    tags,
    system_template: sysTpl,
    user_template: usrTpl,
    default_model: defaultModel,
    default_max_tokens: defaultMaxTokens,
  });

  const [createState, createPrompt, resetCreate] = useAction(
    (body: Record<string, unknown>) =>
      request<PromptDetail>('/admin/prompts', { method: 'POST', body }).then((r) => {
        setId('');
        setName('');
        setDescription('');
        setTags('');
        setSysTpl('');
        setUsrTpl('');
        onCreated(r.data.id);
        return r;
      }),
  );

  const detectedCreateVars = detectAllVars(sysTpl, usrTpl);

  const fields = useFieldFeedback(createState);
  return (
    <details class="disclosure">
      <summary>Create prompt</summary>
      <form
        class="form"
        onSubmit={(e) => {
          e.preventDefault();
          if (builtCreate.ok) void createPrompt(builtCreate.body);
        }}
        onChange={() => {
          if (createState.status !== 'pending') resetCreate();
        }}
      >
        <div class="form-grid">
          <label class="field">
            <span>Prompt ID</span>
            <input {...fields.props('id')} value={id} onInput={(e) => setId(e.currentTarget.value)} placeholder="support-triage" required />
            {fields.error('id')}
          </label>
          <label class="field">
            <span>Display name</span>
            <input {...fields.props('display_name')} value={name} onInput={(e) => setName(e.currentTarget.value)} placeholder="Support Triage" required />
            {fields.error('display_name')}
          </label>
          <label class="field">
            <span>App scope</span>
            <select {...fields.props('app_id')} value={appId} onChange={(e) => setAppId(e.currentTarget.value)}>
              <option value="">All apps (global)</option>
              {apps.map((a) => (
                <option key={a.id} value={a.id}>
                  {a.display_name} ({a.id})
                </option>
              ))}
            </select>
            {fields.error('app_id')}
          </label>
          <label class="field">
            <span>Tags (comma-separated)</span>
            <input {...fields.props('/tags')} value={tags} onInput={(e) => setTags(e.currentTarget.value)} placeholder="support, prod" />
            {fields.error('/tags')}
          </label>
          <label class="field">
            <span>Default model (optional)</span>
            <input {...fields.props('default_model')} value={defaultModel} onInput={(e) => setDefaultModel(e.currentTarget.value)} />
            {fields.error('default_model')}
          </label>
          <label class="field">
            <span>Default max tokens (optional)</span>
            <input
              {...fields.props('default_max_tokens')}
              value={defaultMaxTokens}
              onInput={(e) => setDefaultMaxTokens(e.currentTarget.value)}
              inputMode="numeric"
            />
            {fields.error('default_max_tokens')}
          </label>
        </div>
        <label class="field">
          <span>Description</span>
          <input {...fields.props('description')} value={description} onInput={(e) => setDescription(e.currentTarget.value)} />
          {fields.error('description')}
        </label>
        <label class="field">
          <span>System template</span>
          <textarea
            {...fields.props('system_template')}
            rows={3}
            value={sysTpl}
            onInput={(e) => setSysTpl(e.currentTarget.value)}
            placeholder="You are a concise assistant for {{ product }}."
          />
          {fields.error('system_template')}
        </label>
        <label class="field">
          <span>User template</span>
          <textarea
            {...fields.props('user_template')}
            rows={3}
            value={usrTpl}
            onInput={(e) => setUsrTpl(e.currentTarget.value)}
            placeholder="Answer question: {{ question }}"
          />
          {fields.error('user_template')}
        </label>
        {detectedCreateVars.length > 0 && <p class="small">Detected variables: {detectedCreateVars.join(', ')}</p>}
        {!builtCreate.ok && (id.trim() !== '' || name.trim() !== '') && <p class="small">{builtCreate.error}</p>}
        <ActionStatus state={createState} inline={['system_template', 'user_template', 'default_model', 'default_max_tokens', 'id', 'display_name', 'app_id', '/tags', 'description']} pending="Creating prompt" />
        <div class="form-actions">
          <SubmitButton busy={createState.status === 'pending'} disabled={!builtCreate.ok}>
            Create prompt
          </SubmitButton>
        </div>
      </form>
    </details>
  );
}
