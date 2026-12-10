//! ステージ1 MMU（設計書 §5.2： 4KBグラニュール、48bit VAまで）。
//!
//! 仕様（ARM ARM D5章）に沿ったテーブルウォーク。TLBは派生状態であり、
//! TTBR/TCR/SCTLR/MAIR の書き込みと TLBI で全消去する単純な方式を取る
//! （部分無効化の最適化は意味論を変えない範囲で後から足せる）。
//! AF=0 のエントリはキャッシュしない（アクセスフラグフォルトの経路を
//! 常にウォーク側で処理するため）。

use crate::error::GomaError;
use crate::machine::bus::AddressSpace;
use super::Arm64Core;

/// メモリアクセスの失敗。例外を既に取った場合は `ExceptionTaken`。
pub enum MemErr {
    ExceptionTaken,
    Engine(GomaError),
}

/// 例外を取らないメモリアクセス（JITヘルパ用）の失敗。
/// 変換フォルトは内容をそのまま返し、例外を取るかどうかは呼び出し側が決める。
pub enum JitMemErr {
    Fault(TransFault),
    Engine(GomaError),
}

impl From<GomaError> for MemErr {
    fn from(e: GomaError) -> Self {
        MemErr::Engine(e)
    }
}

#[derive(Clone)]
pub struct TlbEntry {
    va_base: u64,
    pages: u64,
    pa_base: u64,
    asid: u16,
    global: bool,
    ap_ro: bool,   // AP[2]
    ap_el0: bool,  // AP[1]
    pxn: bool,
    uxn: bool,
    level: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Perm {
    Read,
    Write,
    Exec,
}

/// 変換フォルトの内容（FSCとレベル）。decode側がESRへ組み立てる。
#[derive(Debug)]
pub struct TransFault {
    pub fsc: u64,
    pub level: u64,
}

const FSC_ADDR_SIZE: u64 = 0b000000;
const FSC_TRANSLATION: u64 = 0b000100;
const FSC_ACCESS_FLAG: u64 = 0b001000;
const FSC_PERMISSION: u64 = 0b001100;
pub const FSC_ALIGNMENT: u64 = 0b100001;

struct TcrInfo {
    t0sz: u64,
    t1sz: u64,
    epd0: bool,
    epd1: bool,
    tg0_4k: bool,
    tg1_4k: bool,
    tbi0: bool,
    tbi1: bool,
    asid16: bool,
    a1: bool,
}

fn parse_tcr(tcr: u64) -> TcrInfo {
    TcrInfo {
        t0sz: tcr & 0x3F,
        t1sz: (tcr >> 16) & 0x3F,
        epd0: tcr & (1 << 7) != 0,
        epd1: tcr & (1 << 23) != 0,
        tg0_4k: (tcr >> 14) & 0x3 == 0,
        tg1_4k: (tcr >> 30) & 0x3 == 2,
        tbi0: tcr & (1 << 37) != 0,
        tbi1: tcr & (1 << 38) != 0,
        asid16: tcr & (1 << 36) != 0,
        a1: tcr & (1 << 22) != 0,
    }
}

impl Arm64Core {
    fn mmu_on(&self) -> bool {
        self.sys.sctlr_el1 & 1 != 0
    }

    fn current_asid(&self, tcr: &TcrInfo) -> u16 {
        let ttbr = if tcr.a1 {
            self.sys.ttbr1_el1
        } else {
            self.sys.ttbr0_el1
        };
        if tcr.asid16 {
            (ttbr >> 48) as u16
        } else {
            (ttbr >> 48) as u8 as u16
        }
    }

    /// TLB とそのフロントキャッシュを全消去する。TTBR/TCR/SCTLR/MAIR の
    /// 書き込み・TLBI・状態復元の共通契機（従来の `tlb.clear()` の置き換え）。
    pub(crate) fn flush_tlb(&mut self) {
        self.tlb.clear();
        self.tlb_front = None;
    }

