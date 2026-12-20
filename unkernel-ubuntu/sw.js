// ごまOS service worker
// - アプリ本体をキャッシュ
// - ブラウザ専用イメージ(約222MB)はGitHubのWebアップロード上限25MBを超えるため
//   11分割して置き、このSWがRangeリクエストを分割ファイルへ振り分けて
//   1つのファイルに見せかける（遅延読み込みはそのまま効く）
const CACHE = "goma-os-v7";
const ASSETS = ["./", "index.html", "app.js", "style.css", "manifest.webmanifest", "icon.svg",
  "vendor/xterm/xterm.mjs", "vendor/xterm/xterm.css",
  "vendor/unkernel/web.mjs", "vendor/unkernel/_chunks/core.mjs",
  "vendor/unkernel/_chunks/client.mjs", "vendor/unkernel/unkernel.wasm"];
const EROFS_SIZE = 232415232;
const PART_SIZE = 21128658;
const PART_COUNT = 11;

self.addEventListener("install", (e) => {
  e.waitUntil(caches.open(CACHE).then((c) => c.addAll(ASSETS)).then(() => self.skipWaiting()));
});
self.addEventListener("activate", (e) => {
  e.waitUntil(caches.keys()
    .then((ks) => Promise.all(ks.filter((k) => k !== CACHE).map((k) => caches.delete(k))))
    .then(() => self.clients.claim()));
});

async function readRange(baseUrl, start, end) {
  // [start, end] inclusive を分割ファイルから読んで結合する
  const chunks = [];
  let pos = start;
  while (pos <= end) {
    const idx = Math.floor(pos / PART_SIZE);
    const partStart = idx * PART_SIZE;
    const partEnd = Math.min(partStart + PART_SIZE, EROFS_SIZE) - 1;
    const takeEnd = Math.min(end, partEnd);
    const partUrl = new URL(`distro/goma-ubuntu.erofs.part${String(idx).padStart(2, "0")}?v=3`, baseUrl).href;
    const res = await fetch(partUrl, {
      headers: { Range: `bytes=${pos - partStart}-${takeEnd - partStart}` },
    });
    if (!res.ok && res.status !== 206) throw new Error(`part${idx}: HTTP ${res.status}`);
    let buf = new Uint8Array(await res.arrayBuffer());
    if (res.status === 200) {
      // サーバーがRangeを無視して全体を返した場合
      buf = buf.subarray(pos - partStart, takeEnd - partStart + 1);
    }
    chunks.push(buf);
    pos = takeEnd + 1;
  }
  const total = chunks.reduce((n, c) => n + c.length, 0);
  const out = new Uint8Array(total);
  let off = 0;
  for (const c of chunks) { out.set(c, off); off += c.length; }
  return out;
}

async function serveErofs(request) {
  const baseUrl = new URL("./", request.url).href.replace(/distro\/$/, "");
  const headers = {
    "Content-Type": "application/octet-stream",
    "Accept-Ranges": "bytes",
  };
  if (request.method === "HEAD") {
    return new Response(null, { status: 200, headers: { ...headers, "Content-Length": String(EROFS_SIZE) } });
  }
  const range = request.headers.get("range");
  const m = range && range.match(/^bytes=(\d*)-(\d*)$/);
  if (!m) {
    const body = await readRange(baseUrl, 0, EROFS_SIZE - 1);
    return new Response(body, { status: 200, headers: { ...headers, "Content-Length": String(EROFS_SIZE) } });
  }
  let start, end;
  if (m[1] === "") { // suffix: bytes=-N
    const n = Number(m[2]);
    start = Math.max(0, EROFS_SIZE - n);
    end = EROFS_SIZE - 1;
  } else {
    start = Number(m[1]);
    end = m[2] === "" ? EROFS_SIZE - 1 : Math.min(Number(m[2]), EROFS_SIZE - 1);
  }
  if (start > end || start >= EROFS_SIZE) {
    return new Response(null, { status: 416, headers: { "Content-Range": `bytes */${EROFS_SIZE}` } });
  }
  const body = await readRange(baseUrl, start, end);
  return new Response(body, {
    status: 206,
    headers: {
      ...headers,
      "Content-Length": String(body.length),
      "Content-Range": `bytes ${start}-${end}/${EROFS_SIZE}`,
    },
  });
}

self.addEventListener("fetch", (e) => {
  const url = new URL(e.request.url);
  if (url.pathname.endsWith("/distro/goma-ubuntu.erofs")) {
    e.respondWith(serveErofs(e.request));
    return;
  }
  if (e.request.headers.has("range")) return; // その他は素通し
  e.respondWith(caches.match(e.request).then((hit) => hit || fetch(e.request)));
});
