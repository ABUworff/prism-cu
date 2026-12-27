//! 逐步事件流（`@@event {json}`）、两级 Esc 急停与会话恢复。
//!
//! 事件走 stderr 单行，每产生即写出；载荷**不含**文本正文、控件 value、
//! 剪贴板内容或截图 base64，只允许几何/状态/枚举与 ≤80 字符的窗口标题。
//!
//! 两下 Esc（默认口径）：
//! - 第一次按下：只预警（`esc.warn {press:1, windowMs:1400}`），不取消、不冻结；
//! - 1.4s 窗口内第二次按下：冻结（置 `FROZEN` + `CANCELLED`）。无在途步骤时
//!   立即发 `session.end {reason:"esc", immediate:true}`；有在途步骤时延迟到该步
//!   发出 `step.yielded {reason:"esc"}` 之后再发，保证时序；
//! - 窗口过期后再按重新从第一次算起；冻结后必须 `confirm_resume` 才能恢复。

use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 事件订阅者：GUI 壳（prism-cu.exe）用它把真实事件转发进覆盖层/操作记录。
/// 在锁内只做 Arc 克隆、锁外调用，订阅者内部再次 emit 不会死锁。
type EventSink = Arc<dyn Fn(Value) + Send + Sync>;

static SINK: Mutex<Option<EventSink>> = Mutex::new(None);

static ENABLED: AtomicBool = AtomicBool::new(false);
static CANCELLED: AtomicBool = AtomicBool::new(false);
static FROZEN: AtomicBool = AtomicBool::new(false);
static SESSION_ENDED: AtomicBool = AtomicBool::new(false);
static END_PENDING: AtomicBool = AtomicBool::new(false);
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static RESUMED: AtomicBool = AtomicBool::new(false);
static CAPTURE_ON: AtomicBool = AtomicBool::new(false);
static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);

static CAPTURE: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static SESSION_ID: Mutex<Option<String>> = Mutex::new(None);
static TURN: Mutex<Option<(String, u64)>> = Mutex::new(None);
static ESC_WARN_AT: Mutex<Option<Instant>> = Mutex::new(None);

/// 两下 Esc 的时间窗（毫秒）。
pub const ESC_WINDOW_MS: u64 = 1400;

/// 服务进程启动时开启 stderr 输出；单元/集成测试默认关闭，避免污染输出断言。
pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// 生成会话 id：`cu_<pid十六进制>_<进程内序号>`，同一进程内每次 new 都不同。
pub fn next_session_id() -> String {
    let seq = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("cu_{:x}_{}", std::process::id(), seq)
}

/// 记录当前会话 id（Esc 监听、`prism-cancel` 等全局入口发事件时自动带上）。
pub fn set_session_id(session_id: &str) {
    if let Ok(mut guard) = SESSION_ID.lock() {
        *guard = Some(session_id.to_string());
    }
}

pub fn session_id() -> Option<String> {
    SESSION_ID.lock().ok().and_then(|guard| guard.clone())
}

/// 记录当前轮次/步序（`esc.warn` 等异步事件带上，便于前端归位）。
pub fn set_turn(turn_id: &str, step_seq: u64) {
    if let Ok(mut guard) = TURN.lock() {
        *guard = Some((turn_id.to_string(), step_seq));
    }
}

fn current_turn_id() -> Option<String> {
    TURN.lock().ok().and_then(|guard| guard.clone()).map(|(turn, _)| turn)
}

/// 输出一行事件（`@@event {json}`，立即 flush）。`sessionId` 缺失时自动补齐。
pub fn emit(event: &str, payload: Value) {
    let line = match payload {
        Value::Object(mut map) => {
            map.insert("event".to_string(), json!(event));
            if !map.contains_key("sessionId") {
                if let Some(id) = session_id() {
                    map.insert("sessionId".to_string(), json!(id));
                }
            }
            Value::Object(map)
        }
        other => json!({ "event": event, "payload": other }),
    };
    if enabled() {
        // eprintln 是行缓冲的：每条事件一行、立即写出。
        eprintln!("@@event {line}");
    }
    if CAPTURE_ON.load(Ordering::Relaxed) {
        if let Ok(mut buffer) = CAPTURE.lock() {
            buffer.push(line.clone());
        }
    }
    if let Some(sink) = SINK
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(Arc::clone))
    {
        sink(line);
    }
}

/// 注册/清除全局事件订阅者（同一进程只保留一个；`None` 取消订阅）。
pub fn set_sink(sink: Option<Arc<dyn Fn(Value) + Send + Sync>>) {
    if let Ok(mut guard) = SINK.lock() {
        *guard = sink;
    }
}

/// 每个 CU 服务进程只发一次结束事件，取消与进程退出可能同时触发。
/// 冻结恢复后（`confirm_resume`）会重置一次性标记，便于下一次冻结再次发出。
pub fn emit_session_end(payload: Value) {
    if !SESSION_ENDED.swap(true, Ordering::SeqCst) {
        let payload = match payload {
            Value::Object(mut map) => {
                if !map.contains_key("sessionId") {
                    if let Some(id) = session_id() {
                        map.insert("sessionId".to_string(), json!(id));
                    }
                }
                Value::Object(map)
            }
            other => other,
        };
        emit("session.end", payload);
    }
}

/// 有在途步骤进入原生输入/等待时加一；离开时减一。
pub fn enter_in_flight() -> InFlightGuard {
    IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
    InFlightGuard
}

pub struct InFlightGuard;

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

pub fn in_flight() -> bool {
    IN_FLIGHT.load(Ordering::SeqCst) > 0
}