    /// 指定VAを管轄するTTBRの現在値を返す（walk と同じ選択規則）。
    /// JIT のブロックキーの構成要素であり、変換そのものは行わない。
    /// MMU無効時は 0（恒等写像レジームの番兵）。
    pub(crate) fn ttbr_for(&self, va: u64) -> u64 {
        if !self.mmu_on() {
            return 0;
        }
        let tcr = parse_tcr(self.sys.tcr_el1);
        let any_tbi = tcr.tbi0 || tcr.tbi1;
        let top_bits: u32 = if any_tbi { 56 } else { 64 };
        let check_va = if any_tbi { va & 0x00FF_FFFF_FFFF_FFFF } else { va };
        let va_bits1 = 64 - tcr.t1sz;
        let use_ttbr1 = if va_bits1 >= top_bits as u64 {
            false
        } else {
            let n = top_bits as u64 - va_bits1;
            let ones = (1u64 << n) - 1;
            (check_va >> va_bits1) & ((1u64 << n) - 1) == ones
        };
        if use_ttbr1 {
            self.sys.ttbr1_el1
        } else {
            self.sys.ttbr0_el1
        }
    }

    /// JIT形成時の ASID 台帳用の判定（第4段改訂： ASIDE1精密化）。
    /// 開始VAの変換エントリが global なら None（ASIDE1 の対象外。
    /// ARM ARM： ASIDE1 はその ASID の非 global エントリだけを無効化し、
    /// global エントリは ASID を問わず残る。Linux のカーネル写像は
    /// global、ユーザ写像は非 global である）。非 global なら
    /// Some(現在のASID)。MMU無効時も None（恒等写像レジームには
    /// TLB エントリが無いため）。
    /// 形成直後に呼ぶこと（translate 済みで TLB フロントに対象エントリ
    /// がある前提）。エントリが見つからない場合は安全側に倒して
    /// Some を返す（落とし過ぎは再形成で済むが、落とし漏れは陳腐化に
    /// なるため）。
    pub(crate) fn jit_form_asid(&self, va: u64) -> Option<u16> {
        if !self.mmu_on() {
            return None;
        }
        if self.tlb_entry_global(va).unwrap_or(false) {
            return None;
        }
        let tcr = parse_tcr(self.sys.tcr_el1);
        Some(self.current_asid(&tcr))
    }

    /// 指定VAの TLB エントリが global かどうか。translate と同じ判定
    /// （範囲＋ASID/global）でフロントキャッシュ→TLB の順に探す。
    /// エントリが無ければ None。
    pub(crate) fn tlb_entry_global(&self, va: u64) -> Option<bool> {
        let tcr = parse_tcr(self.sys.tcr_el1);
        let asid = self.current_asid(&tcr);
        let matches = |e: &TlbEntry| {
            va >= e.va_base
                && va < e.va_base + e.pages * 4096
                && (e.global || e.asid == asid)
        };
        if let Some(e) = &self.tlb_front {
            if matches(e) {
                return Some(e.global);
            }
        }
        self.tlb_lookup(va, self.current_el).map(|e| e.global)
    }

    /// 仮想アドレス変換。成功時は物理アドレス、失敗時はフォルト内容を返す。
    pub fn translate(
        &mut self,
        bus: &mut AddressSpace,
        va: u64,
        perm: Perm,
        unpriv: bool,
    ) -> Result<u64, TransFault> {
        if !self.mmu_on() {
            return Ok(va);
        }
        let el = self.current_el;
        // フロントキャッシュ（直近エントリ1件）。連続アクセスの大半は
        // 同一ページに集中するため、Vec 走査の前にここで受ける。
        // 判定条件は tlb_lookup と同一（範囲＋ASID/global）であり、
        // 無効化契機も TLB 本体と同一（flush_tlb）。
        if let Some(e) = self.tlb_front.clone() {
            let tcr = parse_tcr(self.sys.tcr_el1);
            let asid = self.current_asid(&tcr);
            if va >= e.va_base && va < e.va_base + e.pages * 4096 && (e.global || e.asid == asid) {
                self.check_perm(&e, perm, unpriv)?;
                let offset = va - e.va_base;
                return Ok(e.pa_base + offset);
            }
        }
        // TLB検索
        if let Some(e) = self.tlb_lookup(va, el) {
            self.check_perm(&e, perm, unpriv)?;
            let offset = va - e.va_base;
            let pa = e.pa_base + offset;
            self.tlb_front = Some(e);
            return Ok(pa);
        }
        let (pa, entry) = self.walk(bus, va, perm, unpriv)?;
        if let Some(e) = entry {
            // TLBは上限付きキャッシュとする（杯杯になったら全消去してよい：
            // 実機でもTLBエントリは任意に追い出されうる）。無制限に溜めると
            // 線形走査が起動全体を支配的に遅くするため。
            if self.tlb.len() >= 512 {
                self.flush_tlb();
            }
            self.tlb_front = Some(e.clone());
            self.tlb.push(e);
        }
        Ok(pa)
    }

