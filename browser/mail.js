"use strict";
// ごまメール: Gmail Atomフィード（未読・最大20件）+ 印刷ビューで本文表示。
// ログインCookieはScramjetのcookie jar経由。パスワードはこの画面で受け取らない。
const BASE = location.pathname.replace(/[^/]*$/, "");
const WISP_SERVERS = ["wss://anura.pro/", "wss://wisp.mercurywork.shop/"];
const ACCOUNT = (/^[0-9]$/.test(new URLSearchParams(location.search).get("u") || ""))
  ? new URLSearchParams(location.search).get("u") : "0";
// カテゴリ別フィード（ラベルを付けるとそのカテゴリの未読だけ返る）。
// 既定は「メイン」で、プロモーション（広告）等が一覧を埋めないようにする。
const CATEGORIES = [
  { key: "primary", label: "メイン", feed: "^sq_ig_i_personal" },
  { key: "all", label: "すべて", feed: "" },
  { key: "promo", label: "プロモーション", feed: "^sq_ig_i_promo" },
  { key: "social", label: "ソーシャル", feed: "^sq_ig_i_social" },
  { key: "updates", label: "新着", feed: "^sq_ig_i_notification" },
  { key: "forums", label: "フォーラム", feed: "^sq_ig_i_group" },
];
let currentCategory = CATEGORIES[0];
function feedUrl(cat) {
  const c = cat || currentCategory;
  return "https://mail.google.com/mail/u/" + ACCOUNT + "/feed/atom" +
    (c.feed ? "/" + encodeURIComponent(c.feed) : "");
}
const CACHE_KEY = "goma-mail-cache-v2";
const MOCK = new URLSearchParams(location.search).has("mock");

const $ = (id) => document.getElementById(id);
let controller = null, fetchFrame = null, viewFrame = null;
let entries = [], selectedId = null;

