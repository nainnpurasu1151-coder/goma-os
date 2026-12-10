//! 制御層（設計書 §4）： 観測・停止／再開・スナップショット・決定的実行。
//!
//! 利用者の要求「土台をきれいに作らないと最終的にコントロールできない」を
//! 仕組みとして固定する場所。後付けは許されない。

use crate::error::{GomaError, Result};

/// スナップショット形式のバージョン。形式を変えたら必ず上げる。
/// 旧形式を黙って読み替えることは禁止（設計書 §4.4）。
pub const SNAPSHOT_FORMAT_VERSION: u32 = 1;

/// 仮想時計。ゲストに見える時間の唯一の供給源。
/// 実行した命令数（サイクル）から決まり、ホストの実時間に依存しない。
#[derive(Debug, Clone, Copy, Default)]
pub struct VirtualClock {
    cycles: u64,
}

impl VirtualClock {
    pub fn now(&self) -> u64 {
        self.cycles
    }

    pub fn advance(&mut self, cycles: u64) {
        self.cycles = self.cycles.saturating_add(cycles);
    }
}

/// 外部入力の種類。入力は必ずこの形で記録されてからゲストに届く。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEventKind {
    /// UART受信1バイト
    UartRx(u8),
    /// キーボード。コード体系はホスト境界が定義し、現行の定義は
    /// Linux 入力イベントコード（KEY_*）である（virtio-input がそのまま
    /// ゲストへ届ける。ホスト側のキー表引きはホスト境界の責務）。
    Key { code: u32, pressed: bool },
    /// ポインタ
    Pointer { x: i32, y: i32, buttons: u8 },
}

/// 仮想時刻つき入力イベント（設計書 §4.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputEvent {
    pub at_cycle: u64,
    pub kind: InputEventKind,
}

/// 入力ログ。決定的再生の要：
/// 同じ初期状態＋同じ入力ログ → 必ず同じ実行結果、を支える記録。
///
/// 記録そのものは配送しても消えない。配送済み位置はカーソルで管理し、
/// スナップショットにはログとカーソルの両方を含める（§4.4）。
/// イベントは仮想時刻の昇順に記録される前提とする（記録側＝制御層の責務）。
#[derive(Debug, Clone, Default)]
pub struct InputLog {
    events: Vec<InputEvent>,
    delivered: usize,
}

impl InputLog {
    pub fn record(&mut self, event: InputEvent) {
        self.events.push(event);
    }

    pub fn events(&self) -> &[InputEvent] {
        &self.events
    }

    /// 配送済みイベント数（カーソル位置）。
    pub fn delivered_count(&self) -> usize {
        self.delivered
    }

    /// 次の未配送イベントが、指定した仮想時刻までに届くべきものなら返す。
    /// 返したイベントは配送済みとしてカーソルが進むが、記録からは消えない。
    pub fn next_due(&mut self, cycle: u64) -> Option<InputEvent> {
        let event = self.events.get(self.delivered)?;
        if event.at_cycle <= cycle {
            self.delivered += 1;
            Some(*event)
        } else {
            None
        }
    }
}

/// エンジン全状態のスナップショット（設計書 §4.4）。
/// 状態を持つ者はすべてここに含まれる。「保存できない部品」の存在は禁止。
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub format_version: u32,
    /// 保存時点の仮想時計
    pub cycle: u64,
    /// CPUコアの状態（コアが自分の形式でシリアライズした不透明なバイト列）
    pub cpu_state: Vec<u8>,
    /// RAM全内容
    pub ram: Vec<u8>,
    /// デバイス状態（マシン層のデバイス順）
    pub device_states: Vec<Vec<u8>>,
    /// 割り込み線の状態
    pub irq_lines: Vec<u8>,
    /// 入力ログとその配送カーソル（巻き戻し後に同じ入力が同じ時刻で届くため）
    pub input_log: InputLog,
}

