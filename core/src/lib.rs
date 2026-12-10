//! ごまOS 自作エンジン（骨格）
//!
//! 設計の正本は `../../DESIGN.md`。モジュール構成は設計書の3層を写す：
//!
//! - [`machine`] … 共通マシン層（設計書 §3）と制御層（§4）
//! - [`cpu`] … CPUコア層（§5）。ARM64（主）/ x86_64 / RISC-V（参考）
//! - [`personality`] … OSパーソナリティ層（§6）
//!
//! 規律（設計書 §9）：未実装箇所は黙って誤魔化さず、
//! [`error::GomaError::Unimplemented`] を返して明示的に失敗させること。
//! この骨格の成果は「境界の形が正しいこと」であり、命令実装の量ではない。

pub mod cpu;
pub mod engine;
pub mod error;
pub mod machine;
pub mod persist;
pub mod personality;
pub mod virt;
/// ホスト境界（設計書 §7）。wasm32 でのみ有効な薄い窓口。
#[cfg(target_arch = "wasm32")]
pub mod wasm;
