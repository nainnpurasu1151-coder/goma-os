//! アドレス空間とデバイスの共通インターフェース（設計書 §3.1, §3.2）。
//!
//! すべてのデバイスは `BusDevice` の5点だけを実装する：
//! read / write / tick / irq_pending / save_state・load_state。
//! デバイス同士の直接参照と、デバイスがコア内部を触ることを禁じる（§3.2）。

use std::cell::{Ref, RefCell, RefMut};
use std::rc::Rc;

use crate::error::{GomaError, Result};
use super::memory::Ram;

/// バスに接続されるデバイスの共通インターフェース。
pub trait BusDevice {
    /// レジスタ読み取り。`offset` はデバイス区間内の相対アドレス。
    fn read(&mut self, offset: u64, size: u8) -> Result<u64>;
    /// レジスタ書き込み。
    fn write(&mut self, offset: u64, size: u8, value: u64) -> Result<()>;
    /// 仮想時間の進行に合わせて内部状態を進める（設計書 §4.3： 実時間に依存させない）。
    fn tick(&mut self, cycles: u64);
    /// 割り込み要求を出しているか。
    fn irq_pending(&self) -> bool;
    /// 状態の書き出し（設計書 §4.4： 状態を持つ者は保存できなければならない）。
    fn save_state(&self) -> Vec<u8>;
    /// 状態の復元。
    fn load_state(&mut self, data: &[u8]) -> Result<()>;
}

/// デバイスをバスとホスト側（マシン層の仲介役）の両方から触るための共有ハンドル。
///
/// バス経由のアクセスは `BusDevice` の5点に限るという規律（§3.2）はそのままに、
/// 受信注入のような「バスの外からデバイスへ渡す入力」は、マシン層が保持する
/// このハンドルを通じてのみ行う。デバイス同士が持ち合うことは禁止したままであり、
/// ハンドルを持つのはマシン層だけである。
pub struct SharedDevice<T: BusDevice> {
    inner: Rc<RefCell<T>>,
}

impl<T: BusDevice> SharedDevice<T> {
    pub fn new(device: T) -> Self {
        SharedDevice {
            inner: Rc::new(RefCell::new(device)),
        }
    }

    pub fn borrow(&self) -> Ref<'_, T> {
        self.inner.borrow()
    }

    pub fn borrow_mut(&self) -> RefMut<'_, T> {
        self.inner.borrow_mut()
    }
}

impl<T: BusDevice> Clone for SharedDevice<T> {
    fn clone(&self) -> Self {
        SharedDevice {
            inner: Rc::clone(&self.inner),
        }
    }
}

impl<T: BusDevice> BusDevice for SharedDevice<T> {
    fn read(&mut self, offset: u64, size: u8) -> Result<u64> {
        self.inner.borrow_mut().read(offset, size)
    }

    fn write(&mut self, offset: u64, size: u8, value: u64) -> Result<()> {
        self.inner.borrow_mut().write(offset, size, value)
    }

    fn tick(&mut self, cycles: u64) {
        self.inner.borrow_mut().tick(cycles)
    }

    fn irq_pending(&self) -> bool {
        self.inner.borrow().irq_pending()
    }

    fn save_state(&self) -> Vec<u8> {
        self.inner.borrow().save_state()
    }

    fn load_state(&mut self, data: &[u8]) -> Result<()> {
        self.inner.borrow_mut().load_state(data)
    }
}

#[derive(Debug, Clone, Copy)]
enum RegionKind {
    Ram,
    Device(usize),
}

#[derive(Debug, Clone, Copy)]
struct Region {
    base: u64,
    len: u64,
    kind: RegionKind,
}

/// 物理アドレス空間。区間（RAMまたはデバイス）の列として定義される。
/// 未割り当て区間へのアクセスは `AddressOutOfRange` として明示的に失敗する。
///
/// RAM は共有ハンドル（`Rc<RefCell<Ram>>`）で保持する。virtio のように
/// ゲストメモリへ DMA するデバイスは、マシン層の仲介でこのハンドルを受け取り、
/// バス経由のアクセスと同じ RAM 実体を触る（設計書 §3.2： デバイス同士の
/// 直接参照は禁止のままであり、ハンドルを渡すのはマシン層だけである）。
/// スナップショット復元は同じ RAM 実体の内容差し替えで行われるため、
/// 復元後もデバイス側ハンドルは正しい実体を指し続ける。
pub struct AddressSpace {
    ram: Rc<RefCell<Ram>>,
    devices: Vec<Box<dyn BusDevice>>,
    regions: Vec<Region>,
    /// I/Oポート空間（x86のIN/OUT用。MMIOとは別のアドレス空間）。
    /// ポートデバイスも `devices` に格納するため、スナップショット
    /// （save/load_devices）の対象に自動的に含まれる。
    /// (ポート基底, 長さ, devices へのインデックス)
    port_regions: Vec<(u16, u16, usize)>,
}

