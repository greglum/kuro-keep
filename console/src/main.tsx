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
import { render, type VNode } from 'preact';
import { configure, restoreReturnHash } from './lib/api.ts';
import { loadConfig, type Mode } from './lib/config.ts';

/** Only the shell the configuration selects is downloaded. Chunk URLs resolve against the entry
 *  script, so they follow a subpath host and a release-pinned `/_r/<release>/` base alike. */
function loadShell(mode: Mode): Promise<VNode> {
  return mode === 'app'
    ? import('./app/WorkbenchApp.tsx').then(({ WorkbenchApp }) => <WorkbenchApp />)
    : import('./management/Shell.tsx').then(({ ManagementShell }) => <ManagementShell />);
}

async function boot() {
  const root = document.getElementById('root');
  if (!root) return;
  const config = await loadConfig();
  configure(config);
  document.documentElement.dataset['mode'] = config.mode;
  // index.html's "Loading the console…" status stays up while the shell downloads.
  let shell: VNode;
  try {
    shell = await loadShell(config.mode);
  } catch {
    root.textContent = '';
    render(
      <p class="boot-status tone-stage" role="alert">
        The console did not finish loading. Reload the page to try again.
      </p>,
      root,
    );
    return;
  }
  root.textContent = '';
  restoreReturnHash();
  render(shell, root);
}

void boot();
