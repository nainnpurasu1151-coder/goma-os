# ごまOS v2（unkernel + 本物のUbuntu + GUI + apt）

学校のChromebookのブラウザの中で、本物のUbuntu 26.04.1 LTS (arm64) が
unkernel（本物のLinuxカーネルをWebAssembly化したもの）の上で起動する。
見た目だけの「Ubuntu風」ではない。`/etc/os-release` も systemd も本物。
v2で軽量デスクトップ（GUI）とapt（ネット経由のパッケージ追加）が入った。

公開URL: https://nainnpurasu1151-coder.github.io/goma-os/unkernel-ubuntu/

既存の自作x86_64/Windows線（`~/workspace/goma-os/` の他部分）には触っていない。

## 実測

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
  video/inputグループ所属（fb0/evdevアクセス）。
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
./host-tools/old/usr/bin/mkfs.erofs -L kwroot -zzstd,15 goma-ubuntu-v2.erofs rootfs
node gui-test.mjs "$PWD/goma-ubuntu-v2.erofs" 768   # GUI起動検証
node apt-test.mjs "$PWD/goma-ubuntu-v2.erofs"       # apt検証（要ローカルミラー）
# 分割（25MB未満×8）
split -b 21589504 -d goma-ubuntu-v2.erofs ../distro/goma-ubuntu.erofs.part
node serve.mjs .. 8931         # ローカル配信（Range対応）
```

順序注意: `extract-debs.py` は削ったファイルを復活させるので、
必ず extract → configure → prepare の順で実行する。

erofsイメージは読み取り専用で、変更はブラウザ内の永続データディスク
（OPFS、失敗時はIndexedDB）に残る。

## 公開更新手順（v2）

GitHubリポジトリ `nainnpurasu1151-coder/goma-os` の `unkernel-ubuntu/` 配下で、
次を置き換える（Webアップロード、1ファイル25MB未満）:

- `index.html`（1,827バイト）
- `app.js`（8,169バイト）
- `style.css`（1,461バイト）
- `sw.js`（3,936バイト）
- `README.md`（このファイル）
- `distro/goma-ubuntu.erofs.part00` 〜 `part07`（各21,589,504バイト、置き換え＋追加）

`vendor/`、`extension/`、`manifest.webmanifest`、`icon.svg` は変更なし。
Pagesのワークフロー（`.github/workflows/pages.yml`）は
`unkernel-ubuntu/` を丸ごとsiteへコピーする設定済みなので変更不要。
公開後は公開URLで全アセット200と分割ファイルのRange 206を確認し、
実機でデスクトップ起動・apt・日本語入力を確認する。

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

- Chromebook実機でのv2デスクトップ描画・操作感・起動時間
  （Nodeでは描画確認済み。実機は1CPUの可能性があり遅くなる見込み）。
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
