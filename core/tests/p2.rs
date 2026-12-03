//! P2検証テスト（設計書 §10 P2 / §9 テストの規律）。
//!
//! 段階： ①PL011デバイス単体 → ②ARM64命令単体 → ③MMU → ④GIC・タイマと
//! ベアメタルペイロード → ⑤エンジン経由の決定的実行・スナップショット。
//! カーネル起動そのものは `src/bin/boot-arm64-linux.rs` で行い、到達点は
//! PROGRESS.md に実測で記録する（テストはフィクスチャに依存させない）。

use goma_core::error::GomaError;
use goma_core::machine::bus::BusDevice;
use goma_core::machine::devices::Pl011;

// ---------- ① PL011 ----------

#[test]
fn pl011_tx_rx_and_flags() {
    let mut uart = Pl011::new();
    // FR: 初期状態は RXFE=1, TXFE=1。
    let fr = uart.read(0x18, 4).unwrap();
    assert_eq!(fr & 0x10, 0x10, "RXFE should be set when empty");
    assert_eq!(fr & 0x80, 0x80, "TXFE should be set");
    assert_eq!(fr & 0x20, 0, "TXFF should be clear");

    // 送信： DRへ書くとホスト回収用出力へ出る。
    uart.write(0x00, 4, 'A' as u64).unwrap();
    uart.write(0x00, 4, 'B' as u64).unwrap();
    assert_eq!(uart.tx_output, b"AB");

    // 受信： 注入すると RXFE が落ち、DRから読める。
    uart.inject_rx(b'x');
    let fr = uart.read(0x18, 4).unwrap();
    assert_eq!(fr & 0x10, 0, "RXFE should clear when data present");
    assert_eq!(uart.read(0x00, 4).unwrap(), b'x' as u64);
    let fr = uart.read(0x18, 4).unwrap();
    assert_eq!(fr & 0x10, 0x10, "RXFE should set again after drain");
}

#[test]
fn pl011_registers_roundtrip_and_interrupts() {
    let mut uart = Pl011::new();
    uart.write(0x24, 4, 0x123).unwrap(); // IBRD
    uart.write(0x2c, 4, 0x70).unwrap(); // LCRH
    uart.write(0x30, 4, 0x301).unwrap(); // CR
    assert_eq!(uart.read(0x24, 4).unwrap(), 0x123);
    assert_eq!(uart.read(0x2c, 4).unwrap(), 0x70);
    assert_eq!(uart.read(0x30, 4).unwrap(), 0x301);

    // 割り込み： IMSCでRXを許可し、受信があると MIS が立ち irq_pending になる。
    assert!(!uart.irq_pending());
    uart.write(0x38, 4, 1 << 4).unwrap(); // IMSC.RXIM
    uart.inject_rx(0x41);
    assert_eq!(uart.read(0x40, 4).unwrap() & (1 << 4), 1 << 4, "MIS.RX");
    assert!(uart.irq_pending());
    // DRを読むと受信割り込みは落ちる。
    let _ = uart.read(0x00, 4).unwrap();
    assert!(!uart.irq_pending());

    // 周辺IDはAMBA規格の固定値。
    assert_eq!(uart.read(0xfe0, 4).unwrap(), 0x11);
    assert_eq!(uart.read(0xffc, 4).unwrap(), 0xb1);

    // 未実装レジスタは明示的に失敗する（§9）。
    match uart.read(0x50, 4) {
        Err(GomaError::Unimplemented(_)) => {}
        other => panic!("expected Unimplemented, got {other:?}"),
    }
}

