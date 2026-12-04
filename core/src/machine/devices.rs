//! デバイス群（設計書 §3.2）と割り込み線の抽象（§3.3）。
//!
//! ここにあるのは骨格であり、各デバイスの完成形の仕様は設計書 §3.2 の表に従う。
//! 未実装のレジスタ挙動は `Unimplemented` として明示的に失敗させる（§9）。

use std::collections::VecDeque;

use crate::error::{GomaError, Result};
use super::bus::BusDevice;

/// 番号付き割り込み線の束（設計書 §3.3）。
/// デバイスは線に対して要求を立てるだけであり、「どの例外として届くか」は
/// コア側アダプタ（GIC / APIC / PLIC 相当）の仕事として分離する。
pub struct IrqLines {
    lines: Vec<bool>,
}

impl IrqLines {
    pub fn new(count: usize) -> Self {
        IrqLines {
            lines: vec![false; count],
        }
    }

    pub fn raise(&mut self, line: u32) {
        if let Some(slot) = self.lines.get_mut(line as usize) {
            *slot = true;
        }
    }

    pub fn lower(&mut self, line: u32) {
        if let Some(slot) = self.lines.get_mut(line as usize) {
            *slot = false;
        }
    }

    pub fn is_asserted(&self, line: u32) -> bool {
        self.lines.get(line as usize).copied().unwrap_or(false)
    }

    pub fn any_asserted(&self) -> bool {
        self.lines.iter().any(|&l| l)
    }

    pub fn save_state(&self) -> Vec<u8> {
        self.lines.iter().map(|&l| l as u8).collect()
    }

    pub fn load_state(&mut self, data: &[u8]) -> Result<()> {
        if data.len() != self.lines.len() {
            return Err(GomaError::Fault(
                "割り込み線スナップショットの長さ不一致".to_string(),
            ));
        }
        for (slot, &byte) in self.lines.iter_mut().zip(data.iter()) {
            *slot = byte != 0;
        }
        Ok(())
    }
}

/// 16550系UARTの骨格。カーネル起動ログの出口であり、初期の唯一の入出力。
///
/// 状態： 割り込み有効化レジスタ、受信キュー、送信済み出力（ホストが回収する）。
/// 受信キューも状態の一部としてスナップショット対象に含める。
///
/// レジスタモデル（PC/AT 16550A 準拠の範囲）：
/// - LCR bit7 (DLAB) が 1 のとき、オフセット0/1は分周ラッチ（DLL/DLM）に
///   なる。分周値は保持して読み戻すだけ（仮想時間では速度の意味を持たない）。
/// - IIR は割り込み無し時に 0x01、受信データ割り込み時に 0x04 を返す。
///   FCR bit0 が立っていれば FIFO 有効ビット（0xC0）を立てる。
/// - MSR はモデム未接続のため CTS/DSR を立てた固定値 0x30 を返す
///   （送信待ちで停まるゲストを避けるための、文書化された固定値）。
/// - LSR/MSR への書き込みは読み取り専用レジスタのため仕様通り無視する。
/// - スクラッチレジスタ（オフセット7）は値を保持して読み戻す。
pub struct Uart16550 {
    interrupt_enable: u8,
    rx_queue: VecDeque<u8>,
    /// ホスト境界が回収する送信出力。
    pub tx_output: Vec<u8>,
    line_control: u8,
    divisor_low: u8,
    divisor_high: u8,
    modem_control: u8,
    fifo_control: u8,
    scratch: u8,
}

impl Uart16550 {
    pub fn new() -> Self {
        Uart16550 {
            interrupt_enable: 0,
            rx_queue: VecDeque::new(),
            tx_output: Vec::new(),
            line_control: 0,
            divisor_low: 0,
            divisor_high: 0,
            modem_control: 0,
            fifo_control: 0,
            scratch: 0,
        }
    }

    /// ホスト境界からの受信注入。ただし決定性のため、実運用では必ず
    /// 制御層の入力ログ（control::InputLog）を経由してから呼ばれる（設計書 §4.3）。
    pub fn inject_rx(&mut self, byte: u8) {
        self.rx_queue.push_back(byte);
    }

    fn dlab(&self) -> bool {
        self.line_control & 0x80 != 0
    }

    fn fifo_enabled(&self) -> bool {
        self.fifo_control & 0x01 != 0
    }
}

impl Default for Uart16550 {
    fn default() -> Self {
        Self::new()
    }
}

