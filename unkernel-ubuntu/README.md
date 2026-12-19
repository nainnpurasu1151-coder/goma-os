# ごまOS v1（unkernel + 本物のUbuntu）

学校のChromebookのブラウザの中で、本物のUbuntu 26.04.1 LTS (arm64) が
unkernel（本物のLinuxカーネルをWebAssembly化したもの）の上で起動する。
見た目だけの「Ubuntu風」ではない。`/etc/os-release` も systemd も本物。

既存の自作x86_64/Windows線（`~/workspace/goma-os/` の他部分）には触っていない。

## 実測（2026-12-19、Node上のunkernel SDK 0.3.0）

- Ubuntu: **26.04.1 LTS (Resolute Raccoon) arm64**
  - 取得元: https://cdimage.ubuntu.com/ubuntu-base/releases/26.04/release/ubuntu-base-26.04.1-base-arm64.tar.gz
    （35,092,106バイト、SHA256 `5a190679…19fd`、公式SHA256SUMSと一致確認済み）
  - Ubuntu Baseにはsystemdが入っていないため、公式ports.ubuntu.comから
    arm64パッケージ52個（systemd 259.9、systemd-sysv、sudo、dbus、iproute2、
    curl、ca-certificatesと依存）を追加した。
- イメージ: **erofs（zstd圧縮、ラベル `kwroot`）58,425,344バイト（約56MB）**
  - ext4版も作ったが172,388,352バイト（約165MB）でGitHub Pagesの
    1ファイル100MB制限を超えるため、erofsを採用。
  - SHA256: `f3cbc5db3573cac601647bb524b96c6a4cf2beb82e712addf4ad81e419f22280`
- 起動（Node、メモリ512MiB）: systemd `running`（失敗ユニット0）まで**約5.9秒**。
  コンソールに `Welcome to Ubuntu 26.04.1 LTS` と自動ログインの
  `user@goma-os:~$` プロンプトが出る。PID 1はsystemd。
  メモリ使用量は約28MiB。**256MiB割当でも起動確認済み**（使用約24MiB）。
- ローカル配信検証: 全アセット200、erofsへのRangeリクエストに206応答を確認。
- **未検証**: Chromebook実機でのこのページの起動（川原の実機でしか確認できない）、
  GUI、日本語入力、aptの実ダウンロード（このVMのネットワークポリシーで
  ゲストの直接TCPが遮断され、Nodeでは検証できなかった。DNS解決と
  eth0のDHCP取得までは確認済み）。

## rootfsへの変更点（最小限）

`build/configure-rootfs.sh` が正本。要点:

- `/usr/local/sbin/kw-init`: unkernelの `/usr/lib/kw/rc` と
  `/usr/lib/kw/net background`（DHCP）を実行し、`/usr/bin/kwbox tty serve`
  を起動してから `exec /lib/systemd/systemd`（systemdがPID 1になる）。
- `/usr/lib/kw-distro` = `gomaubuntu`（永続データの区別用）。
- ユーザー `user`（uid 1000）+ sudoパスワードなし、コンソール自動ログイン。
- hostname `goma-os`、machine-id空（初回生成）、fstabは空（rootはoverlay）。
- apt sourcesをarm64用の ports.ubuntu.com に修正。
- マスクしたユニット: systemd-udevd、udev-trigger、modules-load、
  remount-fs、swap.target、serial-getty@hvc0（udev無効下でdevice待ちになり
  multi-user到達を塞ぐため）。
- dpkg status/infoは展開した.debから生成（maintainer scriptは未実行。
  sudoのalternativesリンク等は手で補った）。

## 再現手順

```sh
cd build
# 1. Ubuntu Base取得（上記URL）→ rootfs/ に展開
# 2. ports.ubuntu.com から arm64 パッケージを download-only で取得
#    （apt-get -o APT::Architecture=arm64 ... install --download-only
#      --no-install-recommends systemd systemd-sysv sudo dbus iproute2 curl ca-certificates）
python3 extract-debs.py        # .deb展開 + dpkg status生成
./configure-rootfs.sh          # 上記の最小調整
./host-tools/old/usr/bin/mkfs.erofs -L kwroot -zzstd,15 goma-ubuntu.erofs rootfs
node final-test.mjs "$PWD/goma-ubuntu.erofs"   # Node起動検証
node serve.mjs .. 8931         # ローカル配信（Range対応）
```

mkfs.erofsはDebianのerofs-utils 1.8.6 amd64 .debを展開して使った
（`build/host-tools/`）。erofsイメージは読み取り専用で、変更は
ブラウザ内の永続データディスク（OPFS、失敗時はIndexedDB）に残る。

