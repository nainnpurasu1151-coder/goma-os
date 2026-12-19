// ごまOS service worker: アプリ本体だけキャッシュ（UbuntuイメージはRange読みのため対象外）
const CACHE = "goma-os-v1";
const ASSETS = ["./", "index.html", "app.js", "style.css", "manifest.webmanifest", "icon.svg",
  "vendor/xterm/xterm.mjs", "vendor/xterm/xterm.css",
  "vendor/unkernel/web.mjs", "vendor/unkernel/_chunks/core.mjs",
  "vendor/unkernel/_chunks/client.mjs", "vendor/unkernel/unkernel.wasm"];
self.addEventListener("install", (e) => {
  e.waitUntil(caches.open(CACHE).then((c) => c.addAll(ASSETS)).then(() => self.skipWaiting()));
});
self.addEventListener("activate", (e) => {
  e.waitUntil(caches.keys().then((ks) => Promise.all(ks.filter((k) => k !== CACHE).map((k) => caches.delete(k)))));
});
self.addEventListener("fetch", (e) => {
  const url = new URL(e.request.url);
  if (url.pathname.endsWith(".erofs") || e.request.headers.has("range")) return; // 素通し
  e.respondWith(caches.match(e.request).then((hit) => hit || fetch(e.request)));
});
