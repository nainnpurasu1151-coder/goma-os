//! ARM64 JIT（設計書 §8 段階3： Wasmコード生成）。
//!
//! 方式： ゲストの基本ブロックを WebAssembly モジュール（1ブロック＝
//! 1モジュール＝1関数）へ翻訳し、ホストにコンパイルさせる。生成コードは
//! レジスタと NZCV と SP を引数／戻り値で受け渡し、メモリアクセスだけを
//! インポート関数（`e.r` / `e.w` / `e.s`）経由でコアへ戻す。システム
//! レジスタ・例外・FP/SIMD 等はブロックに含めず、ブロックは必ずその手前で
//! 終わる（インタプリタが続きを実行する）。したがって意味論はインタプリタと
//! 一致し、翻訳できない命令は「ブロックを作らない」という形で明示的に
//! フォールバックする（成功したふりはしない、§9）。
//!
//! 実行バックエンドは2つ：
//! - Native： 生成した wasm バイト列を自前の最小インタプリタで実行する
//!   （ネイティブ環境での検証用。生成バイト列そのものを実行するので、
//!   コード生成の正しさはこの経路でも検証される）。
//! - Host： ブラウザ等のホストが実コンパイラでコンパイルし、
//!   `goma_jit_invoke` インポート経由で呼び出す（wasm32 のみ）。
//!
//! 制御層との関係（§4／§5.5）： ブロックキャッシュは派生状態であり、
//! スナップショットには含めない。復元時は全消去して再生成する。実行命令数の
//! 会計はブロック単位で正確に行い、決定的実行（入力ログ再生・スナップ
//! ショット復元で最終状態が一致）を壊さない。割り込みはブロック境界で
//! 配送する（非同期例外の配送点はアーキテクチャ上不定であり、ブロック境界は
//! 決定的であるため意味論は保たれる）。
//!
//! 無効化の契機（第2段でキー化に変更）： ブロックは (開始PC, 管轄TTBR値,
//! 変換エポック, EL) でキー付けされる。①コア経由のストアがコードページ
//! （ブロックを含むVAページ）へ書いたとき、そのページのブロックと形成不可
//! 記憶だけを破棄する ②TLBI／TCR／SCTLR／MAIR の書き込みでは変換エポック
//! を進め、旧エポックのブロックを到達不能にする（TTBR の書き込みでは
//! 無効化しない。キーの TTBR 成分が吸収し、旧空間のブロックは戻ってきた
//! ときに再利用できる）③スナップショット復元・リセットでは全破棄する。
//! デバイス DMA による RAM 直接書き換えはコアを経由しないため、この無効化の
//! 対象外である（現行のデバイス集合ではコード領域への DMA 書き込みは発生
//! しない。ストレージ DMA を実装する際はマシン層で同じ通知が必要）。

use std::collections::{HashSet, VecDeque};
use std::rc::Rc;

use crate::cpu::{FastBuildHasher, FastMap};
use crate::error::{GomaError, Result};

/// 翻訳失敗を表すローカル結果型（Err(()) = 対象外、フォールバックする）。
type EResult<T> = std::result::Result<T, ()>;
use crate::machine::bus::AddressSpace;
use super::decode::{decode, Decoded, LoadForm};
use super::mmu::JitMemErr;
use super::{Arm64Core, StepResult};

/// ブロックの最大命令数。
const MAX_BLOCK_INSNS: usize = 64;
/// ブロック形成を始めるまでのリーダ実行回数（ホットネス閾値）。
const HOT_THRESHOLD: u32 = 4;

// ---- ローカル変数の割当（生成関数のシグネチャと対応） ----
// 引数： 0..=30 = x0..x30、31 = SP、32 = NZCV、33 = budget
const L_SP: u32 = 31;
const L_NZCV: u32 = 32;
const L_BUDGET: u32 = 33;
// 宣言ローカル：
const L_EXEC: u32 = 34; // 実行済み命令数
const L_NEXTPC: u32 = 35; // 次PC
const L_T0: u32 = 36; // 汎用テンポラリ（T0..T11 = 36..=47）
const L_VAL: u32 = 48; // ロード値
const L_ADDR: u32 = 49; // 実効アドレス
const L_BASE: u32 = 50; // ベースアドレス（書き戻し用）
const L_EXIT: u32 = 51; // 終了コード（i32）
const L_ST: u32 = 52; // ヘルパ状態（i32）

fn t(i: u32) -> u32 {
    L_T0 + i
}

