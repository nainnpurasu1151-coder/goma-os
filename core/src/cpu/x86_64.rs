//! x86_64コア（第二コア、設計書 §5.3）。
//!
//! 役割： exe（本物のWindows起動）と Intel版dmg の受け皿。
//! 完成形の対象： ロングモード、4レベルページング、APIC、ACPI/UEFIとの接続点。
//!
//! P4第1区切り（本ファイルの実装範囲）： **ロングモードの実行系**。
//! - AArch64と同様のインタプリタ方式。整数演算・分岐・ロード/ストア、
//!   スタック操作、文字列命令、CPUID、制御レジスタ/MSR、LGDT/LIDT等。
//! - ステージ1に相当する4レベルページング（4KB/2MB/1GBページ、NX、WP）。
//! - IDT経由の例外配送（#DE/#UD/#GP/#PF）。未設定IDTでの例外は
//!   二重フォルトとしてエンジンを明示的に止める。
//! - I/Oポート空間（IN/OUT命令）はマシン層の `AddressSpace::port_read/write`
//!   を経由する。コアはデバイスを直接触らない（設計書 §3.2）。
//!
//! 明示的に未実装（＝ `Unimplemented` として失敗させるもの、設計書 §9）:
//! - 実モード / プロテクトモード。`reset` 直後はロングモード未有効であり、
//!   `run_slice` は `Unimplemented` を返す。ハーネスは `enter_long_mode`
//!   でロングモードへ直接遷移させる（実機のUEFI経路＝実モード→
//!   プロテクトモード→ロングモードの遷移はP4後続の区切り）。
//! - SSE / AVX / x87 / MMX 命令群、SYSCALL/SYSRET、RDTSC/RDTSCP、
//!   FXSAVE/FXRSTOR、LAR/LSL、デバッグレジスタ（DR0–DR7）。
//! - 外部割り込みの配送（LAPIC/PIC経由）。`set_irq` は線の状態だけを
//!   記録し、配送は後続の区切りで行う。HLTは `WaitingForInterrupt` を返す。
//! - 割り込みゲートのIST（スタック切り替えなしで現スタックを使う）、
//!   IDTゲートのDPL検査、タスクゲート。
//!
//! 規律（設計書 §9）：
//! - 64ビットモードで無効なエンコーディング（0x06、0x82、0xCE、
//!   0xD4/0xD5、VEXプレフィクス、UD2等）は、仕様通り #UD としてIDTへ
//!   配送する。「未実装の機能」と「無効な命令」は区別する。
//! - 未実装の有効な命令は `Unimplemented` を返し、成功したふりをしない。
//! - TLBは持たない（毎回ページウォークする）。速度は後の区切りの課題。
//! - REP文字列命令は1ステップあたり最大4096要素まで実行し、残りは
//!   RIPを進めず次スライスへ持ち越す（スライス境界で必ず制御を返す、§4.2）。

use crate::error::{GomaError, Result};
use crate::machine::bus::AddressSpace;
use super::{CoreKind, CpuCore, SliceOutcome};

// ---- RFLAGS ビット ----
const FLAG_CF: u64 = 1 << 0;
const FLAG_PF: u64 = 1 << 2;
const FLAG_AF: u64 = 1 << 4;
const FLAG_ZF: u64 = 1 << 6;
const FLAG_SF: u64 = 1 << 7;
const FLAG_TF: u64 = 1 << 8;
const FLAG_IF: u64 = 1 << 9;
const FLAG_DF: u64 = 1 << 10;
const FLAG_OF: u64 = 1 << 11;
const FLAG_NT: u64 = 1 << 14;
const FLAG_RF: u64 = 1 << 16;
const FLAG_VM: u64 = 1 << 17;
/// RFLAGS bit1 は常に 1。
const FLAG_RESERVED1: u64 = 1 << 1;
/// POPF で変更を許可するビット（VM/VIF/VIP は POPF では変えられない）。
const POPF_MASK: u64 = 0x0025_7FD5;
/// IRET で復元するビット。
const IRET_MASK: u64 = 0x003F_7FD5;

// ---- CR0 ビット ----
const CR0_PE: u64 = 1 << 0;
const CR0_MP: u64 = 1 << 1;
const CR0_TS: u64 = 1 << 3;
const CR0_NE: u64 = 1 << 5;
const CR0_WP: u64 = 1 << 16;
const CR0_NW: u64 = 1 << 29;
const CR0_CD: u64 = 1 << 30;
const CR0_PG: u64 = 1 << 31;
/// CR0 の予約ビット（立てると #GP）。bit 6–15, 17, 19–28, 32–63。
const CR0_RESERVED: u64 = 0xFFFF_FFFF_1FFA_FFC0;

// ---- CR4 ビット ----
const CR4_PAE: u64 = 1 << 5;
/// CR4 の予約ビット（立てると #GP）。bit 15, 19, 25–63。
const CR4_RESERVED: u64 = 0xFFFF_FFFE_0008_8000;

// ---- EFER ビット ----
const EFER_SCE: u64 = 1 << 0;
const EFER_LME: u64 = 1 << 8;
const EFER_LMA: u64 = 1 << 10;
const EFER_NXE: u64 = 1 << 11;

// ---- MSR 番号 ----
const MSR_EFER: u32 = 0xC000_0080;
const MSR_FS_BASE: u32 = 0xC000_0100;
const MSR_GS_BASE: u32 = 0xC000_0101;
const MSR_KERNEL_GS_BASE: u32 = 0xC000_0102;

// ---- 例外ベクタ ----
const EXC_DE: u8 = 0; // 除算エラー
const EXC_UD: u8 = 6; // 無効オペコード
const EXC_GP: u8 = 13; // 一般保護違反
const EXC_PF: u8 = 14; // ページフォルト

// ---- #PF エラーコードビット ----
const PF_ERR_P: u32 = 1 << 0;
const PF_ERR_W: u32 = 1 << 1;
const PF_ERR_U: u32 = 1 << 2;
const PF_ERR_RSV: u32 = 1 << 3;
const PF_ERR_I: u32 = 1 << 4;

/// #PF エラーコードを組み立てる。
fn pf_err_code(present: bool, is_write: bool, user: bool, is_exec: bool) -> u32 {
    (present as u32 * PF_ERR_P)
        | (is_write as u32 * PF_ERR_W)
        | (user as u32 * PF_ERR_U)
        | (is_exec as u32 * PF_ERR_I)
}

/// 汎用レジスタの番号（regs 配列の添字）。
const R_RAX: usize = 0;
const R_RCX: usize = 1;
const R_RDX: usize = 2;
const R_RBX: usize = 3;
const R_RSP: usize = 4;
const R_RBP: usize = 5;
const R_RSI: usize = 6;
const R_RDI: usize = 7;

/// 1ステップで実行する REP 文字列命令の要素数の上限（§4.2 のスライス保証）。
const REP_MAX_PER_STEP: u64 = 4096;

/// スナップショット形式のマジックと版（設計書 §4.4）。
const SNAP_MAGIC: &[u8; 4] = b"X64S";
const SNAP_VERSION: u32 = 1;

/// メモリアクセスの種別（ページングの権限検査用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    Write,
    Execute,
}

/// ページウォークが見つけたフォルトの内容。
struct MemFault {
    vector: u8,
    error_code: Option<u32>,
    fault_va: u64,
}

/// `translate_inner` の失敗理由。例外配送するか、バス障害として
/// そのままエンジンを止めるかを呼び出し側が決める。
enum TranslateErr {
    /// 例外（#PF / #GP）として配送すべきフォルト。
    Fault(MemFault),
    /// バス側の失敗（アドレス空間外など）。
    Bus(GomaError),
}

/// 命令実行中の内部シグナル。
enum StepErr {
    /// 例外をIDTへ配送済み。命令を中止し、スライスを継続する。
    Delivered,
    /// エンジンを止めるエラー（Unimplemented / Fault / バス障害）。
    Fail(GomaError),
}

type StepResult<T> = std::result::Result<T, StepErr>;

impl From<GomaError> for StepErr {
    fn from(e: GomaError) -> Self {
        StepErr::Fail(e)
    }
}

fn is_canonical(va: u64) -> bool {
    // 48ビット符号拡張されたアドレスだけが正規。
    ((va << 16) as i64 >> 16) as u64 == va
}

fn mask_for(size: u8) -> u64 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        4 => 0xffff_ffff,
        _ => u64::MAX,
    }
}

fn sign_bit_for(size: u8) -> u64 {
    1u64 << (size * 8 - 1)
}

/// x86_64コアの公開状態。
pub struct X86_64Core {
    /// 汎用レジスタ（rax, rcx, rdx, rbx, rsp, rbp, rsi, rdi, r8–r15）
    pub regs: [u64; 16],
    pub rip: u64,
    pub rflags: u64,
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub cr8: u64,
    pub efer: u64,
    pub fs_base: u64,
    pub gs_base: u64,
    pub kernel_gs_base: u64,
    pub gdtr_base: u64,
    pub gdtr_limit: u16,
    pub idtr_base: u64,
    pub idtr_limit: u16,
    /// コードセグメントのセレクタ（ロングモードではベースは常に0）。
    pub cs_sel: u16,
    /// スタックセグメントのセレクタ。
    pub ss_sel: u16,
    /// 現在の特権レベル（本区切りでは常に0。ユーザーモード遷移は後続）。
    pub cpl: u8,
    irq_lines: u64,
}

impl X86_64Core {
    pub fn new() -> Self {
        X86_64Core {
            regs: [0; 16],
            rip: 0,
            // RFLAGS bit1 は常に 1。
            rflags: FLAG_RESERVED1,
            // リセット時の CR0（Intel SDM: 0x60000010。CD/NW が立つ）。
            cr0: CR0_CD | CR0_NW,
            cr2: 0,
            cr3: 0,
            cr4: 0,
            cr8: 0,
            efer: 0,
            fs_base: 0,
            gs_base: 0,
            kernel_gs_base: 0,
            gdtr_base: 0,
            gdtr_limit: 0,
            idtr_base: 0,
            idtr_limit: 0,
            cs_sel: 0,
            ss_sel: 0,
            cpl: 0,
            irq_lines: 0,
        }
    }

    /// ロングモードが有効か（EFER.LME + CR0.PE + CR0.PG）。
    pub fn long_mode_active(&self) -> bool {
        self.efer & EFER_LME != 0 && self.cr0 & CR0_PE != 0 && self.cr0 & CR0_PG != 0
    }

    /// ハーネス用： ロングモードへ直接遷移させる。
    ///
    /// 実機の起動経路（実モード→プロテクトモード→ロングモード）ではなく、
    /// ページテーブルとIDTをハーネスが用意した上で直接ロングモードに入る。
    /// 本区切りのテストはこの遷移を前提とする（ファイル冒頭の注記参照）。
    pub fn enter_long_mode(&mut self, cr3: u64, idtr_base: u64, idtr_limit: u16) {
        self.cr0 = CR0_PE | CR0_MP | CR0_NE | CR0_WP | CR0_PG;
        self.cr4 = CR4_PAE;
        self.efer = EFER_LME | EFER_LMA | EFER_NXE;
        self.cr3 = cr3;
        self.idtr_base = idtr_base;
        self.idtr_limit = idtr_limit;
        self.cs_sel = 0x08;
        self.ss_sel = 0x10;
        self.cpl = 0;
    }

    /// 記録されている割り込み線（配送待ち）のビットマップ。観測用。
    pub fn pending_irq_lines(&self) -> u64 {
        self.irq_lines
    }
}

impl Default for X86_64Core {
    fn default() -> Self {
        Self::new()
    }
}

// ---- フラグ操作 ----

impl X86_64Core {
    fn flag(&self, bit: u64) -> bool {
        self.rflags & bit != 0
    }

    fn set_flag(&mut self, bit: u64, value: bool) {
        if value {
            self.rflags |= bit;
        } else {
            self.rflags &= !bit;
        }
    }

    /// 加減算のフラグ（CF/OF/AF/ZF/SF/PF）を立てる。
    /// `sub` が真なら a - b - borrow、偽なら a + b + carry。
    fn flags_add_sub(&mut self, size: u8, a: u64, b: u64, result: u64, sub: bool, carry_in: u64) {
        let m = mask_for(size);
        let a = a & m;
        let b = b & m;
        let result = result & m;
        let sb = sign_bit_for(size);
        let cf = if sub {
            (a as u128) < (b as u128) + (carry_in as u128)
        } else {
            (a as u128) + (b as u128) + (carry_in as u128) > (m as u128)
        };
        let of = if sub {
            ((a ^ b) & (a ^ result) & sb) != 0
        } else {
            ((!(a ^ b)) & (a ^ result) & sb) != 0
        };
        // AF: bit3 からの桁上がり/桁借り。
        let af = ((a ^ b ^ result) & 0x10) != 0;
        self.set_flag(FLAG_CF, cf);
        self.set_flag(FLAG_OF, of);
        self.set_flag(FLAG_AF, af);
        self.set_flag(FLAG_ZF, result == 0);
        self.set_flag(FLAG_SF, result & sb != 0);
        self.set_flag(FLAG_PF, (result as u8).count_ones() % 2 == 0);
    }

    /// 論理演算のフラグ（CF=OF=0、ZF/SF/PF は結果から）。
    /// AF は仕様上未定義のため 0 にする（文書化された扱い）。
    fn flags_logic(&mut self, size: u8, result: u64) {
        let result = result & mask_for(size);
        self.set_flag(FLAG_CF, false);
        self.set_flag(FLAG_OF, false);
        self.set_flag(FLAG_AF, false);
        self.set_flag(FLAG_ZF, result == 0);
        self.set_flag(FLAG_SF, result & sign_bit_for(size) != 0);
        self.set_flag(FLAG_PF, (result as u8).count_ones() % 2 == 0);
    }

    /// INC/DEC のフラグ（CF は変わらない）。
    fn flags_inc_dec(&mut self, size: u8, old: u64, result: u64, is_dec: bool) {
        let m = mask_for(size);
        let old = old & m;
        let result = result & m;
        let sb = sign_bit_for(size);
        let of = if is_dec {
            old == sb // 最も負の数からの DEC でオーバーフロー
        } else {
            old == sb - 1 // 最も大きな正の数からの INC でオーバーフロー
        };
        let af = ((old ^ 1 ^ result) & 0x10) != 0;
        self.set_flag(FLAG_OF, of);
        self.set_flag(FLAG_AF, af);
        self.set_flag(FLAG_ZF, result == 0);
        self.set_flag(FLAG_SF, result & sb != 0);
        self.set_flag(FLAG_PF, (result as u8).count_ones() % 2 == 0);
    }
}

