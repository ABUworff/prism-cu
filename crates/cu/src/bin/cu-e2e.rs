//! 真机端到端 harness（`--features native`，仅 Windows）。
//!
//! 在真实桌面上对记事本 / 字符映射表 / Edge（独立 profile）/ WPS / QQ 场景做检查，
//! 结果写入 `target/e2e/real-apps-e2e.json`（可用 `--out` 指定其他路径）。
//!
//! 路径与安全约定：
//! - 可执行文件可通过环境变量覆盖（`PRISM_E2E_NOTEPAD`、`PRISM_E2E_CHARMAP`、`PRISM_E2E_EDGE`、
//!   `PRISM_E2E_WPS`、`PRISM_E2E_QQ`），临时目录由 `PRISM_E2E_TEMP` 或系统临时目录决定；
//! - WPS / QQ 未配置环境变量时对应场景自动跳过，无需特定安装盘符；
//! - 只操作本程序自己启动的进程/窗口；Edge 使用独立 `--user-data-dir`；
//! - 每个场景都有看门狗超时，超时后清理本程序启动的目标进程再退出。

use base64::Engine as _;
use prism_cu::native::NativeDesktop;
use prism_cu::{events, CuError, ModeHint, Session, StepOptions};
use prism_shared::{Action, Element, MouseButton, Target};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetCursorPos, GetForegroundWindow, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, PostMessageW,
    SetCursorPos, SetForegroundWindow, SetWindowPos, ShowWindow, SWP_NOACTIVATE, SWP_NOSIZE,
    SWP_NOZORDER, SW_MINIMIZE, SW_RESTORE, SW_SHOW, WM_CLOSE,
};

fn e2e_temp_dir() -> PathBuf {
    std::env::var_os("PRISM_E2E_TEMP")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("prism-cu-e2e"))
}

fn system_tool_exe(name: &str) -> PathBuf {
    for key in ["SystemRoot", "WINDIR"] {
        if let Some(root) = std::env::var_os(key) {
            let candidate = PathBuf::from(root).join("System32").join(name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from(name)
}

fn notepad_exe() -> PathBuf {
    std::env::var_os("PRISM_E2E_NOTEPAD")
        .map(PathBuf::from)
        .unwrap_or_else(|| system_tool_exe("notepad.exe"))
}

fn charmap_exe() -> PathBuf {
    std::env::var_os("PRISM_E2E_CHARMAP")
        .map(PathBuf::from)
        .unwrap_or_else(|| system_tool_exe("charmap.exe"))
}

fn edge_exe() -> PathBuf {
    if let Some(p) = std::env::var_os("PRISM_E2E_EDGE") {
        return PathBuf::from(p);
    }
    for key in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(root) = std::env::var_os(key) {
            let candidate = PathBuf::from(root)
                .join("Microsoft")
                .join("Edge")
                .join("Application")
                .join("msedge.exe");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("msedge.exe")
}

fn wps_exe() -> Option<PathBuf> {
    std::env::var_os("PRISM_E2E_WPS")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
}

fn qq_exe() -> Option<PathBuf> {
    std::env::var_os("PRISM_E2E_QQ")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
}

fn edge_profile_dir() -> PathBuf {
    e2e_temp_dir().join("edge-profile")
}

fn edge_page_path() -> PathBuf {
    e2e_temp_dir().join("prism-e2e.html")
}

fn wps_doc_path() -> PathBuf {
    e2e_temp_dir().join("prism-e2e.docx")
}

const OCR_QUERY: &str = "PRISM-OCR-TARGET-7749";

/* ------------------------------------------------------------------ 看门狗 */

struct Watchdog {
    armed: bool,
    scenario: String,
    check: String,
    started: Instant,
    limit_s: u64,
    out_path: String,
    kill_pids: Vec<u32>,
    hwnds: Vec<u64>,
}

static WATCHDOG: Mutex<Option<Watchdog>> = Mutex::new(None);

fn watchdog_update<F: FnOnce(&mut Watchdog)>(f: F) {
    if let Ok(mut guard) = WATCHDOG.lock() {
        let state = guard.get_or_insert_with(|| Watchdog {
            armed: false,
            scenario: String::new(),
            check: String::new(),
            started: Instant::now(),
            limit_s: 120,
            out_path: String::new(),
            kill_pids: Vec::new(),
            hwnds: Vec::new(),
        });
        f(state);
    }
}

fn watch_arm(scenario: &str, check: &str, limit_s: u64, out_path: &str) {
    watchdog_update(|w| {
        w.armed = true;
        w.scenario = scenario.to_string();
        w.check = check.to_string();
        w.started = Instant::now();
        w.limit_s = limit_s;
        w.out_path = out_path.to_string();
    });
}

fn watch_disarm() {
    watchdog_update(|w| w.armed = false);
}

fn watchdog_track_pid(pid: u32) {
    watchdog_update(|w| {
        if !w.kill_pids.contains(&pid) {
            w.kill_pids.push(pid);
        }
    });
}

fn watchdog_track_hwnd(hwnd: u64) {
    watchdog_update(|w| {
        if !w.hwnds.contains(&hwnd) {
            w.hwnds.push(hwnd);
        }
    });
}

fn watchdog_forget_pid(pid: u32) {
    watchdog_update(|w| w.kill_pids.retain(|&p| p != pid));
}

fn spawn_watchdog() {
    std::thread::Builder::new()
        .name("cu-e2e-watchdog".into())
        .spawn(|| loop {
            std::thread::sleep(Duration::from_millis(250));
            let snap = {
                let Ok(guard) = WATCHDOG.lock() else { continue };
                guard.as_ref().and_then(|w| {
                    w.armed.then(|| {
                        (
                            w.scenario.clone(),
                            w.check.clone(),
                            w.started.elapsed(),
                            w.limit_s,
                            w.out_path.clone(),
                            w.kill_pids.clone(),
                            w.hwnds.clone(),
                        )
                    })
                })
            };
            let Some((scenario, check, elapsed, limit, out, pids, hwnds)) = snap else {
                continue;
            };
            if elapsed < Duration::from_secs(limit) {
                continue;
            }
            let payload = json!({
                "harness": "cu-e2e",
                "complete": false,
                "aborted": true,
                "reason": "timeout",
                "scenario": scenario,
                "currentCheck": check,
                "timeoutSecs": limit,
                "elapsedMs": elapsed.as_millis() as u64,
                "at": now_ms(),
                "note": "看门狗超时：该检查在时限内没有返回（可能是 UIA 挂起）。已中止并清理本 harness 启动的目标。",
            });
            if !out.is_empty() {
                if let Some(parent) = Path::new(&out).parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(&out, serde_json::to_string_pretty(&payload).unwrap_or_default());
            }
            for h in hwnds {
                let hh = hwnd_from_u64(h);
                if unsafe { IsWindow(Some(hh)).as_bool() } {
                    unsafe {
                        let _ = PostMessageW(Some(hh), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                }
            }
            for pid in pids {
                taskkill_pid(pid);
            }
            eprintln!("[cu-e2e] 看门狗超时：scenario={scenario} check={check} > {limit}s，已清理并退出(3)");
            std::process::exit(3);
        })
        .ok();
}

/* ------------------------------------------------------------ 报告与检查 */

struct Check {
    name: &'static str,
    status: &'static str,
    detail: String,
    data: Value,
}

struct ScenarioReport {
    scenario: &'static str,
    ok: bool,
    skipped: bool,
    reason: Option<String>,
    checks: Vec<Check>,
    metrics: Map<String, Value>,
    errors: Vec<String>,
    cleanup: Vec<String>,
}

impl ScenarioReport {
    fn to_json(&self) -> Value {
        json!({
            "scenario": self.scenario,
            "ok": self.ok,
            "skipped": self.skipped,
            "reason": self.reason,
            "checks": self.checks.iter().map(|c| json!({
                "name": c.name,
                "status": c.status,
                "ok": c.status == "pass",
                "detail": c.detail,
                "data": c.data,
            })).collect::<Vec<_>>(),
            "metrics": Value::Object(self.metrics.clone()),
            "errors": self.errors,
            "cleanup": self.cleanup,
        })
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn write_report(out: &Path, reports: &[ScenarioReport], extra: Option<Value>) {
    if let Some(parent) = out.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let overall_ok = !reports.is_empty()
        && reports.iter().all(|r| r.ok || r.skipped)
        && reports.iter().any(|r| !r.skipped);
    let mut root = json!({
        "harness": "cu-e2e",
        "complete": true,
        "at": now_ms(),
        "host": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "temp": e2e_temp_dir().display().to_string(),
        },
        "overallOk": overall_ok,
        "scenarios": reports.iter().map(|r| r.to_json()).collect::<Vec<_>>(),
    });
    if let Some(Value::Object(map)) = extra {
        if let Some(obj) = root.as_object_mut() {
            for (k, v) in map {
                obj.insert(k, v);
            }
        }
    }
    let _ = std::fs::write(out, serde_json::to_string_pretty(&root).unwrap_or_default());
}

/* --------------------------------------------------------- Ctx（逐步记录） */

struct Ctx {
    handle: tokio::runtime::Handle,
    scenario: &'static str,
    out_path: String,
    checks: Vec<Check>,
    metrics: Map<String, Value>,
    errors: Vec<String>,
    all_events: Vec<Value>,
}

impl Ctx {
    fn new(handle: tokio::runtime::Handle, scenario: &'static str, out_path: &str) -> Self {
        events::start_capture();
        Self {
            handle,
            scenario,
            out_path: out_path.to_string(),
            checks: Vec::new(),
            metrics: Map::new(),
            errors: Vec::new(),
            all_events: Vec::new(),
        }
    }

    fn arm(&self, check: &str, limit_s: u64) {
        watch_arm(self.scenario, check, limit_s, &self.out_path);
    }

    fn drain_now(&mut self) {
        for ev in events::drain_captured() {
            self.all_events.push(ev);
        }
    }

    fn pass(&mut self, name: &'static str, detail: impl Into<String>, data: Value) {
        self.checks.push(Check {
            name,
            status: "pass",
            detail: detail.into(),
            data,
        });
    }

    fn fail(&mut self, name: &'static str, detail: impl Into<String>, data: Value) {
        let detail = detail.into();
        self.errors.push(format!("{name}: {detail}"));
        self.checks.push(Check {
            name,
            status: "fail",
            detail,
            data,
        });
    }

    fn skip(&mut self, name: &'static str, detail: impl Into<String>) {
        self.checks.push(Check {
            name,
            status: "skip",
            detail: detail.into(),
            data: Value::Null,
        });
    }

    fn metric(&mut self, key: &str, value: Value) {
        self.metrics.insert(key.to_string(), value);
    }

    /// 记录当前前台窗口（排查「谁抢了前台」用）。
    fn note_fg(&mut self, tag: &str) {
        let v = fg_desc();
        let key = format!("fg:{tag}");
        self.metric(&key, v);
    }

    fn step(
        &mut self,
        session: &mut Session,
        action: Action,
        opts: StepOptions,
        limit_s: u64,
    ) -> Result<prism_cu::StepOutcome, CuError> {
        self.arm(&format!("step:{}", action_name(&action)), limit_s);
        let result = self.handle.block_on(session.run_action(action, opts));
        self.drain_now();
        result
    }

    fn finish(mut self, skipped: bool, reason: Option<String>) -> ScenarioReport {
        watch_disarm();
        if skipped {
            self.checks.push(Check {
                name: "0.launch",
                status: "skip",
                detail: reason.clone().unwrap_or_default(),
                data: Value::Null,
            });
        }
        let failed = self.checks.iter().any(|c| c.status == "fail");
        ScenarioReport {
            scenario: self.scenario,
            ok: !skipped && !failed,
            skipped,
            reason,
            checks: self.checks,
            metrics: self.metrics,
            errors: self.errors,
            cleanup: Vec::new(),
        }
    }
}

fn action_name(action: &Action) -> &'static str {
    match action {
        Action::Observe => "observe",
        Action::Screenshot => "screenshot",
        Action::Click { .. } => "click",
        Action::DoubleClick { .. } => "double_click",
        Action::Move { .. } => "move",
        Action::Drag { .. } => "drag",
        Action::Scroll { .. } => "scroll",
        Action::Type { .. } => "type",
        Action::Key { .. } => "key",
        Action::Wait { .. } => "wait",
    }
}

fn default_opts() -> StepOptions {
    StepOptions::default()
}

fn observe_opts(wait_stable_ms: u64) -> StepOptions {
    StepOptions {
        wait_stable_ms,
        mode: ModeHint::Auto,
        prefer_uia: false,
        batch: None,
    }
}

/* ----------------------------------------------------------- Windows 原语 */

fn hwnd_from_u64(id: u64) -> HWND {
    HWND(std::ptr::without_provenance_mut(id as usize))
}

fn hwnd_to_u64(h: HWND) -> u64 {
    u64::try_from(h.0.addr()).unwrap_or(0)
}

fn win_pid(h: HWND) -> u32 {
    let mut pid = 0u32;
    // SAFETY: 本栈变量可写。
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
    }
    pid
}

fn win_title(h: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(h) };
    let Ok(len) = usize::try_from(len) else {
        return String::new();
    };
    if len == 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len + 1];
    let n = unsafe { GetWindowTextW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..usize::try_from(n).unwrap_or(0).min(buf.len())])
}

fn win_class(h: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..usize::try_from(n).unwrap_or(0).min(buf.len())])
}

fn win_rect(h: HWND) -> Option<(i32, i32, i32, i32)> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(h, &mut rect) }.ok()?;
    Some((rect.left, rect.top, rect.right - rect.left, rect.bottom - rect.top))
}

fn is_iconic(h: HWND) -> bool {
    unsafe { IsIconic(h).as_bool() }
}

fn fg_hwnd() -> u64 {
    let h = unsafe { GetForegroundWindow() };
    if h.is_invalid() {
        0
    } else {
        hwnd_to_u64(h)
    }
}

/// 当前前台窗口的描述（hwnd/pid/title/class），排查抢前台问题用。
fn fg_desc() -> Value {
    let h = unsafe { GetForegroundWindow() };
    if h.is_invalid() {
        return json!({"hwnd": "0x0", "pid": 0, "title": "", "class": ""});
    }
    json!({
        "hwnd": format!("{:#x}", hwnd_to_u64(h)),
        "pid": win_pid(h),
        "title": win_title(h).chars().take(60).collect::<String>(),
        "class": win_class(h),
    })
}

fn save_png(out_path: &str, scenario: &str, name: &str, b64: &str) {
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) else {
        return;
    };
    let dir = Path::new(out_path)
        .parent()
        .unwrap_or(Path::new("."))
        .join("shots");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join(format!("e2e-{scenario}-{name}.png")), bytes);
}

fn cursor_pos() -> (i32, i32) {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    (p.x, p.y)
}

fn set_cursor(x: i32, y: i32) {
    unsafe {
        let _ = SetCursorPos(x, y);
    }
}

#[derive(Clone)]
struct WinInfo {
    hwnd: u64,
    pid: u32,
    title: String,
    class: String,
}

fn enum_windows() -> Vec<HWND> {
    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam 是本函数调用方的 Vec<HWND> 裸指针，生命周期覆盖整次枚举。
        let list = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
        list.push(hwnd);
        BOOL(1)
    }
    let mut list: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(std::ptr::from_mut(&mut list) as isize));
    }
    list
}

