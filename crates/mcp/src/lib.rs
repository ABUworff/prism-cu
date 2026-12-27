//! 极简 MCP stdio 服务端骨架：JSON-RPC 2.0、工具注册、通知不回包。
//!
//! 只依赖 serde_json，context / office / cu 三个 MCP 服务共用这一层，
//! 避免每个二进制各写一遍协议处理。

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};

/// 把一行 JSON-RPC 响应写到输出并立即 flush（stdout 必须逐行落盘，前端按行读）。
fn write_response(out: &mut impl Write, response: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut *out, response)?;
    out.write_all(b"\n")?;
    out.flush()
}

/// 工具处理函数：返回可 JSON 化的业务结果；Err 文本会作为 isError 内容回给模型。
pub type ToolHandler = Box<dyn Fn(&Value) -> Result<Value, String> + Send + Sync>;

pub struct Tool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    handler: ToolHandler,
}

impl Tool {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
        handler: impl Fn(&Value) -> Result<Value, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            input_schema,
            handler: Box::new(handler),
        }
    }

    pub fn call(&self, args: &Value) -> Result<Value, String> {
        (self.handler)(args)
    }

    fn descriptor(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
        })
    }
}

pub struct McpServer {
    name: String,
    version: String,
    tools: BTreeMap<String, Tool>,
}

impl McpServer {
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            tools: BTreeMap::new(),
        }
    }

    pub fn register(&mut self, tool: Tool) -> &mut Self {
        self.tools.insert(tool.name.clone(), tool);
        self
    }

    pub fn tool_count(&self) -> usize {
        self.tools.len()
    }

    pub fn tool_names(&self) -> Vec<&str> {
        self.tools.keys().map(String::as_str).collect()
    }

    /// 处理一行 JSON-RPC。通知（notifications/*）返回 None，不写任何响应。
    pub fn handle_line(&self, line: &str) -> Option<Value> {
        let request: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(err) => {
                return Some(err_result(Value::Null, -32700, &format!("JSON 解析失败：{err}")))
            }
        };
        let id = request.get("id").cloned();
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");

        if method.starts_with("notifications/") {
            return None;
        }
        let id = id.unwrap_or(Value::Null);

        match method {
            "initialize" => Some(ok_result(
                id,
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": self.name, "version": self.version },
                }),
            )),
            "ping" => Some(ok_result(id, json!({}))),
            "tools/list" => {
                let tools: Vec<Value> = self.tools.values().map(Tool::descriptor).collect();
                Some(ok_result(id, json!({ "tools": tools })))
            }
            "tools/call" => {
                let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                let Some(tool) = self.tools.get(name) else {
                    return Some(ok_result(
                        id,
                        error_text(&format!("未知工具：{name}")),
                    ));
                };
                let result = match tool.call(&args) {
                    Ok(value) => text_result(value),
                    Err(message) => error_text(&message),
                };
                Some(ok_result(id, result))
            }
            _ => Some(err_result(id, -32601, &format!("未知方法：{method}"))),
        }
    }

    /// 读取 stdin 的每一行并写回响应；通知不产生任何字节。
    ///
    /// 单线程串行版本：`prism-cancel` 之类必须能插队/立即返回的请求会被前面的长动作挡住，
    /// 常驻服务请用 [`McpServer::serve_stdio_concurrent`]。
    pub fn serve_stdio(&self) -> io::Result<()> {
        let stdin = io::stdin();
        let mut stdout = io::stdout();
        for line in stdin.lock().lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            if let Some(response) = self.handle_line(&line) {
                write_response(&mut stdout, &response)?;
            }
        }
        Ok(())
    }

    /// 并发版 stdio 服务：stdin 逐行读入，**每个请求在独立线程**上调 `handle_line`，
    /// 响应经共享 stdout 互斥写回一行并 flush；通知（`notifications/*`）不回包；
    /// 读到 EOF 后 join 尚未完成的工作线程再返回。
    ///
    /// 约定与边界：
    /// - 只保证「每行一个完整 JSON-RPC 响应」不被写坏（stdout 加锁），**不保证**响应顺序与请求顺序一致，
    ///   协议层靠 `id` 配对；需要严格有序的调用方请用 `serve_stdio`。
    /// - 请求之间的并发安全由 `McpServer` 自身保证：工具 handler 是 `Send + Sync`，
    ///   共享状态（如 CU 会话）由 handler 内部的锁保护。线程数随在途请求增长，不设上限。
    pub fn serve_stdio_concurrent(self: &Arc<Self>) -> io::Result<()> {
        let stdin = io::stdin();
        let stdout = Arc::new(Mutex::new(io::stdout()));
        let mut workers: Vec<std::thread::JoinHandle<()>> = Vec::new();
        for line in stdin.lock().lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            // 顺手回收已结束线程的句柄，避免长驻进程无限累积。
            workers.retain(|worker| !worker.is_finished());
            let server = Arc::clone(self);
            let stdout = Arc::clone(&stdout);
            workers.push(std::thread::spawn(move || {
                let Some(response) = server.handle_line(&line) else {
                    return;
                };
                match stdout.lock() {
                    Ok(mut out) => {
                        if let Err(err) = write_response(&mut *out, &response) {
                            eprintln!("MCP 响应写出失败：{err}");
                        }
                    }
                    Err(_) => eprintln!("MCP stdout 锁中毒，响应已丢弃"),
                }
            }));
        }
        for worker in workers {
            let _ = worker.join();
        }
        Ok(())
    }
}

