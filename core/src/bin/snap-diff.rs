//! スナップショット復元後の分岐箇所の特定用バイナリ（デバッグ用）。
//!
//! Linux を 150M 命令まで起動し、スナップショットを取ってブランク起動した
//! 別エンジンへ復元し、両方を +10M 命令続行して RAM をバイト単位で比較する。
//! 違うバイトの総数、最初に違うアドレス（最大20件）、違う 4KB ページ
//! （最大20件）を出す。UART は保存時点以降の接尾辞で比較する。
//!
//! --scan <end> [--from <n>] [--step <n>]:
//!   150M の復元点から両エンジンを step 刻みで進め、各刻みで CPU 状態
//!   ダンプと RAM 全体を比較する。最初にずれた刻みで止まり、その刻みの
//!   相違内容（CPU 状態の差分行・RAM の最初の相違アドレス・相違バイト数）
//!   を出す。分岐が始まる命令を狭めるための切り分け用。
//!
//! 使い方: cargo run --release --bin snap-diff [-- --scan 170000000]
//!          cargo run --release --bin snap-diff [-- --scan 170000000 --step 100000]

use std::process::ExitCode;

use goma_core::cpu::arm64::jit::JitMode;
use goma_core::cpu::{CpuCore, SliceOutcome};
use goma_core::engine::Engine;
use goma_core::virt::{build_virt_machine_p3, prepare_linux_boot, RAM_BASE};

const SNAP_AT: u64 = 150_000_000;
const CONTINUE_DEFAULT: u64 = 10_000_000;

fn run_to(engine: &mut Engine, target: u64) {
    loop {
        let now = engine.machine.clock.now();
        if now >= target {
            break;
        }
        let budget = (target - now).min(1_000_000);
        match engine.run_slice(budget).unwrap() {
            SliceOutcome::Halted => panic!("guest halted at {}", engine.machine.clock.now()),
            _ => {}
        }
    }
}

fn ram_bytes(engine: &Engine) -> Vec<u8> {
    let ram = engine.machine.bus.ram();
    let size = ram.size();
    let mut out = vec![0u8; size];
    ram.read_bytes(ram.base(), &mut out).unwrap();
    out
}

fn fresh_engine(image: &[u8], initrd: &[u8]) -> Engine {
    fresh_engine_mode(image, initrd, true)
}

fn fresh_engine_mode(image: &[u8], initrd: &[u8], jit: bool) -> Engine {
    let (mut machine, mut core) = build_virt_machine_p3();
    prepare_linux_boot(&mut machine, &mut core, image, initrd, true).unwrap();
    if jit {
        core.jit_enable(JitMode::Native);
    }
    Engine::new(machine, Box::new(core))
}

fn ram_diff_summary(ram_a: &[u8], ram_b: &[u8]) -> (usize, Vec<(u64, u8, u8)>, Vec<u64>) {
    let mut diff_count = 0usize;
    let mut first_addrs: Vec<(u64, u8, u8)> = Vec::new();
    let mut diff_pages: Vec<u64> = Vec::new();
    let mut cur_page: Option<u64> = None;
    for (i, (x, y)) in ram_a.iter().zip(ram_b.iter()).enumerate() {
        if x != y {
            diff_count += 1;
            if first_addrs.len() < 20 {
                first_addrs.push((RAM_BASE + i as u64, *x, *y));
            }
            let page = (RAM_BASE + i as u64) & !0xfff;
            if cur_page != Some(page) {
                cur_page = Some(page);
                if diff_pages.len() < 20 {
                    diff_pages.push(page);
                }
            }
        }
    }
    (diff_count, first_addrs, diff_pages)
}

/// ダンプ文字列の差分行を出す（同じ行数・同じ順序である前提）。
/// 行数が違う場合は先頭にその旨を入れる。
fn state_diff_lines(a: &str, b: &str) -> Vec<String> {
    let la: Vec<&str> = a.lines().collect();
    let lb: Vec<&str> = b.lines().collect();
    let mut out = Vec::new();
    if la.len() != lb.len() {
        out.push(format!("dump line count differs: A={} B={}", la.len(), lb.len()));
    }
    for (i, (x, y)) in la.iter().zip(lb.iter()).enumerate() {
        if x != y {
            out.push(format!("line {i}: A: {x} | B: {y}"));
        }
    }
    out
}