#[test]
fn pl011_snapshot_roundtrip() {
    let mut uart = Pl011::new();
    uart.write(0x38, 4, 0x7ff).unwrap();
    uart.write(0x24, 4, 0x55).unwrap();
    uart.inject_rx(0x61);
    uart.inject_rx(0x62);
    let state = uart.save_state();

    let mut restored = Pl011::new();
    restored.load_state(&state).unwrap();
    assert_eq!(restored.read(0x38, 4).unwrap(), 0x7ff);
    assert_eq!(restored.read(0x24, 4).unwrap(), 0x55);
    assert_eq!(restored.read(0x00, 4).unwrap(), 0x61);
    assert_eq!(restored.read(0x00, 4).unwrap(), 0x62);
}

// ---------- ② ARM64命令単体 / ③ MMU / ④ ベアメタル ----------

include!("p2_programs.rs");

use goma_core::cpu::arm64::gic::{GicDistributor, GicRedistributor};
use goma_core::cpu::arm64::Arm64Core;
use goma_core::cpu::{CpuCore, SliceOutcome};
use goma_core::machine::Machine;

const RAM_BASE: u64 = 0x4000_0000;
const RAM_SIZE: usize = 16 * 1024 * 1024;
const RESULT: u64 = RAM_BASE + 0x1000;

fn load_words(machine: &mut Machine, addr: u64, words: &[u32]) {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    machine.bus.ram_mut().load_image(addr, &bytes).unwrap();
}

fn core_with(program: &[u32]) -> (Machine, Arm64Core) {
    let mut machine = Machine::new(RAM_BASE, RAM_SIZE, 64);
    load_words(&mut machine, RAM_BASE, program);
    let mut core = Arm64Core::new();
    core.reset(RAM_BASE).unwrap();
    (machine, core)
}

fn run_to_halt(machine: &mut Machine, core: &mut Arm64Core) -> SliceOutcome {
    for _ in 0..10_000 {
        let (outcome, _) = core.run_slice(&mut machine.bus, 100_000).unwrap();
        if outcome != SliceOutcome::SliceExhausted {
            return outcome;
        }
    }
    panic!("did not halt");
}

fn read64(machine: &mut Machine, addr: u64) -> u64 {
    machine.bus.read(addr, 8).unwrap()
}

#[test]
fn arm64_alu_and_branch() {
    let (mut machine, mut core) = core_with(P_ALU);
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(read64(&mut machine, RESULT), 55, "sum 1..=10");
    assert_eq!(read64(&mut machine, RESULT + 8), 0x1234_FFFF);
    assert_eq!(read64(&mut machine, RESULT + 0x10), 5, "csel lt");
}

#[test]
fn arm64_load_store_variants() {
    let (mut machine, mut core) = core_with(P_LDST);
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(read64(&mut machine, RESULT + 0x40), 0x22, "ldrb");
    assert_eq!(read64(&mut machine, RESULT + 0x48), 0x3344, "ldrsh");
    assert_eq!(
        read64(&mut machine, RESULT + 0x50),
        0xFFFF_FFFF_FFFF_FF80,
        "ldrsb sign extension"
    );
    assert_eq!(
        read64(&mut machine, RESULT + 0x58),
        0x7788_5566_3344_1122,
        "ldp first"
    );
    assert_eq!(
        read64(&mut machine, RESULT + 0x60),
        0xFFFF_FFFF_FFFF_FF80,
        "ldp second"
    );
    assert_eq!(read64(&mut machine, RESULT + 0x70), RAM_BASE + 0x1088, "post-index writeback");
    assert_eq!(
        read64(&mut machine, RESULT + 0x80),
        0x7788_5566_3344_1122,
        "post-index stored value"
    );
}

#[test]
fn arm64_crc32_vectors() {
    let (mut machine, mut core) = core_with(P_CRC);
    machine
        .bus
        .ram_mut()
        .load_image(RAM_BASE + 0x2000, b"123456789")
        .unwrap();
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(
        machine.bus.read(RESULT, 4).unwrap(),
        0xCBF4_3926,
        "CRC32 of 123456789"
    );
    assert_eq!(
        machine.bus.read(RESULT + 4, 4).unwrap(),
        0xE306_9283,
        "CRC32C of 123456789"
    );
}

