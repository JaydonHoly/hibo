//! 工具输出落盘。完整内容留在文件里，上下文只拿路径、字节数和预览。
//!
//! 保留 7 天，启动时清理过期文件。读取按需进行，由 `read_file` 完成。

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tokio::io::AsyncReadExt;

use crate::ids::sanitize_id;

pub const ARTIFACT_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub struct Artifacts {
    root: PathBuf,
}

impl Artifacts {
    pub fn new(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    /// 为一次调用预留输出文件。同一调用重跑会覆盖旧文件。
    pub fn reserve(&self, idem_key: &str) -> PathBuf {
        self.reserve_ext(idem_key, "log")
    }

    /// 为结构化工具输出预留 JSON 文件。
    pub fn reserve_json(&self, idem_key: &str) -> PathBuf {
        self.reserve_ext(idem_key, "json")
    }

    fn reserve_ext(&self, idem_key: &str, ext: &str) -> PathBuf {
        self.root.join(format!("{}.{ext}", sanitize_id(idem_key)))
    }

    /// 删除最后修改时间早于 `max_age` 的文件。返回删除数量。
    pub fn cleanup(&self, max_age: Duration) -> std::io::Result<usize> {
        let now = SystemTime::now();
        let mut removed = 0;
        for entry in std::fs::read_dir(&self.root)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let modified = match entry.metadata().and_then(|meta| meta.modified()) {
                Ok(modified) => modified,
                Err(_) => continue,
            };
            if now
                .duration_since(modified)
                .map(|age| age > max_age)
                .unwrap_or(false)
            {
                if std::fs::remove_file(entry.path()).is_ok() {
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }
}

/// 读取文件开头最多 `limit` 字节，返回文本和文件总字节数。
pub async fn preview(path: &Path, limit: usize) -> std::io::Result<(String, u64)> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut buffer = vec![0u8; limit];
    let read = file.read(&mut buffer).await?;
    let total = file.metadata().await?.len();
    Ok((String::from_utf8_lossy(&buffer[..read]).into_owned(), total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_removes_old_files_only() {
        let root = std::env::temp_dir().join(format!("agent-artifacts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let artifacts = Artifacts::new(&root).unwrap();
        let old = artifacts.reserve("old");
        let fresh = artifacts.reserve("fresh");
        std::fs::write(&old, b"old").unwrap();
        std::fs::write(&fresh, b"fresh").unwrap();

        let file = std::fs::File::options().write(true).open(&old).unwrap();
        let times =
            std::fs::FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(10));
        file.set_times(times).unwrap();

        let removed = artifacts.cleanup(Duration::from_secs(5)).unwrap();
        assert_eq!(removed, 1);
        assert!(!old.exists());
        assert!(fresh.exists());
    }
}
