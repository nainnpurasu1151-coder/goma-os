//! ARM64 virt マシンの組み立て（設計書 §3 のマシン定義に相当する構成データ）。
//!
//! QEMU virt 相当の最小構成： RAM、PL011 UART、GICv3（ディストリビュータ／
//! リディストリビュータ）。デバイスの接続はマシン層が仲介し、GIC はコア層の
//! 共有ハンドル経由でバスへ載せる（コアとデバイスの直接参照は作らない）。
//! デバイスツリー（FDT）は dtc に依存せず、ここでバイナリを生成する。

use std::collections::HashMap;

use crate::cpu::arm64::gic::{GicDistributor, GicRedistributor};
use crate::cpu::arm64::Arm64Core;
use crate::machine::Machine;

pub const RAM_BASE: u64 = 0x4000_0000;
pub const RAM_SIZE: usize = 512 * 1024 * 1024;
pub const GICD_BASE: u64 = 0x0800_0000;
pub const GICR_BASE: u64 = 0x080A_0000;
pub const PL011_BASE: u64 = 0x0900_0000;
/// PL011 の割り込み線番号 = GIC の INTID（SPI 1 → INTID 33）。
pub const PL011_IRQ_LINE: u32 = 33;
pub const DTB_ADDR: u64 = 0x4800_0000;
pub const INITRD_ADDR: u64 = RAM_BASE + 256 * 1024 * 1024;

// ---- P3： 表示（simple-framebuffer）と入力（virtio-input）の配置 ----

/// virtio-mmio トランスポートの配置（QEMU virt の先頭スロットに倣う）。
pub const VIRTIO_MMIO_BASE: u64 = 0x0A00_0000;
/// virtio-mmio の割り込み線番号 = INTID 48（SPI 16）。
pub const VIRTIO_IRQ_LINE: u32 = 48;

/// フレームバッファ配置。RAM 末尾 8MB はカーネルの管理外に置く
/// （FDT の memory ノードを 504MB に縮め、FB 領域を buddy allocator から
/// 構造的に外す。simpledrm は物理アドレスを ioremap して使う）。
pub const FB_WIDTH: u32 = 1024;
pub const FB_HEIGHT: u32 = 768;
pub const FB_STRIDE: u32 = FB_WIDTH * 4;
pub const FB_SIZE: u64 = (FB_STRIDE * FB_HEIGHT) as u64;
pub const FB_BASE: u64 = RAM_BASE + 504 * 1024 * 1024;
/// FDT の memory ノードに申告する RAM サイズ（FB 分を除いた値）。
pub const GFX_RAM_SIZE: u64 = 504 * 1024 * 1024;

/// virt マシンと ARM64 コアを組み立てる。コアは未リセット状態で返る。
pub fn build_virt_machine() -> (Machine, Arm64Core) {
    let core = Arm64Core::new();
    let mut machine = Machine::new(RAM_BASE, RAM_SIZE, 64);
    machine.attach_pl011(PL011_BASE, PL011_IRQ_LINE);
    let gic = core.gic_handle();
    machine
        .bus
        .map_device(GICD_BASE, 0x1_0000, Box::new(GicDistributor(gic.clone())));
    machine
        .bus
        .map_device(GICR_BASE, 0x2_0000, Box::new(GicRedistributor(gic)));
    (machine, core)
}

/// P3 構成の virt マシン： P2 構成に virtio-input キーボードを追加する。
/// 表示は RAM 上のフレームバッファであり、バス上のデバイスを持たない
/// （ホスト境界が RAM から直接読み出して canvas へ転送する、設計書 §7）。
pub fn build_virt_machine_p3() -> (Machine, Arm64Core) {
    let (mut machine, core) = build_virt_machine();
    machine.attach_virtio_input(VIRTIO_MMIO_BASE, VIRTIO_IRQ_LINE);
    (machine, core)
}

