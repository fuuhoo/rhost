//! Anthropic Messages API（`/v1/messages`）协议适配层。
//!
//! 内部消息模型一律是 OpenAI 形状（`system`/`user`/`assistant`/`tool` +
//! `tool_calls`），本模块负责：
//! - 把内部消息翻译成 Anthropic 的 `system` 参数 + `messages` 内容块结构
//! - 把 OpenAI 工具定义翻译成 Anthropic 的 `input_schema` 形态
//! - 把 Anthropic 的 SSE 事件翻译回与 OpenAI 路径相同的增量语义
//!
//! 前端只认 `ai-token` / `ai-tool-calls` / `ai-done` 事件，与协议无关，
//! 因此两条协议路径在前端完全同构。

use serde_json::{json, Value};

use super::AiMessage;

/// Anthropic 协议版本头（官方文档固定值）
pub(crate) const ANTHROPIC_VERSION: &str = "2023-06-01";

/// `/v1/messages` 端点：Base URL 已含 `/v1` 时不重复拼接
pub(crate) fn messages_endpoint(base: &str) -> String {
    let b = base.trim().trim_end_matches('/');
    if b.ends_with("/v1") {
        format!("{b}/messages")
    } else {
        format!("{b}/v1/messages")
    }
}

/// 模型列表端点（测试连接探活用）
pub(crate) fn models_endpoint(base: &str) -> String {
    let b = base.trim().trim_end_matches('/');
    if b.ends_with("/v1") {
        format!("{b}/models")
    } else {
        format!("{b}/v1/models")
    }
}

/// 转换结果：system 文本（多条合并）与 Anthropic messages 数组
pub(crate) struct Converted {
    /// 多条 system 消息按顺序以空行拼接（Anthropic 的 system 是顶层参数）
    pub system: Option<String>,
    /// Anthropic messages 数组
    pub messages: Vec<Value>,
}

/// 把内部（OpenAI 形状）消息转换为 Anthropic 消息结构。
///
/// 关键映射：
/// - `system`/`developer` → 顶层 `system` 参数（合并）
/// - `assistant.tool_calls` → 内容块 `tool_use`（input 由 arguments JSON 解析）
/// - `tool` 角色消息 → `user` 消息里的 `tool_result` 块；连续多个合并进同一条 user 消息
///   （Anthropic 要求同一轮的多个工具结果放在一条 user 消息里）
/// - 多模态：OpenAI 的 `image_url`（data URL / http URL）→ Anthropic 的 image 块
pub(crate) fn convert_messages(messages: &[AiMessage]) -> Converted {
    let mut systems: Vec<String> = Vec::new();
    let mut out: Vec<Value> = Vec::new();

    for m in messages {
        match m.role.as_str() {
            "system" | "developer" => {
                if let Some(s) = content_text(&m.content) {
                    if !s.trim().is_empty() {
                        systems.push(s);
                    }
                }
            }
            "tool" => {
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": m.tool_call_id.clone().unwrap_or_default(),
                    "content": content_text(&m.content).unwrap_or_default(),
                });
                push_tool_result(&mut out, block);
            }
            "assistant" => {
                let mut blocks: Vec<Value> = Vec::new();
                if let Some(t) = content_text(&m.content) {
                    if !t.is_empty() {
                        blocks.push(json!({ "type": "text", "text": t }));
                    }
                }
                if let Some(calls) = &m.tool_calls {
                    for c in calls {
                        // arguments 是 JSON 字符串；解析失败则退化为空对象（上游会报参数缺失，
                        // 比整轮请求失败更可诊断）
                        let input: Value = serde_json::from_str(&c.function.arguments)
                            .unwrap_or_else(|_| json!({}));
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": c.id,
                            "name": c.function.name,
                            "input": input,
                        }));
                    }
                }
                if blocks.is_empty() {
                    blocks.push(json!({ "type": "text", "text": "" }));
                }
                out.push(json!({ "role": "assistant", "content": blocks }));
            }
            _ => {
                out.push(json!({
                    "role": "user",
                    "content": convert_user_content(&m.content),
                }));
            }
        }
    }

    let system = if systems.is_empty() {
        None
    } else {
        Some(systems.join("\n\n"))
    };
    Converted { system, messages: out }
}

/// tool_result 块入栈：连续的工具结果合并进同一条 user 消息
fn push_tool_result(out: &mut Vec<Value>, block: Value) {
    if let Some(last) = out.last_mut() {
        if last.get("role").and_then(|r| r.as_str()) == Some("user") {
            if let Some(blocks) = last.get_mut("content").and_then(|c| c.as_array_mut()) {
                let all_tool_result = blocks
                    .iter()
                    .all(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_result"));
                if all_tool_result {
                    blocks.push(block);
                    return;
                }
            }
        }
    }
    out.push(json!({ "role": "user", "content": [block] }));
}

/// 取消息正文文本：字符串直接取；内容块数组则拼接其中的 text 块
pub(crate) fn content_text(content: &Option<Value>) -> Option<String> {
    match content {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Array(parts)) => {
            let mut buf = String::new();
            for p in parts {
                if p.get("type").and_then(|t| t.as_str()) == Some("text") {
                    if let Some(t) = p.get("text").and_then(|t| t.as_str()) {
                        buf.push_str(t);
                    }
                }
            }
            Some(buf)
        }
        Some(other) => Some(other.to_string()),
    }
}