impl AddressSpace {
    pub fn new(ram: Ram) -> Self {
        let ram_region = Region {
            base: ram.base(),
            len: ram.size() as u64,
            kind: RegionKind::Ram,
        };
        AddressSpace {
            ram: Rc::new(RefCell::new(ram)),
            devices: Vec::new(),
            regions: vec![ram_region],
            port_regions: Vec::new(),
        }
    }

    /// デバイスをアドレス空間に接続する（マシン定義からのみ呼ばれる想定）。
    pub fn map_device(&mut self, base: u64, len: u64, device: Box<dyn BusDevice>) {
        let index = self.devices.len();
        self.devices.push(device);
        self.regions.push(Region {
            base,
            len,
            kind: RegionKind::Device(index),
        });
    }

    /// デバイスをI/Oポート空間に接続する（x86のIN/OUT命令用）。
    /// ポート番号は16ビット空間（0x0000–0xFFFF）。未割り当てポートへの
    /// アクセスはMMIOと同様に明示的に失敗させる（設計書 §3.1の規律）。
    pub fn map_port_device(&mut self, base: u16, len: u16, device: Box<dyn BusDevice>) {
        let index = self.devices.len();
        self.devices.push(device);
        self.port_regions.push((base, len, index));
    }

    fn locate_port(&self, port: u16, size: u8) -> Result<(usize, u16)> {
        let end = port as u32 + size as u32;
        for &(base, len, index) in &self.port_regions {
            if port >= base && end <= base as u32 + len as u32 {
                return Ok((index, base));
            }
        }
        Err(GomaError::AddressOutOfRange {
            addr: port as u64,
        })
    }

    /// I/Oポートからの読み取り（x86 IN命令用）。
    pub fn port_read(&mut self, port: u16, size: u8) -> Result<u64> {
        let (index, base) = self.locate_port(port, size)?;
        self.devices[index].read((port - base) as u64, size)
    }

    /// I/Oポートへの書き込み（x86 OUT命令用）。
    pub fn port_write(&mut self, port: u16, size: u8, value: u64) -> Result<()> {
        let (index, base) = self.locate_port(port, size)?;
        self.devices[index].write((port - base) as u64, size, value)
    }

    fn locate(&self, addr: u64, size: u8) -> Result<(RegionKind, u64)> {
        for region in &self.regions {
            if addr >= region.base && addr + size as u64 <= region.base + region.len {
                return Ok((region.kind, region.base));
            }
        }
        Err(GomaError::AddressOutOfRange { addr })
    }

    pub fn read(&mut self, addr: u64, size: u8) -> Result<u64> {
        let (kind, base) = self.locate(addr, size)?;
        match kind {
            RegionKind::Ram => self.ram.borrow().read(addr, size),
            RegionKind::Device(i) => self.devices[i].read(addr - base, size),
        }
    }

    pub fn write(&mut self, addr: u64, size: u8, value: u64) -> Result<()> {
        let (kind, base) = self.locate(addr, size)?;
        match kind {
            RegionKind::Ram => self.ram.borrow_mut().write(addr, size, value),
            RegionKind::Device(i) => self.devices[i].write(addr - base, size, value),
        }
    }

    /// 全デバイスへ仮想時間を進める。
    pub fn tick_all(&mut self, cycles: u64) {
        for device in &mut self.devices {
            device.tick(cycles);
        }
    }

    /// 全デバイスの状態を書き出す（スナップショットの部品）。
    pub fn save_devices(&self) -> Vec<Vec<u8>> {
        self.devices.iter().map(|d| d.save_state()).collect()
    }

    /// 全デバイスの状態を復元する。個数が合わないスナップショットは受け付けない。
    pub fn load_devices(&mut self, states: &[Vec<u8>]) -> Result<()> {
        if states.len() != self.devices.len() {
            return Err(GomaError::Fault(format!(
                "デバイス状態の個数不一致: 期待 {}, 実際 {}",
                self.devices.len(),
                states.len()
            )));
        }
        for (device, state) in self.devices.iter_mut().zip(states.iter()) {
            device.load_state(state)?;
        }
        Ok(())
    }

    /// 接続済みデバイス数。
    pub fn device_count(&self) -> usize {
        self.devices.len()
    }

    /// 指定デバイス（接続順の番号）の割り込み要求状態。マシン層の配送用（§3.3）。
    pub fn device_irq_pending(&self, index: usize) -> bool {
        self.devices.get(index).map(|d| d.irq_pending()).unwrap_or(false)
    }

    pub fn ram(&self) -> Ref<'_, Ram> {
        self.ram.borrow()
    }

    pub fn ram_mut(&self) -> RefMut<'_, Ram> {
        self.ram.borrow_mut()
    }

    /// DMA デバイス構築用の RAM 共有ハンドル。マシン層の仲介でのみ渡す
    /// （デバイスが自分で RAM を探しに行く経路は作らない、§3.2）。
    pub fn ram_handle(&self) -> Rc<RefCell<Ram>> {
        Rc::clone(&self.ram)
    }
}
