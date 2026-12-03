//! 開発用トレースツール： virt マシンで任意の命令数だけ実行し、状態を出す。
use goma_core::cpu::{CpuCore, SliceOutcome};
use goma_core::virt::{build_fdt, build_virt_machine, DTB_ADDR, INITRD_ADDR, RAM_BASE};

fn main() {
    let fixtures = format!("{}/../fixtures", env!("CARGO_MANIFEST_DIR"));
    let image = std::fs::read(format!("{fixtures}/Image-6.6.134-virt")).unwrap();
    let initrd = std::fs::read(format!("{fixtures}/initramfs.cpio.gz")).unwrap();
    let (mut machine, mut core) = build_virt_machine();
    machine.bus.ram_mut().load_image(RAM_BASE, &image).unwrap();
    machine.bus.ram_mut().load_image(INITRD_ADDR, &initrd).unwrap();
    let fdt = build_fdt(INITRD_ADDR, INITRD_ADDR + initrd.len() as u64);
    machine.bus.ram_mut().load_image(DTB_ADDR, &fdt).unwrap();
    core.reset(RAM_BASE).unwrap();
    core.set_reg(0, DTB_ADDR);
    core.set_current_sp(RAM_BASE + 256 * 1024 * 1024);
    let target: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(20_000_000);
    while core.cycles < target {
        match core.run_slice(&mut machine.bus, 1_000_000) {
            Ok((SliceOutcome::SliceExhausted, _)) => {}
            Ok((o, _)) => { println!("STOP {o:?} cycles={}", core.cycles); break; }
            Err(e) => { println!("ERR {e:?} cycles={} pc={:#x}", core.cycles, core.pc); break; }
        }
    }
    println!("end cycles={} pc={:#x}", core.cycles, core.pc);
    println!("{}", core.dump_state());
}