fn parse_u64_flag(args: &[String], name: &str) -> Option<u64> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse().ok())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let cont = args
        .iter()
        .position(|a| a == "--continue")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(CONTINUE_DEFAULT);
    let fixtures = format!("{}/../fixtures", env!("CARGO_MANIFEST_DIR"));
    let image = std::fs::read(format!("{fixtures}/Image-6.6.142-virt")).expect("kernel");
    let initrd = std::fs::read(format!("{fixtures}/initramfs-p3.cpio.gz")).expect("initrd");

    // --control: スナップショットを使わず、2台の新規エンジンを
    // 同じ条件で起動して比較する（エンジン自体の非決定性の対照実験）。
    let control = args.iter().any(|a| a == "--control");
    // --no-jit: インタプリタのみで実行する（JITキャッシュの温かさが
    // 分岐の原因かを切り分ける対照実験用）。
    let use_jit = !args.iter().any(|a| a == "--no-jit");
    if control {
        println!("[diff] CONTROL: two fresh engines, no snapshot");
        let mut a = fresh_engine_mode(&image, &initrd, use_jit);
        run_to(&mut a, SNAP_AT + cont);
        let mut b = fresh_engine_mode(&image, &initrd, use_jit);
        run_to(&mut b, SNAP_AT + cont);
        let ram_a = ram_bytes(&a);
        let ram_b = ram_bytes(&b);
        let diff_count = ram_a.iter().zip(ram_b.iter()).filter(|(x, y)| x != y).count();
        println!("[diff] control ram differing bytes: {diff_count}");
        println!(
            "[diff] control uart len A={} B={} equal={}",
            a.output.len(),
            b.output.len(),
            a.output == b.output
        );
        println!(
            "[diff] RESULT: {}",
            if diff_count == 0 && a.output == b.output {
                "IDENTICAL"
            } else {
                "DIVERGED"
            }
        );
        return ExitCode::SUCCESS;
    }
    let mut a = fresh_engine_mode(&image, &initrd, use_jit);
    run_to(&mut a, SNAP_AT);
    let uart_at_snap = a.output.len();
    println!("[diff] A at {} uart_len={}", a.machine.clock.now(), uart_at_snap);
    let bytes = a.snapshot_bytes();
    println!("[diff] snapshot bytes={}", bytes.len());

    // ブランク起動（wasm の goma_boot_blank と同じ手順）して復元する。
    let (machine2, mut core2) = build_virt_machine_p3();
    core2.reset(RAM_BASE).unwrap();
    if use_jit {
        core2.jit_enable(JitMode::Native);
    }
    let mut b = Engine::new(machine2, Box::new(core2));
    b.restore_bytes(&bytes).unwrap();
    println!(
        "[diff] B restored at {} uart_len={}",
        b.machine.clock.now(),
        b.output.len()
    );
    let ram_a0 = ram_bytes(&a);
    let ram_b0 = ram_bytes(&b);
    let diff0 = ram_a0.iter().zip(ram_b0.iter()).filter(|(x, y)| x != y).count();
    println!("[diff] ram differing bytes at restore point: {diff0}");

    // --scan: 復元点から step 刻みで両エンジンを進め、各刻みで
    // CPU 状態ダンプと RAM 全体を比較する。最初にずれた刻みで止まる。
    // --cpu-only: CPU 状態だけを毎刻み比較する（RAM 読み取りが重い
    // ため、細かい刻みでの切り分け用。RAM は分岐検出時のみ要約する）。
    if let Some(scan_end) = parse_u64_flag(&args, "--scan") {
        let scan_from = parse_u64_flag(&args, "--from").unwrap_or(SNAP_AT);
        let step = parse_u64_flag(&args, "--step").unwrap_or(1_000_000);
        let cpu_only = args.iter().any(|a| a == "--cpu-only");
        assert!(scan_from >= SNAP_AT, "--from must be >= snapshot point {SNAP_AT}");
        assert!(scan_end > scan_from, "--scan end must be > --from");
        assert!(step > 0, "--step must be > 0");
        run_to(&mut a, scan_from);
        run_to(&mut b, scan_from);
        let mut target = scan_from;
        loop {
            target += step;
            if target > scan_end {
                target = scan_end;
            }
            run_to(&mut a, target);
            run_to(&mut b, target);
            let dump_a = a.dump_state();
            let dump_b = b.dump_state();
            let state_diffs = state_diff_lines(&dump_a, &dump_b);
            if state_diffs.is_empty() && !cpu_only {
                let ram_a = ram_bytes(&a);
                let ram_b = ram_bytes(&b);
                if ram_a == ram_b {
                    println!("[scan] {target}: IDENTICAL (cpu state + RAM match)");
                } else {
                    let (diff_count, first_addrs, diff_pages) = ram_diff_summary(&ram_a, &ram_b);
                    println!("[scan] {target}: DIVERGED (RAM only)");
                    println!("[scan] ram differing bytes: {diff_count}");
                    for (addr, x, y) in &first_addrs {
                        println!("[scan] first diff at {addr:#x}: A={x:#04x} B={y:#04x}");
                    }
                    println!("[scan] differing 4K pages (first 20): {diff_pages:#x?}");
                    println!("[scan] first diverging step: ({}, {target}] (step={step})", target - step);
                    println!("[scan] RESULT: DIVERGED");
                    return ExitCode::SUCCESS;
                }
            } else if state_diffs.is_empty() {
                println!("[scan] {target}: IDENTICAL (cpu state match, RAM not compared)");
            } else {
                println!("[scan] {target}: DIVERGED");
                println!("[scan] cpu state differing lines: {}", state_diffs.len());
                for line in state_diffs.iter().take(12) {
                    println!("[scan]   {line}");
                }
                println!("[scan] --- A cpu state ---");
                print!("{dump_a}");
                println!("[scan] --- B cpu state ---");
                print!("{dump_b}");
                let ram_a = ram_bytes(&a);
                let ram_b = ram_bytes(&b);
                if ram_a == ram_b {
                    println!("[scan] ram identical at this step");
                } else {
                    let (diff_count, first_addrs, diff_pages) = ram_diff_summary(&ram_a, &ram_b);
                    println!("[scan] ram differing bytes: {diff_count}");
                    for (addr, x, y) in &first_addrs {
                        println!("[scan] first diff at {addr:#x}: A={x:#04x} B={y:#04x}");
                    }
                    println!("[scan] differing 4K pages (first 20): {diff_pages:#x?}");
                }
                println!("[scan] first diverging step: ({}, {target}] (step={step})", target - step);
                println!("[scan] RESULT: DIVERGED");
                return ExitCode::SUCCESS;
            }
            if target >= scan_end {
                break;
            }
        }
        println!("[scan] RESULT: IDENTICAL up to {scan_end}");
        return ExitCode::SUCCESS;
    }

    run_to(&mut a, SNAP_AT + cont);
    run_to(&mut b, SNAP_AT + cont);
    println!(
        "[diff] both at {} / {}",
        a.machine.clock.now(),
        b.machine.clock.now()
    );

    // UART は保存時点以降の接尾辞で比較する（B のログは復元で空に戻る仕様）。
    let suffix_a = &a.output[uart_at_snap..];
    let suffix_b = &b.output[..];
    println!(
        "[diff] uart suffix len A={} B={} equal={}",
        suffix_a.len(),
        suffix_b.len(),
        suffix_a == suffix_b
    );
    if suffix_a != suffix_b {
        let n = suffix_a.len().min(suffix_b.len());
        let first = (0..n).find(|&i| suffix_a[i] != suffix_b[i]);
        println!("[diff] uart first differing byte at offset {first:?}");
        println!(
            "[diff] uart A tail: {:?}",
            String::from_utf8_lossy(&suffix_a[suffix_a.len().saturating_sub(300)..])
        );
        println!(
            "[diff] uart B tail: {:?}",
            String::from_utf8_lossy(&suffix_b[suffix_b.len().saturating_sub(300)..])
        );
    }

    // RAM をバイト単位で比較する。
    println!("[diff] A clock={} cycles_line={:?}", a.machine.clock.now(), a.dump_state().lines().find(|l| l.contains("cycles=")));
    println!("[diff] B clock={} cycles_line={:?}", b.machine.clock.now(), b.dump_state().lines().find(|l| l.contains("cycles=")));
    let ram_a = ram_bytes(&a);
    let ram_b = ram_bytes(&b);
    let mut diff_count = 0usize;
    let mut first_addrs: Vec<(u64, u8, u8)> = Vec::new();
    let mut diff_pages: Vec<u64> = Vec::new();
    let mut cur_page: Option<u64> = None;
    for (i, (x, y)) in ram_a.iter().zip(ram_b.iter()).enumerate() {
        if x != y {
            diff_count += 1;
            if first_addrs.len() < 20 {
                first_addrs.push((RAM_BASE + i as u64, *x, *y));
            }
            let page = (RAM_BASE + i as u64) & !0xfff;
            if cur_page != Some(page) {
                cur_page = Some(page);
                if diff_pages.len() < 20 {
                    diff_pages.push(page);
                }
            }
        }
    }
    println!("[diff] ram differing bytes after +{cont}: {diff_count}");
    for (addr, x, y) in &first_addrs {
        println!("[diff] first diff at {addr:#x}: A={x:#04x} B={y:#04x}");
    }
    println!("[diff] differing 4K pages (first 20): {diff_pages:#x?}");
    println!(
        "[diff] RESULT: {}",
        if diff_count == 0 && suffix_a == suffix_b {
            "IDENTICAL"
        } else {
            "DIVERGED"
        }
    );
    ExitCode::SUCCESS
}
