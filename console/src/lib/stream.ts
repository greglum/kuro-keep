/**
 * Streamed generation: POST with fetch, then parse the SSE body from a ReadableStream.
 * Events: `start` (request id, model, release), `delta` (text), `usage`, then exactly one
 * `done` or `error`. A stream that ends without a terminal event is reported as cut off, never
 * as success.
 */
import { apiUrl, errorFrom, idempotencyKey, isAbortError, mutationHeaders, refreshCsrf } from './api.ts';

export interface StreamUsage {
  input_tokens?: number | null;
  output_tokens?: number | null;
  /** reserved, dispatched, settled, released_no_charge or unresolved. */
  state?: string;
  cost_micros?: number | null;
}

export interface StreamState {
  phase: 'idle' | 'streaming' | 'done' | 'error' | 'cancelled' | 'cut_off';
  text: string;
  requestId: string;
  model: string;
  release: string;
  usage: StreamUsage | null;
  error: { code: string; message: string } | null;
  idempotencyKey: string;
  persisted?: boolean | null;
}

export const idleStream: StreamState = {
  phase: 'idle',
  text: '',
  requestId: '',
  model: '',
  release: '',
  usage: null,
  error: null,
  idempotencyKey: '',
  persisted: null,
};

export interface SseEvent {
  event: string;
  data: string;
}

/**
 * Split a buffer into complete SSE events; returns the unparsed remainder.
 * When `streaming` is true, a trailing lone `\r` stays in `rest` so a `\r\n` split across chunks
 * is not normalized into `\n\n` early.
 */
export function parseSse(buffer: string, streaming = false): { events: SseEvent[]; rest: string } {
  const events: SseEvent[] = [];
  const holdCr = streaming && buffer.endsWith('\r');
  const head = holdCr ? buffer.slice(0, -1) : buffer;
  const blocks = head.replace(/\r\n?/g, '\n').split('\n\n');
  const rest = (blocks.pop() ?? '') + (holdCr ? '\r' : '');
  for (const block of blocks) {
    let event = 'message';
    const data: string[] = [];
    for (const line of block.split('\n')) {
      if (line.startsWith(':')) continue;
      const colon = line.indexOf(':');
      const field = colon === -1 ? line : line.slice(0, colon);
      const value = colon === -1 ? '' : line.slice(colon + 1).replace(/^ /, '');
      if (field === 'event') event = value;
      else if (field === 'data') data.push(value);
    }
    if (data.length > 0 || event !== 'message') events.push({ event, data: data.join('\n') });
  }
  return { events, rest };
}

function json(data: string): Record<string, unknown> {
  try {
    const v: unknown = JSON.parse(data);
    return v && typeof v === 'object' ? (v as Record<string, unknown>) : {};
  } catch {
    return {};
  }
}

const str = (v: unknown): string => (typeof v === 'string' ? v : '');

/** `POST /models/{resource}/generate`. The system prompt is top level; messages are user or assistant. */
export interface GenerateBody {
  system?: string;
  messages: { role: 'user' | 'assistant'; content: string }[];
  max_tokens: number;
}

/** `POST /threads/{id}/turns`. */
export interface ThreadTurnBody {
  resource: string;
  content: string;
  max_tokens: number;
  parent_id?: string;
}

export async function streamGenerate(
  resource: string,
  body: GenerateBody,
  signal: AbortSignal,
  onUpdate: (s: StreamState) => void,
): Promise<StreamState> {
  return streamSse(`/models/${encodeURIComponent(resource)}/generate`, body, signal, onUpdate);
}

export async function streamThreadTurn(
  threadId: string,
  body: ThreadTurnBody,
  signal: AbortSignal,
  onUpdate: (s: StreamState) => void,
): Promise<StreamState> {
  return streamSse(`/threads/${encodeURIComponent(threadId)}/turns`, body, signal, onUpdate);
}

async function streamSse(
  path: string,
  body: unknown,
  signal: AbortSignal,
  onUpdate: (s: StreamState) => void,
): Promise<StreamState> {
  const key = idempotencyKey();
  let s: StreamState = { ...idleStream, phase: 'streaming', idempotencyKey: key };
  const emit = (patch: Partial<StreamState>) => {
    s = { ...s, ...patch };
    onUpdate(s);
  };
  emit({});
  try {
    const send = () =>
      fetch(apiUrl(path), {
        method: 'POST',
        credentials: 'same-origin',
        headers: mutationHeaders({
          'content-type': 'application/json',
          accept: 'text/event-stream',
          'idempotency-key': key,
        }),
        body: JSON.stringify(body),
        signal,
      });
    let res = await send();
    if (!res.ok) {
      const err = await errorFrom(res);
      if (signal.aborted) {
        emit({ phase: 'cancelled' });
        return s;
      }
      if (err.code === 'csrf_failed') {
        const refreshed = await refreshCsrf(signal);
        if (signal.aborted) {
          emit({ phase: 'cancelled' });
          return s;
        }
        if (refreshed) {
          res = await send();
        } else {
          emit({ phase: 'error', requestId: err.requestId, error: { code: err.code, message: err.message } });
          return s;
        }
      } else {
        emit({ phase: 'error', requestId: err.requestId, error: { code: err.code, message: err.message } });
        return s;
      }
    }
    if (!res.ok || !res.body) {
      if (!res.ok) {
        const err = await errorFrom(res);
        if (signal.aborted) {
          emit({ phase: 'cancelled' });
          return s;
        }
        emit({ phase: 'error', requestId: err.requestId, error: { code: err.code, message: err.message } });
      } else {
        emit({
          phase: 'error',
          requestId: res.headers.get('x-mw-request-id') ?? '',
          error: { code: 'unavailable', message: 'The stream closed without a response body.' },
        });
      }
      return s;
    }
    emit({ requestId: res.headers.get('x-mw-request-id') ?? '' });
    const reader = res.body.pipeThrough(new TextDecoderStream()).getReader();
    let buffer = '';
    // Applies events in order and reports whether a terminal event (done or error) arrived.
    // Events after the first terminal event are ignored.
    const apply = (events: SseEvent[]): boolean => {
      for (const ev of events) {
        const d = json(ev.data);
        if (ev.event === 'start')
          emit({ requestId: str(d['request_id']) || s.requestId, model: str(d['model']), release: str(d['release']) });
        else if (ev.event === 'delta') emit({ text: s.text + str(d['text']) });
        else if (ev.event === 'usage') emit({ usage: d as StreamUsage });
        else if (ev.event === 'done')
          emit({
            phase: 'done',
            persisted: typeof d['persisted'] === 'boolean' ? d['persisted'] : null,
          });
        else if (ev.event === 'error')
          emit({
            phase: 'error',
            requestId: str(d['request_id']) || s.requestId,
            error: { code: str(d['code']), message: str(d['message']) || 'The answer stopped with an error.' },
          });
        if (s.phase === 'done' || s.phase === 'error') return true;
      }
      return false;
    };
    for (;;) {
      const { value, done } = await reader.read();
      if (done) {
        if (buffer) apply(parseSse(buffer, false).events);
        break;
      }
      const parsed = parseSse(buffer + value, true);
      buffer = parsed.rest;
      if (apply(parsed.events)) {
        // The answer is final. Stop reading so a later connection reset cannot mark it cut off.
        reader.cancel().catch(() => {});
        return s;
      }
    }
    if (s.phase === 'streaming') emit({ phase: 'cut_off' });
  } catch (err) {
    if (signal.aborted || isAbortError(err)) emit({ phase: 'cancelled' });
    else emit({ phase: 'cut_off' });
  }
  return s;
}