/// 生成バイト列の内容ハッシュ（FNV-1a 64）。内容キャッシュのキーに使う。
/// 衝突時はバイト列そのものの比較で検証するため、ハッシュは索引専用。
fn content_hash(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// 形成時の命令ワード列のハッシュ（FNV-1a 64。第5段）。
/// content_hash と同じ定数・同じ手順で、ワード列を LE バイト列として
/// 混ぜる。要再検証の照合で「現在のコードバイト」と比べるための指紋。
fn code_hash(words: &[u32]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &w in words {
        for b in w.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

/// TLBI（op1=0, CRn=8）の精密無効化の分類（ARM ARM のエンコーディング表）。
/// IS形（CRm=3）と非IS形（CRm=7）は、単一コア・共有ドメインなしの
/// 本モデルでは意味論が同じため同一に扱う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TlbiScope {
    /// 全エントリ対象（VMALLE1 / ALLE1 / VMALLS12E1）
    All,
    /// VA単位（VAE1 / VAAE1 / VALE1 / VAALE1）。ASID を問う変種も、
    /// ページ単位で全キーを落とすため同じ落とし方でカバーできる
    VaPage,
    /// ASID単位（ASIDE1）
    Asid,
    /// 分類不能（レンジ系 CRm=0/4 など）。安全側に倒す
    Unknown,
}

fn classify_tlbi(crm: u32, op2: u32) -> TlbiScope {
    match crm {
        3 | 7 => match op2 {
            0 | 4 | 6 => TlbiScope::All,
            1 | 3 | 5 | 7 => TlbiScope::VaPage,
            2 => TlbiScope::Asid,
            _ => TlbiScope::Unknown,
        },
        _ => TlbiScope::Unknown,
    }
}

/// TLBI の VA オペランド（bits[43:0] = VA[55:12]）からページ番号
/// （VA >> 12）を復元する。上位は VA[55] の符号拡張（正準アドレスでは
/// VA[63:56] は VA[55] の複写であり、48bit VA でも 52bit VA でも一致する）。
fn tlbi_va_page(operand: u64) -> u64 {
    let p = operand & ((1u64 << 44) - 1);
    if p & (1u64 << 43) != 0 {
        p | (0xFFu64 << 44)
    } else {
        p
    }
}

/// TLBI ASIDE1 のオペランドから ASID を取り出す（ARM ARM： ASID は
/// Xt の bits[63:48]。8bit ASID 時は bits[55:48] が ASID で上位は 0）。
fn tlbi_asid(operand: u64) -> u16 {
    (operand >> 48) as u16
}

// 終了コード
const EXIT_OK: u32 = 0;
const EXIT_FAULT: u32 = 1; // データアボート（jit_fault に詳細）
const EXIT_ENGINE: u32 = 2; // バスエラー（jit_engine_error に詳細）
const EXIT_SP_ALIGN: u32 = 3; // SPアライメントフォルト
const EXIT_HOST_TRAP: u32 = 0xFFFF; // ホスト側コンパイル済みコードのトラップ

/// JITの実行バックエンド。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitMode {
    /// 生成バイト列を自前インタプリタで実行（ネイティブ検証用）
    Native,
    /// ホスト（ブラウザ）がコンパイルして invoke する（wasm32）
    Host,
}

/// JITの統計（観測用、§4.1）。
#[derive(Debug)]
pub struct JitStats {
    pub formed: u64,
    pub form_failed: u64,
    pub runs: u64,
    pub insns_executed: u64,
    pub declined: u64,
    pub invalidations: u64,
    pub mem_faults: u64,
    // ---- 第2段の実測用内訳（観測のみ、意味論に影響しない） ----
    /// decline理由： 形成不可として記憶済み（never）
    pub decline_never: u64,
    /// decline理由： リーダでない
    pub decline_not_leader: u64,
    /// decline理由： ホットネス閾値未満
    pub decline_cold: u64,
    /// decline理由： ホスト側コンパイル未完
    pub decline_not_ready: u64,
    /// decline理由： 予算不足／ブロック長超過／実行0命令
    pub decline_budget: u64,
    /// 形成失敗理由： 先頭命令が対象外（Stop／デコード不能）で長さ0
    pub form_fail_stop_first: u64,
    /// 形成失敗理由： 長さ1（自己ループ以外）
    pub form_fail_short: u64,
    /// 形成失敗理由： コード生成が対象外命令に当たった
    pub form_fail_emit: u64,
    /// 形成失敗理由： 生成バイト列のパース失敗
    pub form_fail_parse: u64,
    /// 無効化契機： invalidate_all（変換系レジスタ書き込み・復元等）
    pub inv_all: u64,
    /// 無効化契機： コードページへのストア
    pub inv_store: u64,
    // ---- 第3段の実測用内訳（観測のみ、意味論に影響しない） ----
    /// エポック前進の回数（TLBI／SCTLR／TCR／MAIR 由来の合計）
    pub epoch_bumps: u64,
    /// 形成のうち、同じ開始PCが過去に形成されたことがある回数（再形成）
    pub formed_reform: u64,
    /// 形成された内容（wasmバイト列）の相異なる数
    pub formed_distinct_contents: u64,
    /// 内容キャッシュ再利用で parse／新規ID採番を省略できた形成回数
    pub form_reuse_hits: u64,
    /// TLBI の (CRm, op2) 別ヒストグラム（index = CRm*8 + op2）
    pub tlbi_hist: [u64; 128],
    /// 精密無効化を行った TLBI の回数（第3段）
    pub tlbi_precise_events: u64,
    /// 精密無効化で実際に落としたブロック数（第3段）
    pub tlbi_precise_dropped: u64,
    // ---- 第5段の実測用内訳（観測のみ、意味論に影響しない） ----
    /// ASIDE1 で「要再検証」の印を付けたブロック数（延べ）
    pub reval_marked: u64,
    /// 要再検証ブロックの照合を実行した回数
    pub reval_checked: u64,
    /// 照合で不一致／照合不能により落としたブロック数
    pub reval_mismatch: u64,
    // ---- 第6段の実測用内訳（観測のみ、意味論に影響しない） ----
    /// decline理由： タイマ満期をまたぐため JIT 実行を辞退した回数
    /// （辞退した分はインタプリタが実行し、割り込み配送点が両モードで
    /// 一致する。辞退そのものはカバレッジを下げるが、満期をまたぐ
    /// ブロックは全体のごく一部であるはずで、実測で確認する）
    pub decline_timer: u64,
    /// decline理由： GICに保留中の割り込みがあるがDAIFでマスクされて
    /// いるため JIT 実行を辞退した回数（第6段の続き。ブロック内に
    /// `msr daifclr` が含まれていると、インタプリタではその直後で
    /// 割り込みが取られるのに対し、JITではブロック末尾まで遅れる。
    /// 復元直後はキャッシュが冷えていてインタプリタ実行になるため、
    /// 配送点がずれて分岐する。保留が解けるか取られるまでの短い
    /// 窓だけ辞退するため、定常時のコストは小さいはずで実測で確認する）
    pub decline_irq_masked: u64,
}

impl Default for JitStats {
    fn default() -> Self {
        JitStats {
            formed: 0,
            form_failed: 0,
            runs: 0,
            insns_executed: 0,
            declined: 0,
            invalidations: 0,
            mem_faults: 0,
            decline_never: 0,
            decline_not_leader: 0,
            decline_cold: 0,
            decline_not_ready: 0,
            decline_budget: 0,
            form_fail_stop_first: 0,
            form_fail_short: 0,
            form_fail_emit: 0,
            form_fail_parse: 0,
            inv_all: 0,
            inv_store: 0,
            epoch_bumps: 0,
            formed_reform: 0,
            formed_distinct_contents: 0,
            form_reuse_hits: 0,
            tlbi_hist: [0; 128],
            tlbi_precise_events: 0,
            tlbi_precise_dropped: 0,
            reval_marked: 0,
            reval_checked: 0,
            reval_mismatch: 0,
            decline_timer: 0,
            decline_irq_masked: 0,
        }
    }
}

/// 翻訳済み基本ブロック。派生状態（§5.5）でありスナップショット対象外。
pub struct JitBlock {
    pub id: u32,
    pub start_pc: u64,
    /// ブロック内の命令数（終端分岐を含む）
    pub len: u32,
    pub self_loop: bool,
    /// 生成した wasm モジュールバイト列
    pub wasm: Vec<u8>,
    /// Native 実行用にパースした命令列
    pub ops: Vec<WasmOp>,
    /// ローカル総数（引数＋宣言）
    pub n_locals: u32,
    /// 形成時にフェッチした命令ワード列の FNV-1a 64（第5段）。
    /// ASIDE1 の「要再検証」照合で使う：現在のメモリから読み直した
    /// ワード列のハッシュと比べ、一致すれば同じコードが残っている
    /// ことが分かる。wasm バイト列の内容ハッシュとは別で、こちらは
    /// 生成前の生コードバイトの指紋である。内容キャッシュで同じ Rc を
    /// 別キーに載せた場合も、同じ内容＝同じハッシュなので正しい。
    pub code_hash: u64,
    /// Host モードでホスト側コンパイルが完了したか。
    /// Cell にするのは、内容キャッシュ（modules）が同じ Rc を保持する
    /// ため Rc::get_mut では二度と書けなくなるから（第3段の実バグ：
    /// modules 導入後、Host モードで host_ready が永遠に立たずブロックが
    /// 実行されなくなった。measure-jit で runs≈0 として観測）。
    pub host_ready: std::cell::Cell<bool>,
}

/// ブロック表のキー： (開始PC, そのPCを管轄するTTBR値, 変換エポック, EL)。
/// TTBR をキーに含めることで、アドレス空間を切り替えても旧空間のブロック
/// は「キーが合わない」だけで使われなくなり、空間へ戻れば再利用できる
/// （第1段では TTBR 書き込みのたびに全消去していた）。変換エポックは
/// TLBI／TCR／MAIR／SCTLR の書き込みで進み、ページテーブル書き換え後に
/// 古い変換で形成したブロックを使わないことを保証する（インタプリタ
/// TLB の全消去と同じ保証水準）。EL を含めるのは、フェッチ権限が EL で
/// 異なるため（ブロックはフェッチ検査を迂回するので、形成時と異なる
/// EL で実行しない）。
/// ASID はキーに含めない（第4段改訂）。第4段の初版はキーの第5要素に
/// ASID を持たせたが、A/B 実測で Host モードのカバレッジが 86.6%→
/// 72.8% に悪化した（declined 105.9M→204.7M、not_leader 支配的）。
/// 原因はカーネル等の共有コードまで ASID ごとに分割されたことで、
/// チェーン照会が ASID 切替のたびに外れるため。ASID の記録は
/// JitState::asid_of（形成時台帳）に置き、ASIDE1 は台帳で落とす。
/// キーが第3段と同一のため、ディスパッチ／チェーンの挙動は第3段と
/// 変わらない。
pub type BlockKey = (u64, u64, u64, u64);

/// 保持するブロック数の上限。超えたら派生状態として全消去してよい。
const BLOCK_CAP: usize = 16384;
/// 内容キャッシュの上限（相異なるバイト列の保持数）。blocks とは独立に
/// 数える： 無効化で blocks から落ちても内容キャッシュは残り、再形成の
/// コンパイル省略に効く。超えたら全消去してよい（派生状態）。
const MODULE_CAP: usize = 32768;
/// 1回のディスパッチで連結実行する命令数の上限。割り込み配送は
/// ディスパッチ境界でのみ行われるため、タイマティック周期（数千万
/// サイクル）に対して十分小さい値に制限する。
const CHAIN_MAX_INSNS: u64 = 1024;

/// Native 実行器のスクラッチバッファ（確保済み容量を再利用する）。
#[derive(Default)]
pub struct ExecScratch {
    locals: Vec<u64>,
    stack: Vec<u64>,
    labels: Vec<Label>,
}

/// JIT全体の状態。コアの派生状態として保持する。
pub struct JitState {
    pub mode: JitMode,
    pub blocks: FastMap<BlockKey, Rc<JitBlock>>,
    /// リーダPCの実行回数（ホットネス判定）。無効化では消さない
    /// （単なる温かさの記録であり、保持しても意味論に影響しない）。
    pub seen: FastMap<u64, u32>,
    /// 形成に失敗した／対象外の開始PC。コードページへのストアで
    /// 該当ページ分だけ消え、それ以外では保持される（内容依存の
    /// 判定であり、保持しすぎても失うのはカバレッジだけ）。
    pub never: HashSet<u64, FastBuildHasher>,
    /// ブロックを含むVAページ集合（ページ番号 = VA >> 12）
    pub code_pages: HashSet<u64>,
    /// 過去に形成した開始PCの集合（観測専用： 再形成の判定に使う）
    pub formed_pcs: HashSet<u64, FastBuildHasher>,
    /// 過去に形成した内容ハッシュの集合（観測専用： 相異なる内容数）
    pub formed_contents: HashSet<u64, FastBuildHasher>,
    /// 内容キャッシュ： wasmバイト列のハッシュ → 形成済みブロック。
    /// 無効化で blocks から落ちたブロックでも、再形成時にフェッチした
    /// 命令から生成したバイト列が完全一致すれば、そのコンパイル成果物
    /// （Native のパース結果／Host のコンパイル済みモジュール）を再利用
    /// できる。バイト列は開始PCを含む絶対アドレスを埋め込むため、一致は
    /// 「同じPC・同じ命令列・同じ意味論」を意味する（第3段）。
    pub modules: FastMap<u64, Rc<JitBlock>>,
    /// 形成時ASIDの台帳（第4段改訂）： ブロックキー → そのブロックの
    /// 開始ページの形成時 ASID。開始ページの変換が global（または
    /// MMU無効）のブロックは載せない（ASIDE1 の対象外。ARM ARM：
    /// ASIDE1 はその ASID の非 global エントリだけを無効化する）。
    /// キーには ASID を含めないため、台帳は形成時にだけ書き、落とす
    /// 側は台帳を見て落とす。台帳に無いキーは落とさない（global 扱い）。
    /// 台帳の整合性は blocks と連動させる： blocks からキーを落とす
    /// 側は同じキーを台帳からも落とす。台帳に残った古いキーは無害
    /// （jit_mark_asid_revalidate は blocks 側を走査するため読まれない）が、
    /// 肥大化を避けるため落とす側で消す。
    pub asid_of: FastMap<BlockKey, u16>,
    /// 要再検証ブロックのキー集合（第5段）。ASIDE1 で印を付けられた
    /// ブロックはここに入り、次回ディスパッチ時に現在のコードバイト
    /// と照合してから実行する（一致すればそのまま実行し印を外す、
    /// 不一致なら落としてインタプリタに任せる）。派生状態であり、
    /// スナップショット対象外。blocks からキーを落とす側は同じキー
    /// をここからも落とす。エポック前進で到達不能になった古いキー
    /// は jit_bump_epoch で刈る。
    pub revalidate: HashSet<BlockKey, FastBuildHasher>,
    /// Host モードでコンパイル待ちのブロックID
    pub pending: VecDeque<u32>,
    /// Host モードの連結基点（第6段）： 直近の host_invoke 開始時の
    /// (cycles, budget)。glue の連結中はコア側 cycles が未更新の
    /// ため、`jit_chain_lookup` はここから現在 cycles を復元する
    /// （実行済み = 開始時 budget - 照会時 budget）。
    /// invoke の外では読まれない。無効化・再生成で消える派生状態。
    pub chain_base: Option<(u64, u64)>,
    pub next_id: u32,
    /// 変換エポック（TLBI／変換系レジスタ書き込みで進む）
    pub epoch: u64,
    /// Native 実行器のスクラッチ（exec_ops が出し入れする）
    pub scratch: Option<ExecScratch>,
    pub stats: JitStats,
}

impl JitState {
    fn new(mode: JitMode) -> Self {
        JitState {
            mode,
            blocks: FastMap::default(),
            seen: FastMap::default(),
            never: HashSet::with_hasher(FastBuildHasher::default()),
            code_pages: HashSet::new(),
            formed_pcs: HashSet::with_hasher(FastBuildHasher::default()),
            formed_contents: HashSet::with_hasher(FastBuildHasher::default()),
            modules: FastMap::default(),
            asid_of: FastMap::default(),
            revalidate: HashSet::with_hasher(FastBuildHasher::default()),
            pending: VecDeque::new(),
            chain_base: None,
            next_id: 1,
            epoch: 0,
            scratch: None,
            stats: JitStats::default(),
        }
    }
}

/// ブロック入出力（レジスタ受け渡し）。
pub struct JitIo {
    pub regs: [u64; 31],
    pub sp: u64,
    pub nzcv: u8,
    pub budget: u64,
    pub next_pc: u64,
    pub executed: u64,
    pub exit: u32,
}

/// データアボートの詳細（ヘルパが記録し、ディスパッチャが例外を取る）。
pub struct JitFault {
    pub va: u64,
    pub fsc: u64,
    pub level: u64,
    pub is_write: bool,
    pub iss: u64,
}

/// ブロック形成の失敗。
pub enum FormErr {
    /// 先頭命令のフェッチで例外を取った（インタプリタの step と同じ扱い）
    FetchFault,
    /// エンジンエラー
    Engine(GomaError),
}

/// ディスパッチ結果。
pub enum JitDispatch {
    /// ブロックを実行した（命令数。フォルトを取った場合も含む）
    Ran(u64),
    /// フェッチフォルトで例外を取った（インタプリタの step と同じ扱い）
    FetchFaultTaken,
    /// ブロック実行はしなかった（インタプリタで進める）
    Declined,
    /// エンジンエラーで停止する。括弧内は会計に数える命令数。
    EngineError(u64),
}

// ================= wasm エンコーダ =================

struct Emit {
    b: Vec<u8>,
}

impl Emit {
    fn new() -> Self {
        Emit { b: Vec::with_capacity(1024) }
    }
    fn op(&mut self, op: u8) {
        self.b.push(op);
    }
    fn raw(&mut self, bytes: &[u8]) {
        self.b.extend_from_slice(bytes);
    }
    fn uleb(&mut self, mut v: u64) {
        loop {
            let byte = (v & 0x7F) as u8;
            v >>= 7;
            if v == 0 {
                self.b.push(byte);
                break;
            }
            self.b.push(byte | 0x80);
        }
    }
    fn sleb(&mut self, v: i64) {
        let mut v = v;
        loop {
            let byte = (v & 0x7F) as u8;
            v >>= 7;
            let done = (v == 0 && byte & 0x40 == 0) || (v == -1 && byte & 0x40 != 0);
            if done {
                self.b.push(byte);
                break;
            }
            self.b.push(byte | 0x80);
        }
    }
    fn i64c(&mut self, v: i64) {
        self.op(0x42);
        self.sleb(v);
    }
    fn i32c(&mut self, v: i32) {
        self.op(0x41);
        self.sleb(v as i64);
    }
    fn get(&mut self, i: u32) {
        self.op(0x20);
        self.uleb(i as u64);
    }
    fn set(&mut self, i: u32) {
        self.op(0x21);
        self.uleb(i as u64);
    }
    fn call(&mut self, f: u32) {
        self.op(0x10);
        self.uleb(f as u64);
    }
}

// インポート関数インデックス
const F_MREAD: u32 = 0;
const F_MWRITE: u32 = 1;
const F_SPCHECK: u32 = 2;
const F_SYSREAD: u32 = 3;
const F_SYSWRITE: u32 = 4;
// 定義関数インデックス
const F_RUN: u32 = 5;

/// 生成関数の型： (x0..x30, sp, nzcv, budget) -> (x0..x30, sp, nzcv, next_pc, executed, exit)
fn module_bytes(body: &[u8], n_i64_locals: u32, n_i32_locals: u32) -> Vec<u8> {
    let mut m = Vec::with_capacity(body.len() + 128);
    m.extend_from_slice(&[0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00]);
    let mut e = Emit { b: Vec::new() };
    // ---- 型セクション ----
    let mut types = Emit::new();
    types.uleb(6); // 型は6つ
    // type0: run
    types.op(0x60);
    types.uleb(34);
    for _ in 0..34 {
        types.op(0x7E);
    }
    types.uleb(36);
    for _ in 0..35 {
        types.op(0x7E);
    }
    types.op(0x7F); // exit は i32
    // type1: mread (i64, i32, i32, i64) -> (i64, i32)
    types.op(0x60);
    types.uleb(4);
    types.raw(&[0x7E, 0x7F, 0x7F, 0x7E]);
    types.uleb(2);
    types.raw(&[0x7E, 0x7F]);
    // type2: mwrite (i64, i32, i64, i32, i64) -> (i32)
    types.op(0x60);
    types.uleb(5);
    types.raw(&[0x7E, 0x7F, 0x7E, 0x7F, 0x7E]);
    types.uleb(1);
    types.raw(&[0x7F]);
    // type3: spcheck (i64) -> (i32)
    types.op(0x60);
    types.uleb(1);
    types.raw(&[0x7E]);
    types.uleb(1);
    types.raw(&[0x7F]);
    // type4: sysread (i64, i64, i64) -> (i64, i32)
    // 引数： (キー詰め込み, 現在SP, 現在NZCV)
    types.op(0x60);
    types.uleb(3);
    types.raw(&[0x7E, 0x7E, 0x7E]);
    types.uleb(2);
    types.raw(&[0x7E, 0x7F]);
    // type5: syswrite (i64) -> (i32)
    // 引数： PSTATE即値書き込みの詰め込み (op1 | field<<3 | imm<<6)
    types.op(0x60);
    types.uleb(1);
    types.raw(&[0x7E]);
    types.uleb(1);
    types.raw(&[0x7F]);
    e.uleb(types.b.len() as u64);
    m.push(1);
    m.extend_from_slice(&e.b);
    m.extend_from_slice(&types.b);
    // ---- インポートセクション ----
    let mut imp = Emit::new();
    imp.uleb(5);
    for (name, ty) in [("r", 1u64), ("w", 2), ("s", 3), ("y", 4), ("z", 5)] {
        imp.uleb(1); // モジュール名 "e"
        imp.b.push(b'e');
        imp.uleb(name.len() as u64);
        imp.b.extend_from_slice(name.as_bytes());
        imp.op(0x00); // func
        imp.uleb(ty);
    }
    let mut sec = Emit::new();
    sec.uleb(imp.b.len() as u64);
    m.push(2);
    m.extend_from_slice(&sec.b);
    m.extend_from_slice(&imp.b);
    // ---- 関数セクション ----
    m.push(3);
    m.extend_from_slice(&[2, 1, 0]); // 1関数、型0
    // ---- エクスポートセクション ----
    let mut exp = Emit::new();
    exp.uleb(1);
    exp.uleb(3);
    exp.b.extend_from_slice(b"run");
    exp.op(0x00);
    exp.uleb(F_RUN as u64);
    let mut sec2 = Emit::new();
    sec2.uleb(exp.b.len() as u64);
    m.push(7);
    m.extend_from_slice(&sec2.b);
    m.extend_from_slice(&exp.b);
    // ---- コードセクション ----
    let mut code_body = Emit::new();
    code_body.uleb(2); // ローカル宣言は2グループ
    code_body.uleb(n_i64_locals as u64);
    code_body.op(0x7E);
    code_body.uleb(n_i32_locals as u64);
    code_body.op(0x7F);
    code_body.b.extend_from_slice(body);
    code_body.op(0x0B); // end (func)
    let mut func = Emit::new();
    func.uleb(code_body.b.len() as u64);
    func.b.extend_from_slice(&code_body.b);
    let mut code = Emit::new();
    code.uleb(1); // 関数本体は1つ
    code.b.extend_from_slice(&func.b);
    let mut sec3 = Emit::new();
    sec3.uleb(code.b.len() as u64);
    m.push(10);
    m.extend_from_slice(&sec3.b);
    m.extend_from_slice(&code.b);
    m
}

// ================= 翻訳器 =================

const MASK32: i64 = 0xFFFF_FFFF;

/// フラグ付き加減算のキャリー入力源。
#[derive(Clone, Copy)]
enum Carry {
    Zero,
    One,
    FlagC,
}

/// 基本ブロックの翻訳器。意味論は decode.rs の exec と一致させること。
struct Tr {
    e: Emit,
    start_pc: u64,
    in_loop: bool,
}

impl Tr {
    // ---- レジスタ読み書き（exec の reg/reg_sp/set_reg/set_reg_sp/set_w に対応） ----
    fn reg(&mut self, i: u32) {
        if i == 31 {
            self.e.i64c(0);
        } else {
            self.e.get(i);
        }
    }
    fn reg_sp(&mut self, i: u32) {
        if i == 31 {
            self.e.get(L_SP);
        } else {
            self.e.get(i);
        }
    }
    fn set_reg(&mut self, i: u32) {
        if i == 31 {
            self.e.op(0x1A); // drop
        } else {
            self.e.set(i);
        }
    }
    fn set_reg_sp(&mut self, i: u32) {
        if i == 31 {
            self.e.set(L_SP);
        } else {
            self.e.set(i);
        }
    }
    /// set_w / set_reg32（32bit書き込みは上位をゼロ化）
    fn set_w(&mut self, i: u32, is32: bool) {
        if is32 {
            self.e.i64c(MASK32);
            self.e.op(0x83); // and
        }
        self.set_reg(i);
    }
    fn mask32(&mut self) {
        self.e.i64c(MASK32);
        self.e.op(0x83);
    }
    /// 符号拡張（bits → 64bit）。値がスタック上にある前提。
    fn sign_extend(&mut self, bits: u32) {
        if bits >= 64 {
            return;
        }
        self.e.i64c((64 - bits) as i64);
        self.e.op(0x86); // shl
        self.e.i64c((64 - bits) as i64);
        self.e.op(0x87); // shr_s
    }
    /// NZCV の1ビットを i64 の 0/1 で積む（shift: N=3, Z=2, C=1, V=0）
    fn nzcv_bit(&mut self, shift: u32) {
        self.e.get(L_NZCV);
        self.e.i64c(shift as i64);
        self.e.op(0x88); // shr_u
        self.e.i64c(1);
        self.e.op(0x83); // and
    }
    /// 条件コード評価。i32（0/1）を積む。decode.rs の condition_holds と一致。
    fn cond(&mut self, cond: u32) {
        match cond >> 1 {
            0 => self.nzcv_bit(2), // EQ: Z
            1 => self.nzcv_bit(1), // CS: C
            2 => self.nzcv_bit(3), // MI: N
            3 => self.nzcv_bit(0), // VS: V
            4 => {
                // HI: C && !Z
                self.nzcv_bit(1);
                self.nzcv_bit(2);
                self.e.i64c(1);
                self.e.op(0x85); // xor (NOT Z)
                self.e.op(0x83); // and
            }
            5 => {
                // GE: N == V
                self.nzcv_bit(3);
                self.nzcv_bit(0);
                self.e.op(0x85); // xor
                self.e.i64c(1);
                self.e.op(0x85); // xor (XNOR)
            }
            6 => {
                // GT: N == V && !Z
                self.nzcv_bit(3);
                self.nzcv_bit(0);
                self.e.op(0x85);
                self.e.i64c(1);
                self.e.op(0x85);
                self.nzcv_bit(2);
                self.e.i64c(1);
                self.e.op(0x85);
                self.e.op(0x83);
            }
            _ => self.e.i64c(1), // AL
        }
        if cond & 1 == 1 && cond != 0b1111 {
            self.e.i64c(1);
            self.e.op(0x85); // xor (反転)
        }
        self.e.op(0xA7); // i32.wrap_i64
    }

    /// フラグ付き加減算。スタック [a, b] → [結果]。NZCV を更新する。
    /// decode.rs の alu_flags とビット単位で一致させること。
    fn alu_flags(&mut self, sub: bool, carry: Carry, is32: bool) {
        let (ta, tb, tbeff, tfull, ts1, tcarry) = (t(0), t(1), t(2), t(3), t(4), t(5));
        self.e.set(tb);
        self.e.set(ta);
        if is32 {
            self.e.get(ta);
            self.mask32();
            self.e.set(ta);
            self.e.get(tb);
            self.mask32();
            self.e.set(tb);
        }
        // b_eff
        if sub {
            self.e.i64c(-1);
            self.e.get(tb);
            self.e.op(0x85); // xor → !b
            if is32 {
                self.mask32();
            }
            self.e.set(tbeff);
        } else {
            self.e.get(tb);
            self.e.set(tbeff);
        }
        // full = a + b_eff (+ cin)
        self.e.get(ta);
        self.e.get(tbeff);
        self.e.op(0x7C); // add
        match carry {
            Carry::Zero => {}
            Carry::One => {
                self.e.i64c(1);
                self.e.op(0x7C);
            }
            Carry::FlagC => {
                self.nzcv_bit(1);
                self.e.op(0x7C);
            }
        }
        self.e.set(tfull);
        // carry out
        if is32 {
            self.e.get(tfull);
            self.e.i64c(32);
            self.e.op(0x88); // shr_u
            self.e.i64c(1);
            self.e.op(0x83);
            self.e.set(tcarry);
        } else {
            // s1 = a + b_eff; c1 = s1 <u a; s2 = s1 + cin; c2 = s2 <u s1（cin∈{0,1}のとき正しい）
            self.e.get(ta);
            self.e.get(tbeff);
            self.e.op(0x7C);
            self.e.set(ts1);
            self.e.get(ts1);
            self.e.get(ta);
            self.e.op(0x54); // lt_u → i32
            self.e.op(0xAD); // extend_i32_u
            match carry {
                Carry::Zero => {
                    self.e.set(tcarry);
                }
                _ => {
                    self.e.set(tcarry);
                    self.e.get(ts1);
                    match carry {
                        Carry::One => self.e.i64c(1),
                        Carry::FlagC => self.nzcv_bit(1),
                        Carry::Zero => unreachable!(),
                    }
                    self.e.op(0x7C);
                    self.e.set(ts1); // ts1 = s2（full と同じ）
                    self.e.get(ts1);
                    // c2 = s2 <u (s2 - cin) ではなく s2 <u s1_original が必要。
                    // s1_original は失われたため、c2 は「cin==1 かつ s2==0」と等価
                    // （s1 + 1 が桁上がりするのは s1 == u64::MAX のときだけで、
                    // そのとき s2 == 0）。FlagC/One とも cin は 0/1。
                    self.e.op(0x50); // eqz → i32
                    self.e.op(0xAD);
                    match carry {
                        Carry::One => {}
                        Carry::FlagC => {
                            // c2 = (s2 == 0) && C
                            self.nzcv_bit(1);
                            self.e.op(0x83); // and
                        }
                        Carry::Zero => unreachable!(),
                    }
                    self.e.get(tcarry);
                    self.e.op(0x84); // or
                    self.e.set(tcarry);
                    // full = s2
                    self.e.get(ts1);
                    self.e.set(tfull);
                }
            }
        }
        // result
        self.e.get(tfull);
        if is32 {
            self.mask32();
        }
        self.e.set(t(8)); // tres
        // flags: sa, sb は元のオペランドの符号（alu_flags の a, b）
        let sign_shift = if is32 { 31 } else { 63 };
        // N = sr, Z = (result == 0)
        // nzcv = N<<3 | Z<<2 | C<<1 | V
        self.e.get(t(8));
        self.e.i64c(sign_shift);
        self.e.op(0x88);
        self.e.i64c(1);
        self.e.op(0x83);
        self.e.i64c(3);
        self.e.op(0x86); // shl → N<<3
        self.e.get(t(8));
        self.e.op(0x50); // eqz → i32
        self.e.op(0xAD);
        self.e.i64c(2);
        self.e.op(0x86); // Z<<2
        self.e.op(0x84); // or
        self.e.get(tcarry);
        self.e.i64c(1);
        self.e.op(0x86); // C<<1
        self.e.op(0x84);
        // V: sub なら (sa != sb) && (sr != sa)、add なら (sa == sb) && (sr != sa)
        self.e.get(ta);
        self.e.i64c(sign_shift);
        self.e.op(0x88);
        self.e.i64c(1);
        self.e.op(0x83);
        self.e.set(t(6)); // sa
        self.e.get(tb);
        self.e.i64c(sign_shift);
        self.e.op(0x88);
        self.e.i64c(1);
        self.e.op(0x83);
        self.e.set(t(7)); // sb
        self.e.get(t(6));
        self.e.get(t(7));
        self.e.op(0x85); // sa ^ sb
        if !sub {
            self.e.i64c(1);
            self.e.op(0x85); // == の場合は反転して (sa == sb)
        }
        self.e.get(t(8));
        self.e.i64c(sign_shift);
        self.e.op(0x88);
        self.e.i64c(1);
        self.e.op(0x83);
        self.e.get(t(6));
        self.e.op(0x85); // sr ^ sa
        self.e.op(0x83); // and → V
        self.e.op(0x84); // or (V は bit0)
        self.e.set(L_NZCV);
        self.e.get(t(8)); // 結果をスタックへ
    }

    /// フラグなし加減算。スタック [a, b] → [結果]（マスクは書き込み側で行う）。
    fn addsub_plain(&mut self, sub: bool) {
        if sub {
            self.e.op(0x7D);
        } else {
            self.e.op(0x7C);
        }
    }

    /// shift_value の即値量版。スタック [v] → [結果]。
    fn shifted_const(&mut self, shift: u32, amount: u32, is32: bool) {
        if is32 {
            let amt = amount & 31;
            self.mask32();
            match shift {
                0 => {
                    self.e.i64c(amt as i64);
                    self.e.op(0x86);
                    self.mask32();
                }
                1 => {
                    self.e.i64c(amt as i64);
                    self.e.op(0x88);
                }
                2 => {
                    // 符号拡張してから算術シフト
                    self.e.i64c(32);
                    self.e.op(0x86); // shl
                    self.e.i64c(32);
                    self.e.op(0x87); // shr_s → sext32
                    self.e.i64c(amt as i64);
                    self.e.op(0x87); // shr_s
                    self.mask32();
                }
                _ => {
                    // ROR (32bit): ((v >> n) | (v << ((32-n)&31))) & mask
                    if amt == 0 {
                        // そのまま（マスク済み）
                    } else {
                        let tv = t(9);
                        self.e.set(tv);
                        self.e.get(tv);
                        self.e.i64c(amt as i64);
                        self.e.op(0x88);
                        self.e.get(tv);
                        self.e.i64c((32 - amt) as i64);
                        self.e.op(0x86);
                        self.e.op(0x84);
                        self.mask32();
                    }
                }
            }
        } else {
            let amt = amount & 63;
            match shift {
                0 => {
                    self.e.i64c(amt as i64);
                    self.e.op(0x86);
                }
                1 => {
                    self.e.i64c(amt as i64);
                    self.e.op(0x88);
                }
                2 => {
                    self.e.i64c(amt as i64);
                    self.e.op(0x87);
                }
                _ => {
                    self.e.i64c(amt as i64);
                    self.e.op(0x8A); // rotr
                }
            }
        }
    }

    /// shift_value のレジスタ量版。スタック [v, amount_raw] → [結果]。
    fn shifted_dyn(&mut self, shift: u32, is32: bool) {
        let (tv, tn) = (t(9), t(10));
        self.e.set(tn); // amount raw
        self.e.set(tv); // value
        self.e.get(tn);
        self.e.i64c(if is32 { 31 } else { 63 });
        self.e.op(0x83); // amount & mask
        self.e.set(tn);
        if is32 {
            self.e.get(tv);
            self.mask32();
            match shift {
                0 => {
                    self.e.get(tn);
                    self.e.op(0x86);
                    self.mask32();
                }
                1 => {
                    self.e.get(tn);
                    self.e.op(0x88);
                }
                2 => {
                    self.e.i64c(32);
                    self.e.op(0x86);
                    self.e.i64c(32);
                    self.e.op(0x87);
                    self.e.get(tn);
                    self.e.op(0x87);
                    self.mask32();
                }
                _ => {
                    let tr_ = t(11);
                    self.e.set(tr_);
                    self.e.get(tr_);
                    self.e.get(tn);
                    self.e.op(0x88); // v >> n
                    self.e.get(tr_);
                    self.e.i64c(32);
                    self.e.get(tn);
                    self.e.op(0x7D); // 32 - n
                    self.e.i64c(31);
                    self.e.op(0x83); // & 31
                    self.e.op(0x86); // shl
                    self.e.op(0x84); // or
                    self.mask32();
                }
            }
        } else {
            self.e.get(tv);
            self.e.get(tn);
            match shift {
                0 => self.e.op(0x86),
                1 => self.e.op(0x88),
                2 => self.e.op(0x87),
                _ => self.e.op(0x8A),
            }
        }
    }

    /// extend_value。スタック [v] → [結果]。option/amount は静的。
    fn extend(&mut self, option: u32, amount: u32) {
        match option {
            0 => {
                self.e.i64c(0xFF);
                self.e.op(0x83);
            }
            1 => {
                self.e.i64c(0xFFFF);
                self.e.op(0x83);
            }
            2 => self.mask32(),
            3 => {}
            4 => self.sign_extend(8),
            5 => self.sign_extend(16),
            6 => self.sign_extend(32),
            _ => {}
        }
        if amount > 0 {
            self.e.i64c(amount as i64);
            self.e.op(0x86); // shl
        }
    }
}

impl Tr {
    /// データ処理系（メモリ・分岐・システム以外）の1命令を発行する。
    /// 翻訳対象外は Err(()) を返す（ブロック形成を中止する）。
    fn insn_dp(&mut self, d: &Decoded, insn_pc: u64) -> EResult<()> {
        use Decoded::*;
        match *d {
            Adr { adrp, imm, rd } => {
                let base = if adrp { insn_pc & !0xFFF } else { insn_pc };
                let offset = if adrp { imm << 12 } else { imm };
                self.e.i64c(base.wrapping_add(offset as u64) as i64);
                self.set_reg(rd);
            }
            AddSubImm { sub, setflags, is32, sh, imm12, rn, rd } => {
                let b = if sh { imm12 << 12 } else { imm12 };
                if setflags {
                    self.reg(rn);
                    self.e.i64c(b as i64);
                    self.alu_flags(sub, if sub { Carry::One } else { Carry::Zero }, is32);
                    self.set_w(rd, is32);
                } else {
                    self.reg_sp(rn);
                    self.e.i64c(b as i64);
                    self.addsub_plain(sub);
                    if is32 {
                        self.set_w(rd, true);
                    } else {
                        self.set_reg_sp(rd);
                    }
                }
            }
            LogicalImm { opc, is32, n, immr, imms, rn, rd } => {
                let mask = match super::decode_bitmask(n, immr, imms, is32) {
                    Some(m) => m,
                    None => return Err(()), // 実行時に未定義例外（ブロック対象外）
                };
                self.reg(rn);
                self.e.i64c(mask as i64);
                match opc {
                    0 => self.e.op(0x83),
                    1 => self.e.op(0x84),
                    2 => self.e.op(0x85),
                    _ => {
                        self.e.op(0x83);
                        // ANDS: 結果で N/Z を更新（C=V=0）
                        let tv = t(9);
                        self.e.set(tv);
                        self.e.get(tv);
                        self.e.i64c(if is32 { 31 } else { 63 });
                        self.e.op(0x88);
                        self.e.i64c(1);
                        self.e.op(0x83);
                        self.e.i64c(3);
                        self.e.op(0x86); // N<<3
                        self.e.get(tv);
                        if is32 {
                            self.mask32();
                        }
                        self.e.op(0x50);
                        self.e.op(0xAD);
                        self.e.i64c(2);
                        self.e.op(0x86); // Z<<2
                        self.e.op(0x84);
                        self.e.set(L_NZCV);
                        self.e.get(tv);
                    }
                }
                self.set_w(rd, is32);
            }
            MoveWide { opc, is32, hw, imm16, rd } => {
                let shift = hw * 16;
                if opc == 1 || (is32 && shift >= 32) {
                    return Err(()); // 実行時に未定義例外
                }
                match opc {
                    0 => {
                        self.e.i64c(!((imm16 << shift) as i64));
                        // ↑ !(imm16<<shift) を i64 定数として直接埋め込む
                    }
                    2 => {
                        self.e.i64c((imm16 << shift) as i64);
                    }
                    _ => {
                        // MOVK
                        if is32 {
                            self.e.get(rd);
                            self.mask32();
                        } else {
                            self.reg(rd);
                        }
                        self.e.i64c(!((0xFFFFu64 << shift) as i64));
                        self.e.op(0x83);
                        self.e.i64c((imm16 << shift) as i64);
                        self.e.op(0x84);
                    }
                }
                self.set_w(rd, is32);
            }
            Bitfield { opc, is32, immr, imms, rn, rd } => {
                let w: u32 = if is32 { 32 } else { 64 };
                if immr >= w || imms >= w || opc > 2 {
                    return Err(());
                }
                // 抽出形の宛先位置は opc によらず 0（インタプリタ側と同一の
                // 意味論。BFXIL の旧誤りについては decode.rs のコメント参照）。
                let (width, src_lsb, dst_lsb) = if imms >= immr {
                    (imms - immr + 1, immr, 0)
                } else {
                    (imms + 1, 0, w - immr)
                };
                let mask: u64 = if width >= 64 { u64::MAX } else { (1u64 << width) - 1 };
                let tfld = t(9);
                self.reg(rn);
                self.e.i64c(src_lsb as i64);
                self.e.op(0x88); // shr_u
                self.e.i64c(mask as i64);
                self.e.op(0x83);
                self.e.set(tfld); // field
                match opc {
                    2 => {
                        self.e.get(tfld);
                        self.e.i64c(dst_lsb as i64);
                        self.e.op(0x86);
                    }
                    0 => {
                        // SBFM: 符号ビットが立っていれば上位をフィルする
                        let tsh = t(10);
                        self.e.get(tfld);
                        self.e.i64c(dst_lsb as i64);
                        self.e.op(0x86); // shifted = field << dst_lsb
                        self.e.set(tsh);
                        let top = dst_lsb + width;
                        if top < 64 {
                            // select のスタック順： [真の値, 偽の値, 条件]
                            self.e.i64c((!0u64 << top) as i64);
                            self.e.get(tsh);
                            self.e.op(0x84); // 真： shifted | (!0 << top)
                            self.e.get(tsh); // 偽： shifted
                            self.reg(rn);
                            self.e.i64c((src_lsb + width - 1) as i64);
                            self.e.op(0x88);
                            self.e.i64c(1);
                            self.e.op(0x83); // 符号ビット (i64 0/1)
                            self.e.op(0xA7); // i32 化
                            self.e.op(0x1B); // select
                        } else {
                            self.e.get(tsh);
                        }
                    }
                    _ => {
                        // BFM
                        self.reg(rd);
                        self.e.i64c(!((mask << dst_lsb) as u64) as i64);
                        self.e.op(0x83);
                        self.e.get(tfld);
                        self.e.i64c(dst_lsb as i64);
                        self.e.op(0x86);
                        self.e.op(0x84);
                    }
                }
                self.set_w(rd, is32);
            }
            Extract { is32, rm, imm6, rn, rd } => {
                let w: u32 = if is32 { 32 } else { 64 };
                if imm6 >= w {
                    return Err(());
                }
                if imm6 == 0 {
                    self.reg(rm);
                } else if is32 {
                    self.reg(rn);
                    self.mask32();
                    self.e.i64c(32);
                    self.e.op(0x86);
                    self.reg(rm);
                    self.mask32();
                    self.e.op(0x84);
                    self.e.i64c(imm6 as i64);
                    self.e.op(0x88);
                    self.mask32();
                } else {
                    self.reg(rn);
                    self.e.i64c((64 - imm6) as i64);
                    self.e.op(0x86);
                    self.reg(rm);
                    self.e.i64c(imm6 as i64);
                    self.e.op(0x88);
                    self.e.op(0x84);
                }
                self.set_w(rd, is32);
            }
            AddSubShifted { sub, setflags, is32, shift, imm6, rm, rn, rd } => {
                if setflags {
                    self.reg(rn);
                    self.reg(rm);
                    self.shifted_const(shift, imm6, is32);
                    self.alu_flags(sub, if sub { Carry::One } else { Carry::Zero }, is32);
                } else {
                    self.reg(rn);
                    self.reg(rm);
                    self.shifted_const(shift, imm6, is32);
                    self.addsub_plain(sub);
                }
                self.set_w(rd, is32);
            }
            AddSubExtended { sub, setflags, is32, option, imm3, rm, rn, rd } => {
                if setflags {
                    self.reg_sp(rn);
                    self.reg(rm);
                    self.extend(option, imm3);
                    self.alu_flags(sub, if sub { Carry::One } else { Carry::Zero }, is32);
                    self.set_w(rd, is32);
                } else {
                    self.reg_sp(rn);
                    self.reg(rm);
                    self.extend(option, imm3);
                    self.addsub_plain(sub);
                    if is32 {
                        self.set_w(rd, true);
                    } else {
                        self.set_reg_sp(rd);
                    }
                }
            }
            LogicalShifted { opc, invert, is32, shift, imm6, rm, rn, rd } => {
                self.reg(rn);
                self.reg(rm);
                self.shifted_const(shift, imm6, is32);
                if invert {
                    self.e.i64c(-1);
                    self.e.op(0x85); // ~b
                }
                if is32 {
                    self.mask32();
                }
                let tv = t(9);
                self.e.set(tv); // b
                match opc {
                    0 => {
                        self.e.get(tv);
                        self.e.op(0x83);
                    }
                    1 => {
                        self.e.get(tv);
                        self.e.op(0x84);
                    }
                    2 => {
                        self.e.get(tv);
                        self.e.op(0x85);
                    }
                    _ => {
                        self.e.get(tv);
                        self.e.op(0x83);
                        let tr_ = t(10);
                        self.e.set(tr_);
                        self.e.get(tr_);
                        self.e.i64c(if is32 { 31 } else { 63 });
                        self.e.op(0x88);
                        self.e.i64c(1);
                        self.e.op(0x83);
                        self.e.i64c(3);
                        self.e.op(0x86);
                        self.e.get(tr_);
                        if is32 {
                            self.mask32();
                        }
                        self.e.op(0x50);
                        self.e.op(0xAD);
                        self.e.i64c(2);
                        self.e.op(0x86);
                        self.e.op(0x84);
                        self.e.set(L_NZCV);
                        self.e.get(tr_);
                    }
                }
                self.set_w(rd, is32);
            }
            Adc { sub, setflags, is32, rm, rn, rd } => {
                if setflags {
                    self.reg(rn);
                    self.reg(rm);
                    self.alu_flags(sub, Carry::FlagC, is32);
                } else {
                    // ADC: a + b + C / SBC: a - b - !C = a + !b + C
                    self.reg(rn);
                    self.reg(rm);
                    if sub {
                        self.e.i64c(-1);
                        self.e.op(0x85); // !b
                    }
                    self.e.op(0x7C); // a + b'
                    self.nzcv_bit(1);
                    self.e.op(0x7C); // + C
                }
                self.set_w(rd, is32);
            }
            CondSel { op, op2, is32, rm, cond, rn, rd } => {
                if !matches!((op, op2), (false, 0) | (false, 1) | (true, 0) | (true, 1)) {
                    return Err(());
                }
                // 偽側の値を先にテンポラリへ作る
                let tf = t(9);
                self.reg(rm);
                match (op, op2) {
                    (false, 0) => {}
                    (false, 1) => {
                        self.e.i64c(1);
                        self.e.op(0x7C); // rm + 1
                    }
                    (true, 0) => {
                        self.e.i64c(-1);
                        self.e.op(0x85); // !rm
                    }
                    _ => {
                        // CSNEG: -rm = 0 - rm
                        self.e.set(tf);
                        self.e.i64c(0);
                        self.e.get(tf);
                        self.e.op(0x7D);
                    }
                }
                self.e.set(tf);
                // select のスタック順： [真の値(rn), 偽の値, 条件]
                self.reg(rn);
                self.e.get(tf);
                self.cond(cond);
                self.e.op(0x1B); // select
                self.set_w(rd, is32);
            }
            CondCmp { sub, imm_form, is32, rm, imm5, cond, rn, nzcv } => {
                self.cond(cond);
                self.e.op(0x04); // if (result void)
                self.e.raw(&[0x40]);
                self.reg(rn);
                if imm_form {
                    self.e.i64c(imm5 as i64);
                } else {
                    self.reg(rm);
                }
                self.alu_flags(sub, if sub { Carry::One } else { Carry::Zero }, is32);
                self.e.op(0x1A); // drop result
                self.e.op(0x05); // else
                self.e.i64c(nzcv as i64);
                self.e.set(L_NZCV);
                self.e.op(0x0B); // end
            }
            DataProc1 { opcode, is32, rn, rd } => {
                self.insn_dataproc1(opcode, is32, rn)?;
                self.set_w(rd, is32);
            }
            DataProc2 { opcode, is32, rm, rn, rd } => {
                match opcode {
                    2 | 3 => {
                        self.reg(rn);
                        self.reg(rm);
                        self.emit_div(opcode == 3, is32);
                    }
                    8..=11 => {
                        self.reg(rn);
                        self.reg(rm);
                        self.shifted_dyn(opcode - 8, is32);
                    }
                    _ => return Err(()),
                }
                self.set_w(rd, is32);
            }
            DataProc3 { op31, o0, is32, rm, ra, rn, rd } => {
                if is32 && op31 != 0 {
                    return Err(());
                }
                match (op31, o0) {
                    (0, false) | (0, true) => {
                        self.reg(ra);
                        self.reg(rn);
                        self.reg(rm);
                        self.e.op(0x7E); // mul
                        if o0 {
                            self.e.op(0x7D); // acc - a*b
                        } else {
                            self.e.op(0x7C); // acc + a*b
                        }
                    }
                    (1, false) | (1, true) | (5, false) | (5, true) => {
                        // SMADDL/SMSUBL/UMADDL/UMSUBL
                        self.reg(ra);
                        self.reg(rn);
                        if op31 == 1 {
                            self.sign_extend(32);
                        } else {
                            self.mask32();
                        }
                        self.reg(rm);
                        if op31 == 1 {
                            self.sign_extend(32);
                        } else {
                            self.mask32();
                        }
                        self.e.op(0x7E);
                        if o0 {
                            self.e.op(0x7D);
                        } else {
                            self.e.op(0x7C);
                        }
                    }
                    _ => return Err(()), // SMULH/UMULH は対象外
                }
                if is32 {
                    self.set_w(rd, true);
                } else {
                    self.set_reg(rd);
                }
            }
            Hint { num } => {
                if num == 2 || num == 3 {
                    return Err(()); // WFE/WFI はブロック対象外
                }
                // NOP相当（何もしない）
            }
            _ => return Err(()),
        }
        Ok(())
    }

    /// DataProc1（RBIT/REV16/REV32/REV/CLZ/CLS）。結果をスタックへ。
    fn insn_dataproc1(&mut self, opcode: u32, is32: bool, rn: u32) -> EResult<()> {
        let tv = t(9);
        match opcode {
            0 => {
                // RBIT
                self.reg(rn);
                if is32 {
                    self.mask32();
                }
                self.e.set(tv);
                for (mask, sh) in [
                    (0x5555_5555_5555_5555u64, 1u32),
                    (0x3333_3333_3333_3333, 2),
                    (0x0F0F_0F0F_0F0F_0F0F, 4),
                    (0x00FF_00FF_00FF_00FF, 8),
                    (0x0000_FFFF_0000_FFFF, 16),
                    (0x0000_0000_FFFF_FFFF, 32),
                ] {
                    self.e.get(tv);
                    self.e.i64c(mask as i64);
                    self.e.op(0x83);
                    self.e.i64c(sh as i64);
                    self.e.op(0x86); // (v & m) << sh
                    self.e.get(tv);
                    self.e.i64c(sh as i64);
                    self.e.op(0x88); // v >> sh
                    self.e.i64c(mask as i64);
                    self.e.op(0x83);
                    self.e.op(0x84); // or
                    self.e.set(tv);
                }
                self.e.get(tv);
                if is32 {
                    // rev64(v) >> 32 が rev32(v)（v < 2^32 のとき）
                    self.e.i64c(32);
                    self.e.op(0x88);
                }
            }
            1 => {
                // REV16
                self.reg(rn);
                if is32 {
                    self.e.i64c(0xFF00_FF00);
                    self.e.op(0x83);
                    self.e.i64c(8);
                    self.e.op(0x88);
                    self.reg(rn);
                    self.e.i64c(0x00FF_00FF);
                    self.e.op(0x83);
                    self.e.i64c(8);
                    self.e.op(0x86);
                    self.e.op(0x84);
                    self.mask32();
                } else {
                    self.e.i64c(0xFF00_FF00_FF00_FF00u64 as i64);
                    self.e.op(0x83);
                    self.e.i64c(8);
                    self.e.op(0x88);
                    self.reg(rn);
                    self.e.i64c(0x00FF_00FF_00FF_00FFu64 as i64);
                    self.e.op(0x83);
                    self.e.i64c(8);
                    self.e.op(0x86);
                    self.e.op(0x84);
                }
            }
            2 | 3 => {
                if opcode == 3 && is32 {
                    return Err(()); // 実行時に未定義例外
                }
                self.reg(rn);
                self.e.set(tv);
                if opcode == 2 && is32 {
                    // (a as u32).swap_bytes()： 32bit 内でのバイトスワップ
                    self.e.get(tv);
                    self.mask32();
                    self.e.set(tv);
                    for (mask, sh) in [(0xFF00_FF00u64, 8u32), (0xFFFF_0000, 16)] {
                        self.e.get(tv);
                        self.e.i64c(mask as i64);
                        self.e.op(0x83);
                        self.e.i64c(sh as i64);
                        self.e.op(0x88);
                        self.e.get(tv);
                        self.e.i64c((!mask & 0xFFFF_FFFF) as i64);
                        self.e.op(0x83);
                        self.e.i64c(sh as i64);
                        self.e.op(0x86);
                        self.e.op(0x84);
                        self.mask32();
                        self.e.set(tv);
                    }
                    self.e.get(tv);
                } else {
                    // 64bit バイトスワップ（REV / REV32 の 64bit 形）
                    let swap = |e: &mut Emit, tv: u32, mask: u64, sh: u32| {
                        e.get(tv);
                        e.i64c(mask as i64);
                        e.op(0x83);
                        e.i64c(sh as i64);
                        e.op(0x88);
                        e.get(tv);
                        e.i64c((!mask) as i64);
                        e.op(0x83);
                        e.i64c(sh as i64);
                        e.op(0x86);
                        e.op(0x84);
                        e.set(tv);
                    };
                    swap(&mut self.e, tv, 0xFF00_FF00_FF00_FF00, 8);
                    swap(&mut self.e, tv, 0xFFFF_0000_FFFF_0000, 16);
                    swap(&mut self.e, tv, 0xFFFF_FFFF_0000_0000, 32);
                    self.e.get(tv);
                    if opcode == 2 {
                        self.mask32(); // exec: swap_bytes() & 0xFFFFFFFF
                    }
                }
            }
            4 => {
                // CLZ
                self.reg(rn);
                if is32 {
                    self.mask32();
                    self.e.op(0x67); // clz
                    self.e.i64c(32);
                    self.e.op(0x7D); // - 32
                } else {
                    self.e.op(0x67);
                }
            }
            5 => {
                // CLS: clz(x ^ (x >>s 1)) - 1（幅内）
                self.reg(rn);
                if is32 {
                    self.mask32();
                    self.sign_extend(32);
                }
                self.e.set(tv);
                self.e.get(tv);
                self.e.get(tv);
                self.e.i64c(1);
                self.e.op(0x87); // shr_s
                self.e.op(0x85); // xor
                self.e.op(0x67); // clz
                if is32 {
                    self.e.i64c(32);
                    self.e.op(0x7D);
                }
                self.e.i64c(1);
                self.e.op(0x7D); // - 1
            }
            _ => return Err(()),
        }
        Ok(())
    }

    /// 除算（UDIV/SDIV）。スタック [a, b] → [結果]。
    /// ゼロ除算は 0、SDIV のオーバーフローは被除数自身（インタプリタの
    /// wrapping_div と一致）。wasm のトラップを避けるため分岐で守る。
    fn emit_div(&mut self, signed: bool, is32: bool) {
        let (ta, tb) = (t(9), t(10));
        self.e.set(tb);
        self.e.set(ta);
        if is32 {
            self.e.get(ta);
            self.mask32();
            self.e.set(ta);
            self.e.get(tb);
            self.mask32();
            self.e.set(tb);
            if signed {
                self.e.get(ta);
                self.sign_extend(32);
                self.e.set(ta);
                self.e.get(tb);
                self.sign_extend(32);
                self.e.set(tb);
            }
        }
        let min_val: i64 = if is32 { i32::MIN as i64 } else { i64::MIN };
        // if tb == 0 { 0 } else { ... }
        self.e.get(tb);
        self.e.op(0x50); // eqz
        self.e.op(0x04); // if (result i64)
        self.e.raw(&[0x7E]);
        self.e.i64c(0);
        self.e.op(0x05); // else
        if signed {
            // if ta == MIN && tb == -1 { MIN } else { ta /s tb }
            self.e.get(ta);
            self.e.i64c(min_val);
            self.e.op(0x51); // eq
            self.e.get(tb);
            self.e.i64c(-1);
            self.e.op(0x51); // eq
            self.e.op(0x71); // i32.and
            self.e.op(0x04); // if (result i64)
            self.e.raw(&[0x7E]);
            self.e.i64c(if is32 { 0x8000_0000 } else { i64::MIN });
            self.e.op(0x05); // else
            self.e.get(ta);
            self.e.get(tb);
            self.e.op(0x7F); // div_s
            self.e.op(0x0B); // end
        } else {
            self.e.get(ta);
            self.e.get(tb);
            self.e.op(0x80); // div_u
        }
        self.e.op(0x0B); // end
    }
}

// ================= メモリ命令・分岐の発行 =================

impl Tr {
    /// フォルト脱出。ステータス検査の `if` の内側から呼ばれる前提で、
    /// $exit ブロックへの分岐深さは (ループ内 ? 2 : 1)。
    fn set_exit(&mut self, insn_pc: u64, index: u32, from_status: bool) {
        if from_status {
            self.e.get(L_ST);
            self.e.set(L_EXIT);
        }
        self.e.i64c(insn_pc as i64);
        self.e.set(L_NEXTPC);
        if self.in_loop {
            self.e.get(L_EXEC);
            self.e.i64c((index + 1) as i64);
            self.e.op(0x7C);
            self.e.set(L_EXEC);
        } else {
            self.e.i64c((index + 1) as i64);
            self.e.set(L_EXEC);
        }
        self.e.op(0x0C); // br
        self.e.uleb(if self.in_loop { 2 } else { 1 });
    }

    /// SPアライメント検査（rn == 31 のときのみ発行）。exec の check_sp_align に対応。
    fn sp_check(&mut self, insn_pc: u64, index: u32) {
        self.e.get(L_SP);
        self.e.call(F_SPCHECK);
        self.e.set(L_ST);
        self.e.get(L_ST);
        self.e.op(0x04); // if
        self.e.raw(&[0x40]);
        self.e.i32c(EXIT_SP_ALIGN as i32);
        self.e.set(L_EXIT);
        // set_exit と同じ後処理（終了コードは固定）
        self.e.i64c(insn_pc as i64);
        self.e.set(L_NEXTPC);
        if self.in_loop {
            self.e.get(L_EXEC);
            self.e.i64c((index + 1) as i64);
            self.e.op(0x7C);
            self.e.set(L_EXEC);
        } else {
            self.e.i64c((index + 1) as i64);
            self.e.set(L_EXEC);
        }
        self.e.op(0x0C);
        self.e.uleb(if self.in_loop { 2 } else { 1 });
        self.e.op(0x0B); // end if
    }

    /// ロード1本。ADDR ローカルにアドレスがある前提。exec の do_load に対応。
    fn access_load(
        &mut self,
        size_log2: u32,
        form: LoadForm,
        rt: u32,
        unpriv: bool,
        insn_pc: u64,
        index: u32,
    ) {
        let iss = Arm64Core::iss_for(size_log2, form != LoadForm::Zero, rt, form == LoadForm::SignTo64, false);
        self.e.get(L_ADDR);
        self.e.i32c((1i32) << size_log2);
        self.e.i32c(unpriv as i32);
        self.e.i64c(iss as i64);
        self.e.call(F_MREAD);
        self.e.set(L_ST);
        self.e.set(L_VAL);
        self.e.get(L_ST);
        self.e.op(0x04); // if status != 0
        self.e.raw(&[0x40]);
        self.set_exit(insn_pc, index, true);
        self.e.op(0x0B); // end if
        // 値の整形（do_load と一致）
        self.e.get(L_VAL);
        match form {
            LoadForm::Zero => {}
            LoadForm::SignTo32 => {
                self.sign_extend(8 << size_log2);
                self.mask32();
            }
            LoadForm::SignTo64 => {
                self.sign_extend(8 << size_log2);
            }
        }
        self.set_reg(rt);
    }

    /// ストア1本。exec の do_store に対応。
    fn access_store(
        &mut self,
        size_log2: u32,
        rt: u32,
        unpriv: bool,
        insn_pc: u64,
        index: u32,
    ) {
        let iss = Arm64Core::iss_for(size_log2, false, 31, true, false);
        self.e.get(L_ADDR);
        self.e.i32c((1i32) << size_log2);
        self.reg(rt);
        self.e.i32c(unpriv as i32);
        self.e.i64c(iss as i64);
        self.e.call(F_MWRITE);
        self.e.set(L_ST);
        // ステータス3 = コードページへの書き込み（自己書き換え）。ストア自体は
        // 完了しているので、この命令の直後でブロックを抜けて新しい命令列を
        // 読ませる（インタプリタは毎回メモリから読むため意味論が一致する）。
        self.e.get(L_ST);
        self.e.i32c(3);
        self.e.op(0x46); // i32.eq
        self.e.op(0x04);
        self.e.raw(&[0x40]);
        self.set_exit(insn_pc + 4, index, false);
        self.e.op(0x0B);
        self.e.get(L_ST);
        self.e.op(0x04);
        self.e.raw(&[0x40]);
        self.set_exit(insn_pc, index, true);
        self.e.op(0x0B);
    }

    /// System系の1命令を発行する（system_form で対象化したものだけ）。
    /// 意味論は decode.rs の exec_system と一致させること。
    fn insn_sys(&mut self, d: &Decoded, insn_pc: u64, index: u32) -> EResult<()> {
        let Decoded::System { word } = *d else {
            return Err(());
        };
        match system_form(word) {
            Some(SysForm::Nop) => Ok(()), // バリアは no-op
            Some(SysForm::Cfinv) => {
                self.e.get(L_NZCV);
                self.e.i64c(2);
                self.e.op(0x85); // i64.xor（C フラグ反転）
                self.e.set(L_NZCV);
                Ok(())
            }
            Some(SysForm::Mrs { key, rt }) => {
                let (op0, op1, crn, crm, op2) = key;
                let packed = (op0 as i64)
                    | (op1 as i64) << 2
                    | (crn as i64) << 5
                    | (crm as i64) << 9
                    | (op2 as i64) << 13;
                self.e.i64c(packed);
                self.e.get(L_SP);
                self.e.get(L_NZCV);
                self.e.call(F_SYSREAD);
                self.e.set(L_ST);
                self.e.set(L_VAL);
                self.e.get(L_ST);
                self.e.op(0x04); // if status != 0
                self.e.raw(&[0x40]);
                self.set_exit(insn_pc, index, true);
                self.e.op(0x0B); // end if
                self.e.get(L_VAL);
                self.set_reg(rt);
                Ok(())
            }
            Some(SysForm::DcZva { rt }) => {
                // addr = reg(rt) & !63 へ 8 本の 8 バイトゼロストア
                self.reg(rt);
                self.e.i64c(-64i64);
                self.e.op(0x83); // i64.and
                self.e.set(L_ADDR);
                for i in 0..8 {
                    if i > 0 {
                        self.e.get(L_ADDR);
                        self.e.i64c(8);
                        self.e.op(0x7C); // i64.add
                        self.e.set(L_ADDR);
                    }
                    self.access_store(3, 31, false, insn_pc, index);
                }
                Ok(())
            }
            Some(SysForm::PStateImm { op1, field, imm }) => {
                let packed = (op1 as i64) | (field as i64) << 3 | (imm as i64) << 6;
                self.e.i64c(packed);
                self.e.call(F_SYSWRITE);
                self.e.set(L_ST);
                self.e.get(L_ST);
                self.e.op(0x04); // if status != 0
                self.e.raw(&[0x40]);
                self.set_exit(insn_pc, index, true);
                self.e.op(0x0B); // end if
                Ok(())
            }
            None => Err(()),
        }
    }

    /// ロード/ストア系の1命令を発行する。対象外は Err(())。
    fn insn_mem(&mut self, d: &Decoded, insn_pc: u64, index: u32) -> EResult<()> {
        use Decoded::*;
        match *d {
            LdStImmUns { size, opc, simd, imm12, rn, rt } => {
                if simd {
                    return Err(());
                }
                if size == 3 && opc == 2 {
                    return Ok(()); // PRFM はNOP
                }
                let (load, log2, form) = match Arm64Core::ldst_form(size, opc, false) {
                    Some(x) => x,
                    None => return Err(()),
                };
                if rn == 31 {
                    self.sp_check(insn_pc, index);
                }
                self.reg_sp(rn);
                self.e.i64c((imm12 << log2) as i64);
                self.e.op(0x7C);
                self.e.set(L_ADDR);
                if load {
                    self.access_load(log2, form, rt, false, insn_pc, index);
                } else {
                    self.access_store(log2, rt, false, insn_pc, index);
                }
            }
            LdStUnscaled { size, opc, simd, mode, imm9, rn, rt } => {
                if simd {
                    return Err(());
                }
                if size == 3 && opc == 2 {
                    return Ok(()); // PRFUM はNOP
                }
                let (load, log2, form) = match Arm64Core::ldst_form(size, opc, false) {
                    Some(x) => x,
                    None => return Err(()),
                };
                let unpriv = mode == 0b10;
                if rn == 31 {
                    self.sp_check(insn_pc, index);
                }
                self.reg_sp(rn);
                self.e.set(L_BASE);
                if mode == 0b01 {
                    self.e.get(L_BASE);
                } else {
                    self.e.get(L_BASE);
                    self.e.i64c(imm9);
                    self.e.op(0x7C);
                }
                self.e.set(L_ADDR);
                if load {
                    self.access_load(log2, form, rt, unpriv, insn_pc, index);
                } else {
                    self.access_store(log2, rt, unpriv, insn_pc, index);
                }
                match mode {
                    0b11 => {
                        self.e.get(L_ADDR);
                        self.set_reg_sp(rn);
                    }
                    0b01 => {
                        self.e.get(L_BASE);
                        self.e.i64c(imm9);
                        self.e.op(0x7C);
                        self.set_reg_sp(rn);
                    }
                    _ => {}
                }
            }
            LdStRegOff { size, opc, simd, rm, option, s, rn, rt } => {
                if simd {
                    return Err(());
                }
                if size == 3 && opc == 2 {
                    return Ok(()); // PRFM（レジスタオフセット）はNOP
                }
                let (load, log2, form) = match Arm64Core::ldst_form(size, opc, false) {
                    Some(x) => x,
                    None => return Err(()),
                };
                if !matches!(option, 0b010 | 0b011 | 0b110 | 0b111) {
                    return Err(()); // 実行時に未定義例外
                }
                if rn == 31 {
                    self.sp_check(insn_pc, index);
                }
                self.reg(rm);
                self.extend(option, if s { log2 } else { 0 });
                let toff = t(11);
                self.e.set(toff);
                self.reg_sp(rn);
                self.e.get(toff);
                self.e.op(0x7C);
                self.e.set(L_ADDR);
                if load {
                    self.access_load(log2, form, rt, false, insn_pc, index);
                } else {
                    self.access_store(log2, rt, false, insn_pc, index);
                }
            }
            LdStLiteral { opc, simd, offset, rt } => {
                if simd {
                    return Err(());
                }
                if opc == 3 {
                    return Ok(()); // PRFM literal はNOP
                }
                let (log2, form) = match opc {
                    0 => (2, LoadForm::Zero),
                    1 => (3, LoadForm::Zero),
                    2 => (2, LoadForm::SignTo64),
                    _ => return Err(()),
                };
                self.e.i64c((insn_pc as i64).wrapping_add(offset));
                self.e.set(L_ADDR);
                self.access_load(log2, form, rt, false, insn_pc, index);
            }
            LdStPair { opc, simd, mode, load, imm7, rt2, rn, rt } => {
                if simd {
                    return Err(());
                }
                let (bytes, sign_pair) = match opc {
                    0 => (4u32, false),
                    2 => (8, false),
                    1 => (4, true),
                    _ => return Err(()),
                };
                if sign_pair && !load {
                    return Err(());
                }
                if rn == 31 {
                    self.sp_check(insn_pc, index);
                }
                let imm = imm7 * bytes as i64;
                self.reg_sp(rn);
                self.e.set(L_BASE);
                match mode {
                    0b01 => {
                        self.e.get(L_BASE);
                    }
                    _ => {
                        self.e.get(L_BASE);
                        self.e.i64c(imm);
                        self.e.op(0x7C);
                    }
                }
                self.e.set(L_ADDR);
                let log2 = if bytes == 4 { 2 } else { 3 };
                let form = if sign_pair { LoadForm::SignTo64 } else { LoadForm::Zero };
                if load {
                    self.access_load(log2, form, rt, false, insn_pc, index);
                    self.e.get(L_ADDR);
                    self.e.i64c(bytes as i64);
                    self.e.op(0x7C);
                    self.e.set(L_ADDR);
                    self.access_load(log2, form, rt2, false, insn_pc, index);
                } else {
                    self.access_store(log2, rt, false, insn_pc, index);
                    self.e.get(L_ADDR);
                    self.e.i64c(bytes as i64);
                    self.e.op(0x7C);
                    self.e.set(L_ADDR);
                    self.access_store(log2, rt2, false, insn_pc, index);
                }
                match mode {
                    0b11 | 0b01 => {
                        self.e.get(L_BASE);
                        self.e.i64c(imm);
                        self.e.op(0x7C);
                        self.set_reg_sp(rn);
                    }
                    _ => {}
                }
            }
            _ => return Err(()),
        }
        Ok(())
    }

    /// 終端分岐（非ループ）の発行。NEXTPC を設定する。
    fn branch_term(&mut self, d: &Decoded, insn_pc: u64) -> EResult<()> {
        use Decoded::*;
        match *d {
            BranchImm { link, offset } => {
                if link {
                    self.e.i64c((insn_pc + 4) as i64);
                    self.e.set(30);
                }
                self.e.i64c((insn_pc as i64).wrapping_add(offset));
                self.e.set(L_NEXTPC);
            }
            BranchCond { cond, offset } => {
                self.e.i64c((insn_pc as i64).wrapping_add(offset));
                self.e.i64c((insn_pc + 4) as i64);
                self.cond(cond);
                self.e.op(0x1B); // select
                self.e.set(L_NEXTPC);
            }
            CompareBranch { is32, nz, rt, offset } => {
                self.e.i64c((insn_pc as i64).wrapping_add(offset));
                self.e.i64c((insn_pc + 4) as i64);
                self.reg(rt);
                if is32 {
                    self.mask32();
                }
                self.e.op(0x50); // eqz → i32
                self.e.op(0xAD); // → i64 (v == 0)
                self.e.i64c(nz as i64);
                self.e.op(0x85); // xor → taken
                self.e.op(0xA7); // i32
                self.e.op(0x1B);
                self.e.set(L_NEXTPC);
            }
            TestBranch { nz, bit, rt, offset } => {
                self.e.i64c((insn_pc as i64).wrapping_add(offset));
                self.e.i64c((insn_pc + 4) as i64);
                self.reg(rt);
                self.e.i64c(bit as i64);
                self.e.op(0x88); // shr_u
                self.e.i64c(1);
                self.e.op(0x83); // bit value
                self.e.i64c(nz as i64);
                self.e.op(0x51); // eq → i32 (taken)
                self.e.op(0x1B);
                self.e.set(L_NEXTPC);
            }
            BranchReg { opc, rn } => {
                if opc > 2 {
                    return Err(());
                }
                let ttgt = t(11);
                self.reg(rn);
                self.e.set(ttgt);
                if opc == 1 {
                    self.e.i64c((insn_pc + 4) as i64);
                    self.e.set(30);
                }
                self.e.get(ttgt);
                self.e.set(L_NEXTPC);
            }
            _ => return Err(()),
        }
        Ok(())
    }

    /// 自己ループ終端分岐の発行（ループ内から呼ばれる）。
    /// `taken` を i32 で積むクロージャ相当を分岐種別ごとにここで処理する。
    fn branch_term_loop(&mut self, d: &Decoded, insn_pc: u64, len: u32) -> EResult<()> {
        use Decoded::*;
        // taken 条件を i32 で積む
        match *d {
            BranchImm { link, .. } => {
                if link {
                    self.e.i64c((insn_pc + 4) as i64);
                    self.e.set(30);
                }
                self.e.i32c(1);
            }
            BranchCond { cond, .. } => {
                self.cond(cond);
            }
            CompareBranch { is32, nz, rt, .. } => {
                self.reg(rt);
                if is32 {
                    self.mask32();
                }
                self.e.op(0x50);
                self.e.op(0xAD);
                self.e.i64c(nz as i64);
                self.e.op(0x85);
                self.e.op(0xA7);
            }
            TestBranch { nz, bit, rt, .. } => {
                self.reg(rt);
                self.e.i64c(bit as i64);
                self.e.op(0x88);
                self.e.i64c(1);
                self.e.op(0x83);
                self.e.i64c(nz as i64);
                self.e.op(0x51);
            }
            _ => return Err(()),
        }
        // if taken { exec += len; next = start; if exec + len > budget { br exit } br loop }
        // else { next = fallthrough; exec += len; br exit }
        self.e.op(0x04); // if
        self.e.raw(&[0x40]);
        self.e.get(L_EXEC);
        self.e.i64c(len as i64);
        self.e.op(0x7C);
        self.e.set(L_EXEC);
        self.e.i64c(self.start_pc as i64);
        self.e.set(L_NEXTPC);
        self.e.get(L_EXEC);
        self.e.i64c(len as i64);
        self.e.op(0x7C);
        self.e.get(L_BUDGET);
        self.e.op(0x56); // gt_u → i32
        self.e.op(0x0D); // br_if 2 → $exit（if=0, loop=1, block=2）
        self.e.uleb(2);
        self.e.op(0x0C); // br 1 → loop
        self.e.uleb(1);
        self.e.op(0x0B); // end if
        // not taken
        self.e.i64c((insn_pc + 4) as i64);
        self.e.set(L_NEXTPC);
        self.e.get(L_EXEC);
        self.e.i64c(len as i64);
        self.e.op(0x7C);
        self.e.set(L_EXEC);
        self.e.op(0x0C); // br 1 → $exit（loop=0, block=1）
        self.e.uleb(1);
        Ok(())
    }
}

/// ブロック全体を wasm モジュールバイト列へ翻訳する。
/// `insns` は終端分岐を除く本体、`terminator` は終端分岐（あれば）。
/// 翻訳できない命令があれば None。
fn emit_block(
    start_pc: u64,
    insns: &[(u64, Decoded)],
    terminator: Option<&(u64, Decoded)>,
    self_loop: bool,
) -> Option<Vec<u8>> {
    let total_len = insns.len() as u32 + if terminator.is_some() { 1 } else { 0 };
    let mut tr = Tr {
        e: Emit::new(),
        start_pc,
        in_loop: self_loop,
    };
    tr.e.op(0x02); // block $exit
    tr.e.raw(&[0x40]);
    if self_loop {
        // 予算がブロック長未満なら1回も回さず抜ける
        tr.e.i64c(total_len as i64);
        tr.e.get(L_BUDGET);
        tr.e.op(0x56); // gt_u
        tr.e.op(0x04); // if
        tr.e.raw(&[0x40]);
        tr.e.i64c(start_pc as i64);
        tr.e.set(L_NEXTPC);
        tr.e.op(0x0C); // br 1 → $exit
        tr.e.uleb(1);
        tr.e.op(0x0B); // end if
        tr.e.op(0x03); // loop $top
        tr.e.raw(&[0x40]);
    }
    for (i, (pc, d)) in insns.iter().enumerate() {
        let r = match d {
            Decoded::LdStImmUns { .. }
            | Decoded::LdStUnscaled { .. }
            | Decoded::LdStRegOff { .. }
            | Decoded::LdStLiteral { .. }
            | Decoded::LdStPair { .. } => tr.insn_mem(d, *pc, i as u32),
            Decoded::System { .. } => tr.insn_sys(d, *pc, i as u32),
            _ => tr.insn_dp(d, *pc),
        };
        if r.is_err() {
            return None;
        }
    }
    if self_loop {
        let (tpc, td) = terminator.unwrap();
        if tr.branch_term_loop(td, *tpc, total_len).is_err() {
            return None;
        }
        tr.e.op(0x0B); // end loop
    } else if let Some((tpc, td)) = terminator {
        if tr.branch_term(td, *tpc).is_err() {
            return None;
        }
        tr.e.i64c(total_len as i64);
        tr.e.set(L_EXEC);
    } else {
        let end_pc = insns
            .last()
            .map(|(pc, _)| pc + 4)
            .unwrap_or(start_pc + 4);
        tr.e.i64c(end_pc as i64);
        tr.e.set(L_NEXTPC);
        tr.e.i64c(total_len as i64);
        tr.e.set(L_EXEC);
    }
    tr.e.op(0x0B); // end block
    // 戻り値： x0..x30, sp, nzcv, next_pc, executed, exit
    for i in 0..31u32 {
        tr.e.get(i);
    }
    tr.e.get(L_SP);
    tr.e.get(L_NZCV);
    tr.e.get(L_NEXTPC);
    tr.e.get(L_EXEC);
    tr.e.get(L_EXIT);
    Some(module_bytes(&tr.e.b, 17, 2))
}

// ================= wasm パーサ（生成バイト列の検証と Native 実行用） =================

/// 生成コードが使う命令だけに絞った内部表現。パース時に構造制御の
/// 対応付け（else / end の位置）を解決しておく。
#[derive(Debug, Clone, Copy)]
pub enum WasmOp {
    Block { end: u32 },
    Loop { end: u32 },
    If { else_: Option<u32>, end: u32 },
    Else,
    End,
    Br(u32),
    BrIf(u32),
    Return,
    Call(u32),
    Drop,
    Select,
    LocalGet(u32),
    LocalSet(u32),
    LocalTee(u32),
    I64Const(i64),
    I32Const(i32),
    I64Eqz,
    I64Eq,
    I64LtU,
    I64GtU,
    I64Clz,
    I64Add,
    I64Sub,
    I64Mul,
    I64DivS,
    I64DivU,
    I64And,
    I64Or,
    I64Xor,
    I64Shl,
    I64ShrS,
    I64ShrU,
    I64Rotr,
    I32WrapI64,
    I64ExtendI32U,
    I32And,
    I32Eq,
}

struct Reader<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn u8(&mut self) -> Option<u8> {
        let v = *self.b.get(self.pos)?;
        self.pos += 1;
        Some(v)
    }
    fn uleb(&mut self) -> Option<u64> {
        let mut result: u64 = 0;
        let mut shift = 0;
        loop {
            let byte = self.u8()?;
            result |= ((byte & 0x7F) as u64) << shift;
            if byte & 0x80 == 0 {
                return Some(result);
            }
            shift += 7;
            if shift >= 64 {
                return None;
            }
        }
    }
    fn sleb(&mut self) -> Option<i64> {
        let mut result: i64 = 0;
        let mut shift = 0;
        loop {
            let byte = self.u8()?;
            result |= ((byte & 0x7F) as i64) << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                // 符号拡張は残りビットがある場合だけ（shift >= 64 では
                // シフト量が溢れて別ビットを汚染するため行わない。
                // 10バイト符号化の i64 定数で実際に踏んだバグ）
                if byte & 0x40 != 0 && shift < 64 {
                    result |= -1i64 << shift;
                }
                return Some(result);
            }
            if shift >= 70 {
                return None;
            }
        }
    }
    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let v = self.b.get(self.pos..self.pos + n)?;
        self.pos += n;
        Some(v)
    }
}

