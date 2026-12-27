//! `--selftest` 的数据结构与脚本片段。
//!
//! 驱动逻辑在 `app.rs` 的事件循环里（需要访问两个 WebView 与状态机），
//! 这里只放：示例事件、调试探针 JS、调试结果解析、报告组装。

use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Instant;

pub fn default_out() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir());
    base.join("prism-cu").join("app-selftest.json")
}

/// 取 `window.__prismDebug()` 的探针：永远返回一个 JSON 字符串，缺函数/抛错都变成可诊断的结果。
pub const DEBUG_JS: &str = "(function(){try{var d=(typeof window.__prismDebug==='function')?window.__prismDebug():null;return JSON.stringify(d===undefined?null:d);}catch(e){return JSON.stringify({__error:String((e&&e.message)||e)});}})()";

pub const RESET_JS: &str =
    "try{if(typeof window.__prismReset==='function')window.__prismReset();}catch(e){}";

pub fn feed_js(ev: &Value) -> String {
    format!(
        "try{{if(typeof window.__prismFeed==='function')window.__prismFeed({ev});}}catch(e){{}}"
    )
}

pub fn conf_js(conf: &Value) -> String {
    format!("try{{if(typeof window.__prismConf==='function')window.__prismConf({conf});}}catch(e){{}}")
}

pub fn state_js(state: &Value) -> String {
    format!(
        "try{{if(typeof window.__prismState==='function')window.__prismState({state});}}catch(e){{}}"
    )
}

pub fn toast_js(message: &str) -> String {
    let arg = json!(message);
    format!("try{{if(typeof window.__prismToast==='function')window.__prismToast({arg});}}catch(e){{}}")
}

/// §5 的三条示例事件（observe begin / observe applied / screenshot begin，snapshotId=snap-1）。
pub fn sample_events() -> Vec<Value> {
    let win = json!({"x": 200, "y": 150, "w": 900, "h": 600});
    vec![
        json!({
            "event": "step.begin", "sessionId": "st-1", "turnId": "t1", "stepSeq": 1,
            "kind": "observe", "backend": "pointer", "x": null, "y": null, "mode": "pointer",
            "window": win, "dpiScale": 1.0, "targetTitle": "记事本"
        }),
        json!({
            "event": "step.applied", "sessionId": "st-1", "turnId": "t1", "stepSeq": 1,
            "kind": "observe", "snapshotId": "snap-1", "mode": "pointer", "elapsedMs": 12,
            "verified": "full", "stable": true, "changed": false,
            "window": win, "dpiScale": 1.0
        }),
        json!({
            "event": "step.begin", "sessionId": "st-1", "turnId": "t1", "stepSeq": 2,
            "kind": "screenshot", "backend": "pointer", "x": null, "y": null, "mode": "pointer",
            "window": win, "dpiScale": 1.0, "targetTitle": "记事本"
        }),
    ]
}

pub fn end_event() -> Value {
    json!({"event": "session.end", "sessionId": "st-1", "reason": "done"})
}

#[derive(Clone, Debug)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

impl Check {
    pub fn new(name: &str, ok: bool, detail: impl Into<String>) -> Self {
        Self {
            name: name.to_string(),
            ok,
            detail: detail.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    WaitReady,
    ProbeOverlay1,
    WaitOverlay1,
    ProbeGlowIdleAfter,
    WaitGlowIdle,
    ProbeOverlay2,
    WaitOverlay2,
    WaitMain,
    Done,
}

pub struct Selftest {
    pub out_path: PathBuf,
    pub phase: Phase,
    pub started: Instant,
    pub ready_wait_start: Instant,
    pub ready_ms: Option<u64>,
    pub next_at: Instant,
    pub probe_deadline: Option<Instant>,
    pub checks: Vec<Check>,
    pub debug_overlay1: Option<Value>,
    pub debug_overlay2: Option<Value>,
    pub debug_main: Option<Value>,
    pub end_fed: bool,
}

impl Selftest {
    pub fn new(out_path: PathBuf) -> Self {
        let now = Instant::now();
        Self {
            out_path,
            phase: Phase::WaitReady,
            started: now,
            ready_wait_start: now,
            ready_ms: None,
            next_at: now,
            probe_deadline: None,
            checks: Vec::new(),
            debug_overlay1: None,
            debug_overlay2: None,
            debug_main: None,
            end_fed: false,
        }
    }

    pub fn push(&mut self, name: &str, ok: bool, detail: impl Into<String>) {
        self.checks.push(Check::new(name, ok, detail));
    }
}

/// 把探针回调收到的字符串（`JSON.stringify(<返回值>)`）拆两层：外层总是 JSON，内层可能是 JSON 文本。
pub fn parse_debug(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return json!({"__error": "空回调结果"});
    }
    // WebView2 的 evaluate_script_with_callback 可能把 JS 的 JSON.stringify 结果再包一到两层
    // 字符串（回调值本身是 JSON 字符串，内容是另一层 JSON 文本）。逐层拆到对象为止。
    let mut value = match serde_json::from_str::<Value>(trimmed) {
        Ok(v) => v,
        Err(err) => {
            return json!({"__error": format!("回调不是 JSON：{err}"), "__raw": trimmed})
        }
    };
    for _ in 0..4 {
        match value {
            Value::String(ref inner) => match serde_json::from_str::<Value>(inner) {
                Ok(next) => value = next,
                Err(_) => return json!({"__raw": inner.clone()}),
            },
            _ => break,
        }
    }
    value
}

pub fn truncate(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        text.to_string()
    } else {
        let mut out: String = chars[..max].iter().collect();
        out.push_str(&format!("…(+{})", chars.len() - max));
        out
    }
}

pub fn build_report(
    ok: bool,
    started: Instant,
    backend: &str,
    main_ready: bool,
    overlay_ready: bool,
    st: &Selftest,
    exit_code: i32,
) -> Value {
    let passed = st.checks.iter().filter(|c| c.ok).count();
    let failed = st.checks.len() - passed;
    json!({
        "ok": ok,
        "at": crate::win::local_datetime(),
        "atMs": prism_cu::now_ms(),
        "durationMs": started.elapsed().as_millis() as u64,
        "version": crate::state::VERSION,
        "backend": backend,
        "webviews": {
            "mainReady": main_ready,
            "overlayReady": overlay_ready,
            "readyWaitMs": st.ready_ms,
        },
        "checks": st.checks.iter().map(|c| json!({"name": c.name, "ok": c.ok, "detail": c.detail})).collect::<Vec<_>>(),
        "debug": {
            "overlay1": st.debug_overlay1,
            "overlay2": st.debug_overlay2,
            "main": st.debug_main,
        },
        "passed": passed,
        "failed": failed,
        "exitCode": exit_code,
    })
}

pub fn write_report(path: &PathBuf, report: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建报告目录失败：{e}"))?;
    }
    let text = serde_json::to_string_pretty(report).unwrap_or_else(|_| report.to_string());
    std::fs::write(path, text + "\n").map_err(|e| format!("写报告失败 {path:?}：{e}"))
}
