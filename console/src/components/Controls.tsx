/**
 * Small controls shared by several views: copy to clipboard, and a two-step inline confirmation
 * for changes that can be undone (activate, roll back). Changes that cannot be undone use Dialog.
 */
import type { ComponentChildren } from 'preact';
import { useEffect, useId, useRef, useState } from 'preact/hooks';
import { ago, isoOf, when } from '../lib/format.ts';

/** `detail` is added to the button's name for screen readers, to tell several copy buttons apart. */
export function CopyButton({
  text,
  label,
  detail,
  small = true,
}: {
  text: string;
  label: string;
  detail?: string;
  small?: boolean;
}) {
  const [state, setState] = useState<'idle' | 'copied' | 'failed'>('idle');
  useEffect(() => {
    if (state === 'idle') return;
    const t = setTimeout(() => setState('idle'), 2000);
    return () => clearTimeout(t);
  }, [state]);
  return (
    <>
      <button
        type="button"
        class={`button${small ? ' button-small' : ''}`}
        onClick={() => {
          if (!navigator.clipboard?.writeText) {
            setState('failed');
            return;
          }
          navigator.clipboard.writeText(text).then(
            () => setState('copied'),
            () => setState('failed'),
          );
        }}
      >
        {state === 'copied' ? 'Copied' : label}
        {detail && <span class="visually-hidden"> {detail}</span>}
      </button>
      <span class="visually-hidden" role="status">
        {state === 'copied' ? 'Copied to the clipboard' : state === 'failed' ? 'The browser blocked the clipboard' : ''}
      </span>
    </>
  );
}

/** Controls in a row that can take focus back when the one that had it goes away. */
const FOCUSABLE = 'button:not(:disabled), a[href], input:not(:disabled), select:not(:disabled), textarea:not(:disabled)';

/**
 * First press arms the action, second press runs it. Escape or Cancel disarms. Focus moves to
 * Cancel, as in a Dialog, so a repeated Enter or Space disarms instead of confirming; the confirm
 * button sits just before it (Shift+Tab). The confirm text describes both buttons. If no confirmation
 * label is provided, the opener runs the action directly. After confirming, the confirm button
 * stays until the action stops being busy. Then focus returns to the opener, or to the row's next
 * control if the opener stays disabled. A row
 * that goes away with the change leaves focus to the view's own announcement.
 */
export function InlineConfirm({
  label,
  confirm,
  onConfirm,
  busy,
  disabled,
  children,
}: {
  label: ComponentChildren;
  confirm?: ComponentChildren;
  onConfirm: () => void;
  busy?: boolean;
  disabled?: boolean;
  children?: ComponentChildren;
}) {
  const [phase, setPhase] = useState<'idle' | 'armed' | 'sent'>('idle');
  const confirmRef = useRef<HTMLButtonElement>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);
  const openerRef = useRef<HTMLButtonElement>(null);
  const rowRef = useRef<Element | null>(null);
  const textId = useId();
  const restore = () =>
    requestAnimationFrame(() => {
      const active = document.activeElement;
      if (active && active !== document.body && active.isConnected) return;
      const opener = openerRef.current;
      if (opener?.isConnected && !opener.disabled) {
        opener.focus();
        return;
      }
      const row = rowRef.current;
      if (row?.isConnected) row.querySelector<HTMLElement>(FOCUSABLE)?.focus();
    });
  useEffect(() => {
    if (phase === 'armed') cancelRef.current?.focus();
  }, [phase]);
  useEffect(() => {
    if (phase !== 'sent' || busy) return;
    setPhase('idle');
    restore();
  }, [phase, busy]);
  if (phase === 'idle')
    return (
      <button
        ref={openerRef}
        type="button"
        class="button button-small"
        disabled={disabled}
        aria-disabled={busy || undefined}
        onClick={() => {
          if (busy) return;
          if (confirm == null) onConfirm();
          else setPhase('armed');
        }}
      >
        {label}
      </button>
    );
  const disarm = () => {
    setPhase('idle');
    restore();
  };
  const onEscape = (e: KeyboardEvent) => {
    if (e.key === 'Escape' && phase === 'armed') disarm();
  };
  const sent = phase === 'sent';
  return (
    <span class="confirm">
      {children && (
        <span class="confirm-text" id={textId}>
          {children}
        </span>
      )}
      <button
        ref={confirmRef}
        type="button"
        class="button button-small button-primary"
        aria-describedby={children ? textId : undefined}
        aria-disabled={sent || busy || disabled || undefined}
        onKeyDown={onEscape}
        onClick={() => {
          if (sent || busy || disabled) return;
          rowRef.current = confirmRef.current?.closest('tr, li') ?? confirmRef.current?.parentElement?.parentElement ?? null;
          setPhase('sent');
          onConfirm();
        }}
      >
        {sent ? label : confirm}
      </button>
      {!sent && (
        <button
          ref={cancelRef}
          type="button"
          class="button button-small button-quiet"
          aria-describedby={children ? textId : undefined}
          onKeyDown={onEscape}
          onClick={disarm}
        >
          Cancel
        </button>
      )}
    </span>
  );
}

/** Binary administrative state uses the same colors and labels throughout the Console. */
export function StatusBadge({ enabled }: { enabled: boolean }) {
  return <span class={enabled ? 'badge badge-ok' : 'badge badge-off'}>{enabled ? 'Enabled' : 'Disabled'}</span>;
}

/** Relative time ("5 minutes ago") with the exact time as its title and machine value. */
export function Time({ value }: { value: string | number | null | undefined }) {
  if (value == null || value === '') return null;
  return (
    <time dateTime={isoOf(value)} title={when(value)}>
      {ago(value)}
    </time>
  );
}

/**
 * A form's submit button. While `busy` it is aria-disabled, not disabled: a disabled button that
 * has focus drops it to the page body. Clicks and Enter in a field are ignored while busy.
 * `disabled` is for a form that is not ready to send at all.
 */
export function SubmitButton({
  busy,
  disabled,
  class: cls = 'button button-primary',
  describedBy,
  children,
}: {
  busy: boolean;
  disabled?: boolean;
  class?: string;
  describedBy?: string;
  children: ComponentChildren;
}) {
  return (
    <button
      type="submit"
      class={cls}
      disabled={disabled}
      aria-disabled={busy || undefined}
      aria-describedby={describedBy}
      onClick={(e) => {
        if (busy) e.preventDefault();
      }}
    >
      {children}
    </button>
  );
}

export function FormActions({
  busy,
  onCancel,
  children,
}: {
  busy: boolean;
  onCancel: (() => void) | undefined;
  children: ComponentChildren;
}) {
  return (
    <div class="form-actions">
      <SubmitButton busy={busy}>{children}</SubmitButton>
      {onCancel && (
        <button type="button" class="button" onClick={onCancel}>
          Cancel
        </button>
      )}
    </div>
  );
}

/** Ctrl+Enter or Cmd+Enter in a textarea submits its form, as in most chat and query tools, unless
 *  the form is busy (SubmitButton). */
export function submitOnModEnter(e: KeyboardEvent): void {
  if (e.key !== 'Enter' || !(e.metaKey || e.ctrlKey)) return;
  const form = (e.currentTarget as HTMLElement | null)?.closest('form');
  if (!form) return;
  e.preventDefault();
  if (form.querySelector('[type="submit"][aria-disabled="true"]')) return;
  form.requestSubmit();
}
