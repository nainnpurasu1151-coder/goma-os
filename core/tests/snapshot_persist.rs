//! スナップショット永続化（バイト列形式）のテスト（設計書 §4.4 / §7）。
//!
//! 検証対象： バイト列への変換・復元（ゼロページ省略を含む）、
//! 形式バージョン不一致と欠損の明示的失敗、入力ログカーソルの復元、
//! 復元後の続行が中断なしの実行と一致すること。

use goma_core::cpu::riscv::RiscVCore;
use goma_core::cpu::SliceOutcome;
use goma_core::engine::Engine;
use goma_core::error::GomaError;
use goma_core::machine::control::{InputEventKind, SNAPSHOT_FORMAT_VERSION};
use goma_core::machine::{Machine, MachineDefinition};
use goma_core::persist::{boot_id, decode_persist, encode_persist, PersistError};

const RAM_BASE: u64 = 0x8000_0000;
const EBREAK: u32 = 0x0010_0073;

fn i_type(op: u32, funct3: u32, rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | op
}

fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    i_type(0x13, 0, rd, rs1, imm)
}

fn add(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (rs2 << 20) | (rs1 << 15) | (rd << 7) | 0x33
}

fn lui(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0x37
}

fn slli(rd: u32, rs1: u32, shamt: i32) -> u32 {
    i_type(0x13, 1, rd, rs1, shamt)
}

fn srli(rd: u32, rs1: u32, shamt: i32) -> u32 {
    i_type(0x13, 5, rd, rs1, shamt)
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

fn sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
    s_type(3, rs2, rs1, imm)
}

fn engine_with(program: &[u32]) -> Engine {
    let def = MachineDefinition::riscv_reference();
    let machine = Machine::from_definition(&def);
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
        addi(1, 0, 0),
        addi(2, 0, 1),
        addi(3, 0, 11),
        add(1, 1, 2),
        addi(2, 2, 1),
        blt(2, 3, -8),
        lui(4, 0x80001),
        slli(4, 4, 32),
        srli(4, 4, 32),
        sd(1, 4, 0),
        EBREAK,
    ]
}

fn run_to_halt(engine: &mut Engine) {
    loop {
        match engine.run_slice(4096).unwrap() {
            SliceOutcome::Halted => break,
            SliceOutcome::SliceExhausted => continue,
            SliceOutcome::WaitingForInterrupt => break,
        }
    }
}

#[test]
fn snapshot_bytes_round_trip_continues_identically() {
    let mut engine = engine_with(&program_sum());
    // 途中まで実行してからバイト列へ保存する。
    let _ = engine.run_slice(5).unwrap();
    let bytes = engine.snapshot_bytes();
    // 別エンジン（同じプログラムを載せた初期状態）へバイト列から復元する。
    let mut restored = engine_with(&program_sum());
    restored.restore_bytes(&bytes).unwrap();
    // 両方を最後まで走らせ、最終状態が完全一致することを確認する。
    run_to_halt(&mut engine);
    run_to_halt(&mut restored);
    let final1 = engine.snapshot();
    let final2 = restored.snapshot();
    assert_eq!(final1.cpu_state, final2.cpu_state);
    assert_eq!(final1.ram, final2.ram);
    assert_eq!(final1.cycle, final2.cycle);
    assert_eq!(engine.total_executed, restored.total_executed);
}

#[test]
fn snapshot_bytes_zero_pages_are_skipped() {
    let def = MachineDefinition::riscv_reference();
    let mut machine = Machine::from_definition(&def);
    // 16MB の RAM のうち、2ページだけに非ゼロを書く。
    machine.bus.write(RAM_BASE + 0x1000, 8, 0x1122_3344_5566_7788).unwrap();
    machine
        .bus
        .write(RAM_BASE + 0x800000 + 0x2000, 8, 0x99aa_bbcc_ddee_ff00)
        .unwrap();
    let mut engine = Engine::new(machine, Box::new(RiscVCore::new()));
    engine.reset(def.ram_base).unwrap();
    let bytes = engine.snapshot_bytes();
    // ゼロページ省略により、RAM 全量（16MB）より十分小さいこと。
    assert!(
        bytes.len() < 128 * 1024,
        "encoded snapshot too large: {} bytes",
        bytes.len()
    );
    // 復元して RAM が完全一致すること。
    let mut restored = engine_with(&[]);
    restored.restore_bytes(&bytes).unwrap();
    let snap1 = engine.snapshot();
    let snap2 = restored.snapshot();
    assert_eq!(snap1.ram, snap2.ram);
}

#[test]
fn snapshot_bytes_version_mismatch_fails() {
    let mut engine = engine_with(&program_sum());
    let _ = engine.run_slice(3).unwrap();
    let mut bytes = engine.snapshot_bytes();
    // 正本形式バージョン（"GSNP" の直後、オフセット 4..8）を書き換える。
    bytes[4] = 99;
    let mut restored = engine_with(&program_sum());
    assert_eq!(
        restored.restore_bytes(&bytes),
        Err(GomaError::SnapshotVersionMismatch {
            expected: SNAPSHOT_FORMAT_VERSION,
            found: 99
        })
    );
}

