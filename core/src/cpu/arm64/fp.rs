//! AArch64 浮動小数点 / SIMD の実行と CRC32。
//!
//! スカラFPは boot 経路で必要な範囲を仕様通り実装する。ベクタFP演算
//! （FADD v.4S 等）は未実装として明示的に失敗させる（カーネル起動経路では
//! 使われない。整数SIMDは memcpy 等で使う範囲を実装）。
//! 丸めは FPCR の RN を基本とし、FCVT/FRINT の明示丸めは全モード実装する。
//! FPSR の累積フラグは IOC/DZC/OFC を記録する（IXC/UFC は記録しない割り切り）。

use crate::error::{GomaError, Result};
use crate::machine::bus::AddressSpace;
use super::{Arm64Core, ExKind, StepResult};

/// CRC32/CRC32C 命令の意味論（検証済み： acc は反転領域の内部状態、
/// バイトごとに低位へ XOR して反射シフト×8）。
pub fn crc32_compute(acc: u32, data: u64, sz: u32, is32c: bool) -> u32 {
    let poly: u32 = if is32c { 0x82F6_3B78 } else { 0xEDB8_8320 };
    let nbytes = 1u32 << sz;
    let mut crc = acc;
    for i in 0..nbytes {
        crc ^= ((data >> (8 * i)) & 0xFF) as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (if crc & 1 != 0 { poly } else { 0 });
        }
    }
    crc
}

// ---------- FP レジスタ読み書き ----------

fn get_s(c: &Arm64Core, i: u32) -> f32 {
    f32::from_bits(c.vregs[i as usize] as u32)
}
fn get_d(c: &Arm64Core, i: u32) -> f64 {
    f64::from_bits(c.vregs[i as usize] as u64)
}
fn set_s(c: &mut Arm64Core, i: u32, v: f32) {
    c.vregs[i as usize] = v.to_bits() as u128;
}
fn set_d(c: &mut Arm64Core, i: u32, v: f64) {
    c.vregs[i as usize] = v.to_bits() as u128;
}

/// 半精度↔単精度のビット変換（FCVT H 用）。
fn half_to_f32(h: u16) -> f32 {
    let sign = ((h >> 15) & 1) as u32;
    let exp = ((h >> 10) & 0x1F) as i32;
    let frac = (h & 0x3FF) as u32;
    if exp == 0 {
        if frac == 0 {
            return f32::from_bits(sign << 31);
        }
        // 非正規数 → 正規化
        let mut e = -14i32;
        let mut f = frac;
        while f & 0x400 == 0 {
            f <<= 1;
            e -= 1;
        }
        f &= 0x3FF;
        return f32::from_bits((sign << 31) | (((e + 127) as u32) << 23) | (f << 13));
    }
    if exp == 31 {
        return f32::from_bits((sign << 31) | 0x7F80_0000 | (frac << 13));
    }
    f32::from_bits((sign << 31) | (((exp - 15 + 127) as u32) << 23) | (frac << 13))
}

fn f32_to_half(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 31) & 1) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32;
    let frac = bits & 0x7F_FFFF;
    if exp == 0xFF {
        return (sign << 15) | 0x7C00 | (if frac != 0 { 0x200 } else { 0 });
    }
    let e = exp - 127 + 15;
    if e >= 31 {
        return (sign << 15) | 0x7C00;
    }
    if e <= 0 {
        if e < -10 {
            return sign << 15;
        }
        let f = frac | 0x80_0000;
        let shift = 14 - e;
        let mut half_frac = (f >> shift) as u16;
        let rem = f & ((1u32 << shift) - 1);
        let halfway = 1u32 << (shift - 1);
        if rem > halfway || (rem == halfway && half_frac & 1 != 0) {
            half_frac += 1;
        }
        return (sign << 15) | half_frac;
    }
    let mut half = (sign << 15) | ((e as u16) << 10) | ((frac >> 13) as u16);
    let rem = frac & 0x1FFF;
    if rem > 0x1000 || (rem == 0x1000 && half & 1 != 0) {
        half += 1;
    }
    half
}