impl BusDevice for Uart16550 {
    fn read(&mut self, offset: u64, _size: u8) -> Result<u64> {
        match offset {
            // RBR（DLAB時はDLL）: 受信バッファ。空なら 0。
            0 => {
                if self.dlab() {
                    Ok(self.divisor_low as u64)
                } else {
                    Ok(self.rx_queue.pop_front().unwrap_or(0) as u64)
                }
            }
            // IER（DLAB時はDLM）: 割り込み有効化レジスタ
            1 => {
                if self.dlab() {
                    Ok(self.divisor_high as u64)
                } else {
                    Ok(self.interrupt_enable as u64)
                }
            }
            // IIR: 割り込み識別。受信データ割り込みが最優先。
            2 => {
                let fifo_bits = if self.fifo_enabled() { 0xC0 } else { 0x00 };
                if self.irq_pending() {
                    Ok((fifo_bits | 0x04) as u64)
                } else {
                    Ok((fifo_bits | 0x01) as u64)
                }
            }
            // LCR: ライン制御レジスタ
            3 => Ok(self.line_control as u64),
            // MCR: モデム制御レジスタ
            4 => Ok(self.modem_control as u64),
            // LSR: 送信空き常時 1、受信データ有無を bit0 に反映。
            5 => Ok(0x60 | (!self.rx_queue.is_empty()) as u64),
            // MSR: モデム未接続のため CTS/DSR を立てた固定値（上記注記参照）。
            6 => Ok(0x30),
            // SCR: スクラッチレジスタ
            7 => Ok(self.scratch as u64),
            _ => Err(GomaError::Unimplemented("UART: 未実装レジスタ読み取り")),
        }
    }

    fn write(&mut self, offset: u64, _size: u8, value: u64) -> Result<()> {
        match offset {
            // THR（DLAB時はDLL）: 送信バッファ → ホスト回収用出力へ。
            0 => {
                if self.dlab() {
                    self.divisor_low = value as u8;
                } else {
                    self.tx_output.push(value as u8);
                }
                Ok(())
            }
            // IER（DLAB時はDLM）
            1 => {
                if self.dlab() {
                    self.divisor_high = value as u8;
                } else {
                    self.interrupt_enable = value as u8;
                }
                Ok(())
            }
            // FCR: FIFO制御（書き込み専用。値は保持する）
            2 => {
                self.fifo_control = value as u8;
                Ok(())
            }
            // LCR: ライン制御レジスタ
            3 => {
                self.line_control = value as u8;
                Ok(())
            }
            // MCR: モデム制御レジスタ
            4 => {
                self.modem_control = value as u8;
                Ok(())
            }
            // LSR/MSR は読み取り専用のため書き込みは仕様通り無視する。
            5 | 6 => Ok(()),
            // SCR: スクラッチレジスタ
            7 => {
                self.scratch = value as u8;
                Ok(())
            }
            _ => Err(GomaError::Unimplemented("UART: 未実装レジスタ書き込み")),
        }
    }

    fn tick(&mut self, _cycles: u64) {
        // UARTは仮想時間で変化する内部状態を持たない（骨格段階）。
    }

    fn irq_pending(&self) -> bool {
        self.interrupt_enable & 0x01 != 0 && !self.rx_queue.is_empty()
    }

    fn save_state(&self) -> Vec<u8> {
        // 形式: ['U', 1, IER, LCR, DLL, DLM, MCR, FCR, SCR, ...受信キュー]
        // 旧形式（[IER, ...受信キュー]、マジック無し）も load_state で
        // 受け付けるため、既存スナップショットとの互換性を保つ。
        let mut out = vec![
            b'U',
            1,
            self.interrupt_enable,
            self.line_control,
            self.divisor_low,
            self.divisor_high,
            self.modem_control,
            self.fifo_control,
            self.scratch,
        ];
        out.extend(self.rx_queue.iter().copied());
        out
    }

    fn load_state(&mut self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Err(GomaError::Fault("UARTスナップショットが空".to_string()));
        }
        if data[0] == b'U' {
            if data.len() < 9 {
                return Err(GomaError::Fault(
                    "UARTスナップショットが短すぎる".to_string(),
                ));
            }
            if data[1] != 1 {
                return Err(GomaError::SnapshotVersionMismatch {
                    expected: 1,
                    found: data[1] as u32,
                });
            }
            self.interrupt_enable = data[2];
            self.line_control = data[3];
            self.divisor_low = data[4];
            self.divisor_high = data[5];
            self.modem_control = data[6];
            self.fifo_control = data[7];
            self.scratch = data[8];
            self.rx_queue = data[9..].iter().copied().collect();
            Ok(())
        } else {
            // 旧形式: [IER, ...受信キュー]。新規レジスタは初期値のまま。
            self.interrupt_enable = data[0];
            self.rx_queue = data[1..].iter().copied().collect();
            Ok(())
        }
    }
}

