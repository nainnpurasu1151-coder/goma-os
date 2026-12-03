//! OSパーソナリティ層（設計書 §6）。
//!
//! 役割は次の3点に限定する： バイナリの読み込み（ELF / Mach-O / PE）、
//! API呼び出しの変換（ABI変換の置き場所はこの層だけ）、プロセスの管理。
//! コアやマシン層にAPIの知識を持ち込まない。
//! 未実装のAPIは成功したふりをせず、必ず `Unimplemented` として記録する（§6.4, §9）。

use crate::error::{GomaError, Result};

/// 実行形式の種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryKind {
    /// Linux等（土台OSのネイティブ形式）
    Elf,
    /// macOS / iOS の実行形式（dmg / ipa の中身）
    MachO,
    /// Windows の実行形式（exe の中身）
    Pe,
}

/// バイナリ先頭のマジックから形式を判定する。
/// 判定できないものは `None`（= 受け付けない）。誤魔化して読み込まない。
pub fn detect_binary(data: &[u8]) -> Option<BinaryKind> {
    if data.len() >= 4 && &data[0..4] == b"\x7fELF" {
        return Some(BinaryKind::Elf);
    }
    if data.len() >= 4 {
        let magic = &data[0..4];
        // Mach-O 64bit / 32bit（両エンディアン）
        if magic == [0xFE, 0xED, 0xFA, 0xCF]
            || magic == [0xCF, 0xFA, 0xED, 0xFE]
            || magic == [0xFE, 0xED, 0xFA, 0xCE]
            || magic == [0xCE, 0xFA, 0xED, 0xFE]
        {
            return Some(BinaryKind::MachO);
        }
        // PE は MZ ヘッダで始まる（詳細検証はローダの責務）
        if &data[0..2] == b"MZ" {
            return Some(BinaryKind::Pe);
        }
    }
    None
}

/// ゲストプログラムからのAPI呼び出し（正規化した表現）。
/// 各OSの生の呼び出し形式（syscall番号、Win32呼び出し等）から
/// この形への変換は、各パーソナリティの入口で行う。
#[derive(Debug, Clone, Copy)]
pub struct ApiCall {
    /// パーソナリティ内で意味を持つ呼び出しID
    pub id: u64,
    pub args: [u64; 6],
}

/// API呼び出しの結果。
#[derive(Debug, Clone, Copy)]
pub struct ApiReturn {
    pub value: i64,
}

/// 各OSパーソナリティの共通窓口。
pub trait Personality {
    fn name(&self) -> &'static str;

    /// API呼び出しを受ける境界。未実装のAPIは必ず `Unimplemented` を返す。
    fn handle_api_call(&mut self, call: &ApiCall) -> Result<ApiReturn>;
}

/// Windowsパーソナリティ（設計書 §6.3）。
/// 本線はフルOS起動方式であり、本パーソナリティは軽量実行のための補助。
pub struct WindowsPersonality;

impl Personality for WindowsPersonality {
    fn name(&self) -> &'static str {
        "windows"
    }

    fn handle_api_call(&mut self, _call: &ApiCall) -> Result<ApiReturn> {
        Err(GomaError::Unimplemented("Windowsパーソナリティ: API変換"))
    }
}

/// macOSパーソナリティ（設計書 §6.3）。
/// Darwin基盤はiOSと共有する（下記 `IosPersonality` と共通化する設計）。
pub struct MacOsPersonality;

impl Personality for MacOsPersonality {
    fn name(&self) -> &'static str {
        "macos"
    }

    fn handle_api_call(&mut self, _call: &ApiCall) -> Result<ApiReturn> {
        Err(GomaError::Unimplemented("macOSパーソナリティ: API変換"))
    }
}

/// iOSパーソナリティ（設計書 §6.3）。
/// 基盤はmacOSと共通のDarwin層、その上にiOS固有フレームワークの窓口を置く。
/// 暗号化されたipaは対象外（設計書 §1の制約）。
pub struct IosPersonality;

impl Personality for IosPersonality {
    fn name(&self) -> &'static str {
        "ios"
    }

    fn handle_api_call(&mut self, _call: &ApiCall) -> Result<ApiReturn> {
        Err(GomaError::Unimplemented("iOSパーソナリティ: API変換"))
    }
}