    fn tlb_lookup(&self, va: u64, _el: u8) -> Option<TlbEntry> {
        let tcr = parse_tcr(self.sys.tcr_el1);
        let asid = self.current_asid(&tcr);
        // 新しいエントリほど再利用されやすいので後方から探す。
        self.tlb
            .iter()
            .rev()
            .find(|e| {
                va >= e.va_base
                    && va < e.va_base + e.pages * 4096
                    && (e.global || e.asid == asid)
            })
            .cloned()
    }

    /// 権限検査。`unpriv` は LDTR/STTR 等の非特権アクセス（EL1からEL0権限で触る）。
    fn check_perm(&self, e: &TlbEntry, perm: Perm, unpriv: bool) -> Result<(), TransFault> {
        let el = self.current_el;
        let sctlr = self.sys.sctlr_el1;
        let wxn = sctlr & (1 << 19) != 0;
        let writable = !e.ap_ro;
        let fault = TransFault {
            fsc: FSC_PERMISSION + e.level as u64,
            level: e.level as u64,
        };
        // アクセス主体の決定： EL0から、またはEL1からの非特権アクセスは
        // 「ユーザー権限」で評価する。ただしUAO=1の非特権アクセスは特権扱い。
        let as_user = el == 0 || (unpriv && !self.uao);
        if as_user {
            if !e.ap_el0 {
                return Err(fault);
            }
            match perm {
                Perm::Read => {}
                Perm::Write => {
                    if e.ap_ro {
                        return Err(fault);
                    }
                }
                Perm::Exec => {
                    if e.uxn || (wxn && writable) {
                        return Err(fault);
                    }
                }
            }
        } else {
            match perm {
                Perm::Read | Perm::Write => {
                    // PAN: 特権側からのユーザーページへの通常アクセスを禁止
                    if e.ap_el0 && self.pan && !unpriv {
                        return Err(fault);
                    }
                    if perm == Perm::Write && e.ap_ro {
                        return Err(fault);
                    }
                }
                Perm::Exec => {
                    if e.pxn || (wxn && writable) {
                        return Err(fault);
                    }
                }
            }
        }
        Ok(())
    }