#[test]
fn arm64_fp_scalar() {
    let (mut machine, mut core) = core_with(P_FP);
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(read64(&mut machine, RESULT), 21, "(7+7)*1.5 -> fcvtzs");
    assert_eq!(read64(&mut machine, RESULT + 8), 1, "fcmp gt -> csel");
    assert_eq!(read64(&mut machine, RESULT + 0x10), 4, "sqrt(16) -> fcvtzu");
}

#[test]
fn arm64_simd_basic() {
    let (mut machine, mut core) = core_with(P_SIMD);
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    for i in 0..16 {
        assert_eq!(machine.bus.read(RESULT + i, 1).unwrap(), 0x33, "add v.16b byte {i}");
    }
    assert_eq!(read64(&mut machine, RESULT + 0x10), 0x1122_3344_5566_7788, "dup 2d low");
    assert_eq!(read64(&mut machine, RESULT + 0x18), 0x1122_3344_5566_7788, "dup 2d high");
    assert_eq!(machine.bus.read(RESULT + 0x20, 4).unwrap(), 0x33, "umov");
    for i in 0..4 {
        assert_eq!(
            machine.bus.read(RESULT + 0x30 + 4 * i, 4).unwrap(),
            10,
            "add v.4s lane {i}"
        );
    }
}

#[test]
fn arm64_svc_and_brk_exceptions() {
    let (mut machine, mut core) = core_with(P_EXC_MAIN);
    load_words(&mut machine, RAM_BASE + 0x2200, P_EXC_HANDLER);
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(read64(&mut machine, RESULT), 0x102, "svc x2 (+1 each) and brk (+0x100)");
}

#[test]
fn arm64_exclusive_monitor() {
    let (mut machine, mut core) = core_with(P_EXCL);
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(read64(&mut machine, RESULT + 0x10), 42, "ldxr/stxr updated value");
    assert_eq!(read64(&mut machine, RESULT + 0x18), 0, "stxr success status");
    assert_eq!(read64(&mut machine, RESULT + 0x20), 1, "stxr fails after clrex");
}

#[test]
fn arm64_snapshot_roundtrip() {
    let (mut machine, mut core) = core_with(P_ALU);
    // 途中で止めてスナップショットを取り、最後まで実行する。
    let (outcome, _) = core.run_slice(&mut machine.bus, 3).unwrap();
    assert_eq!(outcome, SliceOutcome::SliceExhausted);
    let saved = core.save_state();
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(read64(&mut machine, RESULT), 55);
    let dump1 = core.dump_state();
    // 復元して再実行すると同じ結果になる（決定的実行、設計書 §4.5）。
    core.load_state(&saved).unwrap();
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(read64(&mut machine, RESULT), 55);
    assert_eq!(core.dump_state(), dump1);
}

// ---------- ③ MMU ----------

const L0: u64 = RAM_BASE + 0x10_0000;
const L1: u64 = RAM_BASE + 0x11_0000;
const L2: u64 = RAM_BASE + 0x12_0000;
const L3: u64 = RAM_BASE + 0x13_0000;
const L3B: u64 = RAM_BASE + 0x14_0000;

fn tcr_value() -> u64 {
    // T0SZ=16（48bit VA）, IRGN0/ORGN0=WB, SH0=inner, TG0=4K, EPD1=1, IPS=40bit
    16 | (1 << 8) | (1 << 10) | (3 << 12) | (16 << 16) | (1 << 23) | (2 << 32)
}

fn desc_block(pa: u64) -> u64 {
    pa | (1 << 10) | (3 << 8) | 0b01
}
fn desc_table(pa: u64) -> u64 {
    pa | 0b11
}
fn desc_page(pa: u64, ap: u64) -> u64 {
    pa | (ap << 6) | (1 << 10) | (3 << 8) | 0b11
}

