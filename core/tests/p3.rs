//! P3検証テスト（設計書 §10 P3 / §9 テストの規律）。
//!
//! 段階： ①virtio-mmio レジスタ → ②virtio-input コンフィグ空間 →
//! ③virtqueue 経由のイベント配送（eventq / statusq）→ ④スナップショット
//! 往復 → ⑤エンジン経由のキー入力ログ決定的再生 → ⑥gfx用 FDT の中身。
//! 実カーネルでの画面表示そのものは `src/bin/boot-arm64-gfx.rs` で行い、
//! 到達点は PROGRESS.md に実測で記録する（テストはフィクスチャに依存させない）。

use std::cell::RefCell;
use std::rc::Rc;

use goma_core::cpu::CpuCore;
use goma_core::engine::Engine;
use goma_core::error::GomaError;
use goma_core::machine::bus::BusDevice;
use goma_core::machine::control::InputEventKind;
use goma_core::machine::memory::Ram;
use goma_core::machine::virtio::{VirtioInputKeyboard, VirtioMmio};
use goma_core::machine::Machine;
use goma_core::virt::{
    build_fdt_gfx, build_virt_machine_p3, FB_BASE, FB_SIZE, GFX_RAM_SIZE, RAM_BASE,
};

const RAM_SIZE: usize = 1024 * 1024;
const DESC: u64 = RAM_BASE + 0x1_0000;
const AVAIL: u64 = RAM_BASE + 0x1_1000;
const USED: u64 = RAM_BASE + 0x1_2000;
const BUF0: u64 = RAM_BASE + 0x2_0000;
const BUF1: u64 = RAM_BASE + 0x2_1000;

fn device() -> (VirtioMmio<VirtioInputKeyboard>, Rc<RefCell<Ram>>) {
    let ram = Rc::new(RefCell::new(Ram::new(RAM_BASE, RAM_SIZE)));
    (VirtioMmio::new(VirtioInputKeyboard::new(), ram.clone()), ram)
}

fn ram_write(ram: &Rc<RefCell<Ram>>, addr: u64, size: u8, value: u64) {
    ram.borrow_mut().write(addr, size, value).unwrap();
}

fn ram_read(ram: &Rc<RefCell<Ram>>, addr: u64, size: u8) -> u64 {
    ram.borrow().read(addr, size).unwrap()
}

/// デスクリプタ1個を書く。
fn write_desc(ram: &Rc<RefCell<Ram>>, index: u64, addr: u64, len: u32, flags: u16) {
    let base = DESC + index * 16;
    ram_write(ram, base, 8, addr);
    ram_write(ram, base + 8, 4, len as u64);
    ram_write(ram, base + 12, 2, flags as u64);
    ram_write(ram, base + 14, 2, 0);
}

/// avail リングへ head インデックス列を投稿する。
fn post_avail(ram: &Rc<RefCell<Ram>>, heads: &[u16]) {
    for (i, &h) in heads.iter().enumerate() {
        ram_write(ram, AVAIL + 4 + i as u64 * 2, 2, h as u64);
    }
    ram_write(ram, AVAIL + 2, 2, heads.len() as u64);
}

/// MMIO 経由でキューを設定し Ready にする。
fn setup_queue(dev: &mut VirtioMmio<VirtioInputKeyboard>, queue: u32, num: u32) {
    dev.write(0x30, 4, queue as u64).unwrap(); // QueueSel
    dev.write(0x38, 4, num as u64).unwrap(); // QueueNum
    dev.write(0x80, 4, DESC & 0xffff_ffff).unwrap();
    dev.write(0x84, 4, DESC >> 32).unwrap();
    dev.write(0x90, 4, AVAIL & 0xffff_ffff).unwrap();
    dev.write(0x94, 4, AVAIL >> 32).unwrap();
    dev.write(0xa0, 4, USED & 0xffff_ffff).unwrap();
    dev.write(0xa4, 4, USED >> 32).unwrap();
    dev.write(0x44, 4, 1).unwrap(); // QueueReady
}

// ---------- ① virtio-mmio レジスタ ----------

