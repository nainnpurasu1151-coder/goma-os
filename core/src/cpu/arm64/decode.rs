//! AArch64のデコードと整数系の実行。
//!
//! デコードは命令ワードだけの純関数（`decode`）であり、結果はワードをキーに
//! キャッシュする。フェッチのたびにワード自体は読み直すため、自己書き換えや
//! 代替命令パッチ（カーネルの alternatives）でもキャッシュが腐らない（§8段階1）。
//!
//! 未実装の命令空間（SVE等、IDで不在と報告したもの）は `Unimplemented` で
//! エンジンを止める。実装済み空間内の予約フィールド値は、仕様通り
//! 「未定義命令」例外（EC=0x00）としてゲストへ届ける。

use crate::error::{GomaError, Result};
use crate::machine::bus::AddressSpace;
use super::mmu::MemErr;
use super::{Arm64Core, ExKind, StepResult};

pub fn sign_extend(v: u64, bits: u32) -> i64 {
    let shift = 64 - bits;
    ((v << shift) as i64) >> shift
}

fn ror64(v: u64, n: u32) -> u64 {
    if n == 0 {
        v
    } else {
        v.rotate_right(n)
    }
}

fn shift_value(v: u64, shift_type: u32, amount: u32, is32: bool) -> u64 {
    if is32 {
        let v = v as u32;
        let r = match shift_type {
            0 => v << (amount & 31),
            1 => v >> (amount & 31),
            2 => ((v as i32) >> (amount & 31)) as u32,
            _ => v.rotate_right(amount & 31),
        };
        r as u64
    } else {
        match shift_type {
            0 => v << (amount & 63),
            1 => v >> (amount & 63),
            2 => ((v as i64) >> (amount & 63)) as u64,
            _ => v.rotate_right(amount & 63),
        }
    }
}

/// 論理即値のビットマスク復号（ARM ARM の DecodeBitMasks）。
pub fn decode_bitmask(n: bool, immr: u32, imms: u32, is32: bool) -> Option<u64> {
    let combined: u32 = ((n as u32) << 6) | (!imms & 0x3F);
    // len = HighestSetBit(N:~imms)（最上位の1のインデックス）。esize = 2^len。
    let len = 31 - combined.leading_zeros() as i32;
    if len < 1 {
        return None;
    }
    let esize = 1u32 << len;
    if is32 && esize > 32 {
        return None;
    }
    let levels = esize - 1;
    if imms & levels == levels {
        return None; // 予約パターン
    }
    let s = imms & levels;
    let r = immr & levels;
    // 要素内での回転（esize ビット幅の中で ROR する。64bit全体で回すと化ける）
    let ones = (1u64 << (s + 1)) - 1;
    let esize_mask = if esize >= 64 { u64::MAX } else { (1u64 << esize) - 1 };
    let elem = if r == 0 {
        ones
    } else {
        ((ones >> r) | (ones << (esize - r))) & esize_mask
    };
    let mut out = 0u64;
    let mut pos = 0;
    while pos < 64 {
        out |= elem << pos;
        pos += esize;
    }
    if is32 {
        out &= 0xFFFF_FFFF;
    }
    Some(out)
}

fn extend_value(v: u64, option: u32, amount: u32) -> u64 {
    let ext = match option {
        0b000 => v & 0xFF,
        0b001 => v & 0xFFFF,
        0b010 => v & 0xFFFF_FFFF,
        0b011 => v,
        0b100 => sign_extend(v & 0xFF, 8) as u64,
        0b101 => sign_extend(v & 0xFFFF, 16) as u64,
        0b110 => sign_extend(v & 0xFFFF_FFFF, 32) as u64,
        _ => sign_extend(v, 64) as u64,
    };
    ext << amount
}

/// デコード結果。フィールドは抽出済みで、実行時にワードへ戻る必要はない。
#[derive(Debug, Clone, Copy)]
pub enum Decoded {
    Adr { adrp: bool, imm: i64, rd: u32 },
    AddSubImm { sub: bool, setflags: bool, is32: bool, sh: bool, imm12: u64, rn: u32, rd: u32 },
    LogicalImm { opc: u32, is32: bool, n: bool, immr: u32, imms: u32, rn: u32, rd: u32 },
    MoveWide { opc: u32, is32: bool, hw: u32, imm16: u64, rd: u32 },
    Bitfield { opc: u32, is32: bool, immr: u32, imms: u32, rn: u32, rd: u32 },
    Extract { is32: bool, rm: u32, imm6: u32, rn: u32, rd: u32 },
    AddSubShifted { sub: bool, setflags: bool, is32: bool, shift: u32, imm6: u32, rm: u32, rn: u32, rd: u32 },
    AddSubExtended { sub: bool, setflags: bool, is32: bool, option: u32, imm3: u32, rm: u32, rn: u32, rd: u32 },
    LogicalShifted { opc: u32, invert: bool, is32: bool, shift: u32, imm6: u32, rm: u32, rn: u32, rd: u32 },
    Adc { sub: bool, setflags: bool, is32: bool, rm: u32, rn: u32, rd: u32 },
    CondSel { op: bool, op2: u32, is32: bool, rm: u32, cond: u32, rn: u32, rd: u32 },
    CondCmp { sub: bool, imm_form: bool, is32: bool, rm: u32, imm5: u64, cond: u32, rn: u32, nzcv: u32 },
    DataProc1 { opcode: u32, is32: bool, rn: u32, rd: u32 },
    DataProc2 { opcode: u32, is32: bool, rm: u32, rn: u32, rd: u32 },
    Crc { is32c: bool, sz: u32, rm: u32, rn: u32, rd: u32 },
    DataProc3 { op31: u32, o0: bool, is32: bool, rm: u32, ra: u32, rn: u32, rd: u32 },
    BranchImm { link: bool, offset: i64 },
    BranchCond { cond: u32, offset: i64 },
    CompareBranch { is32: bool, nz: bool, rt: u32, offset: i64 },
    TestBranch { nz: bool, bit: u32, rt: u32, offset: i64 },
    BranchReg { opc: u32, rn: u32 },
    ExcGen { kind: u32, imm16: u32 },
    System { word: u32 },
    Hint { num: u32 },
    LdStImmUns { size: u32, opc: u32, simd: bool, imm12: u64, rn: u32, rt: u32 },
    LdStUnscaled { size: u32, opc: u32, simd: bool, mode: u32, imm9: i64, rn: u32, rt: u32 },
    LdStRegOff { size: u32, opc: u32, simd: bool, rm: u32, option: u32, s: bool, rn: u32, rt: u32 },
    LdStLiteral { opc: u32, simd: bool, offset: i64, rt: u32 },
    LdStPair { opc: u32, simd: bool, mode: u32, load: bool, imm7: i64, rt2: u32, rn: u32, rt: u32 },
    Exclusive { size: u32, load: bool, pair: bool, rs: u32, acquire_release: bool, rn: u32, rt: u32, rt2: u32 },
    LoadAcquire { size: u32, load: bool, rn: u32, rt: u32 },
    Cas { size: u32, rs: u32, rn: u32, rt: u32 },
    /// SIMD構造化ロード/ストア（LD1/ST1/LD2…/LD1R 系、ARM ARM の
    /// "Advanced SIMD load/store structures" 全クラス）。
    /// - `single`: 単一構造クラス（要素単位の挿入・複製）。偽は複数構造クラス。
    /// - `replicate`: LDnR（単一構造クラスの複製形。ストアは存在しない）。
    /// - `interleave`: 複数構造クラスのデインターリーブ段数（1/2/3/4）。
    ///   単一構造では nreg と同じ値が入る（意味論上は常に全段インターリーブ）。
    /// - `esize`: 要素サイズ（バイト）。`index`: 単一構造の要素番号。
    /// - `post`: 0 = ポストインデックスなし、1 = 即値（転送バイト数）、2 = レジスタ。
    LdStStructure {
        load: bool,
        single: bool,
        replicate: bool,
        nreg: u32,
        interleave: u32,
        esize: u32,
        index: u32,
        q: bool,
        post: u32,
        rm: u32,
        rn: u32,
        rt: u32,
    },
    FpSimd { word: u32 },
    Undefined { word: u32 },
}

