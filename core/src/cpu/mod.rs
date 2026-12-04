//! CPUコア層（設計書 §5）。
//!
//! すべてのコアは `CpuCore` の背後に隠蔽され、差し替え可能でなければならない。
//! マシン層とパーソナリティ層は、コアの内部構造に依存しない。
//! コアはデバイスを直接触らず、メモリアクセスは必ずアドレス空間を経由する。

pub mod arm64;
pub mod riscv;
pub mod x86_64;

use crate::error::Result;
use crate::machine::bus::AddressSpace;

/// 高速ハッシュ（FxHash 系）。デコードキャッシュや JIT のブロック表など
/// 派生キャッシュのキー専用で、意味論には影響しない。標準の SipHash は
/// u64/u32 キーに対して過剰に重く、毎命令のディスパッチ経路で支配的に
/// なるため、単純な乗算・回転ハッシュに置き換える。
#[derive(Default)]
pub struct FastHasher {
    hash: u64,
}

const FAST_SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

impl FastHasher {
    #[inline]
    fn add(&mut self, v: u64) {
        self.hash = (self.hash.rotate_left(5) ^ v).wrapping_mul(FAST_SEED);
    }
}

impl std::hash::Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.add(b as u64);
        }
    }
    #[inline]
    fn write_u32(&mut self, v: u32) {
        self.add(v as u64);
    }
    #[inline]
    fn write_u64(&mut self, v: u64) {
        self.add(v);
    }
    #[inline]
    fn write_usize(&mut self, v: usize) {
        self.add(v as u64);
    }
}

/// `FastHasher` 用の `BuildHasher` と、それを使う `HashMap` の別名。
pub type FastBuildHasher = std::hash::BuildHasherDefault<FastHasher>;
pub type FastMap<K, V> = std::collections::HashMap<K, V, FastBuildHasher>;

/// コアの種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreKind {
    /// 主コア（設計書 §5.2）。土台OS（ARM64 Linux）と ipa / ARM版dmg の受け皿。
    Arm64,
    /// 第二コア（§5.3）。exe（本物のWindows起動）と Intel版dmg の受け皿。後期フェーズ。
    X86_64,
    /// 参考コア（§5.4）。設計検証用の最小例であり、製品ラインには載せない。
    RiscV64,
}

/// 1回の実行スライスの終了理由（設計書 §4.2）。
/// エンジンはスライス境界で必ず制御をホストへ返すことが、停止可能性の保証になる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliceOutcome {
    /// 指定命令数を使い切った
    SliceExhausted,
    /// ゲストが停止した（シャットダウン等）
    Halted,
    /// 割り込み待ちで進めない
    WaitingForInterrupt,
}

/// 全コア共通の境界（設計書 §5.1）。
pub trait CpuCore {
    fn kind(&self) -> CoreKind;

    /// 具体型へのダウンキャスト用（ホスト／ハーネスがコア固有の観測・
    /// 有効化フックを呼ぶため。実行意味論には使わない）。
    fn as_any(&mut self) -> &mut dyn std::any::Any;

    /// 初期状態へ戻し、起動アドレスを設定する。
    fn reset(&mut self, entry: u64) -> Result<()>;

    /// 最大 `max_instructions` 命令だけ実行し、必ず制御を返す。
    /// 戻り値は（終了理由, 実際に実行した命令数）。実行命令数は制御層が
    /// 仮想時計とデバイスの tick を進めるために必須である（設計書 §4.3：
    /// ゲストに見える時間は実行命令数から決まる）。
    fn run_slice(
        &mut self,
        bus: &mut AddressSpace,
        max_instructions: u64,
    ) -> Result<(SliceOutcome, u64)>;

    /// マシン層からの割り込み注入。
    fn set_irq(&mut self, line: u32, asserted: bool);

    /// 人間可読な全状態ダンプ（設計書 §4.1： 観測は副作用なし）。
    fn dump_state(&self) -> String;

    /// スナップショット用の状態書き出し（設計書 §4.4）。
    /// 変換キャッシュ等の派生状態は含めない（復元時に再構築できることが前提、§5.5）。
    fn save_state(&self) -> Vec<u8>;

    /// スナップショットからの状態復元。
    fn load_state(&mut self, data: &[u8]) -> Result<()>;
}
