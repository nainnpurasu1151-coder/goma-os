//! GICv3相当の割り込みコントローラ（設計書 §3.3： 実体はコア側アダプタが担う）。
//!
//! 単一CPU・LPIなし・セキュリティ拡張は「セキュア側が既に設定済みで
//! ノンセキュア側から見える範囲だけを再現する」最小モデル。
//! - Distributor（SPI 32..1023）と Redistributor（SGI/PPI 0..31）のMMIOフレームを
//!   `BusDevice` として公開し、CPUインタフェース（ICC_*）はシステムレジスタ経由で
//!   コア本体がここへアクセスする。共有は `Rc<RefCell<>>` ハンドル経由のみで、
//!   デバイス同士の直接参照は生まれない（§3.2の仲介はマシン層の組み立て時に行う）。
//! - 書き込みは同期的に反映されるため、GICD_CTLR.RWP / GICR_CTLR.RWP は常に0を読む。
//!   実ハードウェアのポーリングループ（Linuxのgic-v3ドライバ）はこれで抜ける。
//! - GICR_WAKER は ProcessorSleep の書き込みに ChildrenAsleep を連動させる
//!   （実機のポーリング条件「ChildrenAsleep==0で起床完了」を満たすための仕様的再現）。

use std::cell::RefCell;
use std::rc::Rc;

use crate::error::{GomaError, Result};
use crate::machine::bus::BusDevice;

/// サポートする最大INTID数（32本×32 = 1024本ぶんのレジスタファイルを持つ）。
pub const MAX_INTID: usize = 1024;
/// スプリアス割り込みのINTID。
pub const SPURIOUS: u32 = 1023;

fn bit(word: &[u32; 32], intid: usize) -> bool {
    word[intid / 32] & (1u32 << (intid % 32)) != 0
}
fn set_bit(word: &mut [u32; 32], intid: usize, value: bool) {
    if value {
        word[intid / 32] |= 1u32 << (intid % 32);
    } else {
        word[intid / 32] &= !(1u32 << (intid % 32));
    }
}

#[derive(Clone)]
pub struct GicV3 {
    // ---- Distributor ----
    gicd_ctlr: u32,
    // SPI側（INTID 32..1023。0..31のビットは使わない）
    d_enable: [u32; 32],
    d_pend: [u32; 32],   // エッジ型のラッチ。レベル型は線の状態から合成する
    d_active: [u32; 32],
    d_group: [u32; 32],  // 1 = グループ1
    d_prio: [u8; MAX_INTID],
    d_config: [u32; 64], // INTIDあたり2ビット（0b00=レベル, 0b10=エッジ）
    d_router: [u64; MAX_INTID],
    spi_level: [bool; MAX_INTID], // マシン層の割り込み線から来たレベル状態
    // ---- Redistributor（CPU 0のみ） ----
    gicr_ctlr: u32,
    gicr_waker: u32,
    gicr_propbaser: u64,
    gicr_pendbaser: u64,
    r_enable: u32,
    r_pend: u32,
    r_active: u32,
    r_group: u32,
    r_prio: [u8; 32],
    r_config1: u32, // PPI分のICFGR1
    ppi_level: [bool; 32],
    // ---- CPUインタフェース（ICC_*） ----
    pub icc_pmr: u8,
    pub icc_bpr1: u8,
    pub icc_ctlr: u64,
    pub icc_sre: u32,
    igrpen0: bool,
    igrpen1: bool,
    /// 実行優先度スタック（IARで積み、EOIRで降ろす）。(INTID, 優先度)。
    running: Vec<(u32, u8)>,
    active_prio_stack: Vec<u8>,
}

impl Default for GicV3 {
    fn default() -> Self {
        Self::new()
    }
}