#[test]
fn snapshot_bytes_bad_magic_fails() {
    let mut engine = engine_with(&program_sum());
    let _ = engine.run_slice(3).unwrap();
    let mut bytes = engine.snapshot_bytes();
    bytes[0] = b'X';
    let mut restored = engine_with(&program_sum());
    assert!(matches!(
        restored.restore_bytes(&bytes),
        Err(GomaError::Fault(_))
    ));
}

#[test]
fn snapshot_bytes_truncated_fails() {
    let mut engine = engine_with(&program_sum());
    let _ = engine.run_slice(3).unwrap();
    let bytes = engine.snapshot_bytes();
    let truncated = &bytes[..bytes.len() / 2];
    let mut restored = engine_with(&program_sum());
    assert!(matches!(
        restored.restore_bytes(truncated),
        Err(GomaError::Fault(_))
    ));
}

#[test]
fn snapshot_bytes_trailing_garbage_fails() {
    let mut engine = engine_with(&program_sum());
    let _ = engine.run_slice(3).unwrap();
    let mut bytes = engine.snapshot_bytes();
    bytes.extend_from_slice(b"GARBAGE");
    let mut restored = engine_with(&program_sum());
    assert!(matches!(
        restored.restore_bytes(&bytes),
        Err(GomaError::Fault(_))
    ));
}

#[test]
fn persist_envelope_round_trip() {
    let mut engine = engine_with(&program_sum());
    let _ = engine.run_slice(5).unwrap();
    let snap = engine.snapshot();
    let bid = boot_id(b"kernel-image-bytes", b"initramfs-bytes");
    let blob = encode_persist(&snap, bid);
    // 圧縮されていること（正本より小さい。RAM はほぼゼロのため）。
    assert!(blob.len() < snap.to_bytes().len());
    let decoded = decode_persist(&blob, bid).unwrap();
    assert_eq!(decoded.cycle, snap.cycle);
    assert_eq!(decoded.cpu_state, snap.cpu_state);
    assert_eq!(decoded.ram, snap.ram);
    assert_eq!(decoded.input_log.events().len(), 0);
}

#[test]
fn persist_envelope_boot_id_mismatch_fails() {
    let mut engine = engine_with(&program_sum());
    let _ = engine.run_slice(3).unwrap();
    let snap = engine.snapshot();
    let blob = encode_persist(&snap, boot_id(b"kernel-A", b"initrd-A"));
    // カーネルが差し替わった想定： 別 boot_id では復元できない。
    assert!(matches!(
        decode_persist(&blob, boot_id(b"kernel-B", b"initrd-A")),
        Err(PersistError::BootIdMismatch)
    ));
}

#[test]
fn persist_envelope_corrupt_payload_fails() {
    let mut engine = engine_with(&program_sum());
    let _ = engine.run_slice(3).unwrap();
    let snap = engine.snapshot();
    let bid = boot_id(b"kernel", b"initrd");
    let mut blob = encode_persist(&snap, bid);
    // ペイロード（ヘッダの後ろ）を壊す。zlib チェックサムで検出される。
    let last = blob.len() - 1;
    blob[last] ^= 0xff;
    assert!(matches!(
        decode_persist(&blob, bid),
        Err(PersistError::Corrupt(_))
    ));
}

#[test]
fn persist_envelope_version_mismatch_fails() {
    let mut engine = engine_with(&program_sum());
    let _ = engine.run_slice(3).unwrap();
    let snap = engine.snapshot();
    let bid = boot_id(b"kernel", b"initrd");
    let mut blob = encode_persist(&snap, bid);
    // 永続化形式バージョン（オフセット 4..8）を書き換える。
    blob[4] = 99;
    assert!(matches!(
        decode_persist(&blob, bid),
        Err(PersistError::PersistVersionMismatch {
            expected: 1,
            found: 99
        })
    ));
}

#[test]
fn snapshot_bytes_input_log_cursor_restored() {
    let mut engine = engine_with(&program_sum());
    // 入力イベントを記録してから実行し、カーソルが進んだ状態で保存する。
    // 参考マシンにはキーボードが無いため、UART 受信イベントで検証する
    // （カーソルの意味論はイベント種別によらない）。
    engine.record_input(InputEventKind::UartRx(b'A'));
    engine.record_input(InputEventKind::UartRx(b'B'));
    engine.record_input(InputEventKind::UartRx(b'C'));
    let _ = engine.run_slice(4).unwrap();
    let delivered_before = engine.machine.input_log.delivered_count();
    let events_before = engine.machine.input_log.events().len();
    assert_eq!(events_before, 3);
    let bytes = engine.snapshot_bytes();
    let mut restored = engine_with(&program_sum());
    restored.restore_bytes(&bytes).unwrap();
    assert_eq!(
        restored.machine.input_log.delivered_count(),
        delivered_before
    );
    assert_eq!(restored.machine.input_log.events().len(), 3);
    // 復元後も新しい入力が追加で記録でき、続行できること。
    restored.record_input(InputEventKind::UartRx(b'B'));
    assert_eq!(restored.machine.input_log.events().len(), 4);
    run_to_halt(&mut engine);
    run_to_halt(&mut restored);
    let final1 = engine.snapshot();
    let final2 = restored.snapshot();
    assert_eq!(final1.cpu_state, final2.cpu_state);
    assert_eq!(final1.ram, final2.ram);
    assert_eq!(final1.cycle, final2.cycle);
}
