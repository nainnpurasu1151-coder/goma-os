//! 共通マシン層（設計書 §3）と制御層（§4）。
//!
//! マシン層はCPUの命令セットを知らない。知ってよい境界は
//! 「コアがアドレス空間を読む／書く」「コアに割り込みを届ける」だけである。

pub mod bus;
pub mod control;
pub mod devices;
pub mod memory;
pub mod virtio;

use crate::error::Result;
use bus::{AddressSpace, SharedDevice};
use control::{InputLog, Snapshot, VirtualClock, SNAPSHOT_FORMAT_VERSION};
use devices::{IrqLines, Pl011, TimerDevice, Uart16550};
use memory::Ram;
use virtio::{VirtioInputKeyboard, VirtioMmio};

/// マシン定義（設計書 §3.4）。1台の仮想マシンの構成はこのデータで表現し、
/// コードの分岐で構成を変えない。別構成は定義を差し替えて作る。
#[derive(Debug, Clone)]
pub struct MachineDefinition {
    pub ram_base: u64,
    pub ram_size: usize,
    pub uart_base: u64,
    pub timer_base: u64,
    pub uart_irq: u32,
    pub timer_irq: u32,
    pub irq_line_count: usize,
}

impl MachineDefinition {
    /// P1検証用の参考マシン定義。配置は一般的な組み込み系ボードの慣例に寄せる：
    /// RAM は 0x8000_0000、UART(16550) は 0x1000_0000、タイマはその直後。
    /// これは「参考マシン」の定義データであり、製品マシン（ARM64 virt配置）は
    /// 別定義として後から足す。マシン層のコードは共通のままである。
    pub fn riscv_reference() -> Self {
        MachineDefinition {
            ram_base: 0x8000_0000,
            ram_size: 16 * 1024 * 1024,
            uart_base: 0x1000_0000,
            timer_base: 0x1000_1000,
            uart_irq: 1,
            timer_irq: 2,
            irq_line_count: 8,
        }
    }
}

/// デバイス区間の長さ（レジスタ範囲を覆う最小限）。
const UART_REGION_LEN: u64 = 0x100;
const TIMER_REGION_LEN: u64 = 0x100;

/// 1台の仮想マシン。構成（RAM・デバイス配置）はマシン定義として
/// 生成時に与えられ、コード分岐で構成を変えない（設計書 §3.4）。
pub struct Machine {
    pub bus: AddressSpace,
    pub clock: VirtualClock,
    pub input_log: InputLog,
    pub irq_lines: IrqLines,
    /// 入力注入の仲介用に保持するUARTハンドル（マシン層だけが持つ、§3.2）。
    uart: Option<SharedDevice<Uart16550>>,
    /// PL011（ARM64 virt配置用）の仲介ハンドル。16550とは排他に使う。
    pl011: Option<SharedDevice<Pl011>>,
    /// virtio-input キーボードの仲介ハンドル（P3）。キー注入はこの窓口だけ。
    virtio_input: Option<SharedDevice<VirtioMmio<VirtioInputKeyboard>>>,
    /// （バス上のデバイス番号, 割り込み線番号）の対応表。マシン定義から作る（§3.3）。
    device_irqs: Vec<(usize, u32)>,
}

impl Machine {
    /// 最小構成のマシンを作る。デバイスの接続はマシン定義側で行う。
    pub fn new(ram_base: u64, ram_size: usize, irq_line_count: usize) -> Self {
        Machine {
            bus: AddressSpace::new(Ram::new(ram_base, ram_size)),
            clock: VirtualClock::default(),
            input_log: InputLog::default(),
            irq_lines: IrqLines::new(irq_line_count),
            uart: None,
            pl011: None,
            virtio_input: None,
            device_irqs: Vec::new(),
        }
    }

    /// virtio-input キーボードを virtio-mmio トランスポートでバスに接続する。
    /// DMA 用の RAM ハンドルはマシン層がここでだけ渡す（設計書 §3.2）。
    pub fn attach_virtio_input(&mut self, base: u64, irq_line: u32) {
        let device = VirtioMmio::new(VirtioInputKeyboard::new(), self.bus.ram_handle());
        let shared = SharedDevice::new(device);
        let index = self.bus.device_count();
        // virtio-mmio のレジスタ区間は 0x1000（コンフィグ空間を含む）。
        self.bus.map_device(base, 0x1000, Box::new(shared.clone()));
        self.device_irqs.push((index, irq_line));
        self.virtio_input = Some(shared);
    }

    /// ホスト境界からのキー注入。実運用では必ず入力ログを経由してから
    /// 呼ばれる（設計書 §4.3）。ここはその最終配送先であり、配送後は
    /// キューの即時処理まで行う（ゲストがバッファを投稿済みなら即届く）。
    /// キーボード未接続のマシンへの注入は、黙って捨てず明示的に失敗させる。
    pub fn inject_key(&mut self, code: u32, pressed: bool) -> Result<()> {
        match &self.virtio_input {
            Some(dev) => {
                let mut dev = dev.borrow_mut();
                dev.device_mut().push_key(code, pressed);
                dev.kick_all();
                Ok(())
            }
            None => Err(crate::error::GomaError::Unimplemented(
                "入力デバイス（キーボード未接続のマシンへのキー注入）",
            )),
        }
    }

