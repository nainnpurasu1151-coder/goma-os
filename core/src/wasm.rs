//! ホスト境界（設計書 §7）： ブラウザ / WebAssembly 向けの薄い殻への窓口。
//!
//! エンジン本体は DOM を知らない。ここが提供するのは、ホスト（JS）が
//! 実行スライスを駆動し、フレームバッファと UART 出力を読み、キー入力を
//! 制御層の入力ログへ記録するための最小 API だけである。
//!
//! - 表示： `goma_present` がゲスト RAM のフレームバッファ（x8r8g8b8）を
//!   RGBA へ変換して返す。canvas への転送はホストの仕事。
//! - 入力： `goma_key` は `Engine::record_input` にそのまま渡る。コードは
//!   Linux 入力イベントコード（KEY_*）であり、ホスト側のキー表引きは
//!   ホスト境界（Web ページ）の責務（control.rs の定義参照）。
//! - 実行： ホストが `goma_run_slice` を繰り返し呼ぶ。エンジンは自律的に
//!   無限に走らない（§4.2）。

use std::slice;

use crate::cpu::SliceOutcome;
use crate::engine::Engine;
use crate::machine::control::InputEventKind;
use crate::persist::{boot_id, decode_persist, encode_persist, PersistError};
use crate::virt::{
    build_virt_machine_p3, prepare_linux_boot, FB_BASE, FB_HEIGHT, FB_SIZE, FB_WIDTH, RAM_BASE,
};

struct HostState {
    engine: Engine,
    /// present 用の RGBA バッファ（ホストがポインタ経由で読む）。
    fb_rgba: Vec<u8>,
    /// 直近に保存した永続化スナップショット（エンベロープ付きバイト列）。
    /// ホストは `goma_snapshot_ptr/len` で読む。次の保存・起動まで有効。
    snapshot: Vec<u8>,
    /// 現在のゲストの識別子（カーネル Image＋initramfs のハッシュ）。
    /// ブランク起動では None（復元が成功するまで未定）。
    boot_id: Option<u64>,
    /// 直近の `goma_snapshot_load` の失敗理由（0=成功／未実行、
    /// 1=破損、2=永続化形式不一致、3=スナップショット形式不一致、
    /// 4=エンジンエポック不一致、5=ゲスト識別子不一致）。
    last_snapshot_error: i32,
}

static mut HOST: Option<HostState> = None;

#[allow(static_mut_refs)]
fn host() -> Option<&'static mut HostState> {
    unsafe { HOST.as_mut() }
}