pub fn decode(w: u32) -> Result<Decoded> {
    let unimpl = |what: &'static str| Err(GomaError::Unimplemented(what));
    // ---- 例外生成 ----
    match w & 0xFF00_001F {
        0xD400_0001 => return Ok(Decoded::ExcGen { kind: 0, imm16: (w >> 5) & 0xFFFF }),
        0xD400_0002 => return Ok(Decoded::ExcGen { kind: 1, imm16: (w >> 5) & 0xFFFF }),
        0xD400_0003 => return Ok(Decoded::ExcGen { kind: 2, imm16: (w >> 5) & 0xFFFF }),
        _ => {}
    }
    if w & 0xFFE0_001F == 0xD420_0000 {
        return Ok(Decoded::ExcGen { kind: 3, imm16: (w >> 5) & 0xFFFF });
    }
    if w & 0xFFE0_001F == 0xD440_0000 {
        return Ok(Decoded::ExcGen { kind: 4, imm16: (w >> 5) & 0xFFFF });
    }
    // ---- システム（0xD5..） ----
    if (w >> 24) == 0xD5 {
        // ヒント空間： bits[31:12] = 0xD5032、番号は bits[11:5]
        if (w & 0xFFFF_F000) == 0xD503_2000 {
            return Ok(Decoded::Hint { num: (w >> 5) & 0x7F });
        }
        return Ok(Decoded::System { word: w });
    }
    // ---- 分岐レジスタ / ERET ----
    if (w >> 24) == 0xD6 {
        if w == 0xD69F_03E0 || w == 0xD6BF_03E0 {
            return Ok(Decoded::System { word: w }); // ERET / DRPS は system 側で処理
        }
        match w & 0xFFFF_FC1F {
            0xD61F_0000 => return Ok(Decoded::BranchReg { opc: 0, rn: (w >> 5) & 0x1F }),
            0xD63F_0000 => return Ok(Decoded::BranchReg { opc: 1, rn: (w >> 5) & 0x1F }),
            0xD65F_0000 => return Ok(Decoded::BranchReg { opc: 2, rn: (w >> 5) & 0x1F }),
            _ => return Ok(Decoded::Undefined { word: w }),
        }
    }
    // ---- ADR/ADRP ----
    if w & 0x1F00_0000 == 0x1000_0000 {
        let adrp = w >> 31 != 0;
        let immlo = ((w >> 29) & 0x3) as i64;
        let immhi = ((w >> 5) & 0x7FFFF) as i64;
        let imm = sign_extend(((immhi << 2) | immlo) as u64, 21);
        return Ok(Decoded::Adr { adrp, imm, rd: w & 0x1F });
    }
    // ---- DP immediate ----
    if matches!(
        w & 0xFF80_0000,
        0x1100_0000 | 0x3100_0000 | 0x5100_0000 | 0x7100_0000 | 0x9100_0000 | 0xB100_0000
            | 0xD100_0000 | 0xF100_0000
    ) {
        let is32 = w >> 31 == 0;
        let op = (w >> 30) & 1 != 0;
        let s = (w >> 29) & 1 != 0;
        return Ok(Decoded::AddSubImm {
            sub: op,
            setflags: s,
            is32,
            sh: (w >> 22) & 1 != 0,
            imm12: ((w >> 10) & 0xFFF) as u64,
            rn: (w >> 5) & 0x1F,
            rd: w & 0x1F,
        });
    }
    match w & 0xFF80_0000 {
        0x1200_0000 | 0x3200_0000 | 0x5200_0000 | 0x7200_0000 | 0x9200_0000 | 0xB200_0000
        | 0xD200_0000 | 0xF200_0000 => {
            return Ok(Decoded::LogicalImm {
                opc: (w >> 29) & 0x3,
                is32: w >> 31 == 0,
                n: (w >> 22) & 1 != 0,
                immr: (w >> 16) & 0x3F,
                imms: (w >> 10) & 0x3F,
                rn: (w >> 5) & 0x1F,
                rd: w & 0x1F,
            });
        }
        0x1280_0000 | 0x3280_0000 | 0x5280_0000 | 0x7280_0000 | 0x9280_0000 | 0xB280_0000
        | 0xD280_0000 | 0xF280_0000 => {
            return Ok(Decoded::MoveWide {
                opc: (w >> 29) & 0x3,
                is32: w >> 31 == 0,
                hw: (w >> 21) & 0x3,
                imm16: ((w >> 5) & 0xFFFF) as u64,
                rd: w & 0x1F,
            });
        }
        0x1300_0000 | 0x3300_0000 | 0x5300_0000 | 0x7300_0000 | 0x9300_0000 | 0xB300_0000
        | 0xD300_0000 | 0xF300_0000 => {
            let is32 = w >> 31 == 0;
            let n = (w >> 22) & 1 != 0;
            if n == is32 {
                return Ok(Decoded::Undefined { word: w });
            }
            return Ok(Decoded::Bitfield {
                opc: (w >> 29) & 0x3,
                is32,
                immr: (w >> 16) & 0x3F,
                imms: (w >> 10) & 0x3F,
                rn: (w >> 5) & 0x1F,
                rd: w & 0x1F,
            });
        }
        0x1380_0000 | 0x9380_0000 => {
            return Ok(Decoded::Extract {
                is32: w >> 31 == 0,
                rm: (w >> 16) & 0x1F,
                imm6: (w >> 10) & 0x3F,
                rn: (w >> 5) & 0x1F,
                rd: w & 0x1F,
            });
        }
        _ => {}
    }
    // ---- 分岐 immediate ----
    if w & 0x7C00_0000 == 0x1400_0000 {
        return Ok(Decoded::BranchImm {
            link: w >> 31 != 0,
            offset: sign_extend((w & 0x3FF_FFFF) as u64, 26) << 2,
        });
    }
    if w & 0xFF00_0010 == 0x5400_0000 {
        return Ok(Decoded::BranchCond {
            cond: w & 0xF,
            offset: sign_extend(((w >> 5) & 0x7FFFF) as u64, 19) << 2,
        });
    }
    if w & 0x7E00_0000 == 0x3400_0000 {
        return Ok(Decoded::CompareBranch {
            is32: w >> 31 == 0,
            nz: (w >> 24) & 1 != 0,
            rt: w & 0x1F,
            offset: sign_extend(((w >> 5) & 0x7FFFF) as u64, 19) << 2,
        });
    }
    if w & 0x7E00_0000 == 0x3600_0000 {
        let bit = (((w >> 31) & 1) << 5) | ((w >> 19) & 0x1F);
        return Ok(Decoded::TestBranch {
            nz: (w >> 24) & 1 != 0,
            bit,
            rt: w & 0x1F,
            offset: sign_extend(((w >> 5) & 0x3FFF) as u64, 14) << 2,
        });
    }
    // ---- ロード/ストア ----
    let simd = (w >> 26) & 1 != 0;
    // リテラル
    if (w >> 24) & 0x3B == 0x18 {
        return Ok(Decoded::LdStLiteral {
            opc: (w >> 30) & 0x3,
            simd,
            offset: sign_extend(((w >> 5) & 0x7FFFF) as u64, 19) << 2,
            rt: w & 0x1F,
        });
    }
    // ペア
    if (w >> 24) & 0x3A == 0x28 {
        let mode = (w >> 23) & 0x3;
        let opc = (w >> 30) & 0x3;
        let imm7 = sign_extend(((w >> 15) & 0x7F) as u64, 7);
        return Ok(Decoded::LdStPair {
            opc,
            simd,
            mode,
            load: (w >> 22) & 1 != 0,
            imm7,
            rt2: (w >> 10) & 0x1F,
            rn: (w >> 5) & 0x1F,
            rt: w & 0x1F,
        });
    }
    // 排他 / アクワイア・リリース / CAS
    if (w >> 24) & 0x3F == 0x08 {
        let size = (w >> 30) & 0x3;
        let rn = (w >> 5) & 0x1F;
        let rt = w & 0x1F;
        if (w >> 23) & 1 != 0 {
            if (w >> 10) & 0x1F == 0x1F {
                return Ok(Decoded::LoadAcquire {
                    size,
                    load: (w >> 22) & 1 != 0,
                    rn,
                    rt,
                });
            }
            if (w >> 21) & 1 != 0 {
                return unimpl("ARM64: CASP（ペア比較交換）");
            }
            if (w >> 10) & 0x1F == 0 {
                return Ok(Decoded::Cas {
                    size,
                    rs: (w >> 16) & 0x1F,
                    rn,
                    rt,
                });
            }
            return Ok(Decoded::Undefined { word: w });
        }
        return Ok(Decoded::Exclusive {
            size,
            load: (w >> 22) & 1 != 0,
            pair: (w >> 21) & 1 != 0,
            rs: (w >> 16) & 0x1F,
            acquire_release: (w >> 15) & 1 != 0,
            rn,
            rt,
            rt2: (w >> 10) & 0x1F,
        });
    }
    // 符号なし即値オフセット
    if (w >> 24) & 0x3B == 0x39 {
        return Ok(Decoded::LdStImmUns {
            size: (w >> 30) & 0x3,
            opc: (w >> 22) & 0x3,
            simd,
            imm12: ((w >> 10) & 0xFFF) as u64,
            rn: (w >> 5) & 0x1F,
            rt: w & 0x1F,
        });
    }
    // レジスタオフセット
    if (w >> 24) & 0x3B == 0x38 && (w >> 21) & 1 != 0 {
        return Ok(Decoded::LdStRegOff {
            size: (w >> 30) & 0x3,
            opc: (w >> 22) & 0x3,
            simd,
            rm: (w >> 16) & 0x1F,
            option: (w >> 13) & 0x7,
            s: (w >> 12) & 1 != 0,
            rn: (w >> 5) & 0x1F,
            rt: w & 0x1F,
        });
    }
    // 非スケール / 前・後インデックス / 非特権（mode=0b10 は LDTR/STTR）
    if (w >> 24) & 0x3B == 0x38 {
        let mode = (w >> 10) & 0x3;
        return Ok(Decoded::LdStUnscaled {
            size: (w >> 30) & 0x3,
            opc: (w >> 22) & 0x3,
            simd,
            mode,
            imm9: sign_extend(((w >> 12) & 0x1FF) as u64, 9),
            rn: (w >> 5) & 0x1F,
            rt: w & 0x1F,
        });
    }
    // ---- DP register ----
    let is32 = w >> 31 == 0;
    // ADC/SBC
    if let 0x1A00_0000 | 0x3A00_0000 | 0x5A00_0000 | 0x7A00_0000 | 0x9A00_0000 | 0xBA00_0000
    | 0xDA00_0000 | 0xFA00_0000 = w & 0xFFE0_0000 {
        return Ok(Decoded::Adc {
            sub: (w >> 30) & 1 != 0,
            setflags: (w >> 29) & 1 != 0,
            is32,
            rm: (w >> 16) & 0x1F,
            rn: (w >> 5) & 0x1F,
            rd: w & 0x1F,
        });
    }
    // CCMP/CCMN（クラスビット[28:21]=0b11010010、keystone実測で確認）
    if w & 0x1FE0_0000 == 0x1A40_0000 {
        let imm_form = (w >> 11) & 1 != 0;
        return Ok(Decoded::CondCmp {
            sub: (w >> 30) & 1 != 0,
            imm_form,
            is32,
            rm: (w >> 16) & 0x1F,
            imm5: ((w >> 16) & 0x1F) as u64,
            cond: (w >> 12) & 0xF,
            rn: (w >> 5) & 0x1F,
            nzcv: w & 0xF,
        });
    }
    // 条件選択
    if w & 0xFFE0_0800 == 0x1A80_0000 || w & 0xFFE0_0800 == 0x9A80_0000 {
        return Ok(Decoded::CondSel {
            op: (w >> 30) & 1 != 0,
            op2: (w >> 10) & 0x3,
            is32,
            rm: (w >> 16) & 0x1F,
            cond: (w >> 12) & 0xF,
            rn: (w >> 5) & 0x1F,
            rd: w & 0x1F,
        });
    }
    if w & 0xFFE0_0800 == 0x5A80_0000 || w & 0xFFE0_0800 == 0xDA80_0000 {
        return Ok(Decoded::CondSel {
            op: true,
            op2: (w >> 10) & 0x3,
            is32,
            rm: (w >> 16) & 0x1F,
            cond: (w >> 12) & 0xF,
            rn: (w >> 5) & 0x1F,
            rd: w & 0x1F,
        });
    }
    // DP 1-source
    if w & 0xFFE0_0000 == 0x5AC0_0000 || w & 0xFFE0_0000 == 0xDAC0_0000 {
        if (w >> 16) & 0x1F != 0 {
            return Ok(Decoded::Undefined { word: w });
        }
        return Ok(Decoded::DataProc1 {
            opcode: (w >> 10) & 0x3F,
            is32,
            rn: (w >> 5) & 0x1F,
            rd: w & 0x1F,
        });
    }
    // CRC32（DP2ソース空間内。opcode2 bits[15:13]=0b010 が識別子で、
    // bit12=C選択、bits[11:10]=sz。bits[20:16] は Rm であって識別子ではない
    // — LSLV 等（opcode2=0b001xxx）と混同しないこと）
    if (w & 0xFFE0_0000 == 0x1AC0_0000 || w & 0xFFE0_0000 == 0x9AC0_0000)
        && (w >> 13) & 0x7 == 0b010
    {
        return Ok(Decoded::Crc {
            is32c: (w >> 12) & 1 != 0,
            sz: (w >> 10) & 0x3,
            rm: (w >> 16) & 0x1F,
            rn: (w >> 5) & 0x1F,
            rd: w & 0x1F,
        });
    }
    // DP 2-source（bits[20:16] は Rm で正当。0固定なのは DP 1-source 側）
    if w & 0xFFE0_0000 == 0x1AC0_0000 || w & 0xFFE0_0000 == 0x9AC0_0000 {
        return Ok(Decoded::DataProc2 {
            opcode: (w >> 10) & 0x3F,
            is32,
            rm: (w >> 16) & 0x1F,
            rn: (w >> 5) & 0x1F,
            rd: w & 0x1F,
        });
    }
    // DP 3-source
    if (w >> 24) == 0x1B || (w >> 24) == 0x9B {
        return Ok(Decoded::DataProc3 {
            op31: (w >> 21) & 0x7,
            o0: (w >> 15) & 1 != 0,
            is32,
            rm: (w >> 16) & 0x1F,
            ra: (w >> 10) & 0x1F,
            rn: (w >> 5) & 0x1F,
            rd: w & 0x1F,
        });
    }
    // 加減算（シフト付きレジスタ）
    if matches!(w & 0xFF20_0000, 0x0B00_0000 | 0x2B00_0000 | 0x4B00_0000 | 0x6B00_0000 | 0x8B00_0000 | 0xAB00_0000 | 0xCB00_0000 | 0xEB00_0000) {
        let shift = (w >> 22) & 0x3;
        let imm6 = (w >> 10) & 0x3F;
        if shift == 0b11 || (is32 && imm6 >= 32) {
            return Ok(Decoded::Undefined { word: w });
        }
        return Ok(Decoded::AddSubShifted {
            sub: (w >> 30) & 1 != 0,
            setflags: (w >> 29) & 1 != 0,
            is32,
            shift,
            imm6,
            rm: (w >> 16) & 0x1F,
            rn: (w >> 5) & 0x1F,
            rd: w & 0x1F,
        });
    }
    // 加減算（拡張レジスタ）
    if matches!(w & 0xFF20_0000, 0x0B20_0000 | 0x2B20_0000 | 0x4B20_0000 | 0x6B20_0000 | 0x8B20_0000 | 0xAB20_0000 | 0xCB20_0000 | 0xEB20_0000) {
        return Ok(Decoded::AddSubExtended {
            sub: (w >> 30) & 1 != 0,
            setflags: (w >> 29) & 1 != 0,
            is32,
            option: (w >> 13) & 0x7,
            imm3: (w >> 10) & 0x7,
            rm: (w >> 16) & 0x1F,
            rn: (w >> 5) & 0x1F,
            rd: w & 0x1F,
        });
    }
    // 論理（シフト付きレジスタ）
    if matches!(w & 0xFF20_0000, 0x0A00_0000 | 0x2A00_0000 | 0x4A00_0000 | 0x6A00_0000 | 0x8A00_0000 | 0xAA00_0000 | 0xCA00_0000 | 0xEA00_0000 | 0x0A20_0000 | 0x2A20_0000 | 0x4A20_0000 | 0x6A20_0000 | 0x8A20_0000 | 0xAA20_0000 | 0xCA20_0000 | 0xEA20_0000) {
        return Ok(Decoded::LogicalShifted {
            opc: (w >> 29) & 0x3,
            invert: (w >> 21) & 1 != 0,
            is32,
            shift: (w >> 22) & 0x3,
            imm6: (w >> 10) & 0x3F,
            rm: (w >> 16) & 0x1F,
            rn: (w >> 5) & 0x1F,
            rd: w & 0x1F,
        });
    }
    // ---- FP/SIMD ----
    let top = w >> 24;
    if matches!(
        top,
        0x0E | 0x0F | 0x1E | 0x1F | 0x2E | 0x2F | 0x4E | 0x4F | 0x5E | 0x5F | 0x6E | 0x6F | 0x7E
            | 0x7F | 0x9E
    ) {
        return Ok(Decoded::FpSimd { word: w });
    }
    // SIMD構造化ロード/ストア（LD1/ST1等）
    if top & 0xBF == 0x0C || top & 0xBF == 0x0D {
        return decode_structure(w);
    }
    unimpl("ARM64: 未デコードの命令空間")
}