impl Snapshot {
    /// 形式バージョンの検証。黙って読み替えず、明示的に失敗させる。
    pub fn check_version(&self) -> Result<()> {
        if self.format_version != SNAPSHOT_FORMAT_VERSION {
            return Err(GomaError::SnapshotVersionMismatch {
                expected: SNAPSHOT_FORMAT_VERSION,
                found: self.format_version,
            });
        }
        Ok(())
    }
}

// ---------- スナップショットの機械可読シリアライズ（§4.1 / §4.4） ----------
//
// 永続化（§7）の正本形式。ホストはこのバイト列を不透明なものとして扱い、
// 永続化用の外装（識別子ヘッダと圧縮）は persist.rs が担う。
//
// 形式（すべてリトルエンディアン）：
//   magic "GSNP" / format_version u32 / cycle u64
//   cpu_state: u32 長 + バイト列
//   ram: u64 総長 + u32 ページサイズ + ページ存在ビットマップ
//        + 非ゼロページの内容（ページ順、末尾ページは残り長だけ）
//   device_states: u32 個数 +（u32 長 + バイト列）*
//   irq_lines: u32 長 + バイト列
//   input_log: u32 イベント数 + u32 配送カーソル + イベント*
//     イベント: u64 at_cycle + u8 種別（0=UartRx: u8 バイト、
//               1=Key: u32 コード + u8 pressed、2=Pointer: i32 x + i32 y + u8 buttons）
//
// RAM をページ単位の疎な表現にするのは保存量の都合であり、復元結果は
// 全内容とバイト単位で一致する（§4.4 の意味論は不変）。

const SNAPSHOT_MAGIC: &[u8; 4] = b"GSNP";
const SNAPSHOT_PAGE_SIZE: usize = 4096;
/// 復元時に確保を許可する RAM 総長の上限（現行マシンは 512MB。
/// 壊れた入力で巨大な確保をしないための防衛線）。
const SNAPSHOT_MAX_RAM: u64 = 2 * 1024 * 1024 * 1024;

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_u32(out, b.len() as u32);
    out.extend_from_slice(b);
}

struct ByteReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ByteReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        ByteReader { data, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.data.len() - self.pos.min(self.data.len()) {
            return Err(GomaError::Fault("スナップショットのバイト列が短い".into()));
        }
        let s = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    fn is_done(&self) -> bool {
        self.pos == self.data.len()
    }
}

