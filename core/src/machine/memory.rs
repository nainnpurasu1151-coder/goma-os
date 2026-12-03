//! 物理RAM（設計書 §3.1）。
//!
//! マシン層が扱うのは常に物理アドレスである。仮想アドレス変換はコア層の責務であり、
//! ここに持ち込まない。

use crate::error::{GomaError, Result};

/// 連続した物理RAM区間。
pub struct Ram {
    base: u64,
    data: Vec<u8>,
}

impl Ram {
    pub fn new(base: u64, size: usize) -> Self {
        Ram {
            base,
            data: vec![0; size],
        }
    }

    pub fn base(&self) -> u64 {
        self.base
    }

    pub fn size(&self) -> usize {
        self.data.len()
    }

    fn offset(&self, addr: u64, size: u8) -> Result<usize> {
        let end = addr
            .checked_add(size as u64)
            .ok_or(GomaError::AddressOutOfRange { addr })?;
        if addr < self.base || end > self.base + self.data.len() as u64 {
            return Err(GomaError::AddressOutOfRange { addr });
        }
        Ok((addr - self.base) as usize)
    }

    /// リトルエンディアンで `size` バイト読む（size は 1/2/4/8）。
    pub fn read(&self, addr: u64, size: u8) -> Result<u64> {
        let off = self.offset(addr, size)?;
        let mut value: u64 = 0;
        for i in 0..size as usize {
            value |= (self.data[off + i] as u64) << (8 * i);
        }
        Ok(value)
    }

    /// リトルエンディアンで `size` バイト書く（size は 1/2/4/8）。
    pub fn write(&mut self, addr: u64, size: u8, value: u64) -> Result<()> {
        let off = self.offset(addr, size)?;
        for i in 0..size as usize {
            self.data[off + i] = (value >> (8 * i)) as u8;
        }
        Ok(())
    }

    /// バイト列を範囲へ書き込む（virtio の DMA 書き込み用）。
    pub fn write_bytes(&mut self, addr: u64, bytes: &[u8]) -> Result<()> {
        let off = self.offset(addr, 1)?;
        if off + bytes.len() > self.data.len() {
            return Err(GomaError::AddressOutOfRange { addr });
        }
        self.data[off..off + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    /// バイト列として範囲を読み出す（フレームバッファ転送などホスト境界用）。
    pub fn read_bytes(&self, addr: u64, buf: &mut [u8]) -> Result<()> {
        let off = self.offset(addr, 1)?;
        if off + buf.len() > self.data.len() {
            return Err(GomaError::AddressOutOfRange { addr });
        }
        buf.copy_from_slice(&self.data[off..off + buf.len()]);
        Ok(())
    }

    /// カーネルイメージ等の初期データを配置する（ブート用）。
    pub fn load_image(&mut self, addr: u64, bytes: &[u8]) -> Result<()> {
        let off = self.offset(addr, 1).map_err(|_| GomaError::AddressOutOfRange { addr })?;
        if off + bytes.len() > self.data.len() {
            return Err(GomaError::AddressOutOfRange { addr });
        }
        self.data[off..off + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    /// スナップショット用： 全内容の複製（設計書 §4.4）。
    pub fn save_contents(&self) -> Vec<u8> {
        self.data.clone()
    }

    /// スナップショット復元用： 全内容の差し替え。長さが違うものは受け付けない。
    pub fn restore_contents(&mut self, data: &[u8]) -> Result<()> {
        if data.len() != self.data.len() {
            return Err(GomaError::Fault(format!(
                "RAMスナップショットの長さ不一致: 期待 {}, 実際 {}",
                self.data.len(),
                data.len()
            )));
        }
        self.data.copy_from_slice(data);
        Ok(())
    }
}
