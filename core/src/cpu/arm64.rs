//! ARM64コア（主コア、設計書 §5.2）。
//!
//! 対象： AArch64、EL0/EL1、ステージ1 MMU（4KBグラニュール、48bit VA）、
//! GICv3相当（`gic` モジュール）、ARM generic timer、Linuxブートプロトコル。
//!
//! 規律（設計書 §9）： 未実装の命令・レジスタは `GomaError::Unimplemented` で
//! 明示的に失敗させる。IDレジスタの値は QEMU の Cortex-A72 プロファイルを
//! 基準にしつつ、本コアが実装しない拡張（LSE/PAC/BTI/MTE/SVE/暗号拡張）は
//! 「存在しない」と報告する（存在すると報告した機能は実装するのが仕様準拠）。
//!
//! 文書化した簡略化：
//! - キャッシュは存在しないモデル（CTR/CLIDR/CCSIDR は A72 の形状を報告し、
//!   DC/IC の保守命令は ZVA の実ゼロ化を除き no-op。これはキャッシュが無い
//!   実装では仕様上正しい振る舞い）。
//! - PMU はレジスタファイルのみ（イベント計数はしない。DTにPMUノードが
//!   無い構成ではカーネルはPMUを初期化しない）。
//! - WFI はタイマ満期まで仮想サイクルを早送りする（アイドルループで
//!   WFIを繰り返すのと意味論的に等価であり、サイクル会計を一致させるため
//!   早送り分を実行命令数にも数える）。

pub mod gic;
pub mod jit;
mod decode;
mod fp;
mod mmu;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::error::{GomaError, Result};
use crate::machine::bus::AddressSpace;
use gic::{GicV3, SharedGic};
use super::{CoreKind, CpuCore, SliceOutcome};

pub use decode::{decode_bitmask, Decoded};
pub use mmu::{Perm, TlbEntry};

/// CNTFRQ_EL0 の公称値（100MHz）。仮想時間は命令数由来であり、
/// この値はゲストの遅延計算の分母としてのみ使われる。
pub const CNTFRQ_HZ: u64 = 100_000_000;

/// EL1のシステムレジスタファイル。スナップショット対象。
#[derive(Clone)]
pub struct SysRegs {
    pub sctlr_el1: u64,
    pub tcr_el1: u64,
    pub ttbr0_el1: u64,
    pub ttbr1_el1: u64,
    pub mair_el1: u64,
    pub amair_el1: u64,
    pub vbar_el1: u64,
    pub esr_el1: u64,
    pub far_el1: u64,
    pub elr_el1: u64,
    pub spsr_el1: u64,
    pub sp_el0: u64,
    pub sp_el1: u64,
    pub tpidr_el0: u64,
    pub tpidr_el1: u64,
    pub tpidrro_el0: u64,
    pub contextidr_el1: u64,
    pub cpacr_el1: u64,
    pub afsr0_el1: u64,
    pub afsr1_el1: u64,
    pub par_el1: u64,
    pub cntkctl_el1: u64,
    pub cntfrq_el0: u64,
    pub cntp_ctl: u64,
    pub cntp_cval: u64,
    pub cntv_ctl: u64,
    pub cntv_cval: u64,
    pub cntvoff: u64,
    pub mdscr_el1: u64,
    pub oslar_el1: u64,
    pub osdlr_el1: u64,
    pub csselr_el1: u64,
    pub pmcr_el0: u64,
    pub pmcntenset: u64,
    pub pmintenset: u64,
    pub pmuserenr: u64,
    pub pmovs: u64,
    pub pmselr: u64,
    pub pmxevtyper: u64,
    pub pmxevcntr: u64,
    pub dbgbcr: [u64; 16],
    pub dbgbvr: [u64; 16],
    pub dbgwcr: [u64; 16],
    pub dbgwvr: [u64; 16],
}

impl SysRegs {
    fn reset() -> Self {
        SysRegs {
            sctlr_el1: 0x00C5_0838, // QEMU Cortex-A72 のリセット値
            tcr_el1: 0,
            ttbr0_el1: 0,
            ttbr1_el1: 0,
            mair_el1: 0,
            amair_el1: 0,
            vbar_el1: 0,
            esr_el1: 0,
            far_el1: 0,
            elr_el1: 0,
            spsr_el1: 0,
            sp_el0: 0,
            sp_el1: 0,
            tpidr_el0: 0,
            tpidr_el1: 0,
            tpidrro_el0: 0,
            contextidr_el1: 0,
            cpacr_el1: 0,
            afsr0_el1: 0,
            afsr1_el1: 0,
            par_el1: 0,
            cntkctl_el1: 0,
            cntfrq_el0: CNTFRQ_HZ,
            cntp_ctl: 0,
            cntp_cval: 0,
            cntv_ctl: 0,
            cntv_cval: 0,
            cntvoff: 0,
            mdscr_el1: 0,
            oslar_el1: 0,
            osdlr_el1: 0,
            csselr_el1: 0,
            pmcr_el0: 0x4102_3000, // QEMU A72 の PMCR リセット値（ID部）
            pmcntenset: 0,
            pmintenset: 0,
            pmuserenr: 0,
            pmovs: 0,
            pmselr: 0,
            pmxevtyper: 0,
            pmxevcntr: 0,
            dbgbcr: [0; 16],
            dbgbvr: [0; 16],
            dbgwcr: [0; 16],
            dbgwvr: [0; 16],
        }
    }
}

/// 例外の種類（ベクタオフセットの選択に使う）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExKind {
    Sync,
    Irq,
    Fiq,
    SError,
}

/// 命令ステップの内部結果。
pub enum StepResult {
    /// 1命令を実行した
    Executed,
    /// PSCI SYSTEM_OFF 等で停止した
    Halted,
    /// WFIで割り込み待ち（タイマ未武装）
    Waiting,
    /// WFIの早送りで `n` サイクル進んだ（WFI自体の1を含む）
    Advanced(u64),
}

/// プロファイル計測データ（設計書 §4.5 トレース／§8 速度戦略の実測用）。
/// すべて観測専用であり、実行結果には影響しない。
pub struct ProfData {
    /// 実行した命令の総数（フェッチフォルトで例外を取った分を含む）
    pub total: u64,
    /// 命令クラス別カウント（`prof_class` の添字）
    pub class_counts: [u64; 8],
    /// Decoded バリアント別カウント（`prof_variant` の添字）
    pub variant_counts: [u64; 40],
    /// 基本ブロック統計： 開始PC → [実行回数, 合計命令数]
    pub blocks: HashMap<u64, [u64; 2]>,
    /// 現在計測中のブロック（開始PCと長さ）。ブロック境界の判定用の一時状態。
    pub cur_block_start: u64,
    pub cur_block_len: u64,
    pub in_block: bool,
    /// JIT： 形成不可リーダへの訪問回数（観測専用。第2段の残ボトルネック
    /// 特定のために追加。prof 有効時のみ JIT ディスパッチが記録する）
    pub never_visits: HashMap<u64, u64>,
}

impl Default for ProfData {
    fn default() -> Self {
        ProfData {
            total: 0,
            class_counts: [0; 8],
            variant_counts: [0; 40],
            blocks: HashMap::new(),
            cur_block_start: 0,
            cur_block_len: 0,
            in_block: false,
            never_visits: HashMap::new(),
        }
    }
}

/// 命令クラス（プロファイル用）。添字は `class_counts` と対応する。
pub mod prof_class {
    pub const INT_ALU: usize = 0;
    pub const LOAD_STORE: usize = 1;
    pub const BRANCH: usize = 2;
    pub const FP_SIMD: usize = 3;
    pub const SYSTEM: usize = 4;
    pub const EXC_GEN: usize = 5;
    pub const HINT: usize = 6;
    pub const UNDEFINED: usize = 7;
    pub const NAMES: [&str; 8] = [
        "IntAlu", "LoadStore", "Branch", "FpSimd", "System", "ExcGen", "Hint", "Undefined",
    ];
}