#[test]
fn virtio_mmio_identity_registers() {
    let (mut dev, _ram) = device();
    assert_eq!(dev.read(0x00, 4).unwrap(), 0x7472_6976, "MagicValue 'virt'");
    assert_eq!(dev.read(0x04, 4).unwrap(), 2, "Version はモダンの 2");
    assert_eq!(dev.read(0x08, 4).unwrap(), 18, "DeviceID は input の 18");
    // フィーチャ： word0 は 0、word1 は VERSION_1 のみ。
    dev.write(0x14, 4, 0).unwrap();
    assert_eq!(dev.read(0x10, 4).unwrap(), 0);
    dev.write(0x14, 4, 1).unwrap();
    assert_eq!(dev.read(0x10, 4).unwrap(), 1);
    // QueueNumMax は有効なキューでのみ非ゼロ。
    dev.write(0x30, 4, 0).unwrap();
    assert_eq!(dev.read(0x34, 4).unwrap(), 128);
    dev.write(0x30, 4, 7).unwrap();
    assert_eq!(dev.read(0x34, 4).unwrap(), 0);
    // 未実装レジスタは明示的に失敗する（§9）。
    match dev.read(0x58, 4) {
        Err(GomaError::Unimplemented(_)) => {}
        other => panic!("expected Unimplemented, got {other:?}"),
    }
}

// ---------- ② virtio-input コンフィグ空間 ----------

fn config_read(dev: &mut VirtioMmio<VirtioInputKeyboard>, offset: u64, size: u8) -> u64 {
    dev.read(0x100 + offset, size).unwrap()
}

fn config_select(dev: &mut VirtioMmio<VirtioInputKeyboard>, select: u8, subsel: u8) -> Vec<u8> {
    dev.write(0x100, 1, select as u64).unwrap();
    dev.write(0x101, 1, subsel as u64).unwrap();
    let size = config_read(dev, 2, 1) as usize;
    (0..size as u64)
        .map(|i| config_read(dev, 8 + i, 1) as u8)
        .collect()
}

#[test]
fn virtio_input_config_space() {
    let (mut dev, _ram) = device();
    // デバイス名
    let name = config_select(&mut dev, 0x00, 0);
    assert_eq!(name, b"Goma Virtual Keyboard");
    // デバイス ID 構造体（bustype=BUS_VIRTUAL）
    let ids = config_select(&mut dev, 0x02, 0);
    assert_eq!(ids.len(), 8);
    assert_eq!(u16::from_le_bytes(ids[0..2].try_into().unwrap()), 0x0006);
    // EV_BITS / EV_KEY: コード 1..=127。bit0 は立たず、KEY_A(30) は立つ。
    let key_bits = config_select(&mut dev, 0x11, 1);
    assert_eq!(key_bits.len(), 16);
    assert_eq!(key_bits[0] & 0x01, 0, "KEY_RESERVED は立てない");
    assert_eq!(key_bits[0] & 0x02, 0x02, "KEY_ESC(1)");
    assert_ne!(key_bits[30 / 8] & (1 << (30 % 8)), 0, "KEY_A(30)");
    assert_ne!(key_bits[127 / 8] & (1 << (127 % 8)), 0, "KEY_RIGHTMETA(125) 付近");
    // EV_BITS / EV_SYN と EV_LED
    assert_eq!(config_select(&mut dev, 0x11, 0), vec![0x01]);
    assert_eq!(config_select(&mut dev, 0x11, 0x11), vec![0x07]);
    // 対応しない種別は size 0（黙って別物を返さない）。
    assert_eq!(config_select(&mut dev, 0x11, 3).len(), 0, "EV_ABS は無し");
    assert_eq!(config_select(&mut dev, 0x12, 0).len(), 0, "ABS_INFO は無し");
}

// ---------- ③ virtqueue イベント配送 ----------

