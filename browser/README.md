# ごまブラウザ（書き換えプロキシ方式）

Chromeの中で動く別のブラウザ。描画とJavaScript実行はChrome自身が行うため軽い。
通信は公開Wisp中継（wss://anura.pro/、wss://wisp.mercurywork.shop/、自動フォールバック）経由。
ごまのサーバーは使わない。GitHub Pagesの静的配信のみで完結する。

## 構成

- `index.html` / `app.js` / `style.css`: ブラウザUI（タブ、アドレスバー、戻る/進む/再読み込み）
- `sw.js`: service worker（スコープはこのフォルダ配下のみ。unkernel-ubuntu/ のSWと競合しない）
- `vendor/`: 公式配布物
  - Scramjet 2.1.0（@mercuryworkshop/scramjet、AGPL-3.0-only）: 書き換えエンジン
  - Scramjet Controller 0.1.0（@mercuryworkshop/scramjet-controller、AGPL-3.0-only）
  - Epoxy Transport 3.0.2（@mercuryworkshop/epoxy-transport、AGPL-3.0-only）: Wisp通信
  - `LICENSE-AGPL-3.0.txt`: ライセンス全文

## 使い方

ページを開くとWikipedia日本語が表示される。アドレスバーにURLまたは検索語を入力。
`?url=` パラメータで初期ページ指定可。

## 注意

- 中継サーバーを経由するため、閲覧先と通信内容は中継の運営者に見える可能性がある。
  重要なアカウントへのログインや個人情報の入力はしないこと。
- サイトによっては崩れたり動かなかったりする（ログイン系、動画、WebSocket多用サイト等）。
- 公開Wisp中継は第三者の無料サービスで、止まる・遅くなることがある。

## 公開手順（親側）

repo `nainnpurasu1151-coder/goma-os` の `browser/` 配下に全ファイルをアップロードし、
`.github/workflows/pages.yml` の Assemble step に `cp -r browser site/` を追加する
（ローカル `deploy/.github/workflows/pages.yml` は更新済み）。
公開後は公開URLで全アセット200を確認してから実機確認を依頼する。
