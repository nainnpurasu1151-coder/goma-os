//! P1統合テスト（設計書 §10 P1完了条件 / §9 テストの規律）。
//!
//! 検証対象： 共通マシン層（アドレス空間・UART・タイマ・割り込み配送）、
//! 制御層（仮想時計・入力ログ・スナップショット・決定的再生・観測ダンプ）、
//! そしてそれらを駆動するRISC-V参考コアの最小実行系。

use goma_core::cpu::riscv::RiscVCore;
use goma_core::cpu::{CpuCore, SliceOutcome};
use goma_core::engine::Engine;
use goma_core::error::GomaError;
use goma_core::machine::control::InputEventKind;
use goma_core::machine::{Machine, MachineDefinition};

const RAM_BASE: u64 = 0x8000_0000;
const UART_BASE: u64 = 0x1000_0000;
const TIMER_BASE: u64 = 0x1000_1000;
const UART_IRQ: u32 = 1;
const TIMER_IRQ: u32 = 2;

const EBREAK: u32 = 0x0010_0073;
const WFI: u32 = 0x1050_0073;

// ---- RISC-V命令エンコーダ（テストプログラム組み立て用） ----

fn i_type(op: u32, funct3: u32, rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | op
}

fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    i_type(0x13, 0, rd, rs1, imm)
}

fn andi(rd: u32, rs1: u32, imm: i32) -> u32 {
    i_type(0x13, 7, rd, rs1, imm)
}

fn slli(rd: u32, rs1: u32, shamt: i32) -> u32 {
    i_type(0x13, 1, rd, rs1, shamt)
}

fn srli(rd: u32, rs1: u32, shamt: i32) -> u32 {
    i_type(0x13, 5, rd, rs1, shamt)
}

fn lbu(rd: u32, rs1: u32, imm: i32) -> u32 {
    i_type(0x03, 4, rd, rs1, imm)
}

fn add(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (rs2 << 20) | (rs1 << 15) | (rd << 7) | 0x33
}

fn lui(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0x37
}

