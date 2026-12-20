"use strict";
// ごまブラウザ: Scramjet書き換えプロキシ + 公開Wisp中継。描画とJS実行はChrome自身。
const BASE = location.pathname.replace(/[^/]*$/, "");
const WISP_SERVERS = [
  "wss://anura.pro/",
  "wss://wisp.mercurywork.shop/",
];
const HOME = "https://ja.wikipedia.org/wiki/メインページ";
const SEARCH = "https://duckduckgo.com/?q=";

const $ = (id) => document.getElementById(id);
const tabsEl = $("tabs"), framesEl = $("frames"), addressEl = $("address"), statusEl = $("status");
let controller = null;
const tabs = [];
let activeTab = null;

function setStatus(t) { statusEl.textContent = t; }
function setProgress(p) { $("progressbar").style.width = p + "%"; }

function normalizeInput(text) {
  const t = text.trim();
  if (!t) return HOME;
  if (/^https?:\/\//i.test(t)) return t;
  if (/^[^\s]+\.[^\s]{2,}(\/\S*)?$/.test(t) && !t.includes(" ")) return "https://" + t;
  return SEARCH + encodeURIComponent(t);
}

async function makeTransport() {
  // 中継を順に試し、つながったものを採用（自動フォールバック）
  for (const wisp of WISP_SERVERS) {
    try {
      const Transport = EpoxyTransport.default || EpoxyTransport;
      const transport = new Transport({ wisp });
      await Promise.race([
        transport.init(),
        new Promise((_, rej) => setTimeout(() => rej(new Error("timeout")), 8000)),
      ]);
      setStatus("接続済み");
      return transport;
    } catch (e) { /* 次の中継へ */ }
  }
  throw new Error("中継サーバーに接続できませんでした");
}

function currentUrl(tab) {
  try {
    const href = tab.frame.element.contentWindow.location.href;
    const prefix = new URL(tab.frame.prefix, location.href).href;
    if (href.startsWith(prefix)) return decodeURIComponent(href.slice(prefix.length));
  } catch (e) { /* 遷移中 */ }
  return tab.url;
}

function refreshTabUi() {
  for (const tab of tabs) {
    tab.tabEl.classList.toggle("active", tab === activeTab);
    tab.frame.element.classList.toggle("active", tab === activeTab);
  }
  if (activeTab && document.activeElement !== addressEl) {
    addressEl.value = currentUrl(activeTab);
  }
}

function newTab(url) {
  const frame = controller.createFrame();
  framesEl.appendChild(frame.element);
  const tabEl = document.createElement("div");
  tabEl.className = "tab";
  tabEl.innerHTML = '<span class="title">新しいタブ</span><button class="close" title="閉じる">×</button>';
  tabsEl.appendChild(tabEl);
  const tab = { frame, tabEl, url: url || HOME };
  tabs.push(tab);
  tabEl.addEventListener("click", (e) => {
    if (e.target.classList.contains("close")) return closeTab(tab);
    activeTab = tab; refreshTabUi();
  });
  frame.element.addEventListener("load", () => {
    tab.url = currentUrl(tab);
    try {
      const title = frame.element.contentDocument.title;
      if (title) tabEl.querySelector(".title").textContent = title;
    } catch (e) { /* ignore */ }
    if (tab === activeTab) { setProgress(100); setTimeout(() => setProgress(0), 400); refreshTabUi(); }
  });
  activeTab = tab;
  refreshTabUi();
  navigate(tab, tab.url);
  return tab;
}

function closeTab(tab) {
  const i = tabs.indexOf(tab);
  if (i < 0) return;
  tabs.splice(i, 1);
  tab.tabEl.remove();
  tab.frame.element.remove();
  if (!tabs.length) return newTab(HOME);
  if (activeTab === tab) activeTab = tabs[Math.max(0, i - 1)];
  refreshTabUi();
}

function navigate(tab, url) {
  tab.url = url;
  setProgress(30);
  tab.frame.go(url);
  if (tab === activeTab) addressEl.value = url;
}

$("newtab").addEventListener("click", () => newTab(HOME));
$("back").addEventListener("click", () => activeTab && activeTab.frame.back());
$("forward").addEventListener("click", () => activeTab && activeTab.frame.forward());
$("reload").addEventListener("click", () => activeTab && activeTab.frame.reload());
addressEl.addEventListener("keydown", (e) => {
  if (e.key === "Enter" && activeTab) { navigate(activeTab, normalizeInput(addressEl.value)); addressEl.blur(); }
});
addressEl.addEventListener("focus", () => addressEl.select());
setInterval(refreshTabUi, 1000);

async function boot() {
  try {
    const registration = await navigator.serviceWorker.register("sw.js", { scope: BASE });
    await navigator.serviceWorker.ready;
    let sw = navigator.serviceWorker.controller || registration.active;
    if (!sw) {
      await new Promise((resolve) => {
        navigator.serviceWorker.addEventListener("controllerchange", resolve, { once: true });
        setTimeout(resolve, 5000);
      });
      sw = navigator.serviceWorker.controller || registration.active;
    }
    if (!sw) throw new Error("service workerが有効になりませんでした。再読み込みしてください");
    const transport = await makeTransport();
    controller = new $scramjetController.Controller({
      serviceworker: sw,
      transport,
      config: {
        prefix: BASE + "~/sj/",
        scramjetPath: BASE + "vendor/scramjet.js",
        injectPath: BASE + "vendor/controller.inject.js",
        wasmPath: BASE + "vendor/scramjet.wasm",
      },
    });
    await controller.wait();
    // SWが寝て経路を忘れる問題へのkeepalive
    setInterval(() => {
      try { navigator.serviceWorker.controller?.postMessage({ type: "keepalive" }); } catch (e) {}
    }, 15000);
    const start = new URLSearchParams(location.search).get("url");
    newTab(start ? normalizeInput(start) : HOME);
  } catch (e) {
    setStatus("エラー");
    framesEl.innerHTML = '<div style="padding:24px;color:#222;font-size:15px">起動に失敗しました: ' +
      String(e && e.message || e) + '<br>ページを再読み込みしてください。</div>';
  }
}
boot();
