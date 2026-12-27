//! 应用状态机：把 CU 事件折算成主窗口状态与操作记录（JSONL 落盘）。

use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;

use crate::win;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const MAX_LOGS: usize = 200;

const BUILTIN_TOOLS: [&str; 18] = [
    "prism-look",
    "prism-screenshot",
    "prism-read",
    "prism-click",
    "prism-type",
    "prism-key",
    "prism-scroll",
    "prism-drag",
    "prism-move",
    "prism-wait",
    "prism-batch",
    "prism-attach",
    "prism-locate",
    "prism-status",
    "prism-cancel",
    "prism-esc",
    "prism-resume",
    "prism-done",
];

pub fn tool_desc(name: &str) -> &'static str {
    match name {
        "prism-look" => "读取元素树与坐标（稳定 ref）",
        "prism-screenshot" => "纯截图（供模型看图定位）",
        "prism-read" => "截图 + 元素编号标注",
        "prism-click" => "点击（左/右/中键、双击）",
        "prism-type" => "输入文本（可选 ref 先聚焦）",
        "prism-key" => "按键或组合键",
        "prism-scroll" => "滚动",
        "prism-drag" => "拖拽",
        "prism-move" => "悬停或设焦点",
        "prism-wait" => "等待毫秒或窗口标题出现",
        "prism-batch" => "多步串行批量执行",
        "prism-attach" => "绑定目标窗口（pid / hwnd）",
        "prism-locate" => "原地重读 ref 最新坐标",
        "prism-status" => "只读状态查询",
        "prism-cancel" => "立即中止在途动作（不取锁）",
        "prism-esc" => "急停 / 确认恢复",
        "prism-resume" => "恢复绑定窗口",
        "prism-done" => "任务完全结束收尾",
        _ => "CU 工具",
    }
}

pub fn builtin_tools() -> Vec<(String, String)> {
    BUILTIN_TOOLS
        .iter()
        .map(|n| (n.to_string(), tool_desc(n).to_string()))
        .collect()
}

pub fn tools_with_desc(names: &[String]) -> Vec<(String, String)> {
    if names.is_empty() {
        return builtin_tools();
    }
    names
        .iter()
        .map(|n| (n.clone(), tool_desc(n).to_string()))
        .collect()
}

pub fn default_conf() -> Value {
    json!({
        "glow": true,
        "plate": true,
        "strength": "mid",
        "position": "top",
        "telemetry": true,
        "batchHud": true,
        "winhl": true,
        "plane": true
    })
}

/// 只接受配置允许的键与取值，其它一律忽略（避免前端脏数据改坏状态）。
pub fn merge_conf(conf: &mut Value, patch: &Value) {
    let Some(obj) = patch.as_object() else {
        return;
    };
    for key in ["glow", "plate", "telemetry", "batchHud", "winhl", "plane"] {
        if let Some(v) = obj.get(key).and_then(Value::as_bool) {
            conf[key] = json!(v);
        }
    }
    if let Some(v) = obj.get("strength").and_then(Value::as_str) {
        if matches!(v, "weak" | "mid" | "strong") {
            conf["strength"] = json!(v);
        }
    }
    if let Some(v) = obj.get("position").and_then(Value::as_str) {
        if matches!(v, "top" | "bottom" | "center") {
            conf["position"] = json!(v);
        }
    }
}

pub fn default_log_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.trim().is_empty() {
            return PathBuf::from(local).join("prism-cu");
        }
    }
    if let Ok(tmp) = std::env::var("TEMP").or_else(|_| std::env::var("TMP")) {
        if !tmp.trim().is_empty() {
            return PathBuf::from(tmp).join("prism-cu");
        }
    }
    PathBuf::from("prism-cu-data")
}

pub fn kind_phrase(kind: &str) -> &'static str {
    match kind {
        "click" => "单击",
        "double_click" => "双击",
        "move" => "移动",
        "drag" => "拖动",
        "scroll" => "滚动",
        "type" => "输入",
        "key" => "按键",
        "observe" => "获取元素树",
        "screenshot" => "截图",
        "wait" => "等待",
        "grounding" => "视觉定位",
        _ => "操作",
    }
}

