//! RISC-Vコア（参考コア、設計書 §5.4）。
//!
//! 役割は「設計の参考・開発用の最小例」に限定する。仕様が小さく公開されているため、
//! 共通インターフェース（§5.1）と制御層（§4）の設計検証に適している。
//! 製品ラインには載せない。RISC-Vのために土台の抽象を歪めてはならない。
//!
//! P1での実装範囲： RV64I基本整数命令セットのインタプリタ。
//! 特権モード・CSR・トラップ配送は実装しない。そちらに触れる命令は
//! 規律（§9）に従い `Unimplemented` として明示的に失敗させる。
//! ただし EBREAK は「参考コアの停止命令」として `Halted` を返すことを
//! 本ファイルで定義する（デバッガのブレークと同じ位置づけの、文書化された
//! 簡略化であり、黙った誤魔化しではない）。WFI は `WaitingForInterrupt` を返す。

use crate::error::{GomaError, Result};
use crate::machine::bus::AddressSpace;
use super::{CoreKind, CpuCore, SliceOutcome};

/// RV64最小構成の公開状態。
pub struct RiscVCore {
    /// 汎用レジスタ x0–x31（x0 は常に0として扱うのは実行系の責務）
    pub regs: [u64; 32],
    pub pc: u64,
    irq_lines: u64,
}

impl RiscVCore {
    pub fn new() -> Self {
        RiscVCore {
            regs: [0; 32],
            pc: 0,
            irq_lines: 0,
        }
    }
}

impl Default for RiscVCore {
    fn default() -> Self {
        Self::new()
    }
}

/// I形式即値（inst[31:20]）の符号拡張。
fn imm_i(inst: u32) -> i64 {
    ((inst as i32) >> 20) as i64
}

/// S形式即値の符号拡張。
fn imm_s(inst: u32) -> i64 {
    let hi = (inst >> 25) as i32;
    let lo = ((inst >> 7) & 0x1f) as i32;
    (((hi << 5) | lo) << 20 >> 20) as i64
}

/// B形式即値の符号拡張。
fn imm_b(inst: u32) -> i64 {
    let v = (((inst >> 31) & 0x1) << 12)
        | (((inst >> 7) & 0x1) << 11)
        | (((inst >> 25) & 0x3f) << 5)
        | (((inst >> 8) & 0xf) << 1);
    ((v as i32) << 19 >> 19) as i64
}

/// U形式即値（上位20ビット、下位は0）。
fn imm_u(inst: u32) -> i64 {
    (inst as i32 & !0xfff) as i64
}

/// J形式即値の符号拡張。
fn imm_j(inst: u32) -> i64 {
    let v = (((inst >> 31) & 0x1) << 20)
        | (((inst >> 12) & 0xff) << 12)
        | (((inst >> 20) & 0x1) << 11)
        | (((inst >> 21) & 0x3ff) << 1);
    ((v as i32) << 11 >> 11) as i64
}

impl RiscVCore {
    fn reg(&self, idx: u32) -> u64 {
        self.regs[idx as usize]
    }

    fn set_reg(&mut self, idx: u32, value: u64) {
        if idx != 0 {
            self.regs[idx as usize] = value;
        }
    }