/// 生成モジュールをパースし、定義関数（index = F_RUN）の命令列と
/// ローカル総数を返す。生成器の想定外の構造は None（形成失敗として扱う）。
fn parse_module(bytes: &[u8]) -> Option<(Vec<WasmOp>, u32)> {
    let mut r = Reader { b: bytes, pos: 0 };
    if r.bytes(8)? != [0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00] {
        return None;
    }
    let mut n_imports = 0usize;
    let mut func_types: Vec<usize> = Vec::new();
    let mut types: Vec<(u32, u32)> = Vec::new(); // (params, results)
    let mut code: Option<&[u8]> = None;
    while r.pos < bytes.len() {
        let id = r.u8()?;
        let size = r.uleb()? as usize;
        let body = r.bytes(size)?;
        let mut sr = Reader { b: body, pos: 0 };
        match id {
            1 => {
                let n = sr.uleb()?;
                for _ in 0..n {
                    if sr.u8()? != 0x60 {
                        return None;
                    }
                    let np = sr.uleb()?;
                    for _ in 0..np {
                        sr.u8()?;
                    }
                    let nr = sr.uleb()?;
                    for _ in 0..nr {
                        sr.u8()?;
                    }
                    types.push((np as u32, nr as u32));
                }
            }
            2 => {
                let n = sr.uleb()?;
                n_imports = n as usize;
                for _ in 0..n {
                    let ml = sr.uleb()? as usize;
                    sr.bytes(ml)?;
                    let nl = sr.uleb()? as usize;
                    sr.bytes(nl)?;
                    let kind = sr.u8()?;
                    if kind != 0 {
                        return None;
                    }
                    sr.uleb()?;
                }
            }
            3 => {
                let n = sr.uleb()?;
                for _ in 0..n {
                    func_types.push(sr.uleb()? as usize);
                }
            }
            10 => {
                code = Some(body);
            }
            _ => {}
        }
    }
    let code = code?;
    if func_types.len() != 1 || n_imports != 5 {
        return None;
    }
    let mut sr = Reader { b: code, pos: 0 };
    let n_bodies = sr.uleb()?;
    if n_bodies != 1 {
        return None;
    }
    let body_size = sr.uleb()? as usize;
    let fbody = sr.bytes(body_size)?;
    let mut fr = Reader { b: fbody, pos: 0 };
    let n_local_groups = fr.uleb()?;
    let mut n_locals = types[func_types[0]].0;
    for _ in 0..n_local_groups {
        let count = fr.uleb()?;
        fr.u8()?;
        n_locals += count as u32;
    }
    let (ops, _) = parse_ops(&mut fr, 0)?;
    Some((ops, n_locals))
}

