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
use std::time::Instant;

use goma_core::cpu::arm64::jit::JitMode;
use goma_core::cpu::{CpuCore, SliceOutcome};
use goma_core::engine::Engine;
use goma_core::machine::control::InputEventKind;
use goma_core::persist::{boot_id, encode_persist};
use goma_core::virt::{
    build_virt_machine_p3, prepare_linux_boot, FB_BASE, FB_HEIGHT, FB_SIZE, FB_STRIDE, FB_WIDTH,
    RAM_BASE,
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

/// シェルへ `echo FB_ALIVE_$((6*7))` を打ち、画面が変化するまで回す。
/// 戻り値は（画面ハッシュ、非ゼロバイト数、フレームバッファ）。
/// `printed` はこのエンジン専用の UART 排出位置（複数エンジンで共有しないこと）。
fn type_command_and_run(
    engine: &mut Engine,
    hash_before: u64,
    log_file: &mut std::fs::File,
    printed: &mut usize,
) -> Result<(u64, u64, Vec<u8>), String> {
    let cmd = "echo FB_ALIVE_$((6*7))\n";
    for ch in cmd.chars() {
        match key_for(ch) {
            Some((code, shift)) => type_char(engine, code, shift),
            None => return Err(format!("no key mapping for {ch:?}")),
        }
    }
    let type_start = engine.machine.clock.now();
    let mut slices_since_type = 0u64;
    loop {
        match engine.run_slice(SLICE) {
            Ok(o) => {
                if o == SliceOutcome::Halted {
                    break;
                }
            }
            Err(e) => return Err(format!("{e:?}")),
        }
        slices_since_type += 1;
        let elapsed = engine.machine.clock.now() - type_start;
        if elapsed >= TYPE_BUDGET {
            break;
        }
        if slices_since_type % 20 == 0 && elapsed >= 40_000_000 {
            let (_, _, h, _) = fb_stats(engine);
            if h != hash_before {
                let _ = run_until(engine, 20_000_000, &|_| false, log_file, printed);
                break;
            }
        }
    }
    if engine.output.len() > *printed {
        let new = &engine.output[*printed..];
        print!("{}", String::from_utf8_lossy(new));
        let _ = std::io::stdout().flush();
        let _ = log_file.write_all(new);
        *printed = engine.output.len();
    }
    let (nz, _, hash, fb) = fb_stats(engine);
    Ok((hash, nz, fb))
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
    // --snapshot-test: 画面準備後にスナップショットを保存し、ブランク起動した
    // 別エンジンへ復元して、両方で同じコマンドを打って一致を検証する。
    let snapshot_test = args.iter().any(|a| a == "--snapshot-test");
    let snap_file = arg_path("--snapshot-file", "snapshot-test.bin");

    let (mut machine, mut core) = build_virt_machine_p3();
    prepare_linux_boot(&mut machine, &mut core, &image, &initrd, true).unwrap();
    if snapshot_test || std::env::var_os("GOMA_GFX_JIT").is_some() {
        // スナップショット検証はブラウザと同じ JIT 経路で行う。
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
    if snapshot_test {
        return snapshot_test_main(
            &mut engine,
            nz1,
            distinct1,
            hash1,
            &image,
            &initrd,
            &snap_file,
            &mut log_file,
            &mut printed,
        );
    }
    let (hash2, nz2, fb2) = match type_command_and_run(&mut engine, hash1, &mut log_file, &mut printed) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[gfx] ERROR after typing: {e}");
            eprintln!("[gfx] core state:\n{}", engine.dump_state());
            return ExitCode::FAILURE;
        }
    };
    save_ppm("fb_after.ppm", &fb2);
    eprintln!(
        "[gfx] FB after typing: nonzero_bytes={nz2} hash={hash2:#018x}"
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

/// `--snapshot-test` の本体。画面準備済みのエンジンからスナップショットを
/// 保存し、ブランク起動した別エンジンへ復元して、両方で同じコマンドを打ち、
/// 画面と UART 出力が「保存直後の続き」と一致することを検証する。
/// 成功条件： 復元直後の cycle・画面ハッシュが保存時と一致し、両エンジン
/// とも打鍵で画面が変化し（非ゼロバイトが 300 超増加）、復元後 UART が
/// 中断なし実行の同区間と一致し、両画面の相違バイトがカーソル点滅の
/// 許容範囲（4096 バイト未満）であること。
#[allow(clippy::too_many_arguments)]
fn snapshot_test_main(
    engine: &mut Engine,
    nz1: u64,
    distinct1: u64,
    hash1: u64,
    image: &[u8],
    initrd: &[u8],
    snap_file: &str,
    log_file: &mut std::fs::File,
    printed: &mut usize,
) -> ExitCode {
    // ---- 保存 ----
    let snap_cycle = engine.machine.clock.now();
    let snap_uart_len = engine.output.len();
    let t_save = Instant::now();
    let snap_bytes = engine.snapshot_bytes();
    let save_secs = t_save.elapsed().as_secs_f64();
    if let Err(e) = std::fs::write(snap_file, &snap_bytes) {
        eprintln!("[snap] ERROR writing {snap_file}: {e}");
        return ExitCode::FAILURE;
    }
    let snap = engine.snapshot();
    let nonzero_pages = snap
        .ram
        .chunks_exact(4096)
        .filter(|p| p.iter().any(|&b| b != 0))
        .count();
    let blob = encode_persist(&snap, boot_id(image, initrd));
    eprintln!(
        "[snap] saved cycle={snap_cycle} raw_bytes={} envelope_bytes={} nonzero_pages={} save_wall={save_secs:.2}s fb_hash={hash1:#018x} fb_nonzero={nz1}",
        snap_bytes.len(),
        blob.len(),
        nonzero_pages,
    );

    // ---- 復元（ブランク起動＝カーネル／initramfs を載せない） ----
    let (mut machine2, mut core2) = build_virt_machine_p3();
    core2.jit_enable(JitMode::Native);
    if let Err(e) = core2.reset(RAM_BASE) {
        eprintln!("[snap] ERROR blank reset: {e:?}");
        return ExitCode::FAILURE;
    }
    let mut eng2 = Engine::new(machine2, Box::new(core2));
    let t_restore = Instant::now();
    if let Err(e) = eng2.restore_bytes(&snap_bytes) {
        eprintln!("[snap] ERROR restore: {e:?}");
        return ExitCode::FAILURE;
    }
    let restore_secs = t_restore.elapsed().as_secs_f64();
    let (rnz, _, rhash, _) = fb_stats(&eng2);
    eprintln!(
        "[snap] restored cycle={} restore_wall={restore_secs:.3}s fb_hash={rhash:#018x} fb_nonzero={rnz} cycle_match={} fb_match={}",
        eng2.machine.clock.now(),
        eng2.machine.clock.now() == snap_cycle,
        rhash == hash1,
    );
    if eng2.machine.clock.now() != snap_cycle || rhash != hash1 {
        eprintln!("[snap] RESULT: restore state mismatch");
        return ExitCode::FAILURE;
    }

    // ---- 両エンジンで同じコマンドを打つ ----
    let mut printed2 = 0usize;
    let (hash_c, nz_c, fb_c) = match type_command_and_run(engine, hash1, log_file, printed) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[snap] ERROR control typing: {e}");
            return ExitCode::FAILURE;
        }
    };
    let (hash_r, nz_r, fb_r) = match type_command_and_run(&mut eng2, rhash, log_file, &mut printed2)
    {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[snap] ERROR restored typing: {e}");
            return ExitCode::FAILURE;
        }
    };
    save_ppm("fb_after.ppm", &fb_c);
    save_ppm("fb_restored.ppm", &fb_r);
    let uart_control = engine.output[snap_uart_len..].to_vec();
    let uart_restored = eng2.output.clone();
    let fb_diff_bytes = fb_c
        .iter()
        .zip(fb_r.iter())
        .filter(|(a, b)| a != b)
        .count();
    eprintln!(
        "[snap] control: hash={hash_c:#018x} nz={nz_c} uart_post={} bytes",
        uart_control.len()
    );
    eprintln!(
        "[snap] restored: hash={hash_r:#018x} nz={nz_r} uart_post={} bytes",
        uart_restored.len()
    );
    eprintln!("[snap] fb differing bytes between control and restored: {fb_diff_bytes}");
    eprintln!("[snap] uart post-snapshot identical: {}", uart_control == uart_restored);
    let ok = nz1 > 0
        && distinct1 > 1
        && hash_c != hash1
        && hash_r != rhash
        && nz_c > nz1 + 300
        && nz_r > rnz + 300
        && uart_control == uart_restored
        && fb_diff_bytes < 4096;
    if ok {
        eprintln!("[snap] RESULT: snapshot save/restore/continue verified");
        ExitCode::SUCCESS
    } else {
        eprintln!("[snap] RESULT: verification incomplete (see stats above)");
        ExitCode::FAILURE
    }
}