/// SIMD構造化ロード/ストアのデコード（ARM ARM "Advanced SIMD load/store
/// structures"）。ビット配置は keystone の実エンコーディングで全数を
/// 照合済み（2026-12-03、P3）。規則の要約：
///
/// - 共通： Q=bit30、L=bit22（1=ロード）、Rn=bits[9:5]、Rt=bits[4:0]。
///   ポストインデックスは bit23=1 のときで、Rm=bits[20:16] が 11111 なら
///   即値形（加算量は転送バイト数そのもの）、それ以外はレジスタ形。
/// - 複数構造クラス（bit24=0、bit21=0 でなければならない）：
///   opcode=bits[15:12] が (レジスタ数, インターリーブ段数) を決める。
///   size=bits[11:10] が要素サイズ（B/H/S/D）。D 要素で Q=0 が許されるのは
///   1レジスタ形（.1d）のみで、それ以外は未定義。
/// - 単一構造クラス（bit24=1）： レジスタ数は R=bit21 と opcode bit13 の組
///   （nreg = 1 + 2*bit13 + R）。opcode bits[15:14] が 11 なら複製形（LDnR、
///   要素サイズは size そのまま、ストアは存在せず未定義）。
///   それ以外は要素サイズと要素番号が (opcode[15:14], size, Q, opcode bit12)
///   に散らばって符号化される：
///     B(00): index = Q:opc0:size（8本まで Q が最上位ビット）
///     H(01): index = Q:opc0:size<1>、size<0>=1 は未定義
///     S(10,size!=01): index = Q:opc0、size<0>=1 は未定義
///     D(10,size==01): index = Q、opc0=1 は未定義
fn decode_structure(w: u32) -> Result<Decoded> {
    let q = (w >> 30) & 1 != 0;
    let load = (w >> 22) & 1 != 0;
    let rn = (w >> 5) & 0x1F;
    let rt = w & 0x1F;
    let rm = (w >> 16) & 0x1F;
    let post = if (w >> 23) & 1 == 0 {
        0
    } else if rm == 31 {
        1
    } else {
        2
    };
    let size = (w >> 10) & 0x3;
    let opcode = (w >> 12) & 0xF;
    let single = (w >> 24) & 1 != 0;

    if !single {
        if (w >> 21) & 1 != 0 {
            return Ok(Decoded::Undefined { word: w });
        }
        let (nreg, interleave) = match opcode {
            0b0000 => (4, 4),
            0b0010 => (4, 1),
            0b0100 => (3, 3),
            0b0110 => (3, 1),
            0b0111 => (1, 1),
            0b1000 => (2, 2),
            0b1010 => (2, 1),
            _ => return Ok(Decoded::Undefined { word: w }),
        };
        if size == 3 && !q && nreg != 1 {
            return Ok(Decoded::Undefined { word: w });
        }
        return Ok(Decoded::LdStStructure {
            load,
            single: false,
            replicate: false,
            nreg,
            interleave,
            esize: 1 << size,
            index: 0,
            q,
            post,
            rm,
            rn,
            rt,
        });
    }

    // 単一構造クラス
    let r_bit = (w >> 21) & 1 != 0;
    let nreg = 1 + (if (opcode >> 1) & 1 != 0 { 2 } else { 0 }) + (r_bit as u32);
    if (opcode >> 2) & 0x3 == 0b11 {
        // 複製形（LDnR）。ストア形は存在しない。
        if !load {
            return Ok(Decoded::Undefined { word: w });
        }
        return Ok(Decoded::LdStStructure {
            load,
            single: true,
            replicate: true,
            nreg,
            interleave: nreg,
            esize: 1 << size,
            index: 0,
            q,
            post,
            rm,
            rn,
            rt,
        });
    }
    let op0 = opcode & 1;
    let (esize, index) = match (opcode >> 2) & 0x3 {
        0b00 => (1, ((q as u32) << 3) | (op0 << 2) | size),
        0b01 => {
            if size & 1 != 0 {
                return Ok(Decoded::Undefined { word: w });
            }
            (2, ((q as u32) << 2) | (op0 << 1) | (size >> 1))
        }
        _ => {
            if size == 1 {
                if op0 != 0 {
                    return Ok(Decoded::Undefined { word: w });
                }
                (8, q as u32)
            } else if size & 1 == 0 {
                (4, ((q as u32) << 1) | op0)
            } else {
                return Ok(Decoded::Undefined { word: w });
            }
        }
    };
    Ok(Decoded::LdStStructure {
        load,
        single: true,
        replicate: false,
        nreg,
        interleave: nreg,
        esize,
        index,
        q,
        post,
        rm,
        rn,
        rt,
    })
}

// ---------- 実行 ----------

