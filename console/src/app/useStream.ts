import { useCallback, useEffect, useRef, useState } from 'preact/hooks';
import { idleStream, streamGenerate, type GenerateBody, type StreamState } from '../lib/stream.ts';

/** One streamed generation at a time, with a Stop that aborts the request. */
export function useStream() {
  const [s, setS] = useState<StreamState>(idleStream);
  const ctrlRef = useRef<AbortController | null>(null);
  useEffect(() => () => ctrlRef.current?.abort(), []);
  const start = useCallback((resource: string, body: GenerateBody) => {
    ctrlRef.current?.abort();
    const c = new AbortController();
    ctrlRef.current = c;
    return streamGenerate(resource, body, c.signal, (next) => {
      if (ctrlRef.current === c) setS(next);
    });
  }, []);
  const cancel = useCallback(() => ctrlRef.current?.abort(), []);
  return { s, start, cancel };
}
