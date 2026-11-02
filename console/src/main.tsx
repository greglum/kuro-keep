import '@fontsource-variable/inter';
import './styles/tokens.css';
import './styles/base.css';
import './styles/shell.css';
import './styles/auth.css';
import './styles/forms.css';
import './styles/views.css';
import './styles/tables.css';
import './styles/controls.css';
import './styles/tasks.css';
import './styles/workbench.css';
import './styles/sql.css';
import { render } from 'preact';
import { configure, restoreReturnHash } from './lib/api.ts';
import { loadConfig } from './lib/config.ts';
import { ManagementShell } from './management/Shell.tsx';
import { WorkbenchApp } from './app/WorkbenchApp.tsx';

async function boot() {
  const root = document.getElementById('root');
  if (!root) return;
  const config = await loadConfig();
  configure(config);
  root.textContent = '';
  restoreReturnHash();
  document.documentElement.dataset['mode'] = config.mode;
  render(config.mode === 'app' ? <WorkbenchApp /> : <ManagementShell />, root);
}

void boot();
