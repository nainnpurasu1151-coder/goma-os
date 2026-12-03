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
use crate::virt::{build_virt_machine_p3, prepare_linux_boot, FB_BASE, FB_HEIGHT, FB_SIZE, FB_WIDTH};

struct HostState {
    engine: Engine,
    /// present 用の RGBA バッファ（ホストがポインタ経由で読む）。
    fb_rgba: Vec<u8>,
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
    #[allow(static_mut_refs)]
    unsafe {
        HOST = Some(HostState {
            engine,
            fb_rgba: vec![0u8; (FB_WIDTH * FB_HEIGHT * 4) as usize],
        });
    }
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
