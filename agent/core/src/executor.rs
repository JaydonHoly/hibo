use crate::{ExecClass, Outcome, ToolCall, ToolError};
use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{timeout_at, Instant};
use tokio_util::sync::CancellationToken;
/// 工具并发配额。
///
/// `parallel` 与 `heavy` 是每类上限。`in_flight` 是三类合计的全局上限。
pub struct Limits {
    pub parallel: usize,
    pub heavy: usize,
    pub in_flight: usize,
}

pub struct KeyedLock {
    map: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
}

impl KeyedLock {
    pub fn new() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
        }
    }

    pub fn get(&self, key: &str) -> Arc<AsyncMutex<()>> {
        let mut map = self.map.lock().unwrap();
        if let Some(existing) = map.get(key).and_then(Weak::upgrade) {
            return existing;
        }
        let lock = Arc::new(AsyncMutex::new(()));
        map.insert(key.to_owned(), Arc::downgrade(&lock));
        lock
    }
}

pub struct Executor {
    parallel: Arc<Semaphore>,
    heavy: Arc<Semaphore>,
    in_flight: Arc<Semaphore>,
    keys: Arc<KeyedLock>,
    call_timeout: Duration,
}

impl Executor {
    pub fn new(limits: Limits, call_timeout: Duration) -> Self {
        Self {
            parallel: Arc::new(Semaphore::new(limits.parallel)),
            heavy: Arc::new(Semaphore::new(limits.heavy)),
            in_flight: Arc::new(Semaphore::new(limits.in_flight)),
            keys: Arc::new(KeyedLock::new()),
            call_timeout,
        }
    }

    /// 先取类配额，再取全局配额。独占类没有类配额，只受全局配额约束。
    async fn permit(
        &self,
        class: &ExecClass,
    ) -> (Option<OwnedSemaphorePermit>, OwnedSemaphorePermit) {
        let class_permit = match class {
            ExecClass::Parallel => Some(
                self.parallel
                    .clone()
                    .acquire_owned()
                    .await
                    .expect("semaphore open"),
            ),
            ExecClass::Heavy => Some(
                self.heavy
                    .clone()
                    .acquire_owned()
                    .await
                    .expect("semaphore open"),
            ),
            ExecClass::Exclusive(_) => None,
        };
        let global = self
            .in_flight
            .clone()
            .acquire_owned()
            .await
            .expect("semaphore open");
        (class_permit, global)
    }

    pub async fn execute<F, Fut>(
        &self,
        calls: Vec<ToolCall>,
        class_of: impl Fn(&ToolCall) -> ExecClass,
        cancel: CancellationToken,
        budget: Duration,
        run: F,
    ) -> Vec<Outcome>
    where
        F: Fn(ToolCall) -> Fut + Send + Sync + Clone + 'static,
        Fut: Future<Output = Result<Value, String>> + Send + 'static,
    {
        let deadline = Instant::now() + budget;
        let ids: Vec<String> = calls.iter().map(|call| call.id.clone()).collect();
        let mut spawned = vec![false; calls.len()];
        let mut out: Vec<Option<Outcome>> = vec![None; calls.len()];
        let mut set: JoinSet<(usize, Outcome)> = JoinSet::new();

        let work = async {
            for (idx, call) in calls.into_iter().enumerate() {
                // 分类回调由外层提供。它的 panic 不能穿透执行器，否则整个 turn 与租约都会中断。
                let class = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    class_of(&call)
                })) {
                    Ok(class) => class,
                    Err(_) => {
                        out[idx] = Some(Outcome::Err(
                            ToolError::crash(format!(
                                "tool call {} panicked while selecting an execution class",
                                ids[idx]
                            ))
                            .to_string(),
                        ));
                        continue;
                    }
                };
                let (permit, global) = match timeout_at(deadline, self.permit(&class)).await {
                    Ok(permits) => permits,
                    Err(_) => break,
                };
                let key = match &class {
                    ExecClass::Exclusive(key) => Some(self.keys.get(key)),
                    _ => None,
                };
                let run = run.clone();
                let token = cancel.clone();
                let call_timeout = self.call_timeout;

