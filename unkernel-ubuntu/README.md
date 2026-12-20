# ごまOS v3（ブラウザ専用・超軽量）

学校のChromebookのブラウザの中で、ブラウザ専用の最小構成Linuxが
unkernel（本物のLinuxカーネルをWebAssembly化したもの）の上で起動する。
川原の指示（2026-12-20）「ブラウザ以外の機能いらないから軽くして」を受け、
v2.1のデスクトップ一式を捨て、起動したらすぐEpiphany（WebKitGTK）が
全画面で開く形にした。土台はUbuntu 26.04.1 LTS (arm64) 最小構成
（systemd・Xorg・Openbox・fcitx5/mozc・IPAゴシックのみ）。
デスクトップアプリ・apt/dpkg・Python/Perl・GTK3等は削除済み。
コンソール表示（デバッグ用）と永続ディスク（OPFS、ブックマーク等）は維持。
既存の永続ディスクはそのまま使える（user/ホーム/Epiphanyプロファイル互換。
古いデスクトップ設定は起動時にv3設定へ自動同期される）。

公開URL: https://nainnpurasu1151-coder.github.io/goma-os/unkernel-ubuntu/

既存の自作x86_64/Windows線（`~/workspace/goma-os/` の他部分）には触っていない。

## 実測

### v3（2026-12-20、Node上のunkernel SDK 0.3.0、メモリ1024MiB）

- 選定: Epiphany 49.2 + WebKitGTK 6.0（Ubuntu公式arm64パッケージ）。
  Falkon/QtWebEngineはGL無しでは描画できず容量も同等以上、NetSurfは
  現代のWeb（JS）に弱く、LuakitはWebKit同等容量で操作が特殊なため不採用。
  Alpine案はWebKit+Mesa+LLVMの容量が同等で、永続ディスク互換と
  既存ビルド経路を活かせるUbuntu最小構成を選んだ。
- 描画の要: WebKitGTKはEGL初期化が必須で、`/dev/dri`が無いこの環境では
  MesaのソフトウェアGLが要る。当初「Web process crashed」だった真因は
  prepareで削ったlibgallium/libLLVM/libz3欠落によるEGL初期化失敗
  （`EGL_BAD_PARAMETER`）。libgallium + softpipeドライバで描画成功。
  libLLVM（139MB）はsoftpipeでは使われないため、自作スタブ
  （`build/stub/`、337シンボル、55KB）に置換して大幅削減した。
  WebGL等のLLVM経路を使うページは未検証。
- イメージ: **erofs 232,415,232バイト（約222MB）**、
  SHA256 `34262e83c0e9aaf6a1d2400e37ed1fafae88eeb38054cc48a19a0d89b93a7d9e`、
  **11分割**（各21,128,658バイト、末尾のみ21,128,652バイト）。
  sw.jsはキャッシュ`goma-os-v7`、分割URLは`?v=3`。
  v2.1（約165MB）よりイメージは大きい（ブラウザ+WebKit+ソフトウェアGLの分）。
  ただし遅延読み込みのため起動時に全部は落とさない。
  動作面はデスクトップ一式が無くなり、ゲストメモリ使用量は
  ブラウザ表示後で約215MiB（1024MiB割当時）。
- Node実測（出荷イメージそのもの、新規起動）: 表示開始約6.1秒、
  ブラウザ自動起動・全画面スタートページ描画をフレーム取得で確認
  （約31秒地点、`build/v3-screenshot.png`）、systemd `running`・
  失敗ユニット0、`[FAILED]`なし、user権限で`/dev/fb0`読み書き・
  `/dev/input/event0`読み取り可、CA証明書112件・openssl verify OK、
  Epiphany既定確認ダイアログ無効（gsettings override）。
- 日本語: IPAゴシック + fcitx5/mozc（Ctrl+Space）を維持。
  mozcでの実入力変換は実機確認待ち。
- 未検証: Chromebook実機での起動・描画・操作感・実サイト表示、
  公開Wisp中継経由の実インターネット閲覧、WebGL、動画再生。
  実機確認は川原のみ可能。


### v1（2026-12-19、Chromebook実機で川原が確認）

- 起動・`systemctl is-system-running` = `running`・自動ログイン・
  再読み込み後の永続化（`~/test.txt` 残存）まで実機確認済み。
- 起動ログに赤文字が1つあった:
  `[FAILED] Failed to set up automount proc-sys-fs-binfmt_misc.automount`
  → v2で当該ユニットをマスクして修正（下記）。

### v2（2026-12-19、Node上のunkernel SDK 0.3.0、メモリ768MiB）

- Ubuntu: **26.04.1 LTS (Resolute Raccoon) arm64**、公式Ubuntu Base +
  ports.ubuntu.com の arm64パッケージ（合計370パッケージ）。
