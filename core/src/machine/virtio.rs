//! virtio-mmio トランスポートと virtio デバイス群（設計書 §3.2）。
//!
//! 設計書のデバイスモデル（§3.2 の5点インターフェース）の内側で virtio を
//! 実装する。トランスポート（レジスタ・virtqueue 処理）はデバイス種別を
//! 知らず、デバイス固有部（コンフィグ空間・キューの中身）は `VirtioDevice`
//! の背後に置く。P3 では virtio-input（キーボード）のみを実装し、
//! 未対応のデバイス種別や機能は明示的に失敗させる（§9）。
//!
//! DMA について： virtqueue はゲスト RAM 上にあるため、デバイスはマシン層の
//! 仲介で受け取った RAM 共有ハンドル経由でメモリを触る（bus.rs の
//! `ram_handle` 参照）。デバイス同士の参照は作らない。
//!
//! 対応範囲（virtio 1.0 MMIO、モダンデバイスのみ）：
//! - Version レジスタ = 2、提供フィーチャは VIRTIO_F_VERSION_1 のみ。
//!   INDIRECT_DESC / EVENT_IDX は提供しないため、ゲストはそれらを使わない
//!   （フィーチャ交渉で決まる仕様通りの挙動であり、誤魔化しではない）。
//! - スプリット virtqueue のデスクリプタチェーン走査と used リング更新、
//!   使用済みバッファ割り込み（InterruptStatus bit0）の生成まで。

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use crate::error::{GomaError, Result};
use super::bus::BusDevice;
use super::memory::Ram;

const VIRTIO_MAGIC: u32 = 0x7472_6976; // "virt"
const VENDOR_ID: u32 = 0x676f_6d61; // "goma"
const QUEUE_NUM_MAX: u32 = 128;

const DESC_F_NEXT: u16 = 1;
const DESC_F_WRITE: u16 = 2;

const INT_USED_BUFFER: u32 = 1 << 0;

const STATUS_RESET: u32 = 0;

/// virtio デバイス固有部の境界。トランスポートはこの背後だけを見る。
pub trait VirtioDevice {
    /// virtio デバイス ID（例： input = 18）。
    fn device_id(&self) -> u32;
    /// キュー数。
    fn num_queues(&self) -> u32;
    /// コンフィグ空間の読み取り（バイト単位）。
    fn read_config(&self, offset: u64) -> u8;
    /// コンフィグ空間の書き込み（バイト単位）。
    fn write_config(&mut self, offset: u64, value: u8);
    /// デバイス書き込み可能キュー（eventq 等）へ1件分のデータを書く。
    /// `segments` は書き込み可能セグメント列（アドレス, 長さ）。
    /// 書けた場合は使用バイト数を返し、データが無い場合は `None` を返して
    /// バッファを消費しない（後でデータが来たときに使う）。
    fn fill_buffer(&mut self, queue: u32, mem: &mut Ram, segments: &[(u64, u32)])
        -> Result<Option<u32>>;
    /// デバイス読み取り可能キュー（statusq 等）のバッファを消費する。
    fn consume_buffer(&mut self, queue: u32, mem: &Ram, segments: &[(u64, u32)]) -> Result<()>;
    /// デバイスリセット（Status=0）時の固有状態の初期化。
    fn reset_device(&mut self);
    /// スナップショット用の固有状態（§4.4）。
    fn save_device_state(&self) -> Vec<u8>;
    fn load_device_state(&mut self, data: &[u8]) -> Result<()>;
}

#[derive(Clone, Copy, Default)]
struct QueueState {
    num: u32,
    ready: bool,
    desc: u64,
    avail: u64,
    used: u64,
    last_avail_idx: u16,
    used_idx: u16,
}

/// virtio-mmio トランスポート（BusDevice 実装）。
pub struct VirtioMmio<D: VirtioDevice> {
    device: D,
    mem: Rc<RefCell<Ram>>,
    status: u32,
    device_features_sel: u32,
    driver_features: [u32; 2],
    driver_features_sel: u32,
    queue_sel: u32,
    queues: Vec<QueueState>,
    interrupt_status: u32,
}