impl GicV3 {
    pub fn new() -> Self {
        GicV3 {
            gicd_ctlr: 0,
            d_enable: [0; 32],
            d_pend: [0; 32],
            d_active: [0; 32],
            d_group: [0; 32],
            d_prio: [0; MAX_INTID],
            d_config: [0; 64],
            d_router: [0; MAX_INTID],
            spi_level: [false; MAX_INTID],
            gicr_ctlr: 0,
            gicr_waker: 0,
            gicr_propbaser: 0,
            gicr_pendbaser: 0,
            r_enable: 0,
            r_pend: 0,
            r_active: 0,
            r_group: 0,
            r_prio: [0; 32],
            r_config1: 0,
            ppi_level: [false; 32],
            icc_pmr: 0,
            icc_bpr1: 0,
            icc_ctlr: 0,
            icc_sre: 0,
            igrpen0: false,
            igrpen1: false,
            running: Vec::new(),
            active_prio_stack: Vec::new(),
        }
    }

    // ---------- 外部からの信号 ----------

    /// マシン層の割り込み線（= INTID）からSPIのレベルを駆動する。
    pub fn set_spi_level(&mut self, intid: u32, asserted: bool) {
        if (32..MAX_INTID as u32).contains(&intid) {
            let i = intid as usize;
            // エッジ型は立ち上がりでペンディングをラッチする。
            if asserted && !self.spi_level[i] && self.spi_is_edge(i) {
                set_bit(&mut self.d_pend, i, true);
            }
            self.spi_level[i] = asserted;
        }
    }

    /// コア内部（generic timer）からPPIのレベルを駆動する。
    pub fn set_ppi_level(&mut self, intid: u32, asserted: bool) {
        if (16..32).contains(&intid) {
            self.ppi_level[intid as usize] = asserted;
        }
    }

    fn spi_is_edge(&self, intid: usize) -> bool {
        let cfg = (self.d_config[intid / 16] >> ((intid % 16) * 2)) & 0x3;
        cfg == 0b10
    }
    fn ppi_is_edge(&self, intid: usize) -> bool {
        if intid < 16 {
            return true; // SGIは常にエッジ型
        }
        let cfg = (self.r_config1 >> ((intid % 16) * 2)) & 0x3;
        cfg == 0b10
    }

    fn pending(&self, intid: usize) -> bool {
        if intid < 32 {
            let latched = self.r_pend & (1u32 << intid) != 0;
            if self.ppi_is_edge(intid) {
                latched
            } else {
                latched || self.ppi_level[intid]
            }
        } else {
            let latched = bit(&self.d_pend, intid);
            if self.spi_is_edge(intid) {
                latched
            } else {
                latched || self.spi_level[intid]
            }
        }
    }

    fn enabled(&self, intid: usize) -> bool {
        if intid < 32 {
            self.r_enable & (1u32 << intid) != 0
        } else {
            bit(&self.d_enable, intid)
        }
    }

    fn group1(&self, intid: usize) -> bool {
        if intid < 32 {
            self.r_group & (1u32 << intid) != 0
        } else {
            bit(&self.d_group, intid)
        }
    }

    fn priority(&self, intid: usize) -> u8 {
        if intid < 32 {
            self.r_prio[intid]
        } else {
            self.d_prio[intid]
        }
    }

    fn group_enabled(&self, group1: bool) -> bool {
        if group1 {
            // GICD_CTLR.EnableGrp1NS(bit1) と ICC_IGRPEN1 の両方が必要。
            self.gicd_ctlr & (1 << 1) != 0 && self.igrpen1
        } else {
            self.gicd_ctlr & (1 << 0) != 0 && self.igrpen0
        }
    }