    /// 1命令を実行する。戻り値はスライスを止める理由（継続なら None）。
    fn step(&mut self, bus: &mut AddressSpace) -> Result<Option<SliceOutcome>> {
        let pc = self.pc;
        if pc % 4 != 0 {
            return Err(GomaError::Fault(format!(
                "RISC-V: 命令フェッチ先が4バイト境界でない: {pc:#x}"
            )));
        }
        let inst = bus.read(pc, 4)? as u32;
        // 下位2ビットが 11 でなければ圧縮命令（RVC）。参考コアは未実装として失敗させる。
        if inst & 0x3 != 0x3 {
            return Err(GomaError::Unimplemented("RISC-V参考コア: 圧縮命令（RVC）"));
        }

        let opcode = inst & 0x7f;
        let rd = (inst >> 7) & 0x1f;
        let funct3 = (inst >> 12) & 0x7;
        let rs1 = (inst >> 15) & 0x1f;
        let rs2 = (inst >> 20) & 0x1f;
        let funct7 = (inst >> 25) & 0x7f;
        let mut next_pc = pc.wrapping_add(4);

        match opcode {
            // LUI
            0x37 => self.set_reg(rd, imm_u(inst) as u64),
            // AUIPC
            0x17 => self.set_reg(rd, pc.wrapping_add(imm_u(inst) as u64)),
            // JAL
            0x6f => {
                self.set_reg(rd, next_pc);
                next_pc = pc.wrapping_add(imm_j(inst) as u64);
            }
            // JALR
            0x67 => {
                if funct3 != 0 {
                    return Err(GomaError::Unimplemented("RISC-V参考コア: JALR funct3!=0"));
                }
                let target = self.reg(rs1).wrapping_add(imm_i(inst) as u64) & !1;
                self.set_reg(rd, next_pc);
                next_pc = target;
            }
            // 分岐
            0x63 => {
                let a = self.reg(rs1);
                let b = self.reg(rs2);
                let taken = match funct3 {
                    0 => a == b,                    // BEQ
                    1 => a != b,                    // BNE
                    4 => (a as i64) < (b as i64),   // BLT
                    5 => (a as i64) >= (b as i64),  // BGE
                    6 => a < b,                     // BLTU
                    7 => a >= b,                    // BGEU
                    _ => {
                        return Err(GomaError::Unimplemented(
                            "RISC-V参考コア: 未知の分岐funct3",
                        ))
                    }
                };
                if taken {
                    next_pc = pc.wrapping_add(imm_b(inst) as u64);
                }
            }
            // ロード
            0x03 => {
                let addr = self.reg(rs1).wrapping_add(imm_i(inst) as u64);
                let (size, extend): (u8, fn(u64, u8) -> u64) = match funct3 {
                    0 => (1, |v, _| ((v as u8) as i8) as i64 as u64), // LB
                    1 => (2, |v, _| ((v as u16) as i16) as i64 as u64), // LH
                    2 => (4, |v, _| ((v as u32) as i32) as i64 as u64), // LW
                    3 => (8, |v, _| v),                              // LD
                    4 => (1, |v, _| v),                              // LBU
                    5 => (2, |v, _| v),                              // LHU
                    6 => (4, |v, _| v),                              // LWU
                    _ => {
                        return Err(GomaError::Unimplemented(
                            "RISC-V参考コア: 未知のロードfunct3",
                        ))
                    }
                };
                let raw = bus.read(addr, size)?;
                self.set_reg(rd, extend(raw, size));
            }
            // ストア
            0x23 => {
                let addr = self.reg(rs1).wrapping_add(imm_s(inst) as u64);
                let size = match funct3 {
                    0 => 1, // SB
                    1 => 2, // SH
                    2 => 4, // SW
                    3 => 8, // SD
                    _ => {
                        return Err(GomaError::Unimplemented(
                            "RISC-V参考コア: 未知のストアfunct3",
                        ))
                    }
                };
                bus.write(addr, size, self.reg(rs2))?;
            }
            // OP-IMM
            0x13 => {
                let a = self.reg(rs1);
                let imm = imm_i(inst);
                let value = match funct3 {
                    0 => a.wrapping_add(imm as u64),                       // ADDI
                    1 => {
                        // SLLI: RV64では imm[11:6] が 0 のときだけ有効
                        if (inst >> 26) & 0x3f != 0 {
                            return Err(GomaError::Unimplemented(
                                "RISC-V参考コア: SLLIの予約エンコーディング",
                            ));
                        }
                        a << ((inst >> 20) & 0x3f)
                    }
                    2 => ((a as i64) < imm) as u64,                        // SLTI
                    3 => (a < (imm as u64)) as u64,                        // SLTIU
                    4 => a ^ (imm as u64),                                 // XORI
                    5 => match (inst >> 26) & 0x3f {
                        0x00 => a >> ((inst >> 20) & 0x3f),                // SRLI
                        0x10 => ((a as i64) >> ((inst >> 20) & 0x3f)) as u64, // SRAI
                        _ => {
                            return Err(GomaError::Unimplemented(
                                "RISC-V参考コア: SRLI/SRAIの予約エンコーディング",
                            ))
                        }
                    },
                    6 => a | (imm as u64),                                 // ORI
                    7 => a & (imm as u64),                                 // ANDI
                    _ => unreachable!(),
                };
                self.set_reg(rd, value);
            }
            // OP-IMM-32（RV64IのW系）
            0x1b => {
                let a = self.reg(rs1) as u32;
                let value: u32 = match funct3 {
                    0 => a.wrapping_add(imm_i(inst) as u32), // ADDIW
                    1 => {
                        if funct7 != 0 {
                            return Err(GomaError::Unimplemented(
                                "RISC-V参考コア: SLLIWの予約エンコーディング",
                            ));
                        }
                        a << ((inst >> 20) & 0x1f)
                    }
                    5 => match funct7 {
                        0x00 => a >> ((inst >> 20) & 0x1f),                 // SRLIW
                        0x20 => ((a as i32) >> ((inst >> 20) & 0x1f)) as u32, // SRAIW
                        _ => {
                            return Err(GomaError::Unimplemented(
                                "RISC-V参考コア: SRLIW/SRAIWの予約エンコーディング",
                            ))
                        }
                    },
                    _ => {
                        return Err(GomaError::Unimplemented(
                            "RISC-V参考コア: OP-IMM-32の未対応funct3",
                        ))
                    }
                };
                self.set_reg(rd, (value as i32) as i64 as u64);
            }
            // OP
            0x33 => {
                let a = self.reg(rs1);
                let b = self.reg(rs2);
                let value = match (funct7, funct3) {
                    (0x00, 0) => a.wrapping_add(b),                  // ADD
                    (0x20, 0) => a.wrapping_sub(b),                  // SUB
                    (0x00, 1) => a << (b & 0x3f),                    // SLL
                    (0x00, 2) => ((a as i64) < (b as i64)) as u64,   // SLT
                    (0x00, 3) => (a < b) as u64,                     // SLTU
                    (0x00, 4) => a ^ b,                              // XOR
                    (0x00, 5) => a >> (b & 0x3f),                    // SRL
                    (0x20, 5) => ((a as i64) >> (b & 0x3f)) as u64,  // SRA
                    (0x00, 6) => a | b,                              // OR
                    (0x00, 7) => a & b,                              // AND
                    (0x01, _) => {
                        return Err(GomaError::Unimplemented("RISC-V参考コア: M拡張（乗除算）"))
                    }
                    _ => {
                        return Err(GomaError::Unimplemented(
                            "RISC-V参考コア: OPの未対応エンコーディング",
                        ))
                    }
                };
                self.set_reg(rd, value);
            }
            // OP-32（RV64IのW系）
            0x3b => {
                let a = self.reg(rs1) as u32;
                let b = self.reg(rs2) as u32;
                let value: u32 = match (funct7, funct3) {
                    (0x00, 0) => a.wrapping_add(b),                    // ADDW
                    (0x20, 0) => a.wrapping_sub(b),                    // SUBW
                    (0x00, 1) => a << (b & 0x1f),                      // SLLW
                    (0x00, 5) => a >> (b & 0x1f),                      // SRLW
                    (0x20, 5) => ((a as i32) >> (b & 0x1f)) as u32,    // SRAW
                    (0x01, _) => {
                        return Err(GomaError::Unimplemented("RISC-V参考コア: M拡張（乗除算W系）"))
                    }
                    _ => {
                        return Err(GomaError::Unimplemented(
                            "RISC-V参考コア: OP-32の未対応エンコーディング",
                        ))
                    }
                };
                self.set_reg(rd, (value as i32) as i64 as u64);
            }
            // FENCE: 単一コア逐次実行では意味論上 no-op で正しい（文書化された扱い）。
            0x0f => {
                if funct3 > 1 {
                    return Err(GomaError::Unimplemented("RISC-V参考コア: FENCEの未対応funct3"));
                }
            }
            // SYSTEM
            0x73 => match inst {
                // EBREAK: 参考コアの停止命令として定義（本ファイル冒頭の注記参照）。
                0x0010_0073 => return Ok(Some(SliceOutcome::Halted)),
                // WFI: 割り込み待ち。
                0x1050_0073 => return Ok(Some(SliceOutcome::WaitingForInterrupt)),
                // ECALL: 特権・トラップ機構が無いため未実装として失敗させる。
                0x0000_0073 => {
                    return Err(GomaError::Unimplemented(
                        "RISC-V参考コア: ECALL（特権・トラップ機構）",
                    ))
                }
                _ => {
                    return Err(GomaError::Unimplemented(
                        "RISC-V参考コア: CSR命令・その他のSYSTEM命令",
                    ))
                }
            },
            _ => {
                return Err(GomaError::Fault(format!(
                    "RISC-V: 不正な命令コード {inst:#010x}（pc={pc:#x}）"
                )))
            }
        }

        self.pc = next_pc;
        self.regs[0] = 0;
        Ok(None)
    }
}

