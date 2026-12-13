//! 重试预算与退避。

use std::time::Duration;

/// 初始调用之外最多再试两次。
pub(crate) const MAX_ATTEMPTS: u32 = 3;
const BASE_DELAY: Duration = Duration::from_millis(500);
const MAX_DELAY: Duration = Duration::from_secs(8);

/// `attempt` 是刚失败的第几次尝试，从 1 开始。
/// 供应商给的 `Retry-After` 优先，不加抖动；否则指数退避并加 ±20% 抖动。
/// `seed` 由调用方给出，同一 turn 的重试序列可复现。
pub(crate) fn delay(attempt: u32, retry_after: Option<Duration>, seed: u64) -> Duration {
    if let Some(delay) = retry_after {
        return delay.min(MAX_DELAY);
    }
    let backoff = BASE_DELAY * 2u32.saturating_pow(attempt.saturating_sub(1));
    jitter(backoff, seed, attempt).min(MAX_DELAY)
}

fn jitter(base: Duration, seed: u64, attempt: u32) -> Duration {
    let hash = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add((attempt as u64).wrapping_mul(1442695040888963407));
    let percent = 80 + (hash >> 33) % 41;
    let millis = (base.as_millis() as u64).saturating_mul(percent) / 100;
    Duration::from_millis(millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_is_bounded_and_deterministic() {
        let first = delay(1, None, 42);
        assert_eq!(first, delay(1, None, 42));
        assert!(first >= Duration::from_millis(400), "{first:?}");
        assert!(first <= Duration::from_millis(600), "{first:?}");

        let second = delay(2, None, 7);
        assert!(second >= Duration::from_millis(800), "{second:?}");
        assert!(second <= Duration::from_millis(1_200), "{second:?}");
    }

    #[test]
    fn retry_after_is_not_jittered() {
        let value = Duration::from_secs(2);
        assert_eq!(delay(1, Some(value), 42), value);
    }

    #[test]
    fn backoff_is_capped() {
        assert_eq!(delay(10, None, 1), MAX_DELAY);
    }
}