- イメージ: **erofs（zstd圧縮、ラベル `kwroot`）172,716,032バイト（約165MB）**
  - SHA256: `d1d50b60a148cf00fe3fbbd13b7396339ffa03f11ba18c0ea6c15454d1531c45`
  - GitHub Webアップロード上限25MBのため **8分割**
    （`distro/goma-ubuntu.erofs.part00`〜`part07`、各21,589,504バイト）。
    service workerがRangeリクエストを分割ファイルへ振り分けて
    1ファイルに見せかける（遅延読み込みが効くので、起動時に165MB全部は落とさない）。
    分割境界をまたぐRange読みの一致を検証済み。
- 起動: systemd `running`、**失敗ユニット0**、コンソールに `[FAILED]` なし。
  デスクトップ（Xorg/Openbox/tint2/PCManFM/LXTerminal/fcitx5/mozc）が
  自動起動し、フレーム取得で描画確認。evdev経由のキー入力で
  LXTerminalに `echo goma` が打てることも確認。
  ゲストメモリ使用量はデスクトップ起動後で約104〜111MiB（768MiB割当時）。
  Node上では表示開始まで約12秒、デスクトップ描画は約30秒地点で確認。
  実機（1CPUの可能性あり）ではこれより遅くなる見込み。
- apt: ローカルWispサーバー＋ローカルaptミラー経由で
  `apt-get update`（26.4MB取得）→ `apt-get install -y hello` →
  `Hello, world!` まで実測（`build/apt-test.mjs`）。
  公開Wisp中継＋実インターネット経由はVMのegress制約で直接検証できておらず、
  **実機での最終確認が必要**（下記「ネットワークとapt」）。

### v2.1（2026-12-19、Node上のunkernel SDK 0.3.0、メモリ768MiB）

- 実機で判明した権限バグを修正: `/dev/fb0`（root:video 660）と
  `/dev/input/event*`（root:root 660）をuserが開けずXorgが落ちていた。
  input/renderグループ作成とuserのvideo/input/render/audio所属を
  イメージに焼き込み、さらに永続overlayに古い`/etc/group`が残っていても
  効くよう、`goma-desktop.service`のExecStartPreで
  `/usr/local/sbin/goma-fix-devices`（root）が起動のたびに
  グループ作成・所属追加・デバイス権限修正を行う。手動chmod不要。
- aptのSSL検証失敗を修正: ca-certificatesのmaintainer script未実行で
  `/etc/ssl/certs`が空だったため、ビルド時に証明書バンドル
  （`ca-certificates.crt`、112証明書）とハッシュシンボリックリンク、
  `/etc/ca-certificates.conf`を生成して焼き込んだ（`prepare-rootfs.sh`）。
  ゲスト内で`openssl verify`がOKになることを確認。
- 見た目: 自作壁紙（プラム系グラデーション、PNG）、Openboxテーマ「Goma」、
  GTKアクセント色、角丸半透明のtint2パネル（ランチャー/タスク/時計）、
  デスクトップアイコン（ターミナル/テキストエディタ/ファイル/ホーム）、
  日本語右クリックメニュー、LXTerminal配色。ターミナルの自動起動はやめた。
  古いoverlayの設定が残っていても更新されるよう、セッション開始時に
  管理設定テンプレート（`/usr/share/goma-os/config/`）をマーカー付きで同期する。
- イメージ: **erofs 173,199,360バイト（約165MB、v2から+483,328バイト）**、
  SHA256 `77cbe6a1ea95e73d6c76dde0cfe6bd51cfbca405cbc5cef8f6ce3734d697f2d1`、
  8分割（各21,649,920バイト）。sw.jsはキャッシュ`goma-os-v5`、
  分割URLは`?v=2.1`（キャッシュ混ざり対策）。
- Node実測: 表示開始約12.2秒、デスクトップ描画をフレーム取得で確認
  （壁紙・アイコン・パネル・時計が見える。`build/v2.1-screenshot.png`）、
  失敗ユニット0、`goma-desktop` active、user権限で`/dev/fb0`読み書き可、
  ゲストメモリ使用量約74MiB（768MiB割当時）。

## GUI構成

RAM 4GB実機＋ユーザー空間エミュレーション＋Pagesでは1CPU起動の可能性を
前提に、軽さ優先で選んだ:

- **Xorg（fbdevドライバ、/dev/fb0）+ evdev入力**（キーボード/マウス/タブレット）
  - unkernelの表示は `/dev/fb0`（kwfb）とevdev。Wayland系はDRM/KMSと
    Mesaが要って重いため不採用。GNOME/XFCEも重いため不採用。
- **Openbox**（ウィンドウマネージャ）+ **tint2**（下部パネル:
  ランチャー/タスク/時計）+ **PCManFM**（ファイルマネージャ兼デスクトップ）
  + **LXTerminal** + **Mousepad**（テキストエディタ）