// ---- レジスタアクセス ----

impl X86_64Core {
    fn read_reg(&self, idx: usize, size: u8, has_rex: bool) -> u64 {
        match size {
            1 => {
                if has_rex {
                    // REX 付きの8ビットは SPL/BPL/SIL/DIL / r8b–r15b。
                    self.regs[idx] & 0xff
                } else if (4..8).contains(&idx) {
                    // AH/CH/DH/BH（regs[0..4] の上位バイト）。
                    (self.regs[idx - 4] >> 8) & 0xff
                } else {
                    self.regs[idx] & 0xff
                }
            }
            2 => self.regs[idx] & 0xffff,
            4 => self.regs[idx] & 0xffff_ffff,
            _ => self.regs[idx],
        }
    }

    fn write_reg(&mut self, idx: usize, size: u8, value: u64, has_rex: bool) {
        match size {
            1 => {
                if has_rex {
                    self.regs[idx] = (self.regs[idx] & !0xff) | (value & 0xff);
                } else if (4..8).contains(&idx) {
                    let r = idx - 4;
                    self.regs[r] = (self.regs[r] & !0xff00) | ((value & 0xff) << 8);
                } else {
                    self.regs[idx] = (self.regs[idx] & !0xff) | (value & 0xff);
                }
            }
            2 => {
                self.regs[idx] = (self.regs[idx] & !0xffff) | (value & 0xffff);
            }
            // 32ビット書き込みは上位32ビットをゼロ拡張する（仕様）。
            4 => {
                self.regs[idx] = value & 0xffff_ffff;
            }
            _ => {
                self.regs[idx] = value;
            }
        }
    }
}

// ---- ページングと例外配送 ----

impl X86_64Core {
    /// 仮想アドレス→物理アドレスの変換（4レベルページウォーク）。
    /// フォルト時は例外として配送せず、呼び出し側へ `TranslateErr` を返す。
    fn translate_inner(
        &mut self,
        bus: &mut AddressSpace,
        va: u64,
        access: Access,
    ) -> std::result::Result<u64, TranslateErr> {
        if self.cr0 & CR0_PG == 0 {
            // ページング無効時は恒等写像（ロングモードでは通常到達しない）。
            return Ok(va);
        }
        if !is_canonical(va) {
            return Err(TranslateErr::Fault(MemFault {
                vector: EXC_GP,
                error_code: Some(0),
                fault_va: va,
            }));
        }
        let user = self.cpl == 3;
        let is_write = access == Access::Write;
        let is_exec = access == Access::Execute;
        let mut table = self.cr3 & 0x0000_FFFF_FFFF_F000;
        for level in 0..4u32 {
            let shift = 39 - level * 9;
            let idx = ((va >> shift) & 0x1FF) as u64;
            let entry = bus
                .read(table + idx * 8, 8)
                .map_err(TranslateErr::Bus)?;
            let err_code = |present: bool| -> u32 {
                pf_err_code(present, is_write, user, is_exec)
            };
            if entry & 0x1 == 0 {
                return Err(TranslateErr::Fault(MemFault {
                    vector: EXC_PF,
                    error_code: Some(err_code(false)),
                    fault_va: va,
                }));
            }
            let u = entry & 0x4 != 0;
            let w = entry & 0x2 != 0;
            let nx = entry & (1u64 << 63) != 0;
            let ps = entry & (1u64 << 7) != 0;
            // U/S はウォークの各レベルで検査する（仕様）。
            if user && !u {
                return Err(TranslateErr::Fault(MemFault {
                    vector: EXC_PF,
                    error_code: Some(err_code(true)),
                    fault_va: va,
                }));
            }
            if level == 1 && ps {
                // 1GBページ。
                let base = entry & 0x0000_FFFF_C000_0000;
                return self.check_leaf(
                    va, entry, base | (va & 0x3FFF_FFFF), w, nx, is_write, is_exec, user,
                );
            }
            if level == 2 && ps {
                // 2MBページ。
                let base = entry & 0x0000_FFFF_FFE0_0000;
                return self.check_leaf(
                    va, entry, base | (va & 0x1F_FFFF), w, nx, is_write, is_exec, user,
                );
            }
            if level == 3 {
                let base = entry & 0x0000_FFFF_FFFF_F000;
                return self.check_leaf(
                    va, entry, base | (va & 0xFFF), w, nx, is_write, is_exec, user,
                );
            }
            // PML4での PS は予約ビット違反（#PF、RSVD ビット付き）。
            if level == 0 && ps {
                return Err(TranslateErr::Fault(MemFault {
                    vector: EXC_PF,
                    error_code: Some(err_code(true) | PF_ERR_RSV),
                    fault_va: va,
                }));
            }
            table = entry & 0x0000_FFFF_FFFF_F000;
        }
        unreachable!("ページウォークは4レベルで必ず終わる")
    }

    /// リーフエントリの権限検査（W/NX）と物理アドレスの確定。
    #[allow(clippy::too_many_arguments)]
    fn check_leaf(
        &self,
        va: u64,
        _entry: u64,
        phys: u64,
        writable: bool,
        nx: bool,
        is_write: bool,
        is_exec: bool,
        user: bool,
    ) -> std::result::Result<u64, TranslateErr> {
        let err_code = |present: bool| -> u32 {
            pf_err_code(present, is_write, user, is_exec)
        };
        // 書き込み権限： スーパーバイザでも CR0.WP=1 なら読み取り専用ページへ書けない。
        if is_write && !writable && (user || self.cr0 & CR0_WP != 0) {
            return Err(TranslateErr::Fault(MemFault {
                vector: EXC_PF,
                error_code: Some(err_code(true)),
                fault_va: va,
            }));
        }
        // 実行権限： EFER.NXE=1 のとき NX ページからのフェッチは #PF。
        if is_exec && nx && self.efer & EFER_NXE != 0 {
            return Err(TranslateErr::Fault(MemFault {
                vector: EXC_PF,
                error_code: Some(err_code(true)),
                fault_va: va,
            }));
        }
        Ok(phys)
    }

    /// 仮想アドレス→物理アドレスの変換。フォルト時はIDTへ例外を配送する。
    fn translate(
        &mut self,
        bus: &mut AddressSpace,
        va: u64,
        access: Access,
    ) -> StepResult<u64> {
        match self.translate_inner(bus, va, access) {
            Ok(pa) => Ok(pa),
            Err(TranslateErr::Fault(f)) => {
                if f.vector == EXC_PF {
                    self.cr2 = f.fault_va;
                }
                Err(self.raise(bus, f.vector, f.error_code, self.rip))
            }
            Err(TranslateErr::Bus(e)) => Err(StepErr::Fail(e)),
        }
    }

    /// スタックへの64ビットプッシュ（例外配送用。フォルト時は二重フォルト）。
    fn push64_raw(&mut self, bus: &mut AddressSpace, value: u64) -> std::result::Result<(), GomaError> {
        let rsp = self.regs[R_RSP].wrapping_sub(8);
        let pa = self.translate_inner(bus, rsp, Access::Write).map_err(|e| match e {
            TranslateErr::Fault(f) => GomaError::Fault(format!(
                "x86_64: 二重フォルト: 例外配送中のスタック書き込みで#PF (va={:#x})",
                f.fault_va
            )),
            TranslateErr::Bus(e) => GomaError::Fault(format!(
                "x86_64: 二重フォルト: 例外配送中のスタック書き込みでバス障害: {e}"
            )),
        })?;
        bus.write(pa, 8, value)?;
        self.regs[R_RSP] = rsp;
        Ok(())
    }

    /// 例外をIDT経由で配送する。配送に成功した場合は `StepErr::Delivered`、
    /// 配送自体が失敗した場合は `StepErr::Fail`（二重フォルト）を返す。
    /// 呼び出し側は戻り値をそのまま `Err(...)` として伝播させる。
    fn raise(
        &mut self,
        bus: &mut AddressSpace,
        vector: u8,
        error_code: Option<u32>,
        return_rip: u64,
    ) -> StepErr {
        let fail = |msg: String| StepErr::Fail(GomaError::Fault(format!("x86_64: 二重フォルト: {msg}")));
        if vector as u64 * 16 + 15 > self.idtr_limit as u64 {
            return fail(format!(
                "ベクタ{vector}がIDT制限外 (limit={:#x})",
                self.idtr_limit
            ));
        }
        let gate_addr = self.idtr_base.wrapping_add(vector as u64 * 16);
        let read_gate = |this: &mut Self, bus: &mut AddressSpace, addr: u64| -> std::result::Result<u64, StepErr> {
            match this.translate_inner(bus, addr, Access::Read) {
                Ok(pa) => bus.read(pa, 8).map_err(StepErr::from),
                Err(_) => Err(fail("IDT読み取りでページフォルト".to_string())),
            }
        };
        let lo = match read_gate(self, bus, gate_addr) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let hi = match read_gate(self, bus, gate_addr + 8) {
            Ok(v) => v,
            Err(e) => return e,
        };
        let type_attr = ((lo >> 40) & 0xff) as u8;
        if type_attr & 0x80 == 0 {
            return fail(format!("ベクタ{vector}のゲートが不在"));
        }
        let gate_type = type_attr & 0x0f;
        if gate_type != 0xE && gate_type != 0xF {
            return fail(format!(
                "ベクタ{vector}のゲート種別{gate_type:#x}は未対応（タスクゲート等）"
            ));
        }
        // IDTゲート（16バイト）： offset[15:0] | selector | IST | type_attr |
        // offset[31:16] | offset[63:32] | reserved。
        let offset =
            (lo & 0xffff) | (((lo >> 48) & 0xffff) << 16) | ((hi & 0xffff_ffff) << 32);
        let selector = ((lo >> 16) & 0xffff) as u16;
        // スタックへ SS:RSP:RFLAGS:CS:RIP（+ エラーコード）を積む。
        let ss = self.ss_sel as u64;
        let rsp = self.regs[R_RSP];
        let rflags = self.rflags;
        let cs = self.cs_sel as u64;
        for value in [ss, rsp, rflags, cs, return_rip] {
            if let Err(e) = self.push64_raw(bus, value) {
                return StepErr::Fail(e);
            }
        }
        if let Some(code) = error_code {
            if let Err(e) = self.push64_raw(bus, code as u64) {
                return StepErr::Fail(e);
            }
        }
        // 割り込みゲートでは IF を、常に TF/RF/NT/VM を落とす（Intel SDM）。
        if gate_type == 0xE {
            self.rflags &= !FLAG_IF;
        }
        self.rflags &= !(FLAG_TF | FLAG_RF | FLAG_NT | FLAG_VM);
        self.rflags |= FLAG_RESERVED1;
        self.cs_sel = selector;
        self.rip = offset;
        StepErr::Delivered
    }

    /// #GP(0) を配送する。
    fn raise_gp0(&mut self, bus: &mut AddressSpace) -> StepErr {
        self.raise(bus, EXC_GP, Some(0), self.rip)
    }

    /// #UD を配送する。
    fn raise_ud(&mut self, bus: &mut AddressSpace) -> StepErr {
        self.raise(bus, EXC_UD, None, self.rip)
    }
}

// ---- CPUID / MSR / 制御レジスタ ----

impl X86_64Core {
    /// CPUID。報告する機能ビットは実装済みのものだけに限定する（§9の正直さ）。
    /// ベンダ文字列は "GomaOS x86  "（12バイト）。
    fn cpuid(&mut self) {
        let leaf = self.regs[R_RAX] as u32;
        let (mut eax, mut ebx, mut ecx, mut edx) = (0u32, 0u32, 0u32, 0u32);
        match leaf {
            0 => {
                eax = 1; // 最大基本リーフ
                ebx = u32::from_le_bytes(*b"Goma");
                edx = u32::from_le_bytes(*b"OS x");
                ecx = u32::from_le_bytes(*b"86  ");
            }
            1 => {
                // Family 6, Model 0x6A, Stepping 1（固定値）。
                eax = 0x0005_06A1;
                // CLFLUSH 行サイズ 64B → 8。
                ebx = 8 << 8;
                ecx = 0;
                // FPU, PSE, MSR, PAE, CX8, CMOV, PSE36, CLFSH のみ報告。
                // SSE/MMX/APIC/FXSR は未実装のため立てない。
                edx = (1 << 0) | (1 << 3) | (1 << 5) | (1 << 6) | (1 << 8) | (1 << 15) | (1 << 17) | (1 << 19);
            }
            0x8000_0000 => {
                eax = 0x8000_0001; // 最大拡張リーフ
            }
            0x8000_0001 => {
                // Long mode, 1GBページ, NX。
                edx = (1 << 29) | (1 << 26) | (1 << 20);
            }
            _ => {}
        }
        self.regs[R_RAX] = eax as u64;
        self.regs[R_RBX] = ebx as u64;
        self.regs[R_RCX] = ecx as u64;
        self.regs[R_RDX] = edx as u64;
    }

    fn rdmsr(&mut self, bus: &mut AddressSpace) -> StepResult<()> {
        let msr = self.regs[R_RCX] as u32;
        let value = match msr {
            MSR_EFER => self.efer,
            MSR_FS_BASE => self.fs_base,
            MSR_GS_BASE => self.gs_base,
            MSR_KERNEL_GS_BASE => self.kernel_gs_base,
            _ => return Err(self.raise_gp0(bus)),
        };
        self.regs[R_RAX] = value & 0xffff_ffff;
        self.regs[R_RDX] = value >> 32;
        Ok(())
    }

    fn wrmsr(&mut self, bus: &mut AddressSpace) -> StepResult<()> {
        let msr = self.regs[R_RCX] as u32;
        let value = (self.regs[R_RAX] & 0xffff_ffff) | (self.regs[R_RDX] << 32);
        match msr {
            MSR_EFER => {
                // LME の変更は CR0.PG=0 のときのみ許可（仕様）。PG=1 での変更は #GP。
                if (value ^ self.efer) & EFER_LME != 0 && self.cr0 & CR0_PG != 0 {
                    return Err(self.raise_gp0(bus));
                }
                // LMA は読み取り専用で、ページング有効化時に CR0 書き込み側で更新する。
                let mut e = self.efer & EFER_LMA;
                e |= value & (EFER_SCE | EFER_NXE | EFER_LME);
                self.efer = e;
            }
            MSR_FS_BASE => self.fs_base = value,
            MSR_GS_BASE => self.gs_base = value,
            MSR_KERNEL_GS_BASE => self.kernel_gs_base = value,
            _ => return Err(self.raise_gp0(bus)),
        }
        Ok(())
    }

