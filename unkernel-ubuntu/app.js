import { createKernel, checkSupport, openDataDisk, domCodeToLinux, domButtonToLinux }
  from "./vendor/unkernel/web.mjs";
import { Terminal } from "./vendor/xterm/xterm.mjs";

const $ = (id) => document.getElementById(id);
const status = $("status"), bootBtn = $("boot"), memSel = $("mem");
memSel.value = localStorage.getItem("goma-mem") || "768";
if (![...memSel.options].some((o) => o.value === memSel.value)) memSel.value = "768";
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
addEventListener("resize", () => { const s = fit(); vm?.resize(s.cols, s.rows); });
term.writeln("ごまOS v2 — 本物のUbuntu 26.04.1 LTS (arm64)");
term.writeln("「起動」を押すとLinuxカーネルから起動し、デスクトップが開きます。");
term.writeln("集中モード: 起動前に他のタブ・アプリを閉じると軽くなります（README参照）。");
term.writeln("");

// 表示切替（デスクトップ / コンソール）
let guiVisible = true;
function setView(gui) {
  guiVisible = gui;
  $("gui-wrap").style.display = gui ? "flex" : "none";
  $("term-wrap").hidden = gui;
  $("view-gui").classList.toggle("active", gui);
  $("view-term").classList.toggle("active", !gui);
  if (gui) $("gui").focus();
  else { const s = fit(); vm?.resize(s.cols, s.rows); term.focus(); }
}
$("view-gui").addEventListener("click", () => setView(true));
$("view-term").addEventListener("click", () => setView(false));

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

// --- GUI表示と入力 ---
const canvas = $("gui");
const ctx = canvas.getContext("2d");
let lastFrameSeq = -1;
function drawLoop() {
  requestAnimationFrame(drawLoop);
  if (!vm || !guiVisible) return;
  if (vm.frameSeq !== undefined && vm.frameSeq === lastFrameSeq) return;
  const frame = vm.frame();
  if (!frame) return;
  lastFrameSeq = vm.frameSeq;
  if (canvas.width !== frame.width || canvas.height !== frame.height) {
    canvas.width = frame.width; canvas.height = frame.height;
  }
  ctx.putImageData(new ImageData(frame.data, frame.width, frame.height), 0, 0);
  $("gui-hint").style.display = "none";
}
requestAnimationFrame(drawLoop);

function canvasPos(e) {
  const r = canvas.getBoundingClientRect();
  return {
    x: Math.min(1, Math.max(0, (e.clientX - r.left) / r.width)),
    y: Math.min(1, Math.max(0, (e.clientY - r.top) / r.height)),
  };
}
canvas.addEventListener("pointermove", (e) => {
  const ev = vm?.evdev; if (!ev) return;
  if (ev.tabletOpen) { const p = canvasPos(e); ev.moveTo(p.x, p.y); }
  else if (ev.mouseOpen) ev.move(e.movementX || 0, e.movementY || 0);
});
canvas.addEventListener("pointerdown", (e) => {
  canvas.focus(); canvas.setPointerCapture(e.pointerId);
  const ev = vm?.evdev; if (!ev) return;
  const p = canvasPos(e); if (ev.tabletOpen) ev.moveTo(p.x, p.y);
  const btn = domButtonToLinux(e.button);
  if (btn !== undefined) {
    if (ev.tabletOpen) ev.tabletButton(btn, true); else ev.button(btn, true);
  }
  e.preventDefault();
});
canvas.addEventListener("pointerup", (e) => {
  const ev = vm?.evdev; if (!ev) return;
  const btn = domButtonToLinux(e.button);
  if (btn !== undefined) {
    if (ev.tabletOpen) ev.tabletButton(btn, false); else ev.button(btn, false);
  }
  e.preventDefault();
});
canvas.addEventListener("wheel", (e) => {
  const ev = vm?.evdev; if (!ev) return;
  const clicks = e.deltaY > 0 ? -1 : 1;
  if (ev.tabletOpen) ev.tabletWheel(clicks); else ev.wheel(clicks);
  e.preventDefault();
}, { passive: false });
canvas.addEventListener("contextmenu", (e) => e.preventDefault());
for (const type of ["keydown", "keyup"]) {
  canvas.addEventListener(type, (e) => {
    const ev = vm?.evdev; if (!ev) return;
    const code = domCodeToLinux(e.code);
    if (code !== undefined) { ev.key(code, type === "keydown"); e.preventDefault(); }
  });
}
canvas.addEventListener("blur", () => vm?.evdev?.releaseAll());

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
  const params = new URLSearchParams(location.search);
  // ネット: 既定で公開Wisp中継（apt等用）。?wisp= で差し替え、?net=0 で無効。
  // 中継は接続先ホスト名を見る。aptはhttps化済みなので中身は見えない。
  const wispParam = params.get("wisp") || localStorage.getItem("goma-wisp") || "";
  const wispServers = params.get("net") === "0" ? null
    : (wispParam ? wispParam.split(",")
       : ["wss://anura.pro/", "wss://wisp.mercurywork.shop/"]);
  const t0 = performance.now();
  status.textContent = "起動中…";
  const base = {
    distro: "distro/goma-ubuntu.erofs",
    memoryMiB,
    display: { width: 1280, height: 720 },
    onDisplay: (mode) => {
      if (mode) status.textContent = `デスクトップ表示中（${mode.width}x${mode.height}）`;
    },
    ...(wispServers
      ? { net: { kind: "net", backend: { kind: "wisp", servers: wispServers } } }
      : {}),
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
  status.textContent = `起動しました（${((performance.now() - t0) / 1000).toFixed(1)}秒、メモリ${memoryMiB}MiB）デスクトップ準備中…`;
  const s = fit(); vm.resize(s.cols, s.rows);
  vm.onOutput((bytes) => term.write(bytes));
  term.onData((d) => vm.write(d));
  setView(true);
  vm.exited.then(({ kind }) => {
    status.textContent = "終了しました（" + kind + "）。再読み込みで再起動できます。";
    bootBtn.disabled = false; memSel.disabled = false;
  });
});

if (new URLSearchParams(location.search).has("autoboot")) bootBtn.click();