/// 排他モニタ付きアクセスで使うため、変換だけ先に行うヘルパは mmu 側の
/// read_mem/write_mem を使う（PAの一致は VA の一致で近似しない：
/// 監視対象は物理アドレスで保持する）。
impl Arm64Core {
    /// 1命令を実行する（設計書 §4.2 の単步実行に相当）。
    /// `budget` はこのスライスで使ってよい残りサイクル数（WFI早送りの上限）。
    pub fn step(&mut self, bus: &mut AddressSpace, budget: u64) -> Result<StepResult> {
        let insn_pc = self.pc;
        self.cur_pc = insn_pc;
        let word = match self.fetch(bus, insn_pc) {
            Ok(w) => w,
            Err(MemErr::ExceptionTaken) => return Ok(StepResult::Executed),
            Err(MemErr::Engine(e)) => return Err(e),
        };
        let decoded = match self.decode_cache.get(&word) {
            Some(d) => *d,
            None => {
                let d = decode(word)?;
                self.decode_cache.insert(word, d);
                d
            }
        };
        // プロファイル計測（観測専用、§4.5。有効時のみ）
        let prof_on = self.prof.is_some();
        let jit_on = self.jit.is_some();
        if prof_on {
            let mut p = self.prof.as_ref().unwrap().borrow_mut();
            p.total += 1;
            p.class_counts[super::prof_class_of(&decoded)] += 1;
            p.variant_counts[super::prof_variant(&decoded).0] += 1;
            if !p.in_block {
                p.cur_block_start = insn_pc;
                p.cur_block_len = 0;
                p.in_block = true;
            }
            p.cur_block_len += 1;
        }
        // 既定の次PC。分岐・例外・ERETが上書きする。
        self.pc = insn_pc.wrapping_add(4);
        let result = self.exec(bus, decoded, insn_pc, budget);
        if prof_on || jit_on {
            // ブロック終了判定： 制御移転（次PCが直後でない）、システム／例外生成
            // 命令、または Executed 以外の結果（WFI早送り・停止）。
            let ended = self.pc != insn_pc.wrapping_add(4)
                || matches!(decoded, Decoded::System { .. } | Decoded::ExcGen { .. })
                || !matches!(result, Ok(StepResult::Executed));
            if jit_on {
                // 次PCがブロック開始候補（リーダ）かどうか（JIT形成の契機）
                self.jit_leader = ended;
            }
            if ended && prof_on {
                let mut p = self.prof.as_ref().unwrap().borrow_mut();
                let (start, len) = (p.cur_block_start, p.cur_block_len);
                let e = p.blocks.entry(start).or_insert([0, 0]);
                e[0] += 1;
                e[1] += len;
                p.in_block = false;
                p.cur_block_len = 0;
            }
        }
        result
    }

    fn undefined(&mut self, _word: u32) -> StepResult {
        // 未定義命令： EC=0x00 の同期例外（仕様の扱い）
        let esr = Self::sync_esr(0x00, 0, true);
        let elr = self.cur_pc;
        self.take_exception(ExKind::Sync, esr, None, elr);
        StepResult::Executed
    }

    fn set_w(&mut self, rd: u32, v: u64, is32: bool) {
        if is32 {
            self.set_reg32(rd, v);
        } else {
            self.set_reg(rd, v);
        }
    }

    fn exec(&mut self, bus: &mut AddressSpace, d: Decoded, insn_pc: u64, budget: u64) -> Result<StepResult> {
        use Decoded::*;
        let done = StepResult::Executed;
        match d {
            Undefined { word } => return Ok(self.undefined(word)),
            Adr { adrp, imm, rd } => {
                let base = if adrp { insn_pc & !0xFFF } else { insn_pc };
                let offset = if adrp { imm << 12 } else { imm };
                self.set_reg(rd, base.wrapping_add(offset as u64));
            }
            AddSubImm { sub, setflags, is32, sh, imm12, rn, rd } => {
                let a = if setflags { self.reg(rn) } else { self.reg_sp(rn) };
                let b = if sh { imm12 << 12 } else { imm12 };
                if setflags {
                    let r = self.alu_flags(a, b, sub, sub, is32);
                    self.set_w(rd, r, is32);
                } else {
                    let r = if sub { a.wrapping_sub(b) } else { a.wrapping_add(b) };
                    if is32 {
                        self.set_reg32(rd, r);
                    } else {
                        self.set_reg_sp(rd, r);
                    }
                }
            }
            LogicalImm { opc, is32, n, immr, imms, rn, rd } => {
                let mask = match decode_bitmask(n, immr, imms, is32) {
                    Some(m) => m,
                    None => return Ok(self.undefined(0)),
                };
                let a = self.reg(rn);
                let r = match opc {
                    0 => a & mask,
                    1 => a | mask,
                    2 => a ^ mask,
                    _ => {
                        let v = a & mask;
                        let v = if is32 { v & 0xFFFF_FFFF } else { v };
                        self.set_nzcv(
                            (v >> if is32 { 31 } else { 63 }) & 1 != 0,
                            v == 0,
                            false,
                            false,
                        );
                        v
                    }
                };
                self.set_w(rd, r, is32);
            }
            MoveWide { opc, is32, hw, imm16, rd } => {
                let shift = hw * 16;
                if is32 && shift >= 32 {
                    return Ok(self.undefined(0));
                }
                let cur = if is32 { self.reg32(rd) } else { self.reg(rd) };
                let r = match opc {
                    0 => !(imm16 << shift), // MOVN
                    2 => imm16 << shift,    // MOVZ
                    3 => {
                        // MOVK
                        (cur & !(0xFFFFu64 << shift)) | (imm16 << shift)
                    }
                    _ => return Ok(self.undefined(0)),
                };
                self.set_w(rd, r, is32);
            }
            Bitfield { opc, is32, immr, imms, rn, rd } => {
                let w = if is32 { 32 } else { 64 };
                if immr >= w || imms >= w {
                    return Ok(self.undefined(0));
                }
                let src = self.reg(rn);
                let dst = self.reg(rd);
                // フィールド形状（ARM ARM BitfieldMove）:
                //   imms >= immr: 抽出形。src[imms:immr] を取り出し、宛先の
                //     位置は opc によらず常に 0（BFXIL/SBFX/UBFX の形。
                //     旧実装は BFM だけ immr の位置へ置く誤りがあった。
                //     Unicorn の実測で確定： tests/jit.rs の BF_VECTORS）。
                //   imms <  immr: シフト形。src[imms:0] を位置 (w-immr) へ置く。
                let ones = |n: u32| -> u64 {
                    if n >= 64 { u64::MAX } else { (1u64 << n) - 1 }
                };
                let (width, src_lsb, dst_lsb) = if imms >= immr {
                    (imms - immr + 1, immr, 0)
                } else {
                    (imms + 1, 0, w - immr)
                };
                let mask = ones(width);
                let field = (src >> src_lsb) & mask;
                let r = match opc {
                    2 => field << dst_lsb, // UBFM
                    0 => {
                        // SBFM: フィールド最上位ビット（src_lsb+width-1）から符号拡張
                        let shifted = field << dst_lsb;
                        let top = dst_lsb + width;
                        if (src >> (src_lsb + width - 1)) & 1 != 0 && top < 64 {
                            shifted | (!0u64 << top)
                        } else {
                            shifted
                        }
                    }
                    1 => (dst & !(mask << dst_lsb)) | (field << dst_lsb), // BFM
                    _ => return Ok(self.undefined(0)),
                };
                self.set_w(rd, r, is32);
            }
            Extract { is32, rm, imm6, rn, rd } => {
                let w = if is32 { 32 } else { 64 };
                if imm6 >= w {
                    return Ok(self.undefined(0));
                }
                let hi = self.reg(rn);
                let lo = self.reg(rm);
                let r = if imm6 == 0 {
                    lo
                } else if is32 {
                    (((hi as u32 as u64) << 32 | (lo as u32 as u64)) >> imm6) & 0xFFFF_FFFF
                } else {
                    (hi << (64 - imm6)) | (lo >> imm6)
                };
                self.set_w(rd, r, is32);
            }
            AddSubShifted { sub, setflags, is32, shift, imm6, rm, rn, rd } => {
                let b = shift_value(self.reg(rm), shift, imm6, is32);
                let a = self.reg(rn);
                if setflags {
                    let r = self.alu_flags(a, b, sub, sub, is32);
                    self.set_w(rd, r, is32);
                } else {
                    let r = if sub { a.wrapping_sub(b) } else { a.wrapping_add(b) };
                    self.set_w(rd, r, is32);
                }
            }
            AddSubExtended { sub, setflags, is32, option, imm3, rm, rn, rd } => {
                let b = extend_value(self.reg(rm), option, imm3);
                let a = self.reg_sp(rn);
                if setflags {
                    let r = self.alu_flags(a, b, sub, sub, is32);
                    self.set_w(rd, r, is32);
                } else {
                    let r = if sub { a.wrapping_sub(b) } else { a.wrapping_add(b) };
                    if is32 {
                        self.set_reg32(rd, r);
                    } else {
                        self.set_reg_sp(rd, r);
                    }
                }
            }
            LogicalShifted { opc, invert, is32, shift, imm6, rm, rn, rd } => {
                let mut b = shift_value(self.reg(rm), shift, imm6, is32);
                if invert {
                    b = !b;
                }
                if is32 {
                    b &= 0xFFFF_FFFF;
                }
                let a = self.reg(rn);
                let r = match opc {
                    0 => a & b,
                    1 => a | b,
                    2 => a ^ b,
                    _ => {
                        let v = a & b;
                        let v = if is32 { v & 0xFFFF_FFFF } else { v };
                        self.set_nzcv((v >> if is32 { 31 } else { 63 }) & 1 != 0, v == 0, false, false);
                        v
                    }
                };
                self.set_w(rd, r, is32);
            }
            Adc { sub, setflags, is32, rm, rn, rd } => {
                let a = self.reg(rn);
                let b = self.reg(rm);
                let carry = self.flag_c();
                if setflags {
                    let r = self.alu_flags(a, b, carry, sub, is32);
                    self.set_w(rd, r, is32);
                } else {
                    let r = if sub {
                        a.wrapping_sub(b).wrapping_sub(if carry { 0 } else { 1 })
                    } else {
                        a.wrapping_add(b).wrapping_add(carry as u64)
                    };
                    self.set_w(rd, r, is32);
                }
            }
            CondSel { op, op2, is32, rm, cond, rn, rd } => {
                let src1 = self.reg(rn);
                let src2 = self.reg(rm);
                // 意味論（ARM ARM）: 真側は Rn そのまま、偽側に演算を適用する。
                // CSINC: cond ? Rn : Rm+1 / CSINV: cond ? Rn : ~Rm / CSNEG: cond ? Rn : -Rm
                // （CSET = CSINC Rd, XZR, XZR, ~cond でこの形になる）
                let r = if self.condition_holds(cond) {
                    src1
                } else {
                    match (op, op2) {
                        (false, 0) => src2,                       // CSEL
                        (false, 1) => src2.wrapping_add(1),       // CSINC
                        (true, 0) => !src2,                       // CSINV
                        (true, 1) => src2.wrapping_neg(),         // CSNEG
                        _ => return Ok(self.undefined(0)),
                    }
                };
                self.set_w(rd, r, is32);
            }
            CondCmp { sub, imm_form, is32, rm, imm5, cond, rn, nzcv } => {
                if self.condition_holds(cond) {
                    let a = self.reg(rn);
                    let b = if imm_form { imm5 } else { self.reg(rm) };
                    let _ = self.alu_flags(a, b, sub, sub, is32);
                } else {
                    self.nzcv = nzcv as u8;
                }
            }
            DataProc1 { opcode, is32, rn, rd } => {
                let a = self.reg(rn);
                let r = match opcode {
                    0 => {
                        // RBIT
                        if is32 { (a as u32).reverse_bits() as u64 } else { a.reverse_bits() }
                    }
                    1 => {
                        // REV16
                        if is32 {
                            let v = a as u64;
                            ((v & 0xFF00_FF00) >> 8 | (v & 0x00FF_00FF) << 8) & 0xFFFF_FFFF
                        } else {
                            ((a & 0xFF00_FF00_FF00_FF00) >> 8) | ((a & 0x00FF_00FF_00FF_00FF) << 8)
                        }
                    }
                    2 => {
                        // REV32 / REV(32)
                        if is32 { (a as u32).swap_bytes() as u64 } else { a.swap_bytes() & 0xFFFF_FFFF }
                    }
                    3 => {
                        if is32 {
                            return Ok(self.undefined(0));
                        }
                        a.swap_bytes() // REV (64)
                    }
                    4 => {
                        // CLZ
                        if is32 { (a as u32).leading_zeros() as u64 } else { a.leading_zeros() as u64 }
                    }
                    5 => {
                        // CLS
                        if is32 {
                            let v = a as u32;
                            let sign = (v >> 31) & 1;
                            let mut count = 0u64;
                            for i in (0..31).rev() {
                                if (v >> i) & 1 != sign { break; }
                                count += 1;
                            }
                            count
                        } else {
                            let sign = (a >> 63) & 1;
                            let mut count = 0u64;
                            for i in (0..63).rev() {
                                if (a >> i) & 1 != sign { break; }
                                count += 1;
                            }
                            count
                        }
                    }
                    _ => return Ok(self.undefined(0)),
                };
                self.set_w(rd, r, is32);
            }
            DataProc2 { opcode, is32, rm, rn, rd } => {
                let a = self.reg(rn);
                let b = self.reg(rm);
                let r = match opcode {
                    2 => {
                        // 32ビット形の除数は下位32ビットだけが意味を持つ
                        // （上位に値が残っていても 0 除算として扱うのが実機の
                        // 意味論。64ビット全体で判定すると除数が化けて
                        // ゼロ除算パニックになるバグがあった）
                        if is32 {
                            let d = b as u32;
                            if d == 0 { 0 } else { ((a as u32) / d) as u64 }
                        } else if b == 0 {
                            0
                        } else {
                            a / b
                        }
                    }
                    3 => {
                        if is32 {
                            let d = b as i32;
                            if d == 0 {
                                0
                            } else {
                                ((a as i32).wrapping_div(d)) as u32 as u64
                            }
                        } else if b == 0 {
                            0
                        } else {
                            (a as i64).wrapping_div(b as i64) as u64
                        }
                    }
                    8 => shift_value(a, 0, (b & if is32 { 31 } else { 63 }) as u32, is32),
                    9 => shift_value(a, 1, (b & if is32 { 31 } else { 63 }) as u32, is32),
                    10 => shift_value(a, 2, (b & if is32 { 31 } else { 63 }) as u32, is32),
                    11 => shift_value(a, 3, (b & if is32 { 31 } else { 63 }) as u32, is32),
                    _ => return Ok(self.undefined(0)),
                };
                self.set_w(rd, r, is32);
            }
            Crc { is32c, sz, rm, rn, rd } => {
                let data = self.reg(rm);
                let acc = self.reg32(rn) as u32;
                let r = super::fp::crc32_compute(acc, data, sz, is32c);
                self.set_reg32(rd, r as u64);
            }
            DataProc3 { op31, o0, is32, rm, ra, rn, rd } => {
                if is32 && op31 != 0 {
                    return Ok(self.undefined(0));
                }
                let a32 = self.reg32(rn);
                let b32 = self.reg32(rm);
                let a = self.reg(rn);
                let b = self.reg(rm);
                let acc = self.reg(ra);
                let r = match (op31, o0) {
                    (0b000, false) => acc.wrapping_add(a.wrapping_mul(b)), // MADD
                    (0b000, true) => acc.wrapping_sub(a.wrapping_mul(b)),  // MSUB
                    (0b001, false) => acc.wrapping_add((a32 as i32 as i64 * b32 as i32 as i64) as u64), // SMADDL
                    (0b001, true) => acc.wrapping_sub((a32 as i32 as i64 * b32 as i32 as i64) as u64),  // SMSUBL
                    (0b010, false) => ((a as i64 as i128 * b as i64 as i128) >> 64) as u64, // SMULH
                    (0b101, false) => acc.wrapping_add((a32 as u64).wrapping_mul(b32 as u64)), // UMADDL
                    (0b101, true) => acc.wrapping_sub((a32 as u64).wrapping_mul(b32 as u64)),  // UMSUBL
                    (0b110, false) => ((a as u128 * b as u128) >> 64) as u64, // UMULH
                    _ => return Ok(self.undefined(0)),
                };
                if is32 && op31 == 0 {
                    self.set_reg32(rd, r);
                } else {
                    self.set_reg(rd, r);
                }
            }
            BranchImm { link, offset } => {
                if link {
                    self.set_reg(30, insn_pc + 4);
                }
                self.pc = (insn_pc as i64).wrapping_add(offset) as u64;
            }
            BranchCond { cond, offset } => {
                if self.condition_holds(cond) {
                    self.pc = (insn_pc as i64).wrapping_add(offset) as u64;
                }
            }
            CompareBranch { is32, nz, rt, offset } => {
                let v = if is32 { self.reg32(rt) } else { self.reg(rt) };
                if (v == 0) != nz {
                    self.pc = (insn_pc as i64).wrapping_add(offset) as u64;
                }
            }
            TestBranch { nz, bit, rt, offset } => {
                let v = (self.reg(rt) >> bit) & 1 != 0;
                if v == nz {
                    self.pc = (insn_pc as i64).wrapping_add(offset) as u64;
                }
            }
            BranchReg { opc, rn } => {
                let target = self.reg(rn);
                match opc {
                    0 => self.pc = target, // BR
                    1 => {
                        // BLR
                        self.set_reg(30, insn_pc + 4);
                        self.pc = target;
                    }
                    2 => self.pc = target, // RET
                    _ => return Ok(self.undefined(0)),
                }
            }
            ExcGen { kind, imm16 } => {
                return self.exec_exception_gen(kind, imm16);
            }
            Hint { num } => {
                match num {
                    0 | 1 | 4 | 5 | 6 | 7 => {} // NOP/YIELD/SEV/SEVL/DGH/ESB 相当
                    2 | 3 => return self.exec_wfi(budget), // WFE/WFI
                    _ => {}                          // その他のヒントはNOP扱い（仕様）
                }
            }
            System { word } => {
                return self.exec_system(bus, word);
            }
            FpSimd { word } => {
                return super::fp::exec_fp(self, bus, word);
            }
            LdStImmUns { .. } | LdStUnscaled { .. } | LdStRegOff { .. } | LdStLiteral { .. }
            | LdStPair { .. } | Exclusive { .. } | LoadAcquire { .. } | Cas { .. } => {
                return self.exec_ldst(bus, d);
            }
            LdStStructure { .. } => {
                return self.exec_structure(bus, d);
            }
        }
        Ok(done)
    }
}

