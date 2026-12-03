# ごまOS (goma-os)

学校の Chromebook のブラウザだけで動く、自分専用の OS。
エンジン（ARM64 CPU エミュレータ＋マシン層＋制御層）は全部自作で、
本物の ARM64 Linux カーネルを起動してシェルまで到達する。

- 設計の正本: [DESIGN.md](DESIGN.md)
- 公開ページ (GitHub Pages): このリポジトリの Pages で配信。
  ページを開くと wasm 版エンジンが Linux を起動し、画面に
  起動ログとシェルプロンプトが出る。キーボード入力も効く。

## 構成

- `core/` — 自作エンジン本体 (Rust)。wasm32 でもネイティブでもビルドできる
- `index.html` — ブラウザ用フロント (Canvas 表示＋キーボード入力)
- `fixtures/` — カーネル Image 抽出・initramfs 構築スクリプト
- `.github/workflows/pages.yml` — Pages デプロイ用ワークフロー。
  カーネルと initramfs は Alpine Linux の公開配布物から CI で再構築する
  （バイナリはリポジトリに置かない）

## 注意

- 起動には数分〜十数分かかる（インタプリタ方式のエミュレーション）。
  ページ上部の「実行命令数」が増え続けていれば起動中。
- Cross-Origin 分離 (SharedArrayBuffer) は使わないので、
  特別な HTTP ヘッダーなしで動作する。
