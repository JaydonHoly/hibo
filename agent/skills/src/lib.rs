//! Skill 目录：扫描根目录下的 `SKILL.md`，提供常驻目录文本与按需正文快照。
//!
//! 目录很小，可以常驻系统上下文；正文只在激活时进入会话，由激活事件保存快照。

use agent_core::{
    estimate_tokens, render_skill, ActiveSkill, ExecClass, SkillCatalog, Store, Tool, ToolCtx,
    ToolError,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Debug)]
struct Skill {
    name: String,
    description: String,
    when_to_use: String,
    version: String,
    body: String,
    path: String,
}

pub struct Skills {
    skills: BTreeMap<String, Skill>,
    disabled: BTreeSet<String>,
}

impl Skills {
    /// 扫描根目录下的 `<dir>/SKILL.md`。不存在的根目录跳过。
    pub fn load_roots(roots: &[PathBuf]) -> Result<Self, String> {
        Self::load_roots_with_disabled(roots, &[])
    }

    /// 扫描根目录并应用禁用名单。禁用 Skill 不进入目录，加载被拒绝。
    /// 名单里的未知名字报错，避免拼写错误静默失效。
    pub fn load_roots_with_disabled(
        roots: &[PathBuf],
        disabled: &[String],
    ) -> Result<Self, String> {
        let mut skills = BTreeMap::new();
        for root in roots {
            if !root.is_dir() {
                continue;
            }
            let entries = fs::read_dir(root)
                .map_err(|error| format!("cannot read skill root {}: {error}", root.display()))?;
            for entry in entries {
                let entry = entry.map_err(|error| error.to_string())?;
                let dir = entry.path();
                if !dir.is_dir() {
                    continue;
                }
                let file = dir.join("SKILL.md");
                if !file.is_file() {
                    continue;
                }
                let text = fs::read_to_string(&file)
                    .map_err(|error| format!("cannot read {}: {error}", file.display()))?;
                let fallback_name = dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("unnamed")
                    .to_owned();
                let skill = parse_skill(&fallback_name, &text, &file);
                skills.entry(skill.name.clone()).or_insert(skill);
            }
        }
        let disabled: BTreeSet<String> = disabled
            .iter()
            .filter(|name| !name.is_empty())
            .cloned()
            .collect();
        for name in &disabled {
            if !skills.contains_key(name) {
                return Err(format!("unknown skill in skills.disabled: {name}"));
            }
        }
        for name in &disabled {
            skills.remove(name);
        }
        Ok(Self { skills, disabled })
    }

    pub fn names(&self) -> Vec<&str> {
        self.skills.keys().map(String::as_str).collect()
    }
}