// ---------- 例外生成・WFI・ファームウェア ----------

impl Arm64Core {
    fn exec_exception_gen(&mut self, kind: u32, imm16: u32) -> Result<StepResult> {
        match kind {
            0 => {
                // SVC： ELRは次の命令（仕様）
                let ec = if self.current_el == 0 { 0x15 } else { 0x15 };
                let esr = Self::sync_esr(ec, imm16 as u64, true);
                let elr = self.cur_pc + 4;
                self.take_exception(ExKind::Sync, esr, None, elr);
                Ok(StepResult::Executed)
            }
            1 => Err(GomaError::Unimplemented("ARM64: HVC（EL2は対象外）")),
            2 => {
                // SMC
                if self.current_el == 0 {
                    // EL3が無い構成では EL0 の SMC は未定義命令として EL1 へ
                    Ok(self.undefined(0))
                } else {
                    self.exec_smc()
                }
            }
            3 => {
                // BRK： ELRはBRK命令自身（カーネルのBUG処理が進める）
                // BRKのECは常に0x3C（Linux ESR_ELx_EC_BRK64 / QEMU実装で確認）。
                let ec = 0x3C;
                let esr = Self::sync_esr(ec, imm16 as u64, true);
                let elr = self.cur_pc;
                self.take_exception(ExKind::Sync, esr, None, elr);
                Ok(StepResult::Executed)
            }
            _ => Err(GomaError::Unimplemented("ARM64: HLT（セミホスティングなし）")),
        }
    }

    /// SMCによるファームウェアエミュレーション（PSCI / SMCCC）。
    /// EL3ファームウェアの代わりにコア内で受ける（文書化した設計判断：
    /// ファームウェアの意味論はCPU境界の一部であり、OS別の分岐ではない）。
    fn exec_smc(&mut self) -> Result<StepResult> {
        let fnid = self.regs[0] as u32;
        let x1 = self.regs[1];
        let result: u64 = match fnid {
            0x8000_0000 => 0x0001_0001, // SMCCC_VERSION → 1.1
            0x8000_0001 => {
                // SMCCC_ARCH_FEATURES
                match x1 as u32 {
                    0x8000_8000 => 0, // WORKAROUND_1 実装済み扱い（適用不要の意味で0）
                    0x8000_7FFF => 0, // WORKAROUND_2
                    _ => u64::MAX,    // NOT_SUPPORTED
                }
            }
            0x8000_8000 => 0, // WORKAROUND_1 本体（何もしない）
            0x8000_7FFF => 0, // WORKAROUND_2 本体
            0x8400_0000 => 0x0001_0001, // PSCI_VERSION → 1.1
            0x8400_0001 => u64::MAX,    // CPU_SUSPEND → NOT_SUPPORTED
            0x8400_0002 => u64::MAX,    // CPU_OFF → NOT_SUPPORTED
            0x8400_0003 | 0xC400_0003 => {
                // CPU_ON： 存在するCPUは cpu0 のみで起動済み
                if x1 == 0 {
                    (-4i64) as u64 // ALREADY_ON
                } else {
                    (-2i64) as u64 // INVALID_PARAMETERS
                }
            }
            0x8400_0004 | 0xC400_0004 => u64::MAX, // CPU_ON(旧) → NOT_SUPPORTED
            0x8400_0005 | 0xC400_0005 => {
                // AFFINITY_INFO
                if x1 == 0 { 0 } else { (-2i64) as u64 }
            }
            0x8400_0006 => 2, // MIGRATE_INFO_TYPE → 移行不要
            0x8400_0008 => {
                // SYSTEM_OFF
                self.halted = true;
                return Ok(StepResult::Halted);
            }
            0x8400_0009 => {
                // SYSTEM_RESET： リセットデバイスは無いため停止として扱う
                // （ハーネスが再起動する。文書化した簡略化）
                self.halted = true;
                return Ok(StepResult::Halted);
            }
            0x8400_000A => {
                // PSCI_FEATURES
                match x1 as u32 {
                    0x8400_0000 | 0x8400_0003 | 0x8400_0005 | 0x8400_0006 | 0x8400_0008
                    | 0x8400_0009 | 0x8400_000A => 0,
                    _ => u64::MAX,
                }
            }
            _ => u64::MAX, // NOT_SUPPORTED
        };
        self.regs[0] = result;
        Ok(StepResult::Executed)
    }