/// ホストがファイルを渡すための作業メモリ確保。
#[no_mangle]
pub extern "C" fn goma_alloc(size: usize) -> *mut u8 {
    let mut buf = Vec::<u8>::with_capacity(size);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

/// `goma_alloc` で確保したメモリの解放。
///
/// # Safety
/// `ptr` は `goma_alloc(size)` で得たものだけを渡すこと。
#[no_mangle]
pub unsafe extern "C" fn goma_free(ptr: *mut u8, size: usize) {
    if !ptr.is_null() {
        let _ = Vec::from_raw_parts(ptr, 0, size);
    }
}

/// カーネル Image と initramfs を受け取り、P3 構成で起動直前状態にする。
/// 戻り値： 0 = 成功、負数 = 失敗。
///
/// # Safety
/// `image_ptr`/`initrd_ptr` は各長さの有効な読み取り可能メモリを指すこと。
#[no_mangle]
pub unsafe extern "C" fn goma_boot(
    image_ptr: *const u8,
    image_len: usize,
    initrd_ptr: *const u8,
    initrd_len: usize,
) -> i32 {
    let image = slice::from_raw_parts(image_ptr, image_len);
    let initrd = slice::from_raw_parts(initrd_ptr, initrd_len);
    if image.len() < 64 || &image[56..60] != b"ARMd" {
        return -2;
    }
    let (mut machine, mut core) = build_virt_machine_p3();
    if prepare_linux_boot(&mut machine, &mut core, image, initrd, true).is_err() {
        return -1;
    }
    let engine = Engine::new(machine, Box::new(core));
    let guest_boot_id = boot_id(image, initrd);
    #[allow(static_mut_refs)]
    unsafe {
        HOST = Some(HostState {
            engine,
            fb_rgba: vec![0u8; (FB_WIDTH * FB_HEIGHT * 4) as usize],
            snapshot: Vec::new(),
            boot_id: Some(guest_boot_id),
            last_snapshot_error: 0,
        });
    }
    0
}

// ================= スナップショット永続化（設計書 §4.4 / §7） =================
//
// ホスト（JS）はスナップショットを不透明なバイト列として扱い、
// IndexedDB 等へ保存する。追加の圧縮（gzip 等）はホスト境界の責務。
// 復元時はカーネル／initramfs の再取得を避けるため、イメージを
// 載せないブランク起動（goma_boot_blank）から始める。

/// イメージを載せないブランク起動。P3 構成のマシンとコアを組み立て、
/// コアを初期状態にする。直後に `goma_snapshot_load` で復元する
/// ことが前提。復元せずに実行すると RAM はゼロ埋めのため、
/// 未定義命令で明示的に失敗する。戻り値： 0 = 成功、負数 = 失敗。
#[no_mangle]
pub extern "C" fn goma_boot_blank() -> i32 {
    use crate::cpu::CpuCore;
    let (machine, mut core) = build_virt_machine_p3();
    // ブランク状態を well-defined にする（EL1・DAIF 設定）。
    // 直後の snapshot_load が全状態を上書きする。
    if core.reset(RAM_BASE).is_err() {
        return -1;
    }
    let engine = Engine::new(machine, Box::new(core));
    #[allow(static_mut_refs)]
    unsafe {
        HOST = Some(HostState {
            engine,
            fb_rgba: vec![0u8; (FB_WIDTH * FB_HEIGHT * 4) as usize],
            snapshot: Vec::new(),
            boot_id: None,
            last_snapshot_error: 0,
        });
    }
    0
}

/// 現在のゲスト識別子（カーネル Image＋initramfs のハッシュ）。
/// ブランク起動では 0（未定）。ホストは保存時にこの値を記録し、
/// 復元時に `goma_snapshot_load` へ同じ値を渡す。
#[no_mangle]
pub extern "C" fn goma_boot_id() -> u64 {
    let Some(h) = host() else { return 0 };
    h.boot_id.unwrap_or(0)
}

/// 現在の全状態を永続化スナップショット（エンベロープ付き）として保存する。
/// バイト列は `goma_snapshot_ptr/len` で読む。次の保存・起動まで有効。
/// 戻り値： 0 = 成功、-2 = エンジンなし、-3 = ゲスト識別子が未定
/// （ブランク起動のまま復元していない状態では保存できない）。
#[no_mangle]
pub extern "C" fn goma_snapshot_save() -> i32 {
    let Some(h) = host() else { return -2 };
    let Some(bid) = h.boot_id else { return -3 };
    let snap = h.engine.snapshot();
    h.snapshot = encode_persist(&snap, bid);
    0
}

/// 直近に保存したスナップショットバイト列のポインタと長さ。
/// ホストは次の保存・起動の前にコピーすること。
#[no_mangle]
pub extern "C" fn goma_snapshot_ptr() -> *const u8 {
    let Some(h) = host() else { return std::ptr::null() };
    h.snapshot.as_ptr()
}

#[no_mangle]
pub extern "C" fn goma_snapshot_len() -> u32 {
    let Some(h) = host() else { return 0 };
    h.snapshot.len() as u32
}

/// 直近の `goma_snapshot_load` の失敗理由（0=成功／未実行、
/// 1=破損、2=永続化形式不一致、3=スナップショット形式不一致、
/// 4=エンジンエポック不一致、5=ゲスト識別子不一致）。
#[no_mangle]
pub extern "C" fn goma_snapshot_last_error() -> i32 {
    let Some(h) = host() else { return -2 };
    h.last_snapshot_error
}

/// 永続化スナップショットから全状態を復元する。
/// `expected_boot_id` は保存時に記録したゲスト識別子。現在のゲストと
/// 違う場合は失敗し（`goma_snapshot_last_error` が 5）、ホストは
/// 通常起動へ落とすこと。成功時はこのセッションのゲスト識別子が
/// 復元したものになる。戻り値： 0 = 成功、-1 = 復元失敗、-2 = エンジンなし。
///
/// # Safety
/// `ptr` は `len` バイトの有効な読み取り可能メモリを指すこと。
#[no_mangle]
pub unsafe extern "C" fn goma_snapshot_load(
    ptr: *const u8,
    len: usize,
    expected_boot_id: u64,
) -> i32 {
    let Some(h) = host() else { return -2 };
    if ptr.is_null() {
        h.last_snapshot_error = 1;
        return -1;
    }
    let data = slice::from_raw_parts(ptr, len);
    match decode_persist(data, expected_boot_id) {
        Ok(snap) => match h.engine.restore_snapshot(&snap) {
            Ok(()) => {
                h.boot_id = Some(expected_boot_id);
                h.last_snapshot_error = 0;
                0
            }
            Err(_) => {
                h.last_snapshot_error = 1;
                -1
            }
        },
        Err(e) => {
            h.last_snapshot_error = match e {
                PersistError::Corrupt(_) => 1,
                PersistError::PersistVersionMismatch { .. } => 2,
                PersistError::SnapshotVersionMismatch { .. } => 3,
                PersistError::EngineEpochMismatch { .. } => 4,
                PersistError::BootIdMismatch => 5,
            };
            -1
        }
    }
}

/// ホスト側の蓄積 UART ログを復元する（表示の連続性のため）。
/// エンジン状態ではなくホスト側の記録であり、復元しなくても
/// 実行の正しさには影響しない。戻り値： 0 = 成功、-2 = エンジンなし。
///
/// # Safety
/// `ptr` は `len` バイトの有効な読み取り可能メモリを指すこと。
#[no_mangle]
pub unsafe extern "C" fn goma_uart_restore(ptr: *const u8, len: usize) -> i32 {
    let Some(h) = host() else { return -2 };
    if ptr.is_null() {
        return -1;
    }
    let data = slice::from_raw_parts(ptr, len);
    h.engine.output = data.to_vec();
    0
}

/// 1スライス実行する。戻り値： 0 = 予算消化、1 = 停止、2 = 割り込み待ち、
/// 負数 = エラー（未実装に当たった場合を含む。その内容は UART ログと
/// ホスト側コンソールで切り分ける）。
#[no_mangle]
pub extern "C" fn goma_run_slice(max_instructions: u32) -> i32 {
    let Some(h) = host() else { return -100 };
    match h.engine.run_slice(max_instructions as u64) {
        Ok(SliceOutcome::SliceExhausted) => 0,
        Ok(SliceOutcome::Halted) => 1,
        Ok(SliceOutcome::WaitingForInterrupt) => 2,
        Err(_) => -1,
    }
}

/// フレームバッファを RGBA バッファへ変換し、そのポインタを返す。
/// バッファは次の `goma_present` 呼び出しまで有効。
#[no_mangle]
pub extern "C" fn goma_present() -> *const u8 {
    let Some(h) = host() else { return std::ptr::null() };
    let mut raw = vec![0u8; FB_SIZE as usize];
    if h.engine
        .machine
        .bus
        .ram()
        .read_bytes(FB_BASE, &mut raw)
        .is_err()
    {
        return std::ptr::null();
    }
    for (src, dst) in raw.chunks_exact(4).zip(h.fb_rgba.chunks_exact_mut(4)) {
        // ゲスト x8r8g8b8（LE）= [B, G, R, X] → RGBA
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = 0xff;
    }
    h.fb_rgba.as_ptr()
}

#[no_mangle]
pub extern "C" fn goma_fb_width() -> u32 {
    FB_WIDTH
}

#[no_mangle]
pub extern "C" fn goma_fb_height() -> u32 {
    FB_HEIGHT
}

/// キー入力を入力ログへ記録する（次のスライス開始時に配送される、§4.3）。
/// `pressed` は 0 以外で押下。自動リピートは「押下中にもう一度押下」として
/// 記録すれば、デバイス側が virtio-input のリピート値へ変換する。
#[no_mangle]
pub extern "C" fn goma_key(code: u32, pressed: u32) {
    let Some(h) = host() else { return };
    h.engine.record_input(InputEventKind::Key {
        code,
        pressed: pressed != 0,
    });
}

/// UART 出力（エンジンが回収したコンソール出力全体）のポインタと長さ。
#[no_mangle]
pub extern "C" fn goma_uart_ptr() -> *const u8 {
    let Some(h) = host() else { return std::ptr::null() };
    h.engine.output.as_ptr()
}

#[no_mangle]
pub extern "C" fn goma_uart_len() -> u32 {
    let Some(h) = host() else { return 0 };
    h.engine.output.len() as u32
}

/// 実行した命令数の累計（仮想時計 = 実行命令数、§4.3）。
#[no_mangle]
pub extern "C" fn goma_instructions() -> u64 {
    let Some(h) = host() else { return 0 };
    h.engine.machine.clock.now()
}

/// ゲスト RAM 全体の FNV-1a 64 ハッシュ（読み取り専用の観測用）。
/// 復元後の状態が保存直後の続きと一致することの検証に使う。
/// エンジンが無い場合・読み取りに失敗した場合は 0 を返す。
#[no_mangle]
pub extern "C" fn goma_ram_hash() -> u64 {
    let Some(h) = host() else { return 0 };
    let ram = h.engine.machine.bus.ram();
    let base = ram.base();
    let size = ram.size();
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut chunk = vec![0u8; 1 << 20];
    let mut off = 0usize;
    while off < size {
        let n = (size - off).min(chunk.len());
        if ram.read_bytes(base + off as u64, &mut chunk[..n]).is_err() {
            return 0;
        }
        for &b in &chunk[..n] {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        off += n;
    }
    hash
}

// ================= JIT ホスト連携（§8 段階3） =================
//
// 生成コードはホスト（JS）が WebAssembly.Module としてコンパイルする。
// 流れ： goma_jit_enable → スライス実行中にブロックが形成されると
// pending キューに積まれる → ホストはスライス間に goma_jit_pending_* で
// バイト列を取り出し、コンパイルして goma_jit_register で登録する →
// 登録済みブロックは実行時に env.goma_jit_invoke(id) 経由で呼ばれる。
// ブロックのメモリアクセスは e.r / e.w / e.s インポートとして
// goma_jit_mread / goma_jit_mwrite / goma_jit_spcheck に戻ってくる。
// これらは実行中の run_slice から再入するが、単一スレッドで逐次にしか
// 起きず、触るのは同じバス／コアである（インタプリタのインライン
// アクセスと等価）。

use crate::cpu::arm64::jit::JitMode;
use crate::cpu::arm64::Arm64Core;

fn arm64_core(h: &mut HostState) -> Option<&mut Arm64Core> {
    h.engine.core.as_any().downcast_mut::<Arm64Core>()
}

/// JIT（Host モード）を有効化する。goma_boot の後に呼ぶ。
#[no_mangle]
pub extern "C" fn goma_jit_enable() {
    let Some(h) = host() else { return };
    if let Some(core) = arm64_core(h) {
        core.jit_enable(JitMode::Host);
    }
}

/// コンパイル待ちブロックの id（なければ -1）。
#[no_mangle]
pub extern "C" fn goma_jit_pending_id() -> i32 {
    let Some(h) = host() else { return -1 };
    match arm64_core(h).and_then(|c| c.jit_pending()) {
        Some((id, _)) => id as i32,
        None => -1,
    }
}

/// コンパイル待ちブロックの wasm バイト列のポインタと長さ。
/// バイト列はコア内部の所有で、次の goma_jit_register まで有効。
/// ホストは登録前にバイト列をコピーすること。
#[no_mangle]
pub extern "C" fn goma_jit_pending_ptr() -> *const u8 {
    let Some(h) = host() else { return std::ptr::null() };
    match arm64_core(h).and_then(|c| c.jit_pending()) {
        Some((_, bytes)) => bytes.as_ptr(),
        None => std::ptr::null(),
    }
}

#[no_mangle]
pub extern "C" fn goma_jit_pending_len() -> u32 {
    let Some(h) = host() else { return 0 };
    match arm64_core(h).and_then(|c| c.jit_pending()) {
        Some((_, bytes)) => bytes.len() as u32,
        None => 0,
    }
}

/// ホスト側コンパイル結果の登録。ok=0 はコンパイル失敗（そのブロックは
/// 対象外になり、インタプリタで実行される）。
#[no_mangle]
pub extern "C" fn goma_jit_register(id: u32, ok: u32) {
    let Some(h) = host() else { return };
    if let Some(core) = arm64_core(h) {
        core.jit_host_register(id, ok != 0);
    }
}

/// JS 側ブロック連結用： 指定PCで実行可能なブロックの id（なければ -1）。
/// glue の invoke ループが、ブロック正常終了後に後続ブロックを直接
/// 呼ぶために使う。PC は io バッファの next_pc を渡すこと（invoke 中は
/// コア側の pc がまだ更新されていないため）。
#[no_mangle]
pub extern "C" fn goma_jit_chain_next(pc: u64, budget: u64) -> i32 {
    let Some(h) = host() else { return -1 };
    match arm64_core(h).and_then(|c| c.jit_chain_lookup(pc, budget)) {
        Some(id) => id as i32,
        None => -1,
    }
}

/// JIT 統計を out[0..23] に書く： formed, form_failed, runs,
/// insns_executed, declined, invalidations, mem_faults, epoch_bumps,
/// formed_reform, formed_distinct_contents, form_reuse_hits,
/// tlbi_precise_events, tlbi_precise_dropped, decline_never,
/// decline_not_leader, decline_cold, decline_not_ready, decline_budget,
/// reval_marked, reval_checked, reval_mismatch, decline_timer,
/// decline_irq_masked。
///
/// # Safety
/// `out` は u64×23 以上の書き込み可能メモリを指すこと。
#[no_mangle]
pub unsafe extern "C" fn goma_jit_stats(out: *mut u64) {
    let Some(h) = host() else { return };
    let Some(core) = arm64_core(h) else { return };
    if let Some(st) = core.jit_stats() {
        let vals = [
            st.formed,
            st.form_failed,
            st.runs,
            st.insns_executed,
            st.declined,
            st.invalidations,
            st.mem_faults,
            st.epoch_bumps,
            st.formed_reform,
            st.formed_distinct_contents,
            st.form_reuse_hits,
            st.tlbi_precise_events,
            st.tlbi_precise_dropped,
            // 第4段で追加： decline理由の内訳（Hostモードでのカバレッジ
            // 切り分け用。ネイティブ側の JitStats に元々ある値）。
            st.decline_never,
            st.decline_not_leader,
            st.decline_cold,
            st.decline_not_ready,
            st.decline_budget,
            // 第5段で追加： ASIDE1 の要再検証の印付け・照合・不一致。
            st.reval_marked,
            st.reval_checked,
            st.reval_mismatch,
            // 第6段で追加： タイマ満期をまたぐための JIT 辞退回数。
            st.decline_timer,
            // 第6段（続き）で追加： 保留中マスク割り込みのための辞退回数。
            st.decline_irq_masked,
        ];
        for (i, v) in vals.iter().enumerate() {
            *out.add(i) = *v;
        }
    }
}

/// 生成コードと共有する入出力バッファのポインタ。
#[no_mangle]
pub extern "C" fn goma_jit_io_ptr() -> *const u64 {
    #[cfg(target_arch = "wasm32")]
    {
        crate::cpu::arm64::jit::host_io_ptr()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::ptr::null()
    }
}

/// mread の値の受け渡し用（ステータスと値の2戻り値を JS 側で組む）。
static mut JIT_MREAD_VALUE: u64 = 0;

/// 生成コードの e.r インポート先。戻り値はステータス
/// （0=成功/1=フォルト/2=エンジンエラー）、値は goma_jit_mread_value で読む。
#[no_mangle]
pub extern "C" fn goma_jit_mread(va: u64, size: u32, unpriv: u32, iss: u64) -> u32 {
    let Some(h) = host() else { return 2 };
    let engine = &mut h.engine;
    let Some(core) = engine.core.as_any().downcast_mut::<Arm64Core>() else {
        return 2;
    };
    let (v, status) = core.jit_mem_read(&mut engine.machine.bus, va, size, unpriv != 0, iss);
    unsafe {
        JIT_MREAD_VALUE = v;
    }
    status
}

#[no_mangle]
pub extern "C" fn goma_jit_mread_value() -> u64 {
    unsafe { JIT_MREAD_VALUE }
}

/// 生成コードの e.w インポート先。戻り値はステータス
/// （0=成功/1=フォルト/2=エンジンエラー/3=コード書き換え→直後で抜ける）。
#[no_mangle]
pub extern "C" fn goma_jit_mwrite(va: u64, size: u32, value: u64, unpriv: u32, iss: u64) -> u32 {
    let Some(h) = host() else { return 2 };
    let engine = &mut h.engine;
    let Some(core) = engine.core.as_any().downcast_mut::<Arm64Core>() else {
        return 2;
    };
    core.jit_mem_write(&mut engine.machine.bus, va, size, value, unpriv != 0, iss)
}

/// 生成コードの e.s インポート先。1 = SPアライメントフォルトを取るべき。
#[no_mangle]
pub extern "C" fn goma_jit_spcheck(sp: u64) -> u32 {
    let Some(h) = host() else { return 0 };
    let engine = &mut h.engine;
    let Some(core) = engine.core.as_any().downcast_mut::<Arm64Core>() else {
        return 0;
    };
    core.jit_sp_check(sp)
}

static mut JIT_SYSREAD_VALUE: u64 = 0;

/// 生成コードの e.y インポート先（MRS）。戻り値はステータス
/// （0=成功/2=エンジンエラー）、値は goma_jit_sysread_value で読む。
#[no_mangle]
pub extern "C" fn goma_jit_sysread(packed: u64, cur_sp: u64, cur_nzcv: u64) -> u32 {
    let Some(h) = host() else { return 2 };
    let engine = &mut h.engine;
    let Some(core) = engine.core.as_any().downcast_mut::<Arm64Core>() else {
        return 2;
    };
    let (v, status) = core.jit_sys_read(packed, cur_sp, cur_nzcv);
    unsafe {
        JIT_SYSREAD_VALUE = v;
    }
    status
}

#[no_mangle]
pub extern "C" fn goma_jit_sysread_value() -> u64 {
    unsafe { JIT_SYSREAD_VALUE }
}

/// 生成コードの e.z インポート先（MSR immediate / PSTATE 書き込み）。
/// 戻り値はステータス（0=成功/2=エンジンエラー）。
#[no_mangle]
pub extern "C" fn goma_jit_syswrite(packed: u64) -> u32 {
    let Some(h) = host() else { return 2 };
    let engine = &mut h.engine;
    let Some(core) = engine.core.as_any().downcast_mut::<Arm64Core>() else {
        return 2;
    };
    core.jit_sys_write_imm(packed)
}
