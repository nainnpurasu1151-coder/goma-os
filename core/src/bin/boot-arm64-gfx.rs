//! ARM64 Linux グラフィカル起動ハーネス（P3 到達点の実測用）。
//!
//! 使い方：
//!   cargo run --release --bin boot-arm64-gfx [-- --image PATH --initrd PATH]
//!
//! - P3 構成（simple-framebuffer + virtio-input）で Alpine Linux を起動する。
//! - UART ログは標準出力と `gfx-boot.log` へ保存する。
//! - 検証は機械的に行う：
//!   1. モジュール読み込みと fbcon / virtio-input のカーネルログ証跡
//!   2. フレームバッファの統計（非ゼロバイト数・相異なるピクセル値数・ハッシュ）
//!   3. キー入力（入力ログ経由）でシェルコマンドを打ち、実行結果が
//!      フレームバッファを変化させること
//! - フレームバッファは PPM でも保存し、目視確認（PNG 化）にも使える。

use std::io::Write;
use std::process::ExitCode;

use goma_core::cpu::SliceOutcome;
use goma_core::engine::Engine;
use goma_core::machine::control::InputEventKind;
use goma_core::virt::{
    build_virt_machine_p3, prepare_linux_boot, FB_BASE, FB_HEIGHT, FB_SIZE, FB_STRIDE, FB_WIDTH,
};

const SLICE: u64 = 1_000_000;
const BOOT_BUDGET: u64 = 900_000_000;
const TYPE_BUDGET: u64 = 600_000_000;