#[test]
fn virtio_eventq_delivers_key_events() {
    let (mut dev, ram) = device();
    // eventq: 書き込み可能バッファ2個（8バイトずつ）。
    write_desc(&ram, 0, BUF0, 8, 2); // DESC_F_WRITE
    write_desc(&ram, 1, BUF1, 8, 2);
    post_avail(&ram, &[0, 1]);
    setup_queue(&mut dev, 0, 16);

    // キーを注入して notify。KEY イベントと SYN イベントが順に届く。
    dev.device_mut().push_key(30, true); // KEY_A 押下
    dev.write(0x50, 4, 0).unwrap(); // QueueNotify(0)

    // used リング: idx=2、len は各 8。
    assert_eq!(ram_read(&ram, USED + 2, 2), 2);
    assert_eq!(ram_read(&ram, USED + 4, 4), 0, "used[0].id");
    assert_eq!(ram_read(&ram, USED + 8, 4), 8, "used[0].len");
    assert_eq!(ram_read(&ram, USED + 12, 4), 1, "used[1].id");
    // バッファ内容: {type=EV_KEY(1), code=30, value=1} と {EV_SYN, 0, 0}。
    assert_eq!(ram_read(&ram, BUF0, 4), 1 | (30 << 16));
    assert_eq!(ram_read(&ram, BUF0 + 4, 4), 1);
    assert_eq!(ram_read(&ram, BUF1, 4), 0);
    assert_eq!(ram_read(&ram, BUF1 + 4, 4), 0);
    // 割り込みが立ち、ACK で落ちる。
    assert_eq!(dev.read(0x60, 4).unwrap() & 1, 1, "InterruptStatus USED_BUFFER");
    assert!(dev.irq_pending());
    dev.write(0x64, 4, 1).unwrap();
    assert!(!dev.irq_pending());

    // バッファが尽きた状態でキーを押しても、イベントはデバイス側に
    // 保持され、バッファが再投稿されれば届く（取りこぼさない）。
    dev.device_mut().push_key(30, false); // KEY_A 離す
    dev.write(0x50, 4, 0).unwrap();
    assert_eq!(ram_read(&ram, USED + 2, 2), 2, "バッファ不足では消費しない");
    write_desc(&ram, 2, BUF0, 8, 2);
    write_desc(&ram, 3, BUF1, 8, 2);
    ram_write(&ram, AVAIL + 4 + 2 * 2, 2, 2);
    ram_write(&ram, AVAIL + 4 + 3 * 2, 2, 3);
    ram_write(&ram, AVAIL + 2, 2, 4);
    dev.write(0x50, 4, 0).unwrap();
    assert_eq!(ram_read(&ram, USED + 2, 2), 4);
    assert_eq!(ram_read(&ram, BUF0, 4), 1 | (30 << 16));
    assert_eq!(ram_read(&ram, BUF0 + 4, 4), 0, "離したので value=0");
}

#[test]
fn virtio_statusq_consumes_buffers() {
    let (mut dev, ram) = device();
    // statusq はキュー 1。読み取り可能バッファ（flags=0）を1個投稿。
    write_desc(&ram, 0, BUF0, 8, 0);
    post_avail(&ram, &[0]);
    setup_queue(&mut dev, 1, 16);
    dev.write(0x50, 4, 1).unwrap(); // QueueNotify(1)
    assert_eq!(ram_read(&ram, USED + 2, 2), 1, "used idx が進む");
    assert_eq!(ram_read(&ram, USED + 8, 4), 0, "used len は 0");
    assert!(dev.irq_pending());
}

// ---------- ④ スナップショット往復 ----------

#[test]
fn virtio_snapshot_roundtrip() {
    let (mut dev, ram) = device();
    write_desc(&ram, 0, BUF0, 8, 2);
    post_avail(&ram, &[0]);
    setup_queue(&mut dev, 0, 16);
    dev.write(0x70, 4, 0x0f).unwrap(); // Status: ACK|DRIVER|FEATURES_OK|DRIVER_OK 相当
    dev.device_mut().push_key(48, true); // KEY_B を保留にする
    let state = dev.save_state();

    let (mut restored, _ram2) = device();
    restored.load_state(&state).unwrap();
    assert_eq!(restored.save_state(), state, "保存→復元→保存が一致");
    assert_eq!(restored.read(0x70, 4).unwrap(), 0x0f);
}

