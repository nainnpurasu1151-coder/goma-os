//! ARM64 プロファイル計測ハーネス（設計書 §8 速度戦略の実測用）。
//!
//! 使い方：
//!   cargo run --release --bin profile-arm64 [-- --cap 700000000]
//!
//! P2 構成（UARTコンソール）で Linux を起動し、命令クラス分布・
//! Decoded バリアント分布・基本ブロック統計を集計して表示する。
//! JIT の翻訳範囲を推測で決めないための実測データ取得が目的。

use std::cell::RefCell;
use std::process::ExitCode;
use std::rc::Rc;
use std::time::Instant;

use goma_core::cpu::arm64::{prof_class, ProfData, VARIANT_NAMES};
use goma_core::cpu::SliceOutcome;
use goma_core::engine::Engine;
use goma_core::virt::{build_virt_machine, DTB_ADDR, INITRD_ADDR, RAM_BASE};
use goma_core::cpu::CpuCore;

const SLICE: u64 = 100_000;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let cap: u64 = match args.iter().position(|a| a == "--cap") {
        Some(i) => args[i + 1].parse().unwrap_or(700_000_000),
        None => 700_000_000,
    };
    let fixtures = format!("{}/../fixtures", env!("CARGO_MANIFEST_DIR"));
    let image = std::fs::read(format!("{fixtures}/Image-6.6.134-virt")).expect("kernel Image");
    let initrd = std::fs::read(format!("{fixtures}/initramfs.cpio.gz")).expect("initramfs");
    let text_offset = u64::from_le_bytes(image[8..16].try_into().unwrap());
    let kernel_addr = RAM_BASE + text_offset;

    let (mut machine, mut core) = build_virt_machine();
    machine.bus.ram_mut().load_image(kernel_addr, &image).unwrap();
    let initrd_end = INITRD_ADDR + initrd.len() as u64;
    machine.bus.ram_mut().load_image(INITRD_ADDR, &initrd).unwrap();
    let fdt = goma_core::virt::build_fdt(INITRD_ADDR, initrd_end);
    machine.bus.ram_mut().load_image(DTB_ADDR, &fdt).unwrap();
    core.reset(kernel_addr).unwrap();
    core.set_reg(0, DTB_ADDR);
    core.set_current_sp(RAM_BASE + 256 * 1024 * 1024);

    let prof = Rc::new(RefCell::new(ProfData::default()));
    core.prof = Some(Rc::clone(&prof));
    let mut engine = Engine::new(machine, Box::new(core));

    let started = Instant::now();
    let mut total: u64 = 0;
    let mut init_at: Option<u64> = None;
    let mut stop = String::new();
    loop {
        if total >= cap {
            stop = format!("cap {cap} reached");
            break;
        }
        match engine.run_slice(SLICE) {
            Ok(SliceOutcome::SliceExhausted) => {
                total += SLICE;
            }
            Ok(o) => {
                stop = format!("outcome {o:?} at ~{total}");
                break;
            }
            Err(e) => {
                stop = format!("ERROR at ~{total}: {e:?}");
                break;
            }
        }
        if init_at.is_none()
            && String::from_utf8_lossy(&engine.output).contains("GOMA_OS_INIT_REACHED")
        {
            init_at = Some(total);
            // init 到達後も少し回してユーザ空間側の分布も含める
            if total > init_at.unwrap() + 30_000_000 {
                stop = "init + 30M instructions".into();
                break;
            }
        }
    }
    let wall = started.elapsed().as_secs_f64();
    let p = prof.borrow();
    println!("=== profile-arm64 ===");
    println!("stop: {stop}");
    println!("init reached at (approx, slice granularity): {init_at:?}");
    println!(
        "profiled instructions: {} (wall {:.1}s, {:.2}M insns/s incl. profiling overhead)",
        p.total,
        wall,
        p.total as f64 / wall / 1e6
    );
    println!("\n-- instruction classes --");
    for (i, name) in prof_class::NAMES.iter().enumerate() {
        let c = p.class_counts[i];
        if c > 0 {
            println!("{name:<12} {:>14}  {:5.1}%", c, c as f64 * 100.0 / p.total as f64);
        }
    }
    println!("\n-- variants (top) --");
    let mut vars: Vec<(usize, u64)> = p
        .variant_counts
        .iter()
        .enumerate()
        .map(|(i, &c)| (i, c))
        .filter(|&(_, c)| c > 0)
        .collect();
    vars.sort_by_key(|&(_, c)| std::cmp::Reverse(c));
    for (i, c) in vars.iter().take(35) {
        println!(
            "{:<16} {:>14}  {:5.1}%",
            VARIANT_NAMES[*i],
            c,
            *c as f64 * 100.0 / p.total as f64
        );
    }
    println!("\n-- basic blocks (top 40 by dynamic instructions) --");
    let mut blocks: Vec<(u64, [u64; 2])> = p.blocks.iter().map(|(&k, &v)| (k, v)).collect();
    blocks.sort_by_key(|&(_, v)| std::cmp::Reverse(v[1]));
    let total_block_insns: u64 = blocks.iter().map(|&(_, v)| v[1]).sum();
    let total_block_execs: u64 = blocks.iter().map(|&(_, v)| v[0]).sum();
    println!(
        "distinct blocks: {}, block executions: {}, insns in blocks: {}",
        blocks.len(),
        total_block_execs,
        total_block_insns
    );
    let mut cum: u64 = 0;
    for (pc, v) in blocks.iter().take(40) {
        cum += v[1];
        println!(
            "start={pc:#014x} execs={:>10} insns={:>14} avg_len={:5.1} cum={:5.1}%",
            v[0],
            v[1],
            v[1] as f64 / v[0] as f64,
            cum as f64 * 100.0 / p.total as f64
        );
    }
    // 長さ>=2 のブロックに含まれる命令の割合（ブロック化の上限見積もり）
    let in_multi: u64 = blocks
        .iter()
        .filter(|&(_, v)| v[1] > v[0])
        .map(|&(_, v)| v[1])
        .sum();
    println!(
        "\ninstructions in multi-instruction blocks: {} ({:.1}%)",
        in_multi,
        in_multi as f64 * 100.0 / p.total as f64
    );
    ExitCode::SUCCESS
}
