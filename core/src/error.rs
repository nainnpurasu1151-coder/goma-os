//! エンジン共通のエラー型。
//!
//! 設計書 §9 の規律の中核：**未実装は `Unimplemented` として明示的に失敗させる**。
//! 成功したふりをして適当な値を返すことは、最も重大な規律違反とする。

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GomaError {
    /// 設計上は存在するが未実装。引数は「何が未実装か」の説明。
    /// 骨格・実装途中のすべての未実装箇所は、必ずこれを返す。
    Unimplemented(&'static str),

    /// 物理アドレス空間の未割り当て区間へのアクセス（設計書 §3.1）。
    /// 黙って 0 を読むような誤魔化しはせず、バスフォルトとして失敗させる。
    AddressOutOfRange { addr: u64 },

    /// スナップショットの形式バージョン不一致（設計書 §4.4）。
    /// 旧形式を黙って読み替えないための明示的な失敗。
    SnapshotVersionMismatch { expected: u32, found: u32 },

    /// その他の実行時障害。内容を文字列で保持する。
    Fault(String),
}

impl fmt::Display for GomaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GomaError::Unimplemented(what) => write!(f, "未実装: {what}"),
            GomaError::AddressOutOfRange { addr } => {
                write!(f, "アドレス空間外アクセス: {addr:#x}")
            }
            GomaError::SnapshotVersionMismatch { expected, found } => {
                write!(f, "スナップショット形式不一致: 期待 {expected}, 実際 {found}")
            }
            GomaError::Fault(msg) => write!(f, "障害: {msg}"),
        }
    }
}

impl std::error::Error for GomaError {}

pub type Result<T> = std::result::Result<T, GomaError>;