    /// ページテーブルウォーク。物理アドレスと（AF=1なら）TLBエントリを返す。
    fn walk(
        &mut self,
        bus: &mut AddressSpace,
        va: u64,
        perm: Perm,
        unpriv: bool,
    ) -> Result<(u64, Option<TlbEntry>), TransFault> {
        let tcr = parse_tcr(self.sys.tcr_el1);
        let any_tbi = tcr.tbi0 || tcr.tbi1;
        let top_bits: u32 = if any_tbi { 56 } else { 64 };
        let check_va = if any_tbi { va & 0x00FF_FFFF_FFFF_FFFF } else { va };

        // TTBRの選択
        let va_bits1 = 64 - tcr.t1sz;
        let use_ttbr1 = if va_bits1 >= top_bits as u64 {
            false
        } else {
            let ones = (1u64 << (top_bits as u64 - va_bits1)) - 1;
            (check_va >> va_bits1) & ((1u64 << (top_bits as u64 - va_bits1)) - 1) == ones
        };
        let (ttbr, va_bits, epd, tg_4k) = if use_ttbr1 {
            (self.sys.ttbr1_el1, va_bits1, tcr.epd1, tcr.tg1_4k)
        } else {
            (self.sys.ttbr0_el1, 64 - tcr.t0sz, tcr.epd0, tcr.tg0_4k)
        };
        if !tg_4k {
            // IDで報告していないグラニュール。ゲストが設定すること自体が
            // 仕様外だが、フォルトではなくエンジン側で明示する。
            return Err(TransFault {
                fsc: FSC_TRANSLATION,
                level: 0,
            });
        }
        if epd {
            return Err(TransFault {
                fsc: FSC_TRANSLATION,
                level: 0,
            });
        }
        // 範囲検査（TTBR0側： VAが大きすぎる場合はアドレスサイズフォルト）
        if !use_ttbr1 && va_bits < 64 && check_va >= (1u64 << va_bits) {
            return Err(TransFault {
                fsc: FSC_ADDR_SIZE,
                level: 0,
            });
        }
        if va_bits > 48 {
            // 4KBグラニュールで扱えるVAは48bitまで（IDでもそのように報告）。
            return Err(TransFault {
                fsc: FSC_TRANSLATION,
                level: 0,
            });
        }
        let idx_va = check_va & ((1u64 << va_bits) - 1);

        let levels_needed = (va_bits - 12 + 8) / 9; // ceil((va_bits-12)/9)
        let start_level: u8 = (4 - levels_needed) as u8;
        let asid = self.current_asid(&tcr);

        let mut table_pa = ttbr & 0x0000_FFFF_FFFF_F000;
        let mut ap_table_ro = false;
        let mut ap_table_no_el0 = false;
        let mut pxn_table = false;
        let mut uxn_table = false;
        let mut level = start_level;
        loop {
            let shift = 12 + 9 * (3 - level as u64);
            let index = (idx_va >> shift) & 0x1FF;
            let desc_addr = table_pa + index * 8;
            // 注: テーブル自体へのバスエラーも変換フォルトとして報告する
            // （外部アボートの詳細化はしていない）。
            let desc = match bus.read(desc_addr, 8) {
                Ok(v) => v,
                Err(_) => {
                    return Err(TransFault {
                        fsc: FSC_TRANSLATION + level as u64,
                        level: level as u64,
                    })
                }
            };
            let kind = desc & 0x3;
            if kind == 0b00 || kind == 0b10 || (level == 3 && kind != 0b11) {
                return Err(TransFault {
                    fsc: FSC_TRANSLATION + level as u64,
                    level: level as u64,
                });
            }
            if kind == 0b11 && level < 3 {
                // テーブルディスクリプタ
                ap_table_ro = ap_table_ro || (desc >> 62) & 1 != 0;
                ap_table_no_el0 = ap_table_no_el0 || (desc >> 61) & 1 != 0;
                pxn_table = pxn_table || (desc >> 59) & 1 != 0;
                uxn_table = uxn_table || (desc >> 60) & 1 != 0;
                table_pa = desc & 0x0000_FFFF_FFFF_F000;
                level += 1;
                continue;
            }
            // リーフ（ページまたはブロック）
            let is_block = kind == 0b01 && level < 3;
            let block_bits: u64 = if is_block {
                12 + 9 * (3 - level as u64)
            } else {
                12
            };
            let pa_mask: u64 = if is_block {
                !0u64 << block_bits
            } else {
                !0u64 << 12
            };
            let pa_base = desc & 0x0000_FFFF_FFFF_F000 & pa_mask;
            let offset = va & ((1u64 << block_bits) - 1);
            let af = (desc >> 10) & 1 != 0;
            if !af {
                return Err(TransFault {
                    fsc: FSC_ACCESS_FLAG + level as u64,
                    level: level as u64,
                });
            }
            let entry = TlbEntry {
                va_base: va & !((1u64 << block_bits) - 1),
                pages: 1 << (block_bits - 12),
                pa_base,
                asid,
                global: (desc >> 11) & 1 == 0,
                ap_ro: (desc >> 7) & 1 != 0 || ap_table_ro,
                ap_el0: ((desc >> 6) & 1 != 0) && !ap_table_no_el0,
                pxn: (desc >> 53) & 1 != 0 || pxn_table,
                uxn: (desc >> 54) & 1 != 0 || uxn_table,
                level,
            };
            self.check_perm(&entry, perm, unpriv)?;
            let pa = pa_base + offset;
            return Ok((pa, Some(entry)));
        }
    }

    /// AT命令の実行（PAR_EL1へ結果を書く）。
    pub fn at_translate(
        &mut self,
        bus: &mut AddressSpace,
        va: u64,
        write: bool,
        el0: bool,
    ) -> Result<(), GomaError> {
        let saved_el = self.current_el;
        if el0 {
            self.current_el = 0;
        }
        let perm = if write { Perm::Write } else { Perm::Read };
        let result = self.translate(bus, va, perm, false);
        self.current_el = saved_el;
        match result {
            Ok(pa) => {
                // PAR: F=0, PA[47:12], Attr は簡略化して 0（メモリ属性の詳細は
                // 返さない。カーネルの AT 利用箇所は PA と F のみを見る）。
                self.sys.par_el1 = pa & 0x0000_FFFF_FFFF_F000;
            }
            Err(f) => {
                self.sys.par_el1 = 1 | ((f.fsc & 0x3F) << 1);
            }
        }
        Ok(())
    }