                spawned[idx] = true;
                set.spawn(async move {
                    let _permit = permit;
                    let _global = global;
                    let _guard: Option<OwnedMutexGuard<()>> = match key {
                        Some(lock) => Some(lock.lock_owned().await),
                        None => None,
                    };
                    let outcome = tokio::select! {
                        _ = token.cancelled() => Outcome::Cancelled,
                        result = tokio::time::timeout(call_timeout, run(call)) => match result {
                            Ok(Ok(value)) => Outcome::Ok(value),
                            Ok(Err(message)) => Outcome::Err(message),
                            Err(_) => Outcome::Timeout,
                        },
                    };
                    (idx, outcome)
                });
            }

            while let Some(joined) = set.join_next().await {
                if let Ok((idx, outcome)) = joined {
                    out[idx] = Some(outcome);
                }
            }
        };

        let closed = timeout_at(deadline, work).await.is_err();
        if closed {
            cancel.cancel();
            set.shutdown().await;
        }

        out.into_iter()
            .enumerate()
            .map(|(idx, outcome)| match outcome {
                Some(outcome) => outcome,
                // 批墙钟到点：尚未完成的位置都是取消，不是工具崩溃。
                None if closed => Outcome::Cancelled,
                None if spawned[idx] => Outcome::Err(
                    ToolError::crash(format!("tool call {} panicked", ids[idx])).to_string(),
                ),
                None => Outcome::Cancelled,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn call(id: &str, args: Value) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            name: "t".to_owned(),
            args,
            invalid: None,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn results_follow_request_order() {
        let executor = Executor::new(
            Limits {
                parallel: 8,
                heavy: 2,
                in_flight: 16,
            },
            Duration::from_secs(2),
        );
        let calls = vec![
            call("0", json!(60)),
            call("1", json!(5)),
            call("2", json!(30)),
        ];
        let outcomes = executor
            .execute(
                calls,
                |_| ExecClass::Parallel,
                CancellationToken::new(),
                Duration::from_secs(5),
                |call| async move {
                    let ms = call.args.as_u64().unwrap();
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    Ok(json!(call.id))
                },
            )
            .await;

        assert_eq!(
            outcomes,
            vec![
                Outcome::Ok(json!("0")),
                Outcome::Ok(json!("1")),
                Outcome::Ok(json!("2")),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn same_key_runs_serially() {
        let executor = Executor::new(
            Limits {
                parallel: 8,
                heavy: 2,
                in_flight: 16,
            },
            Duration::from_secs(2),
        );
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let run = {
            let active = active.clone();
            let peak = peak.clone();
            move |_call: ToolCall| {
                let active = active.clone();
                let peak = peak.clone();
                async move {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(json!("done"))
                }
            }
        };
        let calls = vec![call("a", json!({})), call("b", json!({}))];
        let outcomes = executor
            .execute(
                calls,
                |_| ExecClass::Exclusive("repo:main".into()),
                CancellationToken::new(),
                Duration::from_secs(5),
                run,
            )
            .await;

        assert_eq!(outcomes.len(), 2);
        assert_eq!(peak.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn different_keys_run_concurrently() {
        let executor = Executor::new(
            Limits {
                parallel: 8,
                heavy: 2,
                in_flight: 16,
            },
            Duration::from_secs(2),
        );
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let run = {
            let active = active.clone();
            let peak = peak.clone();
            move |_call: ToolCall| {
                let active = active.clone();
                let peak = peak.clone();
                async move {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(json!("done"))
                }
            }
        };
        let calls = vec![call("a", json!("repo:a")), call("b", json!("repo:b"))];
        let outcomes = executor
            .execute(
                calls,
                |call| ExecClass::Exclusive(call.args.as_str().unwrap().to_owned()),
                CancellationToken::new(),
                Duration::from_secs(5),
                run,
            )
            .await;

        assert_eq!(outcomes.len(), 2);
        assert_eq!(peak.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_class_respects_limit() {
        let executor = Executor::new(
            Limits {
                parallel: 2,
                heavy: 2,
                in_flight: 16,
            },
            Duration::from_secs(2),
        );
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let run = {
            let active = active.clone();
            let peak = peak.clone();
            move |_call: ToolCall| {
                let active = active.clone();
                let peak = peak.clone();
                async move {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(json!("done"))
                }
            }
        };
        let calls = (0..8).map(|i| call(&i.to_string(), json!({}))).collect();
        let outcomes = executor
            .execute(
                calls,
                |_| ExecClass::Parallel,
                CancellationToken::new(),
                Duration::from_secs(5),
                run,
            )
            .await;

        assert_eq!(outcomes.len(), 8);
        assert_eq!(peak.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_stops_in_flight_calls() {
        let executor = Executor::new(
            Limits {
                parallel: 8,
                heavy: 2,
                in_flight: 16,
            },
            Duration::from_secs(10),
        );
        let token = CancellationToken::new();
        let cancel_after = {
            let token = token.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                token.cancel();
            })
        };
        let started = Instant::now();
        let calls = vec![call("a", json!({})), call("b", json!({}))];
        let outcomes = executor
            .execute(
                calls,
                |_| ExecClass::Parallel,
                token,
                Duration::from_secs(10),
                |_call| async move {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    Ok(json!("never"))
                },
            )
            .await;
        cancel_after.await.unwrap();

        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(outcomes, vec![Outcome::Cancelled, Outcome::Cancelled]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn batch_deadline_cancels_rest() {
        let executor = Executor::new(
            Limits {
                parallel: 8,
                heavy: 2,
                in_flight: 16,
            },
            Duration::from_secs(10),
        );
        let started = Instant::now();
        let calls = vec![call("a", json!({})), call("b", json!({}))];
        let outcomes = executor
            .execute(
                calls,
                |_| ExecClass::Parallel,
                CancellationToken::new(),
                Duration::from_millis(80),
                |_call| async move {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    Ok(json!("never"))
                },
            )
            .await;

        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(outcomes, vec![Outcome::Cancelled, Outcome::Cancelled]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn panicking_tool_is_reported_as_crash() {
        let executor = Executor::new(
            Limits {
                parallel: 8,
                heavy: 2,
                in_flight: 16,
            },
            Duration::from_secs(2),
        );
        let calls = vec![call("a", json!({})), call("b", json!({}))];
        let outcomes = executor
            .execute(
                calls,
                |_| ExecClass::Parallel,
                CancellationToken::new(),
                Duration::from_secs(5),
                |call| async move {
                    if call.id == "a" {
                        panic!("boom");
                    }
                    Ok(json!("ok"))
                },
            )
            .await;

        assert!(
            matches!(&outcomes[0], Outcome::Err(message) if message.contains("crash")),
            "{outcomes:?}"
        );
        assert_eq!(outcomes[1], Outcome::Ok(json!("ok")));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn panicking_classifier_is_reported_as_crash() {
        let executor = Executor::new(
            Limits {
                parallel: 8,
                heavy: 2,
                in_flight: 16,
            },
            Duration::from_secs(2),
        );
        let calls = vec![call("a", json!({})), call("b", json!({}))];
        let outcomes = executor
            .execute(
                calls,
                |call| {
                    if call.id == "a" {
                        panic!("boom");
                    }
                    ExecClass::Parallel
                },
                CancellationToken::new(),
                Duration::from_secs(5),
                |call| async move { Ok(json!(call.id)) },
            )
            .await;

        assert!(
            matches!(&outcomes[0], Outcome::Err(message) if message.contains("crash")),
            "{outcomes:?}"
        );
        assert_eq!(outcomes[1], Outcome::Ok(json!("b")));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn global_limit_binds_across_classes() {
        let executor = Executor::new(
            Limits {
                parallel: 4,
                heavy: 4,
                in_flight: 2,
            },
            Duration::from_secs(2),
        );
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let run = {
            let active = active.clone();
            let peak = peak.clone();
            move |_call: ToolCall| {
                let active = active.clone();
                let peak = peak.clone();
                async move {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(json!("done"))
                }
            }
        };
        let calls = vec![
            call("p1", json!({})),
            call("p2", json!({})),
            call("h1", json!({})),
            call("h2", json!({})),
        ];
        let outcomes = executor
            .execute(
                calls,
                |call| {
                    if call.id.starts_with('p') {
                        ExecClass::Parallel
                    } else {
                        ExecClass::Heavy
                    }
                },
                CancellationToken::new(),
                Duration::from_secs(5),
                run,
            )
            .await;

        assert_eq!(outcomes.len(), 4);
        assert!(
            outcomes
                .iter()
                .all(|outcome| *outcome == Outcome::Ok(json!("done"))),
            "{outcomes:?}"
        );
        assert_eq!(peak.load(Ordering::SeqCst), 2);
    }
}
