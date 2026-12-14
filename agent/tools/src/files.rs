//! 文件工具：读、写、精确替换。
//!
//! 路径只按默认目录解析，不做权限检查。写入是原子替换，失败不会留下半截文件。

use crate::args;
use agent_core::{resolve_path, ExecClass, Tool, ToolCtx, ToolError};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::AsyncWriteExt;

const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// 单页内容上限。低于观察内联上限，读文件不会触发二次引用。
const MAX_PAGE_BYTES: usize = 48 * 1024;
const MAX_LINES: u64 = 2000;

pub struct ReadFile;

#[async_trait]
impl Tool for ReadFile {
    fn name(&self) -> &str {
        "read_file"
    }

    fn description(&self) -> &str {
        "Read a text file. Returns numbered lines. Use offset and limit to page large files."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Absolute path or path relative to the session directory." },
                "offset": { "type": "integer", "minimum": 1, "description": "First line to return, 1-based." },
                "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LINES, "description": "Maximum lines to return." }
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    fn class(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> ExecClass {
        ExecClass::Parallel
    }

    async fn call(&self, ctx: &ToolCtx<'_>, args: &Value) -> Result<Value, ToolError> {
        let args = args::object(args)?;
        args::reject_unknown(args, &["path", "offset", "limit"])?;
        let path = args::required_str(args, "path")?;
        let offset = args::optional_u64(args, "offset", 1, 1, u64::MAX)?;
        let limit = args::optional_u64(args, "limit", MAX_LINES, 1, MAX_LINES)?;
        let full = resolve_path(ctx.workspace, path);

        let meta = tokio::fs::metadata(&full)
            .await
            .map_err(|error| io_error(error, &full))?;
        if !meta.is_file() {
            return Err(ToolError::invalid_args(format!(
                "not a regular file: {}",
                full.display()
            )));
        }
        if meta.len() > MAX_FILE_BYTES {
            return Err(ToolError::invalid_args(format!(
                "file is {} bytes; use shell to inspect a slice",
                meta.len()
            )));
        }

        let bytes = tokio::fs::read(&full)
            .await
            .map_err(|error| io_error(error, &full))?;
        if bytes.iter().take(8192).any(|byte| *byte == 0) {
            return Err(ToolError::invalid_args(format!(
                "binary file: {}",
                full.display()
            )));
        }
        let text = String::from_utf8_lossy(&bytes);
        let total = text.lines().count() as u64;
        let start = offset - 1;
        let mut content = String::new();
        let mut next_line = offset;
        let mut line_truncated = false;
        for (index, line) in text
            .lines()
            .skip(start as usize)
            .take(limit as usize)
            .enumerate()
        {
            let line_no = offset + index as u64;
            let entry = format!("{line_no:>6}\t{line}");
            let separator = usize::from(!content.is_empty());
            if content.len() + separator + entry.len() > MAX_PAGE_BYTES {
                if content.is_empty() {
                    // 单行就超过一页：给出截断前缀，跳过这一行的剩余部分。
                    content.push_str(&truncate_to_bytes(&entry, MAX_PAGE_BYTES));
                    line_truncated = true;
                    next_line = line_no + 1;
                } else {
                    next_line = line_no;
                }
                break;
            }
            if separator == 1 {
                content.push('\n');
            }
            content.push_str(&entry);
            next_line = line_no + 1;
        }
        let returned = next_line.saturating_sub(offset);
        Ok(json!({
            "path": full.display().to_string(),
            "offset": offset,
            "total_lines": total,
            "returned_lines": returned,
            "next_line": next_line,
            "line_truncated": line_truncated,
            "truncated": line_truncated || next_line <= total,
            "content": content
        }))
    }
}

pub struct WriteFile;

#[async_trait]
impl Tool for WriteFile {
    fn name(&self) -> &str {
        "write_file"
    }

    fn description(&self) -> &str {
        "Create or replace a text file atomically. Parent directories must exist unless create_dirs is true."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" },
                "create_dirs": { "type": "boolean", "description": "Create missing parent directories." }
            },
            "required": ["path", "content"],
            "additionalProperties": false
        })
    }

    fn class(&self, args: &Value, ctx: &ToolCtx<'_>) -> ExecClass {
        exclusive_path(args, ctx)
    }

    async fn call(&self, ctx: &ToolCtx<'_>, args: &Value) -> Result<Value, ToolError> {
        let args = args::object(args)?;
        args::reject_unknown(args, &["path", "content", "create_dirs"])?;
        let path = args::required_str(args, "path")?;
        let content = args::required_str(args, "content")?;
        let create_dirs = args::optional_bool(args, "create_dirs", false)?;
        let full = resolve_path(ctx.workspace, path);

        let parent = parent_of(&full);
        if create_dirs {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| io_error(error, parent))?;
        } else if !parent.is_dir() {
            return Err(ToolError::not_found(format!(
                "parent directory does not exist: {}",
                parent.display()
            )));
        }

        write_atomic(&full, content.as_bytes())
            .await
            .map_err(|error| io_error(error, &full))?;
        Ok(json!({
            "path": full.display().to_string(),
            "bytes": content.len()
        }))
    }
}

