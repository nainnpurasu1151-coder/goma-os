//! ARM64 Linux 起動ハーネス（P2到達点の実測用）。
//!
//! 使い方：
//!   cargo run --release --bin boot-arm64-linux [-- --shell-test]
//!
//! - fixtures の Image（展開済み）と initramfs を virt マシンへ載せ、
//!   Linux ブートプロトコル（x0 = DTB）で起動する。
//! - UART 出力は標準出力へ流しつつ `boot.log`（カレントディレクトリ）へ保存。
//! - 未実装に当たったら、その内容とコア状態ダンプを表示して止まる。
//!   「起動した」とは、ログに init 到達マーカーが出た場合に限る。
//! - --shell-test： init のシェルへコマンドを注入し、応答を検証する。

use std::io::Write;
use std::process::ExitCode;

use goma_core::cpu::{CpuCore, SliceOutcome};
use goma_core::engine::Engine;
use goma_core::machine::control::InputEventKind;
use goma_core::virt::{build_fdt, build_virt_machine, DTB_ADDR, INITRD_ADDR, RAM_BASE};

const MAX_SLICES: u64 = 200_000;
const SLICE: u64 = 200_000;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let shell_test = args.iter().any(|a| a == "--shell-test");
    let jit = args.iter().any(|a| a == "--jit");
    // バイセクト用： 指定した実行命令数に達するまで JIT を有効化しない
    let jit_after: u64 = match args.iter().position(|a| a == "--jit-after") {
        Some(i) => args[i + 1].parse().unwrap_or(0),
        None => 0,
    };
    let jit = jit || jit_after > 0;
    let fixtures = format!("{}/../fixtures", env!("CARGO_MANIFEST_DIR"));
    let arg_path = |flag: &str, default: &str| -> String {
        match args.iter().position(|a| a == flag) {
            Some(i) => args[i + 1].clone(),
            None => format!("{fixtures}/{default}"),
        }
    };
    let image_path = arg_path("--image", "Image-6.6.134-virt");
    let initrd_path = arg_path("--initrd", "initramfs.cpio.gz");

    let image = std::fs::read(&image_path).expect("カーネル Image が必要です");
    let initrd = std::fs::read(&initrd_path).expect("initramfs が必要です");

    // Image ヘッダの検証（Linux ブートプロトコル）
    assert_eq!(&image[56..60], b"ARMd", "Image magic mismatch");
    let text_offset = u64::from_le_bytes(image[8..16].try_into().unwrap());
    let kernel_addr = RAM_BASE + text_offset;

    let (mut machine, mut core) = build_virt_machine();
    machine
        .bus
        .ram_mut()
        .load_image(kernel_addr, &image)
        .unwrap();
    let initrd_end = INITRD_ADDR + initrd.len() as u64;
    machine
        .bus
        .ram_mut()
        .load_image(INITRD_ADDR, &initrd)
        .unwrap();
    let fdt = build_fdt(INITRD_ADDR, initrd_end);
    machine.bus.ram_mut().load_image(DTB_ADDR, &fdt).unwrap();

    core.reset(kernel_addr).unwrap();
    core.set_reg(0, DTB_ADDR); // x0 = DTB
    core.set_current_sp(RAM_BASE + 256 * 1024 * 1024);
    let mut jit_enabled = false;
    if jit && jit_after == 0 {
        use goma_core::cpu::arm64::jit::JitMode;
        core.jit_enable(JitMode::Native);
        jit_enabled = true;
        eprintln!("[harness] JIT enabled (Native backend)");
    }
    let wall_start = std::time::Instant::now();

    let mut engine = Engine::new(machine, Box::new(core));
    let mut log_file = std::fs::File::create("boot.log").expect("boot.log");
    let mut printed = 0usize;
    let mut total_instructions: u64 = 0;
    let mut shell_injected = false;
    let mut stop_reason = String::new();

    for slice_no in 0..MAX_SLICES {
        let outcome = match engine.run_slice(SLICE) {
            Ok(o) => o,
            Err(e) => {
                stop_reason = format!("ERROR after {total_instructions} instructions: {e:?}");
                break;
            }
        };
        total_instructions += SLICE;
        if jit && !jit_enabled && engine.total_executed >= jit_after {
            use goma_core::cpu::arm64::jit::JitMode;
            use goma_core::cpu::arm64::Arm64Core;
            engine
                .core
                .as_any()
                .downcast_mut::<Arm64Core>()
                .unwrap()
                .jit_enable(JitMode::Native);
            jit_enabled = true;
            eprintln!(
                "[harness] JIT enabled after {} instructions",
                engine.total_executed
            );
        }
        // 新着 UART 出力を表示
        if engine.output.len() > printed {
            let new = &engine.output[printed..];
            print!("{}", String::from_utf8_lossy(new));
            let _ = std::io::stdout().flush();
            let _ = log_file.write_all(new);
            printed = engine.output.len();
        }
        if slice_no % 50 == 0 {
            eprintln!(
                "[harness] slices={slice_no} approx_instructions={total_instructions} outcome={outcome:?} log_bytes={}",
                engine.output.len()
            );
        }
        let log_text = String::from_utf8_lossy(&engine.output).into_owned();
        if log_text.contains("Kernel panic") {
            stop_reason = format!(
                "KERNEL_PANIC at approx {} instructions",
                engine.total_executed
            );
            break;
        }
        if shell_test && !shell_injected && log_text.contains("GOMA_OS_INIT_REACHED") {
            for b in "echo SHELL_ALIVE_$((6*7))\n".bytes() {
                engine.record_input(InputEventKind::UartRx(b));
            }
            shell_injected = true;
            eprintln!("[harness] shell test command injected");
        }
        match outcome {
            SliceOutcome::Halted => {
                stop_reason = "HALTED (PSCI SYSTEM_OFF)".to_string();
                break;
            }
            SliceOutcome::WaitingForInterrupt => {
                if shell_test && shell_injected {
                    // シェル応答待ちの可能性があるので少しだけ様子を見る
                    if log_text.contains("SHELL_ALIVE_42") {
                        stop_reason = "SHELL_TEST_PASSED".to_string();
                        break;
                    }
                    continue;
                }
                stop_reason =
                    "WAITING_FOR_INTERRUPT (idle — init reached if the log shows it)".to_string();
                break;
            }
            SliceOutcome::SliceExhausted => continue,
        }
    }

    let wall_secs = wall_start.elapsed().as_secs_f64();
    let log_text = String::from_utf8_lossy(&engine.output).into_owned();
    eprintln!("[harness] stop: {stop_reason}");
    eprintln!(
        "[harness] approx_instructions={total_instructions} log_bytes={}",
        engine.output.len()
    );
    eprintln!(
        "[harness] executed={} wall={:.2}s speed={:.2}M insns/s",
        engine.total_executed,
        wall_secs,
        engine.total_executed as f64 / wall_secs / 1e6
    );
    if jit {
        use goma_core::cpu::arm64::Arm64Core;
        let core = engine
            .core
            .as_any()
            .downcast_mut::<Arm64Core>()
            .unwrap();
        if let Some(st) = core.jit_stats() {
            eprintln!(
                "[harness] JIT stats: formed={} form_failed={} runs={} jit_insns={} ({:.1}% of executed) declined={} invalidations={} mem_faults={}",
                st.formed,
                st.form_failed,
                st.runs,
                st.insns_executed,
                st.insns_executed as f64 * 100.0 / engine.total_executed.max(1) as f64,
                st.declined,
                st.invalidations,
                st.mem_faults
            );
        }
    }
    if log_text.contains("GOMA_OS_INIT_REACHED") {
        eprintln!("[harness] INIT REACHED: /init ran (marker found in UART log)");
    }
    if log_text.contains("SHELL_ALIVE_42") {
        eprintln!("[harness] SHELL ALIVE: interactive shell responded correctly");
    }
    if stop_reason.starts_with("ERROR") {
        eprintln!("[harness] core state at failure:\n{}", engine.dump_state());
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