    /// 指定グループで「IARが返す候補」を探す（副作用なし）。
    /// 条件： ペンディング && 有効 && 優先度 < PMR && グループ有効。
    /// 同優先度ではINTIDの小さい方を返す（仕様のタイ解消規則）。
    fn best_candidate(&self, group1: bool) -> Option<(u32, u8)> {
        if !self.group_enabled(group1) {
            return None;
        }
        let mut best: Option<(u32, u8)> = None;
        for intid in 0..1020usize {
            if self.group1(intid) != group1 {
                continue;
            }
            if !self.enabled(intid) || !self.pending(intid) {
                continue;
            }
            let prio = self.priority(intid);
            if prio >= self.icc_pmr {
                continue;
            }
            // 実行中割り込みより厳密に高い優先度でなければ横取りできない
            // （優先度は小さいほど高い）。BPRによるプリエンプション
            // グループ化は行わず、単純な優先度比較で近似する（文書化した簡略化）。
            if let Some(running_prio) = self.active_prio_stack.last() {
                if prio >= *running_prio {
                    continue;
                }
            }
            match best {
                Some((_, bp)) if bp <= prio => {}
                _ => best = Some((intid as u32, prio)),
            }
        }
        best
    }

    /// IRQとして届けるべき割り込みがあるか（グループ1）。
    pub fn irq_pending_to_cpu(&self) -> bool {
        self.best_candidate(true).is_some()
    }
    /// FIQとして届けるべき割り込みがあるか（グループ0）。
    pub fn fiq_pending_to_cpu(&self) -> bool {
        self.best_candidate(false).is_some()
    }

    // ---------- CPUインタフェース（コアから呼ばれる） ----------

    /// ICC_IAR0/1 の読み取り： 候補をアクティブ化し、実行優先度を積む。
    pub fn iar(&mut self, group1: bool) -> u32 {
        match self.best_candidate(group1) {
            Some((intid, prio)) => {
                let i = intid as usize;
                if i < 32 {
                    self.r_active |= 1u32 << i;
                    // エッジ型はアクティブ化でペンディングを落とす。
                    if self.ppi_is_edge(i) {
                        self.r_pend &= !(1u32 << i);
                    }
                } else {
                    set_bit(&mut self.d_active, i, true);
                    if self.spi_is_edge(i) {
                        set_bit(&mut self.d_pend, i, false);
                    }
                }
                self.running.push((intid, prio));
                self.active_prio_stack.push(prio);
                intid
            }
            None => SPURIOUS,
        }
    }

    /// ICC_HPPIR1： アクティブ化しない覗き見。
    pub fn hppir(&self, group1: bool) -> u32 {
        self.best_candidate(group1).map(|(i, _)| i).unwrap_or(SPURIOUS)
    }

    /// ICC_EOIR0/1： 実行優先度を降ろす。EOImode=0 の場合は無効化も行う。
    pub fn eoir(&mut self, group1: bool, intid: u32) {
        let _ = group1;
        if let Some(pos) = self.running.iter().rposition(|&(id, _)| id == intid) {
            self.running.remove(pos);
            self.rebuild_prio_stack();
        }
        let eoi_mode = self.icc_ctlr & (1 << 1) != 0;
        if !eoi_mode {
            self.deactivate(intid);
        }
    }

    fn rebuild_prio_stack(&mut self) {
        // 実行優先度スタックは、アクティブな割り込みの優先度のうち
        // 「最後にIARした順」を保つ必要がある。running が正本。
        self.active_prio_stack = self.running.iter().map(|&(_, p)| p).collect();
    }

    /// ICC_DIR： 無効化。
    pub fn dir(&mut self, intid: u32) {
        self.deactivate(intid);
        if let Some(pos) = self.running.iter().rposition(|&(id, _)| id == intid) {
            self.running.remove(pos);
            self.rebuild_prio_stack();
        }
    }

    fn deactivate(&mut self, intid: u32) {
        let i = intid as usize;
        if i < 32 {
            self.r_active &= !(1u32 << i);
        } else if i < MAX_INTID {
            set_bit(&mut self.d_active, i, false);
        }
    }

    /// ICC_RPR： 現在の実行優先度（なければ 0xFF）。
    pub fn rpr(&self) -> u64 {
        match self.active_prio_stack.last() {
            Some(&p) => p as u64,
            None => 0xFF,
        }
    }

    pub fn set_igrpen0(&mut self, v: bool) {
        self.igrpen0 = v;
    }
    pub fn igrpen0(&self) -> bool {
        self.igrpen0
    }
    pub fn set_igrpen1(&mut self, v: bool) {
        self.igrpen1 = v;
    }
    pub fn igrpen1(&self) -> bool {
        self.igrpen1
    }