impl CpuCore for RiscVCore {
    fn as_any(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn kind(&self) -> CoreKind {
        CoreKind::RiscV64
    }

    fn reset(&mut self, entry: u64) -> Result<()> {
        self.regs = [0; 32];
        self.pc = entry;
        self.irq_lines = 0;
        Ok(())
    }

    fn run_slice(
        &mut self,
        bus: &mut AddressSpace,
        max_instructions: u64,
    ) -> Result<(SliceOutcome, u64)> {
        let mut executed: u64 = 0;
        while executed < max_instructions {
            match self.step(bus)? {
                Some(outcome) => {
                    executed += 1;
                    self.regs[0] = 0;
                    return Ok((outcome, executed));
                }
                None => executed += 1,
            }
        }
        Ok((SliceOutcome::SliceExhausted, executed))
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
        let mut out = format!("RISC-V pc={:#x}\n", self.pc);
        for (i, reg) in self.regs.iter().enumerate() {
            out.push_str(&format!("x{i:<2} = {reg:#018x}\n"));
        }
        out
    }

    fn save_state(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(32 * 8 + 8 * 2);
        for reg in self.regs {
            out.extend_from_slice(&reg.to_le_bytes());
        }
        out.extend_from_slice(&self.pc.to_le_bytes());
        out.extend_from_slice(&self.irq_lines.to_le_bytes());
        out
    }

    fn load_state(&mut self, data: &[u8]) -> Result<()> {
        let expected = 32 * 8 + 8 * 2;
        if data.len() != expected {
            return Err(GomaError::Fault(format!(
                "RISC-V状態スナップショットの長さ不一致: 期待 {expected}, 実際 {}",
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
        self.pc = take(data, &mut pos);
        self.irq_lines = take(data, &mut pos);
        Ok(())
    }
}
