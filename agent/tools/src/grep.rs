//! 跨平台搜索。跳过 `.git`、二进制文件和超大文件，结果有上限。

use crate::args;
use agent_core::{resolve_path, ExecClass, Tool, ToolCtx, ToolError};
use async_trait::async_trait;
use regex::{Regex, RegexBuilder};
use serde_json::{json, Value};
use std::path::Path;
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const DEFAULT_MAX_RESULTS: u64 = 100;
const MAX_RESULTS: u64 = 100;
const MAX_LINE_CHARS: usize = 300;

pub struct Grep;

#[derive(Debug)]
struct Hit {
    path: String,
    line: u64,
    text: String,
}

#[async_trait]
impl Tool for Grep {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search files with a regular expression. Skips .git, binary files and files over 2 MiB."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Rust regular expression." },
                "path": { "type": "string", "description": "File or directory; defaults to the session directory." },
                "glob": { "type": "string", "description": "File name wildcard such as *.rs." },
                "case_sensitive": { "type": "boolean" },
                "max_results": { "type": "integer", "minimum": 1, "maximum": MAX_RESULTS }
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }

    fn class(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> ExecClass {
        ExecClass::Parallel
    }

    async fn call(&self, ctx: &ToolCtx<'_>, args: &Value) -> Result<Value, ToolError> {
        let args = args::object(args)?;
        args::reject_unknown(
            args,
            &["pattern", "path", "glob", "case_sensitive", "max_results"],
        )?;
        let pattern = args::required_str(args, "pattern")?;
        let path = args::optional_str(args, "path")?.unwrap_or(".");
        let glob = args::optional_str(args, "glob")?.map(str::to_owned);
        let case_sensitive = args::optional_bool(args, "case_sensitive", true)?;
        let max_results =
            args::optional_u64(args, "max_results", DEFAULT_MAX_RESULTS, 1, MAX_RESULTS)? as usize;

        let regex = RegexBuilder::new(pattern)
            .case_insensitive(!case_sensitive)
            .build()
            .map_err(|error| ToolError::invalid_args(format!("invalid pattern: {error}")))?;

        let root = resolve_path(ctx.workspace, path);
        if !root.exists() {
            return Err(ToolError::not_found(format!(
                "path does not exist: {}",
                root.display()
            )));
        }
        let workspace = ctx.workspace.to_path_buf();
        let stop_at = ctx
            .deadline
            .min(std::time::Instant::now() + ctx.call_timeout);
        let cancel = ctx.cancel.clone();
        let (hits, truncated, scanned, deadline_hit) = tokio::task::spawn_blocking(move || {
            scan(
                &regex,
                &root,
                &workspace,
                glob.as_deref(),
                max_results,
                stop_at,
                &cancel,
            )
        })
        .await
        .map_err(|error| ToolError::crash(format!("grep task failed: {error}")))??;

        Ok(json!({
            "matches": hits.iter().map(|hit| json!({
                "path": hit.path,
                "line": hit.line,
                "text": hit.text
            })).collect::<Vec<_>>(),
            "truncated": truncated,
            "deadline_hit": deadline_hit,
            "files_scanned": scanned
        }))
    }
}

fn scan(
    regex: &Regex,
    root: &Path,
    workspace: &Path,
    glob: Option<&str>,
    max_results: usize,
    stop_at: std::time::Instant,
    cancel: &CancellationToken,
) -> Result<(Vec<Hit>, bool, usize, bool), ToolError> {
    let mut hits = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;
    let mut deadline_hit = false;

    if cancel.is_cancelled() {
        return Err(ToolError::cancelled("grep cancelled"));
    }
    if root.is_file() {
        if let Some(glob) = glob {
            if !file_name_matches(glob, root) {
                return Ok((hits, false, 0, false));
            }
        }
        scanned = 1;
        let timed_out = collect_file(
            regex,
            root,
            workspace,
            max_results,
            &mut hits,
            &mut truncated,
            stop_at,
            cancel,
        )?;
        return Ok((hits, truncated, scanned, timed_out));
    }

    for entry in WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| entry.file_name() != ".git")
    {
        if cancel.is_cancelled() {
            return Err(ToolError::cancelled("grep cancelled"));
        }
        if std::time::Instant::now() >= stop_at {
            deadline_hit = true;
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if let Some(glob) = glob {
            if !file_name_matches(glob, path) {
                continue;
            }
        }
        scanned += 1;
        let timed_out = collect_file(
            regex,
            path,
            workspace,
            max_results,
            &mut hits,
            &mut truncated,
            stop_at,
            cancel,
        )?;
        if timed_out {
            deadline_hit = true;
            break;
        }
        if truncated {
            break;
        }
    }

    Ok((hits, truncated, scanned, deadline_hit))
}

