use prism_cu::events;
use prism_cu::mcp::build_server;
use prism_cu::{MemoryBackend, Session};
use prism_mcp::McpServer;
use serde_json::{json, Value};

fn server() -> McpServer {
    build_server(Session::new(Box::new(MemoryBackend::new().with_screenshot())).with_timing(60, 5))
}

fn call_raw(server: &McpServer, tool: &str, args: Value) -> (bool, String) {
    let line = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": args }
    })
    .to_string();
    let response = server.handle_line(&line).expect("tools/call 必须有响应");
    let result = &response["result"];
    (
        result["isError"].as_bool().expect("result.isError"),
        result["content"][0]["text"]
            .as_str()
            .expect("result.content[0].text")
            .to_string(),
    )
}

fn call_ok(server: &McpServer, tool: &str, args: Value) -> Value {
    let (is_error, text) = call_raw(server, tool, args);
    assert!(!is_error, "{tool} 失败：{text}");
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("{tool} 结果不是 JSON：{err}"))
}

const EXPECTED: [&str; 18] = [
    "prism-status",
    "prism-cancel",
    "prism-attach",
    "prism-locate",
    "prism-look",
    "prism-read",
    "prism-move",
    "prism-resume",
    "prism-click",
    "prism-type",
    "prism-key",
    "prism-scroll",
    "prism-drag",
    "prism-wait",
    "prism-batch",
    "prism-esc",
    "prism-screenshot",
    "prism-done",
];

#[test]
fn exposes_exactly_18_atomic_prism_tools() {
    let server = server();
    let mut names = server.tool_names();
    names.sort();
    let mut expected: Vec<&str> = EXPECTED.to_vec();
    expected.sort();
    assert_eq!(names, expected);

    let init = server.handle_line(
        r#"{"jsonrpc":"2.0","id":9,"method":"initialize","params":{}}"#,
    ).unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "prism-cu");
}

#[test]
fn smoke_executes_atomic_verbs_and_batch_aliases() {
    let server = server();
    call_ok(&server, "prism-look", json!({ "limit": 20 }));
    let read = call_ok(&server, "prism-read", json!({ "limit": 10 }));
    assert!(read.is_object());
    let shot = call_ok(&server, "prism-screenshot", json!({}));
    assert!(shot["image"]["dataBase64"].as_str().unwrap().len() > 20);

    let click = call_ok(&server, "prism-click", json!({ "x": 120, "y": 80 }));
    assert_eq!(click["executed"]["action"], "click");
    call_ok(&server, "prism-click", json!({ "point": { "x": 125, "y": 82 }, "double": true }));
    call_ok(&server, "prism-click", json!({ "point": { "x": 130, "y": 85 }, "button": "right" }));

    call_ok(&server, "prism-key", json!({ "keys": "ctrl+a" }));
    call_ok(&server, "prism-key", json!({ "keys": ["enter"] }));
    call_ok(&server, "prism-scroll", json!({ "dy": 120 }));
    call_ok(&server, "prism-drag", json!({ "point": { "x": 100, "y": 100 }, "to": { "x": 140, "y": 120 } }));
    call_ok(&server, "prism-move", json!({ "point": { "x": 110, "y": 110 }, "hover": true }));
    let waited = call_ok(&server, "prism-wait", json!({ "ms": 15 }));
    assert_eq!(waited["ok"], true);

    let batch = call_ok(&server, "prism-batch", json!({
        "actions": [
            { "kind": "click", "point": { "x": 101, "y": 81 } },
            { "kind": "type", "text": "prism" },
            { "kind": "key", "keys": "ctrl+s" },
            { "kind": "wait", "ms": 5 }
        ],
        "endWith": "look"
    }));
    assert_eq!(batch["applied"], 4);
    assert!(batch["elements"].is_array());

    let batch2 = call_ok(&server, "prism-batch", json!({
        "actions": [
            { "action": "click", "x": 103, "y": 83, "button": "right" }
        ]
    }));
    assert_eq!(batch2["applied"], 1);

    call_ok(&server, "prism-status", json!({}));
    call_ok(&server, "prism-esc", json!({ "confirm": true }));
}

#[test]
fn done_can_end_multiple_consecutive_tasks() {
    events::start_capture();
    events::drain_captured();
    let server = server();
    let d1 = call_ok(&server, "prism-done", json!({}));
    assert_eq!(d1["done"], true);
    call_ok(&server, "prism-click", json!({ "x": 90, "y": 70 }));
    let d2 = call_ok(&server, "prism-done", json!({}));
    assert_eq!(d2["done"], true);
    // 锁存已置位时强制结束（取消/断开同口径）仍要发出；随后新步骤执行再 prism-done 不得被吞。
    events::emit_session_end_force(json!({ "reason": "esc", "immediate": true }));
    events::emit_session_end_force(json!({ "reason": "esc", "immediate": true }));
    call_ok(&server, "prism-look", json!({}));
    call_ok(&server, "prism-click", json!({ "x": 231, "y": 137, "cursor": "ibeam" }));
    call_ok(&server, "prism-done", json!({}));
    events::stop_capture();
    let captured = events::drain_captured();
    let done_ends = captured
        .iter()
        .filter(|ev| ev["event"] == "session.end" && ev["reason"] == "done")
        .count();
    assert_eq!(done_ends, 3, "每次任务收尾都应各发一次结束事件，实际捕获：{captured:?}");
    let esc_ends = captured
        .iter()
        .filter(|ev| ev["event"] == "session.end" && ev["reason"] == "esc")
        .count();
    assert_eq!(esc_ends, 2, "强制结束应穿透一次性锁存各发一次，实际捕获：{captured:?}");
    let cursor_step = captured
        .iter()
        .find(|ev| ev["event"] == "step.begin" && ev["cursor"] == "ibeam");
    assert!(cursor_step.is_some(), "显式 cursor 参数应透传到 step.begin.cursor：{captured:?}");
}
