//! Tool-call normalization and text-protocol fallback (FR-06).
//!
//! Ollama sends `arguments` as an object; OpenAI-compatible endpoints send a
//! JSON string. Both become `ToolCall`. When a model cannot emit native tool
//! calls, a constrained JSON text protocol is used instead. A parse failure is
//! never executed — it becomes a clarification request.

use loom_core::message::ToolCall;
use serde_json::Value;

/// FR-06: two retries, then clarify.
pub const MAX_PARSE_RETRIES: u32 = 2;

#[derive(Debug, Clone, PartialEq)]
pub enum ToolParseOutcome {
    Calls(Vec<ToolCall>),
    /// The model tried to call a tool but the payload was not valid.
    Malformed(String),
    /// No tool call at all: a normal answer.
    None,
}

/// Ollama: `[{"id":..,"function":{"name":..,"arguments":{..}}}]`
pub fn normalize_ollama_tool_calls(raw: &Value) -> Result<Vec<ToolCall>, String> {
    let arr = raw.as_array().ok_or("tool_calls 不是数组")?;
    let mut out = Vec::new();
    for item in arr {
        let f = item.get("function").ok_or("tool_call 缺少 function")?;
        let name = f.get("name").and_then(|n| n.as_str()).ok_or("tool_call 缺少 name")?;
        let args = f.get("arguments").cloned().unwrap_or(Value::Object(Default::default()));
        let args = coerce_arguments(args)?;
        let id = item
            .get("id")
            .and_then(|i| i.as_str())
            .map(String::from)
            .unwrap_or_else(|| format!("call_{}", uuid_like()));
        out.push(ToolCall { id, name: name.to_string(), arguments: args });
    }
    Ok(out)
}

/// OpenAI-compatible: `arguments` is a JSON-encoded string.
pub fn normalize_openai_tool_calls(raw: &Value) -> Result<Vec<ToolCall>, String> {
    let arr = raw.as_array().ok_or("tool_calls 不是数组")?;
    let mut out = Vec::new();
    for item in arr {
        let f = item.get("function").ok_or("tool_call 缺少 function")?;
        let name = f.get("name").and_then(|n| n.as_str()).ok_or("tool_call 缺少 name")?;
        let args_raw = f.get("arguments").cloned().unwrap_or(Value::Object(Default::default()));
        let args = coerce_arguments(args_raw)?;
        let id = item
            .get("id")
            .and_then(|i| i.as_str())
            .map(String::from)
            .unwrap_or_else(|| format!("call_{}", uuid_like()));
        out.push(ToolCall { id, name: name.to_string(), arguments: args });
    }
    Ok(out)
}

fn coerce_arguments(v: Value) -> Result<Value, String> {
    match v {
        Value::Object(_) => Ok(v),
        Value::String(s) => {
            if s.trim().is_empty() {
                return Ok(Value::Object(Default::default()));
            }
            serde_json::from_str::<Value>(&s).map_err(|e| format!("工具参数不是合法 JSON: {e}"))
        }
        Value::Null => Ok(Value::Object(Default::default())),
        other => Err(format!("工具参数类型非法: {}", kind_of(&other))),
    }
}