    // ---------- メモリアクセス（例外処理込み） ----------

    /// データ読み取り。フォルト時は例外を取り `ExceptionTaken` を返す。
    /// ページを跨ぐアクセスはバイト単位に分解する（VA連続でもPA連続とは
    /// 限らないため。跨ぎは稀な経路なので速度は犠牲にしてよい）。
    pub fn read_mem(
        &mut self,
        bus: &mut AddressSpace,
        va: u64,
        size: u8,
        unpriv: bool,
    ) -> Result<u64, MemErr> {
        self.read_mem_iss(bus, va, size, unpriv, None)
    }

    /// ISV情報付きの読み取り（ロード/ストア命令のESR用）。
    pub fn read_mem_iss(
        &mut self,
        bus: &mut AddressSpace,
        va: u64,
        size: u8,
        unpriv: bool,
        iss: Option<u64>,
    ) -> Result<u64, MemErr> {
        if (va & 0xFFF) + size as u64 > 0x1000 && size > 1 {
            let mut v: u64 = 0;
            for i in 0..size as u64 {
                let b = self.read_mem(bus, va + i, 1, unpriv)?;
                v |= b << (8 * i);
            }
            return Ok(v);
        }
        let pa = match self.translate(bus, va, Perm::Read, unpriv) {
            Ok(pa) => pa,
            Err(f) => {
                self.data_abort(va, f, false, iss);
                return Err(MemErr::ExceptionTaken);
            }
        };
        match bus.read(pa, size) {
            Ok(v) => Ok(v),
            Err(e) => Err(MemErr::Engine(e)),
        }
    }

    /// データ書き込み。
    pub fn write_mem(
        &mut self,
        bus: &mut AddressSpace,
        va: u64,
        size: u8,
        value: u64,
        unpriv: bool,
    ) -> Result<(), MemErr> {
        self.write_mem_iss(bus, va, size, value, unpriv, None)
    }

    /// JITヘルパ用： 例外を取らずに読む。意味論は `read_mem` と同一
    /// （ページ跨ぎのバイト分解を含む）で、フォルト時は例外を取らずに
    /// 内容を返す。JITブロックの外では使わない（§8段階3）。
    pub fn try_read_mem(
        &mut self,
        bus: &mut AddressSpace,
        va: u64,
        size: u8,
        unpriv: bool,
    ) -> Result<u64, JitMemErr> {
        if (va & 0xFFF) + size as u64 > 0x1000 && size > 1 {
            let mut v: u64 = 0;
            for i in 0..size as u64 {
                let b = self.try_read_mem(bus, va + i, 1, unpriv)?;
                v |= b << (8 * i);
            }
            return Ok(v);
        }
        let pa = self
            .translate(bus, va, Perm::Read, unpriv)
            .map_err(JitMemErr::Fault)?;
        bus.read(pa, size).map_err(JitMemErr::Engine)
    }

    /// JITヘルパ用： 例外を取らずに書く。意味論は `write_mem` と同一。
    pub fn try_write_mem(
        &mut self,
        bus: &mut AddressSpace,
        va: u64,
        size: u8,
        value: u64,
        unpriv: bool,
    ) -> Result<(), JitMemErr> {
        self.jit_note_store(va);
        if (va & 0xFFF) + size as u64 > 0x1000 && size > 1 {
            for i in 0..size as u64 {
                self.try_write_mem(bus, va + i, 1, (value >> (8 * i)) & 0xFF, unpriv)?;
            }
            return Ok(());
        }
        let pa = self
            .translate(bus, va, Perm::Write, unpriv)
            .map_err(JitMemErr::Fault)?;
        bus.write(pa, size, value).map_err(JitMemErr::Engine)
    }