/// バリアント添字 → 名前（`prof_variant` の添字と対応）。
pub const VARIANT_NAMES: [&str; 35] = [
    "Adr", "AddSubImm", "LogicalImm", "MoveWide", "Bitfield", "Extract", "AddSubShifted",
    "AddSubExtended", "LogicalShifted", "Adc", "CondSel", "CondCmp", "DataProc1", "DataProc2",
    "Crc", "DataProc3", "BranchImm", "BranchCond", "CompareBranch", "TestBranch", "BranchReg",
    "ExcGen", "System", "Hint", "LdStImmUns", "LdStUnscaled", "LdStRegOff", "LdStLiteral",
    "LdStPair", "Exclusive", "LoadAcquire", "Cas", "LdStStructure", "FpSimd", "Undefined",
];

/// Decoded バリアントのプロファイル添字と名前。
pub fn prof_variant(d: &Decoded) -> (usize, &'static str) {
    use Decoded::*;
    match d {
        Adr { .. } => (0, "Adr"),
        AddSubImm { .. } => (1, "AddSubImm"),
        LogicalImm { .. } => (2, "LogicalImm"),
        MoveWide { .. } => (3, "MoveWide"),
        Bitfield { .. } => (4, "Bitfield"),
        Extract { .. } => (5, "Extract"),
        AddSubShifted { .. } => (6, "AddSubShifted"),
        AddSubExtended { .. } => (7, "AddSubExtended"),
        LogicalShifted { .. } => (8, "LogicalShifted"),
        Adc { .. } => (9, "Adc"),
        CondSel { .. } => (10, "CondSel"),
        CondCmp { .. } => (11, "CondCmp"),
        DataProc1 { .. } => (12, "DataProc1"),
        DataProc2 { .. } => (13, "DataProc2"),
        Crc { .. } => (14, "Crc"),
        DataProc3 { .. } => (15, "DataProc3"),
        BranchImm { .. } => (16, "BranchImm"),
        BranchCond { .. } => (17, "BranchCond"),
        CompareBranch { .. } => (18, "CompareBranch"),
        TestBranch { .. } => (19, "TestBranch"),
        BranchReg { .. } => (20, "BranchReg"),
        ExcGen { .. } => (21, "ExcGen"),
        System { .. } => (22, "System"),
        Hint { .. } => (23, "Hint"),
        LdStImmUns { .. } => (24, "LdStImmUns"),
        LdStUnscaled { .. } => (25, "LdStUnscaled"),
        LdStRegOff { .. } => (26, "LdStRegOff"),
        LdStLiteral { .. } => (27, "LdStLiteral"),
        LdStPair { .. } => (28, "LdStPair"),
        Exclusive { .. } => (29, "Exclusive"),
        LoadAcquire { .. } => (30, "LoadAcquire"),
        Cas { .. } => (31, "Cas"),
        LdStStructure { .. } => (32, "LdStStructure"),
        FpSimd { .. } => (33, "FpSimd"),
        Undefined { .. } => (34, "Undefined"),
    }
}

/// バリアント → 命令クラス。
pub fn prof_class_of(d: &Decoded) -> usize {
    use Decoded::*;
    match d {
        Adr { .. } | AddSubImm { .. } | LogicalImm { .. } | MoveWide { .. } | Bitfield { .. }
        | Extract { .. } | AddSubShifted { .. } | AddSubExtended { .. } | LogicalShifted { .. }
        | Adc { .. } | CondSel { .. } | CondCmp { .. } | DataProc1 { .. } | DataProc2 { .. }
        | Crc { .. } | DataProc3 { .. } => prof_class::INT_ALU,
        LdStImmUns { .. } | LdStUnscaled { .. } | LdStRegOff { .. } | LdStLiteral { .. }
        | LdStPair { .. } | Exclusive { .. } | LoadAcquire { .. } | Cas { .. }
        | LdStStructure { .. } => prof_class::LOAD_STORE,
        BranchImm { .. } | BranchCond { .. } | CompareBranch { .. } | TestBranch { .. }
        | BranchReg { .. } => prof_class::BRANCH,
        FpSimd { .. } => prof_class::FP_SIMD,
        System { .. } => prof_class::SYSTEM,
        ExcGen { .. } => prof_class::EXC_GEN,
        Hint { .. } => prof_class::HINT,
        Undefined { .. } => prof_class::UNDEFINED,
    }
}

pub struct Arm64Core {
    pub regs: [u64; 31],
    pub pc: u64,
    /// 例外履歴（観測用、設計書 §4.1。直近64件の (ELR, ESR, FAR)）。
    /// 実行意味論には影響しない。
    pub exc_log: Vec<(u64, u64, u64)>,
    pub current_el: u8,
    /// NZCV（値そのもの： bit3=N, bit2=Z, bit1=C, bit0=V。SPSRでは[31:28]）
    pub nzcv: u8,
    /// DAIF（bit3=D, bit2=A, bit1=I, bit0=F。SPSRでは[9:6]）
    pub daif: u8,
    pub spsel: bool,
    pub pan: bool,
    pub uao: bool,
    pub ssbs: bool,
    pub dit: bool,
    pub tco: bool,
    pub ss: bool,
    pub il: bool,
    pub btype: u8,
    pub sys: SysRegs,
    pub vregs: [u128; 32],
    pub fpcr: u32,
    pub fpsr: u32,
    /// 実行サイクル数（= 実行命令数。generic timer の時計）
    pub cycles: u64,
    pub gic: SharedGic,
    pub halted: bool,
    /// ローカル排他モニタ（アドレスとサイズ）。例外遷移・ERET・CLREXで解除。
    pub excl: Option<(u64, u8)>,
    /// 実行中の命令のアドレス（同期例外のELRに使う。派生状態）。
    pub cur_pc: u64,
    // ---- 派生状態（スナップショット対象外、§5.5） ----
    pub(crate) tlb: Vec<TlbEntry>,
    /// TLBのフロントキャッシュ（直近の変換エントリ1件）。無効化は
    /// `flush_tlb` で TLB 本体と同時に行う。
    pub(crate) tlb_front: Option<TlbEntry>,
    pub(crate) decode_cache: crate::cpu::FastMap<u32, Decoded>,
    /// プロファイル計測（観測専用、§4.1。実行意味論に影響しない。
    /// 有効化はホスト／ハーネスの責務で、スナップショットには含めない。
    /// ハーネスが集計結果を読むため共有ハンドルで持つ）
    pub prof: Option<Rc<RefCell<ProfData>>>,
    /// JIT状態（派生状態、§5.5／§8段階3）。None は無効（インタプリタ実行）。
    pub jit: Option<jit::JitState>,
    /// 現在PCがブロック開始候補（リーダ）かどうか。step が制御移転のたびに更新する。
    pub jit_leader: bool,
    /// JITヘルパが記録したデータアボート詳細（ブロック実行中のみ有効な一時状態）
    pub jit_fault: Option<jit::JitFault>,
    /// JITヘルパが記録したバスエラー（同上）
    pub jit_engine_error: Option<GomaError>,
    /// マシン層から注入された割り込み線の原状態（観測用）
    irq_lines: u64,
}

impl Arm64Core {
    pub fn new() -> Self {
        Arm64Core {
            regs: [0; 31],
            pc: 0,
            exc_log: Vec::new(),
            current_el: 1,
            nzcv: 0,
            daif: 0b1111,
            spsel: true,
            pan: false,
            uao: false,
            ssbs: false,
            dit: false,
            tco: false,
            ss: false,
            il: false,
            btype: 0,
            sys: SysRegs::reset(),
            vregs: [0; 32],
            fpcr: 0,
            fpsr: 0,
            cycles: 0,
            gic: Rc::new(RefCell::new(GicV3::new())),
            halted: false,
            excl: None,
            cur_pc: 0,
            tlb: Vec::new(),
            tlb_front: None,
            decode_cache: crate::cpu::FastMap::default(),
            prof: None,
            jit: None,
            jit_leader: true,
            jit_fault: None,
            jit_engine_error: None,
            irq_lines: 0,
        }
    }