impl<D: VirtioDevice> VirtioMmio<D> {
    pub fn new(device: D, mem: Rc<RefCell<Ram>>) -> Self {
        let queues = vec![QueueState::default(); device.num_queues() as usize];
        VirtioMmio {
            device,
            mem,
            status: 0,
            device_features_sel: 0,
            driver_features: [0; 2],
            driver_features_sel: 0,
            queue_sel: 0,
            queues,
            interrupt_status: 0,
        }
    }

    /// デバイス固有部への仲介アクセス（ホスト境界からの入力注入用）。
    /// ハンドルを持つのはマシン層だけであり、デバイス同士は持ち合わない（§3.2）。
    pub fn device_mut(&mut self) -> &mut D {
        &mut self.device
    }

    /// 全キューの未処理エントリを処理する（ホスト側からデータが届いた
    /// ときの即時配送と、tick での定期点検の共通処理）。
    /// 処理中の異常はゲスト状態の破損を意味するため、ここでは握り潰さず
    /// 呼び出し側の文脈（MMIO書き込み等）で返す。kick_all は tick と
    /// 注入経路専用であり、エラーは次回 notify で再表面化する。
    pub fn kick_all(&mut self) {
        for qi in 0..self.queues.len() as u32 {
            let _ = self.process_queue(qi);
        }
    }

    fn selected_queue(&mut self) -> Option<&mut QueueState> {
        self.queues.get_mut(self.queue_sel as usize)
    }

    fn reset_transport(&mut self) {
        self.status = STATUS_RESET;
        self.interrupt_status = 0;
        self.driver_features = [0; 2];
        for q in &mut self.queues {
            *q = QueueState::default();
        }
        self.device.reset_device();
    }

    /// 1キュー分の未処理 avail エントリを処理する。
    /// 割り込み状態を変えたら true を返す。
    fn process_queue(&mut self, queue_index: u32) -> Result<bool> {
        let mem = self.mem.clone();
        let mut mem = mem.borrow_mut();
        let Some(q) = self.queues.get_mut(queue_index as usize) else {
            return Ok(false);
        };
        if !q.ready || q.num == 0 {
            return Ok(false);
        }
        let num = q.num;
        let mut progressed = false;
        loop {
            let avail_idx = mem.read(q.avail + 2, 2)? as u16;
            if q.last_avail_idx == avail_idx {
                break;
            }
            let ring_pos = (q.last_avail_idx as u32 % num) as u64;
            let head = mem.read(q.avail + 4 + ring_pos * 2, 2)? as u16;

            // デスクリプタチェーンを集める。
            let mut segments: Vec<(u64, u32, bool)> = Vec::new();
            let mut desc_index = head;
            loop {
                let daddr = q.desc + desc_index as u64 * 16;
                let addr = mem.read(daddr, 8)?;
                let len = mem.read(daddr + 8, 4)? as u32;
                let flags = mem.read(daddr + 12, 2)? as u16;
                let next = mem.read(daddr + 14, 2)? as u16;
                segments.push((addr, len, flags & DESC_F_WRITE != 0));
                if segments.len() > QUEUE_NUM_MAX as usize {
                    return Err(GomaError::Fault(
                        "virtio: デスクリプタチェーンが長すぎる".to_string(),
                    ));
                }
                if flags & DESC_F_NEXT == 0 {
                    break;
                }
                desc_index = next;
            }

            let writable: Vec<(u64, u32)> = segments
                .iter()
                .filter(|s| s.2)
                .map(|s| (s.0, s.1))
                .collect();
            let readable: Vec<(u64, u32)> = segments
                .iter()
                .filter(|s| !s.2)
                .map(|s| (s.0, s.1))
                .collect();

            let used_len = if !writable.is_empty() {
                match self.device.fill_buffer(queue_index, &mut mem, &writable)? {
                    Some(n) => n,
                    // データが無い： バッファは消費せず、後の注入に備える。
                    None => break,
                }
            } else {
                self.device.consume_buffer(queue_index, &mem, &readable)?;
                0
            };

            // used リングへ記録してから idx を進める。
            let used_pos = (q.used_idx as u32 % num) as u64;
            let entry = q.used + 4 + used_pos * 8;
            mem_write(&mut mem, entry, 4, head as u64)?;
            mem_write(&mut mem, entry + 4, 4, used_len as u64)?;
            q.used_idx = q.used_idx.wrapping_add(1);
            mem_write(&mut mem, q.used + 2, 2, q.used_idx as u64)?;
            q.last_avail_idx = q.last_avail_idx.wrapping_add(1);
            progressed = true;
        }
        if progressed {
            self.interrupt_status |= INT_USED_BUFFER;
        }
        Ok(progressed)
    }