fn write_mmu_config(machine: &mut Machine, ttbr0: u64) {
    machine.bus.write(RAM_BASE + 0x800, 8, ttbr0).unwrap();
    machine.bus.write(RAM_BASE + 0x808, 8, tcr_value()).unwrap();
    machine.bus.write(RAM_BASE + 0x810, 8, 0xFF).unwrap(); // MAIR: attr0 = Normal WB
    machine
        .bus
        .write(RAM_BASE + 0x818, 8, 0x1122_3344_5566_7788)
        .unwrap();
}

fn put(machine: &mut Machine, addr: u64, value: u64) {
    machine.bus.write(addr, 8, value).unwrap();
}

#[test]
fn mmu_identity_and_remap() {
    let (mut machine, mut core) = core_with(P_MMU_MAIN);
    // VA 0x4000_0000〜： L0[0] -> L1、L1[1] = 1GB identity block
    put(&mut machine, L0, desc_table(L1));
    put(&mut machine, L1 + 8, desc_block(RAM_BASE));
    // VA 0x8000_0000〜： L1[2] -> L2、L2[0] = PA 0x4020_0000 への 2MB block
    // （1GB block は PA が 1GB 整列必須のため、リマップは 2MB block で行う）
    put(&mut machine, L1 + 16, desc_table(L2));
    put(&mut machine, L2, desc_block(RAM_BASE + 0x20_0000));
    write_mmu_config(&mut machine, L0);
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(
        read64(&mut machine, RAM_BASE + 0x20_0000),
        0x1122_3344_5566_7788,
        "store via VA 0x8000_0000 lands on PA 0x4020_0000"
    );
    assert_eq!(read64(&mut machine, RESULT), 0x1122_3344_5566_7788, "readback");
}

#[test]
fn mmu_translation_fault() {
    let (mut machine, mut core) = core_with(P_FAULT_MAIN);
    load_words(&mut machine, RAM_BASE + 0x2200, P_FAULT_HANDLER);
    put(&mut machine, L0, desc_table(L1));
    put(&mut machine, L1 + 8, desc_block(RAM_BASE));
    write_mmu_config(&mut machine, L0);
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    let esr = read64(&mut machine, RESULT);
    assert_eq!(esr >> 26, 0x25, "data abort EC (current EL)");
    assert_eq!(esr & 0x3F, 0x05, "translation fault FSC (level 1)");
    assert_eq!(read64(&mut machine, RESULT + 8), 0x1_0000_0000, "FAR");
    assert_eq!(read64(&mut machine, RESULT + 0x20), 0x600D, "execution continued past fault");
}

#[test]
fn mmu_permission_fault() {
    let (mut machine, mut core) = core_with(P_PERM_MAIN);
    load_words(&mut machine, RAM_BASE + 0x2200, P_FAULT_HANDLER);
    put(&mut machine, L0, desc_table(L1));
    put(&mut machine, L1 + 8, desc_table(L2));
    put(&mut machine, L2, desc_block(RAM_BASE)); // 最初の2MBは identity block
    put(&mut machine, L2 + 8, desc_table(L3)); // VA 0x4020_0000〜
    put(&mut machine, L3, desc_page(RAM_BASE + 0x20_0000, 0b10)); // EL1 RO
    write_mmu_config(&mut machine, L0);
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    let esr = read64(&mut machine, RESULT);
    assert_eq!(esr >> 26, 0x25, "data abort EC (current EL)");
    assert_eq!(esr & 0x3F, 0x0F, "permission fault FSC (level 3)");
    assert_eq!(esr >> 6 & 1, 1, "WNR=1 (write fault)");
    assert_eq!(read64(&mut machine, RESULT + 8), RAM_BASE + 0x20_0000, "FAR");
    assert_eq!(read64(&mut machine, RESULT + 0x20), 0x600D, "continued");
}

