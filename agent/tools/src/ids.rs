//! 调用身份到文件名。只保留可移植字符，长度有上限。

/// 把幂等键变成安全的文件名。空结果回退为 `job`。
pub(crate) fn sanitize_id(id: &str) -> String {
    let mut out = String::with_capacity(id.len().min(100));
    for ch in id.chars() {
        if out.len() >= 100 {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push_str("job");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_safe_characters_and_bounds_length() {
        assert_eq!(sanitize_id("turn-1.0/c1"), "turn-1.0_c1");
        assert_eq!(sanitize_id(""), "job");
        assert!(sanitize_id(&"x".repeat(500)).len() <= 100);
    }
}