fn fb_stats(engine: &Engine) -> (u64, u64, u64, Vec<u8>) {
    let mut fb = vec![0u8; FB_SIZE as usize];
    engine
        .machine
        .bus
        .ram()
        .read_bytes(FB_BASE, &mut fb)
        .unwrap();
    let nonzero = fb.iter().filter(|&&b| b != 0).count() as u64;
    // 相異なる 32bit ピクセル値の数（サンプリングではなく全数え上げは
    // 重いので、値の集合はソート済みベクタで数える）。
    let mut pixels: Vec<u32> = fb
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    pixels.sort_unstable();
    pixels.dedup();
    // FNV-1a ハッシュ
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in &fb {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (nonzero, pixels.len() as u64, hash, fb)
}

fn save_ppm(path: &str, fb: &[u8]) {
    let mut out = format!("P6\n{FB_WIDTH} {FB_HEIGHT}\n255\n").into_bytes();
    for px in fb.chunks_exact(4) {
        // ゲスト形式 x8r8g8b8（LE）= バイト列 [B, G, R, X]
        out.push(px[2]);
        out.push(px[1]);
        out.push(px[0]);
    }
    std::fs::write(path, out).unwrap();
}

/// 1文字分のキー押下・解放を入力ログへ記録する。
fn type_char(engine: &mut Engine, code: u32, shift: bool) {
    const LEFTSHIFT: u32 = 42;
    if shift {
        engine.record_input(InputEventKind::Key { code: LEFTSHIFT, pressed: true });
    }
    engine.record_input(InputEventKind::Key { code, pressed: true });
    engine.record_input(InputEventKind::Key { code, pressed: false });
    if shift {
        engine.record_input(InputEventKind::Key { code: LEFTSHIFT, pressed: false });
    }
}

fn key_for(ch: char) -> Option<(u32, bool)> {
    let plain = match ch {
        'a' => 30, 'b' => 48, 'c' => 46, 'd' => 32, 'e' => 18, 'f' => 33,
        'g' => 34, 'h' => 35, 'i' => 23, 'j' => 36, 'k' => 37, 'l' => 38,
        'm' => 50, 'n' => 49, 'o' => 24, 'p' => 25, 'q' => 16, 'r' => 19,
        's' => 31, 't' => 20, 'u' => 22, 'v' => 47, 'w' => 17, 'x' => 45,
        'y' => 21, 'z' => 44,
        '1' => 2, '2' => 3, '3' => 4, '4' => 5, '5' => 6, '6' => 7,
        '7' => 8, '8' => 9, '9' => 10, '0' => 11,
        ' ' => 57, '-' => 12, '=' => 13, '/' => 53, '.' => 52, ',' => 51,
        '\n' => 28,
        _ => return shifted(ch),
    };
    Some((plain, false))
}

fn shifted(ch: char) -> Option<(u32, bool)> {
    let code = match ch {
        'A' => 30, 'B' => 48, 'C' => 46, 'D' => 32, 'E' => 18, 'F' => 33,
        'G' => 34, 'H' => 35, 'I' => 23, 'J' => 36, 'K' => 37, 'L' => 38,
        'M' => 50, 'N' => 49, 'O' => 24, 'P' => 25, 'Q' => 16, 'R' => 19,
        'S' => 31, 'T' => 20, 'U' => 22, 'V' => 47, 'W' => 17, 'X' => 45,
        'Y' => 21, 'Z' => 44,
        '_' => 12, '$' => 5, '(' => 10, ')' => 11, '*' => 9, '+' => 13,
        '!' => 2, '"' => 40, ':' => 39, '?' => 53, '>' => 52, '<' => 51,
        _ => return None,
    };
    Some((code, true))
}

fn run_until(
    engine: &mut Engine,
    budget: u64,
    stop: &dyn Fn(&Engine) -> bool,
    log_file: &mut std::fs::File,
    printed: &mut usize,
) -> Result<SliceOutcome, String> {
    let start = engine.machine.clock.now();
    let mut iters = 0u64;
    loop {
        if stop(engine) {
            return Ok(SliceOutcome::SliceExhausted);
        }
        if engine.machine.clock.now() - start >= budget {
            return Ok(SliceOutcome::SliceExhausted);
        }
        match engine.run_slice(SLICE) {
            Ok(o) => {
                if o == SliceOutcome::Halted {
                    return Ok(o);
                }
            }
            Err(e) => return Err(format!("{e:?}")),
        }
        iters += 1;
        if iters % 100 == 0 {
            // 進捗： UART の新規出力をその場で流し、FB の非ゼロ量も出す。
            if engine.output.len() > *printed {
                let new = &engine.output[*printed..];
                print!("{}", String::from_utf8_lossy(new));
                let _ = std::io::stdout().flush();
                let _ = log_file.write_all(new);
                *printed = engine.output.len();
            }
            let (nz, _, _, _) = fb_stats(engine);
            eprintln!(
                "[gfx] progress instructions={} log_bytes={} fb_nonzero={}",
                engine.machine.clock.now(),
                engine.output.len(),
                nz
            );
        }
    }
}

fn log_text(engine: &Engine) -> String {
    String::from_utf8_lossy(&engine.output).into_owned()
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let fixtures = format!("{}/../fixtures", env!("CARGO_MANIFEST_DIR"));
    let arg_path = |flag: &str, default: &str| -> String {
        match args.iter().position(|a| a == flag) {
            Some(i) => args[i + 1].clone(),
            None => format!("{fixtures}/{default}"),
        }
    };
    let image = std::fs::read(arg_path("--image", "Image-6.6.142-virt"))
        .expect("カーネル Image が必要です");
    let initrd = std::fs::read(arg_path("--initrd", "initramfs-p3.cpio.gz"))
        .expect("initramfs-p3 が必要です");
    assert_eq!(&image[56..60], b"ARMd", "Image magic mismatch");

    let (mut machine, mut core) = build_virt_machine_p3();
    prepare_linux_boot(&mut machine, &mut core, &image, &initrd, true).unwrap();
    if std::env::var_os("GOMA_GFX_JIT").is_some() {
        core.jit_enable(goma_core::cpu::arm64::jit::JitMode::Native);
    }
    let mut engine = Engine::new(machine, Box::new(core));
    let mut log_file = std::fs::File::create("gfx-boot.log").expect("gfx-boot.log");
    let mut printed = 0usize;
    let mut drain = |engine: &Engine, printed: &mut usize, log_file: &mut std::fs::File| {
        if engine.output.len() > *printed {
            let new = &engine.output[*printed..];
            print!("{}", String::from_utf8_lossy(new));
            let _ = std::io::stdout().flush();
            let _ = log_file.write_all(new);
            *printed = engine.output.len();
        }
    };

    // ---- フェーズ1: モジュール読み込みまで起動 ----
    // 注意： bootargs の console は tty0 が最後＝ /dev/console は画面側。
    // /init の echo（GOMA_OS_* マーカー）は UART ではなく画面に出る。
    // そのため停止条件は「UART のマーカー」ではなく「simpledrm の fb0
    // 登録＋フレームバッファに描画があること」で判定する。
    let screen_ready = |e: &Engine| {
        log_text(e).contains("GOMA_OS_MODULES_LOADED")
            || (log_text(e).contains("simpledrmdrmfb") && fb_stats(e).0 > 20_000)
    };
    let outcome = run_until(
        &mut engine,
        BOOT_BUDGET,
        &screen_ready,
        &mut log_file,
        &mut printed,
    );
    drain(&engine, &mut printed, &mut log_file);
    if let Err(e) = &outcome {
        eprintln!("[gfx] ERROR during boot: {e}");
        eprintln!("[gfx] core state:\n{}", engine.dump_state());
        return ExitCode::FAILURE;
    }
    if !screen_ready(&engine) {
        eprintln!("[gfx] STALLED: screen not ready within budget");
        eprintln!("[gfx] core state:\n{}", engine.dump_state());
        return ExitCode::FAILURE;
    }
    let log = log_text(&engine);
    eprintln!(
        "[gfx] phase1 done: instructions={} screen_ready={} (markers go to the screen, not UART)",
        engine.machine.clock.now(),
        screen_ready(&engine),
    );
    for needle in [
        "simple-framebuffer",
        "simpledrm",
        "fbcon",
        "Console: switching to colour frame buffer",
        "input: goma-kbd-0",
        "virtio",
    ] {
        eprintln!("[gfx] log contains {needle:?}: {}", log.contains(needle));
    }

    // ---- フェーズ2: シェル起動を待ち、画面を採取 ----
    // GOMA_OS_INIT_REACHED も画面側に出るため、UART では待たない。
    // モジュール読み込み完了（フェーズ1）から少し回せば /init が
    // シェルを exec してプロンプトが描かれる。
    // シェルのプロンプト描画と fbcon の確定のため少し回す。
    let _ = run_until(
        &mut engine,
        100_000_000,
        &|_| false,
        &mut log_file,
        &mut printed,
    );
    drain(&engine, &mut printed, &mut log_file);
    let (nz1, distinct1, hash1, fb1) = fb_stats(&engine);
    save_ppm("fb_before.ppm", &fb1);
    eprintln!(
        "[gfx] FB before typing: nonzero_bytes={nz1} distinct_pixels={distinct1} hash={hash1:#018x} stride={FB_STRIDE}"
    );

    // ---- フェーズ3: キーボードでコマンドを打つ ----
    let cmd = "echo FB_ALIVE_$((6*7))\n";
    for ch in cmd.chars() {
        match key_for(ch) {
            Some((code, shift)) => type_char(&mut engine, code, shift),
            None => {
                eprintln!("[gfx] no key mapping for {ch:?}");
                return ExitCode::FAILURE;
            }
        }
    }
    eprintln!("[gfx] typed command via input log ({} chars)", cmd.len());
    // 画面が変化し、かつ応答が描き切るまで少し回したら止める（全予算を
    // 焼き切らない）。20スライスごとに画面ハッシュを確認する。
    let type_start = engine.machine.clock.now();
    let mut outcome = Ok(SliceOutcome::SliceExhausted);
    let mut slices_since_type = 0u64;
    loop {
        match engine.run_slice(SLICE) {
            Ok(o) => {
                if o == SliceOutcome::Halted {
                    outcome = Ok(o);
                    break;
                }
            }
            Err(e) => {
                outcome = Err(format!("{e:?}"));
                break;
            }
        }
        slices_since_type += 1;
        let elapsed = engine.machine.clock.now() - type_start;
        if elapsed >= TYPE_BUDGET {
            break;
        }
        if slices_since_type % 20 == 0 && elapsed >= 40_000_000 {
            let (_, _, h, _) = fb_stats(&engine);
            if h != hash1 {
                // 変化を検出。描画の残りを流すため 20M 命令だけ追加で回す。
                let _ = run_until(
                    &mut engine,
                    20_000_000,
                    &|_| false,
                    &mut log_file,
                    &mut printed,
                );
                break;
            }
        }
    }
    drain(&engine, &mut printed, &mut log_file);
    if let Err(e) = &outcome {
        eprintln!("[gfx] ERROR after typing: {e}");
        eprintln!("[gfx] core state:\n{}", engine.dump_state());
        return ExitCode::FAILURE;
    }
    let (nz2, distinct2, hash2, fb2) = fb_stats(&engine);
    save_ppm("fb_after.ppm", &fb2);
    eprintln!(
        "[gfx] FB after typing: nonzero_bytes={nz2} distinct_pixels={distinct2} hash={hash2:#018x}"
    );
    eprintln!(
        "[gfx] FB changed by typing: {} (instructions total={})",
        hash1 != hash2,
        engine.machine.clock.now()
    );
    // カーソル点滅だけでもハッシュは変わるため、成功条件には
    // 「打鍵エコーと出力ぶんの描画バイト増加」も要求する。
    if nz1 > 0 && distinct1 > 1 && hash1 != hash2 && nz2 > nz1 + 300 {
        eprintln!("[gfx] RESULT: framebuffer live, typing reached the guest screen");
        return ExitCode::SUCCESS;
    }
    eprintln!("[gfx] RESULT: verification incomplete (see stats above)");
    ExitCode::FAILURE
}