pub fn code_desc(code: &str) -> &'static str {
    match code {
        "STALE_REF" | "REF_NOT_FOUND" | "REF_OUT_OF_RANGE" => "目标元素已失效",
        "TARGET_NOT_FOUND" => "找不到目标窗口",
        "TARGET_NOT_FOREGROUND" => "目标窗口不在前台",
        "TARGET_CHANGED" => "目标窗口已切换",
        "INVALID_CLICK_SUPPRESSED" => "界面无变化，未重复点击",
        "BACKGROUND_UNSUPPORTED" => "该动作不支持后台",
        "YIELDED" => "已让出等待用户",
        "VERIFY_FAILED" => "操作未生效",
        "CAPTURE_FAILED" | "SHOT_DISABLED" => "截图不可用",
        "ELEVATED_WINDOW" => "提权窗口拒绝操作",
        "POINTER_DISABLED" => "指针能力已禁用",
        "DANGEROUS_REQUIRES_APPROVAL" => "危险动作待确认",
        "CLIPBOARD_BUSY" => "剪贴板被占用",
        "NO_FOREGROUND_WINDOW" => "没有前台窗口",
        "TARGET_OFFSCREEN" => "目标在屏幕外",
        "UIA_UNAVAILABLE" | "BACKEND_UNAVAILABLE" | "BACKEND" => "后端暂不可用",
        _ => "操作失败",
    }
}

#[derive(Clone, Debug)]
pub struct SessionView {
    pub state: &'static str, // idle | active | frozen | stopped | takeover
    pub session_id: String,
    pub turn_id: String,
    pub step_seq: u64,
    pub last_kind: String,
    pub last_desc: String,
    pub last_elapsed_ms: u64,
    pub steps_this_turn: u64,
    current_turn: String,
    last_counted_seq: u64,
    pub frozen: bool,
}

impl Default for SessionView {
    fn default() -> Self {
        Self {
            state: "idle",
            session_id: String::new(),
            turn_id: String::new(),
            step_seq: 0,
            last_kind: String::new(),
            last_desc: String::new(),
            last_elapsed_ms: 0,
            steps_this_turn: 0,
            current_turn: String::new(),
            last_counted_seq: 0,
            frozen: false,
        }
    }
}

struct LogSpec {
    event: String,
    kind: Option<String>,
    status: &'static str,
    elapsed_ms: Option<u64>,
    desc: String,
}

pub struct AppState {
    pub backend: String,
    pub transport: &'static str,
    pub elevated: bool,
    pub overlay_visible: bool,
    pub overlay_conf: Value,
    pub mcp_client: String,
    pub tools: Vec<(String, String)>,
    pub logs: Vec<Value>,
    pub log_dir: PathBuf,
    pub log_path: String,
    pub persist: bool,
    pub session: SessionView,
    pub started: Instant,
    pub last_event_at: Instant,
    pub last_event: String,
    pub notice: Option<String>,
    pub export_path: Option<String>,
}

impl AppState {
    pub fn new(persist: bool, transport: &'static str, mcp_client: String) -> Self {
        let dir = default_log_dir();
        let path = dir.join("operations.jsonl");
        let mut state = Self {
            backend: "unavailable".to_string(),
            transport,
            elevated: win::is_elevated(),
            overlay_visible: false,
            overlay_conf: default_conf(),
            mcp_client,
            tools: builtin_tools(),
            logs: Vec::new(),
            log_path: path.to_string_lossy().to_string(),
            log_dir: dir,
            persist,
            session: SessionView::default(),
            started: Instant::now(),
            last_event_at: Instant::now(),
            last_event: String::new(),
            notice: None,
            export_path: None,
        };
        if persist {
            state.load_logs();
        }
        state
    }