#[async_trait]
impl SkillCatalog for Skills {
    fn catalog_prompt(&self) -> String {
        self.skills
            .values()
            .map(|skill| {
                let mut line = format!("- {}: {}", skill.name, skill.description);
                if !skill.when_to_use.trim().is_empty() {
                    line.push_str(&format!(" (use when: {})", skill.when_to_use.trim()));
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn load(&self, name: &str) -> Result<ActiveSkill, String> {
        if self.disabled.contains(name) {
            return Err(format!("skill is disabled: {name}"));
        }
        let skill = self
            .skills
            .get(name)
            .ok_or_else(|| format!("unknown skill: {name}"))?;
        Ok(ActiveSkill {
            name: skill.name.clone(),
            version: skill.version.clone(),
            hash: fnv_hex(&skill.body),
            body: skill.body.clone(),
            path: skill.path.clone(),
        })
    }

    fn is_disabled(&self, name: &str) -> bool {
        self.disabled.contains(name)
    }
}

fn parse_skill(fallback_name: &str, text: &str, path: &Path) -> Skill {
    let path_text = path.display().to_string();
    let mut name = fallback_name.to_owned();
    let mut description = String::new();
    let mut when_to_use = String::new();
    let mut version = "0".to_owned();
    let mut body = text.trim().to_owned();

    let lines: Vec<&str> = text.lines().collect();
    if lines.first().map(|line| line.trim()) == Some("---") {
        if let Some(end) = lines.iter().skip(1).position(|line| line.trim() == "---") {
            let end = end + 1;
            for line in &lines[1..end] {
                let Some((key, value)) = line.split_once(':') else {
                    continue;
                };
                let value = value.trim().trim_matches('"').to_owned();
                match key.trim() {
                    "name" if !value.is_empty() => name = value,
                    "description" => description = value,
                    "when_to_use" | "when-to-use" => when_to_use = value,
                    "version" if !value.is_empty() => version = value,
                    _ => {}
                }
            }
            body = lines[end + 1..].join("\n").trim().to_owned();
        }
    }
    if description.is_empty() {
        description = body.lines().next().unwrap_or("").trim().to_owned();
    }
    if description.is_empty() {
        description = name.clone();
    }
    Skill {
        name,
        description,
        when_to_use,
        version,
        body,
        path: path_text,
    }
}

fn fnv_hex(text: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// 模型调用它按需加载 Skill。正文写入会话激活事件，下一步进入上下文。
pub struct LoadSkillTool {
    skills: Arc<dyn SkillCatalog>,
    store: Arc<dyn Store>,
    max_active: usize,
    max_active_tokens: u64,
}

impl LoadSkillTool {
    /// `max_active` 与 `max_active_tokens` 限制会话中同时激活的 Skill。
    pub fn new(
        skills: Arc<dyn SkillCatalog>,
        store: Arc<dyn Store>,
        max_active: usize,
        max_active_tokens: u64,
    ) -> Self {
        Self {
            skills,
            store,
            max_active,
            max_active_tokens,
        }
    }
}

#[async_trait]
impl Tool for LoadSkillTool {
    fn name(&self) -> &str {
        "load_skill"
    }

    fn description(&self) -> &str {
        "Load a skill's full instructions into the session context. Use the name from the skill catalog."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Skill name from the catalog." }
            },
            "required": ["name"],
            "additionalProperties": false
        })
    }

    fn class(&self, _args: &Value, ctx: &ToolCtx<'_>) -> ExecClass {
        ExecClass::Exclusive(format!("skill-session:{}", ctx.session))
    }

    async fn call(&self, ctx: &ToolCtx<'_>, args: &Value) -> Result<Value, ToolError> {
        let name = strict_name(args)?;
        let skill = self
            .skills
            .load(name)
            .await
            .map_err(|message| ToolError::not_found(message))?;
        let view = self
            .store
            .session_view(ctx.session)
            .await
            .map_err(ToolError::io)?;
        let active_skills: Vec<&ActiveSkill> = view
            .active_skills
            .iter()
            .filter(|active| !self.skills.is_disabled(&active.name))
            .collect();
        if let Some(active) = active_skills
            .iter()
            .find(|active| active.name == skill.name)
        {
            return Ok(json!({
                "name": active.name,
                "version": active.version,
                "status": "already_active"
            }));
        }
        if active_skills.len() >= self.max_active {
            return Err(ToolError::limit(format!(
                "active skill count limit {} reached; unload a skill first",
                self.max_active
            )));
        }
        let active_tokens: u64 = active_skills
            .iter()
            .map(|active| 4 + estimate_tokens(&render_skill(active)))
            .sum();
        let candidate = 4 + estimate_tokens(&render_skill(&skill));
        if active_tokens.saturating_add(candidate) > self.max_active_tokens {
            return Err(ToolError::limit(format!(
                "active skill token budget {} exceeded; unload a skill first",
                self.max_active_tokens
            )));
        }
        self.store
            .activate_skill(ctx.lease, ctx.session, &skill)
            .await
            .map_err(ToolError::io)?;
        Ok(json!({
            "name": skill.name,
            "version": skill.version,
            "status": "activated"
        }))
    }
}

/// 卸载一个已激活的 Skill。
pub struct UnloadSkillTool {
    store: Arc<dyn Store>,
}

impl UnloadSkillTool {
    pub fn new(store: Arc<dyn Store>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for UnloadSkillTool {
    fn name(&self) -> &str {
        "unload_skill"
    }

    fn description(&self) -> &str {
        "Remove an active skill from the session context when it no longer applies."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Active skill name." }
            },
            "required": ["name"],
            "additionalProperties": false
        })
    }

    fn class(&self, _args: &Value, ctx: &ToolCtx<'_>) -> ExecClass {
        ExecClass::Exclusive(format!("skill-session:{}", ctx.session))
    }

    async fn call(&self, ctx: &ToolCtx<'_>, args: &Value) -> Result<Value, ToolError> {
        let name = strict_name(args)?;
        let view = self
            .store
            .session_view(ctx.session)
            .await
            .map_err(ToolError::io)?;
        if !view.active_skills.iter().any(|skill| skill.name == name) {
            return Err(ToolError::not_found(format!("inactive skill: {name}")));
        }
        self.store
            .deactivate_skill(ctx.lease, ctx.session, name)
            .await
            .map_err(ToolError::io)?;
        Ok(json!({ "name": name, "status": "deactivated" }))
    }
}

fn strict_name(args: &Value) -> Result<&str, ToolError> {
    let object = args
        .as_object()
        .ok_or_else(|| ToolError::invalid_args("arguments must be an object"))?;
    for key in object.keys() {
        if key != "name" {
            return Err(ToolError::invalid_args(format!("unknown argument: {key}")));
        }
    }
    object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| ToolError::invalid_args("name is required"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_store::JsonlStore;

    fn root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("agent-skills-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn write_skill(root: &Path, dir: &str, text: &str) {
        let path = root.join(dir);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("SKILL.md"), text).unwrap();
    }

    #[tokio::test]
    async fn parses_catalog_and_loads_snapshot() {
        let root = root("parse");
        write_skill(
            &root,
            "review",
            "---\nname: review\ndescription: Review code\nwhen_to_use: after a change\nversion: 2\n---\n# Review\nCheck tests.\n",
        );
        let skills = Skills::load_roots(std::slice::from_ref(&root)).unwrap();
        let prompt = skills.catalog_prompt();
        assert!(prompt.contains("review"));
        assert!(prompt.contains("Review code"));
        assert!(prompt.contains("after a change"));
        let loaded = skills.load("review").await.unwrap();
        assert_eq!(loaded.version, "2");
        assert!(loaded.body.contains("Check tests."));
        assert!(!loaded.hash.is_empty());
    }

    #[test]
    fn falls_back_to_directory_name_and_first_line() {
        let root = root("fallback");
        write_skill(&root, "plain", "Do the thing carefully.\nSecond line.");
        let skills = Skills::load_roots(std::slice::from_ref(&root)).unwrap();
        assert_eq!(skills.names(), vec!["plain"]);
        assert!(skills.catalog_prompt().contains("Do the thing carefully."));
    }

    #[tokio::test]
    async fn load_tool_activates_skill_in_session() {
        let dir = root("tool");
        write_skill(
            &dir,
            "review",
            "---\nname: review\ndescription: Review code\n---\nCheck the diff.",
        );
        let skills: Arc<dyn SkillCatalog> =
            Arc::new(Skills::load_roots(std::slice::from_ref(&dir)).unwrap());
        let store = Arc::new(JsonlStore::open(root("store")).unwrap());
        store.seed("t1", "s1", "hi").unwrap();
        let lease = store.acquire("s1", "w1").await.unwrap();
        let tool = LoadSkillTool::new(skills, store.clone(), 8, 100_000);
        let cancel = tokio_util::sync::CancellationToken::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let ctx = ToolCtx {
            turn: "t1",
            session: "s1",
            step: 0,
            call_id: "c1",
            workspace: &dir,
            lease: &lease,
            cancel: &cancel,
            deadline,
            call_timeout: std::time::Duration::from_secs(5),
            output: None,
        };
        let args = json!({ "name": "review" });
        tool.call(&ctx, &args).await.unwrap();
        let view = store.session_view("s1").await.unwrap();
        assert_eq!(view.active_skills.len(), 1);
        assert!(view.active_skills[0].body.contains("Check the diff."));

        let unload = UnloadSkillTool::new(store.clone());
        unload
            .call(&ctx, &json!({ "name": "review" }))
            .await
            .unwrap();
        let view = store.session_view("s1").await.unwrap();
        assert!(view.active_skills.is_empty());
    }

    #[tokio::test]
    async fn disabled_skill_is_hidden_and_rejected() {
        let dir = root("disabled");
        write_skill(&dir, "review", "Review body");
        write_skill(&dir, "plain", "Plain body");
        let skills =
            Skills::load_roots_with_disabled(std::slice::from_ref(&dir), &["review".to_owned()])
                .unwrap();
        assert_eq!(skills.names(), vec!["plain"]);
        assert!(!skills.catalog_prompt().contains("review"));
        assert!(skills.is_disabled("review"));
        assert!(skills
            .load("review")
            .await
            .unwrap_err()
            .contains("disabled"));
        let missing =
            Skills::load_roots_with_disabled(std::slice::from_ref(&dir), &["missing".to_owned()]);
        assert!(missing.is_err());
    }

    #[tokio::test]
    async fn load_tool_enforces_count_and_token_budget() {
        let dir = root("limits");
        write_skill(&dir, "one", "first body");
        write_skill(&dir, "two", "second body");
        let skills: Arc<dyn SkillCatalog> =
            Arc::new(Skills::load_roots(std::slice::from_ref(&dir)).unwrap());
        let store = Arc::new(JsonlStore::open(root("store-limits")).unwrap());
        store.seed("t1", "s1", "hi").unwrap();
        let lease = store.acquire("s1", "w1").await.unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let ctx = ToolCtx {
            turn: "t1",
            session: "s1",
            step: 0,
            call_id: "c1",
            workspace: &dir,
            lease: &lease,
            cancel: &cancel,
            deadline,
            call_timeout: std::time::Duration::from_secs(5),
            output: None,
        };
        let tool = LoadSkillTool::new(skills, store.clone(), 1, 100_000);
        tool.call(&ctx, &json!({ "name": "one" })).await.unwrap();
        let error = tool
            .call(&ctx, &json!({ "name": "two" }))
            .await
            .unwrap_err();
        assert_eq!(error.code, agent_core::ToolErrorCode::Limit);
        UnloadSkillTool::new(store.clone())
            .call(&ctx, &json!({ "name": "one" }))
            .await
            .unwrap();

        let tiny: Arc<dyn SkillCatalog> =
            Arc::new(Skills::load_roots(std::slice::from_ref(&dir)).unwrap());
        let tiny_tool = LoadSkillTool::new(tiny, store, 8, 1);
        let error = tiny_tool
            .call(&ctx, &json!({ "name": "one" }))
            .await
            .unwrap_err();
        assert_eq!(error.code, agent_core::ToolErrorCode::Limit);
    }

    #[tokio::test]
    async fn disabled_active_skill_does_not_consume_quota() {
        let dir = root("disabled-quota");
        write_skill(&dir, "one", "first body");
        write_skill(&dir, "two", "second body");
        let store = Arc::new(JsonlStore::open(root("store-disabled-quota")).unwrap());
        store.seed("t1", "s1", "hi").unwrap();
        let lease = store.acquire("s1", "w1").await.unwrap();
        store
            .activate_skill(
                &lease,
                "s1",
                &ActiveSkill {
                    name: "one".to_owned(),
                    version: "1".to_owned(),
                    hash: "h".to_owned(),
                    body: "first body".to_owned(),
                    path: "one/SKILL.md".to_owned(),
                },
            )
            .await
            .unwrap();
        let skills: Arc<dyn SkillCatalog> = Arc::new(
            Skills::load_roots_with_disabled(std::slice::from_ref(&dir), &["one".to_owned()])
                .unwrap(),
        );
        let cancel = tokio_util::sync::CancellationToken::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let ctx = ToolCtx {
            turn: "t1",
            session: "s1",
            step: 0,
            call_id: "c1",
            workspace: &dir,
            lease: &lease,
            cancel: &cancel,
            deadline,
            call_timeout: std::time::Duration::from_secs(5),
            output: None,
        };
        let tool = LoadSkillTool::new(skills, store.clone(), 1, 100_000);
        let result = tool.call(&ctx, &json!({ "name": "two" })).await.unwrap();
        assert_eq!(result["status"], "activated");

        let store2 = Arc::new(JsonlStore::open(root("store-disabled-token-quota")).unwrap());
        store2.seed("t2", "s2", "hi").unwrap();
        let lease2 = store2.acquire("s2", "w1").await.unwrap();
        store2
            .activate_skill(
                &lease2,
                "s2",
                &ActiveSkill {
                    name: "one".to_owned(),
                    version: "1".to_owned(),
                    hash: "h".to_owned(),
                    body: "z".repeat(5000),
                    path: "one/SKILL.md".to_owned(),
                },
            )
            .await
            .unwrap();
        let skills2: Arc<dyn SkillCatalog> = Arc::new(
            Skills::load_roots_with_disabled(std::slice::from_ref(&dir), &["one".to_owned()])
                .unwrap(),
        );
        let ctx2 = ToolCtx {
            turn: "t2",
            session: "s2",
            step: 0,
            call_id: "c2",
            workspace: &dir,
            lease: &lease2,
            cancel: &cancel,
            deadline,
            call_timeout: std::time::Duration::from_secs(5),
            output: None,
        };
        let token_tool = LoadSkillTool::new(skills2, store2, 8, 100);
        let result = token_tool
            .call(&ctx2, &json!({ "name": "two" }))
            .await
            .unwrap();
        assert_eq!(result["status"], "activated");
    }

    #[tokio::test]
    async fn unknown_skill_is_not_found() {
        let dir = root("unknown");
        write_skill(&dir, "review", "body");
        let skills: Arc<dyn SkillCatalog> =
            Arc::new(Skills::load_roots(std::slice::from_ref(&dir)).unwrap());
        let store = Arc::new(JsonlStore::open(root("store2")).unwrap());
        store.seed("t1", "s1", "hi").unwrap();
        let lease = store.acquire("s1", "w1").await.unwrap();
        let tool = LoadSkillTool::new(skills, store, 8, 100_000);
        let cancel = tokio_util::sync::CancellationToken::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let ctx = ToolCtx {
            turn: "t1",
            session: "s1",
            step: 0,
            call_id: "c1",
            workspace: &dir,
            lease: &lease,
            cancel: &cancel,
            deadline,
            call_timeout: std::time::Duration::from_secs(5),
            output: None,
        };
        let error = tool
            .call(&ctx, &json!({ "name": "missing" }))
            .await
            .unwrap_err();
        assert_eq!(error.code, agent_core::ToolErrorCode::NotFound);
    }
}