    /// ICC_SGI1R の書き込み： 自分宛てのSGIをペンディングにする。
    pub fn sgi1r(&mut self, value: u64) {
        let intid = ((value >> 24) & 0xF) as usize;
        let target_list = (value & 0xFFFF) as u32;
        let irm = (value >> 40) & 1 != 0;
        // 単一CPU： IRM=1 は「自分以外全員」なので宛先なし。
        if !irm && target_list & 1 != 0 {
            self.r_pend |= 1u32 << intid;
        }
    }
    /// ICC_SGI0R（グループ0用、同じ扱い）。
    pub fn sgi0r(&mut self, value: u64) {
        self.sgi1r(value);
    }
    /// ICC_ASGI1R（グループ1エイリアス、同じ扱い）。
    pub fn asgi1r(&mut self, value: u64) {
        self.sgi1r(value);
    }

    // ---------- 状態保存 ----------

    pub fn save_state(&self) -> Vec<u8> {
        fn w32(out: &mut Vec<u8>, v: u32) {
            out.extend_from_slice(&v.to_le_bytes());
        }
        fn w64(out: &mut Vec<u8>, v: u64) {
            out.extend_from_slice(&v.to_le_bytes());
        }
        let mut out = Vec::new();
        w32(&mut out, self.gicd_ctlr);
        for w in self.d_enable {
            w32(&mut out, w);
        }
        for w in self.d_pend {
            w32(&mut out, w);
        }
        for w in self.d_active {
            w32(&mut out, w);
        }
        for w in self.d_group {
            w32(&mut out, w);
        }
        out.extend_from_slice(&self.d_prio);
        for w in self.d_config {
            w32(&mut out, w);
        }
        for v in self.d_router {
            w64(&mut out, v);
        }
        for b in self.spi_level {
            out.push(b as u8);
        }
        w32(&mut out, self.gicr_ctlr);
        w32(&mut out, self.gicr_waker);
        w64(&mut out, self.gicr_propbaser);
        w64(&mut out, self.gicr_pendbaser);
        w32(&mut out, self.r_enable);
        w32(&mut out, self.r_pend);
        w32(&mut out, self.r_active);
        w32(&mut out, self.r_group);
        out.extend_from_slice(&self.r_prio);
        w32(&mut out, self.r_config1);
        for b in self.ppi_level {
            out.push(b as u8);
        }
        out.push(self.icc_pmr);
        out.push(self.icc_bpr1);
        w64(&mut out, self.icc_ctlr);
        w32(&mut out, self.icc_sre);
        out.push(self.igrpen0 as u8);
        out.push(self.igrpen1 as u8);
        w32(&mut out, self.running.len() as u32);
        for &(id, p) in &self.running {
            w32(&mut out, id);
            out.push(p);
        }
        out
    }

