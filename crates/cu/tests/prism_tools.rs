//! 原子工具回归测试（MemoryBackend 路径）。
//!
//! 覆盖 look 的过滤/截断/diff、read 的截图与区域错误、move 的 focus/stale、
//! type 的点击/文本/未知动作，以及 scope=app 的 NOT_AVAILABLE。

use prism_cu::mcp::build_server;
use prism_cu::{MemoryBackend, Session};
use prism_mcp::McpServer;
use serde_json::{json, Value};

fn server() -> McpServer {
    build_server(Session::new(Box::new(MemoryBackend::new().with_screenshot())).with_timing(600, 5))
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
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("{tool} 结果不是 JSON：{err}\n{text}"))
}

#[test]
fn look_returns_structured_elements_without_screenshot() {
    let server = server();
    let value = call_ok(&server, "prism-look", json!({}));
    assert_eq!(value["backend"], "memory");
    assert!(value["snapshotId"].as_str().unwrap().starts_with('s'));
    assert!(value["window"]["title"].is_string());
    assert!(value["window"]["dpiScale"].as_f64().unwrap() > 0.0);
    let elements = value["elements"].as_array().unwrap();
    assert!(!elements.is_empty());
    assert!(elements[0]["ref"].as_str().unwrap().contains(':'));
    assert!(elements[0]["bbox"]["w"].as_i64().is_some());
    assert!(value.get("screenshot").is_none(), "look 默认不返截图");
}

#[test]
fn look_filter_limit_and_diff() {
    let server = server();
    let first = call_ok(&server, "prism-look", json!({ "limit": 2 }));
    assert_eq!(first["truncated"], true);
    let snapshot = first["snapshotId"].as_str().unwrap().to_string();

    let filtered = call_ok(
        &server,
        "prism-look",
        json!({ "filter": { "role": "button", "nameIncludes": "确定" } }),
    );
    let buttons = filtered["elements"].as_array().unwrap();
    assert_eq!(buttons.len(), 1);
    assert_eq!(buttons[0]["role"], "button");

    let diff = call_ok(&server, "prism-look", json!({ "diffFrom": snapshot }));
    assert_eq!(diff["diff"]["from"], snapshot);
    assert!(diff["diff"]["added"].is_array());
}

#[test]
fn look_scope_app_is_not_available() {
    let server = server();
    let (is_error, text) = call_raw(
        &server,
        "prism-look",
        json!({ "scope": "app", "app": "notepad" }),
    );
    assert!(is_error);
    assert!(text.contains("NOT_AVAILABLE"), "{text}");
    assert!(text.contains("doNotRetry"), "{text}");
}

#[test]
fn read_returns_png_and_consistent_refs() {
    let server = server();
    let value = call_ok(&server, "prism-read", json!({ "annotate": true }));
    let image = &value["image"];
    assert_eq!(image["format"], "png");
    assert!(image["dataBase64"].as_str().unwrap().starts_with("iVBOR"));
    assert!(image["width"].as_u64().unwrap() >= 1);
    let elements = value["elements"].as_array().unwrap();
    assert!(!elements.is_empty());
    assert_eq!(value["annotated"], true);
    // 图上编号与 ref 的 index 同源
    assert_eq!(elements[0]["index"].as_u64().unwrap(), 0);
    assert!(elements[0]["ref"].as_str().unwrap().ends_with(":0"));
}

#[test]
fn read_region_out_of_bounds_is_reported() {
    let server = server();
    let (is_error, text) = call_raw(
        &server,
        "prism-read",
        json!({ "region": { "x": 5000, "y": 5000, "w": 100, "h": 100 } }),
    );
    assert!(is_error, "越界区域必须失败");
    assert!(text.contains("REGION_OUT_OF_BOUNDS"), "{text}");
}

#[test]
fn move_focus_sets_focus_and_rejects_stale_ref() {
    let server = server();
    let look = call_ok(&server, "prism-look", json!({}));
    let snapshot = look["snapshotId"].as_str().unwrap().to_string();
    let target = format!("@{snapshot}:1");
    let moved = call_ok(
        &server,
        "prism-move",
        json!({ "ref": target, "focus": true }),
    );
    assert_eq!(moved["mode"], "uia");
    let to = moved["focusChanged"]["to"].as_str().unwrap_or("");
    assert!(to.ends_with(":1"), "焦点应落到 index=1 的元素，实际 {to}");

    let stale = "@s999:1".to_string();
    let (is_error, text) = call_raw(&server, "prism-move", json!({ "ref": stale, "focus": true }));
    assert!(is_error);
    assert!(text.contains("STALE_REF"), "{text}");
}