    /// MOV r64, CRn / MOV CRn, r64。CR1/CR5–CR7/CR9–CR15 は #UD（仕様）。
    fn mov_to_cr(&mut self, bus: &mut AddressSpace, cr: u8, value: u64) -> StepResult<()> {
        match cr {
            0 => {
                if value & CR0_RESERVED != 0 {
                    return Err(self.raise_gp0(bus));
                }
                // CD=0 かつ NW=1 は無効な組み合わせ。
                if value & CR0_CD == 0 && value & CR0_NW != 0 {
                    return Err(self.raise_gp0(bus));
                }
                // ページング有効化には PE が必要。
                if value & CR0_PG != 0 && value & CR0_PE == 0 {
                    return Err(self.raise_gp0(bus));
                }
                let old_pg = self.cr0 & CR0_PG != 0;
                self.cr0 = value;
                let new_pg = self.cr0 & CR0_PG != 0;
                // LMA はページング有効化（LME=1 かつ PE=1 かつ PG=1）で立つ。
                if !old_pg && new_pg && self.efer & EFER_LME != 0 && self.cr0 & CR0_PE != 0 {
                    self.efer |= EFER_LMA;
                } else if old_pg && !new_pg {
                    self.efer &= !EFER_LMA;
                }
            }
            2 => self.cr2 = value,
            3 => self.cr3 = value,
            4 => {
                if value & CR4_RESERVED != 0 {
                    return Err(self.raise_gp0(bus));
                }
                self.cr4 = value;
            }
            8 => self.cr8 = value,
            _ => return Err(self.raise_ud(bus)),
        }
        Ok(())
    }

    fn mov_from_cr(&self, cr: u8) -> Option<u64> {
        match cr {
            0 => Some(self.cr0),
            2 => Some(self.cr2),
            3 => Some(self.cr3),
            4 => Some(self.cr4),
            8 => Some(self.cr8),
            _ => None,
        }
    }
}

impl CpuCore for X86_64Core {
    fn as_any(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn kind(&self) -> CoreKind {
        CoreKind::X86_64
    }

    fn reset(&mut self, entry: u64) -> Result<()> {
        *self = Self::new();
        self.rip = entry;
        Ok(())
    }

    fn run_slice(
        &mut self,
        bus: &mut AddressSpace,
        max_instructions: u64,
    ) -> Result<(SliceOutcome, u64)> {
        if !self.long_mode_active() {
            return Err(GomaError::Unimplemented(
                "x86_64コア: ロングモード未有効（実モード/プロテクトモードはP4後続）",
            ));
        }
        let mut executed: u64 = 0;
        while executed < max_instructions {
            match self.step(bus)? {
                (Some(outcome), count) => {
                    executed += count;
                    return Ok((outcome, executed));
                }
                (None, count) => {
                    executed += count;
                }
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
        let mut out = format!(
            "x86_64 rip={:#x} rflags={:#x} cr0={:#x} cr3={:#x} efer={:#x} cs={:#x} ss={:#x} cpl={} irq_pending={:#x}\n",
            self.rip,
            self.rflags,
            self.cr0,
            self.cr3,
            self.efer,
            self.cs_sel,
            self.ss_sel,
            self.cpl,
            self.irq_lines,
        );
        const NAMES: [&str; 16] = [
            "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11",
            "r12", "r13", "r14", "r15",
        ];
        for (i, reg) in self.regs.iter().enumerate() {
            out.push_str(&format!("{}={:#018x} ", NAMES[i], reg));
            if i % 4 == 3 {
                out.push('\n');
            }
        }
        out
    }

    fn save_state(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(288);
        out.extend_from_slice(SNAP_MAGIC);
        out.extend_from_slice(&SNAP_VERSION.to_le_bytes());
        let mut push = |v: u64| out.extend_from_slice(&v.to_le_bytes());
        for reg in self.regs {
            push(reg);
        }
        push(self.rip);
        push(self.rflags);
        push(self.cr0);
        push(self.cr2);
        push(self.cr3);
        push(self.cr4);
        push(self.cr8);
        push(self.efer);
        push(self.fs_base);
        push(self.gs_base);
        push(self.kernel_gs_base);
        push(self.gdtr_base);
        push(self.gdtr_limit as u64);
        push(self.idtr_base);
        push(self.idtr_limit as u64);
        push(self.cs_sel as u64);
        push(self.ss_sel as u64);
        push(self.cpl as u64);
        push(self.irq_lines);
        out
    }

    fn load_state(&mut self, data: &[u8]) -> Result<()> {
        let expected = 8 + 35 * 8;
        if data.len() != expected {
            return Err(GomaError::Fault(format!(
                "x86_64状態スナップショットの長さ不一致: 期待 {expected}, 実際 {}",
                data.len()
            )));
        }
        if &data[0..4] != SNAP_MAGIC {
            return Err(GomaError::Fault(
                "x86_64状態スナップショットのマジック不一致".to_string(),
            ));
        }
        let version = u32::from_le_bytes(data[4..8].try_into().unwrap());
        if version != SNAP_VERSION {
            return Err(GomaError::SnapshotVersionMismatch {
                expected: SNAP_VERSION,
                found: version,
            });
        }
        let mut pos = 8;
        let take = |data: &[u8], pos: &mut usize| -> u64 {
            let v = u64::from_le_bytes(data[*pos..*pos + 8].try_into().unwrap());
            *pos += 8;
            v
        };
        for reg in self.regs.iter_mut() {
            *reg = take(data, &mut pos);
        }
        self.rip = take(data, &mut pos);
        self.rflags = take(data, &mut pos);
        self.cr0 = take(data, &mut pos);
        self.cr2 = take(data, &mut pos);
        self.cr3 = take(data, &mut pos);
        self.cr4 = take(data, &mut pos);
        self.cr8 = take(data, &mut pos);
        self.efer = take(data, &mut pos);
        self.fs_base = take(data, &mut pos);
        self.gs_base = take(data, &mut pos);
        self.kernel_gs_base = take(data, &mut pos);
        self.gdtr_base = take(data, &mut pos);
        self.gdtr_limit = take(data, &mut pos) as u16;
        self.idtr_base = take(data, &mut pos);
        self.idtr_limit = take(data, &mut pos) as u16;
        self.cs_sel = take(data, &mut pos) as u16;
        self.ss_sel = take(data, &mut pos) as u16;
        self.cpl = take(data, &mut pos) as u8;
        self.irq_lines = take(data, &mut pos);
        Ok(())
    }
}

// ---- デコード ----

/// 命令フェッチ。必要になったバイトだけをページング経由で読む
/// （15バイトを先読みすると、ページ末尾の命令で不要な #PF が出るため）。
struct Fetcher<'a> {
    core: &'a mut X86_64Core,
    bus: &'a mut AddressSpace,
    rip: u64,
    cache: [u8; 15],
    fetched: usize,
}

impl<'a> Fetcher<'a> {
    fn byte(&mut self, i: usize) -> StepResult<u8> {
        if i >= 15 {
            return Err(StepErr::Fail(GomaError::Fault(
                "x86_64: 命令フェッチが15バイトを超過".to_string(),
            )));
        }
        if i >= self.fetched {
            for j in self.fetched..=i {
                let pa = self
                    .core
                    .translate(self.bus, self.rip.wrapping_add(j as u64), Access::Execute)?;
                self.cache[j] = self.bus.read(pa, 1).map_err(StepErr::from)? as u8;
            }
            self.fetched = i + 1;
        }
        Ok(self.cache[i])
    }
}

/// デコード済み命令。
#[derive(Default)]
struct Decoded {
    len: usize,
    op: u8,
    op2: u8,
    rex: u8,
    has_rex: bool,
    op66: bool,
    addr32: bool,
    rep: u8, // 0: 無し, 0xF2: REPNE, 0xF3: REP/REPE
    seg: u8, // 0x64: FS, 0x65: GS, それ以外: 0
    has_modrm: bool,
    modrm: u8,
    mod_bits: u8,
    reg: usize,
    rm: usize,
    has_sib: bool,
    sib: u8,
    disp: i64,
    imm: u64,
    /// 64ビットモードで無効なエンコーディング（#UD として配送する）。
    invalid: bool,
}

impl Decoded {
    fn rex_w(&self) -> bool {
        self.has_rex && self.rex & 0x08 != 0
    }
    fn rex_r(&self) -> bool {
        self.has_rex && self.rex & 0x04 != 0
    }
    fn rex_x(&self) -> bool {
        self.has_rex && self.rex & 0x02 != 0
    }
    fn rex_b(&self) -> bool {
        self.has_rex && self.rex & 0x01 != 0
    }
    /// オペランドサイズ（バイト）: REX.W→8, 0x66→2, それ以外→4。
    fn op_size(&self) -> u8 {
        if self.rex_w() {
            8
        } else if self.op66 {
            2
        } else {
            4
        }
    }
}

/// 即値の種類。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ImmKind {
    None,
    I8,
    I16,
    /// オペランドサイズ依存（16/32）。0x81、0x69、0xC7等。
    IOp32,
    /// オペランドサイズ依存（16/32/64）。B8+rd のみ。
    IOpFull,
    Rel8,
    Rel32,
    /// moffs（64ビット絶対アドレス）。
    Moffs,
    /// ENTER の imm16+imm8（3バイト）。
    Enter3,
}

/// (ModRMの有無, 即値の種類, 64ビットモードで無効か) を返す。
fn opcode_info(d: &Decoded) -> (bool, ImmKind, bool) {
    use ImmKind::*;
    match (d.op, d.op2) {
        (0x0F, 0x80..=0x8F) => (false, Rel32, false),
        (0x0F, 0x00) | (0x0F, 0x01) | (0x0F, 0x02) | (0x0F, 0x03) => (true, None, false),
        (0x0F, 0x05) | (0x0F, 0x06) | (0x0F, 0x08) | (0x0F, 0x09) => (false, None, false),
        (0x0F, 0x0B) => (false, None, true), // UD2 → #UD
        (0x0F, 0x0D) => (true, None, false),
        (0x0F, 0x0F) => (true, None, true), // 3DNow → #UD
        (0x0F, 0x18..=0x1F) => (true, None, false),
        (0x0F, 0x20..=0x23) => (true, None, false),
        (0x0F, 0x30..=0x32) | (0x0F, 0x37) => (false, None, false),
        (0x0F, 0x40..=0x4F) => (true, None, false),
        (0x0F, 0x77) => (false, None, false),
        (0x0F, 0x90..=0x9F) => (true, None, false),
        (0x0F, 0xA0) | (0x0F, 0xA1) | (0x0F, 0xA2) | (0x0F, 0xA8) | (0x0F, 0xA9) => {
            (false, None, false)
        }
        (0x0F, 0xA3) | (0x0F, 0xAB) | (0x0F, 0xB3) | (0x0F, 0xBB) => (true, None, false),
        (0x0F, 0xAE) => (true, None, false),
        (0x0F, 0xAF) => (true, None, false),
        (0x0F, 0xB0) | (0x0F, 0xB1) => (true, None, false),
        (0x0F, 0xB6) | (0x0F, 0xB7) | (0x0F, 0xBE) | (0x0F, 0xBF) => (true, None, false),
        (0x0F, 0xBA) => (true, I8, false),
        (0x0F, 0xC0) | (0x0F, 0xC1) => (true, None, false),
        (0x0F, 0xC8..=0xCF) => (false, None, false),
        (0x0F, 0x38) => (true, None, false),
        (0x0F, 0x3A) => (true, I8, false),
        (0x0F, _) => (true, None, false), // 未知の0x0F系（多くはSSE系）
        (0x00..=0x3D, 0) => match d.op & 7 {
            0 | 1 | 2 | 3 => (true, None, false),
            4 => (false, I8, false),
            5 => (false, IOp32, false),
            // 0x06/0x07/0x0E/0x16/0x1E/0x27/0x2F/0x37/0x3F は無効。
            _ => (false, None, true),
        },
        (0x50..=0x5F, 0) => (false, None, false),
        (0x60..=0x62, 0) => (false, None, true), // PUSHA/POPA/BOUND → #UD
        (0x63, 0) => (true, None, false),
        (0x68, 0) => (false, IOp32, false),
        (0x69, 0) => (true, IOp32, false),
        (0x6A, 0) => (false, I8, false),
        (0x6B, 0) => (true, I8, false),
        (0x6C..=0x6F, 0) => (false, None, false),
        (0x70..=0x7F, 0) => (false, Rel8, false),
        (0x80, 0) | (0x83, 0) => (true, I8, false),
        (0x81, 0) => (true, IOp32, false),
        (0x82, 0) => (false, None, true), // 0x82 → #UD
        (0x84..=0x8B, 0) => (true, None, false),
        (0x8C, 0) | (0x8E, 0) => (true, None, false),
        (0x8D, 0) => (true, None, false),
        (0x8F, 0) => (true, None, false),
        (0x90..=0x97, 0) => (false, None, false),
        (0x98, 0) | (0x99, 0) | (0x9C, 0) | (0x9D, 0) => (false, None, false),
        (0xA0..=0xA3, 0) => (false, Moffs, false),
        (0xA4..=0xA7, 0) => (false, None, false),
        (0xA8, 0) => (false, I8, false),
        (0xA9, 0) => (false, IOp32, false),
        (0xAA..=0xAF, 0) => (false, None, false),
        (0xB0..=0xB7, 0) => (false, I8, false),
        (0xB8..=0xBF, 0) => (false, IOpFull, false),
        (0xC0..=0xC1, 0) => (true, I8, false),
        (0xC2, 0) => (false, I16, false),
        (0xC3, 0) => (false, None, false),
        (0xC4, 0) | (0xC5, 0) => (false, None, true), // VEX → #UD
        (0xC6, 0) => (true, I8, false),
        (0xC7, 0) => (true, IOp32, false),
        (0xC8, 0) => (false, Enter3, false),
        (0xC9, 0) => (false, None, false),
        (0xCC, 0) => (false, None, false),
        (0xCD, 0) => (false, I8, false),
        (0xCE, 0) => (false, None, true), // INTO → #UD
        (0xCF, 0) => (false, None, false),
        (0xD0..=0xD3, 0) => (true, None, false),
        (0xD4, 0) | (0xD5, 0) | (0xD6, 0) => (false, None, true), // AAM/AAD/SALC → #UD
        (0xD7, 0) => (false, None, false),
        (0xE0..=0xE3, 0) => (false, Rel8, false),
        (0xE4..=0xE7, 0) => (false, I8, false),
        (0xE8, 0) | (0xE9, 0) => (false, Rel32, false),
        (0xEA, 0) => (false, None, true), // far JMP → #UD
        (0xEB, 0) => (false, Rel8, false),
        (0xEC..=0xEF, 0) => (false, None, false),
        (0xF1, 0) => (false, None, false),
        (0xF4, 0) | (0xF5, 0) | (0xF8..=0xFD, 0) => (false, None, false),
        (0xF6, 0) => (true, I8, false),
        (0xF7, 0) => (true, IOp32, false),
        (0xFE, 0) | (0xFF, 0) => (true, None, false),
        _ => (false, None, false),
    }
}

/// RIPの命令を1つデコードする。長さは最大15バイト。
fn decode(f: &mut Fetcher) -> StepResult<Decoded> {
    let mut d = Decoded::default();
    let mut i = 0usize;
    // プレフィクス。REXはオペコードの直前でなければ無効になる
    // （レガシープレフィクスが後に来るとREXは失効する）。
    loop {
        if i >= 15 {
            return Err(StepErr::Fail(GomaError::Fault(
                "x86_64: 命令長が15バイトを超過".to_string(),
            )));
        }
        let b = f.byte(i)?;
        match b {
            0x66 => {
                d.op66 = true;
                d.has_rex = false;
                i += 1;
            }
            0x67 => {
                d.addr32 = true;
                d.has_rex = false;
                i += 1;
            }
            0xF0 => {
                // LOCK プレフィクス。単一コアでは no-op として受け付ける。
                d.has_rex = false;
                i += 1;
            }
            0xF2 | 0xF3 => {
                d.rep = b;
                d.has_rex = false;
                i += 1;
            }
            0x2E | 0x36 | 0x3E | 0x26 => {
                // 64ビットモードでは無視されるセグメントオーバーライド。
                d.has_rex = false;
                i += 1;
            }
            0x64 | 0x65 => {
                d.seg = b;
                d.has_rex = false;
                i += 1;
            }
            0x40..=0x4F => {
                d.rex = b;
                d.has_rex = true;
                i += 1;
            }
            _ => break,
        }
    }
    let op = f.byte(i)?;
    i += 1;
    d.op = op;
    if op == 0x0F {
        let op2 = f.byte(i)?;
        i += 1;
        d.op2 = op2;
        if op2 == 0x38 || op2 == 0x3A {
            // 第3バイトを消費するだけ（0x0F 38/3A は未実装の SSE4 系）。
            let _ = f.byte(i)?;
            i += 1;
        }
    }
    let (has_modrm, imm, invalid) = opcode_info(&d);
    d.invalid = invalid;
    d.has_modrm = has_modrm;
    if has_modrm {
        let m = f.byte(i)?;
        i += 1;
        d.modrm = m;
        d.mod_bits = (m >> 6) & 3;
        let mut reg = ((m >> 3) & 7) as usize;
        let mut rm = (m & 7) as usize;
        if d.rex_r() {
            reg += 8;
        }
        if d.rex_b() {
            rm += 8;
        }
        d.reg = reg;
        d.rm = rm;
        if d.mod_bits != 3 && (m & 7) == 4 {
            let s = f.byte(i)?;
            i += 1;
            d.sib = s;
            d.has_sib = true;
        }
        let disp_size: u8 = match d.mod_bits {
            0 => {
                if d.has_sib {
                    if (d.sib & 7) == 5 {
                        4
                    } else {
                        0
                    }
                } else if (m & 7) == 5 {
                    4
                } else {
                    0
                }
            }
            1 => 1,
            2 => 4,
            _ => 0,
        };
        d.disp = match disp_size {
            1 => f.byte(i)? as i8 as i64,
            4 => {
                let mut v: u32 = 0;
                for k in 0..4 {
                    v |= (f.byte(i + k)? as u32) << (8 * k);
                }
                v as i32 as i64
            }
            _ => 0,
        };
        i += disp_size as usize;
    }
    let imm_size: u8 = match imm {
        ImmKind::None => 0,
        ImmKind::I8 | ImmKind::Rel8 => 1,
        ImmKind::I16 => 2,
        ImmKind::Rel32 => 4,
        ImmKind::IOp32 => {
            if d.op66 {
                2
            } else {
                4
            }
        }
        ImmKind::IOpFull => {
            if d.rex_w() {
                8
            } else if d.op66 {
                2
            } else {
                4
            }
        }
        ImmKind::Moffs => 8,
        ImmKind::Enter3 => 3,
    };
    let mut v: u64 = 0;
    for k in 0..imm_size as usize {
        v |= (f.byte(i + k)? as u64) << (8 * k);
    }
    d.imm = v;
    i += imm_size as usize;
    if i > 15 {
        return Err(StepErr::Fail(GomaError::Fault(
            "x86_64: 命令長が15バイトを超過".to_string(),
        )));
    }
    d.len = i;
    Ok(d)
}

// ---- 実効アドレスとオペランドアクセス ----

impl X86_64Core {
    /// ModRM/SIB から実効アドレス（線形アドレス）を計算する。
    /// メモリには触らないため、LEA でも未マップでもフォルトしない。
    /// mod=11（レジスタ直接）の場合は None を返す。
    fn compute_ea(&self, dec: &Decoded, next_rip: u64) -> Option<u64> {
        if !dec.has_modrm || dec.mod_bits == 3 {
            return None;
        }
        let mut ea: u64;
        let mut disp_applied = false;
        if dec.has_sib {
            let scale = 1u64 << ((dec.sib >> 6) & 3);
            let index_bits = (dec.sib >> 3) & 7;
            let mut index = index_bits as usize;
            if dec.rex_x() {
                index += 8;
            }
            let idx_val = if index_bits == 4 && !dec.rex_x() {
                0
            } else {
                self.regs[index]
            };
            let base_bits = dec.sib & 7;
            if dec.mod_bits == 0 && base_bits == 5 {
                // ベース無し： disp32 がそのままアドレス。
                ea = dec.disp as u64;
                disp_applied = true;
            } else {
                let mut base = base_bits as usize;
                if dec.rex_b() {
                    base += 8;
                }
                ea = self.regs[base];
            }
            ea = ea.wrapping_add(idx_val.wrapping_mul(scale));
        } else if dec.mod_bits == 0 && (dec.modrm & 7) == 5 {
            // RIP相対。
            ea = next_rip.wrapping_add(dec.disp as u64);
            disp_applied = true;
        } else {
            ea = self.regs[dec.rm];
        }
        if !disp_applied {
            ea = ea.wrapping_add(dec.disp as u64);
        }
        // FS/GS セグメントオーバーライド（MSRのベースを加える）。
        if dec.seg == 0x64 {
            ea = ea.wrapping_add(self.fs_base);
        } else if dec.seg == 0x65 {
            ea = ea.wrapping_add(self.gs_base);
        }
        if dec.addr32 {
            ea = (ea as u32) as u64;
        }
        Some(ea)
    }