    /// PL011をバスに接続し、仲介ハンドルと割り込み線の対応を登録する。
    /// ARM64 virt配置の組み立て（virt.rs）から使う。デバイス同士の直接参照は
    /// 生まれず、接続はマシン層が仲介する（設計書 §3.2 / §3.3）。
    pub fn attach_pl011(&mut self, base: u64, irq_line: u32) {
        let pl011 = SharedDevice::new(Pl011::new());
        let index = self.bus.device_count();
        // PL011のレジスタ区間は 0x1000（周辺IDまで含む）。
        self.bus.map_device(base, 0x1000, Box::new(pl011.clone()));
        self.device_irqs.push((index, irq_line));
        self.pl011 = Some(pl011);
    }

    /// 16550 UARTをI/Oポート空間に接続する（x86 PCのCOM1等）。
    /// MMIO接続（from_definition）と排他に使う。出力回収・受信注入の
    /// 仲介ハンドルはMMIO版と同じ `uart` 欄に置くため、Engine側の
    /// 扱いは変わらない。
    pub fn attach_port_uart(&mut self, port: u16, irq_line: u32) {
        let uart = SharedDevice::new(Uart16550::new());
        let index = self.bus.device_count();
        // 16550のレジスタは8ポート（0x3F8–0x3FF相当）。
        self.bus
            .map_port_device(port, 8, Box::new(uart.clone()));
        self.device_irqs.push((index, irq_line));
        self.uart = Some(uart);
    }

    /// マシン定義から、UARTとタイマを持つマシンを構築する。
    pub fn from_definition(def: &MachineDefinition) -> Self {
        let mut machine = Machine::new(def.ram_base, def.ram_size, def.irq_line_count);

        let uart = SharedDevice::new(Uart16550::new());
        let uart_index = machine.bus.device_count();
        machine
            .bus
            .map_device(def.uart_base, UART_REGION_LEN, Box::new(uart.clone()));
        machine.device_irqs.push((uart_index, def.uart_irq));
        machine.uart = Some(uart);

        let timer_index = machine.bus.device_count();
        machine.bus.map_device(
            def.timer_base,
            TIMER_REGION_LEN,
            Box::new(TimerDevice::new()),
        );
        machine.device_irqs.push((timer_index, def.timer_irq));

        machine
    }

    /// デバイスの割り込み要求を割り込み線へ反映する（設計書 §3.3の配送）。
    /// 「どの例外として届くか」はコア側の仕事であり、ここでは線の状態だけを決める。
    pub fn poll_irqs(&mut self) {
        for &(index, line) in &self.device_irqs {
            if self.bus.device_irq_pending(index) {
                self.irq_lines.raise(line);
            } else {
                self.irq_lines.lower(line);
            }
        }
    }

    /// ホスト境界からのUART受信注入。実運用では必ず入力ログを経由してから
    /// 呼ばれる（設計書 §4.3）。ここはその最終配送先である。
    /// 16550とPL011のどちらが接続されているかで配送先が決まる。
    pub fn inject_uart_rx(&mut self, byte: u8) {
        if let Some(uart) = &self.uart {
            uart.borrow_mut().inject_rx(byte);
        } else if let Some(pl011) = &self.pl011 {
            pl011.borrow_mut().inject_rx(byte);
        }
    }

    /// UARTの送信出力を回収する（ホスト境界がコンソール表示に使う）。
    /// 回収された出力はホスト側の記録であり、デバイス状態には含めない。
    pub fn take_uart_output(&mut self) -> Vec<u8> {
        if let Some(uart) = &self.uart {
            return std::mem::take(&mut uart.borrow_mut().tx_output);
        }
        match &self.pl011 {
            Some(pl011) => std::mem::take(&mut pl011.borrow_mut().tx_output),
            None => Vec::new(),
        }
    }

    /// マシン層分の観測ダンプ（設計書 §4.1）。読み取りは副作用なし。
    pub fn dump_state(&self) -> String {
        let mut asserted = Vec::new();
        for line in 0..64u32 {
            if self.irq_lines.is_asserted(line) {
                asserted.push(line);
            }
        }
        format!(
            "machine: cycle={} ram={}bytes@{:#x} devices={} irq_asserted={:?} input_events={} delivered={}\n",
            self.clock.now(),
            self.bus.ram().size(),
            self.bus.ram().base(),
            self.bus.device_count(),
            asserted,
            self.input_log.events().len(),
            self.input_log.delivered_count(),
        )
    }

    /// 全状態のスナップショットを取る（設計書 §4.4）。
    /// CPU状態はコア側がシリアライズしたものを渡す（マシン層は中身を知らない）。
    pub fn snapshot(&self, cpu_state: Vec<u8>) -> Snapshot {
        Snapshot {
            format_version: SNAPSHOT_FORMAT_VERSION,
            cycle: self.clock.now(),
            cpu_state,
            ram: self.bus.ram().save_contents(),
            device_states: self.bus.save_devices(),
            irq_lines: self.irq_lines.save_state(),
            input_log: self.input_log.clone(),
        }
    }

    /// マシン層分の状態をスナップショットから復元する。
    /// CPU状態の復元は、呼び出し側が `CpuCore::load_state` で行う。
    pub fn restore(&mut self, snapshot: &Snapshot) -> Result<()> {
        snapshot.check_version()?;
        self.bus.ram_mut().restore_contents(&snapshot.ram)?;
        self.bus.load_devices(&snapshot.device_states)?;
        self.irq_lines.load_state(&snapshot.irq_lines)?;
        self.input_log = snapshot.input_log.clone();
        self.clock = VirtualClock::default();
        self.clock.advance(snapshot.cycle);
        Ok(())
    }
}