- **日本語**: IPAゴシックフォント（fonts-ipafont-gothic、約12MB。
  fonts-noto-cjkは約89MBで重いため不採用）、ja_JP.UTF-8ロケール、
  **fcitx5 + mozc**（Ctrl+Spaceで日本語入力切替）。
  LXTerminalのメニューが日本語表示になることを確認済み。
  mozcでの実入力変換は実機確認待ち。
- ページ側: canvasにフレーム描画、ポインタはタブレット絶対座標、
  キーはevdevへ。「デスクトップ / コンソール」切替ボタンで
  従来のxtermコンソールも残してある。
- メモリ割当の既定は768MiB（512/768/1024/1536から選択可）。

軽量化のため削ったもの（`build/prepare-rootfs.sh`）:
Mesa/LLVM/Gallium等のGL系ライブラリ（fbdev表示では不要、約200MB）、
man/info/ドキュメント（copyrightは残す）、ja/en以外のロケール、
poppler/ghostscriptデータ、Type1フォント、Adwaitaカーソルテーマ、
apt lists、i18nソース。削った分はaptで入れ直せる。

## ネットワークとapt

ブラウザは生TCPを開けないため、ゲストのネットはWispプロキシ経由になる。

- 既定で公開Wisp中継（`wss://anura.pro/`、`wss://wisp.mercurywork.shop/`）
  に接続する。手間ゼロでaptが使える形を優先した。
  - 中継は接続先ホスト名を見る。aptの取得先はhttps化済み
    （`https://ports.ubuntu.com`）なので、パッケージの中身は中継に見えない。
    apt自体の署名検証も効く。
  - 公開中継は第三者運営で、止まる・遅い可能性がある。
- `?wisp=wss://自分のサーバー/`（またはlocalStorage `goma-wisp`）で差し替え可。
  `?net=0` でネットなし起動。
- 自前WispをこのVMで立てる案は、VMのegress制約（直接TCP不可で
  CONNECTチェーンが必要）と公開エンドポイントが約1時間で変わる
  （Pinggy無料枠）ため、川原の手間と安定性の面で不採用。
  ports.ubuntu.com等のミラーにCORSが無く、fetch経由の直接取得も不可だった。
- 使い方: デスクトップのLXTerminal（またはコンソール）で
  `sudo apt update && sudo apt install <パッケージ>`。
  初回はインデックス取得で数十MB落ちるので、充電しながらがおすすめ。

## rootfsへの変更点

`build/configure-rootfs.sh` と `build/prepare-rootfs.sh` が正本。要点:

- `/usr/local/sbin/kw-init`: unkernelの `/usr/lib/kw/rc` と
  `/usr/lib/kw/net background`（DHCP）を実行し、`/usr/bin/kwbox tty serve`
  を起動してから `exec /lib/systemd/systemd`（systemdがPID 1になる）。
- ユーザー `user`（uid 1000）+ sudoパスワードなし、コンソール自動ログイン。
  video/input/render/audioグループ所属（fb0/evdevアクセス）。
  起動時に`goma-fix-devices`が権限を直す（v2.1）。
- CA証明書バンドルをビルド時に生成（v2.1。aptのSSL検証に必須）。
- hostname `goma-os`、machine-id空（初回生成）、fstabは空（rootはoverlay）。
- apt sourcesはarm64用の ports.ubuntu.com（https）。
- マスクしたユニット: systemd-udevd、udev-trigger、modules-load、
  remount-fs、swap.target、serial-getty@hvc0、
  **proc-sys-fs-binfmt_misc.automount、systemd-binfmt**（v2で追加。
  既にマウント済みでFAILEDになる赤文字の修正）。
- GUI: Xorg固定構成（`/etc/X11/xorg.conf.d/10-goma.conf`、fbdev+evdev、
  日本語キーボード）、`goma-desktop.service` でuserとして自動起動、
  セッションは `/usr/local/bin/goma-session`。
- dpkg status/infoは展開した.debから生成（maintainer scriptは未実行。
  Multi-Archに応じたinfoファイル名、md5sums/conffilesコピー済み）。
  fontconfig/mime/icon/glibキャッシュとjaロケール、ldconfigは
  ホスト側で事前生成（`prepare-rootfs.sh`）。

## 再現手順

