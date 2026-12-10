//! 差分比較用： virt マシンを正確に N 命令だけ実行し、コア状態ダンプと
//! RAM 全体のハッシュを出す。インタプリタ実行と JIT 実行で出力が一致
//! することを確認し、ずれ始める N を二分探索で特定するために使う。
//!
//! 使い方： diffboot [--jit] <target_instructions>

use goma_core::cpu::arm64::jit::JitMode;
use goma_core::cpu::SliceOutcome;
use goma_core::engine::Engine;
use goma_core::virt::{build_virt_machine, prepare_linux_boot, RAM_BASE, RAM_SIZE};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let jit = args.iter().any(|a| a == "--jit");
    let target: u64 = args
        .iter()
        .filter(|a| a.chars().all(|c| c.is_ascii_digit()))
        .last()
        .and_then(|s| s.parse().ok())
        .unwrap_or(50_000_000);
    let fixtures = format!("{}/../fixtures", env!("CARGO_MANIFEST_DIR"));
    // 現行ブート（snap-diff と同じ 6.6.142 / initramfs-p3）を対象にする。
    // 旧フィクスチャ（6.6.134）では現行ブートの分岐を拾えないため。
    let image = std::fs::read(format!("{fixtures}/Image-6.6.142-virt")).unwrap();
    let initrd = std::fs::read(format!("{fixtures}/initramfs-p3.cpio.gz")).unwrap();
    let (mut machine, mut core) = build_virt_machine();
    prepare_linux_boot(&mut machine, &mut core, &image, &initrd, false).unwrap();
    if jit {
        core.jit_enable(JitMode::Native);
    }
    let mut engine = Engine::new(machine, Box::new(core));
    let wall_start = std::time::Instant::now();
    loop {
        let remaining = target.saturating_sub(engine.total_executed);
        if remaining == 0 {
            break;
        }
        match engine.run_slice(remaining.min(1_000_000)) {
            Ok(SliceOutcome::SliceExhausted) => {}
            Ok(o) => {
                println!("STOP {o:?} executed={}", engine.total_executed);
                break;
            }
            Err(e) => {
                println!("ERR {e:?} executed={}", engine.total_executed);
                break;
            }
        }
    }
    if let Some(i) = args.iter().position(|a| a == "--save-ram") {
        let path = &args[i + 1];
        let mut out = Vec::with_capacity(RAM_SIZE);
        let mut buf = vec![0u8; 1 << 20];
        let mut addr = RAM_BASE;
        while addr < RAM_BASE + RAM_SIZE as u64 {
            let n = ((RAM_BASE + RAM_SIZE as u64 - addr) as usize).min(buf.len());
            engine.machine.bus.ram().read_bytes(addr, &mut buf[..n]).unwrap();
            out.extend_from_slice(&buf[..n]);
            addr += n as u64;
        }
        std::fs::write(path, out).unwrap();
        println!("ram saved to {path}");
    }
    let wall_secs = wall_start.elapsed().as_secs_f64();
    println!(
        "exec_wall={wall_secs:.2}s exec_speed={:.2}M insns/s",
        engine.total_executed as f64 / wall_secs / 1e6
    );
    // RAM ハッシュ（FNV-1a 64）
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
    println!("executed={} uart_len={}", engine.total_executed, engine.output.len());
    println!("ram_hash={hash:#018x}");
    print!("{}", engine.dump_state());
    if jit {
        use goma_core::cpu::arm64::Arm64Core;
        let core = engine.core.as_any().downcast_mut::<Arm64Core>().unwrap();
        if let Some(st) = core.jit_stats() {
            println!(
                "jit: formed={} runs={} jit_insns={} declined={} invalidations={} mem_faults={}",
                st.formed, st.runs, st.insns_executed, st.declined, st.invalidations, st.mem_faults
            );
        }
    }
}