/// user 消息内容转换：字符串直通；OpenAI 内容块数组 → Anthropic 内容块数组
fn convert_user_content(content: &Option<Value>) -> Value {
    match content {
        None => Value::String(String::new()),
        Some(Value::String(s)) => Value::String(s.clone()),
        Some(Value::Array(parts)) => {
            let mut blocks: Vec<Value> = Vec::new();
            for p in parts {
                let ty = p.get("type").and_then(|t| t.as_str()).unwrap_or("");
                match ty {
                    "text" | "input_text" => {
                        if let Some(t) = p.get("text").and_then(|t| t.as_str()) {
                            blocks.push(json!({ "type": "text", "text": t }));
                        }
                    }
                    "image_url" | "input_image" => {
                        let url = p
                            .pointer("/image_url/url")
                            .and_then(|u| u.as_str())
                            .or_else(|| p.pointer("/image_url").and_then(|u| u.as_str()))
                            .or_else(|| p.get("url").and_then(|u| u.as_str()))
                            .unwrap_or("");
                        if let Some(b) = image_block(url) {
                            blocks.push(b);
                        }
                    }
                    _ => {}
                }
            }
            if blocks.is_empty() {
                Value::String(String::new())
            } else {
                Value::Array(blocks)
            }
        }
        Some(other) => other.clone(),
    }
}

/// 图片 URL → Anthropic image 块：data URL 走 base64 source，http(s) 走 url source
fn image_block(url: &str) -> Option<Value> {
    if url.is_empty() {
        return None;
    }
    if let Some(rest) = url.strip_prefix("data:") {
        // data:image/png;base64,XXXX
        let (meta, data) = rest.split_once(',')?;
        let media = meta.strip_prefix("image/").unwrap_or("png").split(';').next().unwrap_or("png");
        return Some(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": format!("image/{media}"),
                "data": data,
            }
        }));
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        return Some(json!({
            "type": "image",
            "source": { "type": "url", "url": url }
        }));
    }
    None
}

/// OpenAI 工具定义 → Anthropic 工具定义（`parameters` → `input_schema`）
pub(crate) fn convert_tools(tools: &Value) -> Option<Value> {
    let arr = tools.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for t in arr {
        let f = t.get("function").unwrap_or(t);
        let name = f.get("name").and_then(|n| n.as_str()).unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let mut tool = json!({ "name": name });
        if let Some(d) = f.get("description").and_then(|d| d.as_str()) {
            tool["description"] = json!(d);
        }
        tool["input_schema"] = f
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        out.push(tool);
    }
    (!out.is_empty()).then_some(Value::Array(out))
}

/// OpenAI tool_choice → Anthropic tool_choice
/// （`{"type":"function","function":{"name":X}}` → `{"type":"tool","name":X}`）
pub(crate) fn convert_tool_choice(tc: &Value) -> Option<Value> {
    let name = tc
        .pointer("/function/name")
        .and_then(|n| n.as_str())
        .or_else(|| tc.get("name").and_then(|n| n.as_str()))?;
    Some(json!({ "type": "tool", "name": name }))
}

/// 构造 Anthropic 请求体
pub(crate) fn build_body(
    model: &str,
    max_tokens: u32,
    system: Option<String>,
    messages: Vec<Value>,
    tools: Option<Value>,
    tool_choice: Option<Value>,
    stream: bool,
) -> Value {
    let mut body = json!({
        "model": model,
        "max_tokens": max_tokens,
        "messages": messages,
        "stream": stream,
    });
    if let Some(s) = system {
        body["system"] = json!(s);
    }
    if let Some(t) = tools {
        body["tools"] = t;
    }
    if let Some(tc) = tool_choice {
        body["tool_choice"] = tc;
    }
    body
}