/// 命令列のパース。構造制御の else/end 対応を解決する。
fn parse_ops(r: &mut Reader, depth: u32) -> Option<(Vec<WasmOp>, bool)> {
    let mut ops: Vec<WasmOp> = Vec::new();
    // 構造スタック： (ops 内の開始インデックス, 種別)
    let mut stack: Vec<(usize, u8)> = Vec::new();
    loop {
        let op = r.u8()?;
        match op {
            0x02 | 0x03 | 0x04 => {
                let _blocktype = r.u8()?;
                let idx = ops.len();
                ops.push(match op {
                    0x02 => WasmOp::Block { end: 0 },
                    0x03 => WasmOp::Loop { end: 0 },
                    _ => WasmOp::If { else_: None, end: 0 },
                });
                stack.push((idx, op));
            }
            0x05 => {
                let &(idx, kind) = stack.last()?;
                if kind != 0x04 {
                    return None;
                }
                let else_idx = ops.len();
                ops.push(WasmOp::Else);
                if let WasmOp::If { else_, .. } = &mut ops[idx] {
                    *else_ = Some(else_idx as u32);
                }
            }
            0x0B => {
                match stack.pop() {
                    Some((idx, _)) => {
                        let end_idx = ops.len();
                        ops.push(WasmOp::End);
                        match &mut ops[idx] {
                            WasmOp::Block { end } | WasmOp::Loop { end } => *end = end_idx as u32,
                            WasmOp::If { end, .. } => *end = end_idx as u32,
                            _ => return None,
                        }
                    }
                    None => {
                        // 関数の終端
                        if depth != 0 {
                            return None;
                        }
                        ops.push(WasmOp::End);
                        return Some((ops, true));
                    }
                }
            }
            0x0C => ops.push(WasmOp::Br(r.uleb()? as u32)),
            0x0D => ops.push(WasmOp::BrIf(r.uleb()? as u32)),
            0x0F => ops.push(WasmOp::Return),
            0x10 => ops.push(WasmOp::Call(r.uleb()? as u32)),
            0x1A => ops.push(WasmOp::Drop),
            0x1B => ops.push(WasmOp::Select),
            0x20 => ops.push(WasmOp::LocalGet(r.uleb()? as u32)),
            0x21 => ops.push(WasmOp::LocalSet(r.uleb()? as u32)),
            0x22 => ops.push(WasmOp::LocalTee(r.uleb()? as u32)),
            0x41 => ops.push(WasmOp::I32Const(r.sleb()? as i32)),
            0x42 => ops.push(WasmOp::I64Const(r.sleb()?)),
            0x46 => ops.push(WasmOp::I32Eq),
            0x50 => ops.push(WasmOp::I64Eqz),
            0x51 => ops.push(WasmOp::I64Eq),
            0x54 => ops.push(WasmOp::I64LtU),
            0x56 => ops.push(WasmOp::I64GtU),
            0x67 => ops.push(WasmOp::I64Clz),
            0x71 => ops.push(WasmOp::I32And),
            0x7C => ops.push(WasmOp::I64Add),
            0x7D => ops.push(WasmOp::I64Sub),
            0x7E => ops.push(WasmOp::I64Mul),
            0x7F => ops.push(WasmOp::I64DivS),
            0x80 => ops.push(WasmOp::I64DivU),
            0x83 => ops.push(WasmOp::I64And),
            0x84 => ops.push(WasmOp::I64Or),
            0x85 => ops.push(WasmOp::I64Xor),
            0x86 => ops.push(WasmOp::I64Shl),
            0x87 => ops.push(WasmOp::I64ShrS),
            0x88 => ops.push(WasmOp::I64ShrU),
            0x8A => ops.push(WasmOp::I64Rotr),
            0xA7 => ops.push(WasmOp::I32WrapI64),
            0xAD => ops.push(WasmOp::I64ExtendI32U),
            _ => return None,
        }
    }
}

