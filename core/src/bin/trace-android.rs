//! Android カーネル起動のトレース用ハーネス（P1 切り分け用）。
//!
//! 使い方（goma-os ディレクトリで実行）：
//!   cargo run --release --bin trace-android -- --image <kernel.Image> --initrd <initrd.img> \
//!       --fast-to 116500000 --out /path/to/trace.log
//!
//! - boot-arm64-linux と同じ手順で Android カーネルを起動（インタプリタ実行）。
//! - --fast-to まで高速スライスで進み、以後 Engine::run_slice(1) で単ステップ実行する。
//! - ウォッチ対象レジスタ（x8/x9/x22/x25/x27）の変化をすべて記録する
//!   （命令数、実行前 PC、SP、変化したレジスタの新旧値）。
//! - UART に "Kernel panic" が出るか、予算（--max-watch-steps）を使い切るか、
//!   エンジンが停止・エラーになるまで続ける。
//! - エンジン本体への変更はない（観測だけのハーネス）。

use std::io::Write;

use goma_core::cpu::arm64::Arm64Core;
use goma_core::cpu::{CpuCore, SliceOutcome};
use goma_core::engine::Engine;
use goma_core::virt::{build_fdt, build_virt_machine, DTB_ADDR, INITRD_ADDR, RAM_BASE};