## 「電源を入れたらごまOS、ChromeOSは開かない」について

- **本体OSの入れ替えは不可の見込み**。学校管理端末は強制再登録
  （forced re-enrollment）が有効だと開発者モードが無効化され、
  USBブートや別OS起動はできない。管理を外す回避策は行わない。
- 代わりに「ログイン後すぐ全画面で開く」形にした:
  - PWA（manifest `display: fullscreen`）としてインストールし、
    シェルフに固定すれば、ログイン後にアイコン1タップで全画面起動できる。
  - ページ内の「起動」ボタン押下時に自動で全画面リクエストする
    （ブラウザ仕様上、ユーザー操作なしの自動全画面は禁止されているため、
    電源ON→無操作で全画面、まではできない）。
  - Wake Lockで起動中の画面消灯を防ぐ。
- できないこと: 電源ON直後・ログイン前の表示、ChromeOSのログイン画面の置換、
  管理ポリシーでPWAインストールや拡張機能が禁止されている場合の回避。

## 集中モード手順（必要最低限以外を止める）

ChromeOS本体のプロセスは管理端末では止められない（止める権限も手段もない）。
できるのは、ごまOSに使えるメモリとCPUを増やすことだけ:

1. ごまOS以外のタブを全部閉じる（同梱の拡張機能でもできる。下記）。
2. 他のアプリ（ファイル、設定、Androidアプリ等）を閉じる。
3. ごまOSのメモリ割当を選ぶ: 256MiB（最軽量、コンソール作業向け）/
   **512MiB（おすすめ）** / 768MiB / 1024MiB。RAM 4GBの実機では
   512MiBで十分軽く（ゲスト使用量は約28MiB）、大きくしすぎると
   Chrome側が圧迫されて逆に重くなる。
4. 充電しながら使う（50%充電制限があるため）。

### 同梱拡張機能 `extension/`（ごまOS 集中モード）

- できること: ごまOSのタブを開く（あれば前面化）＋同じウィンドウの
  他タブを全部閉じる。権限は `tabs` と `storage` のみ。
- できないこと: 他のアプリやChromeOS本体プロセスの停止、別ウィンドウの
  タブの自動整理（安全のため対象外）、管理ポリシーで拡張機能の
  開発者モード読み込みが禁止されている場合の利用。
- 使い方: chrome://extensions でデベロッパーモードをON →
  「パッケージ化されていない拡張機能を読み込む」で `extension/` を選ぶ。
  初回にごまOSのURLを入力する。

## ネットワークとapt

ブラウザは生TCPを開けないため、ゲストのネットにはWispプロキシが要る。
ページは `?wisp=wss://…` パラメータ（またはlocalStorage `goma-wisp`）で
Wispサーバーを指定できる。指定なしではネットなしで起動する
（コンソール作業・永続化はそのまま使える）。
unkernel.devの既定Wispは許可オリジン限定のため、このページを別ドメインで
公開する場合は自分のWispプロキシが要る。aptが実際にパッケージを
落とせるかは実機＋Wisp環境で未検証。

## 公開手順（未実施）

1. このフォルダの中身（`build/` を除く）をGitHub Pagesのリポジトリへ追加。
   例: 既存goma-osリポジトリの `unkernel-ubuntu/` 配下。
2. サイズ確認: 最大ファイルはerofsイメージ58,425,344バイトで
   **100MB制限内**。unkernel.wasmは13,346,400バイト。
   リポジトリ全体の上限（推奨1GB）にも収まる。
3. GitHub PagesはRangeリクエストに応答するので、erofsの遅延読み込みが効く。
4. 公開後に実機Chromebookで開き、起動時間・永続化・PWAインストールを確認する。
   cross-origin isolationが無いPagesでは複数CPUは使えず1CPU起動になる
   （unkernel.dev実機の4CPUより遅くなる可能性。メモリ512MiB推奨はそのまま）。

## ライセンス・商標

- unkernel: カーネル/エミュレータはGPL-2.0、JS SDK/ウェブUIはMIT
  （`vendor/unkernel/LICENSE-GPL.txt` / `LICENSE-MIT.txt` / `THIRD-PARTY.md`）。
- xterm.js: MIT（`vendor/xterm/LICENSE`）。
- UbuntuおよびCanonicalはCanonical Ltd.の登録商標。
  このページはCanonicalの公式製品ではない。
- Ubuntuのパッケージは各パッケージのライセンスに従う
  （イメージ内の `/usr/share/doc/*/copyright` 参照）。