/// Linux ブートプロトコルに従ってカーネルと initrd と FDT を配置し、
/// コアを起動直前状態にする（x0 = DTB、SP は RAM 上位）。
/// `gfx` が真なら P3 用 FDT（フレームバッファ＋virtio ノード、tty0 本命
/// コンソール）を、偽なら P2 と同じ FDT を使う。
pub fn prepare_linux_boot(
    machine: &mut Machine,
    core: &mut Arm64Core,
    image: &[u8],
    initrd: &[u8],
    gfx: bool,
) -> crate::error::Result<()> {
    use crate::cpu::CpuCore;
    let text_offset = u64::from_le_bytes(image[8..16].try_into().unwrap());
    let kernel_addr = RAM_BASE + text_offset;
    machine.bus.ram_mut().load_image(kernel_addr, image)?;
    let initrd_end = INITRD_ADDR + initrd.len() as u64;
    machine.bus.ram_mut().load_image(INITRD_ADDR, initrd)?;
    let fdt = if gfx {
        build_fdt_gfx(INITRD_ADDR, initrd_end)
    } else {
        build_fdt(INITRD_ADDR, initrd_end)
    };
    machine.bus.ram_mut().load_image(DTB_ADDR, &fdt)?;
    core.reset(kernel_addr)?;
    core.set_reg(0, DTB_ADDR);
    core.set_current_sp(RAM_BASE + 256 * 1024 * 1024);
    Ok(())
}

// ---------- FDT 生成 ----------

const FDT_MAGIC: u32 = 0xD00D_FEED;
const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_END: u32 = 9;

struct FdtBuilder {
    structure: Vec<u8>,
    strings: Vec<u8>,
    string_offsets: HashMap<String, u32>,
}

fn push_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_be_bytes());
}

fn pad4(buf: &mut Vec<u8>) {
    while buf.len() % 4 != 0 {
        buf.push(0);
    }
}

impl FdtBuilder {
    fn new() -> Self {
        FdtBuilder {
            structure: Vec::new(),
            strings: Vec::new(),
            string_offsets: HashMap::new(),
        }
    }

    fn string_offset(&mut self, name: &str) -> u32 {
        if let Some(&off) = self.string_offsets.get(name) {
            return off;
        }
        let off = self.strings.len() as u32;
        self.strings.extend_from_slice(name.as_bytes());
        self.strings.push(0);
        self.string_offsets.insert(name.to_string(), off);
        off
    }

    fn begin_node(&mut self, name: &str) {
        push_u32(&mut self.structure, FDT_BEGIN_NODE);
        self.structure.extend_from_slice(name.as_bytes());
        self.structure.push(0);
        pad4(&mut self.structure);
    }

    fn end_node(&mut self) {
        push_u32(&mut self.structure, FDT_END_NODE);
    }

    fn prop(&mut self, name: &str, value: &[u8]) {
        let nameoff = self.string_offset(name);
        push_u32(&mut self.structure, FDT_PROP);
        push_u32(&mut self.structure, value.len() as u32);
        push_u32(&mut self.structure, nameoff);
        self.structure.extend_from_slice(value);
        pad4(&mut self.structure);
    }

    fn prop_u32(&mut self, name: &str, v: u32) {
        self.prop(name, &v.to_be_bytes());
    }

    fn prop_u64(&mut self, name: &str, v: u64) {
        self.prop(name, &v.to_be_bytes());
    }

    fn prop_str(&mut self, name: &str, s: &str) {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        self.prop(name, &v);
    }

    fn prop_strlist(&mut self, name: &str, strs: &[&str]) {
        let mut v = Vec::new();
        for s in strs {
            v.extend_from_slice(s.as_bytes());
            v.push(0);
        }
        self.prop(name, &v);
    }

    fn prop_cells(&mut self, name: &str, cells: &[u32]) {
        let mut v = Vec::new();
        for c in cells {
            v.extend_from_slice(&c.to_be_bytes());
        }
        self.prop(name, &v);
    }