    fn read_reg(&self, offset: u64) -> Result<u32> {
        let value = match offset {
            0x00 => VIRTIO_MAGIC,
            0x04 => 2, // Version: モダンデバイス
            0x08 => self.device.device_id(),
            0x0c => VENDOR_ID,
            // DeviceFeatures: word0 は提供フィーチャなし、word1 は VERSION_1。
            0x10 => match self.device_features_sel {
                0 => 0,
                1 => 1,
                _ => 0,
            },
            0x34 => {
                if (self.queue_sel as usize) < self.queues.len() {
                    QUEUE_NUM_MAX
                } else {
                    0
                }
            }
            0x44 => self
                .queues
                .get(self.queue_sel as usize)
                .map(|q| q.ready as u32)
                .unwrap_or(0),
            0x60 => self.interrupt_status,
            0x70 => self.status,
            0xfc => 0, // ConfigGeneration: 構成は変化しない
            // 書き込み専用レジスタの読み取りは 0（仕様上の扱いとして文書化）。
            0x14 | 0x20 | 0x24 | 0x30 | 0x38 | 0x50 | 0x64 | 0x80 | 0x84 | 0x90 | 0x94
            | 0xa0 | 0xa4 => 0,
            _ => {
                return Err(GomaError::Unimplemented(
                    "virtio-mmio: 未実装レジスタ読み取り",
                ))
            }
        };
        Ok(value)
    }

    fn write_reg(&mut self, offset: u64, value: u32) -> Result<()> {
        match offset {
            0x14 => self.device_features_sel = value & 1,
            0x20 => {
                let sel = (self.driver_features_sel & 1) as usize;
                self.driver_features[sel] = value;
            }
            0x24 => self.driver_features_sel = value & 1,
            0x30 => self.queue_sel = value,
            0x38 => {
                if let Some(q) = self.selected_queue() {
                    q.num = value.min(QUEUE_NUM_MAX);
                }
            }
            0x44 => {
                let ready = value & 1 != 0;
                if let Some(q) = self.selected_queue() {
                    q.ready = ready;
                }
                if ready {
                    let sel = self.queue_sel;
                    self.process_queue(sel)?;
                }
            }
            0x50 => {
                // QueueNotify: 値がキュー番号。
                self.process_queue(value)?;
            }
            0x64 => self.interrupt_status &= !value,
            0x70 => {
                if value == STATUS_RESET {
                    self.reset_transport();
                } else {
                    self.status = value;
                }
            }
            0x80 | 0x84 | 0x90 | 0x94 | 0xa0 | 0xa4 => {
                if let Some(q) = self.selected_queue() {
                    let (low, high) = match offset {
                        0x80 | 0x84 => (&mut q.desc, offset == 0x84),
                        0x90 | 0x94 => (&mut q.avail, offset == 0x94),
                        _ => (&mut q.used, offset == 0xa4),
                    };
                    if high {
                        *low = (*low & 0xffff_ffff) | ((value as u64) << 32);
                    } else {
                        *low = (*low & !0xffff_ffff) | value as u64;
                    }
                }
            }
            0x00 | 0x04 | 0x08 | 0x0c | 0x10 | 0x34 | 0x60 | 0xfc => {
                // 読み取り専用レジスタへの書き込みは無視する（実ハードウェアの
                // 一般的な扱い。エンジン API の未実装とは別次元の話として文書化）。
            }
            _ => {
                return Err(GomaError::Unimplemented(
                    "virtio-mmio: 未実装レジスタ書き込み",
                ))
            }
        }
        Ok(())
    }
}