#[test]
fn mmu_el0_access_and_fault() {
    let (mut machine, mut core) = core_with(P_EL0_MAIN);
    load_words(&mut machine, RAM_BASE + 0x2400, P_EL0_HANDLER);
    load_words(&mut machine, RAM_BASE + 0x60_0000, P_EL0_CODE);
    put(&mut machine, L0, desc_table(L1));
    put(&mut machine, L1 + 8, desc_table(L2));
    put(&mut machine, L2, desc_block(RAM_BASE));
    // VA 0x4040_0000（user page）と 0x4050_0000（EL1 only page）は同じL3配下
    put(&mut machine, L2 + 16, desc_table(L3));
    put(&mut machine, L3, desc_page(RAM_BASE + 0x40_0000, 0b01));
    put(&mut machine, L3 + 0x800, desc_page(RAM_BASE + 0x50_0000, 0b00));
    // VA 0x4060_0000（EL0コード）と 0x4070_0000（EL0スタック）
    put(&mut machine, L2 + 24, desc_table(L3B));
    put(&mut machine, L3B, desc_page(RAM_BASE + 0x60_0000, 0b01));
    put(&mut machine, L3B + 0x800, desc_page(RAM_BASE + 0x70_0000, 0b01));
    write_mmu_config(&mut machine, L0);
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(
        read64(&mut machine, RAM_BASE + 0x40_0000),
        0xABCD_BEEF,
        "EL0 wrote to user page"
    );
    let esr = read64(&mut machine, RESULT + 0x10);
    assert_eq!(esr >> 26, 0x24, "EL0 data abort EC");
    assert_eq!(esr & 0x3F, 0x0F, "permission fault at L3");
    assert_eq!(read64(&mut machine, RESULT + 0x18), RAM_BASE + 0x50_0000, "FAR is EL1 page");
}

// ---------- ④ GIC + タイマ割り込み（ベアメタル） ----------

#[test]
fn gic_timer_irq_baremetal() {
    let (mut machine, mut core) = core_with(P_TIMER_MAIN);
    load_words(&mut machine, RAM_BASE + 0x2280, P_TIMER_HANDLER);
    machine.attach_pl011(0x0900_0000, 33);
    let gic = core.gic_handle();
    machine
        .bus
        .map_device(0x0800_0000, 0x1_0000, Box::new(GicDistributor(gic.clone())));
    machine
        .bus
        .map_device(0x080A_0000, 0x2_0000, Box::new(GicRedistributor(gic)));
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(
        machine.take_uart_output(),
        b"TK",
        "timer IRQ handler prints T, main prints K"
    );
}

#[test]
fn bitmask_immediate_vectors() {
    use goma_core::cpu::arm64::decode_bitmask;
    // (n, immr, imms, is32) -> mask。実カーネルで踏んだ 0x926ba861 由来を含む
    let cases: &[(bool, u32, u32, bool, u64)] = &[
        (true, 43, 42, false, 0xFFFF_FFFF_FFE0_0000), // and x1, x3, #~PMD_MASK
        (true, 0, 1, false, 0x3),                     // orr x12, x12, #3
        (true, 0, 26, false, 0x7FF_FFFF),             // 27 ones
        (true, 0, 42, false, 0x7FF_FFFF_FFFF),        // 43 ones
        // 以下は keystone の実エンコーディングから採取したベクトル
        (true, 0, 7, false, 0xFF),
        (false, 8, 39, false, 0xFF00_FF00_FF00_FF00),
        (false, 0, 60, false, 0x5555_5555_5555_5555),
        (false, 4, 32, false, 0x1000_1000_1000_1000),
        (true, 1, 0, false, 0x8000_0000_0000_0000),
        (true, 0, 62, false, 0x7FFF_FFFF_FFFF_FFFF),
    ];
    for (i, &(n, immr, imms, is32, want)) in cases.iter().enumerate() {
        let got = decode_bitmask(n, immr, imms, is32);
        assert_eq!(got, Some(want), "case {i}: n={n} immr={immr} imms={imms}");
    }
}