    fn prop_addr_size(&mut self, name: &str, pairs: &[(u64, u64)]) {
        // #address-cells = 2 / #size-cells = 2 の reg 形式
        let mut cells = Vec::new();
        for &(addr, size) in pairs {
            cells.push((addr >> 32) as u32);
            cells.push(addr as u32);
            cells.push((size >> 32) as u32);
            cells.push(size as u32);
        }
        self.prop_cells(name, &cells);
    }

    fn finish(mut self) -> Vec<u8> {
        push_u32(&mut self.structure, FDT_END);
        let header_len = 40usize;
        let rsvmap_len = 16usize;
        let off_struct = header_len + rsvmap_len;
        let off_strings = off_struct + self.structure.len();
        let total = off_strings + self.strings.len();
        let mut out = Vec::new();
        push_u32(&mut out, FDT_MAGIC);
        push_u32(&mut out, total as u32);
        push_u32(&mut out, off_struct as u32);
        push_u32(&mut out, off_strings as u32);
        push_u32(&mut out, header_len as u32);
        push_u32(&mut out, 17); // version
        push_u32(&mut out, 16); // last compatible version
        push_u32(&mut out, 0); // boot_cpuid_phys
        push_u32(&mut out, self.strings.len() as u32);
        push_u32(&mut out, self.structure.len() as u32);
        out.extend_from_slice(&[0u8; 16]); // 空のメモリ予約ブロック
        out.append(&mut self.structure);
        out.append(&mut self.strings);
        out
    }
}

/// virt マシン用のデバイスツリーを生成する（P2 構成）。
pub fn build_fdt(initrd_start: u64, initrd_end: u64) -> Vec<u8> {
    build_fdt_impl(initrd_start, initrd_end, false)
}

/// P3 構成のデバイスツリー： フレームバッファと virtio-mmio のノードを足し、
/// 本命コンソールを画面（tty0）に移す。UART（ttyAMA0）にもログは出し続け、
/// /dev/console は最後に書いた tty0 が受け持つ。
pub fn build_fdt_gfx(initrd_start: u64, initrd_end: u64) -> Vec<u8> {
    build_fdt_impl(initrd_start, initrd_end, true)
}