    /// r/m オペランドの読み取り（レジスタ直接かメモリ）。
    fn rm_read(
        &mut self,
        bus: &mut AddressSpace,
        dec: &Decoded,
        next_rip: u64,
        size: u8,
    ) -> StepResult<u64> {
        if dec.mod_bits == 3 {
            Ok(self.read_reg(dec.rm, size, dec.has_rex))
        } else {
            let ea = self.compute_ea(dec, next_rip).unwrap();
            let pa = self.translate(bus, ea, Access::Read)?;
            Ok(bus.read(pa, size)?)
        }
    }

    /// r/m オペランドへの書き込み。
    fn rm_write(
        &mut self,
        bus: &mut AddressSpace,
        dec: &Decoded,
        next_rip: u64,
        size: u8,
        value: u64,
    ) -> StepResult<()> {
        if dec.mod_bits == 3 {
            self.write_reg(dec.rm, size, value, dec.has_rex);
            Ok(())
        } else {
            let ea = self.compute_ea(dec, next_rip).unwrap();
            let pa = self.translate(bus, ea, Access::Write)?;
            bus.write(pa, size, value)?;
            Ok(())
        }
    }

    /// 線形アドレスからの読み取り（ページング経由）。
    fn read_mem(
        &mut self,
        bus: &mut AddressSpace,
        va: u64,
        size: u8,
        access: Access,
    ) -> StepResult<u64> {
        let pa = self.translate(bus, va, access)?;
        Ok(bus.read(pa, size)?)
    }

    /// 線形アドレスへの書き込み（ページング経由）。
    fn write_mem(
        &mut self,
        bus: &mut AddressSpace,
        va: u64,
        size: u8,
        value: u64,
    ) -> StepResult<()> {
        let pa = self.translate(bus, va, Access::Write)?;
        bus.write(pa, size, value)?;
        Ok(())
    }

    /// スタックへのプッシュ（PUSH/CALL用。サイズは2または8）。
    fn push_value(&mut self, bus: &mut AddressSpace, value: u64, size: u8) -> StepResult<()> {
        let rsp = self.regs[R_RSP].wrapping_sub(size as u64);
        let pa = self.translate(bus, rsp, Access::Write)?;
        bus.write(pa, size, value)?;
        self.regs[R_RSP] = rsp;
        Ok(())
    }

    /// スタックからのポップ（POP/RET用。サイズは2または8）。
    fn pop_value(&mut self, bus: &mut AddressSpace, size: u8) -> StepResult<u64> {
        let rsp = self.regs[R_RSP];
        let pa = self.translate(bus, rsp, Access::Read)?;
        let v = bus.read(pa, size)?;
        self.regs[R_RSP] = rsp.wrapping_add(size as u64);
        Ok(v)
    }

    /// 1命令を実行する。戻り値は（スライス終了理由, 実行命令数）。
    /// 例外配送済みの場合は `StepErr::Delivered` を返し、呼び出し側が
    /// 命令1つ分として数える（step() 参照）。
    fn step(&mut self, bus: &mut AddressSpace) -> Result<(Option<SliceOutcome>, u64)> {
        match self.step_inner(bus) {
            Ok(v) => Ok(v),
            Err(StepErr::Delivered) => Ok((None, 1)),
            Err(StepErr::Fail(e)) => Err(e),
        }
    }

    fn step_inner(
        &mut self,
        bus: &mut AddressSpace,
    ) -> StepResult<(Option<SliceOutcome>, u64)> {
        let rip = self.rip;
        let mut fetcher = Fetcher {
            core: self,
            bus,
            rip,
            cache: [0; 15],
            fetched: 0,
        };
        let dec = decode(&mut fetcher)?;
        drop(fetcher);
        let next_rip = rip.wrapping_add(dec.len as u64);
        self.execute(bus, &dec, next_rip)
    }
}

// ---- 命令実行 ----

/// 文字列命令の種別。
#[derive(Clone, Copy, PartialEq, Eq)]
enum StrKind {
    Movs,
    Cmps,
    Stos,
    Lods,
    Scas,
    Ins,
    Outs,
}

impl X86_64Core {
    /// ALU演算（op: 0=ADD, 1=OR, 2=ADC, 3=SBB, 4=AND, 5=SUB, 6=XOR, 7=CMP）。
    /// フラグを立て、結果を返す（CMP の結果は呼び出し側が捨てる）。
    fn alu_op(&mut self, op: u8, a: u64, b: u64, size: u8) -> u64 {
        let m = mask_for(size);
        match op {
            0 => {
                let r = a.wrapping_add(b) & m;
                self.flags_add_sub(size, a, b, r, false, 0);
                r
            }
            1 => {
                let r = (a | b) & m;
                self.flags_logic(size, r);
                r
            }
            2 => {
                let c = self.flag(FLAG_CF) as u64;
                let r = a.wrapping_add(b).wrapping_add(c) & m;
                self.flags_add_sub(size, a, b, r, false, c);
                r
            }
            3 => {
                let c = self.flag(FLAG_CF) as u64;
                let r = a.wrapping_sub(b).wrapping_sub(c) & m;
                self.flags_add_sub(size, a, b, r, true, c);
                r
            }
            4 => {
                let r = (a & b) & m;
                self.flags_logic(size, r);
                r
            }
            5 => {
                let r = a.wrapping_sub(b) & m;
                self.flags_add_sub(size, a, b, r, true, 0);
                r
            }
            6 => {
                let r = (a ^ b) & m;
                self.flags_logic(size, r);
                r
            }
            7 => {
                let r = a.wrapping_sub(b) & m;
                self.flags_add_sub(size, a, b, r, true, 0);
                r
            }
            _ => unreachable!("ALU op は 0–7"),
        }
    }

    /// ALU演算の r/m, r / r, r/m 形式。dir が真なら reg = reg op rm。
    fn alu_rm_r(
        &mut self,
        bus: &mut AddressSpace,
        dec: &Decoded,
        next_rip: u64,
        alu: u8,
        size: u8,
        dir: bool,
    ) -> StepResult<()> {
        if dir {
            let a = self.read_reg(dec.reg, size, dec.has_rex);
            let b = self.rm_read(bus, dec, next_rip, size)?;
            let r = self.alu_op(alu, a, b, size);
            if alu != 7 {
                self.write_reg(dec.reg, size, r, dec.has_rex);
            }
        } else {
            let a = self.rm_read(bus, dec, next_rip, size)?;
            let b = self.read_reg(dec.reg, size, dec.has_rex);
            let r = self.alu_op(alu, a, b, size);
            if alu != 7 {
                self.rm_write(bus, dec, next_rip, size, r)?;
            }
        }
        Ok(())
    }