const WATCH: [usize; 5] = [8, 9, 22, 25, 27];

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let flag = |name: &str| -> Option<String> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1).cloned())
    };
    let image_path = flag("--image").expect("--image が必要です");
    let initrd_path = flag("--initrd").expect("--initrd が必要です");
    let fast_to: u64 = flag("--fast-to")
        .and_then(|s| s.parse().ok())
        .unwrap_or(116_500_000);
    let max_watch: u64 = flag("--max-watch-steps")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1_000_000);
    let out_path = flag("--out").unwrap_or_else(|| "trace-android.log".to_string());
    // --pc-range lo-hi : この範囲の PC で実行される命令をすべて記録する
    let pc_range: Option<(u64, u64)> = flag("--pc-range").and_then(|s| {
        let (a, b) = s.split_once('-')?;
        Some((
            u64::from_str_radix(a.trim_start_matches("0x"), 16).ok()?,
            u64::from_str_radix(b.trim_start_matches("0x"), 16).ok()?,
        ))
    });
    // --stop-exec N : total_executed が N に達した時点で止まり、SP 周辺の RAM をダンプする
    let stop_exec: u64 = flag("--stop-exec")
        .and_then(|s| s.parse().ok())
        .unwrap_or(u64::MAX);
    let va_base: u64 = flag("--va-base")
        .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
        .unwrap_or(0xffffffc080000000);
    let pa_base: u64 = flag("--pa-base")
        .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
        .unwrap_or(0x40000000);
    // --ram-scan <hex(LEバイト列)> : 高速フェーズ中に RAM 全体を定期スキャンし、
    //   パターンが最初に現れた exec とアドレスを記録して停止する
    let ram_scan: Option<Vec<u8>> = flag("--ram-scan").map(|s| {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    });
    let ram_scan_every: u64 = flag("--ram-scan-every")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1_000_000);
    // --ram-watch-range <pa-lo>-<pa-hi> : 単ステップ中にこの PA 範囲を毎ステップ照合し、
    //   パターン出現または 8 バイトワード変化を記録する（--ram-scan と併用）
    let ram_watch_range: Option<(u64, u64)> = flag("--ram-watch-range").and_then(|s| {
        let (a, b) = s.split_once('-')?;
        Some((
            u64::from_str_radix(a.trim_start_matches("0x"), 16).ok()?,
            u64::from_str_radix(b.trim_start_matches("0x"), 16).ok()?,
        ))
    });
    // --dump-va <va,va,...> : --stop-exec 時に指定 VA の 8 バイト値をダンプする
    let dump_vas: Vec<u64> = flag("--dump-va")
        .map(|s| {
            s.split(',')
                .filter_map(|t| u64::from_str_radix(t.trim().trim_start_matches("0x"), 16).ok())
                .collect()
        })
        .unwrap_or_default();

    let image = std::fs::read(&image_path).expect("カーネル Image が必要です");
    let initrd = std::fs::read(&initrd_path).expect("initramfs が必要です");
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
    core.set_reg(0, DTB_ADDR);
    core.set_current_sp(RAM_BASE + 256 * 1024 * 1024);

    let mut engine = Engine::new(machine, Box::new(core));
    let mut out = std::fs::File::create(&out_path).expect("trace 出力ファイル");
    let wall_start = std::time::Instant::now();

    // ---- 高速フェーズ ----
    let mut next_scan_at: u64 = ram_scan_every;
    let mut scan_hit: Option<(u64, Vec<u64>)> = None;
    while engine.total_executed < fast_to {
        let budget = (fast_to - engine.total_executed).min(200_000);
        match engine.run_slice(budget) {
            Ok(SliceOutcome::SliceExhausted) => {}
            Ok(o) => {
                writeln!(out, "FAST STOP outcome={o:?} executed={}", engine.total_executed)
                    .unwrap();
                break;
            }
            Err(e) => {
                writeln!(out, "FAST ERR {e:?} executed={}", engine.total_executed).unwrap();
                break;
            }
        }
        if let Some(pat) = &ram_scan {
            if engine.total_executed >= next_scan_at {
                let ram = engine.machine.bus.ram();
                let hits = scan_ram(&ram, pat);
                if hits.is_empty() {
                    writeln!(out, "RAMSCAN exec={} not-found", engine.total_executed).unwrap();
                } else {
                    writeln!(
                        out,
                        "RAMSCAN FIRST exec={} count={} addrs={:?}",
                        engine.total_executed,
                        hits.len(),
                        &hits[..hits.len().min(8)]
                    )
                    .unwrap();
                    scan_hit = Some((engine.total_executed, hits));
                    break;
                }
                next_scan_at += ram_scan_every;
            }
        }
        if engine.total_executed % 20_000_000 < 200_000 {
            eprintln!(
                "[trace] fast executed={} wall={:.1}s",
                engine.total_executed,
                wall_start.elapsed().as_secs_f64()
            );
        }
    }
    if scan_hit.is_some() {
        eprintln!(
            "[trace] RAMSCAN hit at exec={} — stopping",
            scan_hit.as_ref().unwrap().0
        );
        return;
    }
    {
        let c = engine
            .core
            .as_any()
            .downcast_ref::<Arm64Core>()
            .unwrap();
        writeln!(
            out,
            "WATCH START executed={} pc={:#x} sp={:#x} x8={:#x} x9={:#x} x22={:#x} x25={:#x} x27={:#x} uart_bytes={}",
            engine.total_executed,
            c.pc,
            c.current_sp(),
            c.regs[8],
            c.regs[9],
            c.regs[22],
            c.regs[25],
            c.regs[27],
            engine.output.len()
        )
        .unwrap();
        eprintln!(
            "[trace] watch start executed={} pc={:#x}",
            engine.total_executed, c.pc
        );
    }
    let uart_start_len = engine.output.len();

    // ---- 単ステップ・ウォッチフェーズ ----
    // RAM ウォッチ範囲の前回値
    let mut watch_prev: Vec<u8> = Vec::new();
    if let Some((lo, hi)) = ram_watch_range {
        let ram = engine.machine.bus.ram();
        let mut buf = vec![0u8; (hi - lo) as usize];
        if ram.read_bytes(lo, &mut buf).is_ok() {
            watch_prev = buf;
        }
    }
    let mut prev = [0u64; 31];
    {
        let c = engine
            .core
            .as_any()
            .downcast_ref::<Arm64Core>()
            .unwrap();
        prev.copy_from_slice(&c.regs);
    }
    let mut steps: u64 = 0;
    let mut changes: u64 = 0;
    let mut stop_reason = String::new();
    while steps < max_watch {
        let (pc_before, sp_before) = {
            let c = engine
                .core
                .as_any()
                .downcast_ref::<Arm64Core>()
                .unwrap();
            (c.pc, c.current_sp())
        };
        if engine.total_executed >= stop_exec {
            // RAM ダンプ（SP 周辺フレーム＋ canary 参照元）
            let c = engine
                .core
                .as_any()
                .downcast_ref::<Arm64Core>()
                .unwrap();
            writeln!(
                out,
                "STOP_EXEC executed={} pc={:#x} sp={:#x} x29={:#x} x30={:#x} x27={:#x} x28={:#x} x25={:#x} x26={:#x} sp_el0={:#x}",
                engine.total_executed,
                c.pc,
                c.current_sp(),
                c.regs[29],
                c.regs[30],
                c.regs[27],
                c.regs[28],
                c.regs[25],
                c.regs[26],
                c.sys.sp_el0
            )
            .unwrap();
            let ram = engine.machine.bus.ram();
            let va_to_pa = |va: u64| va.wrapping_sub(va_base).wrapping_add(pa_base);
            // SP-0x20 .. SP+0x180 を 8 バイト単位でダンプ
            let mut va = sp_before.wrapping_sub(0x20);
            while va < sp_before.wrapping_add(0x180) {
                let pa = va_to_pa(va);
                let v = ram.read(pa, 8).unwrap_or(0xdead_dead_dead_dead);
                writeln!(out, "RAM va={va:#x} pa={pa:#x} val={v:#x}").unwrap();
                va += 8;
            }
            // canary 参照元（current thread_info + 0x710）
            let canary_va = c.sys.sp_el0.wrapping_add(0x710);
            let canary = ram
                .read(va_to_pa(canary_va), 8)
                .unwrap_or(0xdead_dead_dead_dead);
            writeln!(out, "CANARY_REF va={canary_va:#x} val={canary:#x}").unwrap();
            // TPIDR_EL1 と指定 VA のダンプ
            writeln!(out, "TPIDR_EL1={:#x} TPIDR_EL0={:#x}", c.sys.tpidr_el1, c.sys.tpidr_el0)
                .unwrap();
            for va in &dump_vas {
                let v = ram
                    .read(va_to_pa(*va), 8)
                    .unwrap_or(0xdead_dead_dead_dead);
                writeln!(out, "DUMPVA va={va:#x} pa={:#x} val={v:#x}", va_to_pa(*va)).unwrap();
            }
            stop_reason = "STOP_EXEC".to_string();
            break;
        }
        if let Some((lo, hi)) = pc_range {
            if pc_before >= lo && pc_before < hi {
                let c = engine
                    .core
                    .as_any()
                    .downcast_ref::<Arm64Core>()
                    .unwrap();
                writeln!(
                    out,
                    "RANGE exec={} pc={:#x} sp={:#x} x29={:#x} x30={:#x} x27={:#x} x28={:#x} x25={:#x} x26={:#x} x19={:#x} x20={:#x}",
                    engine.total_executed,
                    pc_before,
                    sp_before,
                    c.regs[29],
                    c.regs[30],
                    c.regs[27],
                    c.regs[28],
                    c.regs[25],
                    c.regs[26],
                    c.regs[19],
                    c.regs[20]
                )
                .unwrap();
            }
        }
        let outcome = match engine.run_slice(1) {
            Ok(o) => o,
            Err(e) => {
                stop_reason = format!("ENGINE ERR {e:?}");
                break;
            }
        };
        steps += 1;
        {
            let c = engine
                .core
                .as_any()
                .downcast_ref::<Arm64Core>()
                .unwrap();
            for &r in WATCH.iter() {
                if c.regs[r] != prev[r] {
                    writeln!(
                        out,
                        "exec={} pc={:#x} sp={:#x} x{}: {:#x} -> {:#x}",
                        engine.total_executed, pc_before, sp_before, r, prev[r], c.regs[r]
                    )
                    .unwrap();
                    changes += 1;
                }
            }
            prev.copy_from_slice(&c.regs);
        }
        // RAM ウォッチ範囲の変化検出（--ram-scan 指定時はパターン値が絡む変化のみ記録）
        if let Some((lo, hi)) = ram_watch_range {
            let ram = engine.machine.bus.ram();
            let mut buf = vec![0u8; (hi - lo) as usize];
            if ram.read_bytes(lo, &mut buf).is_ok() && buf.len() == watch_prev.len() {
                let pat_val: Option<u64> = ram_scan.as_ref().map(|p| {
                    let mut b = [0u8; 8];
                    b[..p.len()].copy_from_slice(p);
                    u64::from_le_bytes(b)
                });
                for (i, w) in buf.chunks_exact(8).enumerate() {
                    let old = u64::from_le_bytes(watch_prev[i * 8..i * 8 + 8].try_into().unwrap());
                    let new = u64::from_le_bytes(w.try_into().unwrap());
                    if old != new {
                        let relevant = match pat_val {
                            Some(pv) => old == pv || new == pv,
                            None => true,
                        };
                        if relevant {
                            writeln!(
                                out,
                                "RAMCHG exec={} pc={:#x} pa={:#x} {:#x} -> {:#x}",
                                engine.total_executed,
                                pc_before,
                                lo + (i as u64) * 8,
                                old,
                                new
                            )
                            .unwrap();
                        }
                    }
                }
                watch_prev = buf;
            }
        }
        if steps % 50_000 == 0 {
            eprintln!(
                "[trace] watch steps={steps} executed={} changes={changes} wall={:.1}s",
                engine.total_executed,
                wall_start.elapsed().as_secs_f64()
            );
        }
        // パニック検出（新規 UART 出力のみ見る）
        if engine.output.len() > uart_start_len {
            let new = &engine.output[uart_start_len..];
            if String::from_utf8_lossy(new).contains("Kernel panic") {
                stop_reason = "KERNEL_PANIC".to_string();
                break;
            }
        }
        match outcome {
            SliceOutcome::SliceExhausted => {}
            o => {
                stop_reason = format!("OUTCOME {o:?}");
                break;
            }
        }
    }
    if stop_reason.is_empty() {
        stop_reason = "WATCH BUDGET EXHAUSTED".to_string();
    }
    {
        let c = engine
            .core
            .as_any()
            .downcast_ref::<Arm64Core>()
            .unwrap();
        writeln!(
            out,
            "WATCH END reason={stop_reason} steps={steps} changes={changes} executed={} pc={:#x} sp={:#x} x8={:#x} x9={:#x} x22={:#x} x25={:#x} x27={:#x}",
            engine.total_executed,
            c.pc,
            c.current_sp(),
            c.regs[8],
            c.regs[9],
            c.regs[22],
            c.regs[25],
            c.regs[27]
        )
        .unwrap();
        writeln!(out, "--- UART tail (from watch start) ---").unwrap();
        let tail = &engine.output[uart_start_len..];
        out.write_all(tail).unwrap();
    }
    eprintln!(
        "[trace] done reason={stop_reason} steps={steps} changes={changes} executed={} wall={:.1}s out={out_path}",
        engine.total_executed,
        wall_start.elapsed().as_secs_f64()
    );
}

/// RAM 全体からバイトパターンを探し、ヒットした PA の一覧を返す（BMH 法）。
fn scan_ram(ram: &goma_core::machine::memory::Ram, pat: &[u8]) -> Vec<u64> {
    let base = ram.base();
    let size = ram.size();
    let mut buf = vec![0u8; size];
    if ram.read_bytes(base, &mut buf).is_err() {
        return Vec::new();
    }
    // Boyer-Moore-Horspool
    let m = pat.len();
    let mut skip = [m; 256];
    for (i, &b) in pat.iter().enumerate().take(m - 1) {
        skip[b as usize] = m - 1 - i;
    }
    let mut hits = Vec::new();
    let mut i = 0usize;
    while i + m <= buf.len() {
        let mut j = m;
        while j > 0 && buf[i + j - 1] == pat[j - 1] {
            j -= 1;
        }
        if j == 0 {
            hits.push(base + i as u64);
            i += m;
        } else {
            i += skip[buf[i + m - 1] as usize].max(1);
        }
    }
    hits
}