// ================= Native 実行器 =================

struct Label {
    kind: u8, // 0x02 block, 0x03 loop, 0x04 if
    start: usize, // 構造命令のインデックス（ループ継続先は start + 1）
    end: usize,
    height: usize,
}

impl Arm64Core {
    /// 生成バイト列からパースした命令列を自前で実行する（Native バックエンド）。
    /// 意味論は生成コードそのものであり、ホストコンパイル版と同じ結果になる。
    fn exec_ops(&mut self, bus: &mut AddressSpace, block: &JitBlock, io: &mut JitIo) -> Result<()> {
        // スクラッチバッファは JitState に保持して再利用する（ブロック
        // 実行ごとの Vec 確保が runs 回数分だけ効いていた）。
        let mut scratch = self
            .jit
            .as_mut()
            .and_then(|j| j.scratch.take())
            .unwrap_or_default();
        let r = self.exec_ops_inner(bus, block, io, &mut scratch);
        if let Some(j) = &mut self.jit {
            j.scratch = Some(scratch);
        }
        r
    }

    fn exec_ops_inner(
        &mut self,
        bus: &mut AddressSpace,
        block: &JitBlock,
        io: &mut JitIo,
        scratch: &mut ExecScratch,
    ) -> Result<()> {
        let ops = &block.ops;
        let locals = &mut scratch.locals;
        locals.clear();
        locals.resize(block.n_locals as usize, 0);
        locals[..31].copy_from_slice(&io.regs);
        locals[L_SP as usize] = io.sp;
        locals[L_NZCV as usize] = io.nzcv as u64;
        locals[L_BUDGET as usize] = io.budget;
        let stack = &mut scratch.stack;
        stack.clear();
        let labels = &mut scratch.labels;
        labels.clear();
        let mut pc: usize = 0;
        let internal = |what: &str| GomaError::Fault(format!("JIT内部エラー: {what}"));
        macro_rules! pop {
            () => {
                stack.pop().ok_or_else(|| internal("スタックアンダーフロー"))?
            };
        }
        while pc < ops.len() {
            match ops[pc] {
                WasmOp::Block { end } => {
                    labels.push(Label { kind: 0x02, start: pc, end: end as usize, height: stack.len() });
                    pc += 1;
                }
                WasmOp::Loop { end } => {
                    labels.push(Label { kind: 0x03, start: pc, end: end as usize, height: stack.len() });
                    pc += 1;
                }
                WasmOp::If { else_, end } => {
                    let cond = pop!();
                    if cond != 0 {
                        labels.push(Label { kind: 0x04, start: pc, end: end as usize, height: stack.len() });
                        pc += 1;
                    } else if let Some(e) = else_ {
                        labels.push(Label { kind: 0x04, start: pc, end: end as usize, height: stack.len() });
                        pc = e as usize + 1;
                    } else {
                        pc = end as usize + 1;
                    }
                }
                WasmOp::Else => {
                    // then 節の終わり： 対応する if を抜ける
                    let lab = labels.pop().ok_or_else(|| internal("else に対応する if が無い"))?;
                    pc = lab.end + 1;
                }
                WasmOp::End => {
                    if labels.is_empty() {
                        // 関数本体の終端
                        break;
                    }
                    labels.pop();
                    pc += 1;
                }
                WasmOp::Br(depth) => {
                    let li = labels.len().checked_sub(1 + depth as usize).ok_or_else(|| internal("br 深さ不正"))?;
                    let lab = &labels[li];
                    let (kind, start, end, height) = (lab.kind, lab.start, lab.end, lab.height);
                    stack.truncate(height);
                    if kind == 0x03 {
                        // ループ継続： 対象ラベルを残し、本体先頭へ
                        labels.truncate(li + 1);
                        pc = start + 1;
                    } else {
                        labels.truncate(li);
                        pc = end + 1;
                    }
                }
                WasmOp::BrIf(depth) => {
                    let cond = pop!();
                    if cond != 0 {
                        let li = labels.len().checked_sub(1 + depth as usize).ok_or_else(|| internal("br_if 深さ不正"))?;
                        let lab = &labels[li];
                        let (kind, start, end, height) = (lab.kind, lab.start, lab.end, lab.height);
                        stack.truncate(height);
                        if kind == 0x03 {
                            labels.truncate(li + 1);
                            pc = start + 1;
                        } else {
                            labels.truncate(li);
                            pc = end + 1;
                        }
                    } else {
                        pc += 1;
                    }
                }
                WasmOp::Return => break,
                WasmOp::Call(f) => {
                    match f {
                        F_MREAD => {
                            let iss = pop!();
                            let unpriv = pop!();
                            let size = pop!();
                            let va = pop!();
                            let (v, status) = self.jit_mem_read(bus, va, size as u32, unpriv != 0, iss);
                            stack.push(v);
                            stack.push(status as u64);
                        }
                        F_MWRITE => {
                            let iss = pop!();
                            let unpriv = pop!();
                            let value = pop!();
                            let size = pop!();
                            let va = pop!();
                            let status = self.jit_mem_write(bus, va, size as u32, value, unpriv != 0, iss);
                            stack.push(status as u64);
                        }
                        F_SPCHECK => {
                            let sp = pop!();
                            let status = self.jit_sp_check(sp);
                            stack.push(status as u64);
                        }
                        F_SYSREAD => {
                            let cur_nzcv = pop!();
                            let cur_sp = pop!();
                            let packed = pop!();
                            let (v, status) = self.jit_sys_read(packed, cur_sp, cur_nzcv);
                            stack.push(v);
                            stack.push(status as u64);
                        }
                        F_SYSWRITE => {
                            let packed = pop!();
                            let status = self.jit_sys_write_imm(packed);
                            stack.push(status as u64);
                        }
                        _ => return Err(internal("未知の呼び出し先")),
                    }
                    pc += 1;
                }
                WasmOp::Drop => {
                    pop!();
                    pc += 1;
                }
                WasmOp::Select => {
                    let c = pop!();
                    let v2 = pop!();
                    let v1 = pop!();
                    stack.push(if c != 0 { v1 } else { v2 });
                    pc += 1;
                }
                WasmOp::LocalGet(i) => {
                    stack.push(locals[i as usize]);
                    pc += 1;
                }
                WasmOp::LocalSet(i) => {
                    let v = pop!();
                    locals[i as usize] = v;
                    pc += 1;
                }
                WasmOp::LocalTee(i) => {
                    let v = *stack.last().ok_or_else(|| internal("tee で空スタック"))?;
                    locals[i as usize] = v;
                    pc += 1;
                }
                WasmOp::I64Const(v) => {
                    stack.push(v as u64);
                    pc += 1;
                }
                WasmOp::I32Const(v) => {
                    stack.push(v as u32 as u64);
                    pc += 1;
                }
                WasmOp::I64Eqz => {
                    let a = pop!();
                    stack.push((a == 0) as u64);
                    pc += 1;
                }
                WasmOp::I64Eq => {
                    let b = pop!();
                    let a = pop!();
                    stack.push((a == b) as u64);
                    pc += 1;
                }
                WasmOp::I64LtU => {
                    let b = pop!();
                    let a = pop!();
                    stack.push((a < b) as u64);
                    pc += 1;
                }
                WasmOp::I64GtU => {
                    let b = pop!();
                    let a = pop!();
                    stack.push((a > b) as u64);
                    pc += 1;
                }
                WasmOp::I64Clz => {
                    let a = pop!();
                    stack.push(a.leading_zeros() as u64);
                    pc += 1;
                }
                WasmOp::I64Add => {
                    let b = pop!();
                    let a = pop!();
                    stack.push(a.wrapping_add(b));
                    pc += 1;
                }
                WasmOp::I64Sub => {
                    let b = pop!();
                    let a = pop!();
                    stack.push(a.wrapping_sub(b));
                    pc += 1;
                }
                WasmOp::I64Mul => {
                    let b = pop!();
                    let a = pop!();
                    stack.push(a.wrapping_mul(b));
                    pc += 1;
                }
                WasmOp::I64DivS => {
                    let b = pop!() as i64;
                    let a = pop!() as i64;
                    if b == 0 {
                        return Err(internal("div_s のゼロ除算（生成側で守られているはず）"));
                    }
                    stack.push(a.wrapping_div(b) as u64);
                    pc += 1;
                }
                WasmOp::I64DivU => {
                    let b = pop!();
                    let a = pop!();
                    if b == 0 {
                        return Err(internal("div_u のゼロ除算（生成側で守られているはず）"));
                    }
                    stack.push(a / b);
                    pc += 1;
                }
                WasmOp::I64And => {
                    let b = pop!();
                    let a = pop!();
                    stack.push(a & b);
                    pc += 1;
                }
                WasmOp::I64Or => {
                    let b = pop!();
                    let a = pop!();
                    stack.push(a | b);
                    pc += 1;
                }
                WasmOp::I64Xor => {
                    let b = pop!();
                    let a = pop!();
                    stack.push(a ^ b);
                    pc += 1;
                }
                WasmOp::I64Shl => {
                    let b = pop!();
                    let a = pop!();
                    stack.push(a.wrapping_shl(b as u32));
                    pc += 1;
                }
                WasmOp::I64ShrS => {
                    let b = pop!();
                    let a = pop!() as i64;
                    stack.push(a.wrapping_shr(b as u32) as u64);
                    pc += 1;
                }
                WasmOp::I64ShrU => {
                    let b = pop!();
                    let a = pop!();
                    stack.push(a.wrapping_shr(b as u32));
                    pc += 1;
                }
                WasmOp::I64Rotr => {
                    let b = pop!();
                    let a = pop!();
                    stack.push(a.rotate_right((b & 63) as u32));
                    pc += 1;
                }
                WasmOp::I32WrapI64 => {
                    let a = pop!();
                    stack.push(a & 0xFFFF_FFFF);
                    pc += 1;
                }
                WasmOp::I64ExtendI32U => {
                    let a = pop!();
                    stack.push(a & 0xFFFF_FFFF);
                    pc += 1;
                }
                WasmOp::I32And => {
                    let b = pop!();
                    let a = pop!();
                    stack.push((a & b) & 0xFFFF_FFFF);
                    pc += 1;
                }
                WasmOp::I32Eq => {
                    let b = pop!();
                    let a = pop!();
                    stack.push(((a & 0xFFFF_FFFF) == (b & 0xFFFF_FFFF)) as u64);
                    pc += 1;
                }
            }
        }
        // 戻り値： スタック上に x0..x30, sp, nzcv, next_pc, executed, exit（36個）
        if stack.len() < 36 {
            return Err(internal("戻り値不足"));
        }
        let base = stack.len() - 36;
        io.regs.copy_from_slice(&stack[base..base + 31]);
        io.sp = stack[base + 31];
        io.nzcv = stack[base + 32] as u8;
        io.next_pc = stack[base + 33];
        io.executed = stack[base + 34];
        io.exit = stack[base + 35] as u32;
        Ok(())
    }
}