    pub fn load_state(&mut self, data: &[u8]) -> Result<()> {
        let mut pos = 0usize;
        let mut r32 = |data: &[u8], pos: &mut usize| -> Result<u32> {
            if *pos + 4 > data.len() {
                return Err(GomaError::Fault("GIC状態が短い".into()));
            }
            let v = u32::from_le_bytes(data[*pos..*pos + 4].try_into().unwrap());
            *pos += 4;
            Ok(v)
        };
        let mut r64 = |data: &[u8], pos: &mut usize| -> Result<u64> {
            if *pos + 8 > data.len() {
                return Err(GomaError::Fault("GIC状態が短い".into()));
            }
            let v = u64::from_le_bytes(data[*pos..*pos + 8].try_into().unwrap());
            *pos += 8;
            Ok(v)
        };
        self.gicd_ctlr = r32(data, &mut pos)?;
        for w in self.d_enable.iter_mut() {
            *w = r32(data, &mut pos)?;
        }
        for w in self.d_pend.iter_mut() {
            *w = r32(data, &mut pos)?;
        }
        for w in self.d_active.iter_mut() {
            *w = r32(data, &mut pos)?;
        }
        for w in self.d_group.iter_mut() {
            *w = r32(data, &mut pos)?;
        }
        if pos + MAX_INTID > data.len() {
            return Err(GomaError::Fault("GIC状態が短い".into()));
        }
        self.d_prio.copy_from_slice(&data[pos..pos + MAX_INTID]);
        pos += MAX_INTID;
        for w in self.d_config.iter_mut() {
            *w = r32(data, &mut pos)?;
        }
        for v in self.d_router.iter_mut() {
            *v = r64(data, &mut pos)?;
        }
        if pos + MAX_INTID > data.len() {
            return Err(GomaError::Fault("GIC状態が短い".into()));
        }
        for (i, b) in self.spi_level.iter_mut().enumerate() {
            *b = data[pos + i] != 0;
        }
        pos += MAX_INTID;
        self.gicr_ctlr = r32(data, &mut pos)?;
        self.gicr_waker = r32(data, &mut pos)?;
        self.gicr_propbaser = r64(data, &mut pos)?;
        self.gicr_pendbaser = r64(data, &mut pos)?;
        self.r_enable = r32(data, &mut pos)?;
        self.r_pend = r32(data, &mut pos)?;
        self.r_active = r32(data, &mut pos)?;
        self.r_group = r32(data, &mut pos)?;
        if pos + 32 > data.len() {
            return Err(GomaError::Fault("GIC状態が短い".into()));
        }
        self.r_prio.copy_from_slice(&data[pos..pos + 32]);
        pos += 32;
        self.r_config1 = r32(data, &mut pos)?;
        if pos + 32 > data.len() {
            return Err(GomaError::Fault("GIC状態が短い".into()));
        }
        for (i, b) in self.ppi_level.iter_mut().enumerate() {
            *b = data[pos + i] != 0;
        }
        pos += 32;
        if pos + 2 > data.len() {
            return Err(GomaError::Fault("GIC状態が短い".into()));
        }
        self.icc_pmr = data[pos];
        self.icc_bpr1 = data[pos + 1];
        pos += 2;
        self.icc_ctlr = r64(data, &mut pos)?;
        self.icc_sre = r32(data, &mut pos)?;
        if pos + 2 > data.len() {
            return Err(GomaError::Fault("GIC状態が短い".into()));
        }
        self.igrpen0 = data[pos] != 0;
        self.igrpen1 = data[pos + 1] != 0;
        pos += 2;
        let n = r32(data, &mut pos)? as usize;
        self.running.clear();
        for _ in 0..n {
            let id = r32(data, &mut pos)?;
            if pos >= data.len() {
                return Err(GomaError::Fault("GIC状態が短い".into()));
            }
            let p = data[pos];
            pos += 1;
            self.running.push((id, p));
        }
        self.rebuild_prio_stack();
        Ok(())
    }

    // ---------- MMIO: Distributor ----------