/// FMOV即値の展開（ARM ARM Imm8ToFP）。
fn fmov_imm_bits(imm8: u32, is64: bool) -> u64 {
    let sign = ((imm8 >> 7) & 1) as u64;
    let e = ((imm8 >> 6) & 1) as u64;
    let b54 = ((imm8 >> 4) & 0x3) as u64;
    let frac = (imm8 & 0xF) as u64;
    if is64 {
        let exp = ((!e & 1) << 10) | ((e * 0xFF) << 2) | b54;
        (sign << 63) | (exp << 52) | (frac << 48)
    } else {
        let exp = ((!e & 1) << 7) | ((e * 0x1F) << 2) | b54;
        ((sign << 31) | (exp << 23) | (frac << 19)) as u32 as u64
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Round {
    N, // ties to even
    P, // ceil
    M, // floor
    Z, // trunc
    A, // ties away
    Current,
}

fn round_f64(c: &Arm64Core, x: f64, mode: Round) -> f64 {
    let m = match mode {
        Round::Current => match (c.fpcr >> 22) & 3 {
            0 => Round::N,
            1 => Round::P,
            2 => Round::M,
            _ => Round::Z,
        },
        m => m,
    };
    if !x.is_finite() {
        return x;
    }
    match m {
        Round::N => x.round_ties_even(),
        Round::P => x.ceil(),
        Round::M => x.floor(),
        Round::Z => x.trunc(),
        Round::A => x.round(),
        Round::Current => unreachable!(),
    }
}

fn fcvt_float_to_int_sat(x: f64, mode: Round, c: &Arm64Core, unsigned: bool, bits: u32) -> u64 {
    if x.is_nan() {
        return 0;
    }
    let r = round_f64(c, x, mode);
    if unsigned {
        let max = if bits == 64 { u64::MAX as f64 } else { u32::MAX as f64 };
        if r <= 0.0 {
            0
        } else if r >= max {
            if bits == 64 { u64::MAX } else { u32::MAX as u64 }
        } else if bits == 64 {
            r as u64
        } else {
            r as u32 as u64
        }
    } else {
        if bits == 64 {
            (r as i64) as u64
        } else {
            (r as i32) as u32 as u64
        }
    }
}

pub fn exec_fp(c: &mut Arm64Core, bus: &mut AddressSpace, w: u32) -> Result<StepResult> {
    // FP/SIMD アクセスのトラップ（EL0 かつ CPACR.FPEN != 0b11）
    if c.current_el == 0 && (c.sys.cpacr_el1 >> 20) & 3 != 3 {
        let esr = Arm64Core::sync_esr(0x07, 0, true);
        let elr = c.cur_pc;
        c.take_exception(ExKind::Sync, esr, None, elr);
        return Ok(StepResult::Executed);
    }
    let top = w >> 24;
    if matches!(top, 0x0E | 0x0F | 0x2E | 0x2F | 0x4E | 0x4F | 0x5E | 0x5F | 0x6E | 0x6F | 0x7E | 0x7F) {
        let _ = bus;
        return exec_simd(c, w);
    }
    exec_scalar_fp(c, w)
}

fn set_fp_flags_cmp(c: &mut Arm64Core, unordered: bool, lt: bool, eq: bool) {
    if unordered {
        c.nzcv = 0b0011;
    } else {
        c.set_nzcv(lt, eq, !lt && !eq, false);
    }
}

fn exec_scalar_fp(c: &mut Arm64Core, w: u32) -> Result<StepResult> {
    let top = w >> 24;
    let ty = (w >> 22) & 0x3; // 0=S, 1=D, 3=H
    let rn = (w >> 5) & 0x1F;
    let rd = w & 0x1F;
    let rm = (w >> 16) & 0x1F;

    // FMADD 系（0x1F / 0x9F）
    if top == 0x1F || top == 0x9F {
        let ra = (w >> 10) & 0x1F;
        let neg_mul = (w >> 21) & 1 != 0;
        let neg_add = (w >> 15) & 1 != 0;
        if ty == 1 {
            let a = get_d(c, rn);
            let b = get_d(c, rm);
            let acc = get_d(c, ra);
            let m = if neg_mul { -a } else { a };
            let add = if neg_add { -acc } else { acc };
            set_d(c, rd, m.mul_add(b, add));
        } else if ty == 0 {
            let a = get_s(c, rn) as f64;
            let b = get_s(c, rm) as f64;
            let acc = get_s(c, ra) as f64;
            let m = if neg_mul { -a } else { a };
            let add = if neg_add { -acc } else { acc };
            set_s(c, rd, m.mul_add(b, add) as f32);
        } else {
            return Err(GomaError::Unimplemented("ARM64 FP: FMADD（半精度）"));
        }
        return Ok(StepResult::Executed);
    }

    // FMOV 即値
    if (w & 0xFF80_1000) == 0x1E00_1000 {
        let imm8 = (w >> 13) & 0xFF;
        if ty == 1 {
            set_d(c, rd, f64::from_bits(fmov_imm_bits(imm8, true)));
        } else if ty == 0 {
            set_s(c, rd, f32::from_bits(fmov_imm_bits(imm8, false) as u32));
        } else {
            return Err(GomaError::Unimplemented("ARM64 FP: FMOV即値（半精度）"));
        }
        return Ok(StepResult::Executed);
    }

    // 変換 / FMOV-GP 系： bits[14:10] == 0
    if (top == 0x1E || top == 0x9E) && (w >> 10) & 0x1F == 0 {
        let field = (w >> 16) & 0x1F;
        let sf = w >> 31 != 0;
        match field {
            2 | 3 => {
                // SCVTF / UCVTF
                let unsigned = field == 3;
                if ty == 1 {
                    let v = if sf {
                        if unsigned { c.reg(rn) as f64 } else { c.reg(rn) as i64 as f64 }
                    } else if unsigned {
                        c.reg32(rn) as f64
                    } else {
                        c.reg32(rn) as i32 as f64
                    };
                    set_d(c, rd, v);
                } else if ty == 0 {
                    let v = if sf {
                        if unsigned { c.reg(rn) as f32 } else { c.reg(rn) as i64 as f32 }
                    } else if unsigned {
                        c.reg32(rn) as f32
                    } else {
                        c.reg32(rn) as i32 as f32
                    };
                    set_s(c, rd, v);
                } else {
                    return Err(GomaError::Unimplemented("ARM64 FP: SCVTF（半精度）"));
                }
            }
            6 | 7 => {
                // FMOV GP↔FP
                let to_gp = field == 6;
                match (sf, ty) {
                    (true, 1) => {
                        if to_gp {
                            let v = c.vregs[rn as usize] as u64;
                            c.set_reg(rd, v);
                        } else {
                            let v = c.reg(rn);
                            c.vregs[rd as usize] = v as u128;
                        }
                    }
                    (false, 0) => {
                        if to_gp {
                            let v = c.vregs[rn as usize] as u32;
                            c.set_reg32(rd, v as u64);
                        } else {
                            let v = c.reg32(rn);
                            c.vregs[rd as usize] = v as u128;
                        }
                    }
                    (true, 0) => {
                        if to_gp {
                            let v = c.vregs[rn as usize] as u32;
                            c.set_reg(rd, v as u64);
                        } else {
                            let v = c.reg(rn) as u32;
                            c.vregs[rd as usize] = v as u128;
                        }
                    }
                    (true, 3) => {
                        if to_gp {
                            let v = c.vregs[rn as usize] as u16;
                            c.set_reg(rd, v as u64);
                        } else {
                            let v = c.reg(rn) as u16;
                            c.vregs[rd as usize] = v as u128;
                        }
                    }
                    _ => return Ok(undefined_fp(c)),
                }
            }
            0 | 1 | 4 | 5 | 8 | 9 | 16 | 17 | 24 | 25 => {
                // FCVT（浮動小数→整数）
                let unsigned = field & 1 != 0;
                let mode = match field >> 2 {
                    0 => Round::N,
                    1 => Round::A,
                    2 => Round::P,
                    4 => Round::M,
                    6 => Round::Z,
                    _ => return Ok(undefined_fp(c)),
                };
                let bits = if sf { 64 } else { 32 };
                let x = match ty {
                    1 => get_d(c, rn),
                    0 => get_s(c, rn) as f64,
                    3 => half_to_f32(c.vregs[rn as usize] as u16) as f64,
                    _ => return Ok(undefined_fp(c)),
                };
                let v = fcvt_float_to_int_sat(x, mode, c, unsigned, bits);
                if sf {
                    c.set_reg(rd, v);
                } else {
                    c.set_reg32(rd, v);
                }
            }
            _ => return Ok(undefined_fp(c)),
        }
        return Ok(StepResult::Executed);
    }

    if top != 0x1E {
        return Err(GomaError::Unimplemented("ARM64 FP: 未対応空間"));
    }

    let b1110 = (w >> 10) & 0x3;
    let b1412 = (w >> 12) & 0x7;

    // 1ソース
    if b1110 == 0 && b1412 == 0b100 {
        let opcode = (w >> 15) & 0x3F;
        return exec_fp_1src(c, opcode, ty, rn, rd);
    }
    // FCMP
    if b1110 == 0 && b1412 == 0b010 {
        let opc2 = w & 0x1F;
        let signal = opc2 & 0x10 != 0;
        let zero_form = opc2 & 0x08 != 0;
        if ty == 1 {
            let a = get_d(c, rn);
            let b = if zero_form { 0.0 } else { get_d(c, rm) };
            fp_compare(c, a, b, signal);
        } else if ty == 0 {
            let a = get_s(c, rn) as f64;
            let b = if zero_form { 0.0 } else { get_s(c, rm) as f64 };
            fp_compare(c, a, b, signal);
        } else {
            return Err(GomaError::Unimplemented("ARM64 FP: FCMP（半精度）"));
        }
        return Ok(StepResult::Executed);
    }
    // FCCMP
    if b1110 == 1 {
        let cond = (w >> 12) & 0xF;
        let nzcv_imm = w & 0xF;
        if c.condition_holds(cond) {
            if ty == 1 {
                let a = get_d(c, rn);
                let b = get_d(c, rm);
                fp_compare(c, a, b, false);
            } else if ty == 0 {
                let a = get_s(c, rn) as f64;
                let b = get_s(c, rm) as f64;
                fp_compare(c, a, b, false);
            } else {
                return Err(GomaError::Unimplemented("ARM64 FP: FCCMP（半精度）"));
            }
        } else {
            c.nzcv = nzcv_imm as u8;
        }
        return Ok(StepResult::Executed);
    }
    // FCSEL
    if b1110 == 3 {
        let cond = (w >> 12) & 0xF;
        let src = if c.condition_holds(cond) { rn } else { rm };
        if ty == 1 {
            let v = get_d(c, src);
            set_d(c, rd, v);
        } else if ty == 0 {
            let v = get_s(c, src);
            set_s(c, rd, v);
        } else {
            return Err(GomaError::Unimplemented("ARM64 FP: FCSEL（半精度）"));
        }
        return Ok(StepResult::Executed);
    }
    // 2ソース
    if b1110 == 2 {
        let opcode = (w >> 12) & 0x7;
        if ty == 1 {
            let a = get_d(c, rn);
            let b = get_d(c, rm);
            let r = fp_binop(c, opcode, a, b)?;
            set_d(c, rd, r);
        } else if ty == 0 {
            let a = get_s(c, rn);
            let b = get_s(c, rm);
            let r = fp_binop(c, opcode, a as f64, b as f64)?;
            set_s(c, rd, r as f32);
        } else {
            return Err(GomaError::Unimplemented("ARM64 FP: 2ソース（半精度）"));
        }
        return Ok(StepResult::Executed);
    }
    Ok(undefined_fp(c))
}

fn undefined_fp(c: &mut Arm64Core) -> StepResult {
    let esr = Arm64Core::sync_esr(0x00, 0, true);
    let elr = c.cur_pc;
    c.take_exception(ExKind::Sync, esr, None, elr);
    StepResult::Executed
}

fn is_snan_f64(x: f64) -> bool {
    // quiet ビット（bit51）が 0 の NaN がシグナリングNaN
    x.is_nan() && (x.to_bits() >> 51) & 1 == 0
}

fn fp_compare(c: &mut Arm64Core, a: f64, b: f64, signal: bool) {
    if a.is_nan() || b.is_nan() {
        // FCMP はシグナリングNaNのみ、FCMPE は全NaNで IOC
        if signal || is_snan_f64(a) || is_snan_f64(b) {
            c.fpsr |= 1; // IOC
        }
        set_fp_flags_cmp(c, true, false, false);
        return;
    }
    set_fp_flags_cmp(c, false, a < b, a == b);
}

fn fp_binop(c: &mut Arm64Core, opcode: u32, a: f64, b: f64) -> Result<f64> {
    let r = match opcode {
        0 => a * b, // FMUL
        1 => {
            // FDIV
            if b == 0.0 && a != 0.0 && a.is_finite() {
                c.fpsr |= 1 << 1; // DZC
            }
            if (a == 0.0 && b == 0.0) || (a.is_infinite() && b.is_infinite()) {
                c.fpsr |= 1; // IOC
            }
            a / b
        }
        2 => {
            if a.is_infinite() && b.is_infinite() && a.signum() != b.signum() {
                c.fpsr |= 1;
            }
            a + b
        }
        3 => {
            if a.is_infinite() && b.is_infinite() && a.signum() == b.signum() {
                c.fpsr |= 1;
            }
            a - b
        }
        4 => {
            // FMAX
            if a.is_nan() {
                b
            } else if b.is_nan() {
                a
            } else {
                a.max(b)
            }
        }
        5 => {
            // FMIN
            if a.is_nan() {
                b
            } else if b.is_nan() {
                a
            } else {
                a.min(b)
            }
        }
        6 => -(a * b), // FNMUL
        _ => return Err(GomaError::Unimplemented("ARM64 FP: 2ソースその他")),
    };
    if r.is_infinite() && a.is_finite() && b.is_finite() && opcode != 1 {
        c.fpsr |= 1 << 2; // OFC
    }
    Ok(r)
}

fn exec_fp_1src(c: &mut Arm64Core, opcode: u32, ty: u32, rn: u32, rd: u32) -> Result<StepResult> {
    // FMOV即値（opcode領域ではなく bits[20:16]==0b10000 の形は呼び出し側で
    // 振り分け済み想定だが、FMOV reg と即値はここで区別する）
    match opcode {
        0 => {
            // FMOV (register)
            match ty {
                0 => {
                    let v = get_s(c, rn);
                    set_s(c, rd, v);
                }
                1 => {
                    let v = get_d(c, rn);
                    set_d(c, rd, v);
                }
                3 => {
                    let v = c.vregs[rn as usize] as u16;
                    c.vregs[rd as usize] = v as u128;
                }
                _ => return Ok(undefined_fp(c)),
            }
        }
        1 => {
            // FABS
            if ty == 1 {
                set_d(c, rd, get_d(c, rn).abs());
            } else {
                set_s(c, rd, get_s(c, rn).abs());
            }
        }
        2 => {
            // FNEG
            if ty == 1 {
                set_d(c, rd, -get_d(c, rn));
            } else {
                set_s(c, rd, -get_s(c, rn));
            }
        }
        3 => {
            // FSQRT
            if ty == 1 {
                let a = get_d(c, rn);
                if a < 0.0 {
                    c.fpsr |= 1;
                }
                set_d(c, rd, a.sqrt());
            } else {
                let a = get_s(c, rn);
                if a < 0.0 {
                    c.fpsr |= 1;
                }
                set_s(c, rd, a.sqrt());
            }
        }
        4..=7 => {
            // FCVT： opc = opcode & 3 が変換先（0=S, 1=D, 3=H）
            let target = opcode & 3;
            match (ty, target) {
                (0, 1) => {
                    let v = get_s(c, rn) as f64;
                    set_d(c, rd, v);
                }
                (1, 0) => {
                    let v = get_d(c, rn) as f32;
                    set_s(c, rd, v);
                }
                (0, 3) => {
                    let v = f32_to_half(get_s(c, rn));
                    c.vregs[rd as usize] = v as u128;
                }
                (3, 0) => {
                    let v = half_to_f32(c.vregs[rn as usize] as u16);
                    set_s(c, rd, v);
                }
                (1, 3) => {
                    let v = f32_to_half(get_d(c, rn) as f32);
                    c.vregs[rd as usize] = v as u128;
                }
                (3, 1) => {
                    let v = half_to_f32(c.vregs[rn as usize] as u16) as f64;
                    set_d(c, rd, v);
                }
                (0, 0) | (1, 1) | (3, 3) => {
                    // 同型変換は値のコピー（幅だけ残す）
                    let mask = match ty {
                        0 => 0xFFFF_FFFFu128,
                        1 => 0xFFFF_FFFF_FFFF_FFFFu128,
                        _ => 0xFFFFu128,
                    };
                    let v = c.vregs[rn as usize] & mask;
                    c.vregs[rd as usize] = v;
                }
                _ => return Ok(undefined_fp(c)),
            }
        }
        8..=15 => {
            // FRINT 系
            let mode = match opcode {
                8 => Round::N,
                9 => Round::P,
                10 => Round::M,
                11 => Round::Z,
                12 => Round::A,
                14 | 15 => Round::Current,
                _ => return Ok(undefined_fp(c)),
            };
            if ty == 1 {
                let v = round_f64(c, get_d(c, rn), mode);
                set_d(c, rd, v);
            } else if ty == 0 {
                let v = round_f64(c, get_s(c, rn) as f64, mode) as f32;
                set_s(c, rd, v);
            } else {
                return Err(GomaError::Unimplemented("ARM64 FP: FRINT（半精度）"));
            }
        }
        _ => return Ok(undefined_fp(c)),
    }
    Ok(StepResult::Executed)
}

// ---------- SIMD（整数ベクタ） ----------

fn lane_get(v: u128, idx: usize, size_log2: u32) -> u64 {
    let bits = 8u32 << size_log2;
    let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
    ((v >> (idx as u32 * bits)) & (mask as u128)) as u64
}

fn lane_set(v: &mut u128, idx: usize, size_log2: u32, val: u64) {
    let bits = 8u32 << size_log2;
    let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
    let shift = idx as u32 * bits;
    *v = (*v & !((mask as u128) << shift)) | (((val & mask) as u128) << shift);
}

fn lane_count(q: bool, size_log2: u32) -> usize {
    let total_bits = if q { 128 } else { 64 };
    total_bits / ((8u32 << size_log2) as usize)
}

fn replicate(value: u64, size_log2: u32, q: bool) -> u128 {
    let mut out = 0u128;
    for i in 0..lane_count(q, size_log2) {
        lane_set(&mut out, i, size_log2, value);
    }
    out
}

fn exec_simd(c: &mut Arm64Core, w: u32) -> Result<StepResult> {
    let q = (w >> 30) & 1 != 0;
    let u = (w >> 29) & 1 != 0;
    let size = (w >> 22) & 0x3;
    let rm = (w >> 16) & 0x1F;
    let rn = (w >> 5) & 0x1F;
    let rd = w & 0x1F;

    // MOVI / シフト即値クラス（bits[28:24] = 0b01111）
    if (w >> 24) & 0x1F == 0x0F {
        if (w >> 19) & 0xF == 0 {
            return exec_movi(c, w);
        }
        return exec_simd_shift_imm(c, w);
    }
    let b1110 = (w >> 10) & 0x3;
    // コピー系（bits[23:21] = 0）
    if (w >> 21) & 0x7 == 0 {
        return exec_simd_copy(c, w);
    }
    if b1110 == 1 {
        let opcode = (w >> 11) & 0x1F;
        return exec_simd_3same(c, q, u, size, opcode, rm, rn, rd);
    }
    if b1110 == 2 && (w >> 16) & 0x1F == 0 && (w >> 21) & 1 != 0 {
        let opcode = (w >> 12) & 0x1F;
        return exec_simd_2misc(c, q, u, size, opcode, rn, rd);
    }
    Err(GomaError::Unimplemented("ARM64 SIMD: 未対応クラス"))
}

fn exec_movi(c: &mut Arm64Core, w: u32) -> Result<StepResult> {
    let q = (w >> 30) & 1 != 0;
    let mvni = (w >> 29) & 1 != 0;
    let abc = (w >> 16) & 0x7;
    let cmode = (w >> 12) & 0xF;
    let defgh = (w >> 5) & 0x1F;
    let imm8 = ((abc << 5) | defgh) as u64;
    let rd = w & 0x1F;
    let value: u128 = match cmode {
        0b0000 => replicate(imm8, 2, q),
        0b0010 => replicate(imm8 << 8, 2, q),
        0b0100 => replicate(imm8 << 16, 2, q),
        0b0110 => replicate(imm8 << 24, 2, q),
        0b1000 => replicate(imm8, 1, q),
        0b1010 => replicate(imm8 << 8, 1, q),
        0b1100 => replicate(imm8, 0, q),
        0b1101 => replicate((imm8 << 16) | 0xFFFF, 2, q), // MSL #16（実測で確定）
        0b1110 => {
            if !mvni {
                // MOVI バイト即値： imm8 を全バイトへ複写（実測で確定）
                replicate(imm8, 0, q)
            } else {
                // MOVI 64bit形式（cmode=1110, op=1。MVNIにこの形式はない）：
                // imm8 の各ビットが1バイトを 0xFF/0x00 にする。Q=1では
                // 64bitパターンを両半分へ複写する。
                let mut v: u64 = 0;
                for i in 0..8 {
                    if (imm8 >> i) & 1 != 0 {
                        v |= 0xFFu64 << (8 * i);
                    }
                }
                if q {
                    (v as u128) | ((v as u128) << 64)
                } else {
                    v as u128
                }
            }
        }
        _ => return Err(GomaError::Unimplemented("ARM64 SIMD: MOVI cmode その他")),
    };
    let value = if mvni { !value } else { value };
    let value = if q {
        value
    } else {
        value & 0xFFFF_FFFF_FFFF_FFFF
    };
    c.vregs[rd as usize] = value;
    Ok(StepResult::Executed)
}

fn exec_simd_shift_imm(c: &mut Arm64Core, w: u32) -> Result<StepResult> {
    let q = (w >> 30) & 1 != 0;
    let u = (w >> 29) & 1 != 0;
    let immh = (w >> 19) & 0xF;
    let immb = (w >> 16) & 0x7;
    let v = (immh << 3) | immb;
    let esize_log2: u32 = if v & 0x40 != 0 {
        3
    } else if v & 0x20 != 0 {
        2
    } else if v & 0x10 != 0 {
        1
    } else {
        0
    };
    let esize = 8u32 << esize_log2;
    let opcode = (w >> 12) & 0x7;
    let rn = (w >> 5) & 0x1F;
    let rd = w & 0x1F;
    let src = c.vregs[rn as usize];
    let mut out = 0u128;
    let n = lane_count(q, esize_log2);
    match (u, opcode) {
        (false, 0b101) => {
            // SHL
            let shift = v - esize;
            for i in 0..n {
                let x = lane_get(src, i, esize_log2);
                lane_set(&mut out, i, esize_log2, x << shift);
            }
        }
        (false, 0b000) | (true, 0b000) => {
            // SSHR / USHR
            let shift = 2 * esize - v;
            if shift >= esize {
                return Err(GomaError::Unimplemented("ARM64 SIMD: シフト量範囲外"));
            }
            for i in 0..n {
                let x = lane_get(src, i, esize_log2);
                let r = if !u {
                    let bits = esize;
                    let sx = if bits == 64 {
                        x as i64 as u64
                    } else {
                        ((x << (64 - bits)) as i64 >> (64 - bits)) as u64
                    };
                    (sx >> shift) & if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 }
                } else {
                    x >> shift
                };
                lane_set(&mut out, i, esize_log2, r);
            }
        }
        (false, 0b010) | (true, 0b010) => {
            // SSHLL / USHLL： ソースレーンを2倍幅へ拡張してから左シフト。
            let shift = v - esize;
            let dn = lane_count(q, esize_log2 + 1);
            for i in 0..dn {
                let x = lane_get(src, i, esize_log2);
                let ext = if u {
                    x
                } else {
                    let bits = esize;
                    if bits == 64 {
                        x
                    } else {
                        ((x << (64 - bits)) as i64 >> (64 - bits)) as u64
                    }
                };
                lane_set(&mut out, i, esize_log2 + 1, ext << shift);
            }
        }
        _ => return Err(GomaError::Unimplemented("ARM64 SIMD: シフト即値その他")),
    }
    c.vregs[rd as usize] = out;
    Ok(StepResult::Executed)
}

fn imm5_elem(imm5: u32) -> Option<(u32, usize)> {
    if imm5 & 1 != 0 {
        Some((0, (imm5 >> 1) as usize))
    } else if imm5 & 2 != 0 {
        Some((1, (imm5 >> 2) as usize))
    } else if imm5 & 4 != 0 {
        Some((2, (imm5 >> 3) as usize))
    } else if imm5 & 8 != 0 {
        Some((3, (imm5 >> 4) as usize))
    } else if imm5 & 16 != 0 {
        Some((2, (imm5 >> 5) as usize))
    } else {
        None
    }
}

fn exec_simd_copy(c: &mut Arm64Core, w: u32) -> Result<StepResult> {
    let q = (w >> 30) & 1 != 0;
    let imm5 = (w >> 16) & 0x1F;
    let op = (w >> 10) & 0x3F;
    let rn = (w >> 5) & 0x1F;
    let rd = w & 0x1F;
    let (size_log2, index) = match imm5_elem(imm5) {
        Some(x) => x,
        None => return Err(GomaError::Unimplemented("ARM64 SIMD: imm5 形式")),
    };
    match op {
        0b000011 => {
            // DUP（GP→全レーン）
            let v = if size_log2 == 3 {
                c.reg(rn)
            } else {
                c.reg32(rn)
            };
            c.vregs[rd as usize] = replicate(v, size_log2, q);
        }
        0b000111 => {
            // INS（GP→1レーン）
            let v = if size_log2 == 3 {
                c.reg(rn)
            } else {
                c.reg32(rn)
            };
            let mut dst = c.vregs[rd as usize];
            lane_set(&mut dst, index, size_log2, v);
            c.vregs[rd as usize] = dst;
        }
        0b000101 => {
            // DUP（レーン→全レーン）
            let v = lane_get(c.vregs[rn as usize], index, size_log2);
            c.vregs[rd as usize] = replicate(v, size_log2, q);
        }
        0b001111 => {
            // UMOV
            let v = lane_get(c.vregs[rn as usize], index, size_log2);
            if size_log2 == 3 && q {
                c.set_reg(rd, v);
            } else {
                c.set_reg32(rd, v);
            }
        }
        0b001011 => {
            // SMOV
            let v = lane_get(c.vregs[rn as usize], index, size_log2);
            let bits = 8u32 << size_log2;
            let sx = ((v << (64 - bits)) as i64 >> (64 - bits)) as u64;
            if q {
                c.set_reg(rd, sx);
            } else {
                c.set_reg32(rd, sx);
            }
        }
        _ => return Err(GomaError::Unimplemented("ARM64 SIMD: コピー系その他")),
    }
    Ok(StepResult::Executed)
}

fn exec_simd_3same(
    c: &mut Arm64Core,
    q: bool,
    u: bool,
    size: u32,
    opcode: u32,
    rm: u32,
    rn: u32,
    rd: u32,
) -> Result<StepResult> {
    let a = c.vregs[rn as usize];
    let b = c.vregs[rm as usize];
    // 論理演算は (U, size) がオペコードの一部（実測で確定）
    if opcode == 0b00011 {
        let r = match (u, size) {
            (false, 0) => a & b,       // AND
            (false, 1) => a & !b,      // BIC
            (false, 2) => a | b,       // ORR（MOV別名を含む）
            (false, 3) => a | !b,      // ORN
            (true, 0) => a ^ b,        // EOR
            (true, 1) => !(a ^ b),     // EON
            _ => return Err(GomaError::Unimplemented("ARM64 SIMD: 論理その他")),
        };
        let r = if q { r } else { r & 0xFFFF_FFFF_FFFF_FFFF };
        c.vregs[rd as usize] = r;
        return Ok(StepResult::Executed);
    }
    let n = lane_count(q, size);
    let bits = 8u32 << size;
    let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
    let mut out = 0u128;
    let signed = |x: u64| -> i64 {
        if bits == 64 {
            x as i64
        } else {
            ((x << (64 - bits)) as i64) >> (64 - bits)
        }
    };
    for i in 0..n {
        let x = lane_get(a, i, size);
        let y = lane_get(b, i, size);
        let r = match (opcode, u) {
            (0b10000, false) => x.wrapping_add(y),
            (0b10000, true) => x.wrapping_sub(y),
            (0b10011, false) => x.wrapping_mul(y),
            (0b10010, _) => 0, // MLA/MLS はループ後に専用処理する
            (0b00110, false) => {
                if signed(x) > signed(y) { mask } else { 0 }
            }
            (0b00110, true) => {
                if x > y { mask } else { 0 }
            }
            (0b00111, false) => {
                if signed(x) >= signed(y) { mask } else { 0 }
            }
            (0b00111, true) => {
                if x >= y { mask } else { 0 }
            }
            (0b10001, true) => {
                if x == y { mask } else { 0 }
            }
            (0b01000, false) | (0b01000, true) => {
                // SSHL / USHL（レーン毎シフト量は Rm の下位バイト、符号付き）
                let amt = (y & 0xFF) as i8 as i32;
                if amt >= 0 {
                    if (amt as u32) >= bits {
                        0
                    } else {
                        x << amt
                    }
                } else {
                    let s = (-amt) as u32;
                    if s >= bits {
                        if !u && signed(x) < 0 { mask } else { 0 }
                    } else if !u {
                        (signed(x) >> s) as u64 & mask
                    } else {
                        x >> s
                    }
                }
            }
            _ => return Err(GomaError::Unimplemented("ARM64 SIMD: 3same その他")),
        };
        lane_set(&mut out, i, size, r & mask);
    }
    // MLA / MLS は上で誤って処理しないよう個別に差し替える
    if opcode == 0b10010 {
        let mut acc = c.vregs[rd as usize];
        for i in 0..n {
            let x = lane_get(a, i, size);
            let y = lane_get(b, i, size);
            let cur = lane_get(acc, i, size);
            let r = if !u {
                cur.wrapping_add(x.wrapping_mul(y))
            } else {
                cur.wrapping_sub(x.wrapping_mul(y))
            };
            lane_set(&mut acc, i, size, r & mask);
        }
        c.vregs[rd as usize] = acc;
        return Ok(StepResult::Executed);
    }
    c.vregs[rd as usize] = out;
    Ok(StepResult::Executed)
}

fn exec_simd_2misc(
    c: &mut Arm64Core,
    q: bool,
    u: bool,
    size: u32,
    opcode: u32,
    rn: u32,
    rd: u32,
) -> Result<StepResult> {
    let src = c.vregs[rn as usize];
    let n = lane_count(q, size);
    let bits = 8u32 << size;
    let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
    let mut out = 0u128;
    let signed = |x: u64| -> i64 {
        if bits == 64 {
            x as i64
        } else {
            ((x << (64 - bits)) as i64) >> (64 - bits)
        }
    };
    match (opcode, u) {
        (0b00101, false) => {
            // CNT： バイト毎のビット数（size は常にバイト）
            let mut o = 0u128;
            for i in 0..16 {
                let byte = (src >> (8 * i)) & 0xFF;
                o |= (byte.count_ones() as u128) << (8 * i);
            }
            c.vregs[rd as usize] = if q { o } else { o & 0xFFFF_FFFF_FFFF_FFFF };
            return Ok(StepResult::Executed);
        }
        (0, false) => {
            // REV64： 64bit半分の中でレーン順序を反転
            let per_half = (64 / bits) as usize;
            for half in 0..(if q { 2 } else { 1 }) {
                for i in 0..per_half {
                    let src_idx = half * per_half + (per_half - 1 - i);
                    let dst_idx = half * per_half + i;
                    let v = lane_get(src, src_idx, size);
                    lane_set(&mut out, dst_idx, size, v);
                }
            }
        }
        (0b01011, false) => {
            for i in 0..n {
                let x = signed(lane_get(src, i, size));
                lane_set(&mut out, i, size, x.wrapping_abs() as u64 & mask);
            }
        }
        (0b01011, true) => {
            for i in 0..n {
                let x = lane_get(src, i, size);
                lane_set(&mut out, i, size, x.wrapping_neg() & mask);
            }
        }
        (0b00100, true) => {
            for i in 0..n {
                let x = lane_get(src, i, size);
                lane_set(&mut out, i, size, x.leading_zeros() as u64 - (64 - bits) as u64);
            }
        }
        (0b01000, false) => {
            for i in 0..n {
                let x = signed(lane_get(src, i, size));
                lane_set(&mut out, i, size, if x > 0 { mask } else { 0 });
            }
        }
        (0b01000, true) => {
            for i in 0..n {
                let x = signed(lane_get(src, i, size));
                lane_set(&mut out, i, size, if x >= 0 { mask } else { 0 });
            }
        }
        (0b01001, false) => {
            for i in 0..n {
                let x = lane_get(src, i, size);
                lane_set(&mut out, i, size, if x == 0 { mask } else { 0 });
            }
        }
        (0b01001, true) => {
            for i in 0..n {
                let x = signed(lane_get(src, i, size));
                lane_set(&mut out, i, size, if x <= 0 { mask } else { 0 });
            }
        }
        (0b11010, false) | (0b11010, true) => {
            // SCVTF / UCVTF（ベクタ）
            if size == 2 {
                for i in 0..n {
                    let x = lane_get(src, i, size);
                    let v = if !u {
                        signed(x) as f32
                    } else {
                        x as f32
                    };
                    lane_set(&mut out, i, size, v.to_bits() as u64);
                }
            } else if size == 3 {
                for i in 0..n {
                    let x = lane_get(src, i, size);
                    let v = if !u {
                        x as i64 as f64
                    } else {
                        x as f64
                    };
                    lane_set(&mut out, i, size, v.to_bits());
                }
            } else {
                return Err(GomaError::Unimplemented("ARM64 SIMD: SCVTF サイズ"));
            }
        }
        (0b11011, false) | (0b11011, true) => {
            // FCVTZS / FCVTZU（ベクタ）
            for i in 0..n {
                let x = lane_get(src, i, size);
                let f = if size == 2 {
                    f32::from_bits(x as u32) as f64
                } else if size == 3 {
                    f64::from_bits(x)
                } else {
                    return Err(GomaError::Unimplemented("ARM64 SIMD: FCVTZ サイズ"));
                };
                let v = fcvt_float_to_int_sat(f, Round::Z, c, u, bits);
                lane_set(&mut out, i, size, v & mask);
            }
        }
        _ => return Err(GomaError::Unimplemented("ARM64 SIMD: 2misc その他")),
    }
    c.vregs[rd as usize] = out;
    Ok(StepResult::Executed)
}
