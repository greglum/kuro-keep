import https from 'node:https';
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
import readline from 'node:readline';
import { spawn } from 'node:child_process';

const [certPath, keyPath, chromePath, baseTmp] = process.argv.slice(2);
let cfg = null;

function consoleHtml(url) {
  return `<!doctype html><script>window.__pvMsg = null; window.addEventListener('message', (e) => { window.__pvMsg = e.data; });</script><iframe sandbox="allow-scripts allow-same-origin" referrerpolicy="no-referrer" src=${JSON.stringify(url)}></iframe>`;
}

function siteHtml() {
  const closeScript = '<' + '/script>';
  return `<!doctype html><body><script>
window.__runProbes = async (o, protRel, pubRel) => {
  const res = {};
  const loadEl = (tag, attrs, parent = document.body) => new Promise((resolve) => {
    const el = document.createElement(tag);
    Object.assign(el, attrs);
    el.onload = () => resolve(true);
    el.onerror = () => resolve(false);
    parent.appendChild(el);
  });
  res.directImg = await loadEl('img', { src: o + '/media/secret.svg' });
  res.directScript = await loadEl('script', { src: o + '/_r/' + protRel + '/app.js' });
  res.credCors = await loadEl('script', { crossOrigin: 'use-credentials', src: o + '/_r/' + protRel + '/app.js?c=1' });
  try { await import(o + '/_r/' + protRel + '/app.js?m=1'); res.anonProtImport = true; } catch { res.anonProtImport = false; }
  try { await import(o + '/_r/' + pubRel + '/app.js?m=2'); res.anonPubImport = true; } catch { res.anonPubImport = false; }
  res.srcdoc = await new Promise((resolve) => {
    const f = document.createElement('iframe');
    f.sandbox = 'allow-scripts';
    window.__sd = null;
    window.addEventListener('message', (ev) => { if (ev.data?.sd) { window.__sd = ev.data.sd; resolve(ev.data.sd); } });
    f.srcdoc = '<script>let imgOk=null,jsOk=null;const chk=()=>{if(imgOk!==null&&jsOk!==null)parent.postMessage({sd:{imgOk,jsOk}},"*")};' +
      '<' + '/script><img src="' + o + '/media/secret.svg?sd=1" onload="imgOk=true;chk()" onerror="imgOk=false;chk()">' +
      '<script src="' + o + '/_r/' + protRel + '/app.js?sd=1" onload="jsOk=true;chk()" onerror="jsOk=false;chk()">' + '<' + '/script>';
    document.body.appendChild(f);
  });
  res.directFrame = await new Promise((resolve) => {
    const f = document.createElement('iframe');
    f.sandbox = 'allow-scripts allow-same-origin';
    let gotMsg = false;
    const onMsg = (ev) => { if (ev.data?.release) gotMsg = true; };
    window.addEventListener('message', onMsg);
    f.src = o + '/';
    document.body.appendChild(f);
    setTimeout(() => {
      window.removeEventListener('message', onMsg);
      let docAccess = true;
      try { void f.contentWindow.document.body.innerHTML; } catch { docAccess = false; }
      resolve({ gotMsg, docAccess });
    }, 500);
  });
  return res;
};
${closeScript}</body>`;
}

function proxy(req, res, port) {
  const chunks = [];
  req.on('data', (c) => chunks.push(c));
  req.on('end', () => {
    const up = http.request({ host: '127.0.0.1', port, method: req.method, path: req.url, headers: req.headers }, (ur) => {
      res.writeHead(ur.statusCode, ur.headers);
      ur.pipe(res);
    });
    up.on('error', (e) => { res.writeHead(502); res.end(String(e)); });
    up.end(Buffer.concat(chunks));
  });
}

const server = https.createServer({ key: fs.readFileSync(keyPath), cert: fs.readFileSync(certPath) }, (req, res) => {
  const host = (req.headers.host || '').split(':')[0];
  const u = new URL(req.url, 'https://' + host);
  if (host === 'console.example.test' && u.pathname === '/_frame') {
    res.writeHead(200, { 'content-type': 'text/html' });
    res.end(consoleHtml(u.searchParams.get('url') || ''));
  } else if (host === 'site.example.test' && u.pathname === '/_probe') {
    res.writeHead(200, { 'content-type': 'text/html' });
    res.end(siteHtml());
  } else if (cfg && cfg.ports[host]) {
    proxy(req, res, cfg.ports[host]);
  } else {
    res.writeHead(404);
    res.end('no route');
  }
});

await new Promise((r) => server.listen(0, '127.0.0.1', r));
process.stdout.write(JSON.stringify({ tlsPort: server.address().port }) + '\n');

const rl = readline.createInterface({ input: process.stdin });
const cfgLine = await new Promise((resolve) => rl.once('line', resolve));
rl.close();
cfg = JSON.parse(cfgLine);