fn b_type(funct3: u32, rs1: u32, rs2: u32, offset: i32) -> u32 {
    let imm = offset as u32;
    (((imm >> 12) & 1) << 31)
        | (((imm >> 5) & 0x3f) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | (((imm >> 1) & 0xf) << 8)
        | (((imm >> 11) & 1) << 7)
        | 0x63
}

fn beq(rs1: u32, rs2: u32, offset: i32) -> u32 {
    b_type(0, rs1, rs2, offset)
}

fn bne(rs1: u32, rs2: u32, offset: i32) -> u32 {
    b_type(1, rs1, rs2, offset)
}

fn blt(rs1: u32, rs2: u32, offset: i32) -> u32 {
    b_type(4, rs1, rs2, offset)
}

fn s_type(funct3: u32, rs2: u32, rs1: u32, imm: i32) -> u32 {
    let imm = imm as u32;
    (((imm >> 5) & 0x7f) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | ((imm & 0x1f) << 7)
        | 0x23
}

fn sb(rs2: u32, rs1: u32, imm: i32) -> u32 {
    s_type(0, rs2, rs1, imm)
}

fn sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
    s_type(3, rs2, rs1, imm)
}

// ---- セットアップ ----

fn engine_with(program: &[u32]) -> Engine {
    let def = MachineDefinition::riscv_reference();
    let mut machine = Machine::from_definition(&def);
    let bytes: Vec<u8> = program.iter().flat_map(|w| w.to_le_bytes()).collect();
    machine
        .bus
        .ram_mut()
        .load_image(def.ram_base, &bytes)
        .unwrap();
    let mut engine = Engine::new(machine, Box::new(RiscVCore::new()));
    engine.reset(def.ram_base).unwrap();
    engine
}

/// 1 + 2 + … + 10 を計算して RAM へ書き、EBREAKで止まるプログラム。
fn program_sum() -> Vec<u32> {
    vec![
        addi(1, 0, 0),   // sum = 0
        addi(2, 0, 1),   // i = 1
        addi(3, 0, 11),  // limit
        add(1, 1, 2),    // loop: sum += i
        addi(2, 2, 1),   // i += 1
        blt(2, 3, -8),   // if i < limit goto loop
        lui(4, 0x80001), // LUIはRV64で符号拡張される（仕様通り）
        slli(4, 4, 32),  // 上位ビットを落として 0x8000_1000 を得る
        srli(4, 4, 32),
        sd(1, 4, 0), // store sum
        EBREAK,
    ]
}

/// UARTへ 'A' から 'Z' までを順に書くプログラム。
fn program_alphabet() -> Vec<u32> {
    vec![
        lui(5, 0x10000), // uart base
        addi(6, 0, 65),  // 'A'
        addi(7, 0, 91),  // 'Z' + 1
        sb(6, 5, 0),     // loop: THR = ch
        addi(6, 6, 1),
        blt(6, 7, -8), // if ch < 91 goto loop
        EBREAK,
    ]
}

/// UART受信をポーリングし、受信バイトに +1 して送り返す（3バイトで終了）。
fn program_echo_plus1() -> Vec<u32> {
    vec![
        lui(5, 0x10000),  // uart base
        addi(6, 0, 3),    // remaining = 3
        lbu(7, 5, 5),     // poll: LSR
        andi(7, 7, 1),
        beq(7, 0, -8),    // if no data goto poll
        lbu(8, 5, 0),     // RBR
        addi(8, 8, 1),    // +1
        sb(8, 5, 0),      // THR
        addi(6, 6, -1),
        bne(6, 0, -28),   // if remaining != 0 goto poll
        EBREAK,
    ]
}

// ---- マシン層： メモリとアドレス空間 ----

#[test]
fn ram_read_write_and_bounds() {
    let def = MachineDefinition::riscv_reference();
    let mut machine = Machine::from_definition(&def);
    machine.bus.write(RAM_BASE + 0x40, 8, 0xdead_beef_cafe_f00d).unwrap();
    assert_eq!(machine.bus.read(RAM_BASE + 0x40, 8).unwrap(), 0xdead_beef_cafe_f00d);
    assert_eq!(machine.bus.read(RAM_BASE + 0x40, 2).unwrap(), 0xf00d);
    // 範囲外は明示的に失敗する（黙って0を読まない）。
    assert_eq!(
        machine.bus.read(RAM_BASE + def.ram_size as u64, 8),
        Err(GomaError::AddressOutOfRange {
            addr: RAM_BASE + def.ram_size as u64
        })
    );
}

#[test]
fn unmapped_address_fails_explicitly() {
    let def = MachineDefinition::riscv_reference();
    let mut machine = Machine::from_definition(&def);
    // RAMでもデバイスでもない区間。
    assert!(matches!(
        machine.bus.read(0x5000_0000, 4),
        Err(GomaError::AddressOutOfRange { .. })
    ));
    assert!(matches!(
        machine.bus.write(0x5000_0000, 4, 1),
        Err(GomaError::AddressOutOfRange { .. })
    ));
}

// ---- マシン層： UARTとタイマ、割り込み配送 ----

#[test]
fn uart_tx_rx_and_irq() {
    let def = MachineDefinition::riscv_reference();
    let mut machine = Machine::from_definition(&def);

    // 送信： THRへ書くとホスト回収用出力になる。
    machine.bus.write(UART_BASE, 1, b'X' as u64).unwrap();
    assert_eq!(machine.take_uart_output(), b"X");

    // 受信： 注入すると LSR bit0 が立ち、RBRで読める。
    machine.inject_uart_rx(b'k');
    assert_eq!(machine.bus.read(UART_BASE + 5, 1).unwrap() & 1, 1);
    assert_eq!(machine.bus.read(UART_BASE, 1).unwrap(), b'k' as u64);
    assert_eq!(machine.bus.read(UART_BASE + 5, 1).unwrap() & 1, 0);

    // 割り込み： IER bit0 を立てた状態で受信すると線が上がる。
    machine.bus.write(UART_BASE + 1, 1, 1).unwrap();
    machine.inject_uart_rx(b'z');
    machine.poll_irqs();
    assert!(machine.irq_lines.is_asserted(UART_IRQ));
}

#[test]
fn timer_irq_fires_at_compare() {
    let def = MachineDefinition::riscv_reference();
    let mut machine = Machine::from_definition(&def);
    machine.bus.write(TIMER_BASE + 8, 8, 100).unwrap(); // compare = 100
    machine.bus.tick_all(99);
    machine.poll_irqs();
    assert!(!machine.irq_lines.is_asserted(TIMER_IRQ));
    machine.bus.tick_all(1);
    machine.poll_irqs();
    assert!(machine.irq_lines.is_asserted(TIMER_IRQ));
    // タイマの現在値はバスからも読める。
    assert_eq!(machine.bus.read(TIMER_BASE, 8).unwrap(), 100);
}

// ---- RISC-V参考コア： 実行系 ----

#[test]
fn riscv_sum_program() {
    let mut engine = engine_with(&program_sum());
    let outcome = engine.run_until_stop(100_000).unwrap();
    assert_eq!(outcome, SliceOutcome::Halted);
    // 合計 55 が RAM の 0x8000_1000 に書かれている。
    assert_eq!(engine.machine.bus.read(0x8000_1000, 8).unwrap(), 55);
    // 仮想時計は実行命令数だけ進んでいる（0ではない）。
    assert!(engine.machine.clock.now() > 0);
}

#[test]
fn riscv_unimplemented_instructions_fail_explicitly() {
    // CSRRW（CSR命令）: 未実装として失敗する。
    let csrrw = 0xC000_1073u32;
    let mut engine = engine_with(&[csrrw]);
    assert!(matches!(
        engine.run_slice(16),
        Err(GomaError::Unimplemented(_))
    ));

    // MUL（M拡張）: 未実装として失敗する。
    let mul = (1 << 25) | (3 << 20) | (2 << 15) | (1 << 7) | 0x33;
    let mut engine = engine_with(&[mul]);
    assert!(matches!(
        engine.run_slice(16),
        Err(GomaError::Unimplemented(_))
    ));

    // ECALL: 特権・トラップ機構は未実装として失敗する。
    let mut engine = engine_with(&[0x0000_0073]);
    assert!(matches!(
        engine.run_slice(16),
        Err(GomaError::Unimplemented(_))
    ));
}

#[test]
fn riscv_illegal_opcode_is_fault() {
    let mut engine = engine_with(&[0xFFFF_FFFF]);
    assert!(matches!(engine.run_slice(16), Err(GomaError::Fault(_))));
}

#[test]
fn timer_irq_reaches_core_via_engine() {
    // タイマに compare=3 を設定し、WFIで待つプログラム。
    let program = vec![
        lui(5, 0x10001), // timer base = 0x1000_1000
        addi(6, 0, 3),
        sd(6, 5, 8), // compare = 3
        WFI,
        EBREAK,
    ];
    let mut engine = engine_with(&program);
    let outcome = engine.run_slice(64).unwrap();
    assert_eq!(outcome, SliceOutcome::WaitingForInterrupt);
    // コア状態の末尾8バイト（irq_lines）にタイマ線（bit2）が立っている。
    let state = engine.core.save_state();
    let irq = u64::from_le_bytes(state[state.len() - 8..].try_into().unwrap());
    assert_ne!(irq & (1 << TIMER_IRQ), 0);
}

// ---- 制御層： スナップショットと巻き戻し ----

#[test]
fn snapshot_restore_continues_identically() {
    let mut engine = engine_with(&program_alphabet());
    engine.run_slice(10).unwrap();
    let output_len_at_snapshot = engine.output.len();
    let snapshot = engine.snapshot();

    // そのまま最後まで実行した結果。
    let outcome1 = engine.run_until_stop(100_000).unwrap();
    let final1 = engine.snapshot();
    let output1 = engine.output.clone();

    // 巻き戻して、同じ続きを実行する。
    engine.restore(&snapshot).unwrap();
    let outcome2 = engine.run_until_stop(100_000).unwrap();
    let final2 = engine.snapshot();

    assert_eq!(outcome1, SliceOutcome::Halted);
    assert_eq!(outcome2, SliceOutcome::Halted);
    // 最終状態（CPU・RAM・デバイス・仮想時刻）が完全一致する。
    assert_eq!(final1.cpu_state, final2.cpu_state);
    assert_eq!(final1.ram, final2.ram);
    assert_eq!(final1.device_states, final2.device_states);
    assert_eq!(final1.cycle, final2.cycle);
    // 巻き戻し後の続きの出力は、1回目の続きと一致する。
    let suffix2 = &engine.output[output1.len()..];
    assert_eq!(suffix2, &output1[output_len_at_snapshot..]);
    assert_eq!(output1, b"ABCDEFGHIJKLMNOPQRSTUVWXYZ");
}

#[test]
fn snapshot_version_mismatch_fails() {
    let mut engine = engine_with(&program_sum());
    let mut snapshot = engine.snapshot();
    snapshot.format_version = 999;
    assert!(matches!(
        engine.restore(&snapshot),
        Err(GomaError::SnapshotVersionMismatch { .. })
    ));
}

// ---- 制御層： 決定的再生（入力ログ） ----

#[test]
fn deterministic_replay_with_input_log() {
    // ライブ実行： 入力を記録しながらエコープログラムを動かす。
    let mut engine = engine_with(&program_echo_plus1());
    engine.record_input(InputEventKind::UartRx(b'a'));
    engine.record_input(InputEventKind::UartRx(b'b'));
    engine.record_input(InputEventKind::UartRx(b'c'));
    let outcome = engine.run_until_stop(1_000_000).unwrap();
    assert_eq!(outcome, SliceOutcome::Halted);
    assert_eq!(engine.output, b"bcd");
    let recorded_log = engine.machine.input_log.events().to_vec();
    let final_dump1 = engine.dump_state();
    let final_snapshot1 = engine.snapshot();

    // 再生： 記録済みログを読み込んだ新エンジンで同じ実行を再現する。
    let mut replay = engine_with(&program_echo_plus1());
    for event in &recorded_log {
        replay.machine.input_log.record(*event);
    }
    let outcome = replay.run_until_stop(1_000_000).unwrap();
    assert_eq!(outcome, SliceOutcome::Halted);
    assert_eq!(replay.output, b"bcd");
    // 最終状態と観測ダンプが完全一致する（決定的実行、§4.3）。
    assert_eq!(replay.dump_state(), final_dump1);
    let final_snapshot2 = replay.snapshot();
    assert_eq!(final_snapshot1.cpu_state, final_snapshot2.cpu_state);
    assert_eq!(final_snapshot1.ram, final_snapshot2.ram);
    assert_eq!(final_snapshot1.cycle, final_snapshot2.cycle);
}

#[test]
fn input_log_keeps_record_after_delivery() {
    let def = MachineDefinition::riscv_reference();
    let mut machine = Machine::from_definition(&def);
    use goma_core::machine::control::InputEvent;
    machine.input_log.record(InputEvent {
        at_cycle: 5,
        kind: InputEventKind::UartRx(b'x'),
    });
    machine.input_log.record(InputEvent {
        at_cycle: 10,
        kind: InputEventKind::UartRx(b'y'),
    });
    assert!(machine.input_log.next_due(4).is_none());
    assert_eq!(machine.input_log.next_due(5).unwrap().at_cycle, 5);
    assert!(machine.input_log.next_due(9).is_none());
    assert_eq!(machine.input_log.next_due(10).unwrap().at_cycle, 10);
    // 配送しても記録は残る（再生に使える）。
    assert_eq!(machine.input_log.events().len(), 2);
    assert_eq!(machine.input_log.delivered_count(), 2);
}

// ---- 制御層： コア状態の往復と観測 ----

#[test]
fn riscv_core_state_roundtrip() {
    let mut engine = engine_with(&program_sum());
    engine.run_slice(7).unwrap();
    let saved = engine.core.save_state();
    let dump_before = engine.core.dump_state();

    // 状態を壊してから復元すると、ダンプが元に戻る。
    engine.core.reset(RAM_BASE).unwrap();
    assert_ne!(engine.core.dump_state(), dump_before);
    engine.core.load_state(&saved).unwrap();
    assert_eq!(engine.core.dump_state(), dump_before);

    // 長さの合わない状態は明示的に失敗する。
    assert!(engine.core.load_state(&[0u8; 8]).is_err());
}

#[test]
fn observation_dump_has_no_side_effects() {
    let mut engine = engine_with(&program_sum());
    engine.run_slice(5).unwrap();
    let dump1 = engine.dump_state();
    let dump2 = engine.dump_state();
    assert_eq!(dump1, dump2);
    assert!(dump1.contains("cycle="));
    // ダンプ後も実行は正しく続く。
    let outcome = engine.run_until_stop(100_000).unwrap();
    assert_eq!(outcome, SliceOutcome::Halted);
}