impl Snapshot {
    /// 機械可読形式へ書き出す（§4.1）。副作用なし。
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(SNAPSHOT_MAGIC);
        put_u32(&mut out, self.format_version);
        put_u64(&mut out, self.cycle);
        put_bytes(&mut out, &self.cpu_state);
        // RAM（ページ単位の疎な表現）
        let total = self.ram.len();
        let pages = total.div_ceil(SNAPSHOT_PAGE_SIZE);
        put_u64(&mut out, total as u64);
        put_u32(&mut out, SNAPSHOT_PAGE_SIZE as u32);
        let mut bitmap = vec![0u8; pages.div_ceil(8)];
        for i in 0..pages {
            let start = i * SNAPSHOT_PAGE_SIZE;
            let end = (start + SNAPSHOT_PAGE_SIZE).min(total);
            if self.ram[start..end].iter().any(|&b| b != 0) {
                bitmap[i / 8] |= 1 << (i % 8);
            }
        }
        out.extend_from_slice(&bitmap);
        for i in 0..pages {
            if bitmap[i / 8] >> (i % 8) & 1 == 1 {
                let start = i * SNAPSHOT_PAGE_SIZE;
                let end = (start + SNAPSHOT_PAGE_SIZE).min(total);
                out.extend_from_slice(&self.ram[start..end]);
            }
        }
        // デバイス状態
        put_u32(&mut out, self.device_states.len() as u32);
        for d in &self.device_states {
            put_bytes(&mut out, d);
        }
        put_bytes(&mut out, &self.irq_lines);
        // 入力ログ（記録とカーソルの両方、§4.3）
        put_u32(&mut out, self.input_log.events.len() as u32);
        put_u32(&mut out, self.input_log.delivered as u32);
        for ev in &self.input_log.events {
            put_u64(&mut out, ev.at_cycle);
            match ev.kind {
                InputEventKind::UartRx(b) => {
                    out.push(0);
                    out.push(b);
                }
                InputEventKind::Key { code, pressed } => {
                    out.push(1);
                    put_u32(&mut out, code);
                    out.push(pressed as u8);
                }
                InputEventKind::Pointer { x, y, buttons } => {
                    out.push(2);
                    put_u32(&mut out, x as u32);
                    put_u32(&mut out, y as u32);
                    out.push(buttons);
                }
            }
        }
        out
    }

    /// 機械可読形式から復元する。形式タグ・バージョン・長さの不整合は
    /// 黙って読み替えず、すべて明示的に失敗させる（§4.4 / §9）。
    pub fn from_bytes(data: &[u8]) -> Result<Snapshot> {
        let mut r = ByteReader::new(data);
        if r.take(4)? != SNAPSHOT_MAGIC {
            return Err(GomaError::Fault("スナップショットの形式タグ不一致".into()));
        }
        let format_version = r.u32()?;
        if format_version != SNAPSHOT_FORMAT_VERSION {
            return Err(GomaError::SnapshotVersionMismatch {
                expected: SNAPSHOT_FORMAT_VERSION,
                found: format_version,
            });
        }
        let cycle = r.u64()?;
        let cpu_state = r.bytes()?.to_vec();
        // RAM
        let total = r.u64()?;
        if total > SNAPSHOT_MAX_RAM {
            return Err(GomaError::Fault(format!(
                "スナップショットの RAM 総長が上限を超過: {total}"
            )));
        }
        let page_size = r.u32()? as usize;
        if page_size != SNAPSHOT_PAGE_SIZE {
            return Err(GomaError::Fault(format!(
                "スナップショットのページサイズ不一致: {page_size}"
            )));
        }
        let total = total as usize;
        let pages = total.div_ceil(SNAPSHOT_PAGE_SIZE);
        let bitmap = r.take(pages.div_ceil(8))?.to_vec();
        let mut ram = vec![0u8; total];
        for i in 0..pages {
            if bitmap[i / 8] >> (i % 8) & 1 == 1 {
                let start = i * SNAPSHOT_PAGE_SIZE;
                let len = (total - start).min(SNAPSHOT_PAGE_SIZE);
                let chunk = r.take(len)?;
                ram[start..start + len].copy_from_slice(chunk);
            }
        }
        // デバイス状態
        let ndev = r.u32()? as usize;
        let mut device_states = Vec::with_capacity(ndev.min(1024));
        for _ in 0..ndev {
            device_states.push(r.bytes()?.to_vec());
        }
        let irq_lines = r.bytes()?.to_vec();
        // 入力ログ
        let nev = r.u32()? as usize;
        let delivered = r.u32()? as usize;
        let mut events = Vec::with_capacity(nev.min(1 << 20));
        for _ in 0..nev {
            let at_cycle = r.u64()?;
            let kind = match r.u8()? {
                0 => InputEventKind::UartRx(r.u8()?),
                1 => InputEventKind::Key {
                    code: r.u32()?,
                    pressed: r.u8()? != 0,
                },
                2 => InputEventKind::Pointer {
                    x: r.u32()? as i32,
                    y: r.u32()? as i32,
                    buttons: r.u8()?,
                },
                t => {
                    return Err(GomaError::Fault(format!(
                        "入力イベントの種別タグが不正: {t}"
                    )))
                }
            };
            events.push(InputEvent { at_cycle, kind });
        }
        if delivered > events.len() {
            return Err(GomaError::Fault(
                "入力ログの配送カーソルが記録数を超えている".into(),
            ));
        }
        if !r.is_done() {
            return Err(GomaError::Fault(
                "スナップショットの末尾に余分なバイトがある".into(),
            ));
        }
        Ok(Snapshot {
            format_version,
            cycle,
            cpu_state,
            ram,
            device_states,
            irq_lines,
            input_log: InputLog { events, delivered },
        })
    }
}