// ================= コア統合 =================

/// 命令の翻訳クラス。
#[derive(PartialEq, Clone, Copy)]
enum Class {
    /// データ処理／メモリ（ブロック本体に入る）
    Body,
    /// 終端分岐
    Branch,
    /// ブロック対象外（ブロックはこの手前で終わる）
    Stop,
}

fn classify(d: &Decoded) -> Class {
    use Decoded::*;
    match d {
        Adr { .. }
        | AddSubImm { .. }
        | LogicalImm { .. }
        | MoveWide { .. }
        | Bitfield { .. }
        | Extract { .. }
        | AddSubShifted { .. }
        | AddSubExtended { .. }
        | LogicalShifted { .. }
        | Adc { .. }
        | CondSel { .. }
        | CondCmp { .. }
        | DataProc1 { .. }
        | DataProc2 { .. }
        | DataProc3 { .. }
        | LdStImmUns { .. }
        | LdStUnscaled { .. }
        | LdStRegOff { .. }
        | LdStLiteral { .. }
        | LdStPair { .. } => Class::Body,
        Hint { num } => {
            if *num == 2 || *num == 3 {
                Class::Stop // WFE/WFI
            } else {
                Class::Body
            }
        }
        System { word } => {
            if system_form(*word).is_some() {
                Class::Body
            } else {
                Class::Stop
            }
        }
        BranchImm { .. } | BranchCond { .. } | CompareBranch { .. } | TestBranch { .. }
        | BranchReg { .. } => Class::Branch,
        _ => Class::Stop,
    }
}

/// JIT対象にできる System 命令の形（第2段で追加）。実測でブロック先頭に
/// 頻出したものだけを、インタプリタ（decode.rs の exec_system）と等価な
/// 範囲で対象化する。対象外は従来どおり Stop（インタプリタ実行）。
#[derive(Clone, Copy, Debug, PartialEq)]
enum SysForm {
    /// バリア（DSB/DMB/ISB/SSBB）。単一コア・キャッシュ無しモデルでは
    /// no-op が正しい（インタプリタと同じ）。CLREX は排他モニタを
    /// 触るため含めない。
    Nop,
    /// MRS（ヘルパ経由で read_sysreg と同じ読みを行う）。
    /// key は (op0, op1, crn, crm, op2)、rt は書き込み先レジスタ。
    Mrs { key: (u32, u32, u32, u32, u32), rt: u32 },
    /// MSR (immediate) の PSTATE 書き込み（write_pstate_imm と同じ）。
    /// SPSel は SP バンク切替をブロック内で再現できないため含めない。
    PStateImm { op1: u32, field: u32, imm: u64 },
    /// CFINV（キャリー反転。nzcv ローカルで完結する）。
    Cfinv,
    /// DC ZVA（64バイトゼロ化）。インタプリタは 8 本の 8 バイトストアで
    /// 実行するので、生成コードも同じく 8 本のストアアクセスで発行する
    /// （フォルト／コードページ書き込みの意味論は access_store と同一に
    /// なる。ペアストアと同じ方式）。
    DcZva { rt: u32 },
}

fn system_form(word: u32) -> Option<SysForm> {
    let w = word;
    if (w >> 24) != 0xD5 {
        return None; // ERET/DRPS 等（0xD6..）は対象外
    }
    let l = (w >> 21) & 1 != 0;
    let op0 = (w >> 19) & 0x3;
    let op1 = (w >> 16) & 0x7;
    let crn = (w >> 12) & 0xF;
    let crm = (w >> 8) & 0xF;
    let op2 = (w >> 5) & 0x7;
    let rt = w & 0x1F;
    if l {
        // MRS。サイクル由来のカウンタは、ブロック内ではコアの cycles が
        // ブロック開始時点の値のままになるため対象外にする（読み値の
        // 陳腐化を避ける）。CNTPCT/CNTVCT だけでなく、同じ cycles から
        // 導かれる TVAL（CVAL−now）、CTL の ISTATUS ビット、PMCCNTR
        //（cycles そのもの）も時間依存のため対象外にする。
        let key = (op0, op1, crn, crm, op2);
        if key == (3, 3, 14, 0, 1) // CNTPCT_EL0
            || key == (3, 3, 14, 0, 2) // CNTVCT_EL0
            || key == (3, 3, 14, 2, 0) // CNTP_TVAL_EL0
            || key == (3, 3, 14, 2, 1) // CNTP_CTL_EL0（ISTATUS）
            || key == (3, 3, 14, 3, 0) // CNTV_TVAL_EL0
            || key == (3, 3, 14, 3, 1) // CNTV_CTL_EL0（ISTATUS）
            || key == (3, 3, 9, 13, 0)
        // PMCCNTR_EL0
        {
            return None;
        }
        return Some(SysForm::Mrs { key, rt });
    }
    if op0 == 0 {
        if crn == 0b0100 {
            // MSR (immediate) PSTATE。SPSel（op1=0, field=0b101）は除外。
            if (op1, op2) == (0, 0b101) {
                return None;
            }
            return Some(SysForm::PStateImm {
                op1,
                field: op2,
                imm: crm as u64, // imm は CRm フィールド
            });
        }
        if crn == 0b0011 {
            // バリア群。CLREX（op2=0b010）は排他モニタを消すため除外。
            if op2 == 0b010 {
                return None;
            }
            return Some(SysForm::Nop);
        }
        if w == 0xD500_001F {
            return Some(SysForm::Cfinv);
        }
        return None;
    }
    if op0 == 1 {
        // SYS。DC はキャッシュ無しモデルでは no-op（DC ZVA のみ実書き込み）。
        // IC（crn=7, crm=5）は no-op ではない： IVAU は「このVAの命令が
        // 変わった可能性」の合図で、インタプリタ側は該当ページのブロックを
        // 落とす（decode.rs の exec_sys）。JIT ブロック内で no-op 化すると、
        // ジャンプラベルのパッチ（fixmap 別名 VA 経由のストアは
        // jit_note_store の VA ページ判定もすり抜ける）の無効化が失われ、
        // パッチ前の古いブロックが実行され続ける（2026-12-09 の実ブート
        // 分岐の真因。回帰テスト jit_stage6_ic_ivau_invalidates_block）。
        // 実ブートの `ic ivau` は op1=3（0xd50b7523）である。op1=0 前提の
        // 旧判定では Nop 化され、無効化が完全に失われていた。IC は
        // op1 によらず対象外とし、インタプリタに任せる。AT（crm=8）と
        // TLBI（crn=8）も対象外。
        if crn == 7 {
            if op1 == 3 && crm == 4 {
                return Some(SysForm::DcZva { rt });
            }
            // IC： crm=5 は IVAU（op1=3）／IALLU（op1=0）、
            // crm=1 は IALLUIS（op1=0）。
            if crm == 5 || (op1 == 0 && crm == 1) {
                return None; // IC IVAU / IALLU / IALLUIS： Stop
            }
            if op1 == 3 || (op1 == 0 && crm != 8) {
                return Some(SysForm::Nop);
            }
        }
        return None;
    }
    // op0>=2 は MSR (register)： 対象外
    None
}

/// 分岐の静的ターゲット（即値分岐のみ）。
fn static_target(d: &Decoded, insn_pc: u64) -> Option<u64> {
    use Decoded::*;
    match d {
        BranchImm { offset, .. }
        | BranchCond { offset, .. }
        | CompareBranch { offset, .. }
        | TestBranch { offset, .. } => Some((insn_pc as i64).wrapping_add(*offset) as u64),
        _ => None,
    }
}

impl Arm64Core {
    /// JITを有効化する（ホスト／ハーネスの責務）。リセットで無効に戻る。
    pub fn jit_enable(&mut self, mode: JitMode) {
        self.jit = Some(JitState::new(mode));
        self.jit_leader = true;
    }

    pub fn jit_stats(&self) -> Option<JitStats> {
        self.jit.as_ref().map(|j| JitStats {
            formed: j.stats.formed,
            form_failed: j.stats.form_failed,
            runs: j.stats.runs,
            insns_executed: j.stats.insns_executed,
            declined: j.stats.declined,
            invalidations: j.stats.invalidations,
            mem_faults: j.stats.mem_faults,
            decline_never: j.stats.decline_never,
            decline_not_leader: j.stats.decline_not_leader,
            decline_cold: j.stats.decline_cold,
            decline_not_ready: j.stats.decline_not_ready,
            decline_budget: j.stats.decline_budget,
            form_fail_stop_first: j.stats.form_fail_stop_first,
            form_fail_short: j.stats.form_fail_short,
            form_fail_emit: j.stats.form_fail_emit,
            form_fail_parse: j.stats.form_fail_parse,
            inv_all: j.stats.inv_all,
            inv_store: j.stats.inv_store,
            epoch_bumps: j.stats.epoch_bumps,
            formed_reform: j.stats.formed_reform,
            formed_distinct_contents: j.stats.formed_distinct_contents,
            form_reuse_hits: j.stats.form_reuse_hits,
            tlbi_hist: j.stats.tlbi_hist,
            tlbi_precise_events: j.stats.tlbi_precise_events,
            tlbi_precise_dropped: j.stats.tlbi_precise_dropped,
            reval_marked: j.stats.reval_marked,
            reval_checked: j.stats.reval_checked,
            reval_mismatch: j.stats.reval_mismatch,
            decline_timer: j.stats.decline_timer,
            decline_irq_masked: j.stats.decline_irq_masked,
        })
    }

    /// 全ブロックを破棄する（スナップショット復元の契機。§5.5 の通り
    /// 派生状態は捨てて再生成する）。
    pub fn jit_invalidate_all(&mut self) {
        if let Some(j) = &mut self.jit {
            if !j.blocks.is_empty() || !j.never.is_empty() {
                j.stats.invalidations += 1;
                j.stats.inv_all += 1;
            }
            j.blocks.clear();
            j.seen.clear();
            j.never.clear();
            j.code_pages.clear();
            j.pending.clear();
            j.chain_base = None;
            j.asid_of.clear();
            j.revalidate.clear();
        }
    }

    /// 変換エポックを進める（TLBI／TCR／SCTLR／MAIR 書き込みの契機）。
    /// 旧エポックのブロックはキー不一致で到達不能になるだけで、消去は
    /// しない。ブロック数が上限を超えた場合のみ全消去する（派生状態
    /// なので意味論には影響しない）。
    pub fn jit_bump_epoch(&mut self) {
        if let Some(j) = &mut self.jit {
            j.epoch += 1;
            j.stats.inv_all += 1;
            j.stats.epoch_bumps += 1;
            // 旧エポックの要再検証キーも到達不能になるため刈る
            // （キーの第3要素がエポック。現エポックのものだけ残す）。
            // 第5段： 刈らないと ASIDE1 のたびに古いキーが溜まる。
            let epoch = j.epoch;
            j.revalidate.retain(|k| k.2 == epoch);
            if j.blocks.len() > BLOCK_CAP {
                j.blocks.clear();
                j.code_pages.clear();
                j.pending.clear();
                j.asid_of.clear();
                j.revalidate.clear();
            }
        }
    }

    /// TLBI の観測記録（(CRm, op2) 別ヒストグラム。第3段の精密無効化の
    /// 分類判断に使う実測であり、ここでは数えるだけ）。
    pub fn jit_note_tlbi(&mut self, crm: u32, op2: u32) {
        if let Some(j) = &mut self.jit {
            let idx = (crm as usize) * 8 + (op2 as usize);
            if idx < j.stats.tlbi_hist.len() {
                j.stats.tlbi_hist[idx] += 1;
            }
        }
    }

    /// TLBI への JIT 側の応答（第3段： 精密無効化。第4段： ASIDE1 も精密化）。
    ///
    /// 従来は全変種でエポックを進めていたため、VA単位の TLBI 1回で
    /// 生存中の全ブロックが到達不能になり、作業セット全体の再形成が
    /// 走っていた。実測（200M命令）では TLBI 631件中 625件が
    /// VAALE1IS（VA単位）で、ASIDE1 は 0件だった。そこで第3段では：
    /// - VA単位（VAE1/VALE1/VAAE1/VAALE1）： 該当ページのブロックだけ落とす
    /// - 全体（VMALLE1/ALLE1/VMALLS12E1）と分類不能： 従来どおり
    ///   エポック前進
    /// - ASIDE1： 当時は実測0件のため、形成時ASIDの台帳を持たず
    ///   安全側に倒してエポック前進としていた
    ///
    /// 第4段で ASIDE1 を精密化した根拠： 全起動の実測（500M命令）で
    /// ASIDE1IS が 279件あり、epoch_bumps 292 の主因になっていた。
    /// 形成時に記録した ASID（台帳 asid_of）がオペランドの ASID と
    /// 一致するブロックだけを落とし、それ以外は残す。開始ページの変換
    /// が global のブロックは台帳に載らないため、ASIDE1 では落ちない
    /// （ARM ARM： ASIDE1 はその ASID の非 global エントリだけを
    /// 無効化する。Linux のカーネル写像は global である）。
    ///
    /// 第4段の初版は ASID をブロックキーの第5要素に持たせたが、A/B
    /// 実測で Host モードのカバレッジが 86.6%→72.8% に悪化した
    /// （declined 105.9M→204.7M、not_leader 支配的）。共有コードまで
    /// ASID ごとに分割され、チェーン照会が ASID 切替のたびに外れた
    /// ためである。改訂版ではキーを第3段の4要素に戻し、ASID は台帳に
    /// 置くことで、ディスパッチ／チェーンの挙動を第3段と同一に保つ。
    ///
    /// 第5段で ASIDE1 の落とし方を「落下」から「要再検証の印付け」
    /// に変えた（jit_mark_asid_revalidate）。切り分け実測（第4段）
    /// で、ASIDE1 を無視するとカバレッジが 80.5%→86.7% に完全復帰
    /// した一方、無視は陳腐化の理論上の穴（同じ BADDR＋同じ ASID の
    /// まま別バイナリが載ると古いブロックが再利用されうる）があるため
    /// 本番化できない。そこで落とす代わりに印だけ付け、次回ディスパッ
    /// チ時に現在のコードバイトと照合する（JitBlock::code_hash）。
    /// 一致すればそのまま実行（チェーン維持・カバレッジ維持）、
    /// 不一致なら落として再形成する。execve 後の別バイナリは照合で
    /// 弾かれるため安全で、同一内容の再実行では落下コストが消える。
    /// 照合は「現在のメモリから読んだバイト列」との比較であり、
    /// キャッシュ側の記憶ではない（第3段の内容キャッシュと同じ
    /// 健全性根拠）。VA 単位 TLBI・コードページへのストア・全体 TLBI
    /// （エポック）は従来どおり落下／到達不能化する。
    ///
    /// インタプリタ TLB の flush_tlb は従来どおり全変種で実行される
    /// （decode.rs 側）。ここで変えるのは JIT の派生状態の落とし方だけ。
    pub fn jit_tlbi(&mut self, crm: u32, op2: u32, operand: u64) {
        if self.jit.is_none() {
            return;
        }
        match classify_tlbi(crm, op2) {
            TlbiScope::VaPage => {
                let page = tlbi_va_page(operand);
                self.jit_drop_page(page);
            }
            TlbiScope::Asid => {
                let asid = tlbi_asid(operand);
                self.jit_mark_asid_revalidate(asid);
            }
            TlbiScope::All | TlbiScope::Unknown => self.jit_bump_epoch(),
        }
    }

    /// 指定 ASID で形成されたブロックに「要再検証」の印を付ける
    /// （TLBI ASIDE1 系。第5段）。
    /// 第4段までは該当ブロックを落としていたが、execve は同じ mm
    /// （同じ BADDR＋同じ ASID）のまま全写像を張り替えるため、落下→
    /// チェーン切断→not_leader 増→再形成ラグでカバレッジが約6ポイ
    /// ント失われていた（第4段の切り分けで確定）。再形成の内容は
    /// 99.9% 以上が同一で、落下はほぼ純粋な無駄だった。
    /// 判定は形成時台帳 asid_of で行う（ブロックキーには ASID を含め
    /// ない）。台帳に無いブロック（開始ページが global、または MMU無効
    /// 時に形成）は印を付けない。印を付けられたブロックは、次回ディ
    /// スパッチ時に jit_revalidate_block で現在のコードバイトと照合
    /// してから実行する（jit_dispatch_one）。Host 側の連結照会
    /// （jit_chain_lookup）は印付きブロックを返さないため、未検証の
    /// まま連結経由で実行されることもない。
    /// 落下と違い blocks／asid_of／code_pages は触らないため、印付け
    /// 自体は tlbi_precise_dropped には数えない。
    pub fn jit_mark_asid_revalidate(&mut self, asid: u16) {
        let Some(j) = &mut self.jit else { return };
        let mut marked = 0u64;
        for (k, _) in j.blocks.iter() {
            if j.asid_of.get(k) == Some(&asid) {
                if j.revalidate.insert(*k) {
                    marked += 1;
                }
            }
        }
        if marked > 0 {
            j.stats.reval_marked += marked;
        }
        j.stats.tlbi_precise_events += 1;
    }