pub struct EditFile;

#[async_trait]
impl Tool for EditFile {
    fn name(&self) -> &str {
        "edit_file"
    }

    fn description(&self) -> &str {
        "Replace an exact string in a text file. The old text must match exactly once unless replace_all is true."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "old": { "type": "string", "description": "Exact text to replace. Must be unique unless replace_all is true." },
                "new": { "type": "string" },
                "replace_all": { "type": "boolean" }
            },
            "required": ["path", "old", "new"],
            "additionalProperties": false
        })
    }

    fn class(&self, args: &Value, ctx: &ToolCtx<'_>) -> ExecClass {
        exclusive_path(args, ctx)
    }

    async fn call(&self, ctx: &ToolCtx<'_>, args: &Value) -> Result<Value, ToolError> {
        let args = args::object(args)?;
        args::reject_unknown(args, &["path", "old", "new", "replace_all"])?;
        let path = args::required_str(args, "path")?;
        let old = args::required_str(args, "old")?;
        let new = args::required_str(args, "new")?;
        let replace_all = args::optional_bool(args, "replace_all", false)?;
        if old.is_empty() {
            return Err(ToolError::invalid_args("old must not be empty"));
        }
        let full = resolve_path(ctx.workspace, path);

        let bytes = tokio::fs::read(&full)
            .await
            .map_err(|error| io_error(error, &full))?;
        let text = String::from_utf8(bytes)
            .map_err(|_| ToolError::invalid_args(format!("not UTF-8: {}", full.display())))?;
        let count = text.matches(old).count();
        if count == 0 {
            return Err(ToolError::not_found(format!(
                "old text not found in {}; read the file again",
                full.display()
            )));
        }
        if count > 1 && !replace_all {
            return Err(ToolError::invalid_args(format!(
                "old text matches {count} places in {}; add context or set replace_all",
                full.display()
            )));
        }
        let next = if replace_all {
            text.replace(old, new)
        } else {
            text.replacen(old, new, 1)
        };
        write_atomic(&full, next.as_bytes())
            .await
            .map_err(|error| io_error(error, &full))?;
        Ok(json!({
            "path": full.display().to_string(),
            "replaced": if replace_all { count } else { 1 },
            "bytes": next.len()
        }))
    }
}

fn exclusive_path(args: &Value, ctx: &ToolCtx<'_>) -> ExecClass {
    let Some(path) = args.get("path").and_then(Value::as_str) else {
        return ExecClass::Exclusive(format!("missing-path:{}", ctx.call_id));
    };
    let full = resolve_path(ctx.workspace, path);
    let key = std::path::absolute(&full).unwrap_or(full);
    ExecClass::Exclusive(key.display().to_string())
}

fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn io_error(error: std::io::Error, path: &Path) -> ToolError {
    if error.kind() == std::io::ErrorKind::NotFound {
        ToolError::not_found(format!("{}: {error}", path.display()))
    } else {
        ToolError::io(format!("{}: {error}", path.display()))
    }
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn truncate_to_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

async fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = parent_of(path);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    let counter = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!(".{name}.{}.{counter}.tmp", std::process::id()));
    let permissions = tokio::fs::metadata(path)
        .await
        .ok()
        .map(|meta| meta.permissions());

    let mut file = tokio::fs::File::create(&temp).await?;
    file.write_all(bytes).await?;
    file.sync_all().await?;
    drop(file);

    // 替换前把原文件权限位复制到临时文件；否则 Unix 上会丢执行位。
    if let Some(permissions) = permissions {
        let _ = tokio::fs::set_permissions(&temp, permissions).await;
    }

    if let Err(error) = replace_file(&temp, path).await {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(error);
    }
    Ok(())
}

async fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        tokio::fs::rename(from, to).await
    }
    #[cfg(windows)]
    {
        replace_file_windows(from, to)
    }
}

#[cfg(windows)]
fn replace_file_windows(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let from: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    let ok = unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}