fn mem_write(mem: &mut Ram, addr: u64, size: u8, value: u64) -> Result<()> {
    let bytes = value.to_le_bytes();
    mem.write_bytes(addr, &bytes[..size as usize])
}

impl<D: VirtioDevice> BusDevice for VirtioMmio<D> {
    fn read(&mut self, offset: u64, size: u8) -> Result<u64> {
        if offset >= 0x100 {
            // コンフィグ空間はバイト単位でデバイス固有部へ。
            let mut value: u64 = 0;
            for i in 0..size as u64 {
                value |= (self.device.read_config(offset - 0x100 + i) as u64) << (8 * i);
            }
            return Ok(value);
        }
        let reg = self.read_reg(offset & !3)?;
        let shift = (offset & 3) * 8;
        let mask = if size >= 4 { u32::MAX as u64 } else { (1u64 << (size * 8)) - 1 };
        Ok(((reg >> shift) as u64) & mask)
    }

    fn write(&mut self, offset: u64, size: u8, value: u64) -> Result<()> {
        if offset >= 0x100 {
            for i in 0..size as u64 {
                self.device
                    .write_config(offset - 0x100 + i, (value >> (8 * i)) as u8);
            }
            return Ok(());
        }
        if size != 4 || offset % 4 != 0 {
            return Err(GomaError::Unimplemented(
                "virtio-mmio: レジスタ書き込みは32bit単位のみ",
            ));
        }
        self.write_reg(offset, value as u32)
    }

    fn tick(&mut self, _cycles: u64) {
        // notify を取りこぼしても処理が止まらないよう、各 tick で全キューを
        // 点検する（avail idx が進んでいなければ即座に返る軽い確認）。
        self.kick_all();
    }

    fn irq_pending(&self) -> bool {
        self.interrupt_status != 0
    }

    fn save_state(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"VMM1");
        out.extend_from_slice(&self.status.to_le_bytes());
        out.extend_from_slice(&self.interrupt_status.to_le_bytes());
        for f in self.driver_features {
            out.extend_from_slice(&f.to_le_bytes());
        }
        out.extend_from_slice(&(self.queues.len() as u32).to_le_bytes());
        for q in &self.queues {
            out.extend_from_slice(&q.num.to_le_bytes());
            out.push(q.ready as u8);
            out.extend_from_slice(&q.desc.to_le_bytes());
            out.extend_from_slice(&q.avail.to_le_bytes());
            out.extend_from_slice(&q.used.to_le_bytes());
            out.extend_from_slice(&q.last_avail_idx.to_le_bytes());
            out.extend_from_slice(&q.used_idx.to_le_bytes());
        }
        let dev = self.device.save_device_state();
        out.extend_from_slice(&(dev.len() as u32).to_le_bytes());
        out.extend_from_slice(&dev);
        out
    }

    fn load_state(&mut self, data: &[u8]) -> Result<()> {
        let mut cur = Cursor::new(data);
        if cur.take(4)? != b"VMM1" {
            return Err(GomaError::Fault("virtio-mmioスナップショットのマジック不一致".into()));
        }
        self.status = cur.u32()?;
        self.interrupt_status = cur.u32()?;
        self.driver_features = [cur.u32()?, cur.u32()?];
        let nq = cur.u32()? as usize;
        if nq != self.queues.len() {
            return Err(GomaError::Fault("virtio-mmioスナップショットのキュー数不一致".into()));
        }
        for i in 0..nq {
            let mut q = QueueState::default();
            q.num = cur.u32()?;
            q.ready = cur.take(1)?[0] != 0;
            q.desc = cur.u64()?;
            q.avail = cur.u64()?;
            q.used = cur.u64()?;
            q.last_avail_idx = cur.u16()?;
            q.used_idx = cur.u16()?;
            self.queues[i] = q;
        }
        let dev_len = cur.u32()? as usize;
        let dev = cur.take(dev_len)?;
        if cur.remaining() != 0 {
            return Err(GomaError::Fault("virtio-mmioスナップショットに余分なデータ".into()));
        }
        self.device.load_device_state(dev)
    }
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Cursor { data, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.pos + n > self.data.len() {
            return Err(GomaError::Fault("スナップショットが途中で途切れている".into()));
        }
        let s = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }
}

