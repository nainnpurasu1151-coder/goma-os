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