#[test]
fn type_clicks_ref_and_types_text_into_focused_field() {
    let server = server();
    let look = call_ok(
        &server,
        "prism-look",
        json!({ "filter": { "role": "text field" } }),
    );
    let field = look["elements"][0]["ref"].as_str().unwrap().to_string();
    let clicked = call_ok(
        &server,
        "prism-click", json!({  "ref": field }),
    );
    assert_eq!(clicked["executed"]["action"], "click");

    let typed = call_ok(
        &server,
        "prism-type", json!({  "text": "你好 Prism" }),
    );
    assert_eq!(typed["executed"]["chars"], 8);
    let after = call_ok(
        &server,
        "prism-look",
        json!({ "filter": { "role": "text field" } }),
    );
    assert_eq!(
        after["elements"][0]["valuePreview"].as_str().unwrap_or(""),
        "你好 Prism",
        "文本必须落进刚聚焦的输入框"
    );
}

#[test]
fn unknown_tool_name_is_rejected() {
    let server = server();
    let (is_error, text) = call_raw(&server, "prism-nonexistent", json!({}));
    assert!(is_error);
    assert!(text.contains("未知工具"), "{text}");
}

#[test]
fn type_key_normalizes_chords_and_rejects_sequences() {
    let server = server();
    call_ok(&server, "prism-look", json!({}));
    let win_r = call_ok(
        &server,
        "prism-key", json!({  "keys": ["Win", "R"] }),
    );
    assert_eq!(win_r["executed"]["keys"], "win+r");
    let shifted = call_ok(
        &server,
        "prism-key", json!({  "keys": ["ctrl+shift", "t"] }),
    );
    assert_eq!(shifted["executed"]["keys"], "ctrl+shift+t");
    let (is_error, text) = call_raw(
        &server,
        "prism-key", json!({  "keys": ["ctrl+c", "enter"] }),
    );
    assert!(is_error, "连按必须拒绝");
    assert!(text.contains("单个组合键"), "{text}");
}

#[test]
fn type_text_verify_zero_focus_uses_backend_and_expect_checks() {
    let server = server();
    call_ok(&server, "prism-look", json!({}));
    // 零焦点插入符 / WM_PASTE 路径由后端内部写后读回校验；
    // 快照无 focusedValue 时不因缺焦点值误报失败。
    let typed = call_ok(
        &server,
        "prism-type", json!({  "text": "无焦点" }),
    );
    assert_eq!(
        typed["verify"]["ok"], true,
        "后端确认写入成功且无焦点快照时校验应通过：{typed}"
    );

    // 显式 expect 预期校验在无焦点时依然严格生效。
    let mismatched = call_ok(
        &server,
        "prism-type", json!({
            "text": "无焦点",
            "expect": { "textContains": "快照里不存在的预期文本" }
        }),
    );
    assert_eq!(
        mismatched["verify"]["ok"], false,
        "无焦点时显式 expect 不满足仍须报告失败：{mismatched}"
    );
}

#[test]
fn type_verify_checks_explicit_expectation() {
    let server = server();
    let look = call_ok(
        &server,
        "prism-look",
        json!({ "filter": { "role": "text field" } }),
    );
    let field = look["elements"][0]["ref"].as_str().unwrap().to_string();
    call_ok(
        &server,
        "prism-click", json!({  "ref": field }),
    );
    let typed = call_ok(
        &server,
        "prism-type", json!({
            
            "text": "实际文本",
            "expect": { "textContains": "不存在的预期" }
        }),
    );
    assert_eq!(typed["verify"]["ok"], false);
    assert!(typed["verify"]["actual"]
        .as_str()
        .unwrap()
        .contains("实际文本"));
}

#[test]
fn type_verify_passes_with_real_postcondition() {
    let server = server();
    let look = call_ok(
        &server,
        "prism-look",
        json!({ "filter": { "role": "text field" } }),
    );
    let field = look["elements"][0]["ref"].as_str().unwrap().to_string();
    call_ok(
        &server,
        "prism-click", json!({  "ref": field }),
    );
    let typed = call_ok(
        &server,
        "prism-type", json!({  "text": "可验证", "expect": { "textContains": "可验证" } }),
    );
    assert_eq!(typed["verify"]["ok"], true, "{typed}");
}

#[test]
fn resume_rejects_non_native_backend_without_fake_success() {
    let server = server();
    let (is_error, text) = call_raw(&server, "prism-resume", json!({}));
    assert!(is_error, "MemoryBackend 不得伪装恢复了真实窗口焦点");
    assert!(text.contains("NOT_AVAILABLE"), "{text}");
}