fn kind_of(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Constrained text protocol, used when `native_tools == false`.
///
/// Accepted shapes, in order:
///   `<tool_call>{"name":..,"arguments":{..}}</tool_call>`
///   ```json {"name":..,"arguments":{..}} ```
///   a bare `{"tool"/"name": .., "arguments"/"args": ..}` object
pub fn from_text_protocol(text: &str) -> ToolParseOutcome {
    let mut calls = Vec::new();
    let mut malformed: Option<String> = None;

    // 1. XML-ish tags
    for chunk in between_all(text, "<tool_call>", "</tool_call>") {
        match parse_call_object(&chunk) {
            Ok(c) => calls.push(c),
            Err(e) => malformed = Some(e),
        }
    }
    if !calls.is_empty() {
        return ToolParseOutcome::Calls(calls);
    }

    // 2. fenced json
    for chunk in fenced_json_blocks(text) {
        match parse_call_object(&chunk) {
            Ok(c) => calls.push(c),
            Err(e) => {
                if malformed.is_none() {
                    malformed = Some(e)
                }
            }
        }
    }
    if !calls.is_empty() {
        return ToolParseOutcome::Calls(calls);
    }

    // 3. bare object
    if let Some(start) = text.find('{') {
        if let Some(end) = text.rfind('}') {
            if end > start {
                match parse_call_object(&text[start..=end]) {
                    Ok(c) => return ToolParseOutcome::Calls(vec![c]),
                    Err(e) => {
                        if malformed.is_none() && looks_like_call(text) {
                            malformed = Some(e);
                        }
                    }
                }
            }
        }
    }

    match malformed {
        Some(e) => ToolParseOutcome::Malformed(e),
        None => ToolParseOutcome::None,
    }
}

fn looks_like_call(text: &str) -> bool {
    text.contains("\"tool\"") || text.contains("\"arguments\"") || text.contains("\"args\"")
}

fn parse_call_object(s: &str) -> Result<ToolCall, String> {
    let v: Value = serde_json::from_str(s.trim()).map_err(|e| format!("工具调用 JSON 非法: {e}"))?;
    let name = v
        .get("name")
        .or_else(|| v.get("tool"))
        .and_then(|n| n.as_str())
        .ok_or("工具调用缺少 name/tool 字段")?;
    let args = v
        .get("arguments")
        .or_else(|| v.get("args"))
        .cloned()
        .unwrap_or(Value::Object(Default::default()));
    let args = coerce_arguments(args)?;
    Ok(ToolCall {
        id: format!("call_{}", uuid_like()),
        name: name.to_string(),
        arguments: args,
    })
}

fn between_all(text: &str, open: &str, close: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(open) {
        let after = &rest[i + open.len()..];
        match after.find(close) {
            Some(j) => {
                out.push(after[..j].to_string());
                rest = &after[j + close.len()..];
            }
            None => break,
        }
    }
    out
}

fn fenced_json_blocks(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("```") {
        let after = &rest[i + 3..];
        let after = after.strip_prefix("json").unwrap_or(after);
        let after = after.strip_prefix('\n').unwrap_or(after);
        match after.find("```") {
            Some(j) => {
                out.push(after[..j].to_string());
                rest = &after[j + 3..];
            }
            None => break,
        }
    }
    out
}

fn uuid_like() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{n:x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ollama_object_arguments() {
        let raw = json!([{"id":"c1","function":{"name":"read_file","arguments":{"path":"a.rs"}}}]);
        let calls = normalize_ollama_tool_calls(&raw).unwrap();
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].arguments["path"], "a.rs");
    }

    #[test]
    fn openai_string_arguments() {
        let raw = json!([{"id":"c1","function":{"name":"read_file","arguments":"{\"path\":\"a.rs\"}"}}]);
        let calls = normalize_openai_tool_calls(&raw).unwrap();
        assert_eq!(calls[0].arguments["path"], "a.rs");
    }

    #[test]
    fn invalid_json_arguments_are_rejected_not_executed() {
        let raw = json!([{"id":"c1","function":{"name":"x","arguments":"{oops"}}]);
        assert!(normalize_openai_tool_calls(&raw).is_err());
    }

    #[test]
    fn text_protocol_tag() {
        let t = "I will read it.\n<tool_call>{\"name\":\"read_file\",\"arguments\":{\"path\":\"a\"}}</tool_call>";
        match from_text_protocol(t) {
            ToolParseOutcome::Calls(c) => assert_eq!(c[0].name, "read_file"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn text_protocol_fence() {
        let t = "```json\n{\"tool\":\"search\",\"args\":{\"q\":\"x\"}}\n```";
        match from_text_protocol(t) {
            ToolParseOutcome::Calls(c) => {
                assert_eq!(c[0].name, "search");
                assert_eq!(c[0].arguments["q"], "x");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn plain_answer_is_not_a_call() {
        assert_eq!(from_text_protocol("The answer is 42."), ToolParseOutcome::None);
    }

    #[test]
    fn malformed_call_is_reported() {
        let t = "<tool_call>{\"name\":\"x\",\"arguments\":{oops}</tool_call>";
        matches!(from_text_protocol(t), ToolParseOutcome::Malformed(_));
    }
}