    fn exec_wfi(&mut self, budget: u64) -> Result<StepResult> {
        if self.wake_pending() {
            return Ok(StepResult::Executed); // 起床条件が既にある場合はNOP
        }
        match self.cycles_to_next_timer() {
            Some(delta) => {
                let advance = delta.min(budget.max(1));
                Ok(StepResult::Advanced(advance.max(1)))
            }
            None => Ok(StepResult::Waiting),
        }
    }
}

// ---------- システム命令 ----------

impl Arm64Core {
    fn exec_system(&mut self, bus: &mut AddressSpace, w: u32) -> Result<StepResult> {
        // ERET / DRPS
        if w == 0xD69F_03E0 {
            self.eret()?;
            return Ok(StepResult::Executed);
        }
        if w == 0xD6BF_03E0 {
            return Err(GomaError::Unimplemented("ARM64: DRPS"));
        }
        let l = (w >> 21) & 1 != 0;
        let op0 = (w >> 19) & 0x3;
        let op1 = (w >> 16) & 0x7;
        let crn = (w >> 12) & 0xF;
        let crm = (w >> 8) & 0xF;
        let op2 = (w >> 5) & 0x7;
        let rt = w & 0x1F;

        if l {
            // MRS
            let v = if (op0, op1, crn, crm, op2) == (3, 3, 4, 4, 0) {
                self.fpcr as u64
            } else if (op0, op1, crn, crm, op2) == (3, 3, 4, 4, 1) {
                self.fpsr as u64
            } else {
                self.read_sysreg((op0, op1, crn, crm, op2))?
            };
            self.set_reg(rt, v);
            return Ok(StepResult::Executed);
        }
        // L=0
        if op0 == 0 {
            // MSR (immediate) / バリア / CFINV（CRnで振り分ける）
            if crn == 0b0100 {
                let imm = ((w >> 8) & 0xF) as u64;
                self.write_pstate_imm(op1, op2, imm)?;
                return Ok(StepResult::Executed);
            }
            if crn == 0b0011 {
                // バリア群（DSB/DMB/ISB/SSBB）と CLREX
                if op2 == 0b010 {
                    self.excl = None; // CLREX
                }
                // バリアは単一コア・キャッシュ無しモデルでは no-op が正しい
                return Ok(StepResult::Executed);
            }
            if w == 0xD500_001F {
                // CFINV： キャリー反転
                self.nzcv ^= 0b0010;
                return Ok(StepResult::Executed);
            }
            return Err(GomaError::Unimplemented("ARM64: MSR(immediate) その他"));
        }
        if op0 == 1 {
            // SYS
            return self.exec_sys(bus, op1, crn, crm, op2, rt);
        }
        // MSR (register)
        let value = self.reg(rt);
        if (op0, op1, crn, crm, op2) == (3, 3, 4, 4, 0) {
            self.fpcr = value as u32;
        } else if (op0, op1, crn, crm, op2) == (3, 3, 4, 4, 1) {
            self.fpsr = value as u32;
        } else {
            self.write_sysreg((op0, op1, crn, crm, op2), value)?;
        }
        Ok(StepResult::Executed)
    }

    fn exec_sys(
        &mut self,
        bus: &mut AddressSpace,
        op1: u32,
        crn: u32,
        crm: u32,
        op2: u32,
        rt: u32,
    ) -> Result<StepResult> {
        match (op1, crn) {
            (0, 8) => {
                // TLBI： インタプリタTLBは全変種で全消去する（キャッシュの
                // 全消去は常に安全）。JIT側は第3段で精密化した： VA単位の
                // 変種は該当ページのブロックだけを落とし、第4段では ASIDE1
                // 系も該当ASIDのブロックだけを落とす。全体・分類不能だけが
                // エポック前進で従来どおり全ブロックを到達不能にする。
                self.jit_note_tlbi(crm, op2);
                self.flush_tlb();
                let operand = self.reg(rt);
                self.jit_tlbi(crm, op2, operand);
            }
            (0, 7) if crm == 8 => {
                // AT
                let va = self.reg(rt);
                let (write, el0) = match op2 {
                    0 => (false, false),
                    1 => (true, false),
                    2 => (false, true),
                    3 => (true, true),
                    _ => return Err(GomaError::Unimplemented("ARM64: AT その他段")),
                };
                self.at_translate(bus, va, write, el0)?;
            }
            (0, 7) if crm == 5 => {
                // IC： 命令キャッシュが無いモデルではゲスト意味論上 no-op が
                // 正しい。ただし JIT のブロックは命令バイト列のキャッシュ
                // であり、IC IVAU は「このVAの命令が変わった可能性」を
                // ゲストが知らせるアーキテクチャ上の合図（別名VA経由で
                // コードを書き換えた場合の正規の通知経路）なので、
                // 該当ページのブロックだけ落とす。全面形
                // （IALLUIS / IALLU）はエポック前進で受ける。
                match op2 {
                    1 => {
                        let va = self.reg(rt);
                        self.jit_drop_page(va >> 12);
                    }
                    _ => self.jit_bump_epoch(),
                }
            }
            (0, 7) => {
                // DC（op1=0側： IVAC/ISW/CVAC/CSW/CIVAC/CISW/CVAP/CVADP と
                // GIC連動の IG/CG 系）： キャッシュが無いモデルでは全て no-op
            }
            (3, 7) => {
                if crm == 5 {
                    // IC IVAU（op1=3, crm=5, op2=1）／IALLU（op2=0）。
                    // 実ブートの `ic ivau` は op1=3（0xd50b7523）で、
                    // op1=0 側の IC 判定だけでは届かず、DC の no-op に
                    // 落ちていた（2026-12-09 の実ブート分岐の真因）。
                    match op2 {
                        1 => {
                            let va = self.reg(rt);
                            self.jit_drop_page(va >> 12);
                        }
                        _ => self.jit_bump_epoch(),
                    }
                } else {
                    // DC（op1=3側）
                    match crm {
                        4 => {
                            // DC ZVA： 64バイトを実際にゼロ化する
                            let addr = self.reg(rt) & !0x3F;
                            for i in 0..8 {
                                match self.write_mem(bus, addr + i * 8, 8, 0, false) {
                                    Ok(()) => {}
                                    Err(MemErr::ExceptionTaken) => return Ok(StepResult::Executed),
                                    Err(MemErr::Engine(e)) => return Err(e),
                                }
                            }
                        }
                        _ => {
                            // DC CVAU 等： キャッシュ無しでは no-op
                        }
                    }
                }
            }
            _ => return Err(GomaError::Unimplemented("ARM64: SYS その他")),
        }
        Ok(StepResult::Executed)
    }
}

// ---------- ロード/ストア ----------

/// ロード結果の整形方法。
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum LoadForm {
    Zero,
    SignTo32,
    SignTo64,
}

impl Arm64Core {
    /// SPベース時のアライメント検査。フォルトを取ったら true。
    fn check_sp_align(&mut self, rn: u32) -> bool {
        if rn != 31 {
            return false;
        }
        let sp = self.current_sp();
        let sa = if self.current_el == 0 {
            self.sys.sctlr_el1 & (1 << 4) != 0 // SA0
        } else {
            self.sys.sctlr_el1 & (1 << 3) != 0 // SA
        };
        if sa && sp & 0xF != 0 {
            self.sp_alignment_fault(sp);
            return true;
        }
        false
    }

    pub(crate) fn iss_for(size_log2: u32, sign: bool, rt: u32, is64_dest: bool, acquire: bool) -> u64 {
        (1u64 << 24) // ISV
            | ((size_log2 as u64) << 22) // SAS
            | ((sign as u64) << 21) // SSE
            | ((rt as u64) << 16) // SRT
            | ((is64_dest as u64) << 15) // SF
            | ((acquire as u64) << 14) // AR
    }

    /// 整数ロード1本。例外を取ったら StepResult を返す。
    fn do_load(
        &mut self,
        bus: &mut AddressSpace,
        addr: u64,
        size_log2: u32,
        form: LoadForm,
        rt: u32,
        unpriv: bool,
    ) -> Result<StepResult> {
        let size = 1u8 << size_log2;
        let sign = form != LoadForm::Zero;
        let iss = Self::iss_for(size_log2, sign, rt, form == LoadForm::SignTo64, false);
        match self.read_mem_iss(bus, addr, size, unpriv, Some(iss)) {
            Ok(v) => {
                let r = match form {
                    LoadForm::Zero => v,
                    LoadForm::SignTo32 => {
                        let bits = 8 << size_log2;
                        (sign_extend(v & ((1u64 << bits) - 1), bits) as u32) as u64
                    }
                    LoadForm::SignTo64 => {
                        let bits = 8 << size_log2;
                        sign_extend(v & ((1u64 << bits) - 1), bits) as u64
                    }
                };
                if form == LoadForm::SignTo32 {
                    self.set_reg32(rt, r);
                } else {
                    self.set_reg(rt, r);
                }
                Ok(StepResult::Executed)
            }
            Err(MemErr::ExceptionTaken) => Ok(StepResult::Executed),
            Err(MemErr::Engine(e)) => Err(e),
        }
    }