async function runCdp(fn) {
  const userDir = fs.mkdtempSync(path.join(baseTmp, 'chrome-'));
  const chrome = spawn(chromePath, [
    '--headless=new', '--no-sandbox', '--disable-gpu', '--remote-debugging-port=0',
    '--ignore-certificate-errors', `--user-data-dir=${userDir}`,
    '--host-resolver-rules=MAP *.example.test 127.0.0.1, MAP *.preview-host.test 127.0.0.1',
    'about:blank',
  ], { stdio: ['ignore', 'pipe', 'pipe'] });
  try {
    const wsUrl = await new Promise((resolve, reject) => {
      let err = '';
      const t = setTimeout(() => reject(new Error('chrome timeout: ' + err)), 15000);
      chrome.stderr.on('data', (d) => {
        err += d.toString();
        const m = err.match(/DevTools listening on (ws:\/\/\S+)/);
        if (m) { clearTimeout(t); resolve(m[1]); }
      });
      chrome.once('exit', (code) => { clearTimeout(t); reject(new Error('chrome exited ' + code + ': ' + err)); });
    });
    const ws = new WebSocket(wsUrl);
    await new Promise((r) => ws.addEventListener('open', r));
    let id = 1;
    const pending = new Map();
    ws.addEventListener('message', (ev) => {
      const m = JSON.parse(ev.data);
      if (m.id && pending.has(m.id)) {
        const { resolve, reject } = pending.get(m.id);
        pending.delete(m.id);
        if (m.error) reject(new Error(m.error.message)); else resolve(m.result);
      }
    });
    const send = (method, params = {}, sessionId) => new Promise((resolve, reject) => {
      const cur = id++;
      pending.set(cur, { resolve, reject });
      ws.send(JSON.stringify(sessionId ? { id: cur, method, params, sessionId } : { id: cur, method, params }));
    });
    const evalJs = async (sessionId, expr) => {
      const r = await send('Runtime.evaluate', { expression: expr, awaitPromise: true, returnByValue: true }, sessionId);
      if (r.exceptionDetails) throw new Error(JSON.stringify(r.exceptionDetails));
      return r.result.value;
    };
    const waitFor = async (sessionId, expr) => {
      let lastErr = null;
      for (let i = 0; i < 80; i++) {
        try {
          const v = await evalJs(sessionId, expr);
          if (v) return v;
        } catch (e) {
          lastErr = e;
        }
        await new Promise((r) => setTimeout(r, 50));
      }
      throw new Error('timeout waiting for ' + expr + (lastErr ? ': ' + lastErr.message : ''));
    };
    const { targetInfos } = await send('Target.getTargets');
    const page1 = targetInfos.find((t) => t.type === 'page').targetId;
    const { sessionId: s1 } = await send('Target.attachToTarget', { targetId: page1, flatten: true });
    await fn({ send, evalJs, waitFor, s1 });
    ws.close();
  } finally {
    chrome.kill('SIGKILL');
    fs.rmSync(userDir, { recursive: true, force: true });
  }
}

function assert(cond, msg) { if (!cond) throw new Error(msg); }

try {
  for (const t of cfg.topos) {
    await runCdp(async ({ send, evalJs, waitFor, s1 }) => {
      const conBase = `https://console.example.test:${cfg.tlsPort}/_frame?url=`;
      await send('Page.navigate', { url: conBase + encodeURIComponent(t.pubFramedUrl) }, s1);
      const pubMsg = await waitFor(s1, 'window.__pvMsg');
      assert(pubMsg.release === t.pubRel && pubMsg.imgW === 16 && pubMsg.cookieLen === 0 && pubMsg.stored === t.pubRel, 'pub frame: ' + JSON.stringify(pubMsg));
      assert(pubMsg.topNav.startsWith('blocked:'), 'pub topNav: ' + JSON.stringify(pubMsg));

      await evalJs(s1, 'window.__pvMsg = null');
      await send('Page.navigate', { url: conBase + encodeURIComponent(t.protFramedUrl) }, s1);
      const protMsg = await waitFor(s1, 'window.__pvMsg');
      assert(protMsg.release === t.protRel && protMsg.imgW === 16 && protMsg.cookieLen === 0, 'prot frame: ' + JSON.stringify(protMsg));
      assert(protMsg.prevStorage === null, 'storage not cleared across framed opens: ' + JSON.stringify(protMsg));

      const { targetId: p2 } = await send('Target.createTarget', { url: t.protTopUrl });
      const { sessionId: s2 } = await send('Target.attachToTarget', { targetId: p2, flatten: true });
      const topMsg = await waitFor(s2, 'window.__topReady');
      assert(topMsg.release === t.protRel && topMsg.imgW === 16 && topMsg.cookieLen === 0, 'top open: ' + JSON.stringify(topMsg));

      await send('Page.navigate', { url: `https://site.example.test:${cfg.tlsPort}/_probe` }, s1);
      await waitFor(s1, 'typeof window.__runProbes === "function"');
      const probes = await evalJs(s1, `window.__runProbes(${JSON.stringify(t.previewOrigin)}, ${JSON.stringify(t.protRel)}, ${JSON.stringify(t.pubRel)})`);
      assert(probes.directImg === false, t.name + ' directImg leaked: ' + JSON.stringify(probes));
      assert(probes.directScript === false, t.name + ' directScript leaked: ' + JSON.stringify(probes));
      assert(probes.credCors === false, t.name + ' credCors leaked: ' + JSON.stringify(probes));
      assert(probes.anonProtImport === false, t.name + ' anonProtImport leaked: ' + JSON.stringify(probes));
      assert(probes.anonPubImport === t.expectPublicCrossSiteCors, t.name + ' anonPubImport mismatch: ' + JSON.stringify(probes));
      assert(probes.srcdoc.imgOk === false && probes.srcdoc.jsOk === false, t.name + ' srcdoc leaked: ' + JSON.stringify(probes));
      assert(probes.directFrame.gotMsg === false && probes.directFrame.docAccess === false, t.name + ' directFrame leaked: ' + JSON.stringify(probes));
      await send('Target.closeTarget', { targetId: p2 });
    });
  }
  process.stdout.write('PASS\n');
} finally {
  server.close();
}
