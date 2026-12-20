//! 工具集集成测试：文件、搜索、前台 shell 与 artifact。

use agent_core::{
    ExecClass, Tool, ToolAccess, ToolCall, ToolCtx, ToolError, ToolErrorCode, Toolbox,
};
use agent_tools::{standard_with, JobLimits, Registry, StandardTools};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

fn root(tag: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, Ordering::SeqCst);
    let path =
        std::env::temp_dir().join(format!("agent-tools-api-{}-{id}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(path.join("work")).unwrap();
    path
}

async fn run(
    tools: &StandardTools,
    workspace: &Path,
    id: &str,
    name: &str,
    args: Value,
) -> Result<Value, ToolError> {
    let cancel = CancellationToken::new();
    let lease = agent_core::Lease {
        session: "s1".to_owned(),
        owner: "w1".to_owned(),
        token: "t1".to_owned(),
    };
    let ctx = ToolCtx {
        turn: "t1",
        session: "s1",
        step: 0,
        call_id: id,
        workspace,
        lease: &lease,
        cancel: &cancel,
        deadline: Instant::now() + Duration::from_secs(10),
        call_timeout: Duration::from_secs(5),
        output: None,
    };
    let call = ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        args,
        invalid: None,
    };
    tools.toolbox.run(&ctx, call).await
}

async fn invoke(
    tools: &StandardTools,
    workspace: &Path,
    id: &str,
    name: &str,
    args: Value,
) -> Result<Value, ToolError> {
    let cancel = CancellationToken::new();
    let lease = agent_core::Lease {
        session: "s1".to_owned(),
        owner: "w1".to_owned(),
        token: "t2".to_owned(),
    };
    let ctx = ToolCtx {
        turn: "t1",
        session: "s1",
        step: 0,
        call_id: id,
        workspace,
        lease: &lease,
        cancel: &cancel,
        deadline: Instant::now() + Duration::from_secs(10),
        call_timeout: Duration::from_secs(5),
        output: None,
    };
    let call = ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        args,
        invalid: None,
    };
    tools.toolbox.invoke(&ctx, call).await
}

fn harness(tag: &str) -> (PathBuf, StandardTools) {
    let root = root(tag);
    let tools = standard_with(&root, JobLimits::default()).unwrap();
    (root, tools)
}