/// ARM PL011 UART。ARM64 virt配置（QEMU virt互換）の標準シリアルであり、
/// Linuxの `amba-pl011` ドライバと earlycon が相手にする実デバイス仕様に沿う。
///
/// レジスタ配置は PrimeCell PL011 技術リファレンス準拠：
/// DR(0x00) / RSR(0x04) / FR(0x18) / ILPR(0x20) / IBRD(0x24) / FBRD(0x28) /
/// LCRH(0x2C) / CR(0x30) / IFLS(0x34) / IMSC(0x38) / RIS(0x3C) / MIS(0x40) /
/// ICR(0x44) / DMACR(0x48) / 周辺ID(0xFE0–0xFFC)。
///
/// モデル上の簡略化（文書化された扱い）：
/// - 送信FIFOはホスト回収用キューへ即座に流れるため、TXFF は常に 0、
///   TXFE は常に 1、BUSY は常に 0。送信割り込み（TXRIS）は FIFO が
///   しきい値以下＝常時成立として立てる（実機の空FIFO時の挙動と同じ）。
/// - 割り込み状態（RIS）は FIFO 状態からの組み合わせ論理とする。
///   ICR によるラッチ解除はエラー割り込み系のみが対象であり、本モデルでは
///   エラー割り込みを生成しないため ICR 書き込みは受理して捨てる。
/// - ボーレート生成（IBRD/FBRD）は値を保持して読み戻すだけで、
///   実際の転送速度には影響しない（仮想時間では意味を持たないため）。
pub struct Pl011 {
    rx_queue: VecDeque<u8>,
    /// ホスト境界が回収する送信出力（16550と同じくスナップショット対象外）。
    pub tx_output: Vec<u8>,
    ilpr: u32,
    ibrd: u32,
    fbrd: u32,
    lcrh: u32,
    cr: u32,
    ifls: u32,
    imsc: u32,
    dmacr: u32,
}

// PL011 割り込みビット（RIS/MIS/IMSC/ICR 共通）。
const PL011_INT_RX: u32 = 1 << 4;
const PL011_INT_TX: u32 = 1 << 5;

impl Pl011 {
    pub fn new() -> Self {
        Pl011 {
            rx_queue: VecDeque::new(),
            tx_output: Vec::new(),
            ilpr: 0,
            ibrd: 0,
            fbrd: 0,
            lcrh: 0,
            cr: 0x300, // CR リセット値（UARTEN=0, TXE=1, RXE=1）
            ifls: 0x12,
            imsc: 0,
            dmacr: 0,
        }
    }

    /// ホスト境界からの受信注入（16550と同じく、実運用では入力ログ経由）。
    pub fn inject_rx(&mut self, byte: u8) {
        self.rx_queue.push_back(byte);
    }

    /// 生割り込み状態（組み合わせ論理）。
    fn raw_interrupt_status(&self) -> u32 {
        let mut ris = 0u32;
        if !self.rx_queue.is_empty() {
            ris |= PL011_INT_RX;
        }
        // 送信FIFOは常にしきい値以下（即時排出モデル）。
        ris |= PL011_INT_TX;
        ris
    }
}

impl Default for Pl011 {
    fn default() -> Self {
        Self::new()
    }
}

impl BusDevice for Pl011 {
    fn read(&mut self, offset: u64, _size: u8) -> Result<u64> {
        let value: u32 = match offset {
            // DR: 受信データ。空なら 0（実機ではエラー扱いだが、ポーリング側は
            // FR の RXFE を先に見るのが仕様上の作法であり、ここでは 0 を返す）。
            0x00 => self.rx_queue.pop_front().unwrap_or(0) as u32,
            // RSR: 受信ステータス。エラーなし。
            0x04 => 0,
            // FR: フラグ。bit3 BUSY=0, bit4 RXFE, bit5 TXFF=0, bit6 RXFF, bit7 TXFE=1。
            0x18 => {
                let mut fr = 0x80u32; // TXFE
                if self.rx_queue.is_empty() {
                    fr |= 0x10; // RXFE
                } else if self.rx_queue.len() >= 16 {
                    fr |= 0x40; // RXFF（FIFO深さ16として扱う）
                }
                fr
            }
            0x20 => self.ilpr,
            0x24 => self.ibrd,
            0x28 => self.fbrd,
            0x2c => self.lcrh,
            0x30 => self.cr,
            0x34 => self.ifls,
            0x38 => self.imsc,
            0x3c => self.raw_interrupt_status(),
            0x40 => self.raw_interrupt_status() & self.imsc,
            0x48 => self.dmacr,
            // 周辺ID / セルID（AMBA規格の固定値）。
            0xfe0 => 0x11,
            0xfe4 => 0x10,
            0xfe8 => 0x04,
            0xfec => 0x00,
            0xff0 => 0x0d,
            0xff4 => 0xf0,
            0xff8 => 0x05,
            0xffc => 0xb1,
            _ => {
                return Err(GomaError::Unimplemented(
                    "PL011: 未実装レジスタ読み取り",
                ))
            }
        };
        Ok(value as u64)
    }

