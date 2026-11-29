const rel = "__RELEASE__";
const marker = window.location.host + ":" + rel;

function idbOp(mode, fn) {
  return new Promise((resolve, reject) => {
    const req = indexedDB.open("pv_db", 1);
    req.onupgradeneeded = () => {
      if (!req.result.objectStoreNames.contains("kv")) {
        req.result.createObjectStore("kv");
      }
    };
    req.onerror = () => reject(req.error || new Error("idb open"));
    req.onsuccess = () => {
      const db = req.result;
      const tx = db.transaction("kv", mode);
      const r = fn(tx.objectStore("kv"));
      r.onerror = () => {
        db.close();
        reject(r.error || new Error("idb op"));
      };
      r.onsuccess = () => {
        const val = r.result ?? null;
        tx.oncomplete = () => {
          db.close();
          resolve(val);
        };
      };
    };
  });
}

async function seedAll() {
  localStorage.setItem("pv_marker", marker);
  await idbOp("readwrite", (s) => s.put(marker, "marker"));
  const c = await caches.open("pv_cache");
  await c.put(
    "/_marker",
    new Response(marker, { headers: { "content-type": "text/plain" } }),
  );
}

function readLazyImgWidth() {
  return new Promise((resolve, reject) => {
    const t = setTimeout(() => reject(new Error("lazy img timeout")), 4000);
    const img = new Image();
    img.onload = () => {
      clearTimeout(t);
      resolve(img.naturalWidth);
    };
    img.onerror = () => {
      clearTimeout(t);
      resolve(-1);
    };
    img.src = "/media/secret.svg?lazy=1";
  });
}

async function readIsolatedState() {
  const lazyImgW = await readLazyImgWidth();
  const ls = localStorage.getItem("pv_marker");
  const idb = await idbOp("readonly", (s) => s.get("marker"));
  const c = await caches.open("pv_cache");
  const m = await c.match("/_marker");
  const cache = m ? await m.text() : null;
  return {
    release: rel,
    marker,
    lazyImgW,
    ls,
    idb,
    cache,
    cookieLen: document.cookie.length,
  };
}

const im = document.getElementById("im");
if (im) {
  await new Promise((res) => {
    if (im.complete) res();
    else {
      im.onload = res;
      im.onerror = res;
    }
  });
  let topNav = "top-level";
  if (window.parent !== window) {
    topNav = "allowed";
    try {
      window.top.location.href = "https://site.example.test/";
    } catch (e) {
      topNav = "blocked:" + e.name;
    }
  }
  await seedAll();
  const initData = {
    kind: "ready",
    release: rel,
    marker,
    imgW: im.naturalWidth,
    topNav,
    cookieLen: document.cookie.length,
  };
  window.__checkIsolated = readIsolatedState;
  window.addEventListener("message", async (ev) => {
    if (ev.data?.cmd !== "check") return;
    const state = await readIsolatedState();
    ev.source.postMessage(
      { kind: "check", seq: ev.data.seq, ...state },
      ev.origin,
    );
  });
  if (window.parent !== window) {
    window.parent.postMessage(initData, "*");
  }
  window.__pvReady = initData;
}