// ---------- ⑤ エンジン経由の決定的再生（キー入力ログ） ----------

fn engine_with_spin() -> Engine {
    let (mut machine, mut core) = build_virt_machine_p3();
    // RAM 先頭に無限ループ（b .）を置き、コアはただ回り続ける。
    machine
        .bus
        .ram_mut()
        .load_image(RAM_BASE, &0x1400_0000u32.to_le_bytes())
        .unwrap();
    core.reset(RAM_BASE).unwrap();
    Engine::new(machine, Box::new(core))
}

#[test]
fn key_input_log_replays_deterministically() {
    let script: [(u32, bool); 4] = [(30, true), (30, false), (48, true), (48, false)];

    let mut e1 = engine_with_spin();
    for &(code, pressed) in &script {
        e1.record_input(InputEventKind::Key { code, pressed });
    }
    for _ in 0..3 {
        e1.run_slice(1000).unwrap();
    }
    let snap_mid = e1.snapshot();
    for _ in 0..3 {
        e1.run_slice(1000).unwrap();
    }
    let final1 = e1.snapshot();

    // スナップショットから巻き戻して同じ続きを実行すると一致する。
    let mut e2 = engine_with_spin();
    e2.restore(&snap_mid).unwrap();
    for _ in 0..3 {
        e2.run_slice(1000).unwrap();
    }
    let final2 = e2.snapshot();

    assert_eq!(final1.cycle, final2.cycle);
    assert_eq!(final1.cpu_state, final2.cpu_state);
    assert_eq!(final1.device_states, final2.device_states);
    assert_eq!(final1.input_log.events(), final2.input_log.events());
    assert_eq!(
        final1.input_log.delivered_count(),
        final2.input_log.delivered_count()
    );
    assert_eq!(final1.input_log.delivered_count(), script.len());
}

#[test]
fn inject_key_without_keyboard_is_explicit_error() {
    let mut machine = Machine::new(RAM_BASE, 1024 * 1024, 64);
    match machine.inject_key(30, true) {
        Err(GomaError::Unimplemented(_)) => {}
        other => panic!("expected Unimplemented, got {other:?}"),
    }
}

// ---------- ⑦ SIMD構造化ロード/ストア（LD1/ST1系） ----------
//
// エンコーディングは keystone の実測値（P3 で照合）。意味論は ARM ARM。

use goma_core::cpu::arm64::Arm64Core;

const DATA: u64 = RAM_BASE + 0x2_0000;

fn core_with(word: u32) -> (Machine, Arm64Core) {
    let mut machine = Machine::new(RAM_BASE, RAM_SIZE, 64);
    machine
        .bus
        .ram_mut()
        .load_image(RAM_BASE, &word.to_le_bytes())
        .unwrap();
    let mut core = Arm64Core::new();
    core.reset(RAM_BASE).unwrap();
    (machine, core)
}

fn data_bytes(machine: &mut Machine, bytes: &[u8]) {
    machine.bus.ram_mut().load_image(DATA, bytes).unwrap();
}

fn read_data(machine: &mut Machine, addr: u64, size: u8) -> u64 {
    machine.bus.ram().read(addr, size).unwrap()
}

#[test]
fn ld1_multiple_single_register_and_postindex() {
    // ld1 {v0.16b}, [x0] = 0x4C407000
    let (mut machine, mut core) = core_with(0x4C40_7000);
    let bytes: Vec<u8> = (0..16).collect();
    data_bytes(&mut machine, &bytes);
    core.set_reg(0, DATA);
    core.step(&mut machine.bus, 100).unwrap();
    assert_eq!(core.vregs[0], u128::from_le_bytes(bytes.try_into().unwrap()));

    // ld1 {v0.16b}, [x0], #16 = 0x4CDF7000（即値ポストインデックス）
    let (mut machine, mut core) = core_with(0x4CDF_7000);
    data_bytes(&mut machine, &[7u8; 16]);
    core.set_reg(0, DATA);
    core.step(&mut machine.bus, 100).unwrap();
    assert_eq!(core.vregs[0], u128::from_le_bytes([7u8; 16]));
    assert_eq!(core.reg(0), DATA + 16, "書き戻しで転送量が加算される");

    // ld1 {v0.16b}, [x0], x3 = 0x4CC37000（レジスタポストインデックス）
    let (mut machine, mut core) = core_with(0x4CC3_7000);
    data_bytes(&mut machine, &[9u8; 16]);
    core.set_reg(0, DATA);
    core.set_reg(3, 100);
    core.step(&mut machine.bus, 100).unwrap();
    assert_eq!(core.reg(0), DATA + 100);
}