/// 在途步骤发现急停后调用：补发延迟的 `session.end`。
pub fn flush_pending_session_end() {
    if END_PENDING.swap(false, Ordering::SeqCst) {
        emit_session_end(json!({ "reason": "esc", "immediate": true }));
    }
}

/// 显式中止（`prism-cancel`）：只消费一次，下一次动作让路；行为与旧版一致。
pub fn request_cancel() {
    CANCELLED.store(true, Ordering::Relaxed);
}

/// 读取并清除中止标记。
pub fn take_cancelled() -> bool {
    CANCELLED.swap(false, Ordering::Relaxed)
}

pub fn is_cancelled() -> bool {
    CANCELLED.load(Ordering::Relaxed)
}

/* ------------------------------------------------------------ 两级 Esc 急停 */

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscOutcome {
    /// 首次按下：只预警，不冻结。
    Warn { window_ms: u64 },
    /// 时间窗内第二次按下：已冻结。
    Frozen,
    /// 已经冻结，忽略后续按键（需用户确认恢复）。
    Ignored,
}

pub fn is_frozen() -> bool {
    FROZEN.load(Ordering::SeqCst)
}

/// 急停入口（后端为真值）：全局键盘监听或测试/壳侧显式调用。
pub fn handle_esc_press() -> EscOutcome {
    if FROZEN.load(Ordering::SeqCst) {
        return EscOutcome::Ignored;
    }
    let now = Instant::now();
    let second = {
        let mut guard = ESC_WARN_AT.lock().unwrap_or_else(|err| err.into_inner());
        let within = guard
            .map(|at| now.duration_since(at) <= Duration::from_millis(ESC_WINDOW_MS))
            .unwrap_or(false);
        if within {
            *guard = None;
        } else {
            *guard = Some(now);
        }
        within
    };
    if second {
        FROZEN.store(true, Ordering::SeqCst);
        CANCELLED.store(true, Ordering::SeqCst);
        if in_flight() {
            // 由在途步骤在发出 step.yielded{reason:"esc"} 后补发 session.end。
            END_PENDING.store(true, Ordering::SeqCst);
        } else {
            emit_session_end(json!({ "reason": "esc", "immediate": true }));
        }
        EscOutcome::Frozen
    } else {
        let mut payload = json!({ "press": 1, "windowMs": ESC_WINDOW_MS });
        if let Some(turn) = current_turn_id() {
            payload["turnId"] = json!(turn);
        }
        emit("esc.warn", payload);
        EscOutcome::Warn {
            window_ms: ESC_WINDOW_MS,
        }
    }
}

/// 用户确认恢复冻结：解除冻结与取消标记，发 `session.resume{by}`；
/// 返回 false 表示当前并未冻结（不产生事件）。
pub fn confirm_resume(by: &str) -> bool {
    if !FROZEN.swap(false, Ordering::SeqCst) {
        return false;
    }
    CANCELLED.store(false, Ordering::SeqCst);
    SESSION_ENDED.store(false, Ordering::SeqCst);
    END_PENDING.store(false, Ordering::SeqCst);
    if let Ok(mut guard) = ESC_WARN_AT.lock() {
        *guard = None;
    }
    RESUMED.store(true, Ordering::SeqCst);
    let mut payload = json!({ "by": by });
    if let Some(turn) = current_turn_id() {
        payload["turnId"] = json!(turn);
    }
    emit("session.resume", payload);
    true
}

/// 让出后自动恢复（`session.resume{by:"auto"}` 由会话发出）也视为新一轮边界。
pub fn request_resume(by: &str) {
    RESUMED.store(true, Ordering::SeqCst);
    let mut payload = json!({ "by": by });
    if let Some(turn) = current_turn_id() {
        payload["turnId"] = json!(turn);
    }
    emit("session.resume", payload);
}

/// 消费「刚刚 resume，下一步开头算新轮」标记。
pub fn take_resumed() -> bool {
    RESUMED.swap(false, Ordering::SeqCst)
}

/* -------------------------------------------------------- 测试用事件采集 */

/// 测试用：开始把 emit 的事件同时收进内存缓冲。
pub fn start_capture() {
    if let Ok(mut buffer) = CAPTURE.lock() {
        buffer.clear();
    }
    CAPTURE_ON.store(true, Ordering::SeqCst);
}

/// 测试用：停止采集（已采集内容保留，直到下次 start_capture）。
pub fn stop_capture() {
    CAPTURE_ON.store(false, Ordering::SeqCst);
}

/// 测试用：取走并清空缓冲里的事件副本。
pub fn drain_captured() -> Vec<Value> {
    CAPTURE
        .lock()
        .map(|mut guard| std::mem::take(&mut *guard))
        .unwrap_or_default()
}

/// 一次真实新步骤即将执行（已过冻结/取消检查）时调用：清掉上一轮的结束去重锁存，
/// 保证后续 `prism-done` / `session.end` 一定能发出，不会被上一次取消吞掉。
pub fn reset_session_end_guard() {
    SESSION_ENDED.store(false, Ordering::SeqCst);
    END_PENDING.store(false, Ordering::SeqCst);
}

/// 强制发出 `session.end`（忽略一次性去重锁存）：用于取消、强制中断、MCP 断开等必须熄屏的边界。
pub fn emit_session_end_force(payload: Value) {
    SESSION_ENDED.store(false, Ordering::SeqCst);
    END_PENDING.store(false, Ordering::SeqCst);
    emit_session_end(payload);
}

/// 正常任务收尾：发一次结束事件后立即复位一次性标记，下一轮任务收尾仍能正常发出。
pub fn emit_session_done() {
    emit_session_end(serde_json::json!({ "reason": "done" }));
    SESSION_ENDED.store(false, Ordering::SeqCst);
}