#[test]
fn arm64_regression_adrp_ldur_csinc() {
    let (mut machine, mut core) = core_with(P_REGRESSION);
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(read64(&mut machine, RESULT), 0, "adrp/ldur/csinc regression");
}

#[test]
fn arm64_regression_ubfm_lsl_chain() {
    let prog: &[u32] = &[0xD2810001, 0xF2BE4001, 0xD2A8001B, 0x9140077B, 0xD35B7433, 0x8B130673, 0xD37DF273, 0xF9000373, 0xD2800100, 0xF2B08000, 0xD4000003];
    let (mut machine, mut core) = core_with(prog);
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(read64(&mut machine, RESULT), 144, "ubfx/add/lsl chain: (esr>>27 & 7) * 24");
}

#[test]
fn arm64_regression_cmp_bhi_boundary() {
    // カーネル __tlbi_range の境界判定（実ワード 0x710F3E7F = cmp w19, #0x3cf）:
    // w19 = 0x3CF-1 = 974 < 975 なので借りが発生し C=0 → b.hi は取られないのが正しい。
    let prog: &[u32] = &[
        0xD2A8001B, // movz x27, #0x4000, lsl #16
        0x9140077B, // add x27, x27, #0x1000  -> RESULT
        0x528079F3, // movz w19, #0x3cf
        0x51000673, // sub w19, w19, #1
        0x710F3E7F, // cmp w19, #0x3cf（カーネル実ワード）
        0x54000068, // b.hi +3 -> bad
        0xD2800005, // movz x5, #0（good）
        0x14000002, // b +2 -> store
        0xD2800025, // bad: movz x5, #1
        0xF9000365, // str x5, [x27]
        0xD2800100, 0xF2B08000, 0xD4000003, // PSCI SYSTEM_OFF
    ];
    let (mut machine, mut core) = core_with(prog);
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(read64(&mut machine, RESULT), 0, "cmp/b.hi boundary: 974 vs 975 must not take HI");
}

#[test]
fn arm64_regression_hash_index_chain() {
    // カーネル 0x1450e8〜 の実ワード列: mask=(1<<[x19])-1; idx=(key&mask)*24。
    // [x19]=12, key=0xfffff000 → key&mask=0 → idx=0 が正しい。
    // 配置: x27=RESULT ページ。構造体は RESULT+0x100、表は RESULT+0x200。
    let prog: &[u32] = &[
        0xD2A8001B, 0x9140077B, 0xD2800183, 0xF9008363, 0x91080360, 0xF9008760, 0x91040373,
        0xD29E0014, 0xF2BFFFF4, // x20 = 0xfffff000
        0xB9400262, 0x52800021, 0xF9400660, 0x1AC22021, 0x51000421, 0x8A140021, 0x8B010421,
        0xD37DF021, // カーネル実ワード列（0x1450e8〜0x145104）
        0xF9000361, // str x1, [x27] -> RESULT
        0xD2800100, 0xF2B08000, 0xD4000003, // PSCI SYSTEM_OFF
    ];
    let (mut machine, mut core) = core_with(prog);
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(read64(&mut machine, RESULT), 0, "hash index chain: (0xfffff000 & 0xfff) * 24 == 0");
}

#[test]
fn arm64_regression_prfm_register_offset_is_nop() {
    // カーネル実ワード 0xF8A06B70 = prfm pstl1keep, [x27, x0]。
    // PRFM はヒント命令：未マップアドレスでも例外にならず NOP として進む。
    let prog: &[u32] = &[
        0xD2A8001B, 0x9140077B, // x27 = RESULT
        0xD2800000, // movz x0, #0
        0xF8A06B70, // prfm pstl1keep, [x27, x0]（カーネル実ワード）
        0xD28000A5, // movz x5, #5
        0xF9000365, // str x5, [x27]
        0xD2800100, 0xF2B08000, 0xD4000003, // PSCI SYSTEM_OFF
    ];
    let (mut machine, mut core) = core_with(prog);
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(read64(&mut machine, RESULT), 5, "prfm reg-offset must be a nop");
}