    fn do_store(
        &mut self,
        bus: &mut AddressSpace,
        addr: u64,
        size_log2: u32,
        value: u64,
        unpriv: bool,
    ) -> Result<StepResult> {
        let size = 1u8 << size_log2;
        let iss = Self::iss_for(size_log2, false, 31, true, false);
        match self.write_mem_iss(bus, addr, size, value, unpriv, Some(iss)) {
            Ok(()) => Ok(StepResult::Executed),
            Err(MemErr::ExceptionTaken) => Ok(StepResult::Executed),
            Err(MemErr::Engine(e)) => Err(e),
        }
    }

    /// SIMDロード（幅はバイト数）。ロードは上位をゼロ化する。
    fn do_load_simd(
        &mut self,
        bus: &mut AddressSpace,
        addr: u64,
        bytes: u32,
        rt: u32,
    ) -> Result<StepResult> {
        let v = if bytes == 16 {
            match self.read_mem128(bus, addr, false) {
                Ok(v) => v,
                Err(MemErr::ExceptionTaken) => return Ok(StepResult::Executed),
                Err(MemErr::Engine(e)) => return Err(e),
            }
        } else {
            match self.read_mem(bus, addr, bytes as u8, false) {
                Ok(v) => v as u128,
                Err(MemErr::ExceptionTaken) => return Ok(StepResult::Executed),
                Err(MemErr::Engine(e)) => return Err(e),
            }
        };
        self.vregs[rt as usize] = v;
        Ok(StepResult::Executed)
    }

    fn do_store_simd(
        &mut self,
        bus: &mut AddressSpace,
        addr: u64,
        bytes: u32,
        rt: u32,
    ) -> Result<StepResult> {
        let v = self.vregs[rt as usize];
        let r = if bytes == 16 {
            self.write_mem128(bus, addr, v, false)
        } else {
            self.write_mem(bus, addr, bytes as u8, v as u64, false)
        };
        match r {
            Ok(()) => Ok(StepResult::Executed),
            Err(MemErr::ExceptionTaken) => Ok(StepResult::Executed),
            Err(MemErr::Engine(e)) => Err(e),
        }
    }

    /// 構造化ロード/ストアの要素読み取り。例外を取った場合は None を返す
    /// （呼び出し側は実行完了として扱う、他のロード/ストアと同じ作法）。
    fn struct_load_elem(
        &mut self,
        bus: &mut AddressSpace,
        addr: u64,
        esize: u32,
    ) -> Result<Option<u64>> {
        match self.read_mem(bus, addr, esize as u8, false) {
            Ok(v) => Ok(Some(v)),
            Err(MemErr::ExceptionTaken) => Ok(None),
            Err(MemErr::Engine(e)) => Err(e),
        }
    }

    fn struct_store_elem(
        &mut self,
        bus: &mut AddressSpace,
        addr: u64,
        esize: u32,
        value: u64,
    ) -> Result<Option<()>> {
        match self.write_mem(bus, addr, esize as u8, value, false) {
            Ok(()) => Ok(Some(())),
            Err(MemErr::ExceptionTaken) => Ok(None),
            Err(MemErr::Engine(e)) => Err(e),
        }
    }

    /// SIMD構造化ロード/ストアの意味論（ARM ARM 準拠）。
    ///
    /// - 複数構造： メモリ上の要素列を、インターリーブ段数に応じて各レジスタへ
    ///   振り分ける。段数1（LD1形）はレジスタごとの連続ブロックになる。
    ///   書き込み先レジスタは全体が書き換わり、Q=0 では上位64bitはゼロになる
    ///   （値の構築を 0 から行うことで自然にそうなる）。
    /// - 単一構造： 要素1個だけを対象要素番号へ挿入（ロード）／取り出し
    ///   （ストア）し、他の要素は保持する。ただし Q=0 では上位64bitをゼロ化
    ///   する（データ幅 64bit のレジスタとして扱う仕様）。
    /// - 複製（LDnR）： レジスタごとに要素1個を読み、全要素へ複製する。
    /// - ポストインデックスの書き戻しは転送完了後に行う。即値形の加算量は
    ///   転送バイト数（複数構造： nreg × レジスタ幅、単一・複製： nreg × esize）。
    fn exec_structure(&mut self, bus: &mut AddressSpace, d: Decoded) -> Result<StepResult> {
        let Decoded::LdStStructure {
            load,
            single,
            replicate,
            nreg,
            interleave,
            esize,
            index,
            q,
            post,
            rm,
            rn,
            rt,
        } = d
        else {
            unreachable!()
        };
        if self.check_sp_align(rn) {
            return Ok(StepResult::Executed);
        }
        let base = self.reg_sp(rn);
        let reg_bytes: u64 = if q { 16 } else { 8 };
        let esize64 = esize as u64;
        let total: u64 = if single {
            nreg as u64 * esize64
        } else {
            nreg as u64 * reg_bytes
        };
        let elem_mask: u128 = if esize >= 8 { u64::MAX as u128 } else { (1u128 << (esize * 8)) - 1 };

        if load {
            if replicate {
                for r in 0..nreg {
                    let Some(v) =
                        self.struct_load_elem(bus, base + r as u64 * esize64, esize)?
                    else {
                        return Ok(StepResult::Executed);
                    };
                    // 要素をレジスタ幅いっぱいに複製し、上位はゼロ化する。
                    let mut val: u128 = 0;
                    let mut shift: u32 = 0;
                    while shift < (reg_bytes * 8) as u32 {
                        val |= (v as u128) << shift;
                        shift += esize * 8;
                    }
                    self.vregs[(rt + r) as usize] = val;
                }
            } else if single {
                let data_mask: u128 = if q { u128::MAX } else { u64::MAX as u128 };
                for r in 0..nreg {
                    let Some(v) =
                        self.struct_load_elem(bus, base + r as u64 * esize64, esize)?
                    else {
                        return Ok(StepResult::Executed);
                    };
                    let reg = (rt + r) as usize;
                    let shift = index * esize * 8;
                    let old = self.vregs[reg] & data_mask;
                    self.vregs[reg] =
                        (old & !(elem_mask << shift)) | (((v as u128) & elem_mask) << shift);
                }
            } else {
                let elems = (reg_bytes / esize64) as u32;
                for r in 0..nreg {
                    let mut val: u128 = 0;
                    for k in 0..elems {
                        let seq = if interleave == 1 {
                            r * elems + k
                        } else {
                            k * nreg + r
                        };
                        let Some(v) = self.struct_load_elem(
                            bus,
                            base + seq as u64 * esize64,
                            esize,
                        )?
                        else {
                            return Ok(StepResult::Executed);
                        };
                        val |= (v as u128) << (k * esize * 8);
                    }
                    self.vregs[(rt + r) as usize] = val;
                }
            }
        } else {
            // ストア（複製形はデコードで未定義に落としてある）
            if single {
                for r in 0..nreg {
                    let reg = self.vregs[(rt + r) as usize];
                    let v = ((reg >> (index * esize * 8)) & elem_mask) as u64;
                    if self
                        .struct_store_elem(bus, base + r as u64 * esize64, esize, v)?
                        .is_none()
                    {
                        return Ok(StepResult::Executed);
                    }
                }
            } else {
                let elems = (reg_bytes / esize64) as u32;
                for r in 0..nreg {
                    let reg = self.vregs[(rt + r) as usize];
                    for k in 0..elems {
                        let v = ((reg >> (k * esize * 8)) & elem_mask) as u64;
                        let seq = if interleave == 1 {
                            r * elems + k
                        } else {
                            k * nreg + r
                        };
                        if self
                            .struct_store_elem(bus, base + seq as u64 * esize64, esize, v)?
                            .is_none()
                        {
                            return Ok(StepResult::Executed);
                        }
                    }
                }
            }
        }

        match post {
            1 => self.set_reg_sp(rn, base.wrapping_add(total)),
            2 => {
                let off = self.reg(rm);
                self.set_reg_sp(rn, base.wrapping_add(off));
            }
            _ => {}
        }
        Ok(StepResult::Executed)
    }

    /// 整数系ロード/ストアの共通意味論（opc表）。
    /// 戻り値が None の場合は「この命令は対象外（PRFM等）」。
    pub(crate) fn ldst_form(size: u32, opc: u32, simd: bool) -> Option<(bool, u32, LoadForm)> {
        // (load?, バイト数のlog2, 整形)
        if simd {
            let load = opc & 1 != 0;
            let bytes_log2 = if opc & 2 != 0 { 4 } else { size };
            return Some((load, bytes_log2, LoadForm::Zero));
        }
        match opc {
            0 => Some((false, size, LoadForm::Zero)),
            1 => Some((true, size, LoadForm::Zero)),
            2 => {
                if size == 3 {
                    None // PRFM
                } else {
                    Some((true, size, LoadForm::SignTo64))
                }
            }
            _ => {
                if size < 2 {
                    Some((true, size, LoadForm::SignTo32))
                } else {
                    None
                }
            }
        }
    }

