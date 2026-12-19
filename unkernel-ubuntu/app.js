import { createKernel, checkSupport, wispBackend, openDataDisk } from "./vendor/unkernel/web.mjs";
import { Terminal } from "./vendor/xterm/xterm.mjs";

const $ = (id) => document.getElementById(id);
const status = $("status"), bootBtn = $("boot"), memSel = $("mem");
memSel.value = localStorage.getItem("goma-mem") || "512";
memSel.addEventListener("change", () => localStorage.setItem("goma-mem", memSel.value));

const term = new Terminal({ fontSize: 14, cursorBlink: true, scrollback: 5000,
  theme: { background: "#111111", foreground: "#eeeeee" } });
term.open($("term"));
function fit() {
  const wrap = $("term-wrap").getBoundingClientRect();
  const cols = Math.max(40, Math.floor(wrap.width / 8.4));
  const rows = Math.max(10, Math.floor(wrap.height / 17));
  term.resize(cols, rows);
  return { cols, rows };
}
fit(); addEventListener("resize", () => { const s = fit(); vm?.resize(s.cols, s.rows); });
term.writeln("ごまOS — 本物のUbuntu 26.04.1 LTS (arm64)");
term.writeln("「起動」を押すとLinuxカーネルから起動します。");
term.writeln("集中モード: 起動前に他のタブ・アプリを閉じると軽くなります（README参照）。");
term.writeln("");

// PWAインストール
let installPrompt = null;
addEventListener("beforeinstallprompt", (e) => { e.preventDefault(); installPrompt = e; $("install").hidden = false; });
$("install").addEventListener("click", async () => { installPrompt?.prompt(); $("install").hidden = true; });
if ("serviceWorker" in navigator) navigator.serviceWorker.register("sw.js").catch(() => {});

// 全画面: ブラウザ仕様でユーザー操作なしには自動で入れない。
// 起動ボタン押下（=ユーザー操作）のタイミングで自動リクエストする。
async function goFullscreen() {
  try { if (!document.fullscreenElement) await document.documentElement.requestFullscreen(); } catch {}
}
$("fullscreen").addEventListener("click", goFullscreen);

let vm = null;
bootBtn.addEventListener("click", async () => {
  bootBtn.disabled = true; memSel.disabled = true;
  goFullscreen();
  try { await navigator.wakeLock?.request("screen"); } catch {}
  const support = await checkSupport();
  if (!support.ok) {
    status.textContent = "このブラウザでは動きません";
    term.writeln("\r\n[ごまOS] 対応していないブラウザです: " + support.problems.join(" / "));
    term.writeln("[ごまOS] Chrome / Edge 137以降が必要です。");
    bootBtn.disabled = false; return;
  }
  // Ubuntuイメージは分割ファイルをSWが束ねて配信するので、SWの制御下に入ってから起動する
  if ("serviceWorker" in navigator && !navigator.serviceWorker.controller) {
    status.textContent = "準備中…（初回だけ再読み込みします）";
    await navigator.serviceWorker.ready;
    if (!sessionStorage.getItem("goma-sw-reloaded")) {
      sessionStorage.setItem("goma-sw-reloaded", "1");
      location.reload();
      return;
    }
  }
  const memoryMiB = Number(memSel.value);
  const wisp = new URLSearchParams(location.search).get("wisp") || localStorage.getItem("goma-wisp") || "";
  const t0 = performance.now();
  status.textContent = "起動中…";
  const base = {
    distro: "distro/goma-ubuntu.erofs",
    memoryMiB,
    ...(wisp ? { net: { kind: "net", backend: { kind: "wisp", servers: wisp } } } : {}),
    log: (l) => term.writeln("\r\n[unkernel] " + l),
    onProgress: (p) => { status.textContent = "起動中… " + (p.stage || ""); },
  };
  try {
    // worker + OPFS永続ディスク（速い）
    vm = await createKernel({ ...base, worker: true,
      disks: [{ kind: "data", template: "bundled", backend: "opfs" }] });
  } catch (e1) {
    term.writeln("\r\n[ごまOS] worker起動に失敗、通常モードで再試行します: " + e1.message);
    vm = await createKernel({ ...base, disks: [await openDataDisk()] });
  }
  status.textContent = `起動しました（${((performance.now() - t0) / 1000).toFixed(1)}秒、メモリ${memoryMiB}MiB）`;
  const s = fit(); vm.resize(s.cols, s.rows);
  vm.onOutput((bytes) => term.write(bytes));
  term.onData((d) => vm.write(d));
  term.focus();
  vm.exited.then(({ kind }) => {
    status.textContent = "終了しました（" + kind + "）。再読み込みで再起動できます。";
    bootBtn.disabled = false; memSel.disabled = false;
  });
});

if (new URLSearchParams(location.search).has("autoboot")) bootBtn.click();
