//! 工具集合与进程执行原语。
//!
//! Registry 实现 [`Toolbox`]，Turn 循环通过端口访问工具。
//! `spawn_logged` 把子进程的 stdout/stderr 写入日志文件，供工具与后台任务复用。

mod process;

use agent_core::{ExecClass, Tool, ToolCall, ToolSpec, Toolbox};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

pub use process::spawn_logged;

#[derive(Default)]
pub struct Registry {
    tools: HashMap<String, Arc<dyn Tool>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, tool: Arc<dyn Tool>) -> &mut Self {
        self.tools.insert(tool.name().to_owned(), tool);
        self
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut specs: Vec<ToolSpec> = self
            .tools
            .values()
            .map(|tool| ToolSpec {
                name: tool.name().to_owned(),
                description: tool.description().to_owned(),
                parameters: tool.parameters(),
            })
            .collect();
        specs.sort_by(|left, right| left.name.cmp(&right.name));
        specs
    }
}

#[async_trait]
impl Toolbox for Registry {
    fn specs(&self) -> Vec<ToolSpec> {
        Registry::specs(self)
    }

    fn class_of(&self, call: &ToolCall) -> ExecClass {
        self.tools
            .get(&call.name)
            .map(|tool| tool.class(&call.args))
            .unwrap_or(ExecClass::Parallel)
    }

    async fn run(&self, call: ToolCall) -> Result<Value, String> {
        let tool = self
            .tools
            .get(&call.name)
            .cloned()
            .ok_or_else(|| format!("unknown tool: {}", call.name))?;
        tool.call(&call.args).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde_json::json;

    struct Echo;

    #[async_trait]
    impl Tool for Echo {
        fn name(&self) -> &str {
            "echo"
        }

        fn description(&self) -> &str {
            "Echo the arguments back."
        }

        fn parameters(&self) -> Value {
            json!({
                "type": "object",
                "properties": { "x": { "type": "number" } },
                "required": ["x"]
            })
        }

        fn class(&self, _args: &Value) -> ExecClass {
            ExecClass::Exclusive("echo".to_owned())
        }

        async fn call(&self, args: &Value) -> Result<Value, String> {
            Ok(args.clone())
        }
    }

    fn call(name: &str, args: Value) -> ToolCall {
        ToolCall {
            id: "c1".to_owned(),
            name: name.to_owned(),
            args,
            invalid: None,
        }
    }

    #[tokio::test]
    async fn registry_dispatches_by_name() {
        let mut registry = Registry::new();
        registry.add(Arc::new(Echo));

        let specs = registry.specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "echo");
        assert_eq!(specs[0].description, "Echo the arguments back.");
        assert_eq!(specs[0].parameters["required"], json!(["x"]));
        assert_eq!(
            registry.class_of(&call("echo", json!({}))),
            ExecClass::Exclusive("echo".to_owned())
        );
        assert_eq!(
            registry.run(call("echo", json!({"x": 1}))).await.unwrap(),
            json!({"x": 1})
        );
    }

    #[tokio::test]
    async fn unknown_tool_is_an_error() {
        let registry = Registry::new();
        let error = registry.run(call("missing", json!({}))).await.unwrap_err();
        assert!(error.contains("unknown tool"));
    }
}
