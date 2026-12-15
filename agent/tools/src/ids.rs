//! 调用身份到文件名。只保留可移植字符，长度有上限。

const MAX_ID_BYTES: usize = 100;

fn is_safe(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.')
}

fn stable_hash(bytes: &[u8]) -> u128 {
    let mut hash: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    for byte in bytes {
        hash ^= u128::from(*byte);
        hash = hash.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
    }
    hash
}

/// 把幂等键变成安全的文件名。
///
/// 已经安全且不超长的标识原样返回，保证重新规范化不变。其他输入保留可读前缀并追加
/// 原始标识的稳定摘要，避免字符替换或截断把不同身份折叠到同一名字。
pub(crate) fn sanitize_id(id: &str) -> String {
    if !id.is_empty() && id.len() <= MAX_ID_BYTES && id.chars().all(is_safe) {
        return id.to_owned();
    }
    let suffix = format!("-{:032x}", stable_hash(id.as_bytes()));
    let prefix_limit = MAX_ID_BYTES.saturating_sub(suffix.len());
    let mut out = String::with_capacity(MAX_ID_BYTES);
    for ch in id.chars() {
        if out.len() >= prefix_limit {
            break;
        }
        if is_safe(ch) {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push_str("job");
    }
    out.push_str(&suffix);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_safe_identifiers_and_bounds_length() {
        assert_eq!(sanitize_id("turn-1.0_c1"), "turn-1.0_c1");
        let empty = sanitize_id("");
        assert!(empty.starts_with("job-"));
        assert_eq!(sanitize_id(&empty), empty);
        let exact = "x".repeat(MAX_ID_BYTES);
        assert_eq!(sanitize_id(&exact), exact);
        let over = "x".repeat(MAX_ID_BYTES + 1);
        let sanitized = sanitize_id(&over);
        assert!(sanitized.len() <= MAX_ID_BYTES);
        assert_ne!(sanitized, over);
        assert_eq!(sanitize_id(&sanitized), sanitized);
        assert!(sanitize_id(&"x".repeat(500)).len() <= MAX_ID_BYTES);
    }

    #[test]
    fn collisions_from_sanitizing_or_truncating_are_separated() {
        let colon = sanitize_id("a:b");
        let slash = sanitize_id("a/b");
        assert_ne!(colon, slash);
        assert_eq!(sanitize_id(&colon), colon);

        let left = format!("{}-one", "x".repeat(150));
        let right = format!("{}-two", "x".repeat(150));
        assert_ne!(sanitize_id(&left), sanitize_id(&right));
    }
}