function decodeEntities(s) {
  return String(s || "")
    .replace(/<!\[CDATA\[([\s\S]*?)\]\]>/g, "$1")
    .replace(/&lt;/g, "<").replace(/&gt;/g, ">").replace(/&quot;/g, '"')
    .replace(/&#39;|&apos;/g, "'").replace(/&amp;/g, "&");
}
function tagText(xml, tag) {
  const m = xml.match(new RegExp("<" + tag + "(?:\\s[^>]*)?>([\\s\\S]*?)</" + tag + ">"));
  return m ? decodeEntities(m[1]).trim() : "";
}
// AtomフィードXML -> {account, fullcount, entries:[{id,from,email,subject,summary,date,messageId}]}
function parseAtom(xml) {
  const head = xml.split("<entry>")[0];
  const title = tagText(head, "title");
  const account = (title.match(/[\w.+-]+@[\w-]+(?:\.[\w-]+)+/) || [""])[0];
  const fullcount = parseInt(tagText(head, "fullcount"), 10);
  const list = [];
  for (const m of xml.matchAll(/<entry>([\s\S]*?)<\/entry>/g)) {
    const e = m[1];
    const link = decodeEntities((e.match(/<link[^>]*href="([^"]*)"/) || [])[1] || "");
    // linkのmessage_idは16進（例: 18c12c97610d2414）。<id>末尾は同じIDの10進表記。
    const hexId = (link.match(/message_id=([0-9a-fA-F]+)/) || [])[1] || "";
    const decId = (tagText(e, "id").match(/:([0-9]+)$/) || [])[1] || "";
    const messageId = hexId
      || (decId ? BigInt(decId).toString(16) : "");
    list.push({
      id: tagText(e, "id") || messageId,
      from: tagText(e, "name"),
      email: tagText(e, "email"),
      subject: tagText(e, "title") || "(件名なし)",
      summary: tagText(e, "summary"),
      date: tagText(e, "modified") || tagText(e, "issued"),
      messageId,
      link,
    });
  }
  return { account, fullcount: isNaN(fullcount) ? list.length : fullcount, entries: list };
}
function printUrl(entry) {
  // 印刷ビューは msg=<16進message_id> で開く（th=はスレッドID用で別物。
  // 以前は10進と誤認して変換し、存在しないスレッドを開いていた）。
  let hex = "";
  if (/^[0-9a-fA-F]+$/.test(entry.messageId || "")) hex = entry.messageId.toLowerCase();
  else if (entry.link) hex = ((entry.link.match(/message_id=([0-9a-fA-F]+)/) || [])[1] || "").toLowerCase();
  if (!hex) return "";
  return "https://mail.google.com/mail/u/" + ACCOUNT +
    "/?ui=2&view=pt&dsqt=1&search=all&msg=" + hex;
}
function fmtDate(iso) {
  const d = new Date(iso);
  if (isNaN(d)) return "";
  const now = new Date();
  const sameDay = d.toDateString() === now.toDateString();
  return sameDay
    ? d.toLocaleTimeString("ja-JP", { hour: "2-digit", minute: "2-digit" })
    : d.toLocaleDateString("ja-JP", { month: "numeric", day: "numeric" });
}
function setStatus(t) { $("status").textContent = t; }

function cacheKey() { return CACHE_KEY + "-" + currentCategory.key; }
function loadCache() {
  try { const c = JSON.parse(localStorage.getItem(cacheKey()) || "[]"); return Array.isArray(c) ? c : []; }
  catch (e) { return []; }
}
function saveCache() {
  try { localStorage.setItem(cacheKey(), JSON.stringify(entries.slice(0, 40))); } catch (e) {}
}
function mergeEntries(fresh) {
  // フィードは未読のみ。前に見た分を残し、フィードから消えたものは既読扱いで薄く表示
  const freshIds = new Set(fresh.map((e) => e.id));
  const kept = loadCache().filter((e) => e && e.id && !freshIds.has(e.id))
    .map((e) => ({ ...e, read: true }));
  entries = fresh.map((e) => ({ ...e, read: false })).concat(kept).slice(0, 40);
  saveCache();
}

function renderCategories() {
  const bar = $("categories");
  if (!bar) return;
  bar.innerHTML = "";
  for (const c of CATEGORIES) {
    const btn = document.createElement("button");
    btn.textContent = c.label;
    btn.className = "cat" + (c.key === currentCategory.key ? " active" : "");
    btn.addEventListener("click", () => {
      if (c.key === currentCategory.key) return;
      currentCategory = c;
      selectedId = null;
      document.body.classList.remove("viewing");
      renderCategories();
      refresh();
    });
    bar.appendChild(btn);
  }
}
function renderList(info) {
  const list = $("list");
  list.innerHTML = "";
  $("count").textContent = info
    ? (info.account ? info.account + " / " : "") + currentCategory.label +
      "の未読 " + info.fullcount + "件"
    : "";
  if (!entries.length) {
    list.innerHTML = '<div class="empty">「' + currentCategory.label +
      '」に未読メールはありません。<br>既読メールはこの画面では取得できません（未読のみ・最大20件）。' +
      '他のカテゴリも上のボタンで切り替えられます。</div>';
    return;
  }
  for (const e of entries) {
    const div = document.createElement("div");
    div.className = "entry" + (e.read ? " read" : "") + (e.id === selectedId ? " selected" : "");
    const from = document.createElement("div"); from.className = "from";
    const date = document.createElement("span"); date.className = "date"; date.textContent = fmtDate(e.date);
    from.append(date, document.createTextNode(e.from || e.email || "(差出人なし)"));
    const subject = document.createElement("div"); subject.className = "subject"; subject.textContent = e.subject;
    const summary = document.createElement("div"); summary.className = "summary"; summary.textContent = e.summary;
    div.append(from, subject, summary);
    div.addEventListener("click", () => openEntry(e));
    list.appendChild(div);
  }
}
function showMessage(html, withLoginButton) {
  const list = $("list");
  list.innerHTML = "";
  const div = document.createElement("div");
  div.className = "empty";
  div.innerHTML = html;
  if (withLoginButton) {
    const btn = document.createElement("button");
    btn.textContent = "ごまブラウザでGmailにログインする";
    btn.addEventListener("click", () =>
      window.open("./?url=" + encodeURIComponent("https://mail.google.com/"), "_blank"));
    div.append(document.createElement("br"), btn);
  }
  list.appendChild(div);
}

function openEntry(entry) {
  selectedId = entry.id;
  document.body.classList.add("viewing");
  $("viewtitle").textContent = entry.subject;
  renderList(lastInfo);
  const url = printUrl(entry);
  if (MOCK || !url) {
    $("viewframe").style.display = "none";
    $("viewmsg").style.display = "block";
    $("viewmsg").textContent = (entry.from || entry.email) + "\n\n" + entry.summary +
      (MOCK ? "\n\n（モック表示です）" : "\n\n本文を開けませんでした。要約のみ表示しています。");
    return;
  }
  $("viewmsg").style.display = "block";
  $("viewmsg").textContent = "本文を読み込み中…";
  $("viewframe").style.display = "block";
  viewFrame.go(url);
  viewFrame.element.addEventListener("load", function onLoad() {
    viewFrame.element.removeEventListener("load", onLoad);
    $("viewmsg").style.display = "none";
  });
}
let lastInfo = null;

async function makeTransport() {
  for (const wisp of WISP_SERVERS) {
    try {
      const Transport = EpoxyTransport.default || EpoxyTransport;
      const transport = new Transport({ wisp });
      await Promise.race([
        transport.init(),
        new Promise((_, rej) => setTimeout(() => rej(new Error("timeout")), 8000)),
      ]);
      return transport;
    } catch (e) { /* 次の中継へ */ }
  }
  throw new Error("中継サーバーに接続できませんでした");
}

// 隠しフレームでフィードを開き、XMLテキストを取り出す（CookieはScramjet経由）
function fetchFeed() {
  return new Promise((resolve, reject) => {
    const el = fetchFrame.element;
    const deadline = Date.now() + 45000;
    let loaded = false;
    const ts = Date.now();
    el.addEventListener("load", () => { loaded = true; });
    fetchFrame.go(feedUrl() + "?_=" + ts);
    const timer = setInterval(() => {
      try {
        const doc = el.contentDocument;
        const href = el.contentWindow.location.href;
        if (doc && decodeURIComponent(href).includes("_=" + ts) ||
            doc && /accounts\.google\.com/.test(decodeURIComponent(href))) {
          let text = "";
          if (doc.documentElement && doc.documentElement.tagName === "feed") {
            text = new XMLSerializer().serializeToString(doc);
          } else if (doc.body) {
            text = doc.body.innerText || "";
          }
          if (text.includes("<feed") && text.includes("</feed>")) {
            clearInterval(timer); return resolve(text);
          }
          if (/accounts\.google\.com/.test(decodeURIComponent(href)) ||
              (doc.title && /sign in|ログイン/i.test(doc.title) && text.length > 50) ||
              // 未ログイン時フィードは401。読み込み完了してフィードでなければログイン案内へ
              (loaded && doc.readyState === "complete" && !text.includes("<feed"))) {
            clearInterval(timer); return reject(new Error("LOGIN_REQUIRED"));
          }
        }
      } catch (e) { /* 遷移中 */ }
      if (Date.now() > deadline) {
        clearInterval(timer);
        reject(new Error("読み込みが時間切れになりました。再読み込みしてください"));
      }
    }, 500);
  });
}

async function refresh() {
  setStatus("読み込み中…");
  try {
    let xml;
    if (MOCK) {
      xml = MOCK_FEED;
    } else {
      if (!controller) await bootController();
      xml = await fetchFeed();
    }
    const info = parseAtom(xml);
    lastInfo = info;
    mergeEntries(info.entries);
    renderList(info);
    setStatus("接続済み" + (MOCK ? "（モック）" : ""));
  } catch (e) {
    setStatus("エラー");
    if (e && e.message === "LOGIN_REQUIRED") {
      showMessage("まだGmailにログインしていません。<br>" +
        "下のボタンでごまブラウザを開き、Google公式画面でログインしてから、この画面を再読み込みしてください。" +
        "<br>パスワードはGoogle公式画面でのみ入力してください。", true);
    } else {
      showMessage("メールを取得できませんでした。<br>" +
        String(e && e.message || e) + "<br>↻ボタンで再読み込みしてください。", false);
    }
  }
}

async function bootController() {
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
  if (!sw) throw new Error("service workerが有効になりませんでした。ページを再読み込みしてください");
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
  setInterval(() => {
    try { navigator.serviceWorker.controller?.postMessage({ type: "keepalive" }); } catch (e) {}
  }, 15000);
  fetchFrame = controller.createFrame();
  fetchFrame.element.style.display = "none";
  document.body.appendChild(fetchFrame.element);
  viewFrame = controller.createFrame();
  $("viewframe").appendChild(viewFrame.element);
}

const MOCK_FEED = `<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://purl.org/atom/ns#" version="0.3">
<title>Gmail - Inbox for test@example.com</title>
<fullcount>2</fullcount>
<entry>
<title>明日の予定について</title>
<summary>お疲れさまです。明日の打ち合わせは10時からです。資料を添付しました。</summary>
<link rel="alternate" href="https://mail.google.com/mail?account_id=test@example.com&amp;message_id=19d00c25323a0001&amp;view=conv&amp;extsrc=atom" type="text/html"/>
<modified>2026-12-27T01:00:00Z</modified>
<id>tag:gmail.google.com,2004:1860000000000000001</id>
<author><name>山田 太郎</name><email>yamada@example.com</email></author>
</entry>
<entry>
<title><![CDATA[【お知らせ】メンテナンス &amp; 更新]]></title>
<summary>今夜0時からメンテナンスを行います。</summary>
<link rel="alternate" href="https://mail.google.com/mail?account_id=test@example.com&amp;message_id=19d00c25323a0002&amp;view=conv&amp;extsrc=atom" type="text/html"/>
<modified>2026-12-26T15:30:00Z</modified>
<id>tag:gmail.google.com,2004:1860000000000000002</id>
<author><name>サポート</name><email>support@example.com</email></author>
</entry>
</feed>`;

if (typeof document !== "undefined" && $("refresh")) {
  $("refresh").addEventListener("click", refresh);
  $("clearcache").addEventListener("click", () => {
    entries = entries.filter((e) => !e.read);
    try { localStorage.removeItem(cacheKey()); } catch (e) {}
    saveCache(); renderList(lastInfo);
  });
  renderCategories();
  $("backtolist").addEventListener("click", () => document.body.classList.remove("viewing"));
  refresh();
}
if (typeof module !== "undefined") module.exports = { parseAtom, printUrl, feedUrl, CATEGORIES, MOCK_FEED };
