//! 工具参数读取与校验。参数只在这一层检查一次。

use agent_core::ToolError;
use serde_json::{Map, Value};

pub type Args = Map<String, Value>;

pub fn object(args: &Value) -> Result<&Args, ToolError> {
    args.as_object()
        .ok_or_else(|| ToolError::invalid_args("arguments must be a JSON object"))
}

pub fn reject_unknown(args: &Args, allowed: &[&str]) -> Result<(), ToolError> {
    for key in args.keys() {
        if !allowed.iter().any(|name| name == key) {
            return Err(ToolError::invalid_args(format!(
                "unknown argument {key:?}; allowed: {}",
                allowed.join(", ")
            )));
        }
    }
    Ok(())
}

pub fn required_str<'a>(args: &'a Args, key: &str) -> Result<&'a str, ToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::invalid_args(format!("{key} must be a string")))
}

pub fn optional_str<'a>(args: &'a Args, key: &str) -> Result<Option<&'a str>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(ToolError::invalid_args(format!("{key} must be a string"))),
    }
}

pub fn optional_bool(args: &Args, key: &str, default: bool) -> Result<bool, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(ToolError::invalid_args(format!("{key} must be a boolean"))),
    }
}

pub fn optional_u64(
    args: &Args,
    key: &str,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, ToolError> {
    let value = match args.get(key) {
        None | Some(Value::Null) => default,
        Some(Value::Number(number)) => number
            .as_u64()
            .ok_or_else(|| ToolError::invalid_args(format!("{key} must be a positive integer")))?,
        Some(_) => {
            return Err(ToolError::invalid_args(format!(
                "{key} must be a positive integer"
            )))
        }
    };
    if value < min || value > max {
        return Err(ToolError::invalid_args(format!(
            "{key} must be between {min} and {max}"
        )));
    }
    Ok(value)
}