    fn load_logs(&mut self) {
        let Ok(text) = fs::read_to_string(&self.log_path) else {
            return;
        };
        let mut loaded: Vec<Value> = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                if v.is_object() {
                    loaded.push(v);
                }
            }
        }
        if loaded.len() > MAX_LOGS {
            loaded.drain(0..loaded.len() - MAX_LOGS);
        }
        self.logs = loaded;
    }

    pub fn clear_logs(&mut self) {
        self.logs.clear();
        if self.persist {
            let _ = fs::create_dir_all(&self.log_dir);
            let _ = fs::write(&self.log_path, b"");
        }
    }

    /// 把当前内存日志导出为 `operations-export-<时间戳>.jsonl`，返回路径。
    pub fn export_logs(&mut self) -> Option<String> {
        let _ = fs::create_dir_all(&self.log_dir);
        let path = self
            .log_dir
            .join(format!("operations-export-{}.jsonl", win::local_stamp()));
        let mut text = String::new();
        for line in &self.logs {
            text.push_str(&line.to_string());
            text.push('\n');
        }
        if text.is_empty() {
            // 内存为空但文件里可能有旧记录：直接拷一份原文
            if let Ok(existing) = fs::read_to_string(&self.log_path) {
                text = existing;
            }
        }
        fs::write(&path, text.as_bytes()).ok()?;
        Some(path.to_string_lossy().to_string())
    }

    fn push_log(&mut self, spec: LogSpec) {
        let mut obj = json!({
            "at": prism_cu::now_ms(),
            "time": win::local_hms(),
            "event": spec.event,
            "status": spec.status,
        });
        if let Some(kind) = &spec.kind {
            if !kind.is_empty() {
                obj["kind"] = json!(kind);
            }
        }
        if let Some(ms) = spec.elapsed_ms {
            obj["elapsedMs"] = json!(ms);
        }
        obj["desc"] = json!(spec.desc);
        if self.persist {
            let _ = fs::create_dir_all(&self.log_dir);
            if let Ok(mut file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.log_path)
            {
                let _ = writeln!(file, "{}", obj);
            }
        }
        self.logs.push(obj);
        if self.logs.len() > MAX_LOGS {
            let drop = self.logs.len() - MAX_LOGS;
            self.logs.drain(0..drop);
        }
    }

    /// 吃进一条 CU 事件：更新会话状态机 + 写一条操作记录。
    pub fn apply_event(&mut self, ev: &Value) {
        let name = ev.get("event").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() {
            return;
        }
        self.last_event = name.to_string();
        self.last_event_at = Instant::now();
        if let Some(spec) = self.step_session(name, ev) {
            self.push_log(spec);
        }
    }

    /// 空闲回落：active / stopped 静默 2s 后回 idle。返回是否发生变化。
    pub fn idle_decay(&mut self, idle_ms: u64) -> bool {
        let idle = matches!(self.session.state, "active" | "stopped");
        if idle && self.last_event_at.elapsed().as_millis() as u64 >= idle_ms {
            self.session.state = "idle";
            self.session.last_desc.clear();
            return true;
        }
        false
    }

    fn step_session(&mut self, name: &str, ev: &Value) -> Option<LogSpec> {
        let text = |key: &str| {
            ev.get(key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_default()
        };
        let s = &mut self.session;
        match name {
            "session.start" => {
                let id = text("sessionId");
                if !id.is_empty() {
                    s.session_id = id;
                }
                let turn = text("turnId");
                if !turn.is_empty() {
                    s.turn_id = turn;
                }
                s.state = "active";
                s.frozen = false;
                Some(LogSpec {
                    event: name.to_string(),
                    kind: None,
                    status: "info",
                    elapsed_ms: None,
                    desc: "会话开始".to_string(),
                })
            }
            "step.begin" | "step.applied" => {
                let kind = text("kind");
                let phrase = kind_phrase(&kind);
                let turn = text("turnId");
                let seq = ev.get("stepSeq").and_then(Value::as_u64).unwrap_or(0);
                if !turn.is_empty() {
                    s.turn_id = turn.clone();
                }
                if seq > 0 {
                    s.step_seq = seq;
                }
                if !kind.is_empty() {
                    s.last_kind = kind.clone();
                }
                s.state = "active";
                s.last_desc = format!("正在{phrase}……");
                if !turn.is_empty() && seq > 0 {
                    if s.current_turn != turn {
                        s.current_turn = turn;
                        s.steps_this_turn = 1;
                        s.last_counted_seq = seq;
                    } else if s.last_counted_seq != seq {
                        s.steps_this_turn += 1;
                        s.last_counted_seq = seq;
                    }
                }
                if name == "step.applied" {
                    let ms = ev.get("elapsedMs").and_then(Value::as_u64).unwrap_or(0);
                    s.last_elapsed_ms = ms;
                    Some(LogSpec {
                        event: name.to_string(),
                        kind: Some(kind),
                        status: "ok",
                        elapsed_ms: Some(ms),
                        desc: phrase.to_string(),
                    })
                } else {
                    Some(LogSpec {
                        event: name.to_string(),
                        kind: Some(kind),
                        status: "info",
                        elapsed_ms: None,
                        desc: phrase.to_string(),
                    })
                }
            }
            "step.failed" => {
                let kind = text("kind");
                let code = text("code");
                if code == "YIELDED" && s.frozen {
                    s.state = "frozen";
                } else {
                    s.state = "active";
                }
                if !kind.is_empty() {
                    s.last_kind = kind.clone();
                }
                let desc = code_desc(&code);
                s.last_desc = desc.to_string();
                let detail = if code.is_empty() {
                    desc.to_string()
                } else {
                    format!("{desc}（{code}）")
                };
                Some(LogSpec {
                    event: name.to_string(),
                    kind: if kind.is_empty() { None } else { Some(kind) },
                    status: "failed",
                    elapsed_ms: None,
                    desc: detail,
                })
            }
            "step.yielded" => {
                let kind = text("kind");
                let reason = text("reason");
                if !kind.is_empty() {
                    s.last_kind = kind.clone();
                }
                let (state, desc) = if reason == "user-input" {
                    ("takeover", "已让出，等待你操作")
                } else {
                    ("stopped", "已让出（急停）")
                };
                s.state = state;
                s.last_desc = desc.to_string();
                Some(LogSpec {
                    event: name.to_string(),
                    kind: if kind.is_empty() { None } else { Some(kind) },
                    status: "yielded",
                    elapsed_ms: None,
                    desc: desc.to_string(),
                })
            }
            "esc.warn" => {
                s.state = "stopped";
                s.frozen = false;
                s.last_desc = "再按一次 Esc 立即急停".to_string();
                Some(LogSpec {
                    event: name.to_string(),
                    kind: None,
                    status: "esc",
                    elapsed_ms: None,
                    desc: "再按一次 Esc 立即急停".to_string(),
                })
            }
            "session.end" => {
                let reason = text("reason");
                let is_esc = reason == "esc";
                if is_esc {
                    s.state = "frozen";
                    s.frozen = true;
                    s.last_desc = "已急停".to_string();
                } else {
                    s.state = "stopped";
                    s.frozen = false;
                    s.last_desc = "会话结束".to_string();
                }
                Some(LogSpec {
                    event: name.to_string(),
                    kind: None,
                    status: if is_esc { "esc" } else { "info" },
                    elapsed_ms: None,
                    desc: if is_esc { "已急停" } else { "会话结束" }.to_string(),
                })
            }
            "session.resume" => {
                s.state = "active";
                s.frozen = false;
                s.last_desc = "已恢复".to_string();
                Some(LogSpec {
                    event: name.to_string(),
                    kind: None,
                    status: "info",
                    elapsed_ms: None,
                    desc: "已恢复".to_string(),
                })
            }
            "batch.end" => {
                let applied = ev.get("applied").and_then(Value::as_u64).unwrap_or(0);
                let total = ev.get("total").and_then(Value::as_u64).unwrap_or(0);
                Some(LogSpec {
                    event: name.to_string(),
                    kind: None,
                    status: "info",
                    elapsed_ms: ev.get("elapsedMs").and_then(Value::as_u64),
                    desc: format!("批量完成 {applied}/{total}"),
                })
            }
            "element.fallback" => {
                let via = text("via");
                Some(LogSpec {
                    event: name.to_string(),
                    kind: Some("grounding".to_string()),
                    status: "info",
                    elapsed_ms: None,
                    desc: if via.is_empty() {
                        "视觉定位".to_string()
                    } else {
                        format!("视觉定位（{via}）")
                    },
                })
            }
            _ => None,
        }
    }

    /// `window.__prismState({...})` 的完整状态对象。
    pub fn state_json(&self) -> Value {
        let s = &self.session;
        json!({
            "version": VERSION,
            "backend": self.backend,
            "transport": self.transport,
            "elevated": self.elevated,
            "uptimeSec": self.started.elapsed().as_secs(),
            "overlayVisible": self.overlay_visible,
            "overlayConf": self.overlay_conf,
            "session": {
                "state": s.state,
                "sessionId": s.session_id,
                "turnId": s.turn_id,
                "stepSeq": s.step_seq,
                "lastKind": s.last_kind,
                "lastDesc": s.last_desc,
                "lastElapsedMs": s.last_elapsed_ms,
                "stepsThisTurn": s.steps_this_turn,
                "frozen": s.frozen,
                "mcpClient": self.mcp_client,
            },
            "tools": self.tools.iter().map(|(name, desc)| json!({"name": name, "desc": desc})).collect::<Vec<_>>(),
            "logs": self.logs,
            "logPath": self.log_path,
            "overlayPreview": { "state": s.state, "desc": s.last_desc },
            "lastEvent": self.last_event,
            "notice": self.notice,
            "exportPath": self.export_path,
        })
    }
}