    /// GICへの共有ハンドル。マシン組み立て時にMMIOラッパへ渡す。
    pub fn gic_handle(&self) -> SharedGic {
        Rc::clone(&self.gic)
    }

    // ---------- レジスタアクセス ----------

    /// 現在のSP（ELとSPSelで決まる）。
    pub fn current_sp(&self) -> u64 {
        if self.current_el == 0 || !self.spsel {
            self.sys.sp_el0
        } else {
            self.sys.sp_el1
        }
    }
    pub fn set_current_sp(&mut self, v: u64) {
        if self.current_el == 0 || !self.spsel {
            self.sys.sp_el0 = v;
        } else {
            self.sys.sp_el1 = v;
        }
    }
    /// インデックス31をZRとして読む（データ処理系の既定）。
    pub fn reg(&self, i: u32) -> u64 {
        if i == 31 {
            0
        } else {
            self.regs[i as usize]
        }
    }
    /// インデックス31をSPとして読む（ロード/ストアのベース、加減算imm等）。
    pub fn reg_sp(&self, i: u32) -> u64 {
        if i == 31 {
            self.current_sp()
        } else {
            self.regs[i as usize]
        }
    }
    pub fn set_reg(&mut self, i: u32, v: u64) {
        if i != 31 {
            self.regs[i as usize] = v;
        }
    }
    pub fn set_reg_sp(&mut self, i: u32, v: u64) {
        if i == 31 {
            self.set_current_sp(v);
        } else {
            self.regs[i as usize] = v;
        }
    }
    /// 32bit読み（上位はゼロ）。
    pub fn reg32(&self, i: u32) -> u64 {
        self.reg(i) & 0xFFFF_FFFF
    }
    pub fn set_reg32(&mut self, i: u32, v: u64) {
        self.set_reg(i, v & 0xFFFF_FFFF);
    }

    // ---------- PSTATE ----------

    /// 現在のPSTATEをSPSR形式へ合成する（例外を取るときに保存する形）。
    pub fn compose_spsr(&self) -> u64 {
        let m: u64 = if self.current_el == 0 {
            0b00000
        } else if self.spsel {
            0b00101
        } else {
            0b00100
        };
        ((self.nzcv as u64) << 28)
            | ((self.tco as u64) << 25)
            | ((self.dit as u64) << 24)
            | ((self.ssbs as u64) << 23)
            | ((self.pan as u64) << 22)
            | ((self.ss as u64) << 21)
            | ((self.il as u64) << 20)
            | ((self.uao as u64) << 19)
            | ((self.btype as u64) << 10)
            | ((self.daif as u64) << 6)
            | m
    }

    /// SPSR形式からPSTATEを取り出す（ERET用）。(EL, SPSel) も返す。
    fn decompose_spsr(&mut self, spsr: u64) -> Result<(u8, bool)> {
        let m = spsr & 0x1F;
        if m & 0x10 != 0 {
            return Err(GomaError::Unimplemented("AArch32状態へのERET"));
        }
        let el = ((m >> 2) & 0x3) as u8;
        let sp = m & 1 != 0;
        if el > 1 {
            return Err(GomaError::Fault(format!(
                "ERET先が対象外の例外レベル: EL{el}"
            )));
        }
        self.nzcv = ((spsr >> 28) & 0xF) as u8;
        self.tco = (spsr >> 25) & 1 != 0;
        self.dit = (spsr >> 24) & 1 != 0;
        self.ssbs = (spsr >> 23) & 1 != 0;
        self.pan = (spsr >> 22) & 1 != 0;
        self.ss = (spsr >> 21) & 1 != 0;
        self.il = (spsr >> 20) & 1 != 0;
        self.uao = (spsr >> 19) & 1 != 0;
        self.btype = ((spsr >> 10) & 0x3) as u8;
        self.daif = ((spsr >> 6) & 0xF) as u8;
        Ok((el, if el == 0 { false } else { sp }))
    }

    pub fn flag_n(&self) -> bool {
        self.nzcv & 0b1000 != 0
    }
    pub fn flag_z(&self) -> bool {
        self.nzcv & 0b0100 != 0
    }
    pub fn flag_c(&self) -> bool {
        self.nzcv & 0b0010 != 0
    }
    pub fn flag_v(&self) -> bool {
        self.nzcv & 0b0001 != 0
    }
    pub fn set_nzcv(&mut self, n: bool, z: bool, c: bool, v: bool) {
        self.nzcv = ((n as u8) << 3) | ((z as u8) << 2) | ((c as u8) << 1) | (v as u8);
    }
    /// 加減算のフラグ計算（32/64bit共通）。(結果, NZCV設定) を返す。
    pub fn alu_flags(&mut self, a: u64, b: u64, carry_in: bool, sub: bool, is32: bool) -> u64 {
        let (a, b) = if is32 {
            (a & 0xFFFF_FFFF, b & 0xFFFF_FFFF)
        } else {
            (a, b)
        };
        // sub の補数はオペランド幅でマスクする（64bit の ! を使うと
        // 上位ビットが full の桁上がりを汚染し、C が誤る）。
        let b_eff = if sub {
            if is32 {
                !b & 0xFFFF_FFFF
            } else {
                !b
            }
        } else {
            b
        };
        let c_in = if sub {
            if carry_in { 1u64 } else { 0 }
        } else if carry_in {
            1
        } else {
            0
        };
        // sub のとき carry_in は「ボローなし=1」がARMの規約。呼び出し側で調整済み。
        let full = a as u128 + b_eff as u128 + c_in as u128;
        let (result, carry, overflow) = if is32 {
            let r = full as u32 as u64;
            let carry = (full >> 32) & 1 != 0;
            let sa = (a >> 31) & 1 != 0;
            let sb = (b >> 31) & 1 != 0;
            let sr = (r >> 31) & 1 != 0;
            let ov = if sub {
                sa != sb && sr != sa
            } else {
                sa == sb && sr != sa
            };
            (r, carry, ov)
        } else {
            let r = full as u64;
            let carry = (full >> 64) & 1 != 0;
            let sa = (a >> 63) & 1 != 0;
            let sb = (b >> 63) & 1 != 0;
            let sr = (r >> 63) & 1 != 0;
            let ov = if sub {
                sa != sb && sr != sa
            } else {
                sa == sb && sr != sa
            };
            (r, carry, ov)
        };
        let n = if is32 {
            (result >> 31) & 1 != 0
        } else {
            (result >> 63) & 1 != 0
        };
        self.set_nzcv(n, result == 0, carry, overflow);
        result
    }

    /// 条件コードの評価。
    pub fn condition_holds(&self, cond: u32) -> bool {
        let (n, z, c, v) = (self.flag_n(), self.flag_z(), self.flag_c(), self.flag_v());
        let result = match cond >> 1 {
            0b000 => z,              // EQ / NE
            0b001 => c,              // CS / CC
            0b010 => n,              // MI / PL
            0b011 => v,              // VS / VC
            0b100 => c && !z,        // HI / LS
            0b101 => n == v,         // GE / LT
            0b110 => n == v && !z,   // GT / LE
            0b111 => true,           // AL
            _ => unreachable!(),
        };
        if cond & 1 == 1 && cond != 0b1111 {
            !result
        } else {
            result
        }
    }

    // ---------- 例外 ----------