#[test]
fn ld1_vs_ld2_interleave() {
    let bytes: Vec<u8> = (0..32).collect();
    // ld1 {v0.16b, v1.16b}, [x0] = 0x4C40A000: 連続ブロック
    let (mut machine, mut core) = core_with(0x4C40_A000);
    data_bytes(&mut machine, &bytes);
    core.set_reg(0, DATA);
    core.step(&mut machine.bus, 100).unwrap();
    let v0lo = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
    let v0hi = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
    assert_eq!(core.vregs[0], (v0lo as u128) | ((v0hi as u128) << 64));
    let v1lo = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
    let v1hi = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
    assert_eq!(core.vregs[1], (v1lo as u128) | ((v1hi as u128) << 64));

    // ld2 {v0.16b, v1.16b}, [x0] = 0x4C408000: 偶数要素→v0、奇数要素→v1
    let (mut machine, mut core) = core_with(0x4C40_8000);
    data_bytes(&mut machine, &bytes);
    core.set_reg(0, DATA);
    core.step(&mut machine.bus, 100).unwrap();
    let evens: Vec<u8> = (0..32).step_by(2).collect();
    let odds: Vec<u8> = (1..32).step_by(2).collect();
    assert_eq!(core.vregs[0], u128::from_le_bytes(evens.try_into().unwrap()));
    assert_eq!(core.vregs[1], u128::from_le_bytes(odds.try_into().unwrap()));
}

#[test]
fn st1_and_ld3_interleave() {
    // st1 {v0.16b}, [x0] = 0x4C007000
    let (mut machine, mut core) = core_with(0x4C00_7000);
    core.vregs[0] = 0x0807_0605_0403_0201_1817_1615_1413_1211u128;
    core.set_reg(0, DATA);
    core.step(&mut machine.bus, 100).unwrap();
    assert_eq!(read_data(&mut machine, DATA, 8), 0x1817_1615_1413_1211);
    assert_eq!(read_data(&mut machine, DATA + 8, 8), 0x0807_0605_0403_0201);

    // ld3 {v0.16b, v1.16b, v2.16b}, [x0] = 0x4C404000: 3要素周期
    let (mut machine, mut core) = core_with(0x4C40_4000);
    let bytes: Vec<u8> = (0..48).collect();
    data_bytes(&mut machine, &bytes);
    core.set_reg(0, DATA);
    core.step(&mut machine.bus, 100).unwrap();
    for (reg, off) in [(0usize, 0usize), (1, 1), (2, 2)] {
        let expect: Vec<u8> = (0..16).map(|k| bytes[k * 3 + off]).collect();
        assert_eq!(
            core.vregs[reg],
            u128::from_le_bytes(expect.try_into().unwrap()),
            "LD3 reg {reg}"
        );
    }
}