fn collect_file(
    regex: &Regex,
    path: &Path,
    workspace: &Path,
    max_results: usize,
    hits: &mut Vec<Hit>,
    truncated: &mut bool,
    stop_at: std::time::Instant,
    cancel: &CancellationToken,
) -> Result<bool, ToolError> {
    if cancel.is_cancelled() {
        return Err(ToolError::cancelled("grep cancelled"));
    }
    if std::time::Instant::now() >= stop_at {
        return Ok(true);
    }
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(_) => return Ok(false),
    };
    if meta.len() > MAX_FILE_BYTES {
        return Ok(false);
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(false),
    };
    if bytes.iter().take(8192).any(|byte| *byte == 0) {
        return Ok(false);
    }
    let text = String::from_utf8_lossy(&bytes);
    let display = path
        .strip_prefix(workspace)
        .unwrap_or(path)
        .display()
        .to_string();

    for (index, line) in text.lines().enumerate() {
        if cancel.is_cancelled() {
            return Err(ToolError::cancelled("grep cancelled"));
        }
        if std::time::Instant::now() >= stop_at {
            return Ok(true);
        }
        if !regex.is_match(line) {
            continue;
        }
        if hits.len() >= max_results {
            *truncated = true;
            return Ok(false);
        }
        hits.push(Hit {
            path: display.clone(),
            line: index as u64 + 1,
            text: line.chars().take(MAX_LINE_CHARS).collect(),
        });
    }
    Ok(false)
}

fn file_name_matches(glob: &str, path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| wildcard(glob, name))
        .unwrap_or(false)
}

/// 只支持 `*` 与 `?` 的文件名通配，不解释路径分隔符。
fn wildcard(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;

    while ni < name.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == name[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if let Some(start) = star {
            pi = start + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_matches_file_names() {
        assert!(wildcard("*.rs", "main.rs"));
        assert!(wildcard("main.?s", "main.rs"));
        assert!(!wildcard("*.rs", "main.rss"));
        assert!(wildcard("*", "anything"));
        assert!(wildcard("a*b*c", "axxbyyc"));
    }

    #[test]
    fn scan_finds_matches_and_skips_binary() {
        let root = std::env::temp_dir().join(format!("agent-grep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("a.rs"), "fn main() {}\nlet x = 1;\n").unwrap();
        std::fs::write(root.join(".git").join("b.rs"), "matches\n").unwrap();
        std::fs::write(root.join("bin.dat"), b"matches\0binary").unwrap();

        let regex = Regex::new("main").unwrap();
        let stop_at = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let cancel = CancellationToken::new();
        let (hits, truncated, _, deadline_hit) =
            scan(&regex, &root, &root, None, 10, stop_at, &cancel).unwrap();
        assert!(!truncated);
        assert!(!deadline_hit);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "a.rs");
        assert_eq!(hits[0].line, 1);
    }

    #[test]
    fn scan_stops_at_the_deadline() {
        let root = std::env::temp_dir().join(format!("agent-grep-deadline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "needle\n").unwrap();

        let regex = Regex::new("needle").unwrap();
        let stop_at = std::time::Instant::now() - std::time::Duration::from_secs(1);
        let cancel = CancellationToken::new();
        let (hits, _, _, deadline_hit) =
            scan(&regex, &root, &root, None, 10, stop_at, &cancel).unwrap();
        assert!(deadline_hit);
        assert!(hits.is_empty());
    }

    #[test]
    fn scan_stops_when_cancelled() {
        let root = std::env::temp_dir().join(format!("agent-grep-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "needle\n").unwrap();

        let regex = Regex::new("needle").unwrap();
        let stop_at = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let error = scan(&regex, &root, &root, None, 10, stop_at, &cancel).unwrap_err();
        assert_eq!(error.code, agent_core::ToolErrorCode::Cancelled);
    }

    #[tokio::test]
    async fn cancelled_call_is_an_error_not_an_empty_result() {
        let root = std::env::temp_dir().join(format!("agent-grep-call-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "needle\n").unwrap();

        let cancel = CancellationToken::new();
        cancel.cancel();
        let lease = agent_core::Lease {
            session: "s".to_owned(),
            owner: "o".to_owned(),
            token: "t".to_owned(),
        };
        let ctx = ToolCtx {
            turn: "t",
            session: "s",
            step: 0,
            call_id: "c",
            workspace: &root,
            lease: &lease,
            cancel: &cancel,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(5),
            call_timeout: std::time::Duration::from_secs(5),
            output: None,
        };
        let error = Grep
            .call(&ctx, &json!({ "pattern": "needle" }))
            .await
            .unwrap_err();
        assert_eq!(error.code, agent_core::ToolErrorCode::Cancelled);
    }
}
