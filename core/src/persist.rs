//! スナップショットの永続化エンベロープ（設計書 §7「永続化」）。
//!
//! 保存形式の正本はエンジン側のシリアライズ（`Snapshot::to_bytes`、§4.4）
//! であり、ホスト（ブラウザ）は不透明なバイト列としてストレージへ置く。
//! 本モジュールはその外装を担う：
//!
//! - 識別子ヘッダ： 永続化形式の版、スナップショット形式の版、エンジン
//!   状態エポック、ゲスト識別子（カーネル Image と initramfs のハッシュ）。
//!   復元時はバイト列へ触れる前にすべて照合し、不一致は理由を区別して
//!   明示的に失敗させる。黙って壊れた復元をすることはない（§4.4 / §9）。
//! - 圧縮： 正本バイト列を zlib 形式で圧縮する（adler32 チェックサムを
//!   含むため、破損は復号時に検出できる）。
//!
//! ゲスト識別子が変わる＝カーネルや initramfs が差し替わった、という
//! ことであり、その場合は古いスナップショットを破棄して通常起動に
//! 落とすのが正しい意味論になる（ホスト境界がその判断を行う）。

use std::io::Read;

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;

use crate::error::GomaError;
use crate::machine::control::{Snapshot, SNAPSHOT_FORMAT_VERSION};

/// 永続化エンベロープ形式の版。エンベロープのレイアウトを変えたら上げる。
pub const PERSIST_FORMAT_VERSION: u32 = 1;

/// エンジン状態エポック。コア／デバイスの `save_state` バイト形式を
/// 変更したら必ず上げること。上げ忘れへの第二の防衛線として、各部品の
/// 形式タグ検査（例： ARM64 状態の "GOMA64v1"）が復元時に働く。
pub const ENGINE_STATE_EPOCH: u32 = 1;

const PERSIST_MAGIC: &[u8; 4] = b"GSP1";
/// ヘッダ長： magic(4) + persist版(4) + snapshot版(4) + epoch(4)
///             + boot_id(8) + 正本バイト長(8)。
pub const PERSIST_HEADER_LEN: usize = 32;

/// 永続化エンベロープの復号失敗。理由を区別するのは、ホスト境界が
/// 「破棄して通常起動に落とす」判断と、その表示に使うためである。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PersistError {
    /// 形式タグが違う、短すぎる、チェックサム不一致など、バイト列自体の破損
    Corrupt(String),
    /// 永続化エンベロープ形式の版が違う
    PersistVersionMismatch { expected: u32, found: u32 },
    /// スナップショット形式の版が違う
    SnapshotVersionMismatch { expected: u32, found: u32 },
    /// エンジンの状態形式が変わった（旧エンジンで保存された）
    EngineEpochMismatch { expected: u32, found: u32 },
    /// カーネル／initramfs が保存時と違う
    BootIdMismatch,
}

impl std::fmt::Display for PersistError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PersistError::Corrupt(why) => write!(f, "永続化スナップショットが破損: {why}"),
            PersistError::PersistVersionMismatch { expected, found } => write!(
                f,
                "永続化形式のバージョン不一致: 期待 {expected}, 実際 {found}"
            ),
            PersistError::SnapshotVersionMismatch { expected, found } => write!(
                f,
                "スナップショット形式のバージョン不一致: 期待 {expected}, 実際 {found}"
            ),
            PersistError::EngineEpochMismatch { expected, found } => write!(
                f,
                "エンジン状態エポック不一致: 期待 {expected}, 実際 {found}"
            ),
            PersistError::BootIdMismatch => {
                write!(f, "ゲスト識別子（カーネル／initramfs）が保存時と不一致")
            }
        }
    }
}

impl std::error::Error for PersistError {}

