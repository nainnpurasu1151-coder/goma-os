//! JIT第2段の実測用ハーネス（観測専用）。
//!
//! P2構成（UARTコンソール）で JIT（Native）を有効にして Linux を起動し、
//! - JIT統計の内訳（decline理由・形成失敗理由・無効化契機）
//! - インタプリタで実行された命令のバリアント分布（＝declineされた側の内訳。
//!   prof は step() 内でのみ数えるため、JIT実行分は含まれない）
//! を表示する。使い方： profjit [--cap N]

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

use goma_core::cpu::arm64::{Arm64Core, ProfData, VARIANT_NAMES};
use goma_core::cpu::arm64::jit::JitMode;
use goma_core::cpu::SliceOutcome;
use goma_core::engine::Engine;
use goma_core::virt::{build_virt_machine, prepare_linux_boot};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cap: u64 = match args.iter().position(|a| a == "--cap") {
        Some(i) => args[i + 1].parse().unwrap_or(500_000_000),
        None => 500_000_000,
    };
    let fixtures = format!("{}/../fixtures", env!("CARGO_MANIFEST_DIR"));
    let image = std::fs::read(format!("{fixtures}/Image-6.6.134-virt")).unwrap();
    let initrd = std::fs::read(format!("{fixtures}/initramfs.cpio.gz")).unwrap();
    let (mut machine, mut core) = build_virt_machine();
    prepare_linux_boot(&mut machine, &mut core, &image, &initrd, false).unwrap();
    core.jit_enable(JitMode::Native);
    let prof = Rc::new(RefCell::new(ProfData::default()));
    core.prof = Some(Rc::clone(&prof));
    let mut engine = Engine::new(machine, Box::new(core));
    let started = Instant::now();
    let mut stop = String::new();
    loop {
        let remaining = cap.saturating_sub(engine.total_executed);
        if remaining == 0 {
            stop = format!("cap {cap} reached");
            break;
        }
        match engine.run_slice(remaining.min(1_000_000)) {
            Ok(SliceOutcome::SliceExhausted) => {}
            Ok(o) => {
                stop = format!("STOP {o:?} executed={}", engine.total_executed);
                break;
            }
            Err(e) => {
                stop = format!("ERR {e:?} executed={}", engine.total_executed);
                break;
            }
        }
    }
    let wall = started.elapsed().as_secs_f64();
    let total = engine.total_executed;
    println!("=== profjit ===");
    println!("stop: {stop}");
    println!(
        "executed={total} wall={wall:.1}s speed={:.3}M insns/s (profiling overhead incl.)",
        total as f64 / wall / 1e6
    );
    let core = engine.core.as_any().downcast_ref::<Arm64Core>().unwrap();
    if let Some(st) = core.jit_stats() {
        let cov = st.insns_executed as f64 * 100.0 / total.max(1) as f64;
        println!("\n-- jit stats --");
        println!(
            "formed={} form_failed={} runs={} jit_insns={} coverage={cov:.1}%",
            st.formed, st.form_failed, st.runs, st.insns_executed
        );
        println!(
            "declined={} (never={} not_leader={} cold={} not_ready={} budget={})",
            st.declined, st.decline_never, st.decline_not_leader, st.decline_cold,
            st.decline_not_ready, st.decline_budget
        );
        println!(
            "form_fail: stop_first={} short={} emit={} parse={}",
            st.form_fail_stop_first, st.form_fail_short, st.form_fail_emit, st.form_fail_parse
        );
        println!(
            "invalidations={} (all={} store={}) mem_faults={}",
            st.invalidations, st.inv_all, st.inv_store, st.mem_faults
        );
        println!(
            "epoch_bumps={} formed_reform={} formed_distinct_contents={} form_reuse_hits={}",
            st.epoch_bumps, st.formed_reform, st.formed_distinct_contents, st.form_reuse_hits
        );
        println!(
            "tlbi_precise: events={} dropped={}",
            st.tlbi_precise_events, st.tlbi_precise_dropped
        );
        let tlbi_total: u64 = st.tlbi_hist.iter().sum();
        if tlbi_total > 0 {
            println!("-- tlbi hist (total={tlbi_total}) --");
            for crm in 0..16u32 {
                for op2 in 0..8u32 {
                    let c = st.tlbi_hist[(crm * 8 + op2) as usize];
                    if c > 0 {
                        println!("  crm={crm} op2={op2}: {c}");
                    }
                }
            }
        }
        if let Some(j) = &core.jit {
            println!(
                "final cache: blocks={} never={} seen={} code_pages={}",
                j.blocks.len(),
                j.never.len(),
                j.seen.len(),
                j.code_pages.len()
            );
        }
    }
    let p = prof.borrow();
    println!(
        "\n-- interpreter-executed instructions (prof total) = {} --",
        p.total
    );
    let mut vars: Vec<(usize, u64)> = p
        .variant_counts
        .iter()
        .enumerate()
        .map(|(i, &c)| (i, c))
        .filter(|&(_, c)| c > 0)
        .collect();
    vars.sort_by_key(|&(_, c)| std::cmp::Reverse(c));
    for (i, c) in vars.iter().take(40) {
        println!(
            "{:<16} {:>14}  {:5.1}% of interp  {:5.1}% of all",
            VARIANT_NAMES[*i],
            c,
            *c as f64 * 100.0 / p.total.max(1) as f64,
            *c as f64 * 100.0 / total.max(1) as f64
        );
    }
    println!("\n-- interpreter-executed classes --");
    for (i, name) in goma_core::cpu::arm64::prof_class::NAMES.iter().enumerate() {
        let c = p.class_counts[i];
        if c > 0 {
            println!(
                "{name:<12} {:>14}  {:5.1}% of interp",
                c,
                c as f64 * 100.0 / p.total.max(1) as f64
            );
        }
    }
    if !p.never_visits.is_empty() {
        println!("\n-- top never leaders (formation-declined) --");
        let mut nv: Vec<(u64, u64)> = p.never_visits.iter().map(|(&pc, &c)| (pc, c)).collect();
        nv.sort_by_key(|&(_, c)| std::cmp::Reverse(c));
        drop(p);
        let bus = &mut engine.machine.bus;
        let core_mut = engine.core.as_any().downcast_mut::<Arm64Core>().unwrap();
        for (pc, c) in nv.iter().take(20) {
            // 終了時点の変換でワードを引く（引けない場合は ? ）
            let word = core_mut
                .translate(bus, *pc, goma_core::cpu::arm64::Perm::Exec, false)
                .ok()
                .and_then(|pa| bus.read(pa, 4).ok())
                .map(|v| format!("{v:08x}"))
                .unwrap_or_else(|| "?".to_string());
            println!("{pc:#x} visits={c} word={word}");
        }
    }
}
