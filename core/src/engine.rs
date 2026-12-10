//! 実行の統括（ホスト境界 §7 から呼ばれる窓口）。
//!
//! マシン層とCPUコア層の上に位置し、1実行スライスごとの手順を固定する：
//! 入力の配送 → コア実行 → 仮想時計とデバイスの進行 → 割り込み配送 →
//! 出力の回収。エンジンは自律的に無限に走らず、スライスごとに必ず
//! 呼び出し側へ制御を返す（設計書 §4.2）。
//!
//! 層の規律： ここはマシンとコアの「使い方」を知るが、命令の意味も
//! デバイスの内部も知らない。OS別の分岐はここにも入れない（§9）。

use crate::cpu::{CpuCore, SliceOutcome};
use crate::error::{GomaError, Result};
use crate::machine::control::{InputEvent, InputEventKind, Snapshot};
use crate::machine::Machine;

pub struct Engine {
    pub machine: Machine,
    pub core: Box<dyn CpuCore>,
    /// ホスト側が回収したコンソール出力（UART送信の蓄積）。
    /// これはホスト側の記録であり、スナップショットの対象ではない。
    pub output: Vec<u8>,
    /// 実行した命令数の累計（観測用。run_slice の実績値の合計）
    pub total_executed: u64,
}

impl Engine {
    pub fn new(machine: Machine, core: Box<dyn CpuCore>) -> Self {
        Engine {
            machine,
            core,
            output: Vec::new(),
            total_executed: 0,
        }
    }

    /// コアとマシンを初期状態に戻し、起動アドレスを設定する。
    /// 入力ログと出力はホスト側の記録として保持する。
    pub fn reset(&mut self, entry: u64) -> Result<()> {
        self.core.reset(entry)
    }

    /// 実入力を記録する（ライブ実行用）。現在時刻で入力ログに記録され、
    /// 次のスライス開始時に配送される。再生時は、記録済みログを
    /// `machine.input_log` に読み込んでから同じ手順で実行する（§4.3）。
    pub fn record_input(&mut self, kind: InputEventKind) {
        let at_cycle = self.machine.clock.now();
        self.machine.input_log.record(InputEvent { at_cycle, kind });
    }

    /// 仮想時刻が到来した入力を、入力ログからデバイスへ配送する。
    fn deliver_due_inputs(&mut self) -> Result<()> {
        while let Some(event) = self.machine.input_log.next_due(self.machine.clock.now()) {
            match event.kind {
                InputEventKind::UartRx(byte) => self.machine.inject_uart_rx(byte),
                InputEventKind::Key { code, pressed } => {
                    self.machine.inject_key(code, pressed)?;
                }
                InputEventKind::Pointer { .. } => {
                    return Err(GomaError::Unimplemented("入力デバイス（ポインタ）"));
                }
            }
        }
        Ok(())
    }

    /// 最大 `max_instructions` 命令分の1スライスを実行し、必ず制御を返す。
    pub fn run_slice(&mut self, max_instructions: u64) -> Result<SliceOutcome> {
        self.deliver_due_inputs()?;

        let (outcome, executed) =
            self.core.run_slice(&mut self.machine.bus, max_instructions)?;
        self.total_executed += executed;

        // 仮想時間は実行命令数からのみ進む（実時間を漏らさない、§4.3）。
        self.machine.clock.advance(executed);
        self.machine.bus.tick_all(executed);

        // 割り込み配送： デバイス → 割り込み線 → コア（§3.3）。
        self.machine.poll_irqs();
        for line in 0..64u32 {
            let asserted = self.machine.irq_lines.is_asserted(line);
            self.core.set_irq(line, asserted);
        }

        let mut produced = self.machine.take_uart_output();
        self.output.append(&mut produced);

        Ok(outcome)
    }

    /// 停止（Halted / WaitingForInterrupt）するか命令数予算を使い切るまで
    /// スライスを繰り返す。戻り値は最後のスライスの終了理由。
    pub fn run_until_stop(&mut self, max_total_instructions: u64) -> Result<SliceOutcome> {
        let mut remaining = max_total_instructions;
        loop {
            let slice_budget = remaining.min(4096);
            let outcome = self.run_slice(slice_budget)?;
            // SliceExhausted のとき消費命令数は slice_budget と正確に一致する
            // （コアは上限を使い切った場合にだけこの結果を返す）ため、
            // 予算の減算はこの単位で正確である。
            remaining = remaining.saturating_sub(slice_budget);
            match outcome {
                SliceOutcome::SliceExhausted if remaining > 0 => continue,
                _ => return Ok(outcome),
            }
        }
    }

    /// 全状態のスナップショット（設計書 §4.4）。
    pub fn snapshot(&mut self) -> Snapshot {
        // デバイス内の未回収出力はスライス境界で回収済みの前提だが、
        // 取りこぼしがないよう、ここでも回収してから保存する。
        let mut produced = self.machine.take_uart_output();
        self.output.append(&mut produced);
        let cpu_state = self.core.save_state();
        self.machine.snapshot(cpu_state)
    }

    /// スナップショットから全状態を復元する（巻き戻し）。
    pub fn restore(&mut self, snapshot: &Snapshot) -> Result<()> {
        self.machine.restore(snapshot)?;
        self.core.load_state(&snapshot.cpu_state)?;
        Ok(())
    }

    /// 全状態を永続化用の正本バイト列へ変換する（設計書 §4.4 / §7）。
    /// 形式は `Snapshot::to_bytes`（"GSNP"、RAM はゼロページ省略）。
    /// 永続化エンベロープ（識別子ヘッダ＋圧縮）は `persist` モジュールが
    /// 担い、エンジン層はここでは行わない。実行命令数累計は仮想時計
    /// （cycle）と一致するため、別途の保存は不要である。
    pub fn snapshot_bytes(&mut self) -> Vec<u8> {
        self.snapshot().to_bytes()
    }

    /// スナップショット構造体から全状態を復元する（巻き戻しの本体）。
    /// 復元後は実行命令数累計も保存時の仮想時計（cycle）に戻る。
    /// ホスト側の蓄積出力（UART ログ）はエンジン状態ではなくホスト側の
    /// 記録のため、ここでは空に戻る。ホストが表示の連続性を保ちたい
    /// 場合は、別途保存した UART ログをホスト側で再表示すること。
    pub fn restore_snapshot(&mut self, snap: &Snapshot) -> Result<()> {
        self.restore(snap)?;
        self.total_executed = snap.cycle;
        self.output.clear();
        Ok(())
    }

    /// 正本バイト列スナップショットから全状態を復元する。
    pub fn restore_bytes(&mut self, data: &[u8]) -> Result<()> {
        let snap = Snapshot::from_bytes(data)?;
        self.restore_snapshot(&snap)
    }

    /// 全状態の人間可読ダンプ（設計書 §4.1）。観測は副作用なし。
    pub fn dump_state(&self) -> String {
        let mut out = self.machine.dump_state();
        out.push_str(&self.core.dump_state());
        out
    }
}