    fn exec_ldst(&mut self, bus: &mut AddressSpace, d: Decoded) -> Result<StepResult> {
        use Decoded::*;
        match d {
            LdStImmUns { size, opc, simd, imm12, rn, rt } => {
                if !simd && size == 3 && opc == 2 {
                    return Ok(StepResult::Executed); // PRFM はNOP
                }
                let (load, bytes_log2, form) = match Self::ldst_form(size, opc, simd) {
                    Some(x) => x,
                    None => return Ok(self.undefined(0)),
                };
                if self.check_sp_align(rn) {
                    return Ok(StepResult::Executed);
                }
                let addr = self.reg_sp(rn).wrapping_add(imm12 << bytes_log2);
                if simd {
                    if load {
                        self.do_load_simd(bus, addr, 1 << bytes_log2, rt)
                    } else {
                        self.do_store_simd(bus, addr, 1 << bytes_log2, rt)
                    }
                } else if load {
                    self.do_load(bus, addr, bytes_log2, form, rt, false)
                } else {
                    let v = self.reg(rt);
                    self.do_store(bus, addr, bytes_log2, v, false)
                }
            }
            LdStUnscaled { size, opc, simd, mode, imm9, rn, rt } => {
                if !simd && size == 3 && opc == 2 {
                    return Ok(StepResult::Executed); // PRFUM はNOP
                }
                let (load, bytes_log2, form) = match Self::ldst_form(size, opc, simd) {
                    Some(x) => x,
                    None => return Ok(self.undefined(0)),
                };
                let unpriv = mode == 0b10;
                if self.check_sp_align(rn) {
                    return Ok(StepResult::Executed);
                }
                let base = self.reg_sp(rn);
                let addr = match mode {
                    0b01 => base, // post: アドレスは base、書き戻しで加算
                    _ => base.wrapping_add(imm9 as u64), // unscaled(00) / unpriv(10) / pre(11)
                };
                let r = if simd {
                    if load {
                        self.do_load_simd(bus, addr, 1 << bytes_log2, rt)
                    } else {
                        self.do_store_simd(bus, addr, 1 << bytes_log2, rt)
                    }
                } else if load {
                    self.do_load(bus, addr, bytes_log2, form, rt, unpriv)
                } else {
                    let v = self.reg(rt);
                    self.do_store(bus, addr, bytes_log2, v, unpriv)
                }?;
                // 例外が取られていた場合は書き戻しをしない
                match mode {
                    0b11 => {
                        if !self.exception_taken() {
                            self.set_reg_sp(rn, addr);
                        }
                    }
                    0b01 => {
                        if !self.exception_taken() {
                            self.set_reg_sp(rn, base.wrapping_add(imm9 as u64));
                        }
                    }
                    _ => {}
                }
                Ok(r)
            }
            LdStRegOff { size, opc, simd, rm, option, s, rn, rt } => {
                if !simd && size == 3 && opc == 2 {
                    return Ok(StepResult::Executed); // PRFM（レジスタオフセット）はNOP
                }
                let (load, bytes_log2, form) = match Self::ldst_form(size, opc, simd) {
                    Some(x) => x,
                    None => return Ok(self.undefined(0)),
                };
                if self.check_sp_align(rn) {
                    return Ok(StepResult::Executed);
                }
                let offset = match option {
                    0b010 | 0b011 | 0b110 | 0b111 => {
                        extend_value(self.reg(rm), option, if s { bytes_log2 } else { 0 })
                    }
                    _ => return Ok(self.undefined(0)),
                };
                let addr = self.reg_sp(rn).wrapping_add(offset);
                if simd {
                    if load {
                        self.do_load_simd(bus, addr, 1 << bytes_log2, rt)
                    } else {
                        self.do_store_simd(bus, addr, 1 << bytes_log2, rt)
                    }
                } else if load {
                    self.do_load(bus, addr, bytes_log2, form, rt, false)
                } else {
                    let v = self.reg(rt);
                    self.do_store(bus, addr, bytes_log2, v, false)
                }
            }
            LdStLiteral { opc, simd, offset, rt } => {
                let addr = (self.cur_pc as i64).wrapping_add(offset) as u64;
                if simd {
                    let bytes = match opc {
                        0 => 4,
                        1 => 8,
                        2 => 16,
                        _ => return Ok(self.undefined(0)),
                    };
                    self.do_load_simd(bus, addr, bytes, rt)
                } else {
                    match opc {
                        0 => self.do_load(bus, addr, 2, LoadForm::Zero, rt, false),
                        1 => self.do_load(bus, addr, 3, LoadForm::Zero, rt, false),
                        2 => self.do_load(bus, addr, 2, LoadForm::SignTo64, rt, false),
                        _ => Ok(StepResult::Executed), // PRFM literal
                    }
                }
            }
            LdStPair { opc, simd, mode, load, imm7, rt2, rn, rt } => {
                let (bytes, sign_pair) = if simd {
                    match opc {
                        0 => (4u32, false),
                        1 => (8, false),
                        2 => (16, false),
                        _ => return Ok(self.undefined(0)),
                    }
                } else {
                    match opc {
                        0 => (4, false),
                        2 => (8, false),
                        1 => (4, true), // LDP (符号拡張ペア)
                        _ => return Ok(self.undefined(0)),
                    }
                };
                if sign_pair && !load {
                    return Ok(self.undefined(0));
                }
                if self.check_sp_align(rn) {
                    return Ok(StepResult::Executed);
                }
                let base = self.reg_sp(rn);
                let imm = imm7 * bytes as i64;
                let addr = match mode {
                    0b11 => base.wrapping_add(imm as u64), // pre
                    0b10 | 0b00 => base.wrapping_add(imm as u64),
                    _ => base, // post
                };
                if load {
                    if simd {
                        let r = self.do_load_simd(bus, addr, bytes, rt)?;
                        if self.exception_taken() {
                            return Ok(r);
                        }
                        let r2 = self.do_load_simd(bus, addr + bytes as u64, bytes, rt2)?;
                        if self.exception_taken() {
                            return Ok(r2);
                        }
                    } else if sign_pair {
                        let r = self.do_load(bus, addr, 2, LoadForm::SignTo64, rt, false)?;
                        if self.exception_taken() {
                            return Ok(r);
                        }
                        let r2 = self.do_load(bus, addr + 4, 2, LoadForm::SignTo64, rt2, false)?;
                        if self.exception_taken() {
                            return Ok(r2);
                        }
                    } else {
                        let log2 = if bytes == 4 { 2 } else { 3 };
                        let r = self.do_load(bus, addr, log2, LoadForm::Zero, rt, false)?;
                        if self.exception_taken() {
                            return Ok(r);
                        }
                        let r2 = self.do_load(bus, addr + bytes as u64, log2, LoadForm::Zero, rt2, false)?;
                        if self.exception_taken() {
                            return Ok(r2);
                        }
                    }
                } else {
                    if simd {
                        let r = self.do_store_simd(bus, addr, bytes, rt)?;
                        if self.exception_taken() {
                            return Ok(r);
                        }
                        let r2 = self.do_store_simd(bus, addr + bytes as u64, bytes, rt2)?;
                        if self.exception_taken() {
                            return Ok(r2);
                        }
                    } else {
                        let log2 = if bytes == 4 { 2 } else { 3 };
                        let v1 = self.reg(rt);
                        let r = self.do_store(bus, addr, log2, v1, false)?;
                        if self.exception_taken() {
                            return Ok(r);
                        }
                        let v2 = self.reg(rt2);
                        let r2 = self.do_store(bus, addr + bytes as u64, log2, v2, false)?;
                        if self.exception_taken() {
                            return Ok(r2);
                        }
                    }
                }
                match mode {
                    0b11 => self.set_reg_sp(rn, addr),
                    0b01 => self.set_reg_sp(rn, base.wrapping_add(imm as u64)),
                    _ => {}
                }
                Ok(StepResult::Executed)
            }
            Exclusive { size, load, pair, rs, acquire_release: _, rn, rt, rt2 } => {
                let addr = self.reg_sp(rn);
                let bytes_log2 = size;
                if load {
                    if pair {
                        let lo = match self.read_mem(bus, addr, 1 << bytes_log2, false) {
                            Ok(v) => v,
                            Err(MemErr::ExceptionTaken) => return Ok(StepResult::Executed),
                            Err(MemErr::Engine(e)) => return Err(e),
                        };
                        let hi = match self.read_mem(bus, addr + (1 << bytes_log2), 1 << bytes_log2, false) {
                            Ok(v) => v,
                            Err(MemErr::ExceptionTaken) => return Ok(StepResult::Executed),
                            Err(MemErr::Engine(e)) => return Err(e),
                        };
                        self.set_w(rt, lo, bytes_log2 < 3);
                        self.set_w(rt2, hi, bytes_log2 < 3);
                        self.excl = Some((addr, (2 << bytes_log2) as u8));
                    } else {
                        let v = match self.read_mem(bus, addr, 1 << bytes_log2, false) {
                            Ok(v) => v,
                            Err(MemErr::ExceptionTaken) => return Ok(StepResult::Executed),
                            Err(MemErr::Engine(e)) => return Err(e),
                        };
                        self.set_w(rt, v, bytes_log2 < 3);
                        self.excl = Some((addr, (1 << bytes_log2) as u8));
                    }
                    Ok(StepResult::Executed)
                } else {
                    let expect = if pair {
                        Some((addr, (2 << bytes_log2) as u8))
                    } else {
                        Some((addr, (1 << bytes_log2) as u8))
                    };
                    if self.excl == expect {
                        let r = if pair {
                            let lo = self.reg(rt);
                            let hi = self.reg(rt2);
                            match self.write_mem(bus, addr, 1 << bytes_log2, lo, false) {
                                Ok(()) => self.write_mem(bus, addr + (1 << bytes_log2), 1 << bytes_log2, hi, false),
                                Err(e) => Err(e),
                            }
                        } else {
                            let v = self.reg(rt);
                            self.write_mem(bus, addr, 1 << bytes_log2, v, false)
                        };
                        match r {
                            Ok(()) => {
                                self.excl = None;
                                self.set_reg32(rs, 0);
                                Ok(StepResult::Executed)
                            }
                            Err(MemErr::ExceptionTaken) => Ok(StepResult::Executed),
                            Err(MemErr::Engine(e)) => Err(e),
                        }
                    } else {
                        self.set_reg32(rs, 1);
                        Ok(StepResult::Executed)
                    }
                }
            }
            LoadAcquire { size, load, rn, rt } => {
                let addr = self.reg_sp(rn);
                if load {
                    self.do_load(bus, addr, size, LoadForm::Zero, rt, false)
                } else {
                    let v = self.reg(rt);
                    self.do_store(bus, addr, size, v, false)
                }
            }
            Cas { size, rs, rn, rt } => {
                let addr = self.reg_sp(rn);
                let bytes = 1u8 << size;
                let cur = match self.read_mem(bus, addr, bytes, false) {
                    Ok(v) => v,
                    Err(MemErr::ExceptionTaken) => return Ok(StepResult::Executed),
                    Err(MemErr::Engine(e)) => return Err(e),
                };
                let expect = self.reg(rs) & ((1u64 << (bytes * 8)) - 1);
                if cur == expect {
                    let v = self.reg(rt);
                    match self.write_mem(bus, addr, bytes, v, false) {
                        Ok(()) => {}
                        Err(MemErr::ExceptionTaken) => return Ok(StepResult::Executed),
                        Err(MemErr::Engine(e)) => return Err(e),
                    }
                }
                if size == 3 {
                    self.set_reg(rs, cur);
                } else {
                    self.set_reg32(rs, cur);
                }
                Ok(StepResult::Executed)
            }
            _ => Err(GomaError::Unimplemented("ARM64: ldst 振り分け漏れ")),
        }
    }

    /// 例外が取られた直後かどうか（書き戻し抑止の判定に使う）。
    /// 例外を取ると pc はベクタを指すため、次の命令アドレスと異なる。
    fn exception_taken(&self) -> bool {
        self.pc != self.cur_pc + 4
    }
}