    /// ISV情報付きの書き込み。
    pub fn write_mem_iss(
        &mut self,
        bus: &mut AddressSpace,
        va: u64,
        size: u8,
        value: u64,
        unpriv: bool,
        iss: Option<u64>,
    ) -> Result<(), MemErr> {
        // JITコードページへの書き込みはブロックを無効化する（§8段階3）。
        self.jit_note_store(va);
        if (va & 0xFFF) + size as u64 > 0x1000 && size > 1 {
            for i in 0..size as u64 {
                self.write_mem(bus, va + i, 1, (value >> (8 * i)) & 0xFF, unpriv)?;
            }
            return Ok(());
        }
        let pa = match self.translate(bus, va, Perm::Write, unpriv) {
            Ok(pa) => pa,
            Err(f) => {
                self.data_abort(va, f, true, iss);
                return Err(MemErr::ExceptionTaken);
            }
        };
        match bus.write(pa, size, value) {
            Ok(()) => Ok(()),
            Err(e) => Err(MemErr::Engine(e)),
        }
    }

    /// 128bit読み取り（SIMD用）。
    pub fn read_mem128(
        &mut self,
        bus: &mut AddressSpace,
        va: u64,
        unpriv: bool,
    ) -> Result<u128, MemErr> {
        let lo = self.read_mem(bus, va, 8, unpriv)?;
        let hi = self.read_mem(bus, va + 8, 8, unpriv)?;
        Ok(lo as u128 | ((hi as u128) << 64))
    }

    /// 128bit書き込み（SIMD用）。
    pub fn write_mem128(
        &mut self,
        bus: &mut AddressSpace,
        va: u64,
        value: u128,
        unpriv: bool,
    ) -> Result<(), MemErr> {
        self.write_mem(bus, va, 8, value as u64, unpriv)?;
        self.write_mem(bus, va + 8, 8, (value >> 64) as u64, unpriv)?;
        Ok(())
    }

    /// 命令フェッチ。フォルト時は命令アボートを取る。
    pub fn fetch(&mut self, bus: &mut AddressSpace, va: u64) -> Result<u32, MemErr> {
        if va & 0x3 != 0 {
            // PCアライメントフォルト（EC=0x22）
            let esr = Self::sync_esr(0x22, 0, true);
            let pc = self.cur_pc;
            self.take_exception(super::ExKind::Sync, esr, Some(va), pc);
            return Err(MemErr::ExceptionTaken);
        }
        let pa = match self.translate(bus, va, Perm::Exec, false) {
            Ok(pa) => pa,
            Err(f) => {
                let ec = if self.current_el == 0 { 0x20 } else { 0x21 };
                let iss = f.fsc & 0x3F;
                let esr = Self::sync_esr(ec, iss, true);
                let pc = self.cur_pc;
                self.take_exception(super::ExKind::Sync, esr, Some(va), pc);
                return Err(MemErr::ExceptionTaken);
            }
        };
        match bus.read(pa, 4) {
            Ok(v) => Ok(v as u32),
            Err(e) => Err(MemErr::Engine(e)),
        }
    }

    /// データアボートを取る。`iss_extra` は ISV 情報（ロード/ストア命令用）。
    pub fn data_abort(
        &mut self,
        va: u64,
        f: TransFault,
        is_write: bool,
        iss_extra: Option<u64>,
    ) {
        let ec = if self.current_el == 0 { 0x24 } else { 0x25 };
        let mut iss = f.fsc & 0x3F;
        if is_write {
            iss |= 1 << 6; // WNR
        }
        if let Some(extra) = iss_extra {
            iss |= extra;
        }
        let esr = Self::sync_esr(ec, iss, true);
        let pc = self.cur_pc;
        self.take_exception(super::ExKind::Sync, esr, Some(va), pc);
    }

    /// アライメントフォルト（データ側、ECはデータアボートと同じで FSC=0b100001）。
    pub fn alignment_fault(&mut self, va: u64, is_write: bool) {
        let f = TransFault {
            fsc: FSC_ALIGNMENT,
            level: 0,
        };
        self.data_abort(va, f, is_write, None);
    }

    /// SPアライメントフォルト（EC=0x26）。
    pub fn sp_alignment_fault(&mut self, va: u64) {
        let esr = Self::sync_esr(0x26, 0, true);
        let pc = self.cur_pc;
        self.take_exception(super::ExKind::Sync, esr, Some(va), pc);
    }
}