    /// pending（Host コンパイル待ち）から、blocks にもう存在しない
    /// id を取り除く。落下経路（jit_drop_page／jit_note_store／
    /// 再検証不一致）はブロックを落とす際に必ずこれを呼ぶこと。
    /// 呼ばないと、未コンパイルのまま落とされたブロックの id が
    /// pending 先頭に残り、`jit_pending` が None を返し続けて
    /// キュー全体が永久に詰まる（2026-12-10 measure-jit で発見：
    /// IC IVAU の落下が引き金でカバレッジ 86.7%→47.7%）。
    /// 同じ id のブロックが別キーで残っている場合は保持する
    /// （内容キャッシュ再利用で同じ Rc が複数キーに載るため）。
    fn jit_prune_pending(j: &mut JitState) {
        if j.pending.is_empty() {
            return;
        }
        let live: HashSet<u32> = j.blocks.values().map(|b| b.id).collect();
        j.pending.retain(|id| live.contains(id));
    }

    /// 指定VAページ（ページ番号 = VA >> 12）に開始するブロックを全て
    /// 落とす。ブロックは1ページ内に収まるため、開始ページがそのまま
    /// 対象範囲になる。キー（TTBR・エポック・EL）を問わず落とす：
    /// そのページの変換が変わった以上、どの文脈で形成したコピーも
    /// 陳腐化しうる。TLBI VA系と IC IVAU（命令キャッシュ保守は
    /// 「このVAの命令バイトが変わった可能性」のアーキテクチャ上の
    /// 合図であり、別名VA経由の自己書き換えもこれで拾える）の共用。
    pub fn jit_drop_page(&mut self, page: u64) {
        let Some(j) = &mut self.jit else { return };
        let before = j.blocks.len();
        let mut dropped_keys: Vec<BlockKey> = Vec::new();
        j.blocks.retain(|k, _| {
            let drop = (k.0 >> 12) == page;
            if drop {
                dropped_keys.push(*k);
            }
            !drop
        });
        let dropped = before - j.blocks.len();
        if dropped > 0 {
            for k in &dropped_keys {
                j.asid_of.remove(k);
                // 第5段： 落としたキーの要再検証の印も消す。
                j.revalidate.remove(k);
            }
            if !j.blocks.keys().any(|k| (k.0 >> 12) == page) {
                j.code_pages.remove(&page);
            }
            j.stats.invalidations += 1;
            j.stats.tlbi_precise_dropped += dropped as u64;
            Self::jit_prune_pending(j);
        }
        j.stats.tlbi_precise_events += 1;
    }

    /// 現在のレジームでのブロックキー。
    fn jit_block_key(&self, pc: u64) -> BlockKey {
        let epoch = self.jit.as_ref().map(|j| j.epoch).unwrap_or(0);
        (pc, self.ttbr_for(pc), epoch, self.current_el as u64)
    }

    /// ストア先がコードページなら該当ページのブロックを破棄する
    /// （mmu から呼ばれる）。第2段では該当ページの形成不可記憶だけを
    /// 消し、他ページの記憶とホットネス（seen）は保持する。
    pub fn jit_note_store(&mut self, va: u64) {
        let page = va >> 12;
        let hit = match &self.jit {
            Some(j) => j.code_pages.contains(&page),
            None => false,
        };
        if !hit {
            return;
        }
        let j = self.jit.as_mut().unwrap();
        let mut dropped_keys: Vec<BlockKey> = Vec::new();
        j.blocks.retain(|k, _| {
            let drop = (k.0 >> 12) == page;
            if drop {
                dropped_keys.push(*k);
            }
            !drop
        });
        for k in &dropped_keys {
            j.asid_of.remove(k);
            // 第5段： 落としたキーの要再検証の印も消す。
            j.revalidate.remove(k);
        }
        if !j.blocks.keys().any(|k| (k.0 >> 12) == page) {
            j.code_pages.remove(&page);
        }
        j.never.retain(|pc| (pc >> 12) != page);
        j.stats.invalidations += 1;
        j.stats.inv_store += 1;
        Self::jit_prune_pending(j);
    }

    // ---- ヘルパ（生成コードのインポート先。インタプリタの意味論と一致） ----

    /// 生成コードからのメモリ読み。戻り値 (値, 状態 0=成功/1=フォルト/2=エンジンエラー)。
    pub fn jit_mem_read(
        &mut self,
        bus: &mut AddressSpace,
        va: u64,
        size: u32,
        unpriv: bool,
        iss: u64,
    ) -> (u64, u32) {
        match self.try_read_mem(bus, va, size as u8, unpriv) {
            Ok(v) => (v, 0),
            Err(JitMemErr::Fault(f)) => {
                self.jit_fault = Some(JitFault {
                    va,
                    fsc: f.fsc,
                    level: f.level,
                    is_write: false,
                    iss,
                });
                (0, 1)
            }
            Err(JitMemErr::Engine(e)) => {
                self.jit_engine_error = Some(e);
                (0, 2)
            }
        }
    }

    /// 生成コードからのメモリ書き込み。戻り値は状態（同上）。
    pub fn jit_mem_write(
        &mut self,
        bus: &mut AddressSpace,
        va: u64,
        size: u32,
        value: u64,
        unpriv: bool,
        iss: u64,
    ) -> u32 {
        // コードページへの書き込みなら、書き込み完了後にステータス3を返し、
        // 生成コードに「この命令の直後でブロックを抜ける」よう伝える。
        let last = va.saturating_add(size.max(1) as u64 - 1);
        let code_hit = self.jit.as_ref().is_some_and(|j| {
            j.code_pages.contains(&(va >> 12)) || j.code_pages.contains(&(last >> 12))
        });
        match self.try_write_mem(bus, va, size as u8, value, unpriv) {
            Ok(()) => {
                if code_hit {
                    3
                } else {
                    0
                }
            }
            Err(JitMemErr::Fault(f)) => {
                self.jit_fault = Some(JitFault {
                    va,
                    fsc: f.fsc,
                    level: f.level,
                    is_write: true,
                    iss,
                });
                1
            }
            Err(JitMemErr::Engine(e)) => {
                self.jit_engine_error = Some(e);
                2
            }
        }
    }

    /// JIT生成コードからのシステムレジスタ読み（MRS）。decode.rs の
    /// exec_system の MRS 経路と等価になるよう、特殊な読みを先に処理し、
    /// 残りは read_sysreg に委ねる。戻り値： (値, ステータス)。
    /// ステータス 0 = 成功、2 = エンジンエラー（jit_engine_error に記録）。
    /// NZCV と現在の SP バンクはブロック内の最新値（引数で渡される
    /// io 由来の値）を返す。サイクル由来カウンタは形成側で対象外。
    pub fn jit_sys_read(&mut self, packed: u64, cur_sp: u64, cur_nzcv: u64) -> (u64, u32) {
        let key = (
            (packed & 0x3) as u32,
            ((packed >> 2) & 0x7) as u32,
            ((packed >> 5) & 0xF) as u32,
            ((packed >> 9) & 0xF) as u32,
            ((packed >> 13) & 0x7) as u32,
        );
        // 現在の SP バンクが EL0 側か（current_sp と同じ選択規則）
        let bank_el0 = self.current_el == 0 || !self.spsel;
        let v = match key {
            (3, 3, 4, 2, 0) => Ok(cur_nzcv << 28), // NZCV
            (3, 0, 4, 1, 0) => Ok(if bank_el0 { cur_sp } else { self.sys.sp_el0 }),
            (3, 4, 4, 1, 0) => Ok(if bank_el0 { self.sys.sp_el1 } else { cur_sp }),
            (3, 3, 4, 4, 0) => Ok(self.fpcr as u64),
            (3, 3, 4, 4, 1) => Ok(self.fpsr as u64),
            _ => self.read_sysreg(key),
        };
        match v {
            Ok(v) => (v, 0),
            Err(e) => {
                self.jit_engine_error = Some(e);
                (0, 2)
            }
        }
    }

    /// JIT生成コードからの PSTATE 即値書き込み（MSR immediate）。
    /// write_pstate_imm そのもので、エラーはそのまま伝える。
    /// 戻り値： 0 = 成功、2 = エンジンエラー。
    pub fn jit_sys_write_imm(&mut self, packed: u64) -> u32 {
        let op1 = (packed & 0x7) as u32;
        let field = ((packed >> 3) & 0x7) as u32;
        let imm = (packed >> 6) & 0xF;
        match self.write_pstate_imm(op1, field, imm) {
            Ok(()) => 0,
            Err(e) => {
                self.jit_engine_error = Some(e);
                2
            }
        }
    }

    /// SPアライメント検査（check_sp_align の例外を取らない版）。
    /// 引数はブロック内の現在 SP。1 = フォルトを取るべき。
    pub fn jit_sp_check(&self, sp: u64) -> u32 {
        let sa = if self.current_el == 0 {
            self.sys.sctlr_el1 & (1 << 4) != 0
        } else {
            self.sys.sctlr_el1 & (1 << 3) != 0
        };
        (sa && sp & 0xF != 0) as u32
    }

    // ---- 形成 ----

    /// 例外を取らない静かなフェッチ（形成用。先頭以外はこれで読む）。
    fn fetch_quiet(&mut self, bus: &mut AddressSpace, va: u64) -> Option<u32> {
        let pa = self.translate(bus, va, super::mmu::Perm::Exec, false).ok()?;
        bus.read(pa, 4).ok().map(|v| v as u32)
    }

    /// ブロック形成。戻り値： 形成したブロック／形成不可。
    fn jit_form(
        &mut self,
        bus: &mut AddressSpace,
        start_pc: u64,
    ) -> std::result::Result<Option<Rc<JitBlock>>, FormErr> {
        // 先頭命令は本物の fetch で読む（フォルト時はインタプリタの step と
        // 同じく例外を取って Executed 扱いにする）。
        self.cur_pc = start_pc;
        let first_word = match self.fetch(bus, start_pc) {
            Ok(w) => w,
            Err(super::mmu::MemErr::ExceptionTaken) => return Err(FormErr::FetchFault),
            Err(super::mmu::MemErr::Engine(e)) => return Err(FormErr::Engine(e)),
        };
        // 後続ワードのフェッチはページ内なので、開始PCの変換を1回だけ
        // 行い、得た物理ページから直接読む（従来はワードごとに変換して
        // いた）。変換できない場合は従来の静かなフェッチに落とす。
        let page_pa: Option<u64> = self
            .translate(bus, start_pc, super::mmu::Perm::Exec, false)
            .ok()
            .map(|pa| pa & !0xFFF);
        let mut insns: Vec<(u64, Decoded)> = Vec::new();
        let mut terminator: Option<(u64, Decoded)> = None;
        let mut self_loop = false;
        let mut pc = start_pc;
        let mut word = first_word;
        // 第5段： 形成時の命令ワード列（生コードバイトの指紋用）。
        // Body／Branch として取り込んだワードだけを集める（Stop で
        // 止まったワードやデコード不能のワードはブロック外のため含めない）。
        let mut code_words: Vec<u32> = Vec::new();
        // 形成失敗の内訳サンプリング用（GOMA_JIT_FORMFAIL 有効時のみ使う）
        let mut stopper: Option<Decoded> = None;
        loop {
            let d = match decode(word) {
                Ok(d) => d,
                Err(_) => break, // デコード不能はインタプリタに任せる
            };
            match classify(&d) {
                Class::Stop => {
                    stopper = Some(d);
                    break;
                }
                Class::Branch => {
                    code_words.push(word);
                    if let Some(tgt) = static_target(&d, pc) {
                        if tgt == start_pc && !insns.is_empty() {
                            self_loop = true;
                        }
                        if tgt == start_pc && insns.is_empty() {
                            // 1命令だけの自己ループ（b . 等）も対象にする
                            self_loop = true;
                        }
                    }
                    terminator = Some((pc, d));
                    break;
                }
                Class::Body => {
                    code_words.push(word);
                    insns.push((pc, d));
                    if insns.len() >= MAX_BLOCK_INSNS {
                        break;
                    }
                    let next = pc + 4;
                    if (next >> 12) != (start_pc >> 12) {
                        break; // ページを跨がない
                    }
                    let fetched = match page_pa {
                        Some(base) => bus
                            .read(base + (next & 0xFFF), 4)
                            .ok()
                            .map(|v| v as u32),
                        None => self.fetch_quiet(bus, next),
                    };
                    match fetched {
                        Some(w) => {
                            word = w;
                            pc = next;
                        }
                        None => break,
                    }
                }
            }
        }
        let total = insns.len() + if terminator.is_some() { 1 } else { 0 };
        if total == 0 {
            self.jit.as_mut().unwrap().stats.form_fail_stop_first += 1;
            if std::env::var_os("GOMA_JIT_FORMFAIL").is_some() {
                eprintln!("FORMFAIL stop_first @{start_pc:#x} stopper={stopper:?}");
            }
            return Ok(None);
        }
        if total == 1 && !self_loop {
            self.jit.as_mut().unwrap().stats.form_fail_short += 1;
            if std::env::var_os("GOMA_JIT_FORMFAIL").is_some() {
                eprintln!(
                    "FORMFAIL short @{start_pc:#x} body={:?} stopper={stopper:?} term={}",
                    insns.first().map(|(_, d)| d),
                    terminator.is_some()
                );
            }
            return Ok(None);
        }
        let wasm = match emit_block(start_pc, &insns, terminator.as_ref(), self_loop) {
            Some(w) => w,
            None => {
                self.jit.as_mut().unwrap().stats.form_fail_emit += 1;
                return Ok(None);
            }
        };
        if std::env::var_os("GOMA_JIT_DUMP").is_some() {
            eprintln!(
                "JIT block @{start_pc:#x} len={total} wasm={}",
                wasm.iter().map(|b| format!("{b:02x}")).collect::<String>()
            );
        }
        // 内容キャッシュ（第3段）： 生成バイト列は開始PCを含む絶対アドレスを
        // 埋め込む決定的な純関数なので、バイト列が完全一致する既形成ブロックは
        // 「同じPC・同じ命令列・同じ意味論」を保証する。ヒットしたら parse と
        // 新規ID採番（＝Host 側の再コンパイル）を省略し、同じ Rc を新しい
        // キーに載せる。無効化で blocks から落ちたブロックでも、再形成時に
        // 現在のメモリから生成したバイト列と一致する限り再利用は健全
        // （バイト列が根拠であり、キャッシュ側の記憶が根拠ではない）。
        let hash = content_hash(&wasm);
        let key = self.jit_block_key(start_pc);
        // 第5段： 形成時の生コードバイトの指紋。wasm はデコード結果の
        // 純関数だが、無視されるビットが異なるだけの別ワード列でも
        // 同じ wasm になりうるため、内容キャッシュの再利用条件にも
        // code_hash の一致を加える（違うワード列のブロックを使い回して
        // 照合の根拠を崩さないため）。
        let code_hash = code_hash(&code_words);
        // 形成時ASIDの台帳記録（第4段改訂）： 開始ページの変換が global
        // なら台帳に載せない（ASIDE1 の対象外）。非 global なら現在の
        // ASID を載せる。キーには ASID を含めないため、この値は形成時の
        // 文脈だけを表す。再利用パス・新規パスの両方で同じキーに載せる。
        let form_asid = self.jit_form_asid(start_pc);
        let cached = self
            .jit
            .as_ref()
            .unwrap()
            .modules
            .get(&hash)
            .filter(|b| b.start_pc == start_pc && b.wasm == wasm && b.code_hash == code_hash)
            .cloned();
        if let Some(block) = cached {
            let j = self.jit.as_mut().unwrap();
            j.blocks.insert(key, Rc::clone(&block));
            // 第5段： 形成は現在のバイト列から行うため、このキーの古い
            // 要再検証の印が残っていれば外す（再形成＝照合済みと等価）。
            j.revalidate.remove(&key);
            match form_asid {
                Some(a) => {
                    j.asid_of.insert(key, a);
                }
                None => {
                    j.asid_of.remove(&key);
                }
            }
            j.code_pages.insert(start_pc >> 12);
            if j.mode == JitMode::Host
                && !block.host_ready.get()
                && !j.pending.contains(&block.id)
            {
                j.pending.push_back(block.id);
            }
            j.stats.formed += 1;
            j.stats.form_reuse_hits += 1;
            if !j.formed_pcs.insert(start_pc) {
                j.stats.formed_reform += 1;
            }
            if j.formed_contents.insert(hash) {
                j.stats.formed_distinct_contents += 1;
            }
            return Ok(Some(block));
        }
        let (ops, n_locals) = match parse_module(&wasm) {
            Some(x) => {
                if std::env::var_os("GOMA_JIT_DUMP").is_some() {
                    eprintln!("JIT ops @{start_pc:#x}: {:?}", x.0);
                }
                x
            }
            None => {
                self.jit.as_mut().unwrap().stats.form_fail_parse += 1;
                if std::env::var_os("GOMA_JIT_PARSE_DUMP").is_some() {
                    eprintln!(
                        "PARSE_FAIL @{start_pc:#x} len={} bytes={}",
                        wasm.len(),
                        wasm.iter().map(|b| format!("{b:02x}")).collect::<String>()
                    );
                }
                return Ok(None);
            }
        };
        let j = self.jit.as_mut().unwrap();
        let id = j.next_id;
        j.next_id += 1;
        let block = Rc::new(JitBlock {
            id,
            start_pc,
            len: total as u32,
            self_loop,
            wasm,
            ops,
            n_locals,
            host_ready: std::cell::Cell::new(false),
            code_hash,
        });
        j.blocks.insert(key, Rc::clone(&block));
        // 第5段： 再利用パスと同じく、形成したキーの古い要再検証の印を外す。
        j.revalidate.remove(&key);
        // 形成時ASIDの台帳記録（第4段改訂。再利用パスと同じ）。
        match form_asid {
            Some(a) => {
                j.asid_of.insert(key, a);
            }
            None => {
                j.asid_of.remove(&key);
            }
        }
        // 内容キャッシュへ登録（上限超過時は派生状態として全消去してよい）
        if j.modules.len() >= MODULE_CAP {
            j.modules.clear();
        }
        j.modules.insert(hash, Rc::clone(&block));
        j.code_pages.insert(start_pc >> 12);
        if j.mode == JitMode::Host {
            j.pending.push_back(id);
        }
        j.stats.formed += 1;
        // 観測（第3段）： 再形成と相異なる内容数の内訳
        if !j.formed_pcs.insert(start_pc) {
            j.stats.formed_reform += 1;
        }
        if j.formed_contents.insert(hash) {
            j.stats.formed_distinct_contents += 1;
        }
        Ok(Some(block))
    }

    // ---- ディスパッチ ----