    /// 条件コード（Jcc/CMOV/SETcc用）。
    fn condition(&self, cc: u8) -> bool {
        let cf = self.flag(FLAG_CF);
        let pf = self.flag(FLAG_PF);
        let zf = self.flag(FLAG_ZF);
        let sf = self.flag(FLAG_SF);
        let of = self.flag(FLAG_OF);
        match cc {
            0x0 => of,
            0x1 => !of,
            0x2 => cf,
            0x3 => !cf,
            0x4 => zf,
            0x5 => !zf,
            0x6 => cf || zf,
            0x7 => !cf && !zf,
            0x8 => sf,
            0x9 => !sf,
            0xA => pf,
            0xB => !pf,
            0xC => sf != of,
            0xD => sf == of,
            0xE => zf || (sf != of),
            0xF => !zf && (sf == of),
            _ => unreachable!("条件コードは 0–15"),
        }
    }

    /// シフト/ローテート（op: 0=ROL, 1=ROR, 2=RCL, 3=RCR, 4=SHL, 5=SHR, 7=SAR）。
    fn do_shift(&mut self, op: u8, value: u64, count: u64, size: u8) -> u64 {
        let bits = (size * 8) as u64;
        let m = mask_for(size);
        let value = value & m;
        let sb = sign_bit_for(size);
        let count_mask = if size == 8 { 63 } else { 31 };
        let count = count & count_mask;
        if count == 0 {
            return value; // カウント0ではフラグも変わらない。
        }
        match op {
            0 => {
                // ROL
                let c = count % bits;
                if c == 0 {
                    return value;
                }
                let r = ((value << c) | (value >> (bits - c))) & m;
                self.set_flag(FLAG_CF, r & 1 != 0);
                if count == 1 {
                    self.set_flag(FLAG_OF, (r & sb != 0) != self.flag(FLAG_CF));
                }
                r
            }
            1 => {
                // ROR
                let c = count % bits;
                if c == 0 {
                    return value;
                }
                let r = ((value >> c) | (value << (bits - c))) & m;
                self.set_flag(FLAG_CF, r & sb != 0);
                if count == 1 {
                    let msb2 = (r >> (bits - 2)) & 1 != 0;
                    self.set_flag(FLAG_OF, (r & sb != 0) != msb2);
                }
                r
            }
            2 => {
                // RCL（キャリー込みローテート。u128 で (bits+1) ビット回転）。
                let c = count % (bits + 1);
                if c == 0 {
                    return value;
                }
                let cf = self.flag(FLAG_CF) as u128;
                let ext = value as u128 | (cf << bits);
                let total = bits + 1;
                let r_ext = ((ext << c) | (ext >> (total - c))) & ((1u128 << total) - 1);
                let r = r_ext as u64 & m;
                let new_cf = (r_ext >> bits) & 1 != 0;
                self.set_flag(FLAG_CF, new_cf);
                if count == 1 {
                    self.set_flag(FLAG_OF, (r & sb != 0) != new_cf);
                }
                r
            }
            3 => {
                // RCR
                let c = count % (bits + 1);
                if c == 0 {
                    return value;
                }
                let cf = self.flag(FLAG_CF) as u128;
                let ext = value as u128 | (cf << bits);
                let total = bits + 1;
                let r_ext = ((ext >> c) | (ext << (total - c))) & ((1u128 << total) - 1);
                let r = r_ext as u64 & m;
                let new_cf = (r_ext >> bits) & 1 != 0;
                self.set_flag(FLAG_CF, new_cf);
                if count == 1 {
                    let msb2 = if bits >= 2 { (r >> (bits - 2)) & 1 != 0 } else { false };
                    self.set_flag(FLAG_OF, (r & sb != 0) != msb2);
                }
                r
            }
            4 => {
                // SHL/SAL
                if count >= bits {
                    // 仕様上 CF は未定義のため、ここでは変更しない（文書化された扱い）。
                    return 0;
                }
                let r = (value << count) & m;
                self.set_flag(FLAG_CF, (value >> (bits - count)) & 1 != 0);
                if count == 1 {
                    self.set_flag(FLAG_OF, (r & sb != 0) != self.flag(FLAG_CF));
                }
                r
            }
            5 => {
                // SHR
                if count >= bits {
                    return 0;
                }
                let r = (value >> count) & m;
                self.set_flag(FLAG_CF, (value >> (count - 1)) & 1 != 0);
                if count == 1 {
                    self.set_flag(FLAG_OF, value & sb != 0);
                }
                r
            }
            7 => {
                // SAR
                if count >= bits {
                    // 全ビットが符号ビットになる。CF は元の符号ビット。
                    self.set_flag(FLAG_CF, value & sb != 0);
                    self.set_flag(FLAG_OF, false);
                    return if value & sb != 0 { m } else { 0 };
                }
                let sv = ((value as i64) << (64 - bits)) >> (64 - bits);
                let r = ((sv >> count) as u64) & m;
                self.set_flag(FLAG_CF, (value >> (count - 1)) & 1 != 0);
                self.set_flag(FLAG_OF, false);
                r
            }
            _ => unreachable!("シフト op は 0–5, 7"),
        }
    }

    /// 0xF6/0xF7 グループ3（TEST/NOT/NEG/MUL/IMUL/DIV/IDIV）。
    fn group3(
        &mut self,
        bus: &mut AddressSpace,
        dec: &Decoded,
        next_rip: u64,
        size: u8,
    ) -> StepResult<()> {
        match dec.reg {
            0 => {
                // TEST r/m, imm
                let a = self.rm_read(bus, dec, next_rip, size)?;
                let b = dec.imm & mask_for(size);
                self.flags_logic(size, a & b);
            }
            1 => return Err(self.raise_ud(bus)),
            2 => {
                // NOT r/m
                let a = self.rm_read(bus, dec, next_rip, size)?;
                self.rm_write(bus, dec, next_rip, size, !a & mask_for(size))?;
            }
            3 => {
                // NEG r/m
                let a = self.rm_read(bus, dec, next_rip, size)?;
                let r = 0u64.wrapping_sub(a) & mask_for(size);
                self.flags_add_sub(size, 0, a, r, true, 0);
                self.rm_write(bus, dec, next_rip, size, r)?;
            }
            4 => self.mul_op(bus, dec, next_rip, size, false)?,
            5 => self.mul_op(bus, dec, next_rip, size, true)?,
            6 => self.div_op(bus, dec, next_rip, size, false)?,
            7 => self.div_op(bus, dec, next_rip, size, true)?,
            _ => unreachable!("グループ3 は 0–7"),
        }
        Ok(())
    }

    /// MUL / IMUL（単一オペランド形式）。
    fn mul_op(
        &mut self,
        bus: &mut AddressSpace,
        dec: &Decoded,
        next_rip: u64,
        size: u8,
        signed: bool,
    ) -> StepResult<()> {
        let b = self.rm_read(bus, dec, next_rip, size)?;
        match size {
            1 => {
                let a = self.read_reg(R_RAX, 1, dec.has_rex);
                let (r, fits) = if signed {
                    let r = (a as i8 as i16) * (b as i8 as i16);
                    let fits = r as i8 as i16 == r;
                    (r as u16 as u64, fits)
                } else {
                    let r = (a as u16) * (b as u16);
                    (r as u64, r >> 8 == 0)
                };
                self.write_reg(R_RAX, 2, r, dec.has_rex);
                self.set_flag(FLAG_CF, !fits);
                self.set_flag(FLAG_OF, !fits);
            }
            2 => {
                let a = self.read_reg(R_RAX, 2, dec.has_rex);
                let (r, fits) = if signed {
                    let r = (a as i16 as i32) * (b as i16 as i32);
                    let fits = r as i16 as i32 == r;
                    (r as u32 as u64, fits)
                } else {
                    let r = (a as u32) * (b as u32);
                    (r as u64, r >> 16 == 0)
                };
                self.write_reg(R_RAX, 2, r & 0xffff, dec.has_rex);
                self.write_reg(R_RDX, 2, (r >> 16) & 0xffff, dec.has_rex);
                self.set_flag(FLAG_CF, !fits);
                self.set_flag(FLAG_OF, !fits);
            }
            4 => {
                let a = self.read_reg(R_RAX, 4, dec.has_rex);
                let (r, fits) = if signed {
                    let r = (a as i32 as i64) * (b as i32 as i64);
                    let fits = r as i32 as i64 == r;
                    (r as u64, fits)
                } else {
                    let r = (a as u64) * (b as u64);
                    (r, r >> 32 == 0)
                };
                self.write_reg(R_RAX, 4, r & 0xffff_ffff, dec.has_rex);
                self.write_reg(R_RDX, 4, (r >> 32) & 0xffff_ffff, dec.has_rex);
                self.set_flag(FLAG_CF, !fits);
                self.set_flag(FLAG_OF, !fits);
            }
            8 => {
                let a = self.regs[R_RAX];
                let (r, fits) = if signed {
                    let full = (a as i64 as i128) * (b as i64 as i128);
                    let fits = full as i64 as i128 == full;
                    (full as u128 as u64, fits)
                } else {
                    let full = (a as u128) * (b as u128);
                    (full as u64, full >> 64 == 0)
                };
                let full = if signed {
                    ((a as i64 as i128) * (b as i64 as i128)) as u128
                } else {
                    (a as u128) * (b as u128)
                };
                self.regs[R_RAX] = r;
                self.regs[R_RDX] = (full >> 64) as u64;
                self.set_flag(FLAG_CF, !fits);
                self.set_flag(FLAG_OF, !fits);
            }
            _ => unreachable!("MUL のサイズは 1/2/4/8"),
        }
        Ok(())
    }

    /// DIV / IDIV。0除算と商オーバーフローは #DE として配送する。
    fn div_op(
        &mut self,
        bus: &mut AddressSpace,
        dec: &Decoded,
        next_rip: u64,
        size: u8,
        signed: bool,
    ) -> StepResult<()> {
        let b = self.rm_read(bus, dec, next_rip, size)?;
        let de = |this: &mut Self, bus: &mut AddressSpace| -> StepErr {
            this.raise(bus, EXC_DE, None, this.rip)
        };
        match size {
            1 => {
                let a = self.read_reg(R_RAX, 2, dec.has_rex);
                if signed {
                    let dividend = a as i16 as i128;
                    let divisor = b as i8 as i128;
                    let q = match dividend.checked_div(divisor) {
                        Some(q) if (-128..=127).contains(&q) => q,
                        _ => return Err(de(self, bus)),
                    };
                    let r = dividend % divisor;
                    self.write_reg(R_RAX, 2, ((q as u8 as u16) | ((r as u8 as u16) << 8)) as u64, dec.has_rex);
                } else {
                    if b == 0 {
                        return Err(de(self, bus));
                    }
                    let q = (a as u128) / (b as u128);
                    if q > 0xff {
                        return Err(de(self, bus));
                    }
                    let r = (a as u128) % (b as u128);
                    self.write_reg(R_RAX, 2, (q as u64) | ((r as u64) << 8), dec.has_rex);
                }
            }
            2 => {
                let a = (self.read_reg(R_RDX, 2, dec.has_rex) << 16) | self.read_reg(R_RAX, 2, dec.has_rex);
                if signed {
                    let dividend = a as i32 as i128;
                    let divisor = b as i16 as i128;
                    let q = match dividend.checked_div(divisor) {
                        Some(q) if (-32768..=32767).contains(&q) => q,
                        _ => return Err(de(self, bus)),
                    };
                    let r = dividend % divisor;
                    self.write_reg(R_RAX, 2, q as u16 as u64, dec.has_rex);
                    self.write_reg(R_RDX, 2, r as u16 as u64, dec.has_rex);
                } else {
                    if b == 0 {
                        return Err(de(self, bus));
                    }
                    let q = (a as u128) / (b as u128);
                    if q > 0xffff {
                        return Err(de(self, bus));
                    }
                    let r = (a as u128) % (b as u128);
                    self.write_reg(R_RAX, 2, q as u64, dec.has_rex);
                    self.write_reg(R_RDX, 2, r as u64, dec.has_rex);
                }
            }
            4 => {
                let a = (self.read_reg(R_RDX, 4, dec.has_rex) << 32) | self.read_reg(R_RAX, 4, dec.has_rex);
                if signed {
                    let dividend = a as i64 as i128;
                    let divisor = b as i32 as i128;
                    let q = match dividend.checked_div(divisor) {
                        Some(q) if (-2147483648..=2147483647).contains(&q) => q,
                        _ => return Err(de(self, bus)),
                    };
                    let r = dividend % divisor;
                    self.write_reg(R_RAX, 4, q as u32 as u64, dec.has_rex);
                    self.write_reg(R_RDX, 4, r as u32 as u64, dec.has_rex);
                } else {
                    if b == 0 {
                        return Err(de(self, bus));
                    }
                    let q = (a as u128) / (b as u128);
                    if q > 0xffff_ffff {
                        return Err(de(self, bus));
                    }
                    let r = (a as u128) % (b as u128);
                    self.write_reg(R_RAX, 4, q as u64, dec.has_rex);
                    self.write_reg(R_RDX, 4, r as u64, dec.has_rex);
                }
            }
            8 => {
                let a = ((self.regs[R_RDX] as u128) << 64) | (self.regs[R_RAX] as u128);
                if signed {
                    let dividend = ((self.regs[R_RDX] as i64 as i128) << 64) | (self.regs[R_RAX] as u128) as i128;
                    let divisor = b as i64 as i128;
                    let q = match dividend.checked_div(divisor) {
                        Some(q) if (i64::MIN as i128..=i64::MAX as i128).contains(&q) => q,
                        _ => return Err(de(self, bus)),
                    };
                    let r = dividend % divisor;
                    self.regs[R_RAX] = q as u64;
                    self.regs[R_RDX] = r as u64;
                } else {
                    if b == 0 {
                        return Err(de(self, bus));
                    }
                    let q = a / (b as u128);
                    if q > u64::MAX as u128 {
                        return Err(de(self, bus));
                    }
                    let r = a % (b as u128);
                    self.regs[R_RAX] = q as u64;
                    self.regs[R_RDX] = r as u64;
                }
            }
            _ => unreachable!("DIV のサイズは 1/2/4/8"),
        }
        Ok(())
    }