#[test]
fn ld1_single_element_insert_and_store() {
    // ld1 {v0.b}[3], [x0] = 0x0D400C00: 他要素は保持、Q=0 で上位64bitはゼロ
    let (mut machine, mut core) = core_with(0x0D40_0C00);
    data_bytes(&mut machine, &[0x42]);
    core.vregs[0] = u128::MAX;
    core.set_reg(0, DATA);
    core.step(&mut machine.bus, 100).unwrap();
    let expect = (u64::MAX & !(0xFFu64 << 24)) | (0x42u64 << 24);
    assert_eq!(core.vregs[0], expect as u128);

    // ld1 {v0.s}[2], [x0] = 0x4D408000: Q=1 では全要素保持で要素2へ挿入
    let (mut machine, mut core) = core_with(0x4D40_8000);
    data_bytes(&mut machine, &0xDEAD_BEEFu32.to_le_bytes());
    core.vregs[0] = 0x1111_1111_2222_2222_3333_3333_4444_4444u128;
    core.set_reg(0, DATA);
    core.step(&mut machine.bus, 100).unwrap();
    assert_eq!(
        core.vregs[0],
        0x1111_1111_DEAD_BEEF_3333_3333_4444_4444u128
    );

    // st1 {v0.s}[2], [x0] = 0x4D008000: 要素2だけをストア
    let (mut machine, mut core) = core_with(0x4D00_8000);
    core.vregs[0] = 0x1111_1111_DEAD_BEEF_3333_3333_4444_4444u128;
    core.set_reg(0, DATA);
    core.step(&mut machine.bus, 100).unwrap();
    assert_eq!(read_data(&mut machine, DATA, 4), 0xDEAD_BEEF);
    assert_eq!(read_data(&mut machine, DATA + 4, 4), 0, "他のメモリは書かない");

    // ld2 {v0.b, v1.b}[3], [x0] = 0x0D600C00: 2バイトを2レジスタの要素3へ
    let (mut machine, mut core) = core_with(0x0D60_0C00);
    data_bytes(&mut machine, &[0xAA, 0xBB]);
    core.set_reg(0, DATA);
    core.step(&mut machine.bus, 100).unwrap();
    assert_eq!((core.vregs[0] >> 24) & 0xFF, 0xAA);
    assert_eq!((core.vregs[1] >> 24) & 0xFF, 0xBB);
}

#[test]
fn ld1r_replicates_element() {
    // ld1r {v0.16b}, [x0] = 0x4D40C000
    let (mut machine, mut core) = core_with(0x4D40_C000);
    data_bytes(&mut machine, &[0x5A]);
    core.set_reg(0, DATA);
    core.step(&mut machine.bus, 100).unwrap();
    assert_eq!(core.vregs[0], u128::from_le_bytes([0x5Au8; 16]));

    // ld1r {v0.4s}, [x0] = 0x4D40C800
    let (mut machine, mut core) = core_with(0x4D40_C800);
    data_bytes(&mut machine, &0xABCD_EF01u32.to_le_bytes());
    core.set_reg(0, DATA);
    core.step(&mut machine.bus, 100).unwrap();
    let e = 0xABCD_EF01u128;
    assert_eq!(core.vregs[0], e | (e << 32) | (e << 64) | (e << 96));
}

#[test]
fn structure_invalid_forms_are_undefined() {
    // ld2 {v0.1d, v1.1d} 相当（Q=0, size=D, 2レジスタ）は未定義命令として
    // 例外になる（VBAR=0 のため同期例外ベクタ 0x200 へ飛ぶ）。
    let (mut machine, mut core) = core_with(0x0C40_8C00);
    core.set_reg(0, DATA);
    core.step(&mut machine.bus, 100).unwrap();
    assert!(
        core.dump_state().contains("pc=0x200"),
        "expected sync exception vector, got: {}",
        core.dump_state()
    );
}

// ---------- ⑥ gfx 用 FDT ----------

fn be_cells(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|c| c.to_be_bytes()).collect()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn fdt_gfx_describes_framebuffer_and_virtio() {
    let fdt = build_fdt_gfx(0x5000_0000, 0x5040_0000);
    assert!(contains(&fdt, b"simple-framebuffer"));
    assert!(contains(&fdt, b"virtio,mmio"));
    assert!(contains(&fdt, b"x8r8g8b8"));
    assert!(contains(&fdt, b"console=tty0"));
    // memory ノード: (RAM_BASE, GFX_RAM_SIZE)、FB reg: (FB_BASE, FB_SIZE)
    assert!(contains(
        &fdt,
        &be_cells(&[0, RAM_BASE as u32, 0, GFX_RAM_SIZE as u32])
    ));
    assert!(contains(
        &fdt,
        &be_cells(&[0, FB_BASE as u32, 0, FB_SIZE as u32])
    ));
}
