//! x86_64コア（第二コア、設計書 §5.3）の骨格。
//!
//! 役割： exe（本物のWindows起動）と Intel版macOSアプリの受け皿。
//! 完成形の対象： ロングモード、4レベルページング、APIC、ACPI/UEFIとの接続点。
//! 実装は後期フェーズ（P4）だが、**境界と要件は今ここで確定させる**。
//! 土台（マシン層・制御層）はこのコアが来る前提で設計されており、
//! 後から土台を掘り返す必要がないことが本設計の要点である。

use crate::error::{GomaError, Result};
use crate::machine::bus::AddressSpace;
use super::{CoreKind, CpuCore, SliceOutcome};

/// x86_64コアの公開状態（骨格）。
pub struct X86_64Core {
    /// 汎用レジスタ（rax, rcx, rdx, rbx, rsp, rbp, rsi, rdi, r8–r15）
    pub regs: [u64; 16],
    pub rip: u64,
    pub rflags: u64,
    irq_lines: u64,
}

impl X86_64Core {
    pub fn new() -> Self {
        X86_64Core {
            regs: [0; 16],
            rip: 0,
            rflags: 0x2, // 予約ビット1は常時1（x86仕様）
            irq_lines: 0,
        }
    }
}

impl Default for X86_64Core {
    fn default() -> Self {
        Self::new()
    }
}

impl CpuCore for X86_64Core {
    fn kind(&self) -> CoreKind {
        CoreKind::X86_64
    }

    fn reset(&mut self, entry: u64) -> Result<()> {
        // 完成形ではUEFIファームウェアからの起動を前提とする（設計書 §5.3）。
        self.rip = entry;
        Ok(())
    }

    fn run_slice(
        &mut self,
        _bus: &mut AddressSpace,
        _max_instructions: u64,
    ) -> Result<(SliceOutcome, u64)> {
        Err(GomaError::Unimplemented("x86_64コア: 命令実行系（フェーズP4）"))
    }

    fn set_irq(&mut self, line: u32, asserted: bool) {
        if line < 64 {
            if asserted {
                self.irq_lines |= 1u64 << line;
            } else {
                self.irq_lines &= !(1u64 << line);
            }
        }
    }

    fn dump_state(&self) -> String {
        format!(
            "x86_64 rip={:#x} rflags={:#x} regs={:?}\n",
            self.rip, self.rflags, self.regs
        )
    }

    fn save_state(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 * 8 + 8 * 3);
        for reg in self.regs {
            out.extend_from_slice(&reg.to_le_bytes());
        }
        out.extend_from_slice(&self.rip.to_le_bytes());
        out.extend_from_slice(&self.rflags.to_le_bytes());
        out.extend_from_slice(&self.irq_lines.to_le_bytes());
        out
    }

    fn load_state(&mut self, data: &[u8]) -> Result<()> {
        let expected = 16 * 8 + 8 * 3;
        if data.len() != expected {
            return Err(GomaError::Fault(format!(
                "x86_64状態スナップショットの長さ不一致: 期待 {expected}, 実際 {}",
                data.len()
            )));
        }
        let mut pos = 0;
        for reg in self.regs.iter_mut() {
            *reg = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
            pos += 8;
        }
        let take = |data: &[u8], pos: &mut usize| -> u64 {
            let v = u64::from_le_bytes(data[*pos..*pos + 8].try_into().unwrap());
            *pos += 8;
            v
        };
        self.rip = take(data, &mut pos);
        self.rflags = take(data, &mut pos);
        self.irq_lines = take(data, &mut pos);
        Ok(())
    }
}