    /// 文字列命令（MOVS/CMPS/STOS/LODS/SCAS/INS/OUTS）。
    /// 戻り値は（実行した要素数, 完了したか）。
    /// REP付きで上限（REP_MAX_PER_STEP）に達した場合は未完了を返し、
    /// 呼び出し側は RIP を進めず次スライスで再開する。
    fn string_op(
        &mut self,
        bus: &mut AddressSpace,
        dec: &Decoded,
        kind: StrKind,
        size: u8,
    ) -> StepResult<(u64, bool)> {
        let rep = dec.rep;
        let total = if rep != 0 { self.regs[R_RCX] } else { 1 };
        if total == 0 {
            return Ok((1, true));
        }
        let n = total.min(REP_MAX_PER_STEP);
        let step: i64 = if self.flag(FLAG_DF) {
            -(size as i64)
        } else {
            size as i64
        };
        let ptr = |this: &X86_64Core, reg: usize| -> u64 {
            if dec.addr32 {
                this.regs[reg] & 0xffff_ffff
            } else {
                this.regs[reg]
            }
        };
        let advance = |v: u64| -> u64 {
            if dec.addr32 {
                (v as u32).wrapping_add(step as i32 as u32) as u64
            } else {
                v.wrapping_add(step as u64)
            }
        };
        let mut done: u64 = 0;
        let mut finished = false;
        for _ in 0..n {
            match kind {
                StrKind::Movs => {
                    let v = self.read_mem(bus, ptr(self, R_RSI), size, Access::Read)?;
                    self.write_mem(bus, ptr(self, R_RDI), size, v)?;
                    self.regs[R_RSI] = advance(self.regs[R_RSI]);
                    self.regs[R_RDI] = advance(self.regs[R_RDI]);
                }
                StrKind::Cmps => {
                    let a = self.read_mem(bus, ptr(self, R_RSI), size, Access::Read)?;
                    let b = self.read_mem(bus, ptr(self, R_RDI), size, Access::Read)?;
                    self.alu_op(7, a, b, size);
                    self.regs[R_RSI] = advance(self.regs[R_RSI]);
                    self.regs[R_RDI] = advance(self.regs[R_RDI]);
                }
                StrKind::Stos => {
                    let v = self.read_reg(R_RAX, size, dec.has_rex);
                    self.write_mem(bus, ptr(self, R_RDI), size, v)?;
                    self.regs[R_RDI] = advance(self.regs[R_RDI]);
                }
                StrKind::Lods => {
                    let v = self.read_mem(bus, ptr(self, R_RSI), size, Access::Read)?;
                    self.write_reg(R_RAX, size, v, dec.has_rex);
                    self.regs[R_RSI] = advance(self.regs[R_RSI]);
                }
                StrKind::Scas => {
                    let a = self.read_reg(R_RAX, size, dec.has_rex);
                    let b = self.read_mem(bus, ptr(self, R_RDI), size, Access::Read)?;
                    self.alu_op(7, a, b, size);
                    self.regs[R_RDI] = advance(self.regs[R_RDI]);
                }
                StrKind::Ins => {
                    let port = (self.regs[R_RDX] & 0xffff) as u16;
                    let v = bus.port_read(port, size)?;
                    self.write_mem(bus, ptr(self, R_RDI), size, v)?;
                    self.regs[R_RDI] = advance(self.regs[R_RDI]);
                }
                StrKind::Outs => {
                    let port = (self.regs[R_RDX] & 0xffff) as u16;
                    let v = self.read_mem(bus, ptr(self, R_RSI), size, Access::Read)?;
                    bus.port_write(port, size, v)?;
                    self.regs[R_RSI] = advance(self.regs[R_RSI]);
                }
            }
            done += 1;
            if rep != 0 {
                self.regs[R_RCX] -= 1;
            }
            // REPE/REPNE の早期終了（CMPS/SCASのみ）。
            if (kind == StrKind::Cmps || kind == StrKind::Scas) && rep != 0 {
                let zf = self.flag(FLAG_ZF);
                let stop = if rep == 0xF3 { !zf } else { zf };
                if stop {
                    finished = true;
                    break;
                }
            }
            if done == total {
                finished = true;
                break;
            }
        }
        if done == total {
            finished = true;
        }
        Ok((done, finished))
    }

    /// 文字列命令の後処理。完了したら RIP を次命令へ進め、実行命令数
    /// （要素数。0要素の REP は1命令分）を返す。未完了の場合は RIP を
    /// 進めず、次スライスで同じ命令を再開する。
    fn finish_string(
        &mut self,
        next_rip: u64,
        n: u64,
        finished: bool,
    ) -> StepResult<(Option<SliceOutcome>, u64)> {
        if !finished {
            return Ok((None, n));
        }
        self.rip = next_rip;
        Ok((None, n.max(1)))
    }