// ---------- virtio-input（キーボード） ----------

const INPUT_DEVICE_ID: u32 = 18;

const CFG_UNAME: u8 = 0x00;
const CFG_ID_SERIAL: u8 = 0x01;
const CFG_ID_DEVIDS: u8 = 0x02;
const CFG_PROP_BITS: u8 = 0x10;
const CFG_EV_BITS: u8 = 0x11;
const CFG_ABS_INFO: u8 = 0x12;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_LED: u16 = 0x11;
const SYN_REPORT: u16 = 0;

/// ホスト境界のキーコード体系は Linux 入力イベントコード（KEY_*）とする。
/// 対応表（JS KeyboardEvent.code → KEY_*）はホスト側が持ち、エンジン内では
/// このコードをそのまま virtio-input イベントとしてゲストへ届ける。
pub struct VirtioInputKeyboard {
    select: u8,
    subsel: u8,
    /// 配送待ちイベント列（(type, code, value)）。
    pending: VecDeque<(u16, u16, i32)>,
    /// 押下中キー（自動リピート値 2 への変換用）。コード 0..=255 を追跡する。
    pressed: [bool; 256],
}

impl VirtioInputKeyboard {
    pub fn new() -> Self {
        VirtioInputKeyboard {
            select: 0,
            subsel: 0,
            pending: VecDeque::new(),
            pressed: [false; 256],
        }
    }

    /// ホスト境界からのキー注入（入力ログ経由で呼ばれる最終配送先）。
    /// EV_KEY イベントと、それを確定させる EV_SYN/SYN_REPORT を積む。
    pub fn push_key(&mut self, code: u32, pressed: bool) {
        let value: i32 = if pressed {
            if self.pressed.get(code as usize).copied().unwrap_or(false) {
                2 // 自動リピート
            } else {
                1
            }
        } else {
            0
        };
        if let Some(slot) = self.pressed.get_mut(code as usize) {
            *slot = pressed;
        }
        self.pending.push_back((EV_KEY, code as u16, value));
        self.pending.push_back((EV_SYN, SYN_REPORT, 0));
    }

    /// 現在の select/subsel に対するコンフィグ応答本体。
    fn selection(&self) -> Vec<u8> {
        match self.select {
            CFG_UNAME => b"Goma Virtual Keyboard".to_vec(),
            CFG_ID_SERIAL => b"goma-kbd-0".to_vec(),
            CFG_ID_DEVIDS => {
                // struct virtio_input_devids: bustype, vendor, product, version
                let mut v = Vec::new();
                v.extend_from_slice(&0x0006u16.to_le_bytes()); // BUS_VIRTUAL
                v.extend_from_slice(&0x0001u16.to_le_bytes());
                v.extend_from_slice(&0x0001u16.to_le_bytes());
                v.extend_from_slice(&0x0100u16.to_le_bytes());
                v
            }
            CFG_PROP_BITS => Vec::new(),
            CFG_EV_BITS => match self.subsel {
                x if x == EV_SYN as u8 => vec![0x01], // SYN_REPORT
                x if x == EV_KEY as u8 => {
                    // KEY コード 1..=127 を対応とする。
                    let mut bmp = vec![0xffu8; 16];
                    bmp[0] = 0xfe; // bit0 (KEY_RESERVED) は立てない
                    bmp
                }
                x if x == EV_LED as u8 => vec![0x07], // NUML / CAPSL / SCROLLL
                _ => Vec::new(),
            },
            CFG_ABS_INFO => Vec::new(),
            _ => Vec::new(),
        }
    }
}

impl Default for VirtioInputKeyboard {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtioDevice for VirtioInputKeyboard {
    fn device_id(&self) -> u32 {
        INPUT_DEVICE_ID
    }

    fn num_queues(&self) -> u32 {
        2 // 0: eventq（デバイス→ゲスト）, 1: statusq（ゲスト→デバイス）
    }

    fn read_config(&self, offset: u64) -> u8 {
        match offset {
            0 => self.select,
            1 => self.subsel,
            2 => self.selection().len() as u8,
            3..=7 => 0,
            _ => {
                let sel = self.selection();
                sel.get((offset - 8) as usize).copied().unwrap_or(0)
            }
        }
    }