    fn write(&mut self, offset: u64, _size: u8, value: u64) -> Result<()> {
        let v = value as u32;
        match offset {
            // DR: 送信データ → ホスト回収用出力へ。
            0x00 => self.tx_output.push(v as u8),
            // ECR: エラークリア。保持するエラー状態はないため受理のみ。
            0x04 => {}
            0x20 => self.ilpr = v & 0xff,
            0x24 => self.ibrd = v & 0xffff,
            0x28 => self.fbrd = v & 0x3f,
            0x2c => self.lcrh = v & 0xff,
            0x30 => self.cr = v & 0xff87,
            0x34 => self.ifls = v & 0x3f,
            0x38 => self.imsc = v & 0x7ff,
            // ICR: 本モデルの割り込みは組み合わせ論理であり、解除対象の
            // ラッチを持たない（ファイル冒頭の簡略化メモ参照）。
            0x44 => {}
            0x48 => self.dmacr = v & 0x7,
            _ => {
                return Err(GomaError::Unimplemented(
                    "PL011: 未実装レジスタ書き込み",
                ))
            }
        }
        Ok(())
    }

    fn tick(&mut self, _cycles: u64) {
        // PL011は仮想時間で変化する内部状態を持たない。
    }

    fn irq_pending(&self) -> bool {
        self.raw_interrupt_status() & self.imsc != 0
    }

    fn save_state(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for v in [
            self.ilpr, self.ibrd, self.fbrd, self.lcrh, self.cr, self.ifls, self.imsc, self.dmacr,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend(self.rx_queue.iter().copied());
        out
    }

    fn load_state(&mut self, data: &[u8]) -> Result<()> {
        if data.len() < 32 {
            return Err(GomaError::Fault("PL011スナップショットの長さ不足".to_string()));
        }
        let mut take = |i: usize| -> u32 {
            u32::from_le_bytes(data[i * 4..i * 4 + 4].try_into().unwrap())
        };
        self.ilpr = take(0);
        self.ibrd = take(1);
        self.fbrd = take(2);
        self.lcrh = take(3);
        self.cr = take(4);
        self.ifls = take(5);
        self.imsc = take(6);
        self.dmacr = take(7);
        self.rx_queue = data[32..].iter().copied().collect();
        Ok(())
    }
}

/// 仮想タイマの骨格。ゲストへ見える時間はすべて仮想時計由来であり、
/// ホストの実時計を漏らさない（設計書 §4.3）。
pub struct TimerDevice {
    now: u64,
    compare: u64,
}

impl TimerDevice {
    pub fn new() -> Self {
        TimerDevice {
            now: 0,
            compare: u64::MAX,
        }
    }

    pub fn set_compare(&mut self, value: u64) {
        self.compare = value;
    }
}

impl Default for TimerDevice {
    fn default() -> Self {
        Self::new()
    }
}

impl BusDevice for TimerDevice {
    fn read(&mut self, offset: u64, _size: u8) -> Result<u64> {
        match offset {
            0 => Ok(self.now),
            8 => Ok(self.compare),
            _ => Err(GomaError::Unimplemented("タイマ: 未実装レジスタ読み取り")),
        }
    }

    fn write(&mut self, offset: u64, _size: u8, value: u64) -> Result<()> {
        match offset {
            8 => {
                self.set_compare(value);
                Ok(())
            }
            _ => Err(GomaError::Unimplemented("タイマ: 未実装レジスタ書き込み")),
        }
    }

    fn tick(&mut self, cycles: u64) {
        self.now = self.now.saturating_add(cycles);
    }

    fn irq_pending(&self) -> bool {
        self.now >= self.compare
    }

    fn save_state(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16);
        out.extend_from_slice(&self.now.to_le_bytes());
        out.extend_from_slice(&self.compare.to_le_bytes());
        out
    }

    fn load_state(&mut self, data: &[u8]) -> Result<()> {
        if data.len() != 16 {
            return Err(GomaError::Fault("タイマスナップショットの長さ不一致".to_string()));
        }
        self.now = u64::from_le_bytes(data[0..8].try_into().unwrap());
        self.compare = u64::from_le_bytes(data[8..16].try_into().unwrap());
        Ok(())
    }
}