#[test]
fn gic_distributor_indexing_matches_intid() {
    // GICD MMIO のレジスタ番号と内部表現 word[intid/32] の一致を固定する。
    // ISENABLER1 (0x104) の bit1 = INTID 33（PL011 の SPI）。
    // 末尾レジスタ IGROUPR31 (0xFC) への書き込みで境界を越えないことも確認。
    use goma_core::cpu::arm64::gic::{GicDistributor, GicV3};
    use std::cell::RefCell;
    use std::rc::Rc;
    let shared = Rc::new(RefCell::new(GicV3::new()));
    let mut dist = GicDistributor(shared.clone());
    dist.write(0x104, 4, 0b10).unwrap();
    assert_eq!(dist.read(0x104, 4).unwrap(), 0b10, "ISENABLER1 readback");
    assert_eq!(dist.read(0x100, 4).unwrap(), 0, "ISENABLER0 must stay clear");
    dist.write(0xFC, 4, 0xFFFF_FFFF).unwrap();
    assert_eq!(dist.read(0xFC, 4).unwrap(), 0xFFFF_FFFF, "IGROUPR31 readback");
    // PIDR2 は 0xFFE8（GICv3 = ArchRev 3）
    assert_eq!(dist.read(0xFFE8, 4).unwrap() & 0xF0, 0x30, "GICD_PIDR2 ArchRev");
}

#[test]
fn arm64_regression_mvni_routing() {
    // カーネル起動後にユーザ空間が踏んだ実ワード 0x2F000403 = mvni v3.2s, #0。
    // top byte 0x2F（U=1, Q=0 の SIMD modified immediate）が FpSimd へ
    // ルーティングされず未デコードになっていた。結果は v3 = 全ビット1（32bit×2）。
    let prog: &[u32] = &[
        0xD2A8001B, 0x9140077B, // x27 = RESULT
        0x2F000403, // mvni v3.2s, #0
        0x9E660065, // mov x5, v3.d[0]（umov）— 検証用
        0xF9000365, // str x5, [x27]
        0xD2800100, 0xF2B08000, 0xD4000003, // PSCI SYSTEM_OFF
    ];
    let (mut machine, mut core) = core_with(prog);
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(read64(&mut machine, RESULT), 0xFFFF_FFFF_FFFF_FFFF, "mvni v3.2s,#0 -> all ones");
}

#[test]
fn arm64_regression_sshll() {
    // シェルが踏んだ実ワード 0x0F20A400 = sshll v0.2d, v0.2s, #0（Q=0 形）。
    // v0.2s = [0xFFFFFFFF, 0x00000002] → 低レーンは符号拡張で 0xFFFFFFFFFFFFFFFF。
    let prog: &[u32] = &[
        0xD2A8001B, 0x9140077B, // x27 = RESULT
        0xD2BFFFE5, 0xF29FFFE5, 0xF2C00045, // x5 = 0x00000002_FFFFFFFF
        0x4E081CA0, // mov v0.d[0], x5
        0x0F20A400, // sshll（カーネル/シェル実ワード）
        0x4E083C05, // mov x5, v0.d[0]
        0xF9000365, // str x5, [x27]
        0xD2800100, 0xF2B08000, 0xD4000003, // PSCI SYSTEM_OFF
    ];
    let (mut machine, mut core) = core_with(prog);
    assert_eq!(run_to_halt(&mut machine, &mut core), SliceOutcome::Halted);
    assert_eq!(read64(&mut machine, RESULT), 0xFFFF_FFFF_FFFF_FFFF, "sshll sign extension");
}