```sh
cd build
# 1. Ubuntu Base取得 → rootfs/ に展開
# 2. ports.ubuntu.com から arm64 パッケージを download-only で取得
#    （systemd一式 + GUI一式 + fcitx5/mozc + locales）
python3 extract-debs.py        # .deb展開 + dpkg status/info生成
./configure-rootfs.sh          # 最小調整 + GUI設定
./prepare-rootfs.sh            # キャッシュ事前生成 + 軽量化
./host-tools/old/usr/bin/mkfs.erofs -L kwroot -zzstd,15 goma-ubuntu-v2.1.erofs rootfs
node gui-test.mjs "$PWD/goma-ubuntu-v2.1.erofs" 768   # GUI起動検証
node apt-test.mjs "$PWD/goma-ubuntu-v2.1.erofs"       # apt検証（要ローカルミラー）
# 分割（25MB未満×8）
split -b 21649920 -d goma-ubuntu-v2.1.erofs ../distro/goma-ubuntu.erofs.part
node serve.mjs .. 8931         # ローカル配信（Range対応）
```

順序注意: `extract-debs.py` は削ったファイルを復活させるので、
必ず extract → configure → prepare の順で実行する。

erofsイメージは読み取り専用で、変更はブラウザ内の永続データディスク
（OPFS、失敗時はIndexedDB）に残る。

## 公開更新手順（v3）

GitHubリポジトリ `nainnpurasu1151-coder/goma-os` の `unkernel-ubuntu/` 配下で、
次を置き換える（Webアップロード、1ファイル25MB未満）:

- `index.html`（1,871バイト）
- `app.js`（7,980バイト）
- `sw.js`（3,978バイト、キャッシュ`goma-os-v7`・分割URL`?v=3`）
- `README.md`（このファイル）
- `distro/goma-ubuntu.erofs.part00` 〜 `part10`
  （part00〜09は各21,128,658バイト、part10は21,128,652バイト。
  part00〜07は置き換え、part08〜10は新規）

`vendor/`、`extension/`、`manifest.webmanifest`、`icon.svg`、`style.css` は変更なし。
Pagesのワークフロー（`.github/workflows/pages.yml`）は
`unkernel-ubuntu/` を丸ごとsiteへコピーする設定済みなので変更不要。
公開後は公開URLで全アセット200と全分割ファイルのRange 206、
公開sw.jsのキャッシュ版（goma-os-v7）を確認してから実機テストを依頼する。
実機ではCtrl+Shift+R後に起動し、ブラウザ全画面表示・実サイト・
日本語入力を確認する。サイトデータは消さないこと（永続ディスクがそこにある）。

### v3再現手順（要点）

```sh
cd build
# rootfs-test = v2.1 rootfs + epiphany-browser + fcitx5-frontend-gtk4 展開済み
# （extract-debs2.py で新規debのみ展開）
tar -cf - -C rootfs-test . | tar -xf - -C rootfs-browser
python3 strip-browser.py "$PWD/rootfs-browser"   # ブラウザ以外を削除
# libLLVMをスタブに置換（build/stub/ 参照）、libz3削除、GALLIUM_DRIVER=softpipe
./configure-browser.sh   # セッション/サービス/スタートページ
./prepare-browser.sh     # 証明書・スキーマ・キャッシュ生成
./host-tools/old/usr/bin/mkfs.erofs -L kwroot -zzstd,15 goma-browser-v3.erofs rootfs-browser
node v3-test.mjs "$PWD/goma-browser-v3.erofs" 1024 "$PWD/v3-screenshot.ppm"
split -b 21128658 -d goma-browser-v3.erofs ../distro/goma-ubuntu.erofs.part
```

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
3. ごまOSのメモリ割当を選ぶ: **768MiB（おすすめ、GUI用）** /
   512MiB（コンソール中心なら可）/ 1024MiB / 1536MiB。
   RAM 4GBの実機では768MiBで十分軽く（ゲスト使用量は約110MiB）、
   大きくしすぎるとChrome側が圧迫されて逆に重くなる。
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

## 未検証点

- Chromebook実機でのv2.1デスクトップ描画・操作感・起動時間
  （v2は実機表示確認済みだが「チープ」と判定。v2.1の見た目はNodeで
  フレーム確認済み。実機は1CPUの可能性があり遅くなる見込み）。
- 公開Wisp中継＋実インターネット経由のapt
  （ローカルWisp＋ローカルミラーでは検証済み）。
- mozcでの日本語変換入力（プロセス起動までは確認済み）。
- 音声、ブラウザ等の重いGUIアプリ。

## ライセンス・商標

- unkernel: カーネル/エミュレータはGPL-2.0、JS SDK/ウェブUIはMIT
  （`vendor/unkernel/LICENSE-GPL.txt` / `LICENSE-MIT.txt` / `THIRD-PARTY.md`）。
- xterm.js: MIT（`vendor/xterm/LICENSE`）。
- UbuntuおよびCanonicalはCanonical Ltd.の登録商標。
  このページはCanonicalの公式製品ではない。
- Ubuntuのパッケージは各パッケージのライセンスに従う
  （イメージ内の `/usr/share/doc/*/copyright` 参照）。