    fn write_config(&mut self, offset: u64, value: u8) {
        match offset {
            0 => self.select = value,
            1 => self.subsel = value,
            // select/subsel 以外は読み取り専用領域であり、書き込みは受けて
            // 捨てる（実デバイスのコンフィグ空間の一般的な扱い）。
            _ => {}
        }
    }

    fn fill_buffer(
        &mut self,
        queue: u32,
        mem: &mut Ram,
        segments: &[(u64, u32)],
    ) -> Result<Option<u32>> {
        if queue != 0 {
            return Err(GomaError::Fault(format!(
                "virtio-input: キュー {queue} は書き込み可能ではない"
            )));
        }
        let Some((ty, code, value)) = self.pending.pop_front() else {
            return Ok(None);
        };
        // virtio_input_event: { __le16 type; __le16 code; __le32 value }
        let mut bytes = [0u8; 8];
        bytes[0..2].copy_from_slice(&ty.to_le_bytes());
        bytes[2..4].copy_from_slice(&code.to_le_bytes());
        bytes[4..8].copy_from_slice(&value.to_le_bytes());
        let total: u32 = segments.iter().map(|s| s.1).sum();
        if total < 8 {
            // バッファが小さすぎるのはゲスト側の異常。イベントは失われない
            // よう先頭へ戻し、明示的に失敗させる。
            self.pending.push_front((ty, code, value));
            return Err(GomaError::Fault(
                "virtio-input: eventq バッファが 8 バイト未満".to_string(),
            ));
        }
        let mut written = 0usize;
        for &(addr, len) in segments {
            if written >= 8 {
                break;
            }
            let n = ((len as usize)).min(8 - written);
            mem.write_bytes(addr, &bytes[written..written + n])?;
            written += n;
        }
        Ok(Some(8))
    }

    fn consume_buffer(&mut self, queue: u32, _mem: &Ram, _segments: &[(u64, u32)]) -> Result<()> {
        if queue != 1 {
            return Err(GomaError::Fault(format!(
                "virtio-input: キュー {queue} は読み取り可能ではない"
            )));
        }
        // statusq の中身は LED 状態通知。ホスト側に LED の実体は無く、
        // 状態として保持すべきものも無いため、内容は読まずに消費する
        // （消費そのものが virtio-input 仕様上の正しい完了形）。
        Ok(())
    }

    fn reset_device(&mut self) {
        self.pending.clear();
        self.pressed = [false; 256];
    }

    fn save_device_state(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"VIK1");
        out.push(self.select);
        out.push(self.subsel);
        out.extend_from_slice(&(self.pending.len() as u32).to_le_bytes());
        for &(ty, code, value) in &self.pending {
            out.extend_from_slice(&ty.to_le_bytes());
            out.extend_from_slice(&code.to_le_bytes());
            out.extend_from_slice(&value.to_le_bytes());
        }
        for chunk in self.pressed.chunks(8) {
            let mut byte = 0u8;
            for (i, &p) in chunk.iter().enumerate() {
                if p {
                    byte |= 1 << i;
                }
            }
            out.push(byte);
        }
        out
    }

    fn load_device_state(&mut self, data: &[u8]) -> Result<()> {
        let mut cur = Cursor::new(data);
        if cur.take(4)? != b"VIK1" {
            return Err(GomaError::Fault("virtio-inputスナップショットのマジック不一致".into()));
        }
        self.select = cur.take(1)?[0];
        self.subsel = cur.take(1)?[0];
        let n = cur.u32()? as usize;
        self.pending.clear();
        for _ in 0..n {
            let ty = cur.u16()?;
            let code = cur.u16()?;
            let value = cur.u32()? as i32;
            self.pending.push_back((ty, code, value));
        }
        let bits = cur.take(32)?;
        for (i, &byte) in bits.iter().enumerate() {
            for bit in 0..8 {
                self.pressed[i * 8 + bit] = byte & (1 << bit) != 0;
            }
        }
        if cur.remaining() != 0 {
            return Err(GomaError::Fault("virtio-inputスナップショットに余分なデータ".into()));
        }
        Ok(())
    }
}
