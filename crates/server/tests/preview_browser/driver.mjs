import https from 'node:https';
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
import readline from 'node:readline';
import { spawn } from 'node:child_process';

const [certPath, keyPath, chromePath, baseTmp] = process.argv.slice(2);
let cfg = null;
let activeChrome = null;

const watchdog = setTimeout(() => {
  if (activeChrome) activeChrome.kill('SIGKILL');
  process.stderr.write('driver overall timeout exceeded\n');
  process.exit(124);
}, 55_000);
watchdog.unref();

const CONSOLE_HTML = '<!doctype html><body><script src="/_frame.js"></script></body>';
const CONSOLE_JS = `
window.__readyByRel = {};
window.__framesByRel = {};
window.__checkBySeq = {};
let nextSeq = 1;
window.addEventListener('message', (ev) => {
  const d = ev.data;
  if (!d || typeof d !== 'object') return;
  if (d.kind === 'ready') {
    const f = Array.from(document.querySelectorAll('iframe')).find((el) => el.contentWindow === ev.source);
    if (f) window.__framesByRel[d.release] = f;
    window.__readyByRel[d.release] = d;
  } else if (d.kind === 'check') {
    window.__checkBySeq[d.seq] = d;
  }
});
window.__openFrame = (url) => {
  const f = document.createElement('iframe');
  f.sandbox = 'allow-scripts allow-same-origin';
  f.referrerPolicy = 'no-referrer';
  f.src = url;
  document.body.appendChild(f);
};
window.__checkFrame = (rel) => {
  const seq = nextSeq++;
  window.__framesByRel[rel].contentWindow.postMessage({ cmd: 'check', seq }, '*');
  return seq;
};
`;

function siteHtml() {
  const closeScript = '<' + '/script>';
  return `<!doctype html><body><script>
window.__runProbes = async (o, protRel, pubOrigin, pubRel, siblingUrl) => {
  const res = {};
  const loadEl = (tag, attrs) => new Promise((resolve) => {
    const el = document.createElement(tag);
    const t = setTimeout(() => resolve(false), 5000);
    Object.assign(el, attrs);
    el.onload = () => { clearTimeout(t); resolve(true); };
    el.onerror = () => { clearTimeout(t); resolve(false); };
    document.body.appendChild(el);
  });
  res.directImg = await loadEl('img', { src: o + '/media/secret.svg' });
  res.directScript = await loadEl('script', { src: o + '/_r/' + protRel + '/app.js' });
  res.credCors = await loadEl('script', { crossOrigin: 'use-credentials', src: o + '/_r/' + protRel + '/app.js?c=1' });
  try { await import(o + '/_r/' + protRel + '/app.js?m=1'); res.anonProtImport = true; } catch { res.anonProtImport = false; }
  try { await import(pubOrigin + '/_r/' + pubRel + '/app.js?m=2'); res.anonPubImport = true; } catch { res.anonPubImport = false; }
  try { await import(o + '/_r/' + pubRel + '/app.js?m=3'); res.anonPubWrongHostImport = true; } catch { res.anonPubWrongHostImport = false; }
  res.srcdoc = await new Promise((resolve, reject) => {
    const f = document.createElement('iframe');
    f.sandbox = 'allow-scripts';
    const t = setTimeout(() => reject(new Error('srcdoc probe timeout')), 5000);
    window.addEventListener('message', (ev) => {
      if (ev.data?.sd) { clearTimeout(t); resolve(ev.data.sd); }
    }, { once: true });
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
    const t = setTimeout(() => { window.removeEventListener('message', onMsg); resolve({ gotMsg, timedOut: true }); }, 5000);
    window.addEventListener('message', onMsg);
    f.onload = () => { clearTimeout(t); window.removeEventListener('message', onMsg); resolve({ gotMsg, timedOut: false }); };
    f.onerror = () => { clearTimeout(t); window.removeEventListener('message', onMsg); resolve({ gotMsg, timedOut: false }); };
    f.src = siblingUrl;
    document.body.appendChild(f);
  });
  return res;
};
${closeScript}</body>`;
}

