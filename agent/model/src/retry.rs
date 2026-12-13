//! 重试预算与退避。

use std::time::Duration;

/// 初始调用之外最多再试两次。
pub(crate) const MAX_ATTEMPTS: u32 = 3;
const BASE_DELAY: Duration = Duration::from_millis(500);
const MAX_DELAY: Duration = Duration::from_secs(8);

/// `attempt` 是刚失败的第几次尝试，从 1 开始。供应商给的 `Retry-After` 优先。
pub(crate) fn delay(attempt: u32, retry_after: Option<Duration>) -> Duration {
    let backoff = BASE_DELAY * 2u32.saturating_pow(attempt.saturating_sub(1));
    retry_after.unwrap_or(backoff).min(MAX_DELAY)
}