    /// 要再検証ブロックの照合（第5段）：現在のメモリからブロックの
    /// 命令ワード列を読み直し、形成時の code_hash と比べる。
    /// 戻り値は (照合できたか, 一致したか)。照合できない場合
    /// （変換不能・読み失敗）は (false, false) とし、呼び出し側は
    /// 落としてインタプリタに任せる（フェッチフォルトはインタプリタ
    /// の step が正しく例外を取る）。
    /// 読み方は形成時と同じ高速経路：開始PCを1回だけ変換し、得た
    /// 物理ページから直接読む（ブロックは1ページ内に収まることが
    /// 形成時に保証されている）。変換できない場合は静かなフェッチ
    /// （fetch_quiet）に落とす。
    fn jit_revalidate_block(
        &mut self,
        bus: &mut AddressSpace,
        block: &JitBlock,
    ) -> (bool, bool) {
        let start = block.start_pc;
        let n = block.len as usize;
        let page_pa: Option<u64> = self
            .translate(bus, start, super::mmu::Perm::Exec, false)
            .ok()
            .map(|pa| pa & !0xFFF);
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for i in 0..n {
            let va = start + (i as u64) * 4;
            let w = match page_pa {
                Some(base) => bus
                    .read(base + (va & 0xFFF), 4)
                    .ok()
                    .map(|v| v as u32),
                None => self.fetch_quiet(bus, va),
            };
            let Some(w) = w else {
                return (false, false);
            };
            for b in w.to_le_bytes() {
                h ^= b as u64;
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        (true, h == block.code_hash)
    }

    /// 現在PCでブロック実行を試みる。run_slice のループから呼ばれる。
    /// 第2段では、ブロックが正常終了したら後続ブロックへ連結して実行
    /// し続け、ディスパッチ往復（割り込み検査・タイマ更新・状態の
    /// 汲み上げ）の回数を減らす。連結は CHAIN_MAX_INSNS までで、
    /// 割り込み配送点は従来どおりブロック境界のいずれかになる
    /// （配送点は決定的であり、意味論は保たれる）。
    /// 第6段： 連結中は `self.cycles` が未更新のため、ディスパッチ
    /// 開始時の cycles に連結済み実行数を足した予測時刻を各ブロックへ
    /// 渡す。予測時刻が古いままだとタイマ満期ガードが満期を見逃し、
    /// チェーンが満期を素通りしてしまう（第6段のテストで実測）。
    pub fn jit_dispatch(
        &mut self,
        bus: &mut AddressSpace,
        budget: u64,
    ) -> Result<JitDispatch> {
        let base_cycles = self.cycles;
        let mut total: u64 = 0;
        loop {
            match self.jit_dispatch_one(bus, budget - total, base_cycles + total)? {
                JitDispatch::Ran(n) => {
                    total += n;
                    if total >= budget || total >= CHAIN_MAX_INSNS {
                        return Ok(JitDispatch::Ran(total));
                    }
                }
                JitDispatch::Declined => {
                    return Ok(if total > 0 {
                        JitDispatch::Ran(total)
                    } else {
                        JitDispatch::Declined
                    });
                }
                JitDispatch::FetchFaultTaken => {
                    // フォルトは既に取られている。先行ブロック分と合わせて
                    // 会計する（フォルトを取ったフェッチは1命令と数える：
                    // インタプリタの step と同じ）。
                    return Ok(if total > 0 {
                        JitDispatch::Ran(total + 1)
                    } else {
                        JitDispatch::FetchFaultTaken
                    });
                }
                JitDispatch::EngineError(n) => {
                    return Ok(JitDispatch::EngineError(total + n));
                }
            }
        }
    }

    /// 1ブロック分のディスパッチ（形成判定を含む）。
    /// `cycles_now` はこのブロック開始時の予測時刻（連結中は
    /// `self.cycles` が未更新のため、呼び出し側が渡す。第6段）。
    fn jit_dispatch_one(
        &mut self,
        bus: &mut AddressSpace,
        budget: u64,
        cycles_now: u64,
    ) -> Result<JitDispatch> {
        let pc = self.pc;
        let key = self.jit_block_key(pc);
        let block = match self.jit.as_ref().unwrap().blocks.get(&key) {
            Some(b) => Rc::clone(b),
            None => {
                let j = self.jit.as_mut().unwrap();
                if j.never.contains(&pc) {
                    j.stats.declined += 1;
                    j.stats.decline_never += 1;
                    if let Some(p) = &self.prof {
                        *p.borrow_mut().never_visits.entry(pc).or_insert(0) += 1;
                    }
                    return Ok(JitDispatch::Declined);
                }
                if !self.jit_leader {
                    j.stats.declined += 1;
                    j.stats.decline_not_leader += 1;
                    return Ok(JitDispatch::Declined);
                }
                let n = {
                    let e = j.seen.entry(pc).or_insert(0);
                    *e += 1;
                    *e
                };
                if n < HOT_THRESHOLD {
                    j.stats.declined += 1;
                    j.stats.decline_cold += 1;
                    return Ok(JitDispatch::Declined);
                }
                match self.jit_form(bus, pc) {
                    Ok(Some(b)) => b,
                    Ok(None) => {
                        let j = self.jit.as_mut().unwrap();
                        j.never.insert(pc);
                        j.stats.form_failed += 1;
                        return Ok(JitDispatch::Declined);
                    }
                    Err(FormErr::FetchFault) => return Ok(JitDispatch::FetchFaultTaken),
                    Err(FormErr::Engine(e)) => return Err(e),
                }
            }
        };
        // 第5段： ASIDE1 で要再検証の印が付いたブロックは、実行前に
        // 現在のコードバイトと照合する。一致すれば印を外してそのまま
        // 実行（チェーン維持）。不一致／照合不能ならブロックを落とし、
        // インタプリタに任せる（ホットなら次回ディスパッチで現在の
        // バイト列から再形成される。never には入れない）。
        if self.jit.as_ref().unwrap().revalidate.contains(&key) {
            let (checked, matched) = self.jit_revalidate_block(bus, &block);
            let j = self.jit.as_mut().unwrap();
            j.stats.reval_checked += 1;
            if checked && matched {
                j.revalidate.remove(&key);
            } else {
                j.blocks.remove(&key);
                j.asid_of.remove(&key);
                j.revalidate.remove(&key);
                if !j.blocks.keys().any(|k| (k.0 >> 12) == (key.0 >> 12)) {
                    j.code_pages.remove(&(key.0 >> 12));
                }
                j.stats.reval_mismatch += 1;
                j.stats.invalidations += 1;
                Self::jit_prune_pending(j);
                return Ok(JitDispatch::Declined);
            }
        }
        // 第6段の残り穴： 満期ちょうどでチェーンが次ブロックへ進む場合。
        // `cycles_to_next_timer_at` は満期済みを None（残り時間なし）と
        // して返すため、満期をまたぐガードは満期ちょうどのディスパッチを
        // 素通りする。チェーン中は GIC の PPI が更新されていないため、
        // まず予測時刻（＝実行済みブロック長の合計から決まる正確な現在
        // 時刻）でタイマ信号を更新し、配送可能な割り込みがあれば辞退して
        // run_slice へ返す（そこで割り込みが満期ちょうどで取られる）。
        // 配送可能でない場合（DAIFマスク・GIC無効等）は従来どおり実行
        // するため、タイマが満期済みのまま放置される構成でも JIT が
        // 止まることはない。
        self.refresh_timer_ppi_at(cycles_now);
        if self.deliverable_exception().is_some() {
            let j = self.jit.as_mut().unwrap();
            j.stats.declined += 1;
            j.stats.decline_timer += 1;
            return Ok(JitDispatch::Declined);
        }
        // 第6段： タイマ満期をまたぐブロックは実行しない／予算を絞る。
        // ブロックは原子的に実行されるため、満期をまたいで実行すると
        // 割り込みがブロック境界（最大1024命令の連結後）まで遅れ、
        // インタプリタ（命令単位で満期ちょうどに取る）と配送点がずれる。
        // これがスナップショット復元後の分岐（復元直後はキャッシュが冷え
        // ていてインタプリタ実行になるため）の真因だった。
        // 辞退すればインタプリタが満期の命令ちょうどで割り込みを取り、
        // 両モードの配送点が一致する。満期ちょうどで終わるブロック
        // （len == 残り）はまたがないので実行してよい。
        // 自己ループブロックは生成コード内で予算いっぱいまで回るため、
        // ブロック長だけではまたぎを判定できない： 残りが1周分に満た
        // なければ辞退し、1周分以上あれば予算を残りに絞って実行する
        // （生成コードは周単位で予算を見るため、残りをまたぐことはない）。
        let mut run_budget = budget;
        if let Some(d) = self.cycles_to_next_timer_at(cycles_now) {
            if block.len as u64 > d {
                // 残りより長いブロック／1周も回せない自己ループは辞退。
                // （自己ループで d < len の場合、予算を絞っても0命令で
                // 返るだけなので、辞退と等価。統計も decline_timer に寄せる）
                let j = self.jit.as_mut().unwrap();
                j.stats.declined += 1;
                j.stats.decline_timer += 1;
                return Ok(JitDispatch::Declined);
            }
            if block.self_loop {
                run_budget = budget.min(d);
            }
        }
        // 第6段（続き）： GICに保留中の割り込みがあるがDAIFでマスク
        // されている場合も辞退する。ブロック内に `msr daifclr` が含まれ
        // ていると、インタプリタではその直後で割り込みが取られるのに対し、
        // JITではブロック末尾（連結中はさらに先）まで遅れる。復元直後は
        // キャッシュが冷えていてインタプリタ実行になるため、配送点が
        // ずれて分岐する。保留が解けるか取られるまでの短い窓だけ辞退する。
        if self.irq_pending_but_masked() {
            let j = self.jit.as_mut().unwrap();
            j.stats.declined += 1;
            j.stats.decline_irq_masked += 1;
            return Ok(JitDispatch::Declined);
        }
        self.jit_run_block(bus, &block, run_budget, cycles_now)
    }

    /// GICに配送候補があるがDAIFでマスクされているか（第6段）。
    /// 起床条件（WFIと同じ `wake_pending`）は満たすが、現状では配送
    /// 可能でない場合に真。DAIF以外のマスク要因（GICの優先度・
    /// グループ有効等）は `best_candidate` 側で既に織り込み済みのため、
    /// ここで真になるのはDAIFによるマスクだけである。
    fn irq_pending_but_masked(&self) -> bool {
        self.wake_pending() && self.deliverable_exception().is_none()
    }

    fn jit_run_block(
        &mut self,
        bus: &mut AddressSpace,
        block: &JitBlock,
        budget: u64,
        cycles_now: u64,
    ) -> Result<JitDispatch> {
        let mode = self.jit.as_ref().unwrap().mode;
        if mode == JitMode::Host && !block.host_ready.get() {
            let j = self.jit.as_mut().unwrap();
            j.stats.declined += 1;
            j.stats.decline_not_ready += 1;
            return Ok(JitDispatch::Declined);
        }
        if budget == 0 || (!block.self_loop && block.len as u64 > budget) {
            let j = self.jit.as_mut().unwrap();
            j.stats.declined += 1;
            j.stats.decline_budget += 1;
            return Ok(JitDispatch::Declined);
        }
        let mut io = JitIo {
            regs: self.regs,
            sp: self.current_sp(),
            nzcv: self.nzcv,
            budget,
            next_pc: 0,
            executed: 0,
            exit: EXIT_OK,
        };
        if mode == JitMode::Host {
            // 第6段： 連結基点を記録する。glue の連結中はコア側 cycles
            // が進まないため、`jit_chain_lookup` はここから現在時刻を
            // 復元してタイマ満期のまたぎを判定する。基点の cycles は
            // この invoke 開始時の予測時刻（Rust 側の連結分を含む）。
            let j = self.jit.as_mut().unwrap();
            j.chain_base = Some((cycles_now, budget));
        }
        match mode {
            JitMode::Native => self.exec_ops(bus, block, &mut io)?,
            JitMode::Host => self.host_invoke(block.id, &mut io)?,
        }
        if io.executed == 0 && io.exit == EXIT_OK {
            // 予算不足で1命令も進まなかった等： インタプリタで確実に進める
            let j = self.jit.as_mut().unwrap();
            j.stats.declined += 1;
            j.stats.decline_budget += 1;
            return Ok(JitDispatch::Declined);
        }
        // レジスタ状態を反映する
        self.regs = io.regs;
        self.set_current_sp(io.sp);
        self.nzcv = io.nzcv;
        self.jit_leader = true;
        {
            let j = self.jit.as_mut().unwrap();
            j.stats.runs += 1;
            j.stats.insns_executed += io.executed;
        }
        match io.exit {
            EXIT_OK => {
                self.pc = io.next_pc;
                Ok(JitDispatch::Ran(io.executed))
            }
            EXIT_FAULT => {
                let f = self.jit_fault.take().ok_or_else(|| {
                    GomaError::Fault("JIT: フォルト詳細が無い".into())
                })?;
                self.jit.as_mut().unwrap().stats.mem_faults += 1;
                self.cur_pc = io.next_pc;
                let tf = super::mmu::TransFault {
                    fsc: f.fsc,
                    level: f.level,
                };
                self.data_abort(f.va, tf, f.is_write, Some(f.iss));
                Ok(JitDispatch::Ran(io.executed))
            }
            EXIT_SP_ALIGN => {
                self.cur_pc = io.next_pc;
                self.sp_alignment_fault(io.sp);
                Ok(JitDispatch::Ran(io.executed))
            }
            EXIT_ENGINE => {
                // インタプリタでは失敗した命令は cycles に数えない。それ以外は数える。
                // エラー実体は self.jit_engine_error にあり、run_slice が取り出す。
                self.pc = io.next_pc.wrapping_add(4);
                Ok(JitDispatch::EngineError(io.executed.saturating_sub(1)))
            }
            EXIT_HOST_TRAP => Err(GomaError::Fault(
                "JIT: ホスト側コンパイル済みコードがトラップした".into(),
            )),
            _ => Err(GomaError::Fault("JIT: 不正な終了コード".into())),
        }
    }

    // ---- ホスト連携（wasm32） ----

    /// Host モード： コンパイル待ちブロックの (id, バイト列) を返す。
    pub fn jit_pending(&self) -> Option<(u32, &[u8])> {
        let j = self.jit.as_ref()?;
        let id = *j.pending.front()?;
        let block = j.blocks.values().find(|b| b.id == id)?;
        Some((id, &block.wasm))
    }

    /// Host モード： ホスト側コンパイル結果を登録する。
    pub fn jit_host_register(&mut self, id: u32, ok: bool) {
        if let Some(j) = &mut self.jit {
            j.pending.retain(|&p| p != id);
            if ok {
                for b in j.blocks.values() {
                    if b.id == id {
                        b.host_ready.set(true);
                    }
                }
            } else {
                // コンパイルできなかったブロックは対象外にする。
                // 内容キャッシュからも除く（同じIDの成果物を再利用で
                // 復活させ、未登録のまま実行に回ることを防ぐ）。
                j.modules.retain(|_, b| b.id != id);
                let keys: Vec<BlockKey> = j
                    .blocks
                    .iter()
                    .filter(|(_, b)| b.id == id)
                    .map(|(k, _)| *k)
                    .collect();
                for k in keys {
                    j.blocks.remove(&k);
                    j.asid_of.remove(&k);
                    // 第5段： 落としたキーの要再検証の印も消す。
                    j.revalidate.remove(&k);
                    j.never.insert(k.0);
                }
            }
        }
    }

    /// Host モードの JS 側連結用： 現在のレジームで `pc` に実行可能な
    /// ブロックがあれば、その ID を返す。形成はしない（形成は
    /// jit_dispatch の責務）。予算に収まらないブロックは対象外
    /// （自己ループは生成コード側で予算を見て抜けるため可）。
    /// 第5段： 要再検証の印が付いたブロックは返さない。連結経由では
    /// 照合が走らないため、未検証のまま Host 側で実行されるのを防ぐ。
    /// 制御は Rust 側ディスパッチに戻り、そこで照合される。
    /// 第6段： タイマ満期をまたぐブロックも返さない（連結経由では
    /// Rust 側ディスパッチのガードが走らないため。制御は Rust 側に
    /// 戻り、インタプリタが満期ちょうどで割り込みを取る）。
    pub fn jit_chain_lookup(&mut self, pc: u64, budget: u64) -> Option<u32> {
        // 借用を先に終える： 後のタイマ更新は &mut self が要るため、
        // 必要な値だけをコピーして借用を切る。
        let (chain_base, block_id, block_len, block_self_loop) = {
            let j = self.jit.as_ref()?;
            if j.mode != JitMode::Host {
                return None;
            }
            let key = self.jit_block_key(pc);
            if j.revalidate.contains(&key) {
                return None;
            }
            let b = j.blocks.get(&key)?;
            if !b.host_ready.get() || budget == 0 {
                return None;
            }
            if !b.self_loop && b.len as u64 > budget {
                return None;
            }
            (j.chain_base, b.id, b.len, b.self_loop)
        };
        // 第6段： Host 連結でもタイマ満期をまたぐブロックは返さない。
        // invoke 中はコア側 cycles が未更新のため、チェーン基点から
        // 現在時刻を復元する（実行済み = 開始時 budget - 照会時 budget）。
        // 基点が無い場合（invoke 外からの照会）は現在の cycles を使う。
        // 自己ループブロックは生成コード内で予算いっぱいまで回るため、
        // 最大実行数はブロック長ではなく照会時の残り予算で見る。
        let now = match chain_base {
            Some((base_cycles, base_budget)) => {
                base_cycles + base_budget.saturating_sub(budget)
            }
            None => self.cycles,
        };
        // 第6段の残り穴（Native 側と同じ）： 満期ちょうどの連結照会は
        // `cycles_to_next_timer_at` が None を返すため素通りする。
        // 予測時刻でタイマ信号を更新してから判定する。配送可能な
        // 割り込みがあれば連結しない（制御は Rust 側に戻り、そこで
        // 割り込みが取られる）。DAIFでマスクされている場合も連結
        // しない（ブロック内の `msr daifclr` の直後ではなく連結末尾まで
        // 配送が遅れてしまうため。制御は Rust 側に戻り、インタプリタが
        // マスク解除直後で割り込みを取る）。
        self.refresh_timer_ppi_at(now);
        if self.deliverable_exception().is_some() {
            return None;
        }
        if self.irq_pending_but_masked() {
            return None;
        }
        if let Some(d) = self.cycles_to_next_timer_at(now) {
            // 自己ループブロックは生成コード内で予算いっぱいまで回るが、
            // 周単位でしか進まないため、最大実行数は floor(budget/len)*len。
            // （予算そのものだと常に満期をまたぐと判定してしまう。）
            let max_exec = if block_self_loop {
                (budget / block_len as u64) * block_len as u64
            } else {
                block_len as u64
            };
            if max_exec > d {
                return None;
            }
        }
        Some(block_id)
    }

    /// Host モードの呼び出し。本体は wasm32 専用（それ以外では到達しない：
    /// host_ready が立つことが無いため）。
    fn host_invoke(&mut self, id: u32, io: &mut JitIo) -> Result<()> {
        #[cfg(target_arch = "wasm32")]
        {
            host::invoke(id, io);
            Ok(())
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (id, io);
            Err(GomaError::Fault(
                "JIT: Host モードは wasm32 でのみ動作する".into(),
            ))
        }
    }
}

/// Host モードの IO バッファポインタ（wasm.rs の窓口用）。
#[cfg(target_arch = "wasm32")]
pub fn host_io_ptr() -> *const u64 {
    host::io_buf_ptr()
}

#[cfg(target_arch = "wasm32")]
mod host {
    use super::JitIo;

    /// JS 側と共有する入出力バッファ。
    /// 布局： [0..31]=x0..x30, [31]=sp, [32]=nzcv, [33]=budget,
    ///       [34]=next_pc, [35]=executed, [36]=exit
    pub static mut IO_BUF: [u64; 40] = [0; 40];

    #[link(wasm_import_module = "env")]
    extern "C" {
        fn goma_jit_invoke(id: u32);
    }

    /// IO_BUF の先頭ポインタ（JS が読み書きする）。
    pub fn io_buf_ptr() -> *const u64 {
        unsafe { std::ptr::addr_of!(IO_BUF) as *const u64 }
    }

    pub fn invoke(id: u32, io: &mut JitIo) {
        unsafe {
            IO_BUF[..31].copy_from_slice(&io.regs);
            IO_BUF[31] = io.sp;
            IO_BUF[32] = io.nzcv as u64;
            IO_BUF[33] = io.budget;
            goma_jit_invoke(id);
            io.regs.copy_from_slice(&IO_BUF[..31]);
            io.sp = IO_BUF[31];
            io.nzcv = IO_BUF[32] as u8;
            io.next_pc = IO_BUF[34];
            io.executed = IO_BUF[35];
            io.exit = IO_BUF[36] as u32;
        }
    }
}