    /// デコード済み命令を1つ実行する。
    fn execute(
        &mut self,
        bus: &mut AddressSpace,
        dec: &Decoded,
        next_rip: u64,
    ) -> StepResult<(Option<SliceOutcome>, u64)> {
        if dec.invalid {
            return Err(self.raise_ud(bus));
        }
        let mut target = next_rip;
        let size = dec.op_size();
        match (dec.op, dec.op2) {
            // ---- ALU: r/m, r / r, r/m / AL, imm / rAX, imm ----
            (0x00..=0x3D, 0) => {
                let alu = (dec.op >> 3) & 7;
                let is_byte = dec.op & 1 == 0;
                let sz = if is_byte { 1 } else { size };
                match dec.op & 7 {
                    0 | 1 | 2 | 3 => {
                        self.alu_rm_r(bus, dec, next_rip, alu, sz, dec.op & 2 != 0)?;
                    }
                    4 => {
                        let a = self.read_reg(R_RAX, sz, dec.has_rex);
                        let r = self.alu_op(alu, a, dec.imm, sz);
                        if alu != 7 {
                            self.write_reg(R_RAX, sz, r, dec.has_rex);
                        }
                    }
                    _ => return Err(self.raise_ud(bus)),
                }
            }
            // ---- PUSH/POP レジスタ ----
            (0x50..=0x57, 0) => {
                let idx = (dec.op & 7) as usize + if dec.rex_b() { 8 } else { 0 };
                let sz = if dec.op66 { 2 } else { 8 };
                let v = self.read_reg(idx, sz, dec.has_rex);
                self.push_value(bus, v, sz)?;
            }
            (0x58..=0x5F, 0) => {
                let idx = (dec.op & 7) as usize + if dec.rex_b() { 8 } else { 0 };
                let sz = if dec.op66 { 2 } else { 8 };
                let v = self.pop_value(bus, sz)?;
                self.write_reg(idx, sz, v, dec.has_rex);
            }
            // ---- MOVSXD ----
            (0x63, 0) => {
                if !dec.rex_w() {
                    // REX.W 無しの 0x63 は 64ビットモードで無効（ARPL相当）。
                    return Err(self.raise_ud(bus));
                }
                let v = self.rm_read(bus, dec, next_rip, 4)?;
                self.write_reg(dec.reg, 8, (v as u32 as i32) as i64 as u64, dec.has_rex);
            }
            // ---- PUSH imm ----
            (0x68, 0) => {
                if dec.op66 {
                    self.push_value(bus, dec.imm & 0xffff, 2)?;
                } else {
                    self.push_value(bus, (dec.imm as u32 as i32) as i64 as u64, 8)?;
                }
            }
            (0x6A, 0) => {
                let v = (dec.imm as i8 as i64) as u64;
                if dec.op66 {
                    self.push_value(bus, v & 0xffff, 2)?;
                } else {
                    self.push_value(bus, v, 8)?;
                }
            }
            // ---- IMUL r, r/m, imm ----
            (0x69, 0) | (0x6B, 0) => {
                let imm_bits = if dec.op == 0x69 {
                    if dec.op66 { 16 } else { 32 }
                } else {
                    8
                };
                let b = sign_extend(dec.imm, imm_bits);
                let a = sign_extend(self.rm_read(bus, dec, next_rip, size)?, (size * 8) as u32);
                let full = (a as i128) * (b as i128);
                let r = full as u64 & mask_for(size);
                let fits = full == sign_extend(r, (size * 8) as u32) as i128;
                self.set_flag(FLAG_CF, !fits);
                self.set_flag(FLAG_OF, !fits);
                self.write_reg(dec.reg, size, r, dec.has_rex);
            }
            // ---- Jcc rel8 ----
            (0x70..=0x7F, 0) => {
                let cc = dec.op & 0xF;
                if self.condition(cc) {
                    target = next_rip.wrapping_add(dec.imm as i8 as i64 as u64);
                }
            }
            // ---- グループ1（0x80/0x81/0x83）----
            (0x80, 0) | (0x81, 0) | (0x83, 0) => {
                let alu = dec.reg as u8;
                let sz = if dec.op == 0x80 { 1 } else { size };
                let b = if dec.op == 0x83 {
                    sign_extend(dec.imm, 8) as u64
                } else {
                    dec.imm & mask_for(sz)
                };
                let a = self.rm_read(bus, dec, next_rip, sz)?;
                let r = self.alu_op(alu, a, b, sz);
                if alu != 7 {
                    self.rm_write(bus, dec, next_rip, sz, r)?;
                }
            }
            // ---- TEST r/m, r ----
            (0x84, 0) | (0x85, 0) => {
                let sz = if dec.op == 0x84 { 1 } else { size };
                let a = self.rm_read(bus, dec, next_rip, sz)?;
                let b = self.read_reg(dec.reg, sz, dec.has_rex);
                self.flags_logic(sz, a & b);
            }
            // ---- XCHG r/m, r ----
            (0x86, 0) | (0x87, 0) => {
                let sz = if dec.op == 0x86 { 1 } else { size };
                let a = self.rm_read(bus, dec, next_rip, sz)?;
                let b = self.read_reg(dec.reg, sz, dec.has_rex);
                self.rm_write(bus, dec, next_rip, sz, b)?;
                self.write_reg(dec.reg, sz, a, dec.has_rex);
            }
            // ---- MOV r/m, r / r, r/m ----
            (0x88..=0x8B, 0) => {
                let sz = if dec.op & 1 == 0 { 1 } else { size };
                if dec.op & 2 != 0 {
                    let v = self.rm_read(bus, dec, next_rip, sz)?;
                    self.write_reg(dec.reg, sz, v, dec.has_rex);
                } else {
                    let v = self.read_reg(dec.reg, sz, dec.has_rex);
                    self.rm_write(bus, dec, next_rip, sz, v)?;
                }
            }
            // ---- MOV Sreg ----
            (0x8C, 0) => {
                // r/m16 ← セグメントセレクタ。FS/GS のセレクタは 0 として扱う
                // （ベースは MSR 側で持つ、文書化されたモデル）。
                // ModRM.reg: 0=ES, 1=CS, 2=SS, 3=DS, 4=FS, 5=GS。
                let sel: u64 = match dec.reg {
                    1 => self.cs_sel as u64,
                    2 => self.ss_sel as u64,
                    _ => 0,
                };
                self.rm_write(bus, dec, next_rip, 2, sel)?;
            }
            (0x8E, 0) => {
                // FS/GS のみ許可。それ以外は #UD。
                if dec.reg != 4 && dec.reg != 5 {
                    return Err(self.raise_ud(bus));
                }
                // セレクタ値自体は保持しない（ベースは MSR 経由）。
                let _ = self.rm_read(bus, dec, next_rip, 2)?;
            }
            // ---- LEA ----
            (0x8D, 0) => {
                if dec.mod_bits == 3 {
                    return Err(self.raise_ud(bus));
                }
                let ea = self.compute_ea(dec, next_rip).unwrap();
                self.write_reg(dec.reg, size, ea, dec.has_rex);
            }
            // ---- POP r/m ----
            (0x8F, 0) => {
                if dec.reg != 0 {
                    return Err(self.raise_ud(bus));
                }
                let sz = if dec.op66 { 2 } else { 8 };
                // EA はポップ前に計算する（[RSP] 宛てのため）。
                let ea = self.compute_ea(dec, next_rip);
                let v = self.pop_value(bus, sz)?;
                match ea {
                    Some(addr) => {
                        let pa = self.translate(bus, addr, Access::Write)?;
                        bus.write(pa, sz, v)?;
                    }
                    None => self.write_reg(dec.rm, sz, v, dec.has_rex),
                }
            }
            // ---- NOP / XCHG rAX, r ----
            (0x90..=0x97, 0) => {
                if dec.op == 0x90 && !dec.rex_b() {
                    // NOP
                } else {
                    let idx = (dec.op & 7) as usize + if dec.rex_b() { 8 } else { 0 };
                    let a = self.regs[R_RAX];
                    let b = self.regs[idx];
                    self.regs[R_RAX] = b;
                    self.regs[idx] = a;
                }
            }
            // ---- CBW/CWDE/CDQE ----
            (0x98, 0) => {
                if dec.rex_w() {
                    // CDQE: RAX ← sign_extend(EAX)
                    self.regs[R_RAX] = (self.regs[R_RAX] as u32 as i32) as i64 as u64;
                } else if dec.op66 {
                    // CBW: AX ← sign_extend(AL)
                    self.write_reg(R_RAX, 2, (self.regs[R_RAX] as i8 as i16) as u16 as u64, dec.has_rex);
                } else {
                    // CWDE: EAX ← sign_extend(AX)
                    self.write_reg(R_RAX, 4, (self.regs[R_RAX] as i16 as i32) as u32 as u64, dec.has_rex);
                }
            }
            // ---- CWD/CDQ/CQO ----
            (0x99, 0) => {
                if dec.rex_w() {
                    // CQO: RDX:RAX ← sign_extend(RAX)
                    self.regs[R_RDX] = if (self.regs[R_RAX] as i64) < 0 { u64::MAX } else { 0 };
                } else if dec.op66 {
                    // CWD: DX:AX ← sign_extend(AX)
                    let v = if (self.regs[R_RAX] as i16) < 0 { 0xffff } else { 0 };
                    self.write_reg(R_RDX, 2, v, dec.has_rex);
                } else {
                    // CDQ: EDX:EAX ← sign_extend(EAX)
                    let v = if (self.regs[R_RAX] as i32) < 0 { 0xffff_ffff } else { 0 };
                    self.write_reg(R_RDX, 4, v, dec.has_rex);
                }
            }
            // ---- PUSHF / POPF ----
            (0x9C, 0) => {
                if dec.op66 {
                    self.push_value(bus, self.rflags, 2)?;
                } else {
                    self.push_value(bus, self.rflags, 8)?;
                }
            }
            (0x9D, 0) => {
                let v = if dec.op66 {
                    self.pop_value(bus, 2)?
                } else {
                    self.pop_value(bus, 8)?
                };
                self.rflags = (self.rflags & !POPF_MASK) | (v & POPF_MASK) | FLAG_RESERVED1;
            }
            // ---- MOV moffs ----
            (0xA0..=0xA3, 0) => {
                let addr = dec.imm;
                match dec.op {
                    0xA0 => {
                        let v = self.read_mem(bus, addr, 1, Access::Read)?;
                        self.write_reg(R_RAX, 1, v, dec.has_rex);
                    }
                    0xA1 => {
                        let v = self.read_mem(bus, addr, size, Access::Read)?;
                        self.write_reg(R_RAX, size, v, dec.has_rex);
                    }
                    0xA2 => {
                        let v = self.read_reg(R_RAX, 1, dec.has_rex);
                        self.write_mem(bus, addr, 1, v)?;
                    }
                    0xA3 => {
                        let v = self.read_reg(R_RAX, size, dec.has_rex);
                        self.write_mem(bus, addr, size, v)?;
                    }
                    _ => unreachable!(),
                }
            }
            // ---- MOVS / CMPS ----
            (0xA4, 0) => {
                let (n, finished) = self.string_op(bus, dec, StrKind::Movs, 1)?;
                return self.finish_string(next_rip, n, finished);
            }
            (0xA5, 0) => {
                let (n, finished) = self.string_op(bus, dec, StrKind::Movs, size)?;
                return self.finish_string(next_rip, n, finished);
            }
            (0xA6, 0) => {
                let (n, finished) = self.string_op(bus, dec, StrKind::Cmps, 1)?;
                return self.finish_string(next_rip, n, finished);
            }
            (0xA7, 0) => {
                let (n, finished) = self.string_op(bus, dec, StrKind::Cmps, size)?;
                return self.finish_string(next_rip, n, finished);
            }
            // ---- TEST AL/rAX, imm ----
            (0xA8, 0) => {
                let a = self.read_reg(R_RAX, 1, dec.has_rex);
                self.flags_logic(1, a & dec.imm);
            }
            (0xA9, 0) => {
                let a = self.read_reg(R_RAX, size, dec.has_rex);
                self.flags_logic(size, a & (dec.imm & mask_for(size)));
            }
            // ---- STOS / LODS / SCAS ----
            (0xAA, 0) => {
                let (n, finished) = self.string_op(bus, dec, StrKind::Stos, 1)?;
                return self.finish_string(next_rip, n, finished);
            }
            (0xAB, 0) => {
                let (n, finished) = self.string_op(bus, dec, StrKind::Stos, size)?;
                return self.finish_string(next_rip, n, finished);
            }
            (0xAC, 0) => {
                let (n, finished) = self.string_op(bus, dec, StrKind::Lods, 1)?;
                return self.finish_string(next_rip, n, finished);
            }
            (0xAD, 0) => {
                let (n, finished) = self.string_op(bus, dec, StrKind::Lods, size)?;
                return self.finish_string(next_rip, n, finished);
            }
            (0xAE, 0) => {
                let (n, finished) = self.string_op(bus, dec, StrKind::Scas, 1)?;
                return self.finish_string(next_rip, n, finished);
            }
            (0xAF, 0) => {
                let (n, finished) = self.string_op(bus, dec, StrKind::Scas, size)?;
                return self.finish_string(next_rip, n, finished);
            }
            // ---- MOV r8, imm8 / MOV r, imm ----
            (0xB0..=0xB7, 0) => {
                let idx = (dec.op & 7) as usize + if dec.rex_b() { 8 } else { 0 };
                self.write_reg(idx, 1, dec.imm, dec.has_rex);
            }
            (0xB8..=0xBF, 0) => {
                let idx = (dec.op & 7) as usize + if dec.rex_b() { 8 } else { 0 };
                self.write_reg(idx, size, dec.imm, dec.has_rex);
            }
            // ---- シフトグループ（imm8 / 1 / CL）----
            (0xC0, 0) | (0xC1, 0) | (0xD0, 0) | (0xD1, 0) | (0xD2, 0) | (0xD3, 0) => {
                let sub = dec.reg as u8;
                if sub == 6 {
                    return Err(self.raise_ud(bus));
                }
                let sz = if dec.op == 0xC0 || dec.op == 0xD0 || dec.op == 0xD2 {
                    1
                } else {
                    size
                };
                let count = match dec.op {
                    0xC0 | 0xC1 => dec.imm,
                    0xD0 | 0xD1 => 1,
                    _ => self.regs[R_RCX] & 0xff,
                };
                let a = self.rm_read(bus, dec, next_rip, sz)?;
                let r = self.do_shift(sub, a, count, sz);
                self.rm_write(bus, dec, next_rip, sz, r)?;
            }
            // ---- RET ----
            (0xC2, 0) => {
                target = self.pop_value(bus, 8)?;
                self.regs[R_RSP] = self.regs[R_RSP].wrapping_add(dec.imm & 0xffff);
            }
            (0xC3, 0) => {
                target = self.pop_value(bus, 8)?;
            }
            // ---- MOV r/m, imm ----
            (0xC6, 0) => {
                self.rm_write(bus, dec, next_rip, 1, dec.imm)?;
            }
            (0xC7, 0) => {
                self.rm_write(bus, dec, next_rip, size, dec.imm & mask_for(size))?;
            }
            // ---- ENTER（未実装）/ LEAVE ----
            (0xC8, 0) => {
                return Err(GomaError::Unimplemented("x86_64: ENTER").into());
            }
            (0xC9, 0) => {
                self.regs[R_RSP] = self.regs[R_RBP];
                let v = self.pop_value(bus, 8)?;
                self.regs[R_RBP] = v;
            }
            // ---- INT3 / INT imm8 / IRET ----
            (0xCC, 0) => {
                return Err(self.raise(bus, 3, None, next_rip));
            }
            (0xCD, 0) => {
                return Err(self.raise(bus, dec.imm as u8, None, next_rip));
            }
            (0xCF, 0) => {
                let rip = self.pop_value(bus, 8)?;
                let cs = self.pop_value(bus, 8)? as u16;
                let rflags = self.pop_value(bus, 8)?;
                let rsp = self.pop_value(bus, 8)?;
                let ss = self.pop_value(bus, 8)? as u16;
                self.cs_sel = cs;
                self.ss_sel = ss;
                self.regs[R_RSP] = rsp;
                self.rflags = (rflags & IRET_MASK) | FLAG_RESERVED1;
                target = rip;
            }
            // ---- シフトグループ（0xD0–0xD3 は上で処理済み。ここは到達しない）----
            // ---- XLAT ----
            (0xD7, 0) => {
                let base = if dec.addr32 {
                    self.regs[R_RBX] & 0xffff_ffff
                } else {
                    self.regs[R_RBX]
                };
                let addr = base.wrapping_add(self.read_reg(R_RAX, 1, dec.has_rex));
                let v = self.read_mem(bus, addr, 1, Access::Read)?;
                self.write_reg(R_RAX, 1, v, dec.has_rex);
            }
            // ---- LOOP / JRCXZ ----
            (0xE0, 0) | (0xE1, 0) | (0xE2, 0) => {
                self.regs[R_RCX] = self.regs[R_RCX].wrapping_sub(1);
                let take = match dec.op {
                    0xE0 => self.regs[R_RCX] != 0 && !self.flag(FLAG_ZF),
                    0xE1 => self.regs[R_RCX] != 0 && self.flag(FLAG_ZF),
                    _ => self.regs[R_RCX] != 0,
                };
                if take {
                    target = next_rip.wrapping_add(dec.imm as i8 as i64 as u64);
                }
            }
            (0xE3, 0) => {
                if self.regs[R_RCX] == 0 {
                    target = next_rip.wrapping_add(dec.imm as i8 as i64 as u64);
                }
            }
            // ---- IN/OUT imm8 ----
            (0xE4, 0) | (0xE5, 0) | (0xE6, 0) | (0xE7, 0) => {
                let port = dec.imm as u16;
                let sz = if dec.op == 0xE4 || dec.op == 0xE6 {
                    1
                } else if dec.op66 {
                    2
                } else {
                    4
                };
                match dec.op {
                    0xE4 | 0xE5 => {
                        let v = bus.port_read(port, sz)?;
                        self.write_reg(R_RAX, sz, v, dec.has_rex);
                    }
                    _ => {
                        let v = self.read_reg(R_RAX, sz, dec.has_rex);
                        bus.port_write(port, sz, v)?;
                    }
                }
            }
            // ---- CALL/JMP rel ----
            (0xE8, 0) => {
                self.push_value(bus, next_rip, 8)?;
                target = next_rip.wrapping_add(dec.imm as u32 as i32 as i64 as u64);
            }
            (0xE9, 0) => {
                target = next_rip.wrapping_add(dec.imm as u32 as i32 as i64 as u64);
            }
            (0xEB, 0) => {
                target = next_rip.wrapping_add(dec.imm as i8 as i64 as u64);
            }
            // ---- IN/OUT DX ----
            (0xEC, 0) | (0xED, 0) | (0xEE, 0) | (0xEF, 0) => {
                let port = (self.regs[R_RDX] & 0xffff) as u16;
                let sz = if dec.op == 0xEC || dec.op == 0xEE {
                    1
                } else if dec.op66 {
                    2
                } else {
                    4
                };
                match dec.op {
                    0xEC | 0xED => {
                        let v = bus.port_read(port, sz)?;
                        self.write_reg(R_RAX, sz, v, dec.has_rex);
                    }
                    _ => {
                        let v = self.read_reg(R_RAX, sz, dec.has_rex);
                        bus.port_write(port, sz, v)?;
                    }
                }
            }
            // ---- INT1 ----
            (0xF1, 0) => {
                return Err(self.raise(bus, 1, None, next_rip));
            }
            // ---- HLT ----
            (0xF4, 0) => {
                self.rip = next_rip;
                return Ok((Some(SliceOutcome::WaitingForInterrupt), 1));
            }
            // ---- CMC / CLC / STC / CLI / STI / CLD / STD ----
            (0xF5, 0) => {
                self.set_flag(FLAG_CF, !self.flag(FLAG_CF));
            }
            (0xF8, 0) => {
                self.set_flag(FLAG_CF, false);
            }
            (0xF9, 0) => {
                self.set_flag(FLAG_CF, true);
            }
            (0xFA, 0) => {
                self.set_flag(FLAG_IF, false);
            }
            (0xFB, 0) => {
                self.set_flag(FLAG_IF, true);
            }
            (0xFC, 0) => {
                self.set_flag(FLAG_DF, false);
            }
            (0xFD, 0) => {
                self.set_flag(FLAG_DF, true);
            }
            // ---- グループ3（0xF6/0xF7）----
            (0xF6, 0) => {
                self.group3(bus, dec, next_rip, 1)?;
            }
            (0xF7, 0) => {
                self.group3(bus, dec, next_rip, size)?;
            }
            // ---- グループ4（0xFE: INC/DEC r/m8）----
            (0xFE, 0) => match dec.reg {
                0 => {
                    let a = self.rm_read(bus, dec, next_rip, 1)?;
                    let r = a.wrapping_add(1) & 0xff;
                    self.flags_inc_dec(1, a, r, false);
                    self.rm_write(bus, dec, next_rip, 1, r)?;
                }
                1 => {
                    let a = self.rm_read(bus, dec, next_rip, 1)?;
                    let r = a.wrapping_sub(1) & 0xff;
                    self.flags_inc_dec(1, a, r, true);
                    self.rm_write(bus, dec, next_rip, 1, r)?;
                }
                _ => return Err(self.raise_ud(bus)),
            },
            // ---- グループ5（0xFF）----
            (0xFF, 0) => match dec.reg {
                0 => {
                    let a = self.rm_read(bus, dec, next_rip, size)?;
                    let r = a.wrapping_add(1) & mask_for(size);
                    self.flags_inc_dec(size, a, r, false);
                    self.rm_write(bus, dec, next_rip, size, r)?;
                }
                1 => {
                    let a = self.rm_read(bus, dec, next_rip, size)?;
                    let r = a.wrapping_sub(1) & mask_for(size);
                    self.flags_inc_dec(size, a, r, true);
                    self.rm_write(bus, dec, next_rip, size, r)?;
                }
                2 => {
                    let dest = self.rm_read(bus, dec, next_rip, 8)?;
                    self.push_value(bus, next_rip, 8)?;
                    target = dest;
                }
                4 => {
                    target = self.rm_read(bus, dec, next_rip, 8)?;
                }
                6 => {
                    let sz = if dec.op66 { 2 } else { 8 };
                    let v = self.rm_read(bus, dec, next_rip, sz)?;
                    self.push_value(bus, v, sz)?;
                }
                _ => return Err(self.raise_ud(bus)),
            },
            // ---- INS / OUTS ----
            (0x6C, 0) => {
                let (n, finished) = self.string_op(bus, dec, StrKind::Ins, 1)?;
                return self.finish_string(next_rip, n, finished);
            }
            (0x6D, 0) => {
                let sz = if dec.op66 { 2 } else { 4 };
                let (n, finished) = self.string_op(bus, dec, StrKind::Ins, sz)?;
                return self.finish_string(next_rip, n, finished);
            }
            (0x6E, 0) => {
                let (n, finished) = self.string_op(bus, dec, StrKind::Outs, 1)?;
                return self.finish_string(next_rip, n, finished);
            }
            (0x6F, 0) => {
                let sz = if dec.op66 { 2 } else { 4 };
                let (n, finished) = self.string_op(bus, dec, StrKind::Outs, sz)?;
                return self.finish_string(next_rip, n, finished);
            }
            // ---- 0x0F 系 ----
            (0x0F, op2) => {
                self.execute_0f(bus, dec, next_rip, op2, &mut target)?;
            }
            // ---- その他（x87 等）は未実装として明示的に失敗 ----
            _ => {
                return Err(GomaError::Unimplemented("x86_64: 未実装の命令").into());
            }
        }
        self.rip = target;
        Ok((None, 1))
    }