    fn gicd_read(&mut self, offset: u64, size: u8) -> Result<u64> {
        let v: u32 = match offset {
            0x0000 => self.gicd_ctlr & !(1 << 31), // RWP は常に0（書き込みは同期的）
            0x0004 => 31 | (9 << 19),              // TYPER: ITLinesNumber=31, IDbits=9
            0x0008 => 0x0000_043B,                 // IIDR（ARM実装者コード）
            0x000C => 0,                           // TYPER2（任意機能なし）
            0x0010 => 0,                           // STATUSR
            0x0080..=0x00FC => {
                // IGROUPR。INTID = (offset-0x80)/4*32 + bit（内部表現 word[intid/32] と一致）
                let n = ((offset - 0x0080) / 4) as usize;
                self.d_group[n]
            }
            0x0100..=0x017C => {
                let n = ((offset - 0x0100) / 4) as usize;
                self.d_enable[n]
            }
            0x0180..=0x01FC => {
                let n = ((offset - 0x0180) / 4) as usize;
                self.d_enable[n]
            }
            0x0200..=0x027C => {
                // ISPENDR： レベル型は線の状態も合成して読む。
                let n = ((offset - 0x0200) / 4) as usize;
                let mut v = self.d_pend[n];
                for b in 0..32usize {
                    let intid = n * 32 + b;
                    if intid < MAX_INTID && !self.spi_is_edge(intid) && self.spi_level[intid] {
                        v |= 1u32 << b;
                    }
                }
                v
            }
            0x0280..=0x02FC => {
                let n = ((offset - 0x0280) / 4) as usize;
                self.d_pend[n]
            }
            0x0300..=0x037C => {
                let n = ((offset - 0x0300) / 4) as usize;
                self.d_active[n]
            }
            0x0380..=0x03FC => {
                let n = ((offset - 0x0380) / 4) as usize;
                self.d_active[n]
            }
            0x0400..=0x07FC => {
                // IPRIORITYR（バイトレジスタ。アクセスサイズ分だけ返す）
                let base = (offset - 0x0400) as usize;
                let mut v = 0u32;
                for i in 0..(size as usize) {
                    v |= (self.d_prio[base + i] as u32) << (8 * i);
                }
                v
            }
            0x0800..=0x0BFC => 0, // ITARGETSR（v3ではIROUTERが正。読みは0）
            0x0C00..=0x0CFC => {
                let n = ((offset - 0x0C00) / 4) as usize;
                self.d_config[n]
            }
            0x0D00..=0x0DFC => 0, // IGRPMODR（NSグループ1 = IGROUPRのみで決まる）
            0x0E00..=0x0EFC => 0, // NSACR
            0x6000..=0x7FFC => {
                if size == 8 {
                    return Ok(self.d_router[(offset - 0x6000) as usize / 8]);
                }
                let idx = (offset - 0x6000) as usize / 8;
                let word = self.d_router[idx];
                if offset % 8 == 0 {
                    word as u32
                } else {
                    (word >> 32) as u32
                }
            }
            0xFFD0 => 0x44, // PIDR4
            0xFFE0 => 0x92, // PIDR0
            0xFFE4 => 0xB4, // PIDR1
            0xFFE8 => 0x3B, // PIDR2（ArchRev=3 = GICv3）
            0xFFEC => 0x00, // PIDR3
            0xFFF0 => 0x0D, // CIDR0
            0xFFF4 => 0xF0, // CIDR1
            0xFFF8 => 0x05, // CIDR2
            0xFFFC => 0xB1, // CIDR3
            _ => {
                return Err(GomaError::Unimplemented(
                    "GIC distributor: 未対応レジスタ読み取り",
                ))
            }
        };
        // バイトレジスタ（IPRIORITYR）だけは 1/2 バイト読みも受ける。
        if (size == 1 || size == 2) && !(0x0400..0x0800).contains(&offset) {
            return Err(GomaError::Unimplemented(
                "GIC distributor: 32bit以外のアクセス",
            ));
        }
        Ok(v as u64)
    }