pub fn ok_result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

pub fn err_result(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

pub fn text_result(value: Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": serde_json::to_string_pretty(&value).unwrap_or_default() }],
        "isError": false
    })
}

pub fn error_text(message: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "isError": true
    })
}

pub fn get_str<'a>(value: &'a Value, key: &str, default: &'a str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or(default)
}

pub fn get_i64(value: &Value, key: &str, default: i64) -> i64 {
    value.get(key).and_then(Value::as_i64).unwrap_or(default)
}

pub fn get_u64(value: &Value, key: &str, default: u64) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(default)
}

pub fn get_bool(value: &Value, key: &str, default: bool) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> McpServer {
        let mut server = McpServer::new("test", "1.0");
        server.register(Tool::new(
            "echo",
            "回显",
            json!({ "type": "object" }),
            |args| Ok(json!({ "echo": args.get("text").cloned().unwrap_or(Value::Null) })),
        ));
        server.register(Tool::new("boom", "失败", json!({}), |_| Err("炸了".into())));
        server
    }

    #[test]
    fn initialize_and_tools_list() {
        let s = server();
        let init = s.handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#).unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "test");
        let list = s.handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 2);
        assert_eq!(s.tool_count(), 2);
    }

    #[test]
    fn notifications_get_no_response() {
        let s = server();
        assert!(s
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .is_none());
        assert!(s
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{}}"#)
            .is_none());
    }

    #[test]
    fn tool_success_and_error_are_content_not_jsonrpc_errors() {
        let s = server();
        let ok = s
            .handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"echo","arguments":{"text":"hi"}}}"#)
            .unwrap();
        assert_eq!(ok["result"]["isError"], false);
        assert!(ok["result"]["content"][0]["text"].as_str().unwrap().contains("hi"));
        let bad = s
            .handle_line(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"boom","arguments":{}}}"#)
            .unwrap();
        assert_eq!(bad["result"]["isError"], true);
        assert!(bad.get("error").is_none());
    }

    #[test]
    fn unknown_method_and_bad_json() {
        let s = server();
        let unknown = s.handle_line(r#"{"jsonrpc":"2.0","id":5,"method":"nope"}"#).unwrap();
        assert_eq!(unknown["error"]["code"], -32601);
        let bad = s.handle_line("{").unwrap();
        assert_eq!(bad["error"]["code"], -32700);
    }

    #[test]
    fn handle_line_is_concurrently_callable_behind_arc() {
        let s = Arc::new(server());
        let mut workers = Vec::new();
        for i in 0..16 {
            let s = Arc::clone(&s);
            workers.push(std::thread::spawn(move || {
                let line = format!(
                    r#"{{"jsonrpc":"2.0","id":{},"method":"tools/call","params":{{"name":"echo","arguments":{{"text":"t{}"}}}}}}"#,
                    i, i
                );
                let response = s.handle_line(&line).expect("tools/call 必须有响应");
                assert_eq!(response["id"].as_i64(), Some(i));
                let text = response["result"]["content"][0]["text"]
                    .as_str()
                    .expect("text");
                assert!(text.contains(&format!("t{i}")), "{text}");
                // 通知在任何线程上都不回包。
                assert!(s
                    .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                    .is_none());
            }));
        }
        for worker in workers {
            worker.join().expect("并发 handle_line 线程不应 panic");
        }
    }

    #[test]
    fn serve_stdio_concurrent_has_concurrent_signature() {
        // 真正的 stdio 并发测试需要进程级 stdin/stdout，这里只锁定并发入口的签名存在：
        // `serve_stdio_concurrent(self: &Arc<Self>) -> io::Result<()>`。
        let entry: fn(&Arc<McpServer>) -> io::Result<()> = McpServer::serve_stdio_concurrent;
        // 同时确认旧串行入口没有被删（兼容调用方）。
        let legacy: fn(&McpServer) -> io::Result<()> = McpServer::serve_stdio;
        let _ = (entry, legacy);
    }
}
