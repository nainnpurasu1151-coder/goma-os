//! JIT vs インタプリタのロックステップ差分スキャン（デバッグ用）。
//!
//! 現行フィクスチャ（Image-6.6.142-virt／initramfs-p3.cpio.gz）で Linux を
//! 起動し、JIT エンジンとインタプリタエンジンを `--from` まで同じ
//! 1M 命令スライスで進めた後、`--step` 刻みで交互に進め、各刻みで
//! CPU 状態ダンプと RAM ハッシュを比較する。最初にずれた刻みで止まり、
//! その刻みの相違内容（CPU 状態の差分行・RAM の最初の相違アドレス・
//! 相違バイト数）を出す。diffboot の二分探索で絞った窓の中で、最初に
//! ずれる命令を特定するための切り分け用。
//!
//! 使い方: cargo run --release --bin diffscan [-- --from 86410156 --to 86412109 --step 100]
//!          [--gfx] を付けると P3 構成（framebuffer＋virtio-input 付き FDT）
//!          になる。既定は diffboot と同じ非 gfx 構成。
//!
//! 留保（観測の摂動）： スキャン刻みが run_slice の予算になるため、
//! 刻みが小さいほど JIT のチェーン形成と Engine の IRQ ポーリング粒度が
//! 変わる。100 命令刻みでは過去の実績で分岐は再現したが、DIVERGED と
//! 出た結果は結論として有効で、IDENTICAL と出た場合は「この刻みでは
//! 再現しなかった」に留まる。刻みは CHAIN_MAX_INSNS=1024 未満にしない
//! こと（チェーンが起きなくなる）。
//!
//! 比較は FNV-1a 64 の RAM ハッシュ（diffboot と同一の計算）と
//! dump_state() の行差分で行い、相違が見つかった刻みでのみ RAM 全体を
//! バイト比較する。

use std::process::ExitCode;

use goma_core::cpu::arm64::jit::JitMode;
use goma_core::cpu::SliceOutcome;
use goma_core::engine::Engine;
use goma_core::virt::{
    build_virt_machine, build_virt_machine_p3, prepare_linux_boot, RAM_BASE, RAM_SIZE,
};

fn run_to(engine: &mut Engine, target: u64) {
    loop {
        let now = engine.total_executed;
        if now >= target {
            break;
        }
        let budget = (target - now).min(1_000_000);
        match engine.run_slice(budget).unwrap() {
            SliceOutcome::Halted => panic!("guest halted at {}", engine.total_executed),
            _ => {}
        }
    }
}

fn fresh_engine(image: &[u8], initrd: &[u8], jit: bool, gfx: bool) -> Engine {
    let (mut machine, mut core) = if gfx {
        build_virt_machine_p3()
    } else {
        build_virt_machine()
    };
    prepare_linux_boot(&mut machine, &mut core, image, initrd, gfx).unwrap();
    if jit {
        core.jit_enable(JitMode::Native);
    }
    Engine::new(machine, Box::new(core))
}

fn ram_hash(engine: &Engine) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut buf = vec![0u8; 1 << 20];
    let mut addr = RAM_BASE;
    while addr < RAM_BASE + RAM_SIZE as u64 {
        let n = ((RAM_BASE + RAM_SIZE as u64 - addr) as usize).min(buf.len());
        engine.machine.bus.ram().read_bytes(addr, &mut buf[..n]).unwrap();
        for &b in &buf[..n] {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
        addr += n as u64;
    }
    hash
}

fn ram_bytes(engine: &Engine) -> Vec<u8> {
    let ram = engine.machine.bus.ram();
    let size = ram.size();
    let mut out = vec![0u8; size];
    ram.read_bytes(ram.base(), &mut out).unwrap();
    out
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
    let from = parse_u64_flag(&args, "--from").expect("--from <n> is required");
    let to = parse_u64_flag(&args, "--to").expect("--to <n> is required");
    let step = parse_u64_flag(&args, "--step").unwrap_or(100);
    let gfx = args.iter().any(|a| a == "--gfx");
    assert!(to > from, "--to must be > --from");
    assert!(step > 0, "--step must be > 0");
    assert!(step < 1024, "--step must be < 1024 (CHAIN_MAX_INSNS)");

    let fixtures = format!("{}/../fixtures", env!("CARGO_MANIFEST_DIR"));
    let image = std::fs::read(format!("{fixtures}/Image-6.6.142-virt")).unwrap();
    let initrd = std::fs::read(format!("{fixtures}/initramfs-p3.cpio.gz")).unwrap();

    let wall_start = std::time::Instant::now();
    let mut a = fresh_engine(&image, &initrd, true, gfx); // JIT
    let mut b = fresh_engine(&image, &initrd, false, gfx); // interpreter
    run_to(&mut a, from);
    run_to(&mut b, from);
    println!(
        "[diffscan] both at {from} in {:.1}s (jit ram_hash={:#018x} int ram_hash={:#018x})",
        wall_start.elapsed().as_secs_f64(),
        ram_hash(&a),
        ram_hash(&b)
    );
    let dump_a0 = a.dump_state();
    let dump_b0 = b.dump_state();
    let d0 = state_diff_lines(&dump_a0, &dump_b0);
    if !d0.is_empty() || ram_hash(&a) != ram_hash(&b) {
        println!("[diffscan] WARNING: already diverged at --from {from}");
        for line in d0.iter().take(12) {
            println!("[diffscan]   {line}");
        }
        println!("[diffscan] RESULT: DIVERGED at --from");
        return ExitCode::SUCCESS;
    }
    println!("[diffscan] {from}: IDENTICAL (cpu state + RAM match)");

    let mut target = from;
    loop {
        target += step;
        if target > to {
            target = to;
        }
        run_to(&mut a, target);
        run_to(&mut b, target);
        let dump_a = a.dump_state();
        let dump_b = b.dump_state();
        let state_diffs = state_diff_lines(&dump_a, &dump_b);
        let hash_a = ram_hash(&a);
        let hash_b = ram_hash(&b);
        if state_diffs.is_empty() && hash_a == hash_b {
            if target >= to {
                break;
            }
            continue;
        }
        println!("[diffscan] {target}: DIVERGED");
        if !state_diffs.is_empty() {
            println!("[diffscan] cpu state differing lines: {}", state_diffs.len());
            for line in state_diffs.iter().take(12) {
                println!("[diffscan]   {line}");
            }
        } else {
            println!("[diffscan] cpu state identical, RAM differs");
        }
        println!("[diffscan] ram_hash jit={hash_a:#018x} int={hash_b:#018x}");
        let ram_a = ram_bytes(&a);
        let ram_b = ram_bytes(&b);
        let (diff_count, first_addrs, diff_pages) = ram_diff_summary(&ram_a, &ram_b);
        println!("[diffscan] ram differing bytes: {diff_count}");
        for (addr, x, y) in &first_addrs {
            println!("[diffscan] first diff at {addr:#x}: jit={x:#04x} int={y:#04x}");
        }
        println!("[diffscan] differing 4K pages (first 20): {diff_pages:#x?}");
        println!("[diffscan] --- JIT cpu state ---");
        print!("{dump_a}");
        println!("[diffscan] --- INT cpu state ---");
        print!("{dump_b}");
        println!(
            "[diffscan] first diverging step: ({}, {target}] (step={step})",
            target - step
        );
        println!("[diffscan] RESULT: DIVERGED");
        return ExitCode::SUCCESS;
    }
    println!("[diffscan] RESULT: IDENTICAL up to {to} (step={step})");
    ExitCode::SUCCESS
}