    /// 例外をEL1へ取る。`elr` は復帰アドレス、`esr`/`far` は同期例外用。
    pub fn take_exception(&mut self, kind: ExKind, esr: u64, far: Option<u64>, elr: u64) {
        self.exc_log.push((elr, esr, far.unwrap_or(0)));
        if self.exc_log.len() > 64 {
            self.exc_log.remove(0);
        }
        let from_el = self.current_el;
        let from_spsel = self.spsel;
        self.sys.spsr_el1 = self.compose_spsr();
        self.sys.elr_el1 = elr;
        if kind == ExKind::Sync {
            self.sys.esr_el1 = esr;
            if let Some(f) = far {
                self.sys.far_el1 = f;
            }
        }
        let group: u64 = if from_el == 0 {
            0x400 // 下位EL（AArch64）
        } else if from_spsel {
            0x200 // 現在EL・SPx
        } else {
            0x000 // 現在EL・SP0
        };
        let off: u64 = match kind {
            ExKind::Sync => 0x00,
            ExKind::Irq => 0x80,
            ExKind::Fiq => 0x100,
            ExKind::SError => 0x180,
        };
        self.current_el = 1;
        self.spsel = true;
        self.daif = 0b1111;
        // SPAN=0 のとき例外を取ると PAN=1 になる（仕様）。
        if self.sys.sctlr_el1 & (1 << 23) == 0 {
            self.pan = true;
        }
        self.ss = false;
        self.excl = None;
        self.pc = (self.sys.vbar_el1 & !0x7FF) + group + off;
    }

    /// 同期例外（データアボート等）を取るためのESR組み立てヘルパ。
    pub fn sync_esr(ec: u64, iss: u64, il32: bool) -> u64 {
        (ec << 26) | ((il32 as u64) << 25) | (iss & 0x1FF_FFFF)
    }

    /// ERETの実行。
    pub fn eret(&mut self) -> Result<()> {
        let spsr = self.sys.spsr_el1;
        let (el, sp) = self.decompose_spsr(spsr)?;
        if el > self.current_el {
            return Err(GomaError::Fault(
                "ERETで上位の例外レベルへは戻れない".into(),
            ));
        }
        self.current_el = el;
        self.spsel = sp;
        self.pc = self.sys.elr_el1;
        self.excl = None;
        Ok(())
    }

    // ---------- タイマ ----------

    pub fn cntpct(&self) -> u64 {
        self.cycles
    }
    pub fn cntvct(&self) -> u64 {
        self.cycles.wrapping_sub(self.sys.cntvoff)
    }

    fn timer_signal(ctl: u64, cval: u64, now: u64) -> bool {
        let enable = ctl & 1 != 0;
        let imask = ctl & 2 != 0;
        enable && !imask && now >= cval
    }

    /// タイマ状態からGICのPPIレベルを更新する。`cycles_now` を現在時刻と
    /// する版。JITチェーン中は `self.cycles` が未更新のため、呼び出し側が
    /// 予測時刻を渡す。予測時刻は実行済みブロック長の合計から決まる
    /// 正確な現在時刻であり、投機ではない（第6段の残り穴の修正）。
    pub fn refresh_timer_ppi_at(&mut self, cycles_now: u64) {
        let p = Self::timer_signal(self.sys.cntp_ctl, self.sys.cntp_cval, cycles_now);
        let v = Self::timer_signal(
            self.sys.cntv_ctl,
            self.sys.cntv_cval,
            cycles_now.wrapping_sub(self.sys.cntvoff),
        );
        let mut g = self.gic.borrow_mut();
        g.set_ppi_level(30, p);
        g.set_ppi_level(27, v);
    }

    /// タイマ状態からGICのPPIレベルを更新する。
    pub fn refresh_timer_ppi(&mut self) {
        self.refresh_timer_ppi_at(self.cycles);
    }

    /// 次のタイマ満期までのサイクル数（武装済みタイマがなければ None）。
    /// 第6段： JIT のタイマ満期ガードからも使うため、基準時刻を引数で
    /// 受け取る版に分けた。既定の呼び出し（WFI）は現在 cycles を渡す。
    fn cycles_to_next_timer(&self) -> Option<u64> {
        self.cycles_to_next_timer_at(self.cycles)
    }

    /// `cycles_now` を現在時刻としたときの次のタイマ満期までの残り。
    /// CNTVCT は cycles - cntvoff であることに注意（CNTPCT は cycles
    /// そのもの）。満期ちょうどのときは 0 ではなく None を返す
    /// （満期に達しているタイマは既に信号が出ているはずで、残り時間
    /// としては扱わない。`timer_signal` の `now >= cval` と整合する）。
    fn cycles_to_next_timer_at(&self, cycles_now: u64) -> Option<u64> {
        let mut best: Option<u64> = None;
        if self.sys.cntp_ctl & 1 != 0 && self.sys.cntp_cval > cycles_now {
            best = Some(self.sys.cntp_cval - cycles_now);
        }
        let cntv_now = cycles_now.wrapping_sub(self.sys.cntvoff);
        if self.sys.cntv_ctl & 1 != 0 && self.sys.cntv_cval > cntv_now {
            let d = self.sys.cntv_cval - cntv_now;
            best = Some(best.map_or(d, |b| b.min(d)));
        }
        best
    }

    /// 割り込みが保留中か（DAIFでマスクされていてもWFIの起床条件になる）。
    fn wake_pending(&self) -> bool {
        let g = self.gic.borrow();
        g.irq_pending_to_cpu() || g.fiq_pending_to_cpu()
    }

    /// DAIFでマスクされていない、配送すべき例外。
    fn deliverable_exception(&self) -> Option<ExKind> {
        let g = self.gic.borrow();
        if g.irq_pending_to_cpu() && self.daif & 0b0010 == 0 {
            return Some(ExKind::Irq);
        }
        if g.fiq_pending_to_cpu() && self.daif & 0b0001 == 0 {
            return Some(ExKind::Fiq);
        }
        None
    }
}

impl Default for Arm64Core {
    fn default() -> Self {
        Self::new()
    }
}

// ---------- IDレジスタ（QEMU Cortex-A72 プロファイル＋実装しない拡張は不在報告） ----------

pub(crate) fn id_register(op1: u32, crn: u32, crm: u32, op2: u32) -> Option<u64> {
    // op0=3 のID空間。CRn=0 はIDレジスタ群（未割当はRAZ=0が仕様）。
    if crn == 0 {
        let v = match (op1, crm, op2) {
            (0, 0, 0) => 0x410F_D083, // MIDR_EL1（Cortex-A72）
            (0, 0, 5) => 0x8000_0000, // MPIDR_EL1（単一コア、Affinity=0）
            (0, 0, 6) => 0,           // REVIDR_EL1
            (1, 0, 1) => 0x0A20_0023, // CLIDR_EL1
            (3, 0, 1) => 0x8444_C004, // CTR_EL0
            (3, 0, 7) => 4,           // DCZID_EL0（BS=4 → 64バイト）
            // AArch32 ID（互換表示用、QEMU A72値）
            (0, 1, 0) => 0x0000_0131, // ID_PFR0
            (0, 1, 1) => 0x0001_1011, // ID_PFR1
            (0, 1, 2) => 0x0301_0066, // ID_DFR0
            (0, 1, 3) => 0,           // ID_AFR0
            (0, 1, 4) => 0x1020_1105, // ID_MMFR0
            (0, 1, 5) => 0x4000_0000, // ID_MMFR1
            (0, 1, 6) => 0x0126_0000, // ID_MMFR2
            (0, 1, 7) => 0x0210_2211, // ID_MMFR3
            (0, 2, 0) => 0x0210_1110, // ID_ISAR0
            (0, 2, 1) => 0x1311_2111, // ID_ISAR1
            (0, 2, 2) => 0x2123_2042, // ID_ISAR2
            (0, 2, 3) => 0x0111_2131, // ID_ISAR3
            (0, 2, 4) => 0x0001_1142, // ID_ISAR4
            (0, 2, 5) => 0x0001_1121, // ID_ISAR5
            // AArch64 ID
            (0, 4, 0) => 0x0100_2222, // ID_AA64PFR0（QEMU値 + GIC sysreg有り）
            (0, 4, 1) => 0,           // ID_AA64PFR1（BTI/SSBS/MTEなし）
            (0, 4, 2) => 0,           // ID_AA64PFR2
            (0, 4, 4) => 0,           // ID_AA64ZFR0（SVEなし）
            (0, 5, 0) => 0x1030_5106, // ID_AA64DFR0
            (0, 5, 1) => 0,           // ID_AA64DFR1
            (0, 5, 4) => 0,           // ID_AA64AFR0
            (0, 5, 5) => 0,           // ID_AA64AFR1
            // ID_AA64ISAR0: CRC32のみ実装。AES/SHA1/SHA2/LSEは不在と報告する
            // （存在すると報告すると、カーネルがその命令を使い始めるため）。
            (0, 6, 0) => 0x0000_1000,
            (0, 6, 1) => 0, // ID_AA64ISAR1（PAC/DP等なし）
            (0, 6, 2) => 0, // ID_AA64ISAR2
            (0, 7, 0) => 0x0000_1124, // ID_AA64MMFR0
            (0, 7, 1) => 0,           // ID_AA64MMFR1（HAFDBS/PAN/UAOなし）
            (0, 7, 2) => 0,           // ID_AA64MMFR2
            // MVFR（FPSIMD表示、QEMU A72値）
            (3, 3, 0) => 0x1011_0222, // MVFR0_EL1
            (3, 3, 1) => 0x1211_1111, // MVFR1_EL1
            (3, 3, 2) => 0x0000_0043, // MVFR2_EL1
            _ => 0,                   // 未割当IDはRAZ（仕様）
        };
        return Some(v);
    }
    None
}