function portForHost(host) {
  if (!cfg?.ports) return null;
  if (cfg.ports[host]) return cfg.ports[host];
  const dot = host.indexOf('.');
  return dot > 0 ? cfg.ports[host.slice(dot + 1)] || null : null;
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

const httpsServer = https.createServer({ key: fs.readFileSync(keyPath), cert: fs.readFileSync(certPath) }, (req, res) => {
  const host = (req.headers.host || '').split(':')[0];
  const u = new URL(req.url, 'https://' + host);
  if (host === 'console.example.test' && u.pathname === '/_frame') {
    const ti = Number(u.searchParams.get('ti') || '0');
    res.writeHead(200, { 'content-type': 'text/html', 'content-security-policy': cfg.topos[ti].consoleCsp });
    res.end(CONSOLE_HTML);
  } else if (host === 'console.example.test' && u.pathname === '/_frame.js') {
    res.writeHead(200, { 'content-type': 'application/javascript' });
    res.end(CONSOLE_JS);
  } else if (host === 'site.example.test' && u.pathname === '/_probe') {
    res.writeHead(200, { 'content-type': 'text/html' });
    res.end(siteHtml());
  } else {
    const port = portForHost(host);
    if (port) proxy(req, res, port);
    else { res.writeHead(404); res.end('no route'); }
  }
});

const httpServer = http.createServer((req, res) => {
  const host = (req.headers.host || '').split(':')[0];
  const u = new URL(req.url, 'http://' + host);
  if (host === 'console.localhost' && u.pathname === '/_frame') {
    res.writeHead(200, { 'content-type': 'text/html', 'content-security-policy': cfg.localHttp.consoleCsp });
    res.end(CONSOLE_HTML);
  } else if (host === 'console.localhost' && u.pathname === '/_frame.js') {
    res.writeHead(200, { 'content-type': 'application/javascript' });
    res.end(CONSOLE_JS);
  } else {
    const port = portForHost(host);
    if (port) proxy(req, res, port);
    else { res.writeHead(404); res.end('no route'); }
  }
});

await new Promise((r) => httpsServer.listen(0, '127.0.0.1', r));
await new Promise((r) => httpServer.listen(0, '127.0.0.1', r));
process.stdout.write(JSON.stringify({ tlsPort: httpsServer.address().port, httpPort: httpServer.address().port }) + '\n');

const rl = readline.createInterface({ input: process.stdin });
const cfgLine = await new Promise((resolve) => rl.once('line', resolve));
rl.close();
cfg = JSON.parse(cfgLine);

async function runCdp(fn) {
  const userDir = fs.mkdtempSync(path.join(baseTmp, 'chrome-'));
  const chrome = spawn(chromePath, [
    '--headless=new', '--no-sandbox', '--disable-gpu', '--remote-debugging-port=0',
    '--ignore-certificate-errors', `--user-data-dir=${userDir}`,
    '--host-resolver-rules=MAP *.example.test 127.0.0.1, MAP *.preview-host.test 127.0.0.1, MAP *.localhost 127.0.0.1',
    'about:blank',
  ], { stdio: ['ignore', 'pipe', 'pipe'] });
  activeChrome = chrome;
  try {
    const wsUrl = await new Promise((resolve, reject) => {
      let err = '';
      const t = setTimeout(() => reject(new Error('chrome timeout: ' + err)), 15_000);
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
    const listeners = [];
    const rejectAll = (msg) => {
      for (const { reject, timer } of pending.values()) { clearTimeout(timer); reject(new Error(msg)); }
      pending.clear();
    };
    ws.addEventListener('close', () => rejectAll('cdp ws closed'));
    ws.addEventListener('error', () => rejectAll('cdp ws error'));
    ws.addEventListener('message', (ev) => {
      const m = JSON.parse(ev.data);
      if (m.id && pending.has(m.id)) {
        const { resolve, reject, timer } = pending.get(m.id);
        pending.delete(m.id);
        clearTimeout(timer);
        if (m.error) reject(new Error(m.error.message)); else resolve(m.result);
      } else if (m.method) {
        for (const l of listeners) l(m.sessionId || null, m.method, m.params);
      }
    });
    const send = (method, params = {}, sessionId) => new Promise((resolve, reject) => {
      const cur = id++;
      const timer = setTimeout(() => { pending.delete(cur); reject(new Error('cdp timeout: ' + method)); }, 10_000);
      pending.set(cur, { resolve, reject, timer });
      ws.send(JSON.stringify(sessionId ? { id: cur, method, params, sessionId } : { id: cur, method, params }));
    });
    const evalJs = async (sessionId, expr) => {
      const r = await send('Runtime.evaluate', { expression: expr, awaitPromise: true, returnByValue: true }, sessionId);
      if (r.exceptionDetails) throw new Error(JSON.stringify(r.exceptionDetails));
      return r.result.value;
    };
    const waitFor = async (sessionId, expr) => {
      let lastErr = null;
      for (let i = 0; i < 100; i++) {
        try {
          const v = await evalJs(sessionId, expr);
          if (v) return v;
        } catch (e) { lastErr = e; }
        await new Promise((r) => setTimeout(r, 50));
      }
      throw new Error('timeout waiting for ' + expr + (lastErr ? ': ' + lastErr.message : ''));
    };
    const { targetInfos } = await send('Target.getTargets');
    const page1 = targetInfos.find((t) => t.type === 'page').targetId;
    const { sessionId: s1 } = await send('Target.attachToTarget', { targetId: page1, flatten: true });
    await fn({ send, evalJs, waitFor, s1, onEvent: (fn_) => listeners.push(fn_) });
    ws.close();
  } finally {
    activeChrome = null;
    chrome.kill('SIGKILL');
    await Promise.race([
      new Promise((r) => (chrome.exitCode !== null || chrome.signalCode !== null ? r() : chrome.once('exit', r))),
      new Promise((r) => setTimeout(r, 2000)),
    ]);
    fs.rmSync(userDir, { recursive: true, force: true });
  }
}

function assert(cond, msg) { if (!cond) throw new Error(msg); }
const expMarker = (u, rel) => `${new URL(u).host}:${rel}`;

try {
  for (let ti = 0; ti < cfg.topos.length; ti++) {
    const t = cfg.topos[ti];
    await runCdp(async ({ send, evalJs, waitFor, s1, onEvent }) => {
      const conUrl = `https://console.example.test:${cfg.tlsPort}/_frame?ti=${ti}`;
      await send('Page.navigate', { url: conUrl }, s1);
      await waitFor(s1, 'typeof window.__openFrame === "function"');
      await evalJs(s1, `window.__openFrame(${JSON.stringify(t.frameAUrl)}); window.__openFrame(${JSON.stringify(t.frameBUrl)}); window.__openFrame(${JSON.stringify(t.pubFrameUrl)});`);

      const { targetId: p2 } = await send('Target.createTarget', { url: t.tabAUrl });
      const { sessionId: s2 } = await send('Target.attachToTarget', { targetId: p2, flatten: true });
      const { targetId: p3 } = await send('Target.createTarget', { url: t.tabBUrl });
      const { sessionId: s3 } = await send('Target.attachToTarget', { targetId: p3, flatten: true });

      const rFA = await waitFor(s1, `window.__readyByRel[${JSON.stringify(t.protRelA)}]`);
      const rFB = await waitFor(s1, `window.__readyByRel[${JSON.stringify(t.protRelB)}]`);
      const rPub = await waitFor(s1, `window.__readyByRel[${JSON.stringify(t.pubRel)}]`);
      const rTA = await waitFor(s2, 'window.__pvReady');
      const rTB = await waitFor(s3, 'window.__pvReady');
      assert(rFA.imgW === 16 && rFA.topNav.startsWith('blocked:'), 'rFA: ' + JSON.stringify(rFA));
      assert(rFB.imgW === 24 && rFB.topNav.startsWith('blocked:'), 'rFB: ' + JSON.stringify(rFB));
      assert(rPub.imgW === 12, 'rPub: ' + JSON.stringify(rPub));
      assert(rTA.imgW === 16 && rTB.imgW === 24, 'tabs init');

      const seqA = await evalJs(s1, `window.__checkFrame(${JSON.stringify(t.protRelA)})`);
      const seqB = await evalJs(s1, `window.__checkFrame(${JSON.stringify(t.protRelB)})`);
      const chkFA = await waitFor(s1, `window.__checkBySeq[${seqA}]`);
      const chkFB = await waitFor(s1, `window.__checkBySeq[${seqB}]`);
      const chkTA = await evalJs(s2, 'window.__checkIsolated()');
      const chkTB = await evalJs(s3, 'window.__checkIsolated()');
      for (const [label, ch, rel, w, m] of [
        ['frameA', chkFA, t.protRelA, 16, expMarker(t.frameAUrl, t.protRelA)],
        ['frameB', chkFB, t.protRelB, 24, expMarker(t.frameBUrl, t.protRelB)],
        ['tabA', chkTA, t.protRelA, 16, expMarker(t.tabAUrl, t.protRelA)],
        ['tabB', chkTB, t.protRelB, 24, expMarker(t.tabBUrl, t.protRelB)],
      ]) {
        assert(ch.release === rel && ch.lazyImgW === w && ch.ls === m && ch.idb === m && ch.cache === m && ch.cookieLen === 0, `${t.name} ${label}: ${JSON.stringify(ch)} want=${m}`);
      }
      assert(new Set([chkFA.ls, chkFB.ls, chkTA.ls, chkTB.ls]).size === 4, `${t.name} markers not distinct`);

      const { targetId: p4 } = await send('Target.createTarget', { url: 'about:blank' });
      const { sessionId: s4 } = await send('Target.attachToTarget', { targetId: p4, flatten: true });
      const evs = { issues: [], resps: new Map(), failed: [], navs: [] };
      onEvent((sid, method, params) => {
        if (sid !== s4) return;
        if (method === 'Audits.issueAdded') evs.issues.push(params.issue);
        else if (method === 'Network.responseReceived') evs.resps.set(params.requestId, {
          url: params.response.url, type: params.type, status: params.response.status,
          release: params.response.headers['x-mw-release'] || params.response.headers['X-Mw-Release'] || null,
        });
        else if (method === 'Network.loadingFailed') evs.failed.push(params);
        else if (method === 'Page.frameNavigated') evs.navs.push(params.frame);
      });
      await send('Page.enable', {}, s4);
      await send('Network.enable', {}, s4);
      await send('Audits.enable', {}, s4);
      await send('Page.navigate', { url: `https://site.example.test:${cfg.tlsPort}/_probe` }, s4);
      await waitFor(s4, 'typeof window.__runProbes === "function"');
      const mainFrameId = (await send('Page.getFrameTree', {}, s4)).frameTree.frame.id;
      evs.issues.length = 0; evs.resps.clear(); evs.failed.length = 0; evs.navs.length = 0;

      const probes = await evalJs(s4, `window.__runProbes(${JSON.stringify(t.frameAOrigin)}, ${JSON.stringify(t.protRelA)}, ${JSON.stringify(t.pubOrigin)}, ${JSON.stringify(t.pubRel)}, ${JSON.stringify(t.siblingFrameUrl)})`);
      assert(probes.directImg === false && probes.directScript === false && probes.credCors === false, t.name + ' direct probes: ' + JSON.stringify(probes));
      assert(probes.anonProtImport === false && probes.anonPubWrongHostImport === false, t.name + ' prot/wrong-host import: ' + JSON.stringify(probes));
      assert(probes.anonPubImport === t.expectPublicCrossSiteCors, t.name + ' pub import mismatch: ' + JSON.stringify(probes));
      assert(probes.srcdoc.imgOk === false && probes.srcdoc.jsOk === false, t.name + ' srcdoc: ' + JSON.stringify(probes));
      assert(probes.directFrame.gotMsg === false && !probes.directFrame.timedOut, t.name + ' directFrame: ' + JSON.stringify(probes));

      const siblingFinalUrl = new URL(t.siblingFrameUrl).origin + '/';
      let cspOk = false, netOk = false, errFrameOk = false;
      for (let i = 0; i < 40 && !(cspOk && netOk && errFrameOk); i++) {
        cspOk = evs.issues.some((is) => is.code === 'ContentSecurityPolicyIssue' && is.details?.contentSecurityPolicyIssueDetails?.violatedDirective === 'frame-ancestors' && is.details.contentSecurityPolicyIssueDetails.isReportOnly === false && is.details.contentSecurityPolicyIssueDetails.blockedURL === siblingFinalUrl);
        netOk = evs.failed.some((f) => {
          const r = evs.resps.get(f.requestId);
          return r?.type === 'Document' && r?.url === siblingFinalUrl && r?.status === 200 && r?.release === t.siblingExpectedRelease && f.errorText === 'net::ERR_BLOCKED_BY_RESPONSE';
        });
        errFrameOk = evs.navs.some((fr) => fr.parentId === mainFrameId && fr.url === 'chrome-error://chromewebdata/' && fr.unreachableUrl === siblingFinalUrl);
        if (!(cspOk && netOk && errFrameOk)) await new Promise((r) => setTimeout(r, 50));
      }
      assert(cspOk && netOk && errFrameOk, `${t.name} CDP frame-ancestors check failed csp=${cspOk} net=${netOk} err=${errFrameOk} resps=${JSON.stringify([...evs.resps.values()])}`);

      for (const tid of [p2, p3, p4]) await send('Target.closeTarget', { targetId: tid });
    });
  }

  await runCdp(async ({ send, evalJs, waitFor, s1 }) => {
    await send('Page.navigate', { url: `http://console.localhost:${cfg.httpPort}/_frame` }, s1);
    await waitFor(s1, 'typeof window.__openFrame === "function"');
    await evalJs(s1, `window.__openFrame(${JSON.stringify(cfg.localHttp.frameUrl)})`);
    const ready = await waitFor(s1, `window.__readyByRel[${JSON.stringify(cfg.localHttp.rel)}]`);
    assert(ready.imgW === 16 && ready.topNav.startsWith('blocked:'), 'localHttp ready: ' + JSON.stringify(ready));
    const seq = await evalJs(s1, `window.__checkFrame(${JSON.stringify(cfg.localHttp.rel)})`);
    const chk = await waitFor(s1, `window.__checkBySeq[${seq}]`);
    const exp = expMarker(cfg.localHttp.frameUrl, cfg.localHttp.rel);
    assert(chk.lazyImgW === 16 && chk.ls === exp && chk.idb === exp && chk.cache === exp && chk.cookieLen === 0, 'localHttp check: ' + JSON.stringify(chk));
  });

  process.stdout.write('PASS\n');
} finally {
  httpsServer.close();
  httpServer.close();
}
