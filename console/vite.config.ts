import { defineConfig } from 'vite';
import { preact } from '@preact/preset-vite';

/**
 * Asset base. `./` (the default) makes one build work at `/` and at any subpath, because the
 * console routes in the URL hash and never changes the document path. A Workbench app release
 * build passes `/_r/<release>/` so every bundled file is pinned to that release.
 */
const env = (globalThis as { process?: { env: Record<string, string | undefined> } }).process?.env ?? {};
const base = env['CONSOLE_RELEASE_BASE'] ?? './';
if (base !== './' && !/^\/_r\/[A-Za-z0-9][A-Za-z0-9._-]{0,63}\/$/.test(base))
  throw new Error(`CONSOLE_RELEASE_BASE must be ./ or /_r/<release>/, got ${base}`);

export default defineConfig({
  base,
  plugins: [preact()],
  // main.tsx imports one shell on demand. Vite preloads that shell's shared chunk with
  // <link rel="modulepreload">, which every es2022 browser supports, so the polyfill would only add bytes.
  build: { target: 'es2022', sourcemap: false, modulePreload: { polyfill: false } },
});
