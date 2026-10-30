/**
 * Activate or roll back with an inline confirmation. Activation can be undone by activating the
 * previous release again, so it does not need a dialog. Errors (a stale version, a refusal) show
 * beside the button.
 */
import { useAction } from '../lib/hooks.ts';
import type { Release } from '../lib/types.ts';
import { InlineConfirm } from '../components/Controls.tsx';
import { ErrorNotice } from '../components/State.tsx';
import { activate, isRollback, type ReleaseList } from './releaseStatus.ts';

export function ActivateButton({
  appId,
  list,
  release,
  onDone,
}: {
  appId: string;
  list: ReleaseList;
  release: Release;
  onDone: (live: string) => void;
}) {
  const [state, run] = useAction(
    () => activate(appId, release.release ?? '', list.release_version),
    () => onDone(release.release ?? ''),
  );
  const back = isRollback(list, release);
  const verb = back ? 'Roll back' : 'Activate';
  return (
    <span class="activate">
      <InlineConfirm
        label={
          state.status === 'pending' ? (
            `${back ? 'Rolling back' : 'Activating'}…`
          ) : (
            <>
              {verb}
              <span class="visually-hidden"> {release.release}</span>
            </>
          )
        }
        busy={state.status === 'pending'}
        confirm={
          <>
            {verb} {release.release}
          </>
        }
        onConfirm={() => void run()}
      >
        {list.active_release ? `Replaces ${list.active_release}.` : 'First release to go live.'}
      </InlineConfirm>
      {state.status === 'error' && <ErrorNotice error={state.error} retry={() => onDone('')} />}
    </span>
  );
}