/// 非流式响应体：取 content 里的 text 块拼接（tool_use 块忽略）
pub(crate) fn parse_text_response(v: &Value) -> String {
    let mut buf = String::new();
    if let Some(blocks) = v.get("content").and_then(|c| c.as_array()) {
        for b in blocks {
            if b.get("type").and_then(|t| t.as_str()) == Some("text") {
                if let Some(t) = b.get("text").and_then(|t| t.as_str()) {
                    buf.push_str(t);
                }
            }
        }
    }
    buf.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: &str, content: Option<Value>) -> AiMessage {
        AiMessage {
            role: role.into(),
            content,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    #[test]
    fn endpoint_avoids_duplicate_v1() {
        assert_eq!(
            messages_endpoint("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            messages_endpoint("https://api.anthropic.com/v1"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            messages_endpoint("https://api.anthropic.com/"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            models_endpoint("https://api.anthropic.com/v1"),
            "https://api.anthropic.com/v1/models"
        );
    }

    #[test]
    fn system_messages_merge_into_top_level_param() {
        let c = convert_messages(&[
            msg("system", Some(json!("规则一"))),
            msg("system", Some(json!("技能二"))),
            msg("user", Some(json!("你好"))),
        ]);
        assert_eq!(c.system.as_deref(), Some("规则一\n\n技能二"));
        assert_eq!(c.messages.len(), 1);
        assert_eq!(c.messages[0]["role"], json!("user"));
        assert_eq!(c.messages[0]["content"], json!("你好"));
    }

    #[test]
    fn assistant_tool_calls_become_tool_use_blocks() {
        use super::super::{ToolCall, ToolFn};
        let mut m = msg("assistant", Some(json!("我先读文件")));
        m.tool_calls = Some(vec![ToolCall {
            id: "call_1".into(),
            call_type: "function".into(),
            function: ToolFn {
                name: "read_file".into(),
                arguments: "{\"path\":\"/etc/hosts\"}".into(),
            },
        }]);
        let c = convert_messages(&[m]);
        let blocks = c.messages[0]["content"].as_array().expect("blocks");
        assert_eq!(blocks[0]["type"], json!("text"));
        assert_eq!(blocks[1]["type"], json!("tool_use"));
        assert_eq!(blocks[1]["id"], json!("call_1"));
        assert_eq!(blocks[1]["name"], json!("read_file"));
        assert_eq!(blocks[1]["input"]["path"], json!("/etc/hosts"));
    }

    #[test]
    fn consecutive_tool_results_merge_into_one_user_message() {
        let mut t1 = msg("tool", Some(json!("ok1")));
        t1.tool_call_id = Some("c1".into());
        let mut t2 = msg("tool", Some(json!("ok2")));
        t2.tool_call_id = Some("c2".into());
        let c = convert_messages(&[t1, t2]);
        assert_eq!(c.messages.len(), 1);
        assert_eq!(c.messages[0]["role"], json!("user"));
        let blocks = c.messages[0]["content"].as_array().expect("blocks");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["tool_use_id"], json!("c1"));
        assert_eq!(blocks[1]["tool_use_id"], json!("c2"));
    }

    #[test]
    fn image_parts_convert_to_anthropic_blocks() {
        let content = json!([
            { "type": "text", "text": "看图" },
            { "type": "image_url", "image_url": { "url": "data:image/png;base64,QUJD" } },
            { "type": "image_url", "image_url": { "url": "https://x.test/a.png" } },
        ]);
        let c = convert_messages(&[msg("user", Some(content))]);
        let blocks = c.messages[0]["content"].as_array().expect("blocks");
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[1]["type"], json!("image"));
        assert_eq!(blocks[1]["source"]["type"], json!("base64"));
        assert_eq!(blocks[1]["source"]["media_type"], json!("image/png"));
        assert_eq!(blocks[1]["source"]["data"], json!("QUJD"));
        assert_eq!(blocks[2]["source"]["type"], json!("url"));
        assert_eq!(blocks[2]["source"]["url"], json!("https://x.test/a.png"));
    }

    #[test]
    fn tools_and_tool_choice_convert() {
        let tools = json!([{
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "读文件",
                "parameters": { "type": "object", "properties": { "path": { "type": "string" } } }
            }
        }]);
        let converted = convert_tools(&tools).expect("tools");
        let t0 = &converted[0];
        assert_eq!(t0["name"], json!("read_file"));
        assert_eq!(t0["description"], json!("读文件"));
        assert_eq!(t0["input_schema"]["type"], json!("object"));
        assert!(t0.get("parameters").is_none());

        let tc = convert_tool_choice(&json!({
            "type": "function",
            "function": { "name": "propose_plan" }
        }))
        .expect("choice");
        assert_eq!(tc["type"], json!("tool"));
        assert_eq!(tc["name"], json!("propose_plan"));
    }

    #[test]
    fn body_contains_required_fields() {
        let body = build_body(
            "claude-x",
            4096,
            Some("sys".into()),
            vec![json!({"role":"user","content":"hi"})],
            Some(json!([{"name":"t"}])),
            Some(json!({"type":"tool","name":"t"})),
            true,
        );
        assert_eq!(body["model"], json!("claude-x"));
        assert_eq!(body["max_tokens"], json!(4096));
        assert_eq!(body["system"], json!("sys"));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["tools"][0]["name"], json!("t"));
        assert_eq!(body["tool_choice"]["name"], json!("t"));
    }

    #[test]
    fn non_stream_text_extracted() {
        let v = json!({
            "content": [
                { "type": "text", "text": "第一段" },
                { "type": "tool_use", "id": "x", "name": "n", "input": {} },
                { "type": "text", "text": "第二段" }
            ]
        });
        assert_eq!(parse_text_response(&v), "第一段第二段");
    }
}