fn build_fdt_impl(initrd_start: u64, initrd_end: u64, gfx: bool) -> Vec<u8> {
    let mut fdt = FdtBuilder::new();
    fdt.begin_node("");
    fdt.prop_u32("#address-cells", 2);
    fdt.prop_u32("#size-cells", 2);
    fdt.prop_strlist("compatible", &["linux,dummy-virt"]);
    fdt.prop_cells("interrupt-parent", &[1]);

    // /chosen
    fdt.begin_node("chosen");
    fdt.prop_str(
        "bootargs",
        if gfx {
            "console=ttyAMA0 console=tty0 earlycon=pl011,0x09000000 loglevel=8"
        } else {
            "console=ttyAMA0 earlycon=pl011,0x09000000 loglevel=8"
        },
    );
    fdt.prop_str("stdout-path", "/pl011@9000000");
    fdt.prop_u64("linux,initrd-start", initrd_start);
    fdt.prop_u64("linux,initrd-end", initrd_end);
    fdt.end_node();

    // メモリ。P3 では末尾 8MB をフレームバッファ専用に確保するため、
    // カーネルに申告する RAM は 504MB に縮める（FB_BASE の定義参照）。
    fdt.begin_node("memory@40000000");
    fdt.prop_str("device_type", "memory");
    let ram_reported = if gfx { GFX_RAM_SIZE } else { RAM_SIZE as u64 };
    fdt.prop_addr_size("reg", &[(RAM_BASE, ram_reported)]);
    fdt.end_node();

    if gfx {
        // simple-framebuffer（カーネルの sysfb / simpledrm が相手にする
        // 標準バインディング）。ピクセル形式は x8r8g8b8。
        fdt.begin_node("framebuffer@5f800000");
        fdt.prop_strlist("compatible", &["simple-framebuffer"]);
        fdt.prop_addr_size("reg", &[(FB_BASE, FB_SIZE)]);
        fdt.prop_u32("width", FB_WIDTH);
        fdt.prop_u32("height", FB_HEIGHT);
        fdt.prop_u32("stride", FB_STRIDE);
        fdt.prop_str("format", "x8r8g8b8");
        fdt.end_node();

        // virtio-mmio トランスポート（キーボードが載る）。
        fdt.begin_node("virtio_mmio@a000000");
        fdt.prop_strlist("compatible", &["virtio,mmio"]);
        fdt.prop_addr_size("reg", &[(VIRTIO_MMIO_BASE, 0x1000)]);
        fdt.prop_cells("interrupts", &[0, 16, 4]); // SPI 16、レベルハイ
        fdt.prop("dma-coherent", &[]);
        fdt.end_node();
    }

    // CPU
    fdt.begin_node("cpus");
    fdt.prop_u32("#address-cells", 1);
    fdt.prop_u32("#size-cells", 0);
    fdt.begin_node("cpu@0");
    fdt.prop_str("device_type", "cpu");
    fdt.prop_strlist("compatible", &["arm,cortex-a72"]);
    fdt.prop_cells("reg", &[0]);
    fdt.prop_str("enable-method", "psci");
    fdt.end_node();
    fdt.end_node();

    // PSCI（コア側の SMC エミュレーションが受ける）
    fdt.begin_node("psci");
    fdt.prop_strlist("compatible", &["arm,psci-1.0"]);
    fdt.prop_str("method", "smc");
    fdt.end_node();

    // GICv3
    fdt.begin_node("interrupt-controller@8000000");
    fdt.prop_strlist("compatible", &["arm,gic-v3"]);
    fdt.prop_u32("#interrupt-cells", 3);
    fdt.prop("interrupt-controller", &[]);
    fdt.prop_addr_size(
        "reg",
        &[(GICD_BASE, 0x1_0000), (GICR_BASE, 0x2_0000)],
    );
    fdt.prop_u32("phandle", 1);
    fdt.end_node();

    // 汎用タイマ（PPI: secure=13, non-secure=14, virt=11, hyp=10。
    // フラグ 0xf04 = 全CPUマスク + レベルハイ）
    fdt.begin_node("timer");
    fdt.prop_strlist("compatible", &["arm,armv8-timer"]);
    fdt.prop_cells(
        "interrupts",
        &[
            1, 13, 0xf04, //
            1, 14, 0xf04, //
            1, 11, 0xf04, //
            1, 10, 0xf04,
        ],
    );
    fdt.prop("always-on", &[]);
    fdt.end_node();

    // PL011 用クロック
    fdt.begin_node("apb-pclk");
    fdt.prop_strlist("compatible", &["fixed-clock"]);
    fdt.prop_u32("#clock-cells", 0);
    fdt.prop_u32("clock-frequency", 24_000_000);
    fdt.prop_u32("phandle", 2);
    fdt.end_node();
    fdt.begin_node("uartclk");
    fdt.prop_strlist("compatible", &["fixed-clock"]);
    fdt.prop_u32("#clock-cells", 0);
    fdt.prop_u32("clock-frequency", 24_000_000);
    fdt.prop_u32("phandle", 3);
    fdt.end_node();

    // PL011 UART
    fdt.begin_node("pl011@9000000");
    fdt.prop_strlist("compatible", &["arm,pl011", "arm,primecell"]);
    fdt.prop_addr_size("reg", &[(PL011_BASE, 0x1000)]);
    fdt.prop_cells("interrupts", &[0, 1, 4]); // SPI 1、レベルハイ
    fdt.prop_cells("clocks", &[3, 2]);
    fdt.prop_strlist("clock-names", &["uartclk", "apb_pclk"]);
    fdt.end_node();

    fdt.end_node();
    fdt.finish()
}