    fn gicd_write(&mut self, offset: u64, size: u8, value: u64) -> Result<()> {
        if size != 4
            && !(size == 8 && (0x6000..0x8000).contains(&offset))
            && !((size == 1 || size == 2) && (0x0400..0x0800).contains(&offset))
        {
            return Err(GomaError::Unimplemented(
                "GIC distributor: 32bit以外の書き込み",
            ));
        }
        let v = value as u32;
        match offset {
            0x0000 => self.gicd_ctlr = v,
            0x0004 | 0x0008 | 0x0010 => {} // 読み専用は黙って受けない： 仕様上書き込みは無視が正
            0x0080..=0x00FC => {
                let n = ((offset - 0x0080) / 4) as usize;
                self.d_group[n] = v;
            }
            0x0100..=0x017C => {
                let n = ((offset - 0x0100) / 4) as usize;
                self.d_enable[n] |= v;
            }
            0x0180..=0x01FC => {
                let n = ((offset - 0x0180) / 4) as usize;
                self.d_enable[n] &= !v;
            }
            0x0200..=0x027C => {
                let n = ((offset - 0x0200) / 4) as usize;
                self.d_pend[n] |= v;
            }
            0x0280..=0x02FC => {
                let n = ((offset - 0x0280) / 4) as usize;
                self.d_pend[n] &= !v;
            }
            0x0300..=0x037C => {
                let n = ((offset - 0x0300) / 4) as usize;
                self.d_active[n] |= v;
            }
            0x0380..=0x03FC => {
                let n = ((offset - 0x0380) / 4) as usize;
                self.d_active[n] &= !v;
            }
            0x0400..=0x07FC => {
                // IPRIORITYRはバイトレジスタ： アクセスサイズ分だけ書く。
                let base = (offset - 0x0400) as usize;
                for i in 0..(size as usize) {
                    self.d_prio[base + i] = (value >> (8 * i)) as u8;
                }
            }
            0x0800..=0x0BFC => {} // ITARGETSR: v3では書いても意味を持たない
            0x0C00..=0x0CFC => {
                let n = ((offset - 0x0C00) / 4) as usize;
                self.d_config[n] = v;
            }
            0x0D00..=0x0DFC => {} // IGRPMODR: グループ修飾はモデル化しない（0固定）
            0x6000..=0x7FFC => {
                let idx = (offset - 0x6000) as usize / 8;
                if size == 8 {
                    self.d_router[idx] = value;
                } else if offset % 8 == 0 {
                    self.d_router[idx] = (self.d_router[idx] & !0xFFFF_FFFF) | v as u64;
                } else {
                    self.d_router[idx] =
                        (self.d_router[idx] & 0xFFFF_FFFF) | ((v as u64) << 32);
                }
            }
            0xFFD0..=0xFFFC => {} // IDレジスタへの書き込みは無視
            _ => {
                return Err(GomaError::Unimplemented(
                    "GIC distributor: 未対応レジスタ書き込み",
                ))
            }
        }
        Ok(())
    }

    // ---------- MMIO: Redistributor ----------

    fn gicr_read(&mut self, offset: u64, size: u8) -> Result<u64> {
        // RDフレーム（0x0000..0xFFFF）とSGIフレーム（0x10000..0x1FFFF）。
        let v: u64 = match offset {
            0x0000 => (self.gicr_ctlr & !(1 << 24)) as u64, // RWPは常に0
            0x0004 => 0x0000_043B,
            0x0008 => {
                if size == 8 {
                    // TYPER: Last(bit4)=1（単一CPU）、Affinity=0、Processor_Number=0
                    1 << 4
                } else if offset % 8 == 0 {
                    (1 << 4) as u64
                } else {
                    0
                }
            }
            0x0010 => 0, // STATUSR
            0x0014 => self.gicr_waker as u64,
            0x0070 => self.gicr_propbaser,
            0x0078 => self.gicr_pendbaser,
            0xFFE8 => 0x3B,
            0xFFEC => 0x00,
            0x1_0080 => self.r_group as u64,
            0x1_0100 | 0x1_0180 => self.r_enable as u64,
            0x1_0200 => {
                // ISPENDR0： レベル型PPIは線の状態も合成
                let mut v = self.r_pend;
                for i in 16..32usize {
                    if !self.ppi_is_edge(i) && self.ppi_level[i] {
                        v |= 1u32 << i;
                    }
                }
                v as u64
            }
            0x1_0280 => self.r_pend as u64,
            0x1_0300 | 0x1_0380 => self.r_active as u64,
            0x1_0400..=0x1_041F => {
                let base = (offset - 0x1_0400) as usize;
                let mut v = 0u32;
                for i in 0..(size as usize) {
                    v |= (self.r_prio[base + i] as u32) << (8 * i);
                }
                v as u64
            }
            0x1_0C00 => 0, // ICFGR0（SGI分： 読み値は仕様上RES0相当として扱う）
            0x1_0C04 => self.r_config1 as u64,
            0x1_FFE8 => 0x3B,
            _ => {
                return Err(GomaError::Unimplemented(
                    "GIC redistributor: 未対応レジスタ読み取り",
                ))
            }
        };
        let _ = size;
        Ok(v)
    }