/// CCSIDR_EL1 の値（CSSELR_EL1 の選択に従う、QEMU A72 の形状）。
fn ccsidr_for(csselr: u64) -> u64 {
    let level = (csselr >> 1) & 0x7;
    let ind = csselr & 1 != 0;
    match (level, ind) {
        (0, false) => 0x701F_E00A, // L1データ 32KB
        (0, true) => 0x201F_E012,  // L1命令 48KB
        (1, _) => 0x707F_E07A,     // L2 統合 1MB
        _ => 0,
    }
}

impl CpuCore for Arm64Core {
    fn as_any(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn kind(&self) -> CoreKind {
        CoreKind::Arm64
    }

    fn reset(&mut self, entry: u64) -> Result<()> {
        let gic = self.gic_handle();
        *self = Arm64Core::new();
        self.gic = gic;
        *self.gic.borrow_mut() = GicV3::new();
        self.pc = entry;
        self.current_el = 1;
        self.spsel = true;
        self.daif = 0b1111;
        Ok(())
    }

    fn run_slice(
        &mut self,
        bus: &mut AddressSpace,
        max_instructions: u64,
    ) -> Result<(SliceOutcome, u64)> {
        if self.halted {
            return Ok((SliceOutcome::Halted, 0));
        }
        let mut executed: u64 = 0;
        while executed < max_instructions {
            // 割り込みは命令境界でのみ取る（JIT時はブロック境界が境界になる。
            // 配送点は決定的であり、意味論は保たれる。jit.rs のモジュール
            // ドキュメント参照）。
            if let Some(kind) = self.deliverable_exception() {
                let elr = self.pc;
                self.take_exception(kind, 0, None, elr);
                self.jit_leader = true;
                continue;
            }
            if self.jit.is_some() {
                use jit::JitDispatch;
                match self.jit_dispatch(bus, max_instructions - executed)? {
                    JitDispatch::Ran(n) => {
                        executed += n;
                        self.cycles += n;
                        self.refresh_timer_ppi();
                        continue;
                    }
                    JitDispatch::FetchFaultTaken => {
                        executed += 1;
                        self.cycles += 1;
                        self.refresh_timer_ppi();
                        continue;
                    }
                    JitDispatch::EngineError(n) => {
                        executed += n;
                        self.cycles += n;
                        return Err(self.jit_engine_error.take().unwrap_or_else(|| {
                            GomaError::Fault("JIT: バスアクセス失敗".into())
                        }));
                    }
                    JitDispatch::Declined => {}
                }
            }
            match self.step(bus, max_instructions - executed)? {
                StepResult::Executed => {
                    executed += 1;
                    self.cycles += 1;
                }
                StepResult::Advanced(n) => {
                    executed += n;
                    self.cycles += n;
                }
                StepResult::Halted => {
                    executed += 1;
                    self.cycles += 1;
                    return Ok((SliceOutcome::Halted, executed));
                }
                StepResult::Waiting => {
                    return Ok((SliceOutcome::WaitingForInterrupt, executed));
                }
            }
            self.refresh_timer_ppi();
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
        // virt配置では線番号 = GICのINTID。SPIはGICへ、PPIはコア内部用だが
        // 外部から駆動された場合もGICへ渡す（線の意味はマシン定義が決める、§3.3）。
        if (16..gic::MAX_INTID as u32).contains(&line) {
            let mut g = self.gic.borrow_mut();
            if line >= 32 {
                g.set_spi_level(line, asserted);
            } else {
                g.set_ppi_level(line, asserted);
            }
        }
    }

    fn dump_state(&self) -> String {
        let mut out = format!(
            "ARM64 pc={:#x} sp={:#x} EL{} spsel={} nzcv={:04b} daif={:04b} cycles={} halted={}\n",
            self.pc,
            self.current_sp(),
            self.current_el,
            self.spsel as u8,
            self.nzcv,
            self.daif,
            self.cycles,
            self.halted
        );
        out.push_str(&format!(
            "  sctlr={:#x} tcr={:#x} ttbr0={:#x} ttbr1={:#x} vbar={:#x} esr={:#x} far={:#x} elr={:#x} spsr={:#x}\n",
            self.sys.sctlr_el1,
            self.sys.tcr_el1,
            self.sys.ttbr0_el1,
            self.sys.ttbr1_el1,
            self.sys.vbar_el1,
            self.sys.esr_el1,
            self.sys.far_el1,
            self.sys.elr_el1,
            self.sys.spsr_el1
        ));
        for (i, reg) in self.regs.iter().enumerate() {
            out.push_str(&format!("x{i:<2} = {reg:#018x}\n"));
        }
        out
    }

    fn save_state(&self) -> Vec<u8> {
        fn w64(out: &mut Vec<u8>, v: u64) {
            out.extend_from_slice(&v.to_le_bytes());
        }
        fn w32(out: &mut Vec<u8>, v: u32) {
            out.extend_from_slice(&v.to_le_bytes());
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"GOMA64v1");
        for r in self.regs {
            w64(&mut out, r);
        }
        w64(&mut out, self.pc);
        out.push(self.current_el);
        out.push(self.nzcv);
        out.push(self.daif);
        out.push(self.spsel as u8);
        out.push(self.pan as u8);
        out.push(self.uao as u8);
        out.push(self.ssbs as u8);
        out.push(self.dit as u8);
        out.push(self.tco as u8);
        out.push(self.ss as u8);
        out.push(self.il as u8);
        out.push(self.btype);
        let s = &self.sys;
        for v in [
            s.sctlr_el1, s.tcr_el1, s.ttbr0_el1, s.ttbr1_el1, s.mair_el1, s.amair_el1,
            s.vbar_el1, s.esr_el1, s.far_el1, s.elr_el1, s.spsr_el1, s.sp_el0, s.sp_el1,
            s.tpidr_el0, s.tpidr_el1, s.tpidrro_el0, s.contextidr_el1, s.cpacr_el1,
            s.afsr0_el1, s.afsr1_el1, s.par_el1, s.cntkctl_el1, s.cntfrq_el0,
            s.cntp_ctl, s.cntp_cval, s.cntv_ctl, s.cntv_cval, s.cntvoff, s.mdscr_el1,
            s.oslar_el1, s.osdlr_el1, s.csselr_el1, s.pmcr_el0, s.pmcntenset,
            s.pmintenset, s.pmuserenr, s.pmovs, s.pmselr, s.pmxevtyper, s.pmxevcntr,
        ] {
            w64(&mut out, v);
        }
        for v in s.dbgbcr {
            w64(&mut out, v);
        }
        for v in s.dbgbvr {
            w64(&mut out, v);
        }
        for v in s.dbgwcr {
            w64(&mut out, v);
        }
        for v in s.dbgwvr {
            w64(&mut out, v);
        }
        for v in self.vregs {
            out.extend_from_slice(&v.to_le_bytes());
        }
        w32(&mut out, self.fpcr);
        w32(&mut out, self.fpsr);
        w64(&mut out, self.cycles);
        out.push(self.halted as u8);
        match self.excl {
            Some((addr, size)) => {
                out.push(1);
                w64(&mut out, addr);
                out.push(size);
            }
            None => out.push(0),
        }
        w64(&mut out, self.irq_lines);
        // GIC状態はバス上のデバイスとして保存されるのが正本だが、
        // コア単体テストでも往復できるよう、ここにも含める。
        let gic_state = self.gic.borrow().save_state();
        w64(&mut out, gic_state.len() as u64);
        out.extend_from_slice(&gic_state);
        out
    }

    fn load_state(&mut self, data: &[u8]) -> Result<()> {
        if data.len() < 8 || &data[0..8] != b"GOMA64v1" {
            return Err(GomaError::Fault(
                "ARM64状態スナップショットの形式タグ不一致".into(),
            ));
        }
        let mut pos = 8usize;
        let mut r64 = |data: &[u8], pos: &mut usize| -> Result<u64> {
            if *pos + 8 > data.len() {
                return Err(GomaError::Fault("ARM64状態が短い".into()));
            }
            let v = u64::from_le_bytes(data[*pos..*pos + 8].try_into().unwrap());
            *pos += 8;
            Ok(v)
        };
        let mut r32 = |data: &[u8], pos: &mut usize| -> Result<u32> {
            if *pos + 4 > data.len() {
                return Err(GomaError::Fault("ARM64状態が短い".into()));
            }
            let v = u32::from_le_bytes(data[*pos..*pos + 4].try_into().unwrap());
            *pos += 4;
            Ok(v)
        };
        let mut r8 = |data: &[u8], pos: &mut usize| -> Result<u8> {
            if *pos >= data.len() {
                return Err(GomaError::Fault("ARM64状態が短い".into()));
            }
            let v = data[*pos];
            *pos += 1;
            Ok(v)
        };
        for r in self.regs.iter_mut() {
            *r = r64(data, &mut pos)?;
        }
        self.pc = r64(data, &mut pos)?;
        self.current_el = r8(data, &mut pos)?;
        self.nzcv = r8(data, &mut pos)?;
        self.daif = r8(data, &mut pos)?;
        self.spsel = r8(data, &mut pos)? != 0;
        self.pan = r8(data, &mut pos)? != 0;
        self.uao = r8(data, &mut pos)? != 0;
        self.ssbs = r8(data, &mut pos)? != 0;
        self.dit = r8(data, &mut pos)? != 0;
        self.tco = r8(data, &mut pos)? != 0;
        self.ss = r8(data, &mut pos)? != 0;
        self.il = r8(data, &mut pos)? != 0;
        self.btype = r8(data, &mut pos)?;
        {
            let s = &mut self.sys;
            let fields: Vec<&mut u64> = vec![
                &mut s.sctlr_el1, &mut s.tcr_el1, &mut s.ttbr0_el1, &mut s.ttbr1_el1,
                &mut s.mair_el1, &mut s.amair_el1, &mut s.vbar_el1, &mut s.esr_el1,
                &mut s.far_el1, &mut s.elr_el1, &mut s.spsr_el1, &mut s.sp_el0,
                &mut s.sp_el1, &mut s.tpidr_el0, &mut s.tpidr_el1, &mut s.tpidrro_el0,
                &mut s.contextidr_el1, &mut s.cpacr_el1, &mut s.afsr0_el1,
                &mut s.afsr1_el1, &mut s.par_el1, &mut s.cntkctl_el1, &mut s.cntfrq_el0,
                &mut s.cntp_ctl, &mut s.cntp_cval, &mut s.cntv_ctl, &mut s.cntv_cval,
                &mut s.cntvoff, &mut s.mdscr_el1, &mut s.oslar_el1, &mut s.osdlr_el1,
                &mut s.csselr_el1, &mut s.pmcr_el0, &mut s.pmcntenset, &mut s.pmintenset,
                &mut s.pmuserenr, &mut s.pmovs, &mut s.pmselr, &mut s.pmxevtyper,
                &mut s.pmxevcntr,
            ];
            for f in fields {
                *f = r64(data, &mut pos)?;
            }
            for v in s.dbgbcr.iter_mut() {
                *v = r64(data, &mut pos)?;
            }
            for v in s.dbgbvr.iter_mut() {
                *v = r64(data, &mut pos)?;
            }
            for v in s.dbgwcr.iter_mut() {
                *v = r64(data, &mut pos)?;
            }
            for v in s.dbgwvr.iter_mut() {
                *v = r64(data, &mut pos)?;
            }
        }
        for v in self.vregs.iter_mut() {
            if pos + 16 > data.len() {
                return Err(GomaError::Fault("ARM64状態が短い".into()));
            }
            *v = u128::from_le_bytes(data[pos..pos + 16].try_into().unwrap());
            pos += 16;
        }
        self.fpcr = r32(data, &mut pos)?;
        self.fpsr = r32(data, &mut pos)?;
        self.cycles = r64(data, &mut pos)?;
        self.halted = r8(data, &mut pos)? != 0;
        if r8(data, &mut pos)? != 0 {
            let addr = r64(data, &mut pos)?;
            let size = r8(data, &mut pos)?;
            self.excl = Some((addr, size));
        } else {
            self.excl = None;
        }
        self.irq_lines = r64(data, &mut pos)?;
        let glen = r64(data, &mut pos)? as usize;
        if pos + glen > data.len() {
            return Err(GomaError::Fault("ARM64状態が短い".into()));
        }
        self.gic.borrow_mut().load_state(&data[pos..pos + glen])?;
        // 派生状態は捨てて再構築する（§5.5）。
        self.flush_tlb();
        self.decode_cache.clear();
        self.jit_invalidate_all();
        self.jit_fault = None;
        self.jit_engine_error = None;
        self.jit_leader = true;
        self.refresh_timer_ppi();
        Ok(())
    }
}

// ---------- システムレジスタ ----------

/// システムレジスタのキー（op0, op1, CRn, CRm, op2）。
pub type SysKey = (u32, u32, u32, u32, u32);

impl Arm64Core {
    pub fn read_sysreg(&mut self, key: SysKey) -> Result<u64> {
        let (op0, op1, crn, crm, op2) = key;
        // IDレジスタ空間（op0=3, CRn=0）
        if op0 == 3 && crn == 0 {
            if let Some(v) = id_register(op1, crn, crm, op2) {
                return Ok(v);
            }
        }
        // キャッシュID（CSSELR/CCSIDR）
        if key == (3, 1, 0, 0, 0) {
            return Ok(ccsidr_for(self.sys.csselr_el1));
        }
        if key == (3, 2, 0, 0, 0) {
            return Ok(self.sys.csselr_el1);
        }
        let s = &self.sys;
        let v = match key {
            (3, 0, 1, 0, 0) => s.sctlr_el1,
            (3, 0, 1, 0, 2) => s.cpacr_el1,
            (3, 0, 2, 0, 0) => s.ttbr0_el1,
            (3, 0, 2, 0, 1) => s.ttbr1_el1,
            (3, 0, 2, 0, 2) => s.tcr_el1,
            (3, 0, 4, 0, 0) => s.spsr_el1,
            (3, 0, 4, 0, 1) => s.elr_el1,
            (3, 0, 4, 1, 0) => s.sp_el0,
            (3, 4, 4, 1, 0) => s.sp_el1,
            (3, 0, 4, 2, 0) => ((self.spsel as u64) << 0), // SPSel（読みは現在の値）
            (3, 0, 4, 2, 2) => (self.current_el as u64) << 2, // CurrentEL
            (3, 3, 4, 2, 0) => (self.nzcv as u64) << 28,   // NZCV
            (3, 3, 4, 2, 1) => (self.daif as u64) << 6,    // DAIF
            (3, 0, 5, 1, 0) => s.afsr0_el1,
            (3, 0, 5, 1, 1) => s.afsr1_el1,
            (3, 0, 5, 2, 0) => s.esr_el1,
            (3, 0, 6, 0, 0) => s.far_el1,
            (3, 0, 7, 4, 0) => s.par_el1,
            (3, 0, 10, 2, 0) => s.mair_el1,
            (3, 0, 10, 3, 0) => s.amair_el1,
            (3, 0, 12, 0, 0) => s.vbar_el1,
            (3, 0, 13, 0, 1) => s.contextidr_el1,
            (3, 0, 13, 0, 4) => s.tpidr_el1,
            (3, 3, 13, 0, 2) => s.tpidr_el0,
            (3, 3, 13, 0, 3) => s.tpidrro_el0,
            (3, 0, 14, 1, 0) => s.cntkctl_el1,
            (3, 3, 14, 0, 0) => s.cntfrq_el0,
            (3, 3, 14, 0, 1) => {
                // CNTPCT_EL0： EL0からの読みはCNTKCTLで制限される
                if self.current_el == 0 && s.cntkctl_el1 & 1 == 0 {
                    return Err(GomaError::Unimplemented(
                        "CNTPCT_EL0のEL0アクセス制限時の例外（未実装）",
                    ));
                }
                self.cntpct()
            }
            (3, 3, 14, 0, 2) => {
                if self.current_el == 0 && s.cntkctl_el1 & 2 == 0 {
                    return Err(GomaError::Unimplemented(
                        "CNTVCT_EL0のEL0アクセス制限時の例外（未実装）",
                    ));
                }
                self.cntvct()
            }
            (3, 3, 14, 2, 0) => {
                // CNTP_TVAL_EL0
                (s.cntp_cval.wrapping_sub(self.cntpct()) as i64 as i32) as u32 as u64
            }
            (3, 3, 14, 2, 1) => {
                let mut ctl = s.cntp_ctl & 0b011;
                if s.cntp_ctl & 1 != 0 && self.cntpct() >= s.cntp_cval {
                    ctl |= 0b100; // ISTATUS
                }
                ctl
            }
            (3, 3, 14, 2, 2) => s.cntp_cval,
            (3, 3, 14, 3, 0) => (s.cntv_cval.wrapping_sub(self.cntvct()) as i64 as i32) as u32 as u64,
            (3, 3, 14, 3, 1) => {
                let mut ctl = s.cntv_ctl & 0b011;
                if s.cntv_ctl & 1 != 0 && self.cntvct() >= s.cntv_cval {
                    ctl |= 0b100;
                }
                ctl
            }
            (3, 3, 14, 3, 2) => s.cntv_cval,
            (3, 4, 14, 0, 3) => s.cntvoff,
            // デバッグ
            (2, 0, 0, 2, 2) => s.mdscr_el1,
            (2, 0, 1, 0, 4) => s.oslar_el1,
            (2, 0, 1, 1, 4) => 0, // OSLSR_EL1（OSロック解除状態）
            (2, 0, 1, 3, 4) => s.osdlr_el1,
            (2, 0, 0, n, 4) => s.dbgbvr[n as usize],
            (2, 0, 0, n, 5) => s.dbgbcr[n as usize],
            (2, 0, 0, n, 6) => s.dbgwvr[n as usize],
            (2, 0, 0, n, 7) => s.dbgwcr[n as usize],
            // PMU（レジスタファイルのみ）
            (3, 3, 9, 12, 0) => s.pmcr_el0,
            (3, 3, 9, 12, 1) => s.pmcntenset, // PMCNTENSET
            (3, 3, 9, 12, 2) => s.pmcntenset, // PMCNTENCLR（読みはSETと同じ）
            (3, 3, 9, 12, 3) => s.pmovs,      // PMOVSCLR（読みは状態）
            (3, 3, 9, 12, 5) => s.pmselr,     // PMSELR
            (3, 3, 9, 12, 6) => 0,            // PMCEID0_EL0（実装イベントなし）
            (3, 3, 9, 12, 7) => 0,            // PMCEID1_EL0
            (3, 3, 9, 13, 0) => self.cycles,  // PMCCNTR_EL0
            (3, 3, 9, 13, 1) => s.pmxevtyper,
            (3, 3, 9, 13, 2) => s.pmxevcntr,
            (3, 3, 9, 14, 0) => s.pmuserenr,
            (3, 3, 9, 14, 1) => s.pmintenset, // PMINTENSET
            (3, 3, 9, 14, 2) => s.pmintenset, // PMINTENCLR
            (3, 3, 9, 14, 3) => s.pmovs,      // PMOVSSET
            // ICC（GIC CPUインタフェース）
            (3, 0, 4, 6, 0) => self.gic.borrow().icc_pmr as u64,
            (3, 0, 12, 8, 0) => self.gic.borrow_mut().iar(false) as u64,
            (3, 0, 12, 8, 2) => self.gic.borrow().hppir(false) as u64,
            (3, 0, 12, 8, 3) => 0, // ICC_BPR0（グループ0は使わない）
            (3, 0, 12, 9, 0..=3) => 0, // ICC_AP1R（アクティブ優先度はGIC内部で管理）
            (3, 0, 12, 11, 3) => self.gic.borrow().rpr(),
            (3, 0, 12, 12, 0) => self.gic.borrow_mut().iar(true) as u64,
            (3, 0, 12, 12, 2) => self.gic.borrow().hppir(true) as u64,
            (3, 0, 12, 12, 3) => self.gic.borrow().icc_bpr1 as u64,
            (3, 0, 12, 12, 4) => self.gic.borrow().icc_ctlr,
            (3, 0, 12, 12, 5) => self.gic.borrow().icc_sre as u64,
            (3, 0, 12, 12, 6) => self.gic.borrow().igrpen0() as u64,
            (3, 0, 12, 12, 7) => self.gic.borrow().igrpen1() as u64,
            // FPSR/FPCR は専用フィールド（(3,3,4,4,x) は別途 decode 側で処理）
            _ => {
                return Err(GomaError::Unimplemented(
                    "ARM64: 未実装システムレジスタ読み取り",
                ))
            }
        };
        Ok(v)
    }

    pub fn write_sysreg(&mut self, key: SysKey, value: u64) -> Result<()> {
        let (op0, op1, crn, crm, op2) = key;
        // ID空間への書き込みは仕様上 UNDEFINED だが、ゲストは書かない。
        // ここでは明示的に失敗させる（§9）。
        if op0 == 3 && crn == 0 && id_register(op1, crn, crm, op2).is_some() {
            return Err(GomaError::Unimplemented(
                "ARM64: IDレジスタへの書き込み",
            ));
        }
        if key == (3, 2, 0, 0, 0) {
            self.sys.csselr_el1 = value & 0xF;
            return Ok(());
        }
        match key {
            (3, 0, 1, 0, 0) => {
                self.sys.sctlr_el1 = value;
                self.flush_tlb();
                // 変換レジームの変更： JITはエポックを進めて旧ブロックを
                // 到達不能にする（ブロック自体の消去はしない）。
                self.jit_bump_epoch();
            }
            (3, 0, 1, 0, 2) => self.sys.cpacr_el1 = value,
            (3, 0, 2, 0, 0) => {
                self.sys.ttbr0_el1 = value;
                self.flush_tlb();
                // JITブロックはキーに TTBR 値を含むため、書き込みでは
                // 無効化しない（旧TTBRのブロックはキーが合わず使われず、
                // 戻ってきたときに再利用できる）。
            }
            (3, 0, 2, 0, 1) => {
                self.sys.ttbr1_el1 = value;
                self.flush_tlb();
            }
            (3, 0, 2, 0, 2) => {
                self.sys.tcr_el1 = value;
                self.flush_tlb();
                self.jit_bump_epoch();
            }
            (3, 0, 4, 0, 0) => self.sys.spsr_el1 = value,
            (3, 0, 4, 0, 1) => self.sys.elr_el1 = value,
            (3, 0, 4, 1, 0) => self.sys.sp_el0 = value,
            (3, 4, 4, 1, 0) => self.sys.sp_el1 = value,
            (3, 0, 4, 2, 0) => self.spsel = value & 1 != 0,
            (3, 3, 4, 2, 0) => self.nzcv = ((value >> 28) & 0xF) as u8,
            (3, 3, 4, 2, 1) => self.daif = ((value >> 6) & 0xF) as u8,
            (3, 0, 5, 1, 0) => self.sys.afsr0_el1 = value,
            (3, 0, 5, 1, 1) => self.sys.afsr1_el1 = value,
            (3, 0, 5, 2, 0) => self.sys.esr_el1 = value,
            (3, 0, 6, 0, 0) => self.sys.far_el1 = value,
            (3, 0, 7, 4, 0) => self.sys.par_el1 = value,
            (3, 0, 10, 2, 0) => {
                self.sys.mair_el1 = value;
                self.flush_tlb();
                self.jit_bump_epoch();
            }
            (3, 0, 10, 3, 0) => self.sys.amair_el1 = value,
            (3, 0, 12, 0, 0) => self.sys.vbar_el1 = value,
            (3, 0, 13, 0, 1) => self.sys.contextidr_el1 = value,
            (3, 0, 13, 0, 4) => self.sys.tpidr_el1 = value,
            (3, 3, 13, 0, 2) => self.sys.tpidr_el0 = value,
            // TPIDRRO_EL0： 名前は read-only だが実機/QEMU とも書き込みを受け、
            // カーネルはスレッド切替時に 0 クリアする（arch/arm64 の TLS/TPIDR2 処理）。
            (3, 3, 13, 0, 3) => self.sys.tpidrro_el0 = value,
            (3, 0, 14, 1, 0) => self.sys.cntkctl_el1 = value,
            (3, 3, 14, 0, 0) => self.sys.cntfrq_el0 = value,
            (3, 3, 14, 2, 0) => {
                self.sys.cntp_cval = self.cntpct().wrapping_add((value as u32 as i32 as i64) as u64);
                self.refresh_timer_ppi();
            }
            (3, 3, 14, 2, 1) => {
                self.sys.cntp_ctl = value & 0b111;
                self.refresh_timer_ppi();
            }
            (3, 3, 14, 2, 2) => {
                self.sys.cntp_cval = value;
                self.refresh_timer_ppi();
            }
            (3, 3, 14, 3, 0) => {
                self.sys.cntv_cval = self.cntvct().wrapping_add((value as u32 as i32 as i64) as u64);
                self.refresh_timer_ppi();
            }
            (3, 3, 14, 3, 1) => {
                self.sys.cntv_ctl = value & 0b111;
                self.refresh_timer_ppi();
            }
            (3, 3, 14, 3, 2) => {
                self.sys.cntv_cval = value;
                self.refresh_timer_ppi();
            }
            (3, 4, 14, 0, 3) => self.sys.cntvoff = value,
            (2, 0, 0, 2, 2) => self.sys.mdscr_el1 = value,
            (2, 0, 1, 0, 4) => self.sys.oslar_el1 = value,
            (2, 0, 1, 3, 4) => self.sys.osdlr_el1 = value,
            (2, 0, 0, n, 4) => self.sys.dbgbvr[n as usize] = value,
            (2, 0, 0, n, 5) => self.sys.dbgbcr[n as usize] = value,
            (2, 0, 0, n, 6) => self.sys.dbgwvr[n as usize] = value,
            (2, 0, 0, n, 7) => self.sys.dbgwcr[n as usize] = value,
            (3, 3, 9, 12, 0) => self.sys.pmcr_el0 = value,
            (3, 3, 9, 12, 1) => self.sys.pmcntenset |= value, // PMCNTENSET
            (3, 3, 9, 12, 2) => self.sys.pmcntenset &= !value, // PMCNTENCLR
            (3, 3, 9, 12, 3) => self.sys.pmovs &= !value,     // PMOVSCLR
            (3, 3, 9, 12, 4) => {}                            // PMSWINC（計数しない）
            (3, 3, 9, 12, 5) => self.sys.pmselr = value & 0x1F,
            (3, 3, 9, 13, 1) => self.sys.pmxevtyper = value,
            (3, 3, 9, 13, 2) => self.sys.pmxevcntr = value,
            (3, 3, 9, 14, 0) => self.sys.pmuserenr = value,
            (3, 3, 9, 14, 1) => self.sys.pmintenset |= value, // PMINTENSET
            (3, 3, 9, 14, 2) => self.sys.pmintenset &= !value, // PMINTENCLR
            (3, 3, 9, 14, 3) => self.sys.pmovs |= value,      // PMOVSSET
            // ICC
            (3, 0, 4, 6, 0) => self.gic.borrow_mut().icc_pmr = value as u8,
            (3, 0, 12, 8, 1) => self.gic.borrow_mut().eoir(false, value as u32),
            (3, 0, 12, 8, 3) => {} // ICC_BPR0
            (3, 0, 12, 11, 1) => self.gic.borrow_mut().dir(value as u32),
            (3, 0, 12, 11, 5) => self.gic.borrow_mut().sgi1r(value),
            (3, 0, 12, 11, 6) => self.gic.borrow_mut().asgi1r(value),
            (3, 0, 12, 11, 7) => self.gic.borrow_mut().sgi0r(value),
            (3, 0, 12, 12, 1) => self.gic.borrow_mut().eoir(true, value as u32),
            (3, 0, 12, 12, 3) => self.gic.borrow_mut().icc_bpr1 = value as u8,
            (3, 0, 12, 12, 4) => self.gic.borrow_mut().icc_ctlr = value,
            (3, 0, 12, 12, 5) => self.gic.borrow_mut().icc_sre = value as u32,
            (3, 0, 12, 12, 6) => self.gic.borrow_mut().set_igrpen0(value & 1 != 0),
            (3, 0, 12, 12, 7) => self.gic.borrow_mut().set_igrpen1(value & 1 != 0),
            (3, 0, 12, 9, 0..=3) => {} // ICC_AP1R 書き込み（内部管理のため受け流す）
            (3, 0, 12, 8, 4..=7) => {} // ICC_AP0R
            _ => {
                return Err(GomaError::Unimplemented(
                    "ARM64: 未実装システムレジスタ書き込み",
                ))
            }
        }
        Ok(())
    }

    /// PSTATEフィールドへのMSR（immediate）。decode から呼ばれる。
    /// field: (op1, CRm下位3ビット) で識別する。
    pub fn write_pstate_imm(&mut self, op1: u32, field: u32, imm: u64) -> Result<()> {
        match (op1, field) {
            (0, 0b101) => self.spsel = imm & 1 != 0,       // SPSel
            (3, 0b110) => self.daif |= imm as u8 & 0xF,    // DAIFSet（immは4bitマスク）
            (3, 0b111) => self.daif &= !(imm as u8 & 0xF), // DAIFClr
            (3, 0b011) => self.uao = imm & 1 != 0,         // UAO
            (3, 0b100) => self.pan = imm & 1 != 0,         // PAN
            (3, 0b001) => self.ssbs = imm & 1 != 0,        // SSBS
            (3, 0b010) => self.dit = imm & 1 != 0,         // DIT
            _ => {
                return Err(GomaError::Unimplemented(
                    "ARM64: 未実装PSTATEフィールド書き込み",
                ))
            }
        }
        Ok(())
    }
}
