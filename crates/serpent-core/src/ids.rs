//! 稳定 id 生成。
//!
//! 原项目用 UUID。这里用「时间戳 + 进程内计数器 + pid」做 blake3，再 base32 编码成
//! 26 字符定长串 —— 不引入额外依赖，且在单机单库场景下碰撞概率可忽略。
//!
//! id 带类型前缀（`asset_` / `tag_` / `col_`），便于排查时一眼看出归属。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

const BASE32: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

/// 生成一个带前缀的 id，例如 `asset_0a1b2c3d4e5f6g7h8j9k0mnpqr`。
pub fn new_id(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);

    let mut hasher = blake3::Hasher::new();
    hasher.update(&nanos.to_le_bytes());
    hasher.update(&counter.to_le_bytes());
    hasher.update(&std::process::id().to_le_bytes());
    let digest = hasher.finalize();

    let mut encoded = String::with_capacity(26);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for byte in &digest.as_bytes()[..16] {
        buffer = (buffer << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            encoded.push(BASE32[((buffer >> bits) & 0x1f) as usize] as char);
        }
    }
    if bits > 0 {
        encoded.push(BASE32[((buffer << (5 - bits)) & 0x1f) as usize] as char);
    }

    format!("{prefix}_{encoded}")
}

pub fn new_asset_id() -> String {
    new_id("asset")
}

pub fn new_tag_id() -> String {
    new_id("tag")
}

pub fn new_collection_id() -> String {
    new_id("col")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn ids_are_prefixed_unique_and_fixed_width() {
        let mut seen = HashSet::new();
        for _ in 0..5_000 {
            let id = new_asset_id();
            assert!(id.starts_with("asset_"));
            // 16 字节 → 26 个 base32 字符。
            assert_eq!(id.len(), "asset_".len() + 26);
            assert!(seen.insert(id), "id 出现重复");
        }
    }

    #[test]
    fn alphabet_avoids_ambiguous_characters() {
        // 去掉 i / l / o / u，避免人工读日志时看错。
        for forbidden in ['i', 'l', 'o', 'u'] {
            assert!(!BASE32.contains(&(forbidden as u8)));
        }
    }
}