/// ゲスト識別子： カーネル Image と initramfs のバイト列から決まる値。
/// 長さも混ぜるため、連結境界の曖昧さで衝突しない。FNV-1a 64。
pub fn boot_id(image: &[u8], initrd: &[u8]) -> u64 {
    fn fnv(mut h: u64, bytes: &[u8]) -> u64 {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
        h
    }
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    h = fnv(h, &(image.len() as u64).to_le_bytes());
    h = fnv(h, image);
    h = fnv(h, &(initrd.len() as u64).to_le_bytes());
    h = fnv(h, initrd);
    h
}

/// スナップショットを永続化バイト列へ包む。
pub fn encode_persist(snapshot: &Snapshot, guest_boot_id: u64) -> Vec<u8> {
    let raw = snapshot.to_bytes();
    let mut payload = Vec::new();
    {
        let mut enc = ZlibEncoder::new(&mut payload, Compression::default());
        use std::io::Write;
        // Vec への書き込みは失敗しない
        enc.write_all(&raw).expect("zlib encode to Vec");
        enc.finish().expect("zlib finish to Vec");
    }
    let mut out = Vec::with_capacity(PERSIST_HEADER_LEN + payload.len());
    out.extend_from_slice(PERSIST_MAGIC);
    out.extend_from_slice(&PERSIST_FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&snapshot.format_version.to_le_bytes());
    out.extend_from_slice(&ENGINE_STATE_EPOCH.to_le_bytes());
    out.extend_from_slice(&guest_boot_id.to_le_bytes());
    out.extend_from_slice(&(raw.len() as u64).to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

/// 永続化バイト列を開く。識別子はすべて、状態へ触れる前に照合する。
/// `expected_boot_id` は現在のセッションのカーネル／initramfs から
/// 計算したゲスト識別子。
pub fn decode_persist(blob: &[u8], expected_boot_id: u64) -> Result<Snapshot, PersistError> {
    let corrupt = |why: &str| PersistError::Corrupt(why.to_string());
    if blob.len() < PERSIST_HEADER_LEN {
        return Err(corrupt("ヘッダより短い"));
    }
    if &blob[0..4] != PERSIST_MAGIC {
        return Err(corrupt("形式タグ不一致"));
    }
    let rd32 = |off: usize| u32::from_le_bytes(blob[off..off + 4].try_into().unwrap());
    let rd64 = |off: usize| u64::from_le_bytes(blob[off..off + 8].try_into().unwrap());
    let persist_version = rd32(4);
    if persist_version != PERSIST_FORMAT_VERSION {
        return Err(PersistError::PersistVersionMismatch {
            expected: PERSIST_FORMAT_VERSION,
            found: persist_version,
        });
    }
    let snapshot_version = rd32(8);
    if snapshot_version != SNAPSHOT_FORMAT_VERSION {
        return Err(PersistError::SnapshotVersionMismatch {
            expected: SNAPSHOT_FORMAT_VERSION,
            found: snapshot_version,
        });
    }
    let epoch = rd32(12);
    if epoch != ENGINE_STATE_EPOCH {
        return Err(PersistError::EngineEpochMismatch {
            expected: ENGINE_STATE_EPOCH,
            found: epoch,
        });
    }
    if rd64(16) != expected_boot_id {
        return Err(PersistError::BootIdMismatch);
    }
    let raw_len = rd64(24) as usize;
    // 展開はヘッダ申告の長さまでに制限する（壊れた入力への防衛線）。
    let mut raw = Vec::new();
    let mut dec = ZlibDecoder::new(&blob[PERSIST_HEADER_LEN..]);
    let read = dec
        .by_ref()
        .take(raw_len as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|e| corrupt(&format!("zlib 展開失敗: {e}")))?;
    if read != raw_len || raw.len() != raw_len {
        return Err(corrupt("展開後の長さがヘッダ申告と不一致"));
    }
    Snapshot::from_bytes(&raw).map_err(|e| match e {
        GomaError::SnapshotVersionMismatch { expected, found } => {
            PersistError::SnapshotVersionMismatch { expected, found }
        }
        other => PersistError::Corrupt(format!("{other:?}")),
    })
}