    /// 0x0F 系命令の実行。
    fn execute_0f(
        &mut self,
        bus: &mut AddressSpace,
        dec: &Decoded,
        next_rip: u64,
        op2: u8,
        target: &mut u64,
    ) -> StepResult<()> {
        let size = dec.op_size();
        match op2 {
            // UD2（decode で invalid 扱いのため、ここには到達しない想定）
            0x0B => return Err(self.raise_ud(bus)),
            // SYSCALL / RDTSC / GETSEC は未実装
            0x05 | 0x31 | 0x37 => {
                return Err(GomaError::Unimplemented("x86_64: SYSCALL/RDTSC/GETSEC").into());
            }
            // CLTS
            0x06 => {
                self.cr0 &= !CR0_TS;
            }
            // INVD / WBINVD（キャッシュが無いため NOP）
            0x08 | 0x09 => {}
            // PREFETCH / NOP ヒント
            0x0D | 0x18..=0x1F => {}
            // LAR / LSL は未実装
            0x02 | 0x03 => {
                return Err(GomaError::Unimplemented("x86_64: LAR/LSL").into());
            }
            // MOV CR / DR
            0x20 => {
                // MOV r, CR： 制御レジスタ → 汎用レジスタ。
                let cr = dec.reg as u8;
                match self.mov_from_cr(cr) {
                    Some(v) => self.write_reg(dec.rm, 8, v, dec.has_rex),
                    None => return Err(self.raise_ud(bus)),
                }
            }
            0x22 => {
                // MOV CR, r： 汎用レジスタ → 制御レジスタ。
                let cr = dec.reg as u8;
                let v = self.read_reg(dec.rm, 8, dec.has_rex);
                self.mov_to_cr(bus, cr, v)?;
            }
            0x21 | 0x23 => {
                return Err(GomaError::Unimplemented("x86_64: デバッグレジスタ").into());
            }
            // WRMSR / RDMSR
            0x30 => self.wrmsr(bus)?,
            0x32 => self.rdmsr(bus)?,
            // CMOVcc
            0x40..=0x4F => {
                let cc = op2 & 0xF;
                if self.condition(cc) {
                    let v = self.rm_read(bus, dec, next_rip, size)?;
                    self.write_reg(dec.reg, size, v, dec.has_rex);
                }
            }
            // EMMS は未実装（MMX）
            0x77 => {
                return Err(GomaError::Unimplemented("x86_64: MMX/EMMS").into());
            }
            // Jcc rel32
            0x80..=0x8F => {
                let cc = op2 & 0xF;
                if self.condition(cc) {
                    *target = next_rip.wrapping_add(dec.imm as u32 as i32 as i64 as u64);
                }
            }
            // SETcc
            0x90..=0x9F => {
                let cc = op2 & 0xF;
                let v = if self.condition(cc) { 1 } else { 0 };
                self.rm_write(bus, dec, next_rip, 1, v)?;
            }
            // PUSH/POP FS/GS（セレクタは 0 として扱う）
            0xA0 | 0xA8 => {
                self.push_value(bus, 0, 8)?;
            }
            0xA1 | 0xA9 => {
                let _ = self.pop_value(bus, 8)?;
            }
            // CPUID
            0xA2 => self.cpuid(),
            // BT / BTS / BTR / BTC
            0xA3 | 0xAB | 0xB3 | 0xBB => {
                let bit = self.read_reg(dec.reg, size, dec.has_rex) as i64;
                self.bt_op(bus, dec, next_rip, size, op2, bit)?;
            }
            // グループ15（フェンス類）
            0xAE => {
                self.group15(bus, dec)?;
            }
            // IMUL r, r/m
            0xAF => {
                let a = sign_extend(self.rm_read(bus, dec, next_rip, size)?, (size * 8) as u32);
                let b = sign_extend(self.read_reg(dec.reg, size, dec.has_rex), (size * 8) as u32);
                let full = (a as i128) * (b as i128);
                let r = full as u64 & mask_for(size);
                let fits = full == sign_extend(r, (size * 8) as u32) as i128;
                self.set_flag(FLAG_CF, !fits);
                self.set_flag(FLAG_OF, !fits);
                self.write_reg(dec.reg, size, r, dec.has_rex);
            }
            // CMPXCHG
            0xB0 | 0xB1 => {
                let sz = if op2 == 0xB0 { 1 } else { size };
                let acc = self.read_reg(R_RAX, sz, dec.has_rex);
                let dst = self.rm_read(bus, dec, next_rip, sz)?;
                let src = self.read_reg(dec.reg, sz, dec.has_rex);
                let r = self.alu_op(7, acc, dst, sz);
                let _ = r;
                if self.flag(FLAG_ZF) {
                    self.rm_write(bus, dec, next_rip, sz, src)?;
                } else {
                    self.write_reg(R_RAX, sz, dst, dec.has_rex);
                }
            }
            // MOVZX / MOVSX
            0xB6 | 0xB7 | 0xBE | 0xBF => {
                let src_size = if op2 == 0xB6 || op2 == 0xBE { 1 } else { 2 };
                let v = self.rm_read(bus, dec, next_rip, src_size)?;
                let extended = if op2 == 0xB6 || op2 == 0xB7 {
                    v & mask_for(src_size)
                } else {
                    sign_extend(v, (src_size * 8) as u32) as u64
                };
                self.write_reg(dec.reg, size, extended, dec.has_rex);
            }
            // グループ8（BT/BTS/BTR/BTC imm8）
            0xBA => {
                let bit = dec.imm as i8 as i64;
                let sub = dec.reg as u8;
                let op = match sub {
                    4 => 0xA3,
                    5 => 0xAB,
                    6 => 0xB3,
                    7 => 0xBB,
                    _ => return Err(self.raise_ud(bus)),
                };
                self.bt_op(bus, dec, next_rip, size, op, bit)?;
            }
            // XADD
            0xC0 | 0xC1 => {
                let sz = if op2 == 0xC0 { 1 } else { size };
                let a = self.rm_read(bus, dec, next_rip, sz)?;
                let b = self.read_reg(dec.reg, sz, dec.has_rex);
                let r = a.wrapping_add(b) & mask_for(sz);
                self.flags_add_sub(sz, a, b, r, false, 0);
                self.rm_write(bus, dec, next_rip, sz, r)?;
                self.write_reg(dec.reg, sz, a, dec.has_rex);
            }
            // BSWAP
            0xC8..=0xCF => {
                let idx = (op2 & 7) as usize + if dec.rex_b() { 8 } else { 0 };
                let v = self.regs[idx];
                self.regs[idx] = v.swap_bytes();
            }
            // 0x0F 00 グループ6（SLDT/STR/LLDT/LTR/VERR/VERW）
            0x00 => {
                self.group6(bus, dec, next_rip)?;
            }
            // 0x0F 01 グループ7（SGDT/SIDT/LGDT/LIDT/SMSW/LMSW/INVLPG/SWAPGS）
            0x01 => {
                self.group7(bus, dec, next_rip)?;
            }
            // SSE4（0x0F 38/3A）等、その他は未実装
            _ => {
                return Err(GomaError::Unimplemented("x86_64: 未実装の0x0F命令").into());
            }
        }
        Ok(())
    }

    /// BT/BTS/BTR/BTC（op2: 0xA3=BT, 0xAB=BTS, 0xB3=BTR, 0xBB=BTC）。
    fn bt_op(
        &mut self,
        bus: &mut AddressSpace,
        dec: &Decoded,
        next_rip: u64,
        size: u8,
        op2: u8,
        bit: i64,
    ) -> StepResult<()> {
        if dec.mod_bits == 3 {
            // レジスタ形式： ビット番号はオペランドサイズでマスク。
            let bits = (size * 8) as i64;
            let idx = bit.rem_euclid(bits);
            let v = self.read_reg(dec.rm, size, dec.has_rex);
            let cf = (v >> idx) & 1 != 0;
            self.set_flag(FLAG_CF, cf);
            match op2 {
                0xAB => self.write_reg(dec.rm, size, v | (1u64 << idx), dec.has_rex),
                0xB3 => self.write_reg(dec.rm, size, v & !(1u64 << idx), dec.has_rex),
                0xBB => self.write_reg(dec.rm, size, v ^ (1u64 << idx), dec.has_rex),
                _ => {}
            }
            Ok(())
        } else {
            // メモリ形式： ビット番号からバイトアドレスを決める。
            let ea = self.compute_ea(dec, next_rip).unwrap();
            let byte_off = bit.div_euclid(8);
            let bit_in_byte = bit.rem_euclid(8) as u64;
            let addr = ea.wrapping_add(byte_off as u64);
            let byte = self.read_mem(bus, addr, 1, Access::Read)?;
            let cf = (byte >> bit_in_byte) & 1 != 0;
            self.set_flag(FLAG_CF, cf);
            match op2 {
                0xAB => self.write_mem(bus, addr, 1, byte | (1u64 << bit_in_byte))?,
                0xB3 => self.write_mem(bus, addr, 1, byte & !(1u64 << bit_in_byte))?,
                0xBB => self.write_mem(bus, addr, 1, byte ^ (1u64 << bit_in_byte))?,
                _ => {}
            }
            Ok(())
        }
    }

    /// 0x0F 00 グループ6。
    fn group6(
        &mut self,
        bus: &mut AddressSpace,
        dec: &Decoded,
        next_rip: u64,
    ) -> StepResult<()> {
        match dec.reg {
            0 | 1 => {
                // SLDT / STR： セグメントモデルが無いため 0 を返す。
                self.rm_write(bus, dec, next_rip, 2, 0)?;
            }
            2 | 3 => {
                // LLDT / LTR： 受け付けて無視する（文書化された簡略化）。
                let _ = self.rm_read(bus, dec, next_rip, 2)?;
            }
            4 | 5 => {
                // VERR / VERW： フラットセグメントは読み書き可として ZF=1。
                let _ = self.rm_read(bus, dec, next_rip, 2)?;
                self.set_flag(FLAG_ZF, true);
            }
            _ => return Err(self.raise_ud(bus)),
        }
        Ok(())
    }

    /// 0x0F 01 グループ7。
    fn group7(
        &mut self,
        bus: &mut AddressSpace,
        dec: &Decoded,
        next_rip: u64,
    ) -> StepResult<()> {
        if dec.mod_bits == 3 {
            // レジスタ形式： SWAPGS（0F 01 F8）、RDTSCP（F9）は未実装。
            match dec.modrm {
                0xF8 => {
                    std::mem::swap(&mut self.gs_base, &mut self.kernel_gs_base);
                    Ok(())
                }
                0xF9 => Err(GomaError::Unimplemented("x86_64: RDTSCP").into()),
                0xC8..=0xCF => Err(GomaError::Unimplemented("x86_64: MONITOR/MWAIT/XGETBV").into()),
                _ => Err(self.raise_ud(bus)),
            }
        } else {
            match dec.reg {
                0 => {
                    // SGDT
                    let ea = self.compute_ea(dec, next_rip).unwrap();
                    let desc_size = if dec.op66 { 6 } else { 10 };
                    let pa = self.translate(bus, ea, Access::Write)?;
                    bus.write(pa, 2, self.gdtr_limit as u64)?;
                    if desc_size == 10 {
                        bus.write(pa + 2, 8, self.gdtr_base)?;
                    } else {
                        bus.write(pa + 2, 4, self.gdtr_base & 0xffff_ffff)?;
                    }
                    Ok(())
                }
                1 => {
                    // SIDT
                    let ea = self.compute_ea(dec, next_rip).unwrap();
                    let desc_size = if dec.op66 { 6 } else { 10 };
                    let pa = self.translate(bus, ea, Access::Write)?;
                    bus.write(pa, 2, self.idtr_limit as u64)?;
                    if desc_size == 10 {
                        bus.write(pa + 2, 8, self.idtr_base)?;
                    } else {
                        bus.write(pa + 2, 4, self.idtr_base & 0xffff_ffff)?;
                    }
                    Ok(())
                }
                2 => {
                    // LGDT
                    let ea = self.compute_ea(dec, next_rip).unwrap();
                    let pa = self.translate(bus, ea, Access::Read)?;
                    let limit = bus.read(pa, 2)? as u16;
                    let base = if dec.op66 {
                        bus.read(pa + 2, 4)? & 0x00ff_ffff
                    } else {
                        bus.read(pa + 2, 8)?
                    };
                    self.gdtr_limit = limit;
                    self.gdtr_base = base;
                    Ok(())
                }
                3 => {
                    // LIDT
                    let ea = self.compute_ea(dec, next_rip).unwrap();
                    let pa = self.translate(bus, ea, Access::Read)?;
                    let limit = bus.read(pa, 2)? as u16;
                    let base = if dec.op66 {
                        bus.read(pa + 2, 4)? & 0x00ff_ffff
                    } else {
                        bus.read(pa + 2, 8)?
                    };
                    self.idtr_limit = limit;
                    self.idtr_base = base;
                    Ok(())
                }
                4 => {
                    // SMSW
                    self.rm_write(bus, dec, next_rip, 2, self.cr0 & 0xffff)?;
                    Ok(())
                }
                6 => {
                    // LMSW： CR0 の下位4ビットのうち PE 以外を書き換える。
                    let v = self.rm_read(bus, dec, next_rip, 2)?;
                    self.cr0 = (self.cr0 & !0xE) | (v & 0xE);
                    Ok(())
                }
                7 => {
                    // INVLPG： TLBが無いため NOP。
                    Ok(())
                }
                _ => Err(self.raise_ud(bus)),
            }
        }
    }

    /// 0x0F AE グループ15（フェンス類）。
    fn group15(&mut self, bus: &mut AddressSpace, dec: &Decoded) -> StepResult<()> {
        if dec.mod_bits == 3 {
            match dec.modrm {
                0xE8 | 0xF0 | 0xF8 => Ok(()), // LFENCE / MFENCE / SFENCE は単一コアで NOP
                _ => Err(self.raise_ud(bus)),
            }
        } else {
            match dec.reg {
                0 | 1 | 2 | 3 => Err(GomaError::Unimplemented("x86_64: FXSAVE/FXRSTOR/LDMXCSR/STMXCSR").into()),
                5 | 6 => Ok(()), // LFENCE / MFENCE
                7 => Ok(()),     // SFENCE / CLFLUSH は NOP（キャッシュ無し）
                _ => Err(self.raise_ud(bus)),
            }
        }
    }
}

/// 符号拡張（`bits` ビットの値を64ビットへ）。
fn sign_extend(value: u64, bits: u32) -> i64 {
    debug_assert!(bits >= 1 && bits <= 64);
    if bits >= 64 {
        value as i64
    } else {
        ((value << (64 - bits)) as i64) >> (64 - bits)
    }
}