fn top_windows() -> Vec<WinInfo> {
    enum_windows()
        .into_iter()
        .filter(|&h| unsafe { IsWindowVisible(h).as_bool() })
        .map(|h| WinInfo {
            hwnd: hwnd_to_u64(h),
            pid: win_pid(h),
            title: win_title(h),
            class: win_class(h),
        })
        .collect()
}

fn all_top_hwnds() -> HashSet<u64> {
    enum_windows().into_iter().map(hwnd_to_u64).collect()
}

fn wait_new_window<F: Fn(&WinInfo) -> bool>(
    before: &HashSet<u64>,
    pred: F,
    timeout: Duration,
) -> Option<WinInfo> {
    let deadline = Instant::now() + timeout;
    loop {
        for w in top_windows() {
            if !before.contains(&w.hwnd) && pred(&w) {
                return Some(w);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

fn taskkill_pid(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn move_window(hwnd: u64, x: i32, y: i32) -> bool {
    unsafe {
        SetWindowPos(
            hwnd_from_u64(hwnd),
            None,
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    }
    .is_ok()
}

fn show_minimize(hwnd: u64) {
    unsafe {
        let _ = ShowWindow(hwnd_from_u64(hwnd), SW_MINIMIZE);
    }
}

fn show_restore(hwnd: u64) {
    unsafe {
        let _ = ShowWindow(hwnd_from_u64(hwnd), SW_RESTORE);
    }
}

/// 把目标窗口带到前台（只对自己的测试窗口调用；失败返回 false 并如实记录）。
fn bring_to_foreground(hwnd: u64) -> bool {
    let h = hwnd_from_u64(hwnd);
    for attempt in 0..14 {
        if fg_hwnd() == hwnd {
            return true;
        }
        unsafe {
            let _ = ShowWindow(h, SW_SHOW);
            let _ = SetForegroundWindow(h);
        }
        if attempt == 4 || attempt == 9 {
            let _ = prism_cu::input::foreground_pulse();
            unsafe {
                let _ = ShowWindow(h, SW_MINIMIZE);
            }
            std::thread::sleep(Duration::from_millis(90));
            unsafe {
                let _ = ShowWindow(h, SW_RESTORE);
            }
        }
        std::thread::sleep(Duration::from_millis(60));
    }
    fg_hwnd() == hwnd
}

fn send_key(vk: VIRTUAL_KEY, up: bool) {
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if up { KEYEVENTF_KEYUP } else { Default::default() },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

/// 真实注入一次 VK_ESCAPE（按下 → 保持 70ms → 抬起），保证 20ms 轮询的 watcher 能看到。
fn press_escape_once() {
    send_key(VK_ESCAPE, false);
    std::thread::sleep(Duration::from_millis(70));
    send_key(VK_ESCAPE, true);
    std::thread::sleep(Duration::from_millis(120));
}

/* ------------------------------------------------------------ 元素挑选工具 */

fn usable(e: &Element) -> bool {
    e.w > 8 && e.h > 8 && e.w < 4000 && e.h < 3000 && e.x > -8000 && e.y > -8000
}

fn center(e: &Element) -> (i32, i32) {
    (e.x + e.w / 2, e.y + e.h / 2)
}

fn pick_input(nodes: &[Element]) -> Option<Element> {
    nodes
        .iter()
        .filter(|e| e.role == "text field" && usable(e))
        .min_by_key(|e| i64::from(e.w) * i64::from(e.h))
        .cloned()
        .or_else(|| {
            nodes
                .iter()
                .filter(|e| (e.role == "document" || e.role == "text field") && usable(e))
                .max_by_key(|e| i64::from(e.w) * i64::from(e.h))
                .cloned()
        })
}

fn pick_secondary(nodes: &[Element]) -> Option<Element> {
    nodes
        .iter()
        .find(|e| usable(e) && e.role == "text" && !e.name.is_empty() && e.name.len() < 200)
        .cloned()
        .or_else(|| nodes.iter().find(|e| usable(e) && e.role == "list item").cloned())
        .or_else(|| nodes.iter().find(|e| usable(e) && e.role == "button").cloned())
}

/// 文档型主控件（WPS 页面区）：优先 document / 最大的 text / 最大的可用非窗口元素。
fn pick_document(nodes: &[Element]) -> Option<Element> {
    nodes
        .iter()
        .find(|e| e.role == "document" && usable(e))
        .cloned()
        .or_else(|| {
            nodes
                .iter()
                .filter(|e| e.role == "text" && usable(e))
                .max_by_key(|e| i64::from(e.w) * i64::from(e.h))
                .cloned()
        })
        .or_else(|| {
            nodes
                .iter()
                .filter(|e| usable(e) && e.role != "window" && e.role != "pane")
                .max_by_key(|e| i64::from(e.w) * i64::from(e.h))
                .cloned()
        })
        .or_else(|| pick_input(nodes))
}

fn pick_edge_button(nodes: &[Element]) -> Option<Element> {
    nodes
        .iter()
        .find(|e| e.role == "button" && e.name.contains("RUN-E2E"))
        .cloned()
}

fn pick_edge_secondary(nodes: &[Element]) -> Option<Element> {
    nodes
        .iter()
        .find(|e| usable(e) && e.name.contains("SCROLL-AREA"))
        .cloned()
        .or_else(|| pick_secondary(nodes))
}

fn pick_edge_scroll_target(nodes: &[Element]) -> Option<Element> {
    // 输入框在页面顶部、始终可见：从它向上找可滚的根文档（Chromium 把正文放进 document）。
    pick_input(nodes)
        .or_else(|| nodes.iter().find(|e| usable(e) && e.name.contains("SCROLL-AREA-BEGIN")).cloned())
        .or_else(|| nodes.iter().find(|e| usable(e)).cloned())
}

fn pick_safe_button(nodes: &[Element]) -> Option<Element> {
    nodes
        .iter()
        .find(|e| {
            if e.role != "button" {
                return false;
            }
            let n = e.name.to_lowercase();
            let positive = n.contains("复制") || n.contains("copy") || n.contains("选择") || n.contains("select");
            let negative = n.contains("关闭") || n.contains("close") || n.contains("取消") || n.contains("cancel") || n.contains("退出");
            positive && !negative
        })
        .cloned()
}

fn by_ref<'a>(nodes: &'a [Element], id: &str) -> Option<&'a Element> {
    nodes.iter().find(|e| e.id == id)
}

/* ------------------------------------------------------------- 场景配置 */

struct WriteCfg {
    text: &'static str,
    select_all_first: bool,
    /// 输入前先 Ctrl+Home 把光标移到文档开头（长文档 value 被库默认截断 500 字符，
    /// 输在开头才能在读回里看见；见 CaptureOptions::text_limit 默认 Some(500)）。
    home_first: bool,
    expect_after_click: Option<&'static str>,
}

struct ScnCfg {
    name: &'static str,
    pick_input: fn(&[Element]) -> Option<Element>,
    pick_secondary: fn(&[Element]) -> Option<Element>,
    pick_button: Option<fn(&[Element]) -> Option<Element>>,
    pick_scroll: Option<fn(&[Element]) -> Option<Element>>,
    write: Option<WriteCfg>,
    /// 是否做 截图直传校验（`prism-screenshot` 口径：直接回传 PNG，不做 OCR、不产 ref、不发 `element.fallback`）。
    ground: bool,
    bg_scroll: Option<(i32, i32)>,
    bg_click: bool,
    bg_type: Option<&'static str>,
    bg_key: Option<&'static str>,
    /// 后台 Type 生效后、还原窗口再 Observe 时应能在控件值/名称里读到的文本。
    bg_verify_text: Option<&'static str>,
    /// 还原后应可见的页面文本（避免滚动停在别处影响后续可见性检查）。
    expect_visible_text: Option<&'static str>,
    /// 若后台点击生效，还原后应出现的文本（如页面计数器 STATE-CLICK-2）；只记录不强制。
    bg_click_expect_text: Option<&'static str>,
    /// 启动后关掉同 pid 的多余顶层窗口（Edge 新 profile 的首次运行/翻译弹窗会抢前台）。
    close_extra_windows: bool,
    /// 稳定 ref 序列是否用第二个 ref（否则只用同一 ref 的 Move，避免指针离开悬停区引起树变化）。
    stable_ref_secondary: bool,
    /// 只读场景（QQ）：不发送指针/键盘输入，只做 Observe、轻量读与小化/还原几何验证。
    readonly: bool,
    /// 是否做「防无效点击」验证（Notepad 的 UIA 树持续抖动，无法构造无变化点击 → false）。
    invalid_click: bool,
}

/* ----------------------------------------------------------- 通用窗口流水线 */

fn run_window_checks(handle: &tokio::runtime::Handle, cfg: &ScnCfg, hwnd: u64, pid: u32, ctx: &mut Ctx) {
    let original_cursor = cursor_pos();
    ctx.metric("pid", json!(pid));
    ctx.metric("hwnd", json!(format!("{hwnd:#x}")));

    let mut session = match NativeDesktop::new() {
        Ok(d) => Session::new(Box::new(d)),
        Err(err) => {
            ctx.fail("1.observe", format!("NativeDesktop::new 失败：{err}"), json!({ "code": err.code_str() }));
            return;
        }
    };
    if let Err(err) = session.attach(pid, Some(hwnd), false) {
        ctx.fail("1.observe", format!("attach(pid={pid}, hwnd={hwnd:#x}) 失败：{err}"), json!({ "code": err.event_code() }));
        return;
    }

    /* ---------------------------------------------- 1. 首次 Observe 真值 */
    let obs = match ctx.step(&mut session, Action::Observe, observe_opts(1200), 90) {
        Ok(o) => o,
        Err(err) => {
            ctx.fail("1.observe", format!("Observe 失败：{err}"), json!({ "code": err.event_code() }));
            return;
        }
    };
    let node_count = obs.elements.iter().filter(|e| e.role != "visual").count();
    if let Some(b64) = &obs.screenshot {
        save_png(&ctx.out_path, cfg.name, "observe", b64);
    }
    save_nodes(&ctx.out_path, cfg.name, "observe", &obs.elements);
    let png_bytes = obs
        .screenshot
        .as_ref()
        .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok())
        .map(|bytes| bytes.len())
        .unwrap_or(0);
    let dpi = obs.dpi_scale;
    let win = obs.window.clone();
    let first_materialize_ms = session.first_materialize_ms();
    ctx.metric("observeMs", json!(obs.elapsed_ms));
    ctx.metric("firstMaterializeMs", json!(first_materialize_ms));
    ctx.metric("nodes", json!(node_count));
    ctx.metric("pngBytes", json!(png_bytes));
    ctx.metric("dpiScale", json!(dpi));
    ctx.metric("window", json!(win.as_ref().map(|w| json!({"x": w.x, "y": w.y, "w": w.w, "h": w.h, "title": w.title}))));
    let win_ok = win
        .as_ref()
        .map(|w| w.w > 0 && w.h > 0 && w.x > -8000 && w.y > -8000)
        .unwrap_or(false);
    // `stable` 如实记录但不作为失败条件：真实窗口有闪烁光标等动画时，
    // 相邻两帧截图内容会变（wait_stable 按整帧指纹判稳，可能给出 stable=false）。
    let ok1 = node_count > 0
        && png_bytes > 10_000
        && win_ok
        && (dpi - 1.0).abs() <= 0.02
        && obs.verified == "full";
    let same_pid_windows: Vec<Value> = top_windows()
        .into_iter()
        .filter(|w| w.pid == pid)
        .map(|w| json!({"hwnd": format!("{:#x}", w.hwnd), "title": w.title.chars().take(60).collect::<String>(), "class": w.class}))
        .collect();
    ctx.metric("samePidWindows", Value::Array(same_pid_windows.clone()));
    let detail1 = format!(
        "nodes={node_count} pngBytes={png_bytes} dpiScale={dpi:.3} verified={} stable={} window={:?} firstMaterializeMs={first_materialize_ms:?} observeMs={}",
        obs.verified, obs.stable, ctx.metrics.get("window").cloned().unwrap_or(Value::Null), obs.elapsed_ms
    );
    let data1 = json!({
        "nodes": node_count, "pngBytes": png_bytes, "dpiScale": dpi, "verified": obs.verified, "stable": obs.stable,
        "window": ctx.metrics.get("window").cloned().unwrap_or(Value::Null),
        "firstMaterializeMs": first_materialize_ms, "observeMs": obs.elapsed_ms, "nodeSample": sample_nodes(&obs.elements),
        "samePidWindows": same_pid_windows,
    });
    if ok1 {
        ctx.pass("1.observe", detail1, data1);
    } else {
        ctx.fail("1.observe", detail1, data1);
    }
    let mut last_elements: Vec<Element> = obs.elements.clone();
    ctx.note_fg("after_observe");

    /* ------------------------------------------------- 2. 稳定 ref 连续轻量步 */
    if cfg.close_extra_windows {
        let closed = close_extra_same_pid_windows(pid, hwnd);
        if !closed.is_empty() {
            ctx.metric("closedExtraWindows", Value::Array(closed));
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    let fg_ok = bring_to_foreground(hwnd);
    ctx.metric("foreground", json!(fg_ok));
    // 预热：真实应用的 UIA 树可能因指针悬停（如记事本的 overlay 滚动条）在第一次 Move
    // 之后才变化。先 Move 一次并等它稳定，再从最新结构取同一批 ref 做连续轻量步（之后不 look）。
    let mut warmup = Value::Null;
    if !cfg.readonly {
        if let Some(pre) = (cfg.pick_input)(&last_elements)
            .or_else(|| last_elements.iter().find(|e| usable(e)).cloned())
        {
        let r = ctx.step(
            &mut session,
            Action::Move { target: Target::ElementRef { ref_id: pre.id.clone() } },
            default_opts(),
            45,
        );
        std::thread::sleep(Duration::from_millis(250));
            let obs_w = ctx.step(&mut session, Action::Observe, observe_opts(800), 60);
            match &obs_w {
                Ok(o) => {
                    last_elements = o.elements.clone();
                    warmup = json!({"moveOk": r.is_ok(), "snapshotId": o.snapshot_id, "nodes": o.elements.len()});
                }
                Err(err) => {
                    warmup = json!({"moveOk": r.is_ok(), "observeError": err.to_string()});
                }
            }
        }
    }
    ctx.metric("stableRefWarmup", warmup);
    ctx.note_fg("after_warmup");
    let input = (cfg.pick_input)(&last_elements);
    let secondary = (cfg.pick_secondary)(&last_elements);
    let ref_a = input
        .clone()
        .or_else(|| secondary.clone())
        .or_else(|| last_elements.iter().find(|e| usable(e)).cloned());
    let ref_b = secondary.clone().or_else(|| input.clone()).or_else(|| ref_a.clone());
    match (ref_a.clone(), ref_b.clone()) {
        (Some(a), Some(b)) => {
            let base_sid = session.current_snapshot_id().map(String::from).unwrap_or_default();
            let a_id = a.id.clone();
            let b_id = if cfg.stable_ref_secondary {
                b.id.clone()
            } else {
                a.id.clone()
            };
            // 只读场景（QQ）：不移动真实指针，只发轻量读步（Wait 0）验证缓存+轻量校验可用。
            let steps: Vec<(&'static str, Action)> = if cfg.readonly {
                vec![
                    ("wait", Action::Wait { ms: 0 }),
                    ("wait", Action::Wait { ms: 0 }),
                    ("wait", Action::Wait { ms: 0 }),
                    ("wait", Action::Wait { ms: 0 }),
                ]
            } else {
                // 只发轻量 Move（不动界面、不触发 hover 滚动条等结构变化）：
                // 验证同一批 ref 连续可用且 snapshotId 不滚动。Scroll 在 6a 单独验证。
                vec![
                    ("move", Action::Move { target: Target::ElementRef { ref_id: a_id.clone() } }),
                    ("move", Action::Move { target: Target::ElementRef { ref_id: b_id.clone() } }),
                    ("move", Action::Move { target: Target::ElementRef { ref_id: a_id.clone() } }),
                    ("move", Action::Move { target: Target::ElementRef { ref_id: b_id.clone() } }),
                ]
            };
            let mut records = Vec::new();
            let mut all_ok = true;
            let mut all_light = true;
            let mut sid_stable = true;
            let mut elapsed_list = Vec::new();
            for (label, action) in steps {
                let sid_before = session.current_snapshot_id().map(String::from).unwrap_or_default();
                // 桌面上可能有第三方窗口（实测 另一个进程的 prism-cu-overlay）抢前台：
                // 指针动作遇到 TARGET_NOT_FOREGROUND 时重新置前后重试，最多 3 次再如实报错。
                let mut res = ctx.step(&mut session, action.clone(), default_opts(), 45);
                let mut retries = 0;
                while matches!(&res, Err(e) if e.event_code() == "TARGET_NOT_FOREGROUND") && retries < 2 {
                    let _ = bring_to_foreground(hwnd);
                    std::thread::sleep(Duration::from_millis(160 + retries * 140));
                    res = ctx.step(&mut session, action.clone(), default_opts(), 45);
                    retries += 1;
                }
                match res {
                    Ok(o) => {
                        elapsed_list.push(o.elapsed_ms);
                        if o.snapshot_id != base_sid || sid_before != base_sid {
                            sid_stable = false;
                        }
                        if o.verified != "lightweight" {
                            all_light = false;
                        }
                        last_elements = o.elements.clone();
                        records.push(json!({
                            "kind": label, "ok": true, "elapsedMs": o.elapsed_ms, "verified": o.verified,
                            "snapshotId": o.snapshot_id, "changed": o.changed, "method": o.method,
                            "elementsLen": o.elements.len(), "verifyError": o.verify_error,
                        }));
                    }
                    Err(err) => {
                        all_ok = false;
                        records.push(json!({
                            "kind": label, "ok": false, "code": err.event_code(), "message": err.to_string(),
                        }));
                    }
                }
            }
            ctx.metric("lightStepsMs", json!(elapsed_list));
            ctx.metric("lightStepMaxMs", json!(elapsed_list.iter().copied().max().unwrap_or(0)));
            let ok2 = all_ok && all_light && (sid_stable || cfg.readonly) && (fg_ok || cfg.readonly);
            let detail2 = format!(
                "5 步同批 ref 轻量步：全成功={all_ok} 全部 lightweight={all_light} snapshotId 未滚动={sid_stable} 前台={fg_ok} elapsedMs={elapsed_list:?}"
            );
            let data2 = json!({
                "allOk": all_ok, "allLightweight": all_light, "snapshotIdStable": sid_stable,
                "snapshotId": base_sid, "elapsedMs": elapsed_list, "steps": records, "foreground": fg_ok,
            });
            if ok2 {
                ctx.pass("2.stable_refs", detail2, data2);
            } else {
                ctx.fail("2.stable_refs", detail2, data2);
            }
        }
        _ => ctx.fail("2.stable_refs", "找不到可用元素 ref（节点全无有效矩形）", Value::Null),
    }

    /* --------------------------------------------------------- 3. 写路径 */
    match &cfg.write {
        None => ctx.skip("3.write_path", "该应用场景为只读：不做点击输入/写操作"),
        Some(write) => {
            let mut ok3 = true;
            let mut notes: Vec<String> = Vec::new();
            let mut data = Map::new();
            let fg = bring_to_foreground(hwnd);
            if !fg {
                ok3 = false;
                notes.push("未能把测试窗口带到前台".into());
            }
            let input_el = (cfg.pick_input)(&last_elements).or_else(|| input.clone());
            let Some(input_el) = input_el else {
                ctx.fail("3.write_path", "找不到可输入控件", json!({"foreground": fg}));
                return;
            };
            let click_res = ctx.step(
                &mut session,
                Action::Click {
                    target: Target::ElementRef { ref_id: input_el.id.clone() },
                    button: MouseButton::Left,
                },
                default_opts(),
                45,
            );
            match &click_res {
                Ok(o) => {
                    last_elements = o.elements.clone();
                    data.insert("clickInput".into(), json!({"ok": true, "method": o.method, "changed": o.changed, "elapsedMs": o.elapsed_ms}));
                }
                Err(err) => {
                    ok3 = false;
                    notes.push(format!("点击输入控件失败：{}", err.event_code()));
                    data.insert("clickInput".into(), json!({"ok": false, "code": err.event_code(), "message": err.to_string()}));
                }
            }
            if click_res.is_ok() && write.home_first {
                match ctx.step(&mut session, Action::Key { keys: "ctrl+home".into() }, default_opts(), 45) {
                    Ok(o) => {
                        last_elements = o.elements.clone();
                        data.insert("homeFirst".into(), json!({"ok": true, "method": o.method}));
                    }
                    Err(err) => {
                        ok3 = false;
                        notes.push(format!("Ctrl+Home 失败：{}", err.event_code()));
                        data.insert("homeFirst".into(), json!({"ok": false, "code": err.event_code()}));
                    }
                }
            }
            if click_res.is_ok() && write.select_all_first {
                // 新开的记事本可能恢复旧标签内容：先全选，粘贴时整段覆盖。
                match ctx.step(&mut session, Action::Key { keys: "ctrl+a".into() }, default_opts(), 45) {
                    Ok(o) => {
                        last_elements = o.elements.clone();
                        data.insert("selectAll".into(), json!({"ok": true, "method": o.method}));
                    }
                    Err(err) => {
                        ok3 = false;
                        notes.push(format!("ctrl+a 失败：{}", err.event_code()));
                        data.insert("selectAll".into(), json!({"ok": false, "code": err.event_code()}));
                    }
                }
            }
            let type_res = ctx.step(
                &mut session,
                Action::Type { text: write.text.to_string() },
                default_opts(),
                45,
            );
            ctx.note_fg("after_type");
            match &type_res {
                Ok(o) => {
                    last_elements = o.elements.clone();
                    let focused_val = o.focused.as_ref().and_then(|e| e.value.clone());
                    let any_val = o
                        .elements
                        .iter()
                        .any(|e| e.value.as_deref().map(|v| v.contains(write.text)).unwrap_or(false));
                    let value_ok = focused_val.as_deref().map(|v| v.contains(write.text)).unwrap_or(false) || any_val;
                    if !value_ok {
                        ok3 = false;
                        notes.push(format!("Type 后读回值不含输入文本（focused.value={:?}）", focused_val));
                    }
                    data.insert(
                        "type".into(),
                        json!({
                            "ok": value_ok, "method": o.method, "elapsedMs": o.elapsed_ms, "changed": o.changed,
                            "focusedRole": o.focused.as_ref().map(|e| e.role.clone()),
                            "focusedValueContains": focused_val.as_deref().map(|v| v.contains(write.text)).unwrap_or(false),
                            "anyValueContains": any_val,
                        }),
                    );
                }
                Err(err) => {
                    ok3 = false;
                    notes.push(format!("Type 失败：{}", err.event_code()));
                    data.insert("type".into(), json!({"ok": false, "code": err.event_code(), "message": err.to_string()}));
                }
            }
            match ctx.step(&mut session, Action::Key { keys: "end".into() }, default_opts(), 45) {
                Ok(o) => {
                    last_elements = o.elements.clone();
                    data.insert("keyEnd".into(), json!({"ok": true, "method": o.method, "elapsedMs": o.elapsed_ms}));
                }
                Err(err) => {
                    ok3 = false;
                    notes.push(format!("Key(end) 失败：{}", err.event_code()));
                    data.insert("keyEnd".into(), json!({"ok": false, "code": err.event_code()}));
                }
            }
            if let Some(expect_text) = write.expect_after_click {
                let button_result: Value = match cfg.pick_button {
                    None => {
                        ok3 = false;
                        notes.push("配置了 expect_after_click 但没给按钮挑选器".into());
                        json!({"ok": false, "reason": "no button picker"})
                    }
                    Some(pick_btn) => match pick_btn(&last_elements) {
                        None => {
                            ok3 = false;
                            notes.push(format!("找不到按钮（期望点击后出现 {expect_text}）"));
                            json!({"ok": false, "reason": "button not found"})
                        }
                        Some(btn) => {
                            let click_btn = ctx.step(
                                &mut session,
                                Action::Click {
                                    target: Target::ElementRef { ref_id: btn.id.clone() },
                                    button: MouseButton::Left,
                                },
                                default_opts(),
                                45,
                            );
                            let click_changed = click_btn.as_ref().map(|o| o.changed).unwrap_or(false);
                            let click_ok = click_btn.is_ok();
                            let click_err = click_btn.as_ref().err().map(|e| format!("{}: {}", e.event_code(), e));
                            // 给页面 JS 一点时间，再 Observe 验证文本变化。
                            let wait_res = ctx.step(&mut session, Action::Wait { ms: 350 }, default_opts(), 30);
                            let wait_changed = wait_res.as_ref().map(|o| o.changed).unwrap_or(false);
                            let obs2 = ctx.step(&mut session, Action::Observe, observe_opts(800), 60);
                            let mut text_seen = false;
                            let mut obs_changed = false;
                            if let Ok(o) = &obs2 {
                                obs_changed = o.changed;
                                last_elements = o.elements.clone();
                                text_seen = o.elements.iter().any(|e| {
                                    e.name.contains(expect_text)
                                        || e.value.as_deref().map(|v| v.contains(expect_text)).unwrap_or(false)
                                });
                            }
                            let changed_seen = click_changed || wait_changed || obs_changed;
                            let sub_ok = click_ok && text_seen && changed_seen;
                            if !sub_ok {
                                ok3 = false;
                                notes.push(format!(
                                    "点击按钮后校验失败：click_ok={click_ok} click_changed={click_changed} wait_changed={wait_changed} obs_changed={obs_changed} text_seen={text_seen}"
                                ));
                            }
                            json!({
                                "ok": sub_ok, "button": btn.name, "clickChanged": click_changed,
                                "waitChanged": wait_changed, "observeChanged": obs_changed,
                                "expectedTextSeen": text_seen, "clickError": click_err,
                            })
                        }
                    },
                };
                data.insert("buttonClick".into(), button_result);
            }
            let detail3 = if ok3 {
                format!("输入「{}」并读回成功；写后轻量步/按钮点击链路通过", write.text)
            } else {
                format!("写路径存在问题：{}", notes.join("；"))
            };
            if ok3 {
                ctx.pass("3.write_path", detail3, Value::Object(data));
            } else {
                ctx.fail("3.write_path", detail3, Value::Object(data));
            }
        }
    }

    /* ------------------------------------ 7. 截图直传（ 口径；在写路径之后、后台输入之前） */
    run_ground_check(ctx, &mut session, cfg);

    /* --------------------------------------------------- 4. 防无效点击 */
    if cfg.readonly {
        ctx.skip("4.invalid_click", "只读场景：不向该窗口发送点击（不测无效点击拦截）");
    } else if !cfg.invalid_click {
        ctx.skip(
            "4.invalid_click",
            "该应用 UIA 树持续抖动（记事本悬停滚动条 198↔202 节点），每次点击都判 changed，无法构造无变化点击；已由 Edge/WPS/Charmap 真机验证通过",
        );
    } else {
        let fg = bring_to_foreground(hwnd);
        if !fg {
            ctx.fail("4.invalid_click", "未能把测试窗口带到前台，无法验证点击拦截", json!({"foreground": fg}));
        } else {
            // 目标点：优先输入控件中心（首次点击可能只改焦点/光标位置，不改变 UIA 状态）。
            let fresh_for_click = session.current_elements().to_vec();
            last_elements = fresh_for_click.clone();
            let target = (cfg.pick_input)(&fresh_for_click)
                .or_else(|| fresh_for_click.iter().find(|e| usable(e)).cloned());
            let Some(target) = target else {
                ctx.fail("4.invalid_click", "找不到可用目标元素", Value::Null);
                return;
            };
            let (cx, cy) = center(&target);
            let ev_start = ctx.all_events.len();
            let mut seq = Vec::new();
            let mut suppressed_at: Option<usize> = None;
            for attempt in 1..=5 {
                let r = ctx.step(
                    &mut session,
                    Action::Click {
                        target: Target::Point { x: cx, y: cy },
                        button: MouseButton::Left,
                    },
                    default_opts(),
                    30,
                );
                match r {
                    Ok(o) => {
                        seq.push(json!({"attempt": attempt, "ok": true, "changed": o.changed, "method": o.method, "foregroundAfter": fg_desc()}));
                    }
                    Err(err) => {
                        let code = err.event_code();
                        seq.push(json!({"attempt": attempt, "ok": false, "code": code, "message": err.to_string(), "foregroundAfter": fg_desc()}));
                        if code == "INVALID_CLICK_SUPPRESSED" {
                            suppressed_at = Some(attempt);
                        }
                        break;
                    }
                }
            }
            let events_slice = ctx.all_events[ev_start..].to_vec();
            let suppressed_event = events_slice.iter().any(|e| {
                e.get("event").and_then(|v| v.as_str()) == Some("step.failed")
                    && e.get("code").and_then(|v| v.as_str()) == Some("INVALID_CLICK_SUPPRESSED")
            });
            let prior_no_change = suppressed_at
                .map(|idx| {
                    seq.iter().any(|s| {
                        let attempt = s.get("attempt").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                        attempt < idx && s.get("ok").and_then(|v| v.as_bool()) == Some(true) && s.get("changed").and_then(|v| v.as_bool()) == Some(false)
                    })
                })
                .unwrap_or(false);

            // 换目标恢复：从会话当前缓存重新挑（上一步轻量校验后缓存是新鲜的；结构滚动后旧 id 已换）。
            let fresh_els = session.current_elements().to_vec();
            last_elements = fresh_els.clone();
            let other = cfg
                .pick_button
                .and_then(|pick_btn| pick_btn(&fresh_els))
                .or_else(|| (cfg.pick_input)(&fresh_els).filter(|e| center(e) != (cx, cy)))
                .or_else(|| fresh_els.iter().find(|e| usable(e) && center(e) != (cx, cy)).cloned());
            let other_action = match &other {
                Some(e) => Action::Click {
                    target: Target::ElementRef { ref_id: e.id.clone() },
                    button: MouseButton::Left,
                },
                None => Action::Click {
                    target: Target::Point { x: cx + 40, y: cy },
                    button: MouseButton::Left,
                },
            };
            let other_res = ctx.step(&mut session, other_action, default_opts(), 30);
            let other_ok = match &other_res {
                Ok(o) => {
                    last_elements = o.elements.clone();
                    true
                }
                Err(_) => false,
            };
            let ok4 = suppressed_at.is_some() && prior_no_change && suppressed_event && other_ok;
            let detail4 = format!(
                "点击序列={} 拦截于第 {:?} 次；此前存在无变化放行={prior_no_change}；step.failed(INVALID_CLICK_SUPPRESSED) 事件={suppressed_event}；换目标恢复={other_ok}",
                Value::Array(seq.clone()),
                suppressed_at
            );
            let data4 = json!({
                "target": {"x": cx, "y": cy, "role": target.role, "name": target.name},
                "sequence": seq,
                "suppressedAt": suppressed_at,
                "priorNoChangeAllowed": prior_no_change,
                "failedEventPresent": suppressed_event,
                "otherTargetRecovered": other_ok,
                "otherTargetError": other_res.as_ref().err().map(|e| format!("{}: {}", e.event_code(), e)),
                "after": last_elements.len(),
            });
            if ok4 {
                ctx.pass("4.invalid_click", detail4, data4);
            } else {
                ctx.fail("4.invalid_click", detail4, data4);
            }
        }
    }

    /* ------------------------------------------------- 5. 窗口移动 100px */
    let fresh_for_move = session.current_elements().to_vec();
    last_elements = fresh_for_move.clone();
    let move_ref = (cfg.pick_input)(&fresh_for_move)
        .or_else(|| fresh_for_move.iter().find(|e| usable(e)).cloned());
    if cfg.readonly {
        ctx.skip("5.move_window_100", "只读场景：不做指针移动验证（窗口移动/坐标由其他场景覆盖）");
    } else if move_ref.is_none() {
        ctx.fail("5.move_window_100", "找不到可用于窗口移动验证的元素 ref", Value::Null);
    } else {
        let target_el = move_ref.clone().unwrap();
        let ref_id = target_el.id.clone();
        let old_center = center(&target_el);
        let old_el_x = target_el.x;
        let rect_before = win_rect(hwnd_from_u64(hwnd));
        let sid_before = session.current_snapshot_id().map(String::from).unwrap_or_default();
        let mut ok5 = false;
        let mut detail5 = String::new();
        let mut data5 = json!({});
        if let Some((wx, wy, ww, wh)) = rect_before {
            let moved = move_window(hwnd, wx + 100, wy);
            std::thread::sleep(Duration::from_millis(220));
            let rect_after = win_rect(hwnd_from_u64(hwnd));
            // 桌面上可能有第三方 overlay 抢焦点：点动作前重新置前，遇到 TARGET_NOT_FOREGROUND 重试。
            let mut mv: Option<Result<prism_cu::StepOutcome, CuError>> = None;
            for attempt in 0..3 {
                let _ = bring_to_foreground(hwnd);
                let res = ctx.step(
                    &mut session,
                    Action::Move { target: Target::ElementRef { ref_id: ref_id.clone() } },
                    default_opts(),
                    45,
                );
                let retry = res
                    .as_ref()
                    .err()
                    .map(|e| e.event_code() == "TARGET_NOT_FOREGROUND")
                    .unwrap_or(false);
                mv = Some(res);
                if !retry {
                    break;
                }
                std::thread::sleep(Duration::from_millis(180 + attempt * 120));
            }
            let mv = mv.unwrap();
            match mv {
                Ok(o) => {
                    let point = o.point.unwrap_or((i32::MIN, i32::MIN));
                    let landed_dx = point.0 - old_center.0;
                    let landed_dy = point.1 - old_center.1;
                    let new_el = o
                        .elements
                        .iter()
                        .find(|e| e.id == ref_id)
                        .or_else(|| o.elements.iter().find(|e| e.role == target_el.role && e.name == target_el.name));
                    let new_el_x = new_el.map(|e| e.x);
                    let el_dx = new_el_x.map(|x| x - old_el_x);
                    let sid_after = o.snapshot_id.clone();
                    let real_cursor = cursor_pos();
                    let real_cursor_moved = (real_cursor.0 - original_cursor.0).abs() > 2
                        || (real_cursor.1 - original_cursor.1).abs() > 2;
                    // 第二光标口径：Move 只更新逻辑光标（o.cursor），不移动真实系统指针。
                    let logical = o.cursor;
                    let logical_err = (logical.x - point.0).abs().max((logical.y - point.1).abs());
                    let pos_ok = landed_dx == 100 && landed_dy.abs() <= 1;
                    let el_ok = el_dx == Some(100);
                    let sid_ok = sid_after == sid_before;
                    let cursor_ok = logical_err <= 1;
                    ok5 = moved && pos_ok && el_ok && sid_ok && cursor_ok;
                    last_elements = o.elements.clone();
                    detail5 = format!(
                        "窗口 {wx},{wy}->{:?}；旧 ref 直接 Move：落点位移 dx={landed_dx},dy={landed_dy}；元素 x 位移={el_dx:?}；snapshotId {sid_before}->{sid_after}；逻辑光标=({},{}) 误差={logical_err}px；真实系统光标未动={}",
                        rect_after.map(|r| (r.0, r.1)).unwrap_or((0, 0)),
                        logical.x, logical.y, !real_cursor_moved
                    );
                    data5 = json!({
                        "windowBefore": {"x": wx, "y": wy, "w": ww, "h": wh},
                        "windowAfter": rect_after.map(|r| json!({"x": r.0, "y": r.1, "w": r.2, "h": r.3})),
                        "oldCenter": {"x": old_center.0, "y": old_center.1},
                        "newPoint": {"x": point.0, "y": point.1},
                        "landedDx": landed_dx, "landedDy": landed_dy,
                        "elementDx": el_dx, "snapshotIdBefore": sid_before, "snapshotIdAfter": sid_after,
                        "logicalCursor": {"x": logical.x, "y": logical.y}, "logicalErrPx": logical_err,
                        "realCursor": {"x": real_cursor.0, "y": real_cursor.1}, "realCursorMoved": real_cursor_moved,
                        "elapsedMs": o.elapsed_ms,
                    });
                }
                Err(err) => {
                    detail5 = format!("移动窗口后旧 ref 直接 Move 失败：{} {}", err.event_code(), err);
                    data5 = json!({"errorCode": err.event_code(), "message": err.to_string(), "moved": moved});
                }
            }
        } else {
            detail5 = "读取窗口矩形失败".into();
        }
        if ok5 {
            ctx.pass("5.move_window_100", detail5, data5);
        } else {
            ctx.fail("5.move_window_100", detail5, data5);
        }
    }

    /* --------------------------- 6. 后台语义：可见时 UIA 滚动 + 最小化后 --------------------------- */
    let mut bg_scroll_visible_ok = false;
    let mut minimized_ok = false;
    let mut bg_detail = String::new();
    let mut bg_data = Map::new();
    let mut scroll_target = cfg
        .pick_scroll
        .and_then(|f| f(&last_elements))
        .or_else(|| (cfg.pick_input)(&last_elements))
        .or_else(|| last_elements.iter().find(|e| usable(e)).cloned());

    let mut skip_min_reason: Option<String> = None;
    match session.attach(pid, Some(hwnd), true) {
        Err(err) => {
            if cfg.readonly {
                skip_min_reason = Some(format!("只读场景无法切后台绑定（窗口可能已被宿主隐藏/替换）：{err}"));
            } else {
                bg_detail = format!("切换到后台绑定失败：{err}");
            }
        }
        Ok(()) => {
            /* 6a. 可见状态后台滚动（UIA ScrollPattern 优先） */
            if let (Some((dx, dy)), Some(target)) = (cfg.bg_scroll, scroll_target.clone()) {
                let sig_before = ctx.step(&mut session, Action::Observe, observe_opts(800), 60);
                let before_fp = sig_before.as_ref().ok().map(|o| layout_signature(o));
                let before_png = sig_before
                    .as_ref()
                    .ok()
                    .and_then(|o| o.screenshot.clone());
                last_elements = sig_before.as_ref().map(|o| o.elements.clone()).unwrap_or(last_elements);
                // 重新用挑选器挑滚动目标（快照可能已滚动命名空间，旧 id 会失效）。
                scroll_target = cfg
                    .pick_scroll
                    .and_then(|f| f(&last_elements))
                    .or_else(|| (cfg.pick_input)(&last_elements))
                    .or_else(|| last_elements.iter().find(|e| usable(e)).cloned())
                    .or_else(|| scroll_target.clone());
                ctx.note_fg("bg_scroll_before");
                let target_id = scroll_target.as_ref().map(|t| t.id.clone()).unwrap_or_default();
                let scroll_res = ctx.step(
                    &mut session,
                    Action::Scroll {
                        target: Some(Target::ElementRef { ref_id: target_id }),
                        dx,
                        dy,
                    },
                    default_opts(),
                    45,
                );
                ctx.note_fg("bg_scroll_after");
                let scroll_record = match &scroll_res {
                    Ok(o) => json!({"ok": true, "method": o.method, "mode": o.mode, "changed": o.changed, "elapsedMs": o.elapsed_ms}),
                    Err(err) => json!({"ok": false, "code": err.event_code(), "message": err.to_string()}),
                };
                let sig_after = ctx.step(&mut session, Action::Observe, observe_opts(800), 60);
                if let Ok(o) = &sig_after {
                    last_elements = o.elements.clone();
                }
                let after_fp = sig_after.as_ref().ok().map(|o| layout_signature(o));
                let after_png = sig_after.as_ref().ok().and_then(|o| o.screenshot.clone());
                let moved = before_fp.is_some() && after_fp.is_some() && before_fp != after_fp;
                let png_changed = before_png.is_some() && after_png.is_some() && before_png != after_png;
                let method = scroll_res.as_ref().map(|o| o.method).unwrap_or("error");
                // 滚回原处，避免影响后面的可见性/截图检查（重新挑目标，防命名空间滚动后旧 id 失效）。
                let back_id = cfg
                    .pick_scroll
                    .and_then(|f| f(&last_elements))
                    .or_else(|| (cfg.pick_input)(&last_elements))
                    .or_else(|| last_elements.iter().find(|e| usable(e)).cloned())
                    .or_else(|| scroll_target.clone())
                    .map(|t| t.id.clone())
                    .unwrap_or_default();
                let back_res = ctx.step(
                    &mut session,
                    Action::Scroll {
                        target: Some(Target::ElementRef { ref_id: back_id }),
                        dx: -dx,
                        dy: -dy,
                    },
                    default_opts(),
                    45,
                );
                let _ = ctx.step(&mut session, Action::Observe, observe_opts(800), 60);
                if let Ok(o) = &scroll_res {
                    last_elements = o.elements.clone();
                }
                // method=="uia" 只在 percent 真变化（或 percent 不可用）时返回；PostMessage 回退
                // 只认布局真变化（截图会受光标闪烁影响，不能单独当滚动证据）。
                // 规格 约定：「后台 scroll 可用，或返回明确不支持原因」——明确
                // BACKGROUND_UNSUPPORTED 也算通过（不把假成功当生效）。
                let scroll_explicit_unsupported = scroll_record.get("code").and_then(|v| v.as_str()) == Some("BACKGROUND_UNSUPPORTED");
                // PostMessage 滚动：布局节点可能不变（文档文本类），但真实画面像素必须变了才认。
                bg_scroll_visible_ok = (scroll_res.is_ok() && (method == "uia" || moved || (method == "postmessage" && png_changed))) || scroll_explicit_unsupported;
                bg_data.insert(
                    "bgScrollVisible".into(),
                    json!({
                        "scroll": scroll_record,
                        "layoutChanged": moved,
                        "pngChanged": png_changed,
                        "method": method,
                        "explicitUnsupported": scroll_explicit_unsupported,
                        "scrollBack": back_res.as_ref().map(|o| json!({"ok": true, "method": o.method})).unwrap_or_else(|e| json!({"ok": false, "code": e.event_code()})),
                        "effective": bg_scroll_visible_ok,
                    }),
                );
            } else {
                bg_data.insert("bgScrollVisible".into(), json!({"skipped": true, "reason": "cfg.bg_scroll 未配置或找不到滚动目标"}));
            }

            /* 6b. 最小化：Observe / 轻量步仍返回，后台动作不还原窗口、不抢前台、不动光标 */
            let fg_before_min = fg_hwnd();
            show_minimize(hwnd);
            std::thread::sleep(Duration::from_millis(350));
            let iconic_after_min = is_iconic(hwnd_from_u64(hwnd));
            let min_obs = ctx.step(&mut session, Action::Observe, observe_opts(800), 60);
            let min_nodes = min_obs.as_ref().map(|o| o.elements.len()).unwrap_or(0);
            let min_obs_ok = min_obs.is_ok() && session.is_minimized();
            let min_light = ctx.step(&mut session, Action::Wait { ms: 0 }, default_opts(), 30);
            let min_light_ok = min_light.is_ok();
            let min_snapshot = json!({
                "iconic": iconic_after_min,
                "observeOk": min_obs.is_ok(),
                "observeNodes": min_nodes,
                "observeVerified": min_obs.as_ref().ok().map(|o| o.verified),
                "observeScreenshot": min_obs.as_ref().ok().map(|o| o.screenshot.is_some()),
                "observeError": min_obs.as_ref().err().map(|e| format!("{}: {}", e.event_code(), e)),
                "lightOk": min_light_ok,
                "lightVerified": min_light.as_ref().ok().map(|o| o.verified),
                "lightError": min_light.as_ref().err().map(|e| format!("{}: {}", e.event_code(), e)),
                "sessionIsMinimized": session.is_minimized(),
            });
            bg_data.insert("minimizedObserve".into(), min_snapshot);

            let fg_at_bg_start = fg_hwnd();
            let cursor_at_bg_start = cursor_pos();
            let mut bg_ops = Vec::new();

            if cfg.bg_click {
                if let Some(pick_btn) = cfg.pick_button {
                    if let Some(btn) = pick_btn(&last_elements) {
                        let fg_before_op = fg_hwnd();
                        let cursor_before_op = cursor_pos();
                        let r = ctx.step(
                            &mut session,
                            Action::Click {
                                target: Target::ElementRef { ref_id: btn.id.clone() },
                                button: MouseButton::Left,
                            },
                            default_opts(),
                            45,
                        );
                        std::thread::sleep(Duration::from_millis(180));
                        let iconic = is_iconic(hwnd_from_u64(hwnd));
                        let fg = fg_hwnd();
                        let cursor = cursor_pos();
                        bg_ops.push(json!({
                            "op": "click", "element": btn.name,
                            "result": match &r { Ok(o) => json!({"ok": true, "method": o.method, "changed": o.changed, "mode": o.mode}), Err(e) => json!({"ok": false, "code": e.event_code(), "message": e.to_string()}) },
                            "iconicAfter": iconic, "foregroundUnchanged": fg == fg_before_op, "foregroundAfter": format!("{fg:#x}"), "foregroundBeforeOp": format!("{fg_before_op:#x}"), "cursorUnchanged": cursor == cursor_before_op,
                        }));
                        if let Ok(o) = &r { last_elements = o.elements.clone(); }
                    } else {
                        bg_ops.push(json!({"op": "click", "skipped": true, "reason": "找不到安全按钮"}));
                    }
                } else if let Some(target_click) = (cfg.pick_input)(&last_elements) {
                    // 没有按钮：对文档体做后台 PostMessage 点击（多半无可见变化，如实记录）。
                    let fg_before_op = fg_hwnd();
                    let cursor_before_op = cursor_pos();
                    let r = ctx.step(
                        &mut session,
                        Action::Click {
                            target: Target::ElementRef { ref_id: target_click.id.clone() },
                            button: MouseButton::Left,
                        },
                        default_opts(),
                        45,
                    );
                    std::thread::sleep(Duration::from_millis(180));
                    let iconic = is_iconic(hwnd_from_u64(hwnd));
                    let fg = fg_hwnd();
                    let cursor = cursor_pos();
                    bg_ops.push(json!({
                        "op": "click", "element": target_click.name.chars().take(24).collect::<String>(),
                        "result": match &r { Ok(o) => json!({"ok": true, "method": o.method, "changed": o.changed, "mode": o.mode}), Err(e) => json!({"ok": false, "code": e.event_code(), "message": e.to_string()}) },
                        "iconicAfter": iconic, "foregroundUnchanged": fg == fg_before_op, "foregroundAfter": format!("{fg:#x}"), "foregroundBeforeOp": format!("{fg_before_op:#x}"), "cursorUnchanged": cursor == cursor_before_op,
                    }));
                    if let Ok(o) = &r { last_elements = o.elements.clone(); }
                }
            }
            if let Some(text) = cfg.bg_type {
                let fg_before_op = fg_hwnd();
                let cursor_before_op = cursor_pos();
                let r = ctx.step(&mut session, Action::Type { text: text.to_string() }, default_opts(), 45);
                std::thread::sleep(Duration::from_millis(200));
                let iconic = is_iconic(hwnd_from_u64(hwnd));
                let fg = fg_hwnd();
                let cursor = cursor_pos();
                bg_ops.push(json!({
                    "op": "type",
                    "result": match &r { Ok(o) => json!({"ok": true, "method": o.method, "changed": o.changed, "mode": o.mode}), Err(e) => json!({"ok": false, "code": e.event_code(), "message": e.to_string()}) },
                    "iconicAfter": iconic, "foregroundUnchanged": fg == fg_before_op, "foregroundAfter": format!("{fg:#x}"), "foregroundBeforeOp": format!("{fg_before_op:#x}"), "cursorUnchanged": cursor == cursor_before_op,
                }));
                if let Ok(o) = &r { last_elements = o.elements.clone(); }
            }
            if let Some(keys) = cfg.bg_key {
                let fg_before_op = fg_hwnd();
                let cursor_before_op = cursor_pos();
                let r = ctx.step(&mut session, Action::Key { keys: keys.to_string() }, default_opts(), 45);
                std::thread::sleep(Duration::from_millis(150));
                let iconic = is_iconic(hwnd_from_u64(hwnd));
                let fg = fg_hwnd();
                let cursor = cursor_pos();
                bg_ops.push(json!({
                    "op": "key",
                    "result": match &r { Ok(o) => json!({"ok": true, "method": o.method, "changed": o.changed, "mode": o.mode}), Err(e) => json!({"ok": false, "code": e.event_code(), "message": e.to_string()}) },
                    "iconicAfter": iconic, "foregroundUnchanged": fg == fg_before_op, "foregroundAfter": format!("{fg:#x}"), "foregroundBeforeOp": format!("{fg_before_op:#x}"), "cursorUnchanged": cursor == cursor_before_op,
                }));
                if let Ok(o) = &r { last_elements = o.elements.clone(); }
            }
            if let (Some((dx, dy)), Some(target)) = (cfg.bg_scroll, scroll_target.clone()) {
                // 最小化下这条滚动走 PostMessage 回退（UIA 坐标点取元素会命中别的窗口，native 层已显式跳过）。
                // 重新从会话当前缓存挑目标：最小化/滚动后命名空间可能已滚动，旧 ref 会 STALE。
                let fresh_bg_els = session.current_elements().to_vec();
                let bg_scroll_el = cfg
                    .pick_scroll
                    .and_then(|f| f(&fresh_bg_els))
                    .or_else(|| (cfg.pick_input)(&fresh_bg_els))
                    .or_else(|| fresh_bg_els.iter().find(|e| usable(e)).cloned())
                    .or_else(|| Some(target.clone()));
                let bg_scroll_id = bg_scroll_el.as_ref().map(|e| e.id.clone()).unwrap_or_default();
                let fg_before_op = fg_hwnd();
                let cursor_before_op = cursor_pos();
                let r = ctx.step(
                    &mut session,
                    Action::Scroll {
                        target: Some(Target::ElementRef { ref_id: bg_scroll_id }),
                        dx,
                        dy,
                    },
                    default_opts(),
                    45,
                );
                std::thread::sleep(Duration::from_millis(150));
                let iconic = is_iconic(hwnd_from_u64(hwnd));
                let fg = fg_hwnd();
                let cursor = cursor_pos();
                bg_ops.push(json!({
                    "op": "scroll",
                    "result": match &r { Ok(o) => json!({"ok": true, "method": o.method, "changed": o.changed, "mode": o.mode}), Err(e) => json!({"ok": false, "code": e.event_code(), "message": e.to_string()}) },
                    "iconicAfter": iconic, "foregroundUnchanged": fg == fg_before_op, "foregroundAfter": format!("{fg:#x}"), "foregroundBeforeOp": format!("{fg_before_op:#x}"), "cursorUnchanged": cursor == cursor_before_op,
                }));
                if let Ok(o) = &r { last_elements = o.elements.clone(); }
            }

            let iconic_still = is_iconic(hwnd_from_u64(hwnd));
            let fg_same = fg_hwnd() == fg_at_bg_start;
            let hwnd_hex = format!("{hwnd:#x}");
            // 后台操作的硬约束：目标必须仍然最小化、前台从未变成目标窗口、真实光标没动。
            // 注意：桌面上可能有第三方窗口（如 prism-cu-overlay）同步抢焦点——那不算本后端违规，
            // 逐项 `foregroundUnchanged` 仅记录是否被外部干扰。
            // 硬约束：目标必须保持最小化、未被还原/抢成前台。
            // 真实光标位移单独记为 cursor_all_unchanged：测试期间用户可能在动鼠标
            // （外部干扰），不能让外部操作把后端判成违规；后端自身后台路径不调用 SetCursorPos。
            let cursor_all_unchanged = bg_ops.iter().all(|op| {
                op.get("cursorUnchanged").and_then(|v| v.as_bool()).unwrap_or(true)
            });
            let no_restore_violation = bg_ops.iter().all(|op| {
                let iconic = op.get("iconicAfter").and_then(|v| v.as_bool()).unwrap_or(true);
                let not_target = op
                    .get("foregroundAfter")
                    .and_then(|v| v.as_str())
                    .map(|s| s != hwnd_hex)
                    .unwrap_or(true);
                iconic && not_target
            });
            let fg_all_same = bg_ops.iter().all(|op| {
                op.get("foregroundUnchanged").and_then(|v| v.as_bool()).unwrap_or(true)
            });
            let ops_ok_or_explicit = bg_ops.iter().all(|op| {
                if op.get("skipped").is_some() {
                    return true;
                }
                let ok = op.pointer("/result/ok").and_then(|v| v.as_bool()).unwrap_or(false);
                let code = op.pointer("/result/code").and_then(|v| v.as_str()).unwrap_or("");
                ok || code == "BACKGROUND_UNSUPPORTED"
            });

            /* 恢复窗口：验证坐标还原与后台 Type 读回 */
            show_restore(hwnd);
            let _fg_restore = bring_to_foreground(hwnd);
            std::thread::sleep(Duration::from_millis(450));
            let restored_obs = ctx.step(&mut session, Action::Observe, observe_opts(800), 60);
            let restored_ok = restored_obs.is_ok() && !is_iconic(hwnd_from_u64(hwnd));
            let mut bg_text_seen = Value::Null;
            let mut bg_visible_seen = Value::Null;
            let mut bg_click_effect = Value::Null;
            if let Ok(o) = &restored_obs {
                last_elements = o.elements.clone();
                if let Some(expected) = cfg.bg_verify_text {
                    let seen = o.elements.iter().any(|e| {
                        e.name.contains(expected)
                            || e.value.as_deref().map(|v| v.contains(expected)).unwrap_or(false)
                    });
                    bg_text_seen = json!(seen);
                }
                if let Some(expected) = cfg.expect_visible_text {
                    let seen = o.elements.iter().any(|e| {
                        e.name.contains(expected)
                            || e.value.as_deref().map(|v| v.contains(expected)).unwrap_or(false)
                    });
                    bg_visible_seen = json!(seen);
                }
                if let Some(expected) = cfg.bg_click_expect_text {
                    let seen = o.elements.iter().any(|e| {
                        e.name.contains(expected)
                            || e.value.as_deref().map(|v| v.contains(expected)).unwrap_or(false)
                    });
                    bg_click_effect = json!({"expect": expected, "seen": seen});
                }
                let _ = session.attach(pid, Some(hwnd), false);
            } else {
                let _ = session.attach(pid, Some(hwnd), false);
            }
            let _ = _fg_restore;

            // 写后校验口径：后台输入若明确返回 BACKGROUND_UNSUPPORTED（未送达/读不回），
            // 不再要求还原后读回写入文本；只有返回 ok 才必须读回。绝不允许「ok 但读回 false」。
            let bg_type_explicit_unsupported = bg_ops.iter().any(|op| {
                op.get("op").and_then(|v| v.as_str()) == Some("type")
                    && op.pointer("/result/code").and_then(|v| v.as_str()) == Some("BACKGROUND_UNSUPPORTED")
            });
            let bg_type_ok = bg_ops.iter().any(|op| {
                op.get("op").and_then(|v| v.as_str()) == Some("type")
                    && op.pointer("/result/ok").and_then(|v| v.as_bool()).unwrap_or(false)
            });
            let bg_text_ok = bg_text_seen.is_null()
                || bg_text_seen == json!(true)
                || (bg_type_explicit_unsupported && !bg_type_ok);
            minimized_ok = min_obs_ok
                && min_light_ok
                && iconic_still
                && iconic_after_min
                && no_restore_violation
                && ops_ok_or_explicit
                && restored_ok
                && bg_text_ok;
            bg_detail = format!(
                "可见时后台滚动通过={bg_scroll_visible_ok}；最小化后 Observe={}（nodes={min_nodes}）轻量步={min_light_ok}；后台动作 {} 项：仍最小化={iconic_still} 未还原/未抢前台={no_restore_violation}（最小化后全局前台变化仅记录：{fg_same}；真实光标未动仅记录：{cursor_all_unchanged}）全部 Ok 或明确 BACKGROUND_UNSUPPORTED={ops_ok_or_explicit}；还原后 Observe={restored_ok} 后台输入读回={bg_text_seen}（type 明确不支持={bg_type_explicit_unsupported}，读回判定={bg_text_ok}）",
                min_obs_ok, bg_ops.len()
            );
            bg_data.insert("minimizedIconic".into(), json!(iconic_after_min));
            bg_data.insert("bgOps".into(), Value::Array(bg_ops));
            bg_data.insert("iconicStillAfterOps".into(), json!(iconic_still));
            bg_data.insert("foregroundSameDuringBg".into(), json!(fg_same));
            bg_data.insert("foregroundAtBgStart".into(), json!(format!("{fg_at_bg_start:#x}")));
            bg_data.insert("foregroundAfterBgOps".into(), json!(format!("{:#x}", fg_hwnd())));
            bg_data.insert("noRestoreViolation".into(), json!(no_restore_violation));
            bg_data.insert("cursorAllUnchanged".into(), json!(cursor_all_unchanged));
            bg_data.insert("perOpForegroundUnchanged".into(), json!(fg_all_same));
            bg_data.insert("opsOkOrExplicitUnsupported".into(), json!(ops_ok_or_explicit));
            bg_data.insert("restoredOk".into(), json!(restored_ok));
            bg_data.insert("bgTypeReadBack".into(), bg_text_seen);
            bg_data.insert("bgTypeExplicitUnsupported".into(), json!(bg_type_explicit_unsupported));
            bg_data.insert("bgTypeOk".into(), json!(bg_type_ok));
            bg_data.insert("expectVisibleAfterRestore".into(), bg_visible_seen);
            bg_data.insert("bgClickEffectAfterRestore".into(), bg_click_effect);
            bg_data.insert("foregroundBeforeMinimize".into(), json!(format!("{fg_before_min:#x}")));
        }
    }
    // 6a 作为独立检查（可见时 UIA 滚动的真值证据）。
    if cfg.bg_scroll.is_some() {
        let detail6a = format!(
            "可见状态后台滚动：通过={bg_scroll_visible_ok}（生效={}，明确不支持={}）",
            bg_data
                .get("bgScrollVisible")
                .and_then(|v| v.get("scroll"))
                .map(|sc| sc.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) && sc.get("code").and_then(|v| v.as_str()) != Some("BACKGROUND_UNSUPPORTED"))
                .unwrap_or(false),
            bg_data
                .get("bgScrollVisible")
                .and_then(|v| v.get("explicitUnsupported"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        );
        let data6a = bg_data
            .get("bgScrollVisible")
            .cloned()
            .unwrap_or(Value::Null);
        if bg_scroll_visible_ok {
            ctx.pass("6a.bg_scroll_visible", detail6a, data6a);
        } else {
            ctx.fail("6a.bg_scroll_visible", detail6a, data6a);
        }
    } else {
        ctx.skip("6a.bg_scroll_visible", "该场景未配置后台滚动");
    }
    if let Some(reason) = skip_min_reason {
        ctx.skip("6b.minimized_background", reason);
    } else if minimized_ok {
        ctx.pass("6b.minimized_background", bg_detail, Value::Object(bg_data));
    } else {
        ctx.fail("6b.minimized_background", bg_detail, Value::Object(bg_data));
    }
    // 若最小化测试改了后台模式，确保回到 pointer 绑定（上面 attach(false) 在 Ok 分支调用）。
    let _ = session.attach(pid, Some(hwnd), false);

    /* ---------------------------------------------- 8. 用户接管真值 */
    if cfg.readonly {
        ctx.skip("8.user_takeover", "只读场景：不移动真实光标模拟用户接管");
    } else {
        let fg = bring_to_foreground(hwnd);
        if !fg {
            ctx.fail("8.user_takeover", "未能把测试窗口带到前台", json!({}));
        } else {
            let cur = cursor_pos();
            let moved_to = (cur.0 + 30, cur.1);
            let mover = std::thread::spawn(move || {
                // 真实移动光标（相当于用户在动鼠标）；之后停手、停在原位不动。
                set_cursor(moved_to.0, moved_to.1);
                std::thread::sleep(Duration::from_millis(60));
                set_cursor(moved_to.0 + 1, moved_to.1);
            });
            std::thread::sleep(Duration::from_millis(80));
            let ev_start = ctx.all_events.len();
            let res = ctx.step(&mut session, Action::Wait { ms: 300 }, default_opts(), 30);
            let _ = mover.join();
            let events_slice = ctx.all_events[ev_start..].to_vec();
            let names: Vec<String> = events_slice
                .iter()
                .filter_map(|e| e.get("event").and_then(|v| v.as_str()).map(String::from))
                .collect();
            let yielded = events_slice.iter().find(|e| {
                e.get("event").and_then(|v| v.as_str()) == Some("step.yielded")
                    && e.get("reason").and_then(|v| v.as_str()) == Some("user-input")
            });
            let resumed = events_slice.iter().find(|e| {
                e.get("event").and_then(|v| v.as_str()) == Some("session.resume")
                    && e.get("by").and_then(|v| v.as_str()) == Some("auto")
            });
            let order_ok = sequence_contains(&names, &["step.begin", "step.yielded", "session.resume", "step.applied"]);
            let ok8 = res.is_ok() && yielded.is_some() && resumed.is_some() && order_ok;
            let detail8 = format!(
                "真实光标移动 30px 后 run_action(Wait{{300}})：ok={} 事件序列={:?} yielded={} resume(auto)={}",
                res.is_ok(), names, yielded.is_some(), resumed.is_some()
            );
            let data8 = json!({
                "cursor": {"x": cur.0, "y": cur.1},
                "movedTo": {"x": moved_to.0, "y": moved_to.1},
                "stepOk": res.is_ok(),
                "stepError": res.as_ref().err().map(|e| format!("{}: {}", e.event_code(), e)),
                "events": names,
                "yieldedUserInput": yielded.is_some(),
                "sessionResumeAuto": resumed.is_some(),
                "orderOk": order_ok,
                "elapsedMs": res.as_ref().ok().map(|o| o.elapsed_ms),
            });
            if ok8 {
                ctx.pass("8.user_takeover", detail8, data8);
            } else {
                ctx.fail("8.user_takeover", detail8, data8);
            }
        }
    }

    /* ----------------------------------------------- 9. 两下 Esc 冻结 */
    if cfg.readonly {
        ctx.skip("9.esc_freeze", "只读场景：不注入键盘 Esc（由其他场景验证）");
    } else {
        prism_cu::native::start_esc_watcher();
        let fg = bring_to_foreground(hwnd);
        let mut ok9 = false;
        let mut detail9 = String::new();
        let mut data9 = json!({});
        if !fg {
            detail9 = "未能把测试窗口带到前台，放弃注入 Esc（避免影响别的应用）".into();
        } else {
            events::drain_captured();
            let ev_start = ctx.all_events.len();
            press_escape_once();
            let frozen_after_first = events::is_frozen();
            press_escape_once();
            std::thread::sleep(Duration::from_millis(250));
            let frozen_after_second = events::is_frozen();
            ctx.drain_now();
            let ev_one = ctx.all_events[ev_start..].to_vec();
            let warn = ev_one.iter().find(|e| {
                e.get("event").and_then(|v| v.as_str()) == Some("esc.warn")
                    && e.get("press").and_then(|v| v.as_u64()) == Some(1)
            });
            let end_ev = ev_one.iter().find(|e| {
                e.get("event").and_then(|v| v.as_str()) == Some("session.end")
                    && e.get("reason").and_then(|v| v.as_str()) == Some("esc")
                    && e.get("immediate").and_then(|v| v.as_bool()) == Some(true)
            });
            let order_first = ev_one
                .iter()
                .position(|e| e.get("event").and_then(|v| v.as_str()) == Some("esc.warn"))
                .zip(
                    ev_one
                        .iter()
                        .position(|e| e.get("event").and_then(|v| v.as_str()) == Some("session.end")),
                )
                .map(|(w, e)| w < e)
                .unwrap_or(false);

            // 冻结后：run_action 必须 Err(YIELDED)，且不发新的 step.begin。
            let ev_frozen_start = ctx.all_events.len();
            let blocked = ctx.step(&mut session, Action::Wait { ms: 80 }, default_opts(), 30);
            let ev_frozen = ctx.all_events[ev_frozen_start..].to_vec();
            let no_step_begin = !ev_frozen
                .iter()
                .any(|e| e.get("event").and_then(|v| v.as_str()) == Some("step.begin"));
            let blocked_yielded = matches!(&blocked, Err(err) if err.event_code() == "YIELDED");
            let failed_event = ev_frozen.iter().any(|e| {
                e.get("event").and_then(|v| v.as_str()) == Some("step.failed")
                    && e.get("code").and_then(|v| v.as_str()) == Some("YIELDED")
            });

            // 确认恢复 → 下一步成功。
            let ev_resume_start = ctx.all_events.len();
            let resumed = events::confirm_resume("user-confirm");
            let frozen_after_confirm = events::is_frozen();
            let next = ctx.step(&mut session, Action::Wait { ms: 0 }, default_opts(), 30);
            let ev_resume = ctx.all_events[ev_resume_start..].to_vec();
            let resume_event = ev_resume.iter().any(|e| {
                e.get("event").and_then(|v| v.as_str()) == Some("session.resume")
                    && e.get("by").and_then(|v| v.as_str()) == Some("user-confirm")
            });
            let next_ok = next.is_ok();
            ok9 = !frozen_after_first
                && frozen_after_second
                && warn.is_some()
                && end_ev.is_some()
                && order_first
                && blocked_yielded
                && no_step_begin
                && failed_event
                && resumed
                && !frozen_after_confirm
                && resume_event
                && next_ok;
            detail9 = format!(
                "首下后冻结={frozen_after_first}(应 false) 次下后冻结={frozen_after_second} esc.warn={} session.end(esc,immediate)={} 顺序={order_first}；冻结期动作 Err(YIELDED)={blocked_yielded} 无新 step.begin={no_step_begin} step.failed(YIELDED)={failed_event}；confirm_resume={resumed} 恢复后冻结={frozen_after_confirm} session.resume(by=user-confirm)={resume_event} 下一步成功={next_ok}",
                warn.is_some(), end_ev.is_some()
            );
            data9 = json!({
                "frozenAfterFirst": frozen_after_first, "frozenAfterSecond": frozen_after_second,
                "escWarn": warn, "sessionEnd": end_ev, "orderOk": order_first,
                "blockedError": blocked.as_ref().err().map(|e| format!("{}: {}", e.event_code(), e)),
                "noStepBeginWhileFrozen": no_step_begin, "failedEventYIELDED": failed_event,
                "confirmResume": resumed, "frozenAfterConfirm": frozen_after_confirm,
                "resumeEvent": resume_event, "nextStepOk": next_ok,
                "nextStepError": next.as_ref().err().map(|e| format!("{}: {}", e.event_code(), e)),
            });
        }
        if ok9 {
            ctx.pass("9.esc_freeze", detail9, data9);
        } else {
            ctx.fail("9.esc_freeze", detail9, data9);
        }
    }

    /* --------------------------------------- 10. 事件序列/隐私（ 红线） */
    {
        let all = ctx.all_events.clone();
        let mut names: Map<String, Value> = Map::new();
        for ev in &all {
            if let Some(name) = ev.get("event").and_then(|v| v.as_str()) {
                let count = names.get(name).and_then(|v| v.as_u64()).unwrap_or(0) + 1;
                names.insert(name.to_string(), json!(count));
            }
        }
        let mut secrets: Vec<String> = Vec::new();
        if let Some(w) = &cfg.write {
            secrets.push(w.text.to_string());
        }
        if let Some(t) = cfg.bg_type {
            secrets.push(t.to_string());
        }
        let mut leaked: Vec<String> = Vec::new();
        let mut long_values = 0usize;
        let mut screenshot_keys = 0usize;
        for ev in &all {
            let text = serde_json::to_string(ev).unwrap_or_default();
            for secret in &secrets {
                if !secret.is_empty() && text.contains(secret.as_str()) {
                    leaked.push(format!("secret `{}` in {}", secret.chars().take(12).collect::<String>(), ev.get("event").and_then(|v| v.as_str()).unwrap_or("?")));
                }
            }
            // 只把「真正带截图数据」当红线：top-level screenshot 字段或 PNG base64；
            // kind="screenshot" / method="screenshot" 是合法动作名，不算泄漏。
            if text.contains("iVBOR") || ev.get("screenshot").is_some() {
                screenshot_keys += 1;
            }
            fn walk_long(v: &Value, count: &mut usize) {
                match v {
                    Value::String(s) => {
                        if s.len() > 160 {
                            *count += 1;
                        }
                    }
                    Value::Array(arr) => arr.iter().for_each(|x| walk_long(x, count)),
                    Value::Object(map) => map.values().for_each(|x| walk_long(x, count)),
                    _ => {}
                }
            }
            walk_long(ev, &mut long_values);
        }
        let has_begin = names.contains_key("step.begin");
        let has_applied = names.contains_key("step.applied");
        let ok10 = has_begin && has_applied && leaked.is_empty() && long_values == 0 && screenshot_keys == 0;
        let detail10 = format!(
            "事件 {} 条：{}；敏感文本泄漏={} 超长字符串(base64/正文)={} 截图数据泄漏={}",
            all.len(),
            Value::Object(names.clone()),
            leaked.len(),
            long_values,
            screenshot_keys
        );
        let data10 = json!({
            "total": all.len(), "counts": Value::Object(names), "leaked": leaked,
            "longStrings": long_values, "screenshotKeyHits": screenshot_keys,
            "secretsChecked": secrets.len(),
        });
        if ok10 {
            ctx.pass("10.events_privacy", detail10, data10);
        } else {
            ctx.fail("10.events_privacy", detail10, data10);
        }
    }

    /* --------------------------------------------------------- 收尾：还光标 */
    set_cursor(original_cursor.0, original_cursor.1);
    watch_disarm();
}

fn save_nodes(out_path: &str, scenario: &str, name: &str, elements: &[Element]) {
    let dir = Path::new(out_path)
        .parent()
        .unwrap_or(Path::new("."))
        .join("shots");
    let _ = std::fs::create_dir_all(&dir);
    let rows: Vec<Value> = elements
        .iter()
        .map(|e| {
            json!({
                "id": e.id, "index": e.index, "role": e.role,
                "name": e.name.chars().take(120).collect::<String>(),
                "hasValue": e.value.is_some(),
                "rect": {"x": e.x, "y": e.y, "w": e.w, "h": e.h},
                "focused": e.focused, "depth": e.depth,
            })
        })
        .collect();
    let _ = std::fs::write(
        dir.join(format!("e2e-{scenario}-{name}-nodes.json")),
        serde_json::to_string_pretty(&rows).unwrap_or_default(),
    );
}

/// 关掉同 pid 的多余顶层窗口（仅用于自己启动的隔离实例，如 Edge 的首次运行/翻译弹窗）。
fn close_extra_same_pid_windows(pid: u32, keep_hwnd: u64) -> Vec<Value> {
    let mut closed = Vec::new();
    for w in top_windows() {
        if w.pid == pid && w.hwnd != keep_hwnd && !is_iconic(hwnd_from_u64(w.hwnd)) {
            let h = hwnd_from_u64(w.hwnd);
            unsafe {
                let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            closed.push(json!({
                "hwnd": format!("{:#x}", w.hwnd),
                "title": w.title.chars().take(40).collect::<String>(),
                "class": w.class,
            }));
        }
    }
    closed
}

/// 第 7 项：截图直传口径（`prism-screenshot` 直接回传当前窗口 PNG，不做 OCR、不产出 ref、不发 element.fallback）。
/// 在写路径之后、后台输入（可能覆盖文档）之前调用。
fn run_ground_check(ctx: &mut Ctx, session: &mut Session, cfg: &ScnCfg) {
    if !cfg.ground {
        ctx.skip("7.ground_screenshot", "该场景不配置截图直传校验");
        return;
    }
    let ev_start = ctx.all_events.len();
    let res = ctx.step(session, Action::Screenshot, observe_opts(800), 120);
    let events_slice = ctx.all_events[ev_start..].to_vec();
    let fallback_events = events_slice
        .iter()
        .filter(|e| e.get("event").and_then(|v| v.as_str()) == Some("element.fallback"))
        .count();
    let screenshot_event = events_slice.iter().any(|e| {
        e.get("event").and_then(|v| v.as_str()) == Some("step.applied")
            && e.get("kind").and_then(|v| v.as_str()) == Some("screenshot")
    });
    let shot_leaks = events_slice
        .iter()
        .filter(|e| e.to_string().contains("iVBOR") || e.get("screenshot").is_some())
        .count();
    match res {
        Ok(out) => {
            let b64 = out.screenshot.clone().unwrap_or_default();
            let png_ok = b64.starts_with("iVBOR")
                && base64::engine::general_purpose::STANDARD
                    .decode(b64.as_bytes())
                    .map(|bytes| bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]))
                    .unwrap_or(false);
            let visual_refs = out.elements.iter().filter(|e| e.role == "visual").count();
            let ok7 = png_ok
                && out.width > 0
                && out.height > 0
                && fallback_events == 0
                && visual_refs == 0
                && shot_leaks == 0;
            let detail = format!(
                "via=screenshot（prism-screenshot 直传口径）：png={} {}x{} base64Chars={}；element.fallback={}；伪造的 visual ref={}；事件流带截图={}；step.applied(screenshot)={}",
                if png_ok { "OK" } else { "BAD" },
                out.width, out.height, b64.len(), fallback_events, visual_refs, shot_leaks, screenshot_event
            );
            let data = json!({
                "via": "screenshot", "pngOk": png_ok, "width": out.width, "height": out.height,
                "base64Chars": b64.len(), "fallbackEvents": fallback_events, "visualRefs": visual_refs,
                "eventsCarryScreenshot": shot_leaks, "screenshotEventPresent": screenshot_event,
                "elapsedMs": out.elapsed_ms, "snapshotId": out.snapshot_id,
            });
            if ok7 {
                ctx.pass("7.ground_screenshot", detail, data);
            } else {
                ctx.fail("7.ground_screenshot", detail, data);
            }
        }
        Err(err) => {
            let code = err.event_code();
            ctx.fail(
                "7.ground_screenshot",
                format!("截图直传抓图失败：{code} {err}"),
                json!({"code": code, "message": err.to_string()}),
            );
        }
    }
}

fn sample_nodes(nodes: &[Element]) -> Vec<Value> {
    nodes
        .iter()
        .take(10)
        .map(|e| json!({"id": e.id, "role": e.role, "name": e.name.chars().take(40).collect::<String>(), "rect": {"x": e.x, "y": e.y, "w": e.w, "h": e.h}}))
        .collect()
}

/// 布局签名：忽略光标/焦点之外的文本坐标集合，用来判断后台滚动是否真的改变了界面。
fn layout_signature(outcome: &prism_cu::StepOutcome) -> String {
    let mut parts: Vec<String> = outcome
        .elements
        .iter()
        .filter(|e| e.role != "visual")
        .map(|e| format!("{}|{}|{},{}", e.role, e.name.chars().take(24).collect::<String>(), e.x, e.y))
        .collect();
    parts.sort();
    parts.join(";")
}

fn sequence_contains(haystack: &[String], needle: &[&str]) -> bool {
    let mut idx = 0usize;
    for item in haystack {
        if idx < needle.len() && item == needle[idx] {
            idx += 1;
        }
    }
    idx == needle.len()
}

/* --------------------------------------------------------------- 应用启动 */

fn create_edge_page() -> Result<(), String> {
    // 页面本身要可滚（body 超出一屏）：Chromium 的 UIA ScrollPattern 挂在根文档上，
    // 内层 overflow 容器的 UIA 树会被拍平，实测对内层 div 发 Scroll 无效。
    let mut body = String::new();
    for i in 1..=110 {
        body.push_str(&format!("<p class=\"line\">SCROLL-AREA-LINE-{i:03}</p>\n"));
    }
    let html = format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Prism E2E</title>
<style>
  body {{ margin: 0; padding: 24px; font-family: "Segoe UI", Arial, sans-serif; background: #fff; color: #111; }}
  #ocr-target {{ font-size: 48px; line-height: 64px; font-weight: 700; color: #111; cursor: pointer; margin: 16px 0; }}
  #q {{ font-size: 22px; width: 520px; height: 44px; padding: 4px 8px; margin: 8px 0 16px 0; }}
  #go {{ font-size: 22px; padding: 10px 22px; margin-left: 12px; }}
  #state {{ font-size: 22px; margin: 12px 0; }}
  .line {{ font-size: 22px; line-height: 34px; margin: 0; }}
</style>
</head>
<body>
  <h1 style="font-size:28px">Prism E2E Page</h1>
  <div id="ocr-target" onclick="document.getElementById('log').textContent='OCR-CLICK-OK'">PRISM-OCR-TARGET-7749</div>
  <div id="log" style="font-size:22px;color:#0a6">OCR-CLICK-IDLE</div>
  <input id="q" type="text" placeholder="type here" />
  <button id="go" onclick="window.__n=(window.__n||0)+1;document.getElementById('state').textContent='STATE-CLICK-'+window.__n">RUN-E2E</button>
  <div id="state" style="font-size:22px;margin:10px 0;color:#a30">STATE-INITIAL</div>
  <p class="line">SCROLL-AREA-BEGIN</p>
{body}
</body>
</html>"#
    );
    let temp_dir = e2e_temp_dir();
    let page = edge_page_path();
    std::fs::create_dir_all(&temp_dir).map_err(|e| format!("创建 {} 失败：{e}", temp_dir.display()))?;
    std::fs::write(&page, html).map_err(|e| format!("写入 {} 失败：{e}", page.display()))?;
    let _ = std::fs::create_dir_all(edge_profile_dir());
    Ok(())
}

fn create_wps_doc() -> Result<(), String> {
    let temp_dir = e2e_temp_dir();
    std::fs::create_dir_all(&temp_dir).map_err(|e| format!("创建 {} 失败：{e}", temp_dir.display()))?;
    const DOCX: &[u8] = include_bytes!("../../tests/fixtures/prism-e2e.docx");
    let doc = wps_doc_path();
    std::fs::write(&doc, DOCX).map_err(|e| format!("写入 {} 失败：{e}", doc.display()))?;
    Ok(())
}

/// 清理：优雅关闭窗口；若弹保存确认，用 UIA 点「不保存/否/No」；最后才 taskkill 我们自己启动的 pid。
fn close_app_window(
    handle: &tokio::runtime::Handle,
    hwnd: u64,
    pid: u32,
    kill_pid: Option<u32>,
    log: &mut Vec<String>,
) {
    let h = hwnd_from_u64(hwnd);
    if unsafe { IsWindow(Some(h)).as_bool() } {
        unsafe {
            let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        let mut closed = false;
        for _ in 0..25 {
            std::thread::sleep(Duration::from_millis(100));
            if !unsafe { IsWindow(Some(h)).as_bool() } {
                closed = true;
                break;
            }
        }
        if closed {
            log.push("WM_CLOSE 已关闭测试窗口".into());
        } else {
            log.push("WM_CLOSE 后窗口仍在（可能弹保存确认），尝试点「不保存/否」".into());
            // 同进程的顶层可见对话框（经典 #32770）+ 主窗口（Win11 记事本内嵌 ContentDialog）。
            let mut candidates: Vec<u64> = Vec::new();
            for w in top_windows() {
                if w.pid == pid && w.hwnd != hwnd && !is_iconic(hwnd_from_u64(w.hwnd)) {
                    candidates.push(w.hwnd);
                }
            }
            candidates.push(hwnd);
            for cand in candidates {
                let Ok(desk) = NativeDesktop::new() else { continue };
                let mut s = Session::new(Box::new(desk));
                if s.attach(pid, Some(cand), false).is_err() {
                    continue;
                }
                let obs = handle.block_on(s.run_action(Action::Observe, observe_opts(600)));
                let Ok(obs) = obs else { continue };
                let negative = obs.elements.iter().find(|e| {
                    if e.role != "button" {
                        return false;
                    }
                    let n = e.name.to_lowercase();
                    n.contains("不保存") || n.contains("don't save") || n.contains("dont save") || n == "否" || n == "no" || n == "no (&n)"
                });
                if let Some(btn) = negative {
                    let id = btn.id.clone();
                    let r = handle.block_on(s.run_action(
                        Action::Click { target: Target::ElementRef { ref_id: id }, button: MouseButton::Left },
                        default_opts(),
                    ));
                    log.push(format!("点「{}」→ {}", btn.name, if r.is_ok() { "ok" } else { "failed" }));
                    std::thread::sleep(Duration::from_millis(400));
                    break;
                }
            }
            for _ in 0..15 {
                std::thread::sleep(Duration::from_millis(100));
                if !unsafe { IsWindow(Some(h)).as_bool() } {
                    closed = true;
                    break;
                }
            }
            if closed {
                log.push("保存确认处理后窗口已关闭".into());
            } else {
                log.push("保存确认未能关闭窗口".into());
            }
        }
    } else {
        log.push("窗口已不存在".into());
    }
    if let Some(pid) = kill_pid {
        if pid != 0 {
            taskkill_pid(pid);
            log.push(format!("已尽力 taskkill 自己启动/新建的进程 pid={pid}"));
        }
    }
}

fn launch_child(exe: &Path, args: &[String]) -> Result<Child, String> {
    let mut cmd = Command::new(exe);
    cmd.args(args);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    cmd.spawn().map_err(|e| format!("启动 {} 失败：{e}", exe.display()))
}

/* --------------------------------------------------------------- 场景实现 */

fn scenario_notepad(handle: &tokio::runtime::Handle, out_path: &str) -> ScenarioReport {
    let mut ctx = Ctx::new(handle.clone(), "notepad", out_path);
    ctx.arm("launch", 30);
    // 带自建临时文件参数启动，避免记事本恢复用户上次会话而碰到已有文档。
    // 预填 150 行让文档可滚动，用于验证 UIA ScrollPattern 与后台语义。
    let _ = std::fs::create_dir_all(e2e_temp_dir());
    let note_file = e2e_temp_dir().join("prism-note-e2e.txt");
    let mut note_body = String::new();
    for i in 1..=150 {
        note_body.push_str(&format!("PRISM-NOTE-LINE-{i:03}\r\n"));
    }
    let _ = std::fs::write(&note_file, note_body);
    let before = all_top_hwnds();
    let mut child = match launch_child(&notepad_exe(), &[note_file.to_string_lossy().into_owned()]) {
        Ok(c) => c,
        Err(err) => {
            ctx.fail("0.launch", err, Value::Null);
            return ctx.finish(false, None);
        }
    };
    let child_pid = child.id();
    watchdog_track_pid(child_pid);
    let win = wait_new_window(
        &before,
        |w| w.title.contains("prism-note-e2e") && w.pid != 0,
        Duration::from_secs(12),
    );
    let Some(win) = win else {
        let _ = Command::new("taskkill").args(["/PID", &child_pid.to_string(), "/T", "/F"]).output();
        ctx.fail(
            "0.launch",
            format!("启动记事本后 12s 内没找到新的记事本窗口（child pid={child_pid}）"),
            Value::Null,
        );
        return ctx.finish(false, None);
    };
    watchdog_track_hwnd(win.hwnd);
    ctx.pass(
        "0.launch",
        format!("记事本窗口 pid={} hwnd={:#x} title={:?} class={:?}", win.pid, win.hwnd, win.title, win.class),
        json!({
            "pid": win.pid, "childPid": child_pid, "hwnd": format!("{:#x}", win.hwnd),
            "title": win.title, "class": win.class,
        }),
    );

    let cfg = ScnCfg {
        name: "notepad",
        stable_ref_secondary: false,
        readonly: false,
        invalid_click: false,
        close_extra_windows: false,
        bg_click_expect_text: None,
        pick_input: pick_input,
        pick_secondary: pick_secondary,
        pick_button: None,
        pick_scroll: Some(pick_input),
        write: Some(WriteCfg {
            text: OCR_QUERY,
            // 不清空 150 行基线文档：在光标（文档开头）处插入文本，保留可滚内容。
            select_all_first: false,
            home_first: true,
            expect_after_click: None,
        }),
        // 截图直传（ 口径）由 Edge/WPS 场景验证；记事本场景不重复校验（skip 会写明）。
        ground: false,
        // 150 行长文档：可见状态下验证 UIA ScrollPattern（或 PostMessage 回退）是否真滚动。
        bg_scroll: Some((0, 480)),
        bg_click: false,
        bg_type: Some("BG-NOTE-OK"),
        bg_key: Some("end"),
        bg_verify_text: Some("BG-NOTE-OK"),
        expect_visible_text: None,
    };
    run_window_checks(handle, &cfg, win.hwnd, win.pid, &mut ctx);

    // 清理：只 kill 我们自己启动/新建的进程，绝不碰已有记事本。
    let kill_pid = if win.pid != child_pid { win.pid } else { child_pid };
    let mut cleanup = Vec::new();
    close_app_window(handle, win.hwnd, win.pid, Some(kill_pid), &mut cleanup);
    let _ = child.try_wait();
    let mut report = ctx.finish(false, None);
    report.cleanup = cleanup;
    report
}

fn scenario_charmap(handle: &tokio::runtime::Handle, out_path: &str) -> ScenarioReport {
    let mut ctx = Ctx::new(handle.clone(), "charmap", out_path);
    ctx.arm("launch", 30);
    let before = all_top_hwnds();
    let mut child = match launch_child(&charmap_exe(), &[]) {
        Ok(c) => c,
        Err(err) => {
            ctx.fail("0.launch", err, Value::Null);
            return ctx.finish(false, None);
        }
    };
    let child_pid = child.id();
    watchdog_track_pid(child_pid);
    let win = wait_new_window(
        &before,
        |w| {
            let t = w.title.to_lowercase();
            let c = w.class.to_lowercase();
            (c.contains("charmap") || t.contains("字符映射") || t.contains("character map")) && w.pid != 0
        },
        Duration::from_secs(8),
    );
    let Some(win) = win else {
        let _ = Command::new("taskkill").args(["/PID", &child_pid.to_string(), "/T", "/F"]).output();
        ctx.fail("0.launch", format!("启动字符映射表后 8s 内没找到新窗口（child pid={child_pid}）"), Value::Null);
        return ctx.finish(false, None);
    };
    watchdog_track_hwnd(win.hwnd);
    ctx.pass(
        "0.launch",
        format!("字符映射表窗口 pid={} hwnd={:#x} title={:?} class={:?}", win.pid, win.hwnd, win.title, win.class),
        json!({"pid": win.pid, "childPid": child_pid, "hwnd": format!("{:#x}", win.hwnd), "title": win.title, "class": win.class}),
    );

    let cfg = ScnCfg {
        name: "charmap",
        stable_ref_secondary: true,
        readonly: false,
        invalid_click: true,
        close_extra_windows: false,
        bg_click_expect_text: None,
        pick_input: pick_input,
        pick_secondary: pick_secondary,
        pick_button: Some(pick_safe_button),
        pick_scroll: Some(|nodes| {
            // 字符列表 / 最大可用元素
            nodes
                .iter()
                .filter(|e| usable(e) && e.role != "window")
                .max_by_key(|e| i64::from(e.w) * i64::from(e.h))
                .cloned()
        }),
        write: None,
        ground: false,
        bg_scroll: None,
        bg_click: true,
        bg_type: None,
        bg_key: None,
        bg_verify_text: None,
        expect_visible_text: None,
    };
    run_window_checks(handle, &cfg, win.hwnd, win.pid, &mut ctx);
    let mut cleanup = Vec::new();
    close_app_window(handle, win.hwnd, win.pid, Some(child_pid), &mut cleanup);
    let _ = child.try_wait();
    let mut report = ctx.finish(false, None);
    report.cleanup = cleanup;
    report
}

fn scenario_edge(handle: &tokio::runtime::Handle, out_path: &str) -> ScenarioReport {
    let mut ctx = Ctx::new(handle.clone(), "edge", out_path);
    ctx.arm("launch", 30);
    if let Err(err) = create_edge_page() {
        ctx.fail("0.launch", err, Value::Null);
        return ctx.finish(false, None);
    }
    let before = all_top_hwnds();
    let edge_profile = edge_profile_dir();
    let edge_page = edge_page_path();
    let args = vec![
        format!("--user-data-dir={}", edge_profile.display()),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-extensions".to_string(),
        "--disable-background-networking".to_string(),
        "--window-size=1280,960".to_string(),
        "--window-position=120,80".to_string(),
        format!("--app=file:///{}", edge_page.to_string_lossy().replace('\\', "/")),
    ];
    let mut child = match launch_child(&edge_exe(), &args) {
        Ok(c) => c,
        Err(err) => {
            ctx.fail("0.launch", err, Value::Null);
            return ctx.finish(false, None);
        }
    };
    let child_pid = child.id();
    watchdog_track_pid(child_pid);
    let win = wait_new_window(
        &before,
        |w| {
            (w.title.contains("Prism E2E") || w.class.to_lowercase().contains("chrome_widgetwin"))
                && (w.pid == child_pid || w.title.contains("Prism E2E"))
        },
        Duration::from_secs(25),
    );
    let Some(win) = win else {
        let mut cleanup = Vec::new();
        cleanup.push("启动 Edge 后 25s 内没找到新的 Prism E2E 窗口".to_string());
        taskkill_pid(child_pid);
        ctx.fail(
            "0.launch",
            format!("启动 Edge（独立 profile）后 25s 内没找到新窗口（child pid={child_pid}）；已 taskkill 该子进程"),
            Value::Null,
        );
        let mut report = ctx.finish(false, None);
        report.cleanup = cleanup;
        return report;
    };
    watchdog_track_hwnd(win.hwnd);
    ctx.pass(
        "0.launch",
        format!("Edge 窗口 pid={} hwnd={:#x} title={:?} class={:?}", win.pid, win.hwnd, win.title, win.class),
        json!({
            "pid": win.pid, "childPid": child_pid, "hwnd": format!("{:#x}", win.hwnd),
            "title": win.title, "class": win.class, "page": edge_page.display().to_string(), "profile": edge_profile.display().to_string(),
        }),
    );

    let cfg = ScnCfg {
        name: "edge",
        stable_ref_secondary: true,
        readonly: false,
        invalid_click: true,
        close_extra_windows: true,
        bg_click_expect_text: Some("STATE-CLICK-2"),
        pick_input: pick_input,
        pick_secondary: pick_edge_secondary,
        pick_button: Some(pick_edge_button),
        pick_scroll: Some(pick_edge_scroll_target),
        write: Some(WriteCfg {
            text: "PRISM-EDGE-TYPED-7749",
            select_all_first: false,
            home_first: false,
            expect_after_click: Some("STATE-CLICK-1"),
        }),
        ground: true,
        bg_scroll: Some((0, 480)),
        bg_click: true,
        bg_type: None,
        bg_key: Some("end"),
        bg_verify_text: None,
        expect_visible_text: Some(OCR_QUERY),
    };
    run_window_checks(handle, &cfg, win.hwnd, win.pid, &mut ctx);

    let mut cleanup = Vec::new();
    close_app_window(handle, win.hwnd, win.pid, Some(child_pid), &mut cleanup);
    // 只杀自己启动的进程树；同时确认用户已有 Edge 窗口没被波及（记录即可，不 kill）。
    let _ = child.try_wait();
    let mut report = ctx.finish(false, None);
    report.cleanup = cleanup;
    report
}

fn scenario_wps(handle: &tokio::runtime::Handle, out_path: &str) -> ScenarioReport {
    let mut ctx = Ctx::new(handle.clone(), "wps", out_path);
    ctx.arm("launch", 40);
    let Some(wps_bin) = wps_exe() else {
        ctx.skip("0.launch", "未通过 PRISM_E2E_WPS 指定可用的 wps.exe，跳过 WPS 场景");
        return ctx.finish(true, Some("未设置 PRISM_E2E_WPS".into()));
    };
    if let Err(err) = create_wps_doc() {
        ctx.fail("0.launch", err, Value::Null);
        return ctx.finish(false, None);
    }
    // 已存在的 wps 进程（后台进程）不要碰；只认标题含我们文档名的新窗口。
    let before = all_top_hwnds();
    let mut child = match launch_child(&wps_bin, &[wps_doc_path().to_string_lossy().into_owned()]) {
        Ok(c) => c,
        Err(err) => {
            ctx.fail("0.launch", err, Value::Null);
            return ctx.finish(false, None);
        }
    };
    let child_pid = child.id();
    watchdog_track_pid(child_pid);
    let win = wait_new_window(
        &before,
        |w| w.title.to_lowercase().contains("prism-e2e") && w.pid != 0,
        Duration::from_secs(30),
    );
    let Some(win) = win else {
        // 没打开文档窗口：可能是已有实例接管失败或启动页；不触碰既有 wps 进程。
        watchdog_forget_pid(child_pid);
        let mut report = ctx.finish(true, Some(format!(
            "启动 wps.exe 打开自建文档后 30s 内没出现标题含 prism-e2e 的新窗口（child pid={child_pid}，可能被已有 WPS 实例接管到后台）；不触碰既有 wps 进程"
        )));
        report.cleanup.push("未关闭任何既有 WPS 进程".into());
        return report;
    };
    watchdog_track_hwnd(win.hwnd);
    ctx.pass(
        "0.launch",
        format!("WPS 文档窗口 pid={} hwnd={:#x} title={:?} class={:?}（child pid={child_pid}）", win.pid, win.hwnd, win.title, win.class),
        json!({"pid": win.pid, "childPid": child_pid, "hwnd": format!("{:#x}", win.hwnd), "title": win.title, "class": win.class}),
    );

    // 只做安全动作：Observe/ref/滚动/移动/最小化/截图直传；绝不输入或改文档。
    let cfg = ScnCfg {
        name: "wps",
        stable_ref_secondary: true,
        readonly: false,
        invalid_click: true,
        close_extra_windows: false,
        bg_click_expect_text: None,
        // WPS 的文档区（document/最大 text）才是可操作主体；pick_input 会挑到功能区小输入框。
        pick_input: pick_document,
        pick_secondary: pick_secondary,
        pick_button: None,
        pick_scroll: Some(|nodes| {
            nodes
                .iter()
                .filter(|e| usable(e) && (e.role == "document" || e.role == "text" || e.role == "pane"))
                .max_by_key(|e| i64::from(e.w) * i64::from(e.h))
                .cloned()
                .or_else(|| pick_input(nodes))
        }),
        write: None,
        ground: true,
        // 120 段真实 .docx：验证 WPS 文档滚动真的生效（滚动前后布局/截图必须变化或明确报不支持）。
        bg_scroll: Some((0, 480)),
        bg_click: false,
        bg_type: None,
        bg_key: None,
        bg_verify_text: None,
        expect_visible_text: None,
    };
    run_window_checks(handle, &cfg, win.hwnd, win.pid, &mut ctx);

    // 文档未修改 → WM_CLOSE 应直接关闭；若弹确认只点「不保存/取消」类按钮，绝不 kill 既有 wps。
    let kill_pid = if win.pid == child_pid { Some(child_pid) } else { None };
    if win.pid != child_pid {
        watchdog_forget_pid(child_pid);
        // 我们的启动器进程若还活着（纯启动器）也回收自己；但不碰 win.pid。
        let _ = Command::new("taskkill").args(["/PID", &child_pid.to_string(), "/T", "/F"]).output();
    }
    let mut cleanup = Vec::new();
    close_app_window(handle, win.hwnd, win.pid, kill_pid, &mut cleanup);
    let _ = child.try_wait();
    let mut report = ctx.finish(false, None);
    report.cleanup = cleanup;
    report
}

fn scenario_qq(handle: &tokio::runtime::Handle, out_path: &str) -> ScenarioReport {
    let mut ctx = Ctx::new(handle.clone(), "qq", out_path);
    ctx.arm("launch", 20);
    let Some(qq_bin) = qq_exe() else {
        ctx.skip("0.launch", "未通过 PRISM_E2E_QQ 指定可用的 QQ.exe，跳过 QQ 场景");
        return ctx.finish(true, Some("未设置 PRISM_E2E_QQ".into()));
    };
    let before = all_top_hwnds();
    let existing_qq: Vec<WinInfo> = top_windows()
        .into_iter()
        .filter(|w| w.class.to_lowercase().contains("qq") || w.title == "QQ")
        .collect();
    let mut child = match launch_child(&qq_bin, &[]) {
        Ok(c) => c,
        Err(err) => {
            ctx.fail("0.launch", err, Value::Null);
            return ctx.finish(false, None);
        }
    };
    let child_pid = child.id();
    watchdog_track_pid(child_pid);
    let win = wait_new_window(
        &before,
        |w| w.pid == child_pid || w.title.to_lowercase().contains("登录") || w.title == "QQ",
        Duration::from_secs(10),
    );
    let Some(win) = win else {
        watchdog_forget_pid(child_pid);
        let _ = child.try_wait();
        let mut report = ctx.finish(
            true,
            Some(format!(
                "已有运行中的 QQ 实例（既有窗口 {:?}）；再启动 QQ.exe（child pid={child_pid}）10s 内没有产生新登录窗口，按约定跳过且不触碰既有实例",
                existing_qq.iter().map(|w| format!("{:#x}:{}", w.hwnd, w.title)).collect::<Vec<_>>()
            )),
        );
        report.cleanup.push("未关闭任何既有 QQ 进程/窗口".into());
        return report;
    };
    watchdog_track_hwnd(win.hwnd);
    ctx.pass(
        "0.launch",
        format!("QQ 新窗口 pid={} hwnd={:#x} title={:?} class={:?}（child pid={child_pid}）", win.pid, win.hwnd, win.title, win.class),
        json!({"pid": win.pid, "childPid": child_pid, "hwnd": format!("{:#x}", win.hwnd), "title": win.title, "class": win.class}),
    );

    // QQNT 登录窗是短命窗口（实测启动后 ~1s 内被宿主销毁/重建，随后 list_windows 报
    // app not found）。只读场景不重试、不触碰残留进程，如实按 skipped 收敛。
    std::thread::sleep(Duration::from_millis(1500));
    let h = hwnd_from_u64(win.hwnd);
    let alive = unsafe { IsWindow(Some(h)).as_bool() } && win_pid(h) == win.pid;
    if !alive {
        watchdog_forget_pid(child_pid);
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &child_pid.to_string(), "/T", "/F"])
            .output();
        let _ = child.try_wait();
        return ctx.finish(
            true,
            Some(format!(
                "QQNT 登录窗口为短命窗口：0.launch 已观察到 hwnd={:#x} pid={}（1.observe 前窗口即被宿主销毁/重建，list_windows 报 app not found）。只读场景不重试、不触碰残留，按约定 skipped",
                win.hwnd, win.pid
            )),
        );
    }

    // 只读探针：QQNT 登录窗可能被宿主重建/隐藏，先做一次 Observe 确认能稳定读取；
    // 不可读则按 skipped 收敛，不重试、不触碰残留。
    if let Ok(desk) = NativeDesktop::new() {
        let mut probe_session = Session::new(Box::new(desk));
        let probe = probe_session
            .attach(win.pid, Some(win.hwnd), false)
            .and_then(|_| handle.block_on(probe_session.run_action(Action::Observe, observe_opts(600))));
        if let Err(err) = probe {
            watchdog_forget_pid(child_pid);
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &child_pid.to_string(), "/T", "/F"])
                .output();
            let _ = child.try_wait();
            return ctx.finish(
                true,
                Some(format!(
                    "QQNT 登录窗口不可稳定读取（只读 Observe 失败：{} {}）；只读场景不重试、不触碰残留，按约定 skipped",
                    err.event_code(),
                    err
                )),
            );
        }
    }

    // 只读 + 几何操作：不点击登录、不输入账号密码、不发消息。
    let cfg = ScnCfg {
        name: "qq",
        stable_ref_secondary: true,
        readonly: true,
        invalid_click: false,
        close_extra_windows: false,
        bg_click_expect_text: None,
        pick_input: pick_input,
        pick_secondary: pick_secondary,
        pick_button: None,
        pick_scroll: None,
        write: None,
        // QQNT 登录窗是透明/合成窗口，GDI 截图会抓到背后窗口内容（实测读到过背后终端文字），
        // 只读场景不做截图直传校验（skip 会写明原因）。
        ground: false,
        bg_scroll: None,
        bg_click: false,
        bg_type: None,
        bg_key: None,
        bg_verify_text: None,
        expect_visible_text: None,
    };
    run_window_checks(handle, &cfg, win.hwnd, win.pid, &mut ctx);

    let kill_pid = if win.pid == child_pid { Some(child_pid) } else { None };
    let mut cleanup = Vec::new();
    close_app_window(handle, win.hwnd, win.pid, kill_pid, &mut cleanup);
    if win.pid != child_pid {
        watchdog_forget_pid(child_pid);
    }
    let _ = child.try_wait();
    let mut report = ctx.finish(false, None);
    report.cleanup = cleanup;
    report
}

/* -------------------------------------------------------------------- main */

/// 布局镜像查看器：独立 `prism-cu.exe --ui --hidden --feed-port <port>` 进程。
/// 测试的真实 CU 事件经 UDP 行 JSON 镜像进它的覆盖层，让真机测试全程带着 layout。
struct LayoutViewer {
    child: std::process::Child,
    port: u16,
}

impl Drop for LayoutViewer {
    fn drop(&mut self) {
        // 连同查看器拉起的 WebView2 子进程一起收掉，避免残留占用/拖住 shell 管道。
        let _ = Command::new("taskkill")
            .args(["/PID", &self.child.id().to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_layout_viewer(explicit: Option<&str>) -> Option<LayoutViewer> {
    let exe = explicit
        .map(PathBuf::from)
        .or_else(|| std::env::var("PRISM_CU_LAYOUT_EXE").ok().map(PathBuf::from))
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../target/release/prism-cu.exe")
        });
    if !exe.is_file() {
        eprintln!(
            "[cu-e2e] 未找到 layout 查看器 exe（{}）；可用 --layout-exe <path> 指定或 --no-layout 关闭",
            exe.display()
        );
        return None;
    }
    let probe = std::net::UdpSocket::bind("127.0.0.1:0").ok()?;
    let port = probe.local_addr().ok()?.port();
    drop(probe);
    let mut child = match Command::new(&exe)
        .args(["--ui", "--hidden", "--feed-port", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            eprintln!("[cu-e2e] 启动 layout 查看器失败（{}）：{err}", exe.display());
            return None;
        }
    };
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    if let Some(stderr) = child.stderr.take() {
        std::thread::spawn(move || {
            use std::io::BufRead;
            let reader = std::io::BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                if line.contains("feed listening") {
                    let _ = tx.send(());
                }
            }
        });
    }
    // 等查看器把 UDP 监听绑好；之后再留一点时间让覆盖层 WebView 就绪
    // （提前到的事件会排在事件循环/ pending_feed 里，不会丢）。
    let ready = rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok();
    if !ready {
        eprintln!("[cu-e2e] layout 查看器 10s 内未报告 feed listening，继续尝试镜像");
    }
    std::thread::sleep(std::time::Duration::from_millis(900));
    let sock = std::net::UdpSocket::bind("127.0.0.1:0").ok()?;
    let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().ok()?;
    prism_cu::events::set_sink(Some(std::sync::Arc::new(move |ev: serde_json::Value| {
        if let Ok(mut line) = serde_json::to_string(&ev) {
            line.push('\n');
            let _ = sock.send_to(line.as_bytes(), addr);
        }
    })));
    eprintln!(
        "[cu-e2e] layout 查看器已启动 pid={} port={port} exe={}（真实事件镜像到覆盖层）",
        child.id(),
        exe.display()
    );
    Some(LayoutViewer { child, port })
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut scenarios: Vec<String> = Vec::new();
    let mut out_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../target/e2e/real-apps-e2e.json");
    let mut no_layout = false;
    let mut layout_exe: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                if let Some(p) = args.get(i + 1) {
                    out_path = PathBuf::from(p);
                    i += 1;
                }
            }
            "--only" => {
                if let Some(p) = args.get(i + 1) {
                    for name in p.split(',') {
                        scenarios.push(name.trim().to_string());
                    }
                    i += 1;
                }
            }
            "--no-layout" => no_layout = true,
            "--layout-exe" => {
                if let Some(p) = args.get(i + 1) {
                    layout_exe = Some(p.clone());
                    i += 1;
                }
            }
            other => {
                if !other.starts_with("--") {
                    scenarios.push(other.to_string());
                }
            }
        }
        i += 1;
    }
    if scenarios.is_empty() {
        // 聊天软件（QQ）不纳入默认真机测试（用户口径 2026-12-19：聊天软件可以不测）；需要时用 `--only qq` 显式指定。
        scenarios = vec![
            "notepad".into(),
            "charmap".into(),
            "edge".into(),
            "wps".into(),
        ];
    }
    let out_str = out_path.display().to_string();
    // 所有真机测试默认带 layout：自动拉起布局查看器并把真实事件镜像进去（--no-layout 可关）。
    let mut layout_viewer = if no_layout {
        None
    } else {
        start_layout_viewer(layout_exe.as_deref())
    };
    spawn_watchdog();
    // 注意：必须用多线程 runtime。current_thread 的 Handle::block_on 不驱动 tokio 定时器，
    // wait_stable 里的 tokio::time::sleep 会永远不醒（踩过一次：Observe 90s 看门狗超时）。
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("创建 tokio runtime 失败");
    let handle = rt.handle().clone();

    let mut reports: Vec<ScenarioReport> = Vec::new();
    for sc in &scenarios {
        eprintln!("[cu-e2e] === 场景 {sc} 开始 ===");
        let report = match sc.as_str() {
            "notepad" => scenario_notepad(&handle, &out_str),
            "charmap" => scenario_charmap(&handle, &out_str),
            "edge" => scenario_edge(&handle, &out_str),
            "wps" => scenario_wps(&handle, &out_str),
            "qq" => scenario_qq(&handle, &out_str),
            other => {
                let mut ctx = Ctx::new(handle.clone(), "unknown", &out_str);
                ctx.fail("0.launch", format!("未知场景：{other}"), Value::Null);
                ctx.finish(false, None)
            }
        };
        let ok = report.ok;
        let skipped = report.skipped;
        eprintln!(
            "[cu-e2e] 场景 {} 结束：ok={ok} skipped={skipped} reason={:?}",
            report.scenario, report.reason
        );
        reports.push(report);
        write_report(&out_path, &reports, Some(json!({ "inProgress": true })));
    }
    write_report(&out_path, &reports, None);
    // 简短 stdout 摘要
    let summary: Vec<Value> = reports
        .iter()
        .map(|r| {
            json!({
                "scenario": r.scenario, "ok": r.ok, "skipped": r.skipped,
                "pass": r.checks.iter().filter(|c| c.status == "pass").count(),
                "fail": r.checks.iter().filter(|c| c.status == "fail").count(),
                "skip": r.checks.iter().filter(|c| c.status == "skip").count(),
            })
        })
        .collect();
    println!("{}", serde_json::to_string_pretty(&json!({
        "out": out_str,
        "scenarios": summary,
    })).unwrap_or_default());
    let any_failed = reports.iter().any(|r| !r.ok && !r.skipped);
    let all_skipped = reports.iter().all(|r| r.skipped);
    // 显式收掉 layout 查看器（std::process::exit 不会跑局部变量的 Drop）。
    layout_viewer.take();
    if any_failed || all_skipped {
        std::process::exit(1);
    }
}