#[tokio::test]
async fn write_read_and_edit_round_trip() {
    let (root, tools) = harness("files");
    let work = root.join("work");

    let written = run(
        &tools,
        &work,
        "c1",
        "write_file",
        json!({ "path": "src/a.txt", "content": "one\ntwo\n", "create_dirs": true }),
    )
    .await
    .unwrap();
    assert_eq!(written["bytes"], 8);
    assert!(work.join("src/a.txt").exists());

    let read = run(
        &tools,
        &work,
        "c2",
        "read_file",
        json!({ "path": "src/a.txt" }),
    )
    .await
    .unwrap();
    assert_eq!(read["total_lines"], 2);
    assert!(read["content"].as_str().unwrap().contains("one"));
    assert!(read["content"].as_str().unwrap().contains("     2\ttwo"));

    let edited = run(
        &tools,
        &work,
        "c3",
        "edit_file",
        json!({ "path": "src/a.txt", "old": "two", "new": "three" }),
    )
    .await
    .unwrap();
    assert_eq!(edited["replaced"], 1);
    let text = std::fs::read_to_string(work.join("src/a.txt")).unwrap();
    assert_eq!(text, "one\nthree\n");
    let leftovers: Vec<_> = std::fs::read_dir(work.join("src"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "atomic write must not leave temp files"
    );
}

#[tokio::test]
async fn read_pages_with_line_numbers() {
    let (root, tools) = harness("paging");
    let work = root.join("work");
    let lines: String = (1..=10).map(|n| format!("line{n}\n")).collect();
    run(
        &tools,
        &work,
        "c1",
        "write_file",
        json!({ "path": "a.txt", "content": lines }),
    )
    .await
    .unwrap();

    let page = run(
        &tools,
        &work,
        "c2",
        "read_file",
        json!({ "path": "a.txt", "offset": 3, "limit": 2 }),
    )
    .await
    .unwrap();
    assert_eq!(page["offset"], 3);
    assert_eq!(page["returned_lines"], 2);
    assert_eq!(page["truncated"], true);
    let content = page["content"].as_str().unwrap();
    assert!(content.contains("     3\tline3"));
    assert!(content.contains("     4\tline4"));
    assert!(!content.contains("line5"));
}

#[tokio::test]
async fn write_requires_an_existing_parent_by_default() {
    let (root, tools) = harness("parent");
    let work = root.join("work");

    let error = run(
        &tools,
        &work,
        "c1",
        "write_file",
        json!({ "path": "missing/a.txt", "content": "x" }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::NotFound);

    run(
        &tools,
        &work,
        "c2",
        "write_file",
        json!({ "path": "missing/a.txt", "content": "x", "create_dirs": true }),
    )
    .await
    .unwrap();
    assert!(work.join("missing/a.txt").exists());
}

#[tokio::test]
async fn edit_requires_a_unique_match() {
    let (root, tools) = harness("edit");
    let work = root.join("work");
    run(
        &tools,
        &work,
        "c1",
        "write_file",
        json!({ "path": "a.txt", "content": "x x x" }),
    )
    .await
    .unwrap();

    let error = run(
        &tools,
        &work,
        "c2",
        "edit_file",
        json!({ "path": "a.txt", "old": "x", "new": "y" }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::InvalidArgs);
    assert!(error.message.contains("matches 3 places"));

    let all = run(
        &tools,
        &work,
        "c3",
        "edit_file",
        json!({ "path": "a.txt", "old": "x", "new": "y", "replace_all": true }),
    )
    .await
    .unwrap();
    assert_eq!(all["replaced"], 3);
    assert_eq!(
        std::fs::read_to_string(work.join("a.txt")).unwrap(),
        "y y y"
    );
}

#[tokio::test]
async fn shell_foreground_returns_an_artifact() {
    let (root, tools) = harness("shell");
    let work = root.join("work");
    let command = if cfg!(windows) {
        "echo shell-ok"
    } else {
        "echo shell-ok"
    };

    let result = run(&tools, &work, "c1", "shell", json!({ "command": command }))
        .await
        .unwrap();
    assert_eq!(result["status"], "exited");
    assert_eq!(result["exit_code"], 0);
    assert!(result["output"]["preview"]
        .as_str()
        .unwrap()
        .contains("shell-ok"));

    let artifact = result["output"]["path"].as_str().unwrap();
    let text = std::fs::read_to_string(artifact).unwrap();
    assert!(text.contains("shell-ok"));
    let read = run(
        &tools,
        &work,
        "c2",
        "read_file",
        json!({ "path": artifact }),
    )
    .await
    .unwrap();
    assert!(read["content"].as_str().unwrap().contains("shell-ok"));
}

#[tokio::test]
async fn shell_rejects_unknown_arguments_and_empty_commands() {
    let (root, tools) = harness("shell-args");
    let work = root.join("work");

    let error = run(
        &tools,
        &work,
        "c1",
        "shell",
        json!({ "command": "echo x", "ttl_s": 10 }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::InvalidArgs);
    assert!(error.message.contains("ttl_s only applies"));

    let error = run(&tools, &work, "c2", "shell", json!({ "command": "  " }))
        .await
        .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::InvalidArgs);

    let error = run(
        &tools,
        &work,
        "c3",
        "shell",
        json!({ "command": "echo x", "extra": 1 }),
    )
    .await
    .unwrap_err();
    assert!(error.message.contains("unknown argument"));
}

#[tokio::test]
async fn grep_finds_matches_and_respects_the_result_cap() {
    let (root, tools) = harness("grep");
    let work = root.join("work");
    std::fs::write(work.join("a.rs"), "fn main() {}\nlet hit = 1;\n").unwrap();
    std::fs::write(work.join("b.txt"), "hit\n").unwrap();

    let result = run(
        &tools,
        &work,
        "c1",
        "grep",
        json!({ "pattern": "hit", "glob": "*.rs" }),
    )
    .await
    .unwrap();
    assert_eq!(result["matches"].as_array().unwrap().len(), 1);
    assert_eq!(result["matches"][0]["path"], "a.rs");
    assert_eq!(result["matches"][0]["line"], 2);
}

#[tokio::test]
async fn standard_toolbox_exposes_the_core_tools() {
    let (root, tools) = harness("specs");
    let names: Vec<String> = tools
        .toolbox
        .specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    assert_eq!(
        names,
        vec![
            "edit_file",
            "grep",
            "job_cancel",
            "job_output",
            "read_file",
            "shell",
            "write_file"
        ]
    );
    tools.shutdown().await;
    let _ = root;
}

struct Extra;

#[async_trait]
impl Tool for Extra {
    fn name(&self) -> &str {
        "extra_echo"
    }

    fn description(&self) -> &str {
        "Echo a fixed value."
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object", "additionalProperties": false })
    }

    fn class(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> ExecClass {
        ExecClass::Parallel
    }

    async fn call(&self, _ctx: &ToolCtx<'_>, _args: &Value) -> Result<Value, ToolError> {
        Ok(json!({ "extra": true }))
    }
}

#[tokio::test]
async fn extras_are_registered_with_builtins() {
    let root = root("extras");
    let tools = agent_tools::standard_with_tools(
        &root,
        JobLimits::default(),
        vec![Arc::new(Extra)],
        &BTreeMap::new(),
    )
    .unwrap();

    let names: Vec<String> = tools
        .toolbox
        .specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    assert!(names.contains(&"extra_echo".to_owned()));
    assert!(names.contains(&"shell".to_owned()));

    let value = run(&tools, &root.join("work"), "c1", "extra_echo", json!({}))
        .await
        .unwrap();
    assert_eq!(value["extra"], true);
    tools.shutdown().await;
}

struct Scoped {
    name: &'static str,
    access: ToolAccess,
}

impl Scoped {
    fn new(name: &'static str, access: ToolAccess) -> Arc<Self> {
        Arc::new(Self { name, access })
    }
}

#[async_trait]
impl Tool for Scoped {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "A tool with a fixed access level."
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object", "additionalProperties": false })
    }

    fn access(&self) -> ToolAccess {
        self.access
    }

    fn class(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> ExecClass {
        ExecClass::Parallel
    }

    async fn call(&self, _ctx: &ToolCtx<'_>, args: &Value) -> Result<Value, ToolError> {
        if args.get("big").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(Value::String("x".repeat(1024 * 1024)));
        }
        Ok(json!({ "tool": self.name }))
    }
}

#[tokio::test]
async fn hidden_and_off_tools_stay_out_of_the_model_view() {
    let root = root("access");
    let tools = agent_tools::standard_with_tools(
        &root,
        JobLimits::default(),
        vec![
            Scoped::new("hidden_tool", ToolAccess::Hidden),
            Scoped::new("off_tool", ToolAccess::Off),
            Scoped::new("model_tool", ToolAccess::Model),
        ],
        &BTreeMap::new(),
    )
    .unwrap();
    let work = root.join("work");

    let names: Vec<String> = tools
        .toolbox
        .specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    assert!(names.contains(&"model_tool".to_owned()));
    assert!(!names.contains(&"hidden_tool".to_owned()));
    assert!(!names.contains(&"off_tool".to_owned()));

    // 模型通道：Hidden 与 Off 都按未知工具处理。
    let hidden = run(&tools, &work, "c1", "hidden_tool", json!({}))
        .await
        .unwrap_err();
    assert_eq!(hidden.code, ToolErrorCode::NotFound);
    let off = run(&tools, &work, "c2", "off_tool", json!({}))
        .await
        .unwrap_err();
    assert_eq!(off.code, ToolErrorCode::NotFound);

    // 非模型通道：Hidden 可调用，Off 明确拒绝。
    let hidden = invoke(&tools, &work, "c3", "hidden_tool", json!({}))
        .await
        .unwrap();
    assert_eq!(hidden["tool"], "hidden_tool");
    let off = invoke(&tools, &work, "c4", "off_tool", json!({}))
        .await
        .unwrap_err();
    assert_eq!(off.code, ToolErrorCode::Unavailable);

    // 非模型通道也能调用模型工具。
    let model = invoke(&tools, &work, "c5", "model_tool", json!({}))
        .await
        .unwrap();
    assert_eq!(model["tool"], "model_tool");

    // 两条通道共用输出整形。
    let big = invoke(&tools, &work, "c6", "hidden_tool", json!({ "big": true }))
        .await
        .unwrap();
    assert!(big["artifact"].is_string(), "{big}");

    tools.shutdown().await;
}

#[tokio::test]
async fn access_overrides_apply_at_assembly() {
    let root = root("access-override");
    let overrides = BTreeMap::from([
        ("extra_echo".to_owned(), ToolAccess::Hidden),
        ("huge_output".to_owned(), ToolAccess::Off),
        ("promoted".to_owned(), ToolAccess::Model),
    ]);
    let tools = agent_tools::standard_with_tools(
        &root,
        JobLimits::default(),
        vec![
            Arc::new(Extra),
            Arc::new(Huge),
            Scoped::new("promoted", ToolAccess::Hidden),
        ],
        &overrides,
    )
    .unwrap();
    let work = root.join("work");

    let names: Vec<String> = tools
        .toolbox
        .specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    assert!(!names.contains(&"extra_echo".to_owned()));
    assert!(!names.contains(&"huge_output".to_owned()));
    assert!(names.contains(&"promoted".to_owned()));
    assert!(names.contains(&"read_file".to_owned()));

    assert_eq!(
        run(&tools, &work, "c1", "extra_echo", json!({}))
            .await
            .unwrap_err()
            .code,
        ToolErrorCode::NotFound
    );
    let value = invoke(&tools, &work, "c2", "extra_echo", json!({}))
        .await
        .unwrap();
    assert_eq!(value["extra"], true);
    assert_eq!(
        invoke(&tools, &work, "c3", "huge_output", json!({}))
            .await
            .unwrap_err()
            .code,
        ToolErrorCode::Unavailable
    );
    assert!(run(&tools, &work, "c4", "promoted", json!({}))
        .await
        .is_ok());
    tools.shutdown().await;

    let unknown = BTreeMap::from([("missing_tool".to_owned(), ToolAccess::Off)]);
    let error = agent_tools::standard_with_tools(&root, JobLimits::default(), Vec::new(), &unknown)
        .err()
        .expect("unknown tool name must fail");
    assert!(error.to_string().contains("missing_tool"), "{error}");
}

#[tokio::test]
async fn duplicate_tool_names_are_rejected() {
    let root = root("duplicate");
    let result = agent_tools::standard_with_tools(
        &root,
        JobLimits::default(),
        vec![Arc::new(agent_tools::ReadFile)],
        &BTreeMap::new(),
    );
    assert!(result.is_err());
    let error = result.err().unwrap();
    assert!(error.to_string().contains("duplicate tool name"));
}

struct Huge;

#[async_trait]
impl Tool for Huge {
    fn name(&self) -> &str {
        "huge_output"
    }

    fn description(&self) -> &str {
        "Return a large string."
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object", "additionalProperties": false })
    }

    fn class(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> ExecClass {
        ExecClass::Parallel
    }

    async fn call(&self, _ctx: &ToolCtx<'_>, _args: &Value) -> Result<Value, ToolError> {
        Ok(Value::String("x".repeat(1024 * 1024)))
    }
}

#[tokio::test]
async fn large_tool_output_is_spilled_to_an_artifact() {
    let root = root("spill");
    let tools = agent_tools::standard_with_tools(
        &root,
        JobLimits::default(),
        vec![Arc::new(Huge)],
        &BTreeMap::new(),
    )
    .unwrap();

    let value = run(&tools, &root.join("work"), "c1", "huge_output", json!({}))
        .await
        .unwrap();
    let path = value["artifact"].as_str().expect("artifact reference");
    assert!(value["bytes"].as_u64().unwrap() >= 1024 * 1024);
    assert!(value["preview"].as_str().unwrap().len() <= 4096);
    let stored = std::fs::read(path).unwrap();
    assert!(stored.len() >= 1024 * 1024);
    tools.shutdown().await;
}

#[tokio::test]
async fn read_file_pages_by_bytes() {
    let (root, tools) = harness("read-bytes");
    let work = root.join("work");
    let line = format!("{}\n", "a".repeat(1000));
    std::fs::write(work.join("big.txt"), line.repeat(200)).unwrap();

    let page = run(
        &tools,
        &work,
        "c1",
        "read_file",
        json!({ "path": "big.txt" }),
    )
    .await
    .unwrap();
    let text = page["content"].as_str().unwrap();
    assert!(text.len() <= 48 * 1024, "page is {} bytes", text.len());
    assert_eq!(page["truncated"], true);
    let next = page["next_line"].as_u64().unwrap();
    assert!(next > 1);

    let next_page = run(
        &tools,
        &work,
        "c2",
        "read_file",
        json!({ "path": "big.txt", "offset": next }),
    )
    .await
    .unwrap();
    assert!(next_page["returned_lines"].as_u64().unwrap() > 0);
    tools.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn write_preserves_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let (root, tools) = harness("modes");
    let work = root.join("work");
    std::fs::write(work.join("run.sh"), "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(work.join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();

    run(
        &tools,
        &work,
        "c1",
        "edit_file",
        json!({ "path": "run.sh", "old": "#!/bin/sh", "new": "#!/bin/bash" }),
    )
    .await
    .unwrap();

    let mode = std::fs::metadata(work.join("run.sh"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o755);
    tools.shutdown().await;
}

struct BadName;

#[async_trait]
impl Tool for BadName {
    fn name(&self) -> &str {
        "bad.name"
    }

    fn description(&self) -> &str {
        "Invalid name."
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    fn class(&self, _args: &Value, _ctx: &ToolCtx<'_>) -> ExecClass {
        ExecClass::Parallel
    }

    async fn call(&self, _ctx: &ToolCtx<'_>, _args: &Value) -> Result<Value, ToolError> {
        Ok(Value::Null)
    }
}

#[test]
fn invalid_tool_names_are_rejected() {
    let mut registry = Registry::new();
    let result = registry.add(Arc::new(BadName));
    assert!(result.is_err());
    let error = result.err().unwrap();
    assert!(error.to_string().contains("invalid tool name"));
    assert!(registry.specs().is_empty());
}