    fn gicr_write(&mut self, offset: u64, size: u8, value: u64) -> Result<()> {
        let v = value as u32;
        match offset {
            0x0000 => self.gicr_ctlr = v,
            0x0014 => {
                // WAKER: ProcessorSleep(bit1) を保持し、ChildrenAsleep(bit2) を連動。
                self.gicr_waker = (v & (1 << 1)) | ((v & (1 << 1)) << 1);
            }
            0x0070 => self.gicr_propbaser = value,
            0x0078 => self.gicr_pendbaser = value,
            0x1_0080 => self.r_group = v,
            0x1_0100 => self.r_enable |= v,
            0x1_0180 => self.r_enable &= !v,
            0x1_0200 => self.r_pend |= v,
            0x1_0280 => self.r_pend &= !v,
            0x1_0300 => self.r_active |= v,
            0x1_0380 => self.r_active &= !v,
            0x1_0400..=0x1_041F => {
                // IPRIORITYR（SGI/PPI分）はバイトレジスタ： サイズ分だけ書く。
                let base = (offset - 0x1_0400) as usize;
                for i in 0..(size as usize) {
                    self.r_prio[base + i] = (value >> (8 * i)) as u8;
                }
            }
            0x1_0C00 => {} // SGIの構成は固定（エッジ）
            0x1_0C04 => self.r_config1 = v,
            0x0004 | 0x0008 | 0x0010 | 0xFFE8 | 0xFFEC | 0x1_FFE8 => {} // 読み専用
            _ => {
                return Err(GomaError::Unimplemented(
                    "GIC redistributor: 未対応レジスタ書き込み",
                ))
            }
        }
        Ok(())
    }
}

/// GICへの共有ハンドル。コアが所有し、マシン組み立て時にMMIOラッパへ複製される。
pub type SharedGic = Rc<RefCell<GicV3>>;

/// DistributorフレームのMMIOラッパ。
pub struct GicDistributor(pub SharedGic);
/// RedistributorフレームのMMIOラッパ。
pub struct GicRedistributor(pub SharedGic);

impl BusDevice for GicDistributor {
    fn read(&mut self, offset: u64, size: u8) -> Result<u64> {
        self.0.borrow_mut().gicd_read(offset, size)
    }
    fn write(&mut self, offset: u64, size: u8, value: u64) -> Result<()> {
        self.0.borrow_mut().gicd_write(offset, size, value)
    }
    fn tick(&mut self, _cycles: u64) {}
    fn irq_pending(&self) -> bool {
        false // GICはマシン層の線ではなくコアへ直接届ける（§3.3のコア側アダプタ）
    }
    fn save_state(&self) -> Vec<u8> {
        self.0.borrow().save_state()
    }
    fn load_state(&mut self, data: &[u8]) -> Result<()> {
        self.0.borrow_mut().load_state(data)
    }
}

impl BusDevice for GicRedistributor {
    fn read(&mut self, offset: u64, size: u8) -> Result<u64> {
        self.0.borrow_mut().gicr_read(offset, size)
    }
    fn write(&mut self, offset: u64, size: u8, value: u64) -> Result<()> {
        self.0.borrow_mut().gicr_write(offset, size, value)
    }
    fn tick(&mut self, _cycles: u64) {}
    fn irq_pending(&self) -> bool {
        false
    }
    fn save_state(&self) -> Vec<u8> {
        // 状態の正本はDistributor側ラッパが保存する。こちらは空でよいが、
        // 個数合わせのため save/load の対称性だけ保つ。
        Vec::new()
    }
    fn load_state(&mut self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            Ok(())
        } else {
            Err(GomaError::Fault(
                "GIC redistributor: 状態は distributor 側にのみ存在する".into(),
            ))
        }
    }
}
