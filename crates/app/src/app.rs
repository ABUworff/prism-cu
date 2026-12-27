//! tao + wry 事件循环：主窗口、覆盖层、事件桥、IPC 命令、`--selftest` 驱动。

use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tao::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop, EventLoopProxy, EventLoopWindowTarget};
use tao::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};
use tao::window::{Icon, Window, WindowBuilder, WindowId};
use wry::{WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows};

use crate::assets;
use crate::coord;
use crate::selftest::{self, Phase, Selftest};
use crate::state::{self, AppState};
use crate::win;

/// 事件循环里的自定义消息：CU 事件、页面 IPC、后端就绪、自检探针回调。
pub enum UserEvent {
    Event(Value),
    Ipc { from_main: bool, body: String },
    Backend { backend: String, tools: Vec<String> },
    Debug { which: String, value: String },
    /// 其它 `prism-cu` 实例声明正在使用辉光（载荷为对方 PID），本实例立即让出屏幕辉光。
    GlowClaimedBy(u32),
}

pub struct Flags {
    pub hidden: bool,
    pub selftest: bool,
    /// `--demo`：两个 WebView ready 后显示覆盖层并循环喂样例事件，供用户直接看到 layout。
    pub demo: bool,
}

pub struct App {
    pub flags: Flags,
    pub state: AppState,
    pub proxy: EventLoopProxy<UserEvent>,
    main_window: Option<Window>,
    main_view: Option<WebView>,
    overlay_window: Option<Window>,
    overlay_mon_rect: (i32, i32, i32, i32),
    overlay_view: Option<WebView>,
    _web_ctx: Option<WebContext>,
    main_ready: bool,
    overlay_ready: bool,
    pending_feed: Vec<Value>,
    dirty: bool,
    last_push: Instant,
    exit_requested: bool,
    traced_first: bool,
    selftest: Option<Selftest>,
    demo_started: bool,
    demo_round: u64,
    demo_last: Instant,
    glow_lit: bool,
    last_glow_claim: Option<Instant>,
}

const STATE_THROTTLE_MS: u64 = 100;
const IDLE_DECAY_MS: u64 = 2000;
const TICK_MS: u64 = 40;
const PROBE_TIMEOUT_SECS: u64 = 5;
/// `--demo` 循环喂样例事件的间隔（ms）：短于覆盖层 2s 静默淡出，保证界面常显。
const DEMO_INTERVAL_MS: u64 = 1300;
const WV2_DEFAULT_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,CalculateNativeWinOcclusion --disable-background-timer-throttling --disable-renderer-backgrounding --disable-backgrounding-occluded-windows";

/// WebView2 附加浏览器参数。
///
/// 默认返回 `None`（沿用 wry 默认参数，渲染器沙箱开启）。当进程被自动化沙箱
/// （tsbx.dll）注入时，Chromium 的沙箱渲染器无法启动（导航永不提交、不产生
/// renderer 进程、`evaluate_script` 全部拿不到结果），此时退化为 `--no-sandbox`；
/// `PRISM_CU_NO_SANDBOX=1` 可强制，`PRISM_CU_WV2_ARGS` 可整体覆盖（诊断用）。
fn wv2_args() -> Option<String> {
    if let Ok(v) = std::env::var("PRISM_CU_WV2_ARGS") {
        if !v.trim().is_empty() {
            return Some(v);
        }
    }
    let forced = matches!(
        std::env::var("PRISM_CU_NO_SANDBOX").ok().as_deref(),
        Some("1") | Some("true") | Some("yes")
    );
    let hooked = win::has_module("tsbx.dll");
    // 覆盖层是常驻透明窗口：默认关掉 Chromium 的后台/遮挡降频，否则呼吸动画帧率很低。
    let mut args = WV2_DEFAULT_ARGS.to_string();
    if forced || hooked {
        if hooked && !forced {
            win::trace("检测到 tsbx.dll 注入：本次退化 --no-sandbox（注入进程里 WebView2 渲染器沙箱起不来）");
        }
        args.push_str(" --no-sandbox");
    }
    Some(args)
}

/// `--demo` 用：找一个真实可见窗口的 DIP 矩形作为目标，避免边缘框框在假坐标上。
/// 排除本程序自己的主窗口/覆盖层（pid 相同），找不到时回退到屏幕中央的示例矩形。
#[cfg(windows)]
fn demo_target_window() -> Value {
    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
        GetWindowThreadProcessId, IsWindowVisible,
    };

    unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let found = unsafe { &mut *(lparam.0 as *mut Vec<(usize, RECT)>) };
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return windows::core::BOOL(1);
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == std::process::id() {
            return windows::core::BOOL(1);
        }
        let len = unsafe { GetWindowTextLengthW(hwnd) };
        if len <= 0 {
            return windows::core::BOOL(1);
        }
        let mut buf = vec![0u16; len as usize + 1];
        let written = unsafe { GetWindowTextW(hwnd, &mut buf) } as usize;
        let title = String::from_utf16_lossy(&buf[..written]);
        if title.is_empty() || title.contains("prism-cu") {
            return windows::core::BOOL(1);
        }
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return windows::core::BOOL(1);
        }
        if rect.right - rect.left > 200 && rect.bottom - rect.top > 150 && rect.left > -10_000 {
            found.push((hwnd.0.addr(), rect));
        }
        windows::core::BOOL(1)
    }

    let mut found: Vec<(usize, RECT)> = Vec::new();
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&mut found as *mut _ as isize)) };
    // 取面积最大的可见窗口，避免选中任务栏小窗/提示条导致边缘框看起来“偏移/太小”。
    found.sort_by_key(|(_, r)| (r.right - r.left) * (r.bottom - r.top));
    match found.pop() {
        Some((addr, rect)) => {
            let scale = prism_cu::uia::dpi_scale(addr as u64);
            json!({
                "x": prism_cu::uia::to_dip(rect.left, scale),
                "y": prism_cu::uia::to_dip(rect.top, scale),
                "w": prism_cu::uia::to_dip(rect.right - rect.left, scale),
                "h": prism_cu::uia::to_dip(rect.bottom - rect.top, scale),
            })
        }
        None => json!({"x": 320, "y": 200, "w": 1100, "h": 700}),
    }
}

#[cfg(not(windows))]
fn demo_target_window() -> Value {
    json!({"x": 320, "y": 200, "w": 1100, "h": 700})
}

impl App {
    pub fn new(
        flags: Flags,
        proxy: EventLoopProxy<UserEvent>,
        state: AppState,
        selftest: Option<Selftest>,
    ) -> Self {
        Self {
            flags,
            state,
            proxy,
            main_window: None,
            main_view: None,
            overlay_window: None,
            overlay_mon_rect: (0, 0, 2560, 1600),
            overlay_view: None,
            _web_ctx: None,
            main_ready: false,
            overlay_ready: false,
            pending_feed: Vec::new(),
            dirty: true,
            last_push: Instant::now() - Duration::from_millis(500),
            exit_requested: false,
            traced_first: false,
            selftest,
            demo_started: false,
            demo_round: 0,
            demo_last: Instant::now(),
            glow_lit: false,
            last_glow_claim: None,
        }
    }

    pub fn run(mut self, event_loop: EventLoop<UserEvent>) -> ! {
        event_loop.run(move |event, target, cf| {
            self.handle(event, target, cf);
        })
    }

    /* ------------------------------------------------------------ 事件循环 */

    fn handle(
        &mut self,
        event: Event<'_, UserEvent>,
        target: &EventLoopWindowTarget<UserEvent>,
        cf: &mut ControlFlow,
    ) {
        if !self.traced_first {
            self.traced_first = true;
            win::trace("事件循环已开始（首条事件）");
        }
        let _ = target;
        match event {
            Event::UserEvent(ue) => self.on_user_event(ue),
            Event::WindowEvent {
                window_id, event, ..
            } => self.on_window_event(window_id, event),
            Event::NewEvents(StartCause::ResumeTimeReached { .. }) => self.on_tick(),
            _ => {}
        }
        self.schedule(cf);
    }

    fn schedule(&mut self, cf: &mut ControlFlow) {
        if self.exit_requested {
            *cf = ControlFlow::Exit;
            return;
        }
        let now = Instant::now();
        let mut deadline: Option<Instant> = None;
        let consider = |t: Instant, slot: &mut Option<Instant>| {
            *slot = Some(match *slot {
                Some(cur) => cur.min(t),
                None => t,
            });
        };
        if self.dirty {
            consider(self.last_push + Duration::from_millis(STATE_THROTTLE_MS), &mut deadline);
        }
        if matches!(self.state.session.state, "active" | "stopped") {
            consider(
                self.state.last_event_at + Duration::from_millis(IDLE_DECAY_MS + 50),
                &mut deadline,
            );
        }
        if self.selftest.is_some() {
            consider(now + Duration::from_millis(TICK_MS), &mut deadline);
        }
        if self.flags.demo {
            if self.demo_started {
                consider(self.demo_last + Duration::from_millis(DEMO_INTERVAL_MS), &mut deadline);
            } else {
                consider(now + Duration::from_millis(300), &mut deadline);
            }
        }
        *cf = match deadline {
            Some(t) => ControlFlow::WaitUntil(t),
            None => ControlFlow::Wait,
        };
    }

    fn on_tick(&mut self) {
        let now = Instant::now();
        if self.dirty && now.duration_since(self.last_push) >= Duration::from_millis(STATE_THROTTLE_MS) {
            self.push_state_now();
        }
        if self.state.idle_decay(IDLE_DECAY_MS) {
            self.dirty = true;
        }
        if self.selftest.is_some() {
            self.st_tick();
        }
        if self.flags.demo {
            if !self.demo_started && self.main_ready && self.overlay_ready {
                self.start_demo();
            } else if self.demo_started && now.duration_since(self.demo_last) >= Duration::from_millis(DEMO_INTERVAL_MS) {
                self.demo_round += 1;
                self.feed_demo_round();
            }
        }
    }

    /* ---------------------------------------------------------- 窗口与 WebView */

    /// 在 `event_loop.run` 之前调用：wry 创建 WebView2 时会阻塞泵消息（`wait_with_pump`），
    /// 放在事件循环回调里会重入 tao 的消息分发，必须在循环启动前完成窗口/WebView 创建。
    pub fn build(&mut self, target: &EventLoopWindowTarget<UserEvent>) -> Result<(), String> {
        win::trace("build: 开始创建窗口");
        let (mon_w, mon_h, mon_x, mon_y, sf) = match target.primary_monitor() {
            Some(m) => {
                let size = m.size();
                let pos = m.position();
                (size.width as i32, size.height as i32, pos.x, pos.y, m.scale_factor())
            }
            None => (1920, 1080, 0, 0, 1.0),
        };

        // 主窗口：无系统边框（原型自带标题栏）、可缩放、居中、约 1180×760（逻辑像素）。
        // 隐藏窗口里创建 WebView2 在该机会卡在控制器初始化；selftest 也用可见主窗口
        // （不 set_focus、不点鼠标），只是生命周期很短。
        let main_visible = !self.flags.hidden;
        // 主窗口图标：与标题栏 logo 同一套 cu 图标（显示器 + 光标）。
        let main_icon = Icon::from_rgba(assets::ICON_64_RGBA.to_vec(), 64, 64).ok();
        let main_win = WindowBuilder::new()
            .with_title("prism-cu")
            .with_window_icon(main_icon)
            .with_inner_size(LogicalSize::new(1180.0, 760.0))
            .with_min_inner_size(LogicalSize::new(960.0, 640.0))
            .with_decorations(false)
            .with_resizable(true)
            .with_drag_and_drop(false)
            .with_visible(main_visible)
            .build(target)
            .map_err(|e| format!("创建主窗口失败：{e}"))?;
        let w_px = (1180.0 * sf).round() as i32;
        let h_px = (760.0 * sf).round() as i32;
        main_win.set_outer_position(PhysicalPosition::new(
            mon_x + (mon_w - w_px).max(0) / 2,
            mon_y + (mon_h - h_px).max(0) / 2,
        ));

        win::trace("build: 主窗口已创建，准备创建主 WebView");
        let web_dir = state::default_log_dir().join("webview2");
        let _ = std::fs::create_dir_all(&web_dir);
        let mut ctx = WebContext::new(Some(web_dir));

        let ipc_proxy = self.proxy.clone();
        let main_view = {
            let proxy = ipc_proxy.clone();
            let mut builder = WebViewBuilder::new_with_web_context(&mut ctx)
                .with_custom_protocol("prism".to_string(), move |_id, req| {
                    assets::handle_protocol(req, |body| {
                        let from_main = assets::ipc_from_main(&body);
                        let _ = proxy.send_event(UserEvent::Ipc { from_main, body });
                    })
                })
                .with_navigation_handler(move |url| {
                    win::trace(&format!("nav(main): {url}"));
                    true
                })
                .with_on_page_load_handler(move |event, url| {
                    let phase = match event {
                        wry::PageLoadEvent::Started => "started",
                        wry::PageLoadEvent::Finished => "finished",
                    };
                    win::trace(&format!("pageload(main): {phase} {url}"));
                });
            if let Some(extra) = wv2_args() {
                builder = builder.with_additional_browser_args(extra);
            }
            builder = builder.with_url("prism://localhost/main.html");
            builder
                .build(&main_win)
                .map_err(|e| format!("创建主窗口 WebView 失败：{e}"))?
        };

        win::trace("build: 主 WebView 已创建");
        // 覆盖层：透明、无边框、置顶、不进任务栏、不抢焦点、整窗鼠标穿透、铺满主显示器。
        let overlay_win = WindowBuilder::new()
            .with_title("prism-cu-overlay")
            .with_decorations(false)
            .with_undecorated_shadow(false)
            .with_transparent(true)
            .with_always_on_top(true)
            .with_skip_taskbar(true)
            .with_focusable(false)
            .with_focused(false)
            .with_resizable(false)
            .with_drag_and_drop(false)
            .with_visible(false)
            .with_inner_size(PhysicalSize::new(mon_w.max(1) as u32, mon_h.max(1) as u32))
            .with_position(PhysicalPosition::new(mon_x, mon_y))
            .build(target)
            .map_err(|e| format!("创建覆盖层窗口失败：{e}"))?;
        win::trace("build: 覆盖层窗口已创建");
        let _ = overlay_win.set_ignore_cursor_events(true);
        win::overlay_click_through(overlay_win.hwnd());

        let overlay_view = {
            let proxy = ipc_proxy.clone();
            let mut builder = WebViewBuilder::new_with_web_context(&mut ctx)
                .with_transparent(true)
                .with_custom_protocol("prism".to_string(), move |_id, req| {
                    assets::handle_protocol(req, |body| {
                        let from_main = assets::ipc_from_main(&body);
                        let _ = proxy.send_event(UserEvent::Ipc { from_main, body });
                    })
                });
            if let Some(extra) = wv2_args() {
                builder = builder.with_additional_browser_args(extra);
            }
            builder = builder.with_url("prism://localhost/overlay.html");
            builder
                .build(&overlay_win)
                .map_err(|e| format!("创建覆盖层 WebView 失败：{e}"))?
        };

        // 覆盖层纯 WS_POPUP 无标题栏、无阴影 inset：外框与客户区都精确等于主屏矩形 (mon_x, mon_y, mon_w, mon_h)。
        win::enforce_overlay_frameless(overlay_win.hwnd(), mon_x, mon_y, mon_w, mon_h);
        self.overlay_mon_rect = (mon_x, mon_y, mon_w, mon_h);
        win::trace("build: 覆盖层 WebView 已创建，无边框客户区已精确对齐主屏");
        self.main_window = Some(main_win);
        self.main_view = Some(main_view);
        self.overlay_window = Some(overlay_win);
        self.overlay_view = Some(overlay_view);
        self._web_ctx = Some(ctx);
        Ok(())
    }

    fn on_window_event(&mut self, window_id: WindowId, event: WindowEvent) {
        if !matches!(event, WindowEvent::CloseRequested) {
            return;
        }
        let is_main = self
            .main_window
            .as_ref()
            .map(|w| w.id() == window_id)
            .unwrap_or(false);
        if is_main {
            // 主窗口关闭 = 退出整个进程（MCP 线程随进程结束）。
            self.exit_requested = true;
        }
        // 覆盖层不单独响应关闭请求。
    }

    /* --------------------------------------------------------------- 事件处理 */

    fn on_user_event(&mut self, ue: UserEvent) {
        match ue {
            UserEvent::Backend { backend, tools } => {
                self.state.backend = if backend.is_empty() {
                    "unavailable".to_string()
                } else {
                    backend
                };
                if !tools.is_empty() {
                    self.state.tools = state::tools_with_desc(&tools);
                }
                self.state.elevated = win::is_elevated();
                self.mark_dirty();
            }
            UserEvent::Event(ev) => self.on_cu_event(ev),
            UserEvent::GlowClaimedBy(pid) => self.yield_glow_to(pid),
            UserEvent::Ipc { from_main, body } => self.on_ipc(from_main, &body),
            UserEvent::Debug { which, value } => {
                if self.selftest.is_some() {
                    self.st_debug(&which, &value);
                }
            }
        }
    }

    /// `--demo` 用的一轮样例事件：observe / screenshot / click 三种 kind，
    /// 编号、轮次、快照 id 每轮不同，避免前端按 `stepSeq` 去重。
    fn demo_events(round: u64, win: Value) -> Vec<Value> {
        let base = round.saturating_mul(6);
        let turn = format!("t{round}");
        let snap = format!("demo-snap-{round}");
        let begin = |seq: u64, kind: &str, x: Option<i32>, y: Option<i32>, button: Option<&str>| {
            let mut v = json!({
                "event": "step.begin", "sessionId": "demo-session", "turnId": turn.clone(),
                "stepSeq": seq, "kind": kind, "backend": "pointer",
                "x": x, "y": y, "mode": "pointer", "window": win.clone(),
                "dpiScale": 1.0, "targetTitle": "演示 · 记事本"
            });
            if let Some(button) = button {
                v["button"] = json!(button);
            }
            v
        };
        let applied = |seq: u64, kind: &str, elapsed: u64, verified: &str, stable: bool, changed: bool| {
            json!({
                "event": "step.applied", "sessionId": "demo-session", "turnId": turn.clone(),
                "stepSeq": seq, "kind": kind, "snapshotId": snap.clone(), "mode": "pointer",
                "elapsedMs": elapsed, "verified": verified, "stable": stable,
                "changed": changed, "window": win.clone(), "dpiScale": 1.0
            })
        };
        vec![
            begin(base + 1, "observe", None, None, None),
            applied(base + 1, "observe", 12, "full", true, false),
            begin(base + 2, "screenshot", None, None, None),
            applied(base + 2, "screenshot", 28, "full", true, false),
            begin(base + 3, "click", Some(640), Some(450), Some("left")),
            applied(base + 3, "click", 38, "lightweight", false, true),
        ]
    }

    fn start_demo(&mut self) {
        self.demo_started = true;
        self.demo_round = 1;
        self.show_overlay(true);
        win::trace("demo: 覆盖层已显示，开始循环喂样例事件");
        self.feed_demo_round();
    }

    fn feed_demo_round(&mut self) {
        let win = demo_target_window();
        for ev in Self::demo_events(self.demo_round, win) {
            self.on_cu_event(ev);
        }
        self.demo_last = Instant::now();
    }

    /// CU 事件 → 覆盖层（`__prismFeed`）＋ 状态机/日志 ＋ 首个事件确保覆盖层可见。
    /// 其它实例接管全局辉光时，本地只收起辉光环/动作层并隐藏覆盖层窗口；
    /// 不发 `session.end` 到 `@@event`，避免误标本会话结束或改写主窗口会话状态。
    fn yield_glow_to(&mut self, pid: u32) {
        if self.flags.selftest || pid == 0 || pid == std::process::id() || !self.glow_lit {
            return;
        }
        self.glow_lit = false;
        win::trace(&format!("辉光让位给实例 pid={pid}"));
        self.eval_overlay("try{window.__prismYieldGlow&&window.__prismYieldGlow();}catch(e){}");
        if !self.flags.selftest {
            self.show_overlay(false);
        }
    }

    fn on_cu_event(&mut self, ev: Value) {
        let name = ev.get("event").and_then(Value::as_str).unwrap_or("");
        let claims_glow = matches!(
            name,
            "session.start" | "step.begin" | "batch.begin" | "batch.step" | "element.fallback"
        );
        if claims_glow {
            self.glow_lit = true;
            // 广播节流（300ms）：prism-batch 高频子步不会刷爆全局广播。
            let now = Instant::now();
            let due = self
                .last_glow_claim
                .map(|at| now.duration_since(at).as_millis() >= 300)
                .unwrap_or(true);
            if due && !self.flags.selftest {
                self.last_glow_claim = Some(now);
                coord::claim_glow();
            }
        } else if matches!(name, "session.end" | "step.yielded") {
            self.glow_lit = false;
        }
        if self.overlay_ready && self.overlay_view.is_some() {
            let js = selftest::feed_js(&ev);
            self.eval_overlay(&js);
        } else if self.pending_feed.len() < 200 {
            self.pending_feed.push(ev.clone());
        }
        self.state.apply_event(&ev);
        if !self.state.overlay_visible && !self.flags.selftest {
            self.show_overlay(true);
        }
        self.mark_dirty();
    }

    fn on_ipc(&mut self, handler_from_main: bool, body: &str) {
        let Ok(v) = serde_json::from_str::<Value>(body) else {
            return;
        };
        let from_main = v
            .get("from")
            .and_then(Value::as_str)
            .map(|s| s == "main")
            .unwrap_or(handler_from_main);
        let typ = v.get("type").and_then(Value::as_str).unwrap_or("");
        if typ == "ready" {
            win::trace(if from_main { "ipc ready: main" } else { "ipc ready: overlay" });
            if from_main {
                self.main_ready = true;
                self.push_state_now();
            } else {
                self.overlay_ready = true;
                self.push_conf();
                self.flush_pending_feed();
            }
            return;
        }
        if typ != "cmd" {
            return;
        }
        let cmd = v.get("cmd").and_then(Value::as_str).unwrap_or("");
        match cmd {
            "cancel" => {
                // 不取会话锁：直接置取消位并立即发结束事件（与 prism-cancel 同口径）。
                prism_cu::events::request_cancel();
                prism_cu::events::emit_session_end_force(json!({"reason": "esc", "immediate": true}));
            }
            "resume" => {
                let _ = prism_cu::events::confirm_resume("user-confirm");
            }
            "overlay_show" => self.show_overlay(true),
            "overlay_hide" => self.show_overlay(false),
            "overlay_conf" => {
                if let Some(conf) = v.get("conf") {
                    state::merge_conf(&mut self.state.overlay_conf, conf);
                }
                self.push_conf();
                self.mark_dirty();
            }
            "overlay_reset" => self.eval_overlay(selftest::RESET_JS),
            "log_clear" => {
                self.state.clear_logs();
                self.mark_dirty();
            }
            "log_export" => {
                match self.state.export_logs() {
                    Some(path) => {
                        self.state.export_path = Some(path.clone());
                        self.state.notice = Some(format!("已导出到 {path}"));
                        let js = selftest::toast_js(&format!("已导出到 {path}"));
                        self.eval_main(&js);
                    }
                    None => {
                        self.state.notice = Some("导出失败：无法写入日志目录".to_string());
                    }
                }
                self.mark_dirty();
            }
            "win" => self.on_win_cmd(v.get("action").and_then(Value::as_str).unwrap_or("")),
            "elevate" => self.on_elevate(v.get("on").and_then(Value::as_bool).unwrap_or(true)),
            _ => {}
        }
    }

    fn on_win_cmd(&mut self, action: &str) {
        let Some(win) = self.main_window.as_ref() else {
            return;
        };
        match action {
            "min" => win.set_minimized(true),
            "max" => {
                let maximized = win.is_maximized();
                win.set_maximized(!maximized);
            }
            "close" => self.exit_requested = true,
            "drag" => {
                let _ = win.drag_window();
            }
            _ => {}
        }
    }

    fn on_elevate(&mut self, on: bool) {
        if !on {
            self.state.elevated = win::is_elevated();
            self.state.notice = None;
            self.mark_dirty();
            return;
        }
        if win::is_elevated() {
            self.state.elevated = true;
            self.state.notice = Some("当前已是管理员权限".to_string());
        } else {
            let launched = win::launch_elevated("--elevated --ui");
            self.state.elevated = win::is_elevated();
            self.state.notice = Some(if launched {
                "已请求管理员权限（新实例）；本窗口权限不变".to_string()
            } else {
                "已取消管理员权限请求".to_string()
            });
        }
        self.mark_dirty();
    }

    fn show_overlay(&mut self, show: bool) {
        if let Some(win) = &self.overlay_window {
            // 不走 tao set_visible：避免 SW_SHOW 激活覆盖层以及 tao 回写窗口样式；
            // 直接用 SW_SHOWNOACTIVATE / SW_HIDE 保证显示覆盖层也不抢用户前台。
            win::set_overlay_visible_noactivate(win.hwnd(), show);
            if show {
                let (x, y, w, h) = self.overlay_mon_rect;
                win::enforce_overlay_frameless(win.hwnd(), x, y, w, h);
            }
        }
        if self.state.overlay_visible != show {
            self.state.overlay_visible = show;
            self.mark_dirty();
        }
    }

    /* ----------------------------------------------------------- 状态推送/脚本 */

    fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    fn push_state_now(&mut self) {
        if !self.main_ready {
            self.dirty = true;
            return;
        }
        self.dirty = false;
        self.last_push = Instant::now();
        let js = selftest::state_js(&self.state.state_json());
        self.eval_main(&js);
    }

    fn push_conf(&self) {
        if !self.overlay_ready {
            return;
        }
        let js = selftest::conf_js(&self.state.overlay_conf);
        self.eval_overlay(&js);
    }

    fn flush_pending_feed(&mut self) {
        if !self.overlay_ready {
            return;
        }
        let pending = std::mem::take(&mut self.pending_feed);
        for ev in pending {
            let js = selftest::feed_js(&ev);
            self.eval_overlay(&js);
        }
    }

    fn eval_main(&self, js: &str) {
        if let Some(view) = &self.main_view {
            if let Err(err) = view.evaluate_script(js) {
                win::trace(&format!("eval_main 失败：{err}"));
            }
        }
    }

    fn eval_overlay(&self, js: &str) {
        if let Some(view) = &self.overlay_view {
            if let Err(err) = view.evaluate_script(js) {
                win::trace(&format!("eval_overlay 失败：{err}"));
            }
        }
    }

    fn shot_probe(&self, which: &str, to_main: bool) {
        let proxy = self.proxy.clone();
        let which_owned = which.to_string();
        let view = if to_main {
            self.main_view.as_ref()
        } else {
            self.overlay_view.as_ref()
        };
        let Some(view) = view else {
            return;
        };
        let which_cb = which_owned.clone();
        let result = view.evaluate_script_with_callback(selftest::DEBUG_JS, move |value: String| {
            win::trace(&format!("probe[{which_cb}] 回调：{}", selftest::truncate(&value, 120)));
            let _ = proxy.send_event(UserEvent::Debug {
                which: which_owned.clone(),
                value,
            });
        });
        win::trace(&format!("probe[{which}] evaluate_script_with_callback -> {:?}", result.is_ok()));
    }

    /* ------------------------------------------------------------ --selftest */

    fn st_tick(&mut self) {
        let Some(mut st) = self.selftest.take() else {
            return;
        };
        let now = Instant::now();
        match st.phase {
            Phase::WaitReady => {
                let ready = self.main_ready && self.overlay_ready;
                let elapsed = now.duration_since(st.ready_wait_start);
                if ready || elapsed >= Duration::from_secs(15) {
                    let waited = elapsed.as_millis() as u64;
                win::trace(&format!("selftest: ready 阶段结束 ready={ready} waitedMs={waited}"));
                    st.ready_ms = Some(waited);
                    st.push(
                        "webviews.ready",
                        ready,
                        format!(
                            "mainReady={} overlayReady={} waitedMs={waited}",
                            self.main_ready, self.overlay_ready
                        ),
                    );
                    // 协议 的三条示例：走真实事件桥（状态机 + 覆盖层），不碰鼠标。
                    for ev in selftest::sample_events() {
                        if self.overlay_ready {
                            self.on_cu_event(ev);
                        } else {
                            self.state.apply_event(&ev);
                        }
                    }
                    self.mark_dirty();
                    self.push_state_now();
                    st.phase = Phase::ProbeOverlay1;
                    st.next_at = now + Duration::from_millis(350);
                }
            }
            Phase::ProbeOverlay1 => {
                if now >= st.next_at {
                    win::trace("selftest: 探针 overlay1 发出");
                    self.shot_probe("overlay1", false);
                    st.probe_deadline = Some(now + Duration::from_secs(PROBE_TIMEOUT_SECS));
                    st.phase = Phase::WaitOverlay1;
                }
            }
            Phase::WaitOverlay1 => {
                if let Some(dl) = st.probe_deadline {
                    if now >= dl {
                        st.probe_deadline = None;
                        st.push("overlay.debug1", false, "等待 window.__prismDebug() 回调超时 5s");
                        self.selftest_done_phase(&mut st, now);
                    }
                }
            }
            Phase::ProbeGlowIdleAfter => {
                if now >= st.next_at {
                    // 2s 空闲计时已自然触发：此时验证辉光仍在（agent 思考期间不熄灭）。
                    self.shot_probe("glowIdle", false);
                    st.probe_deadline = Some(now + Duration::from_secs(PROBE_TIMEOUT_SECS));
                    st.phase = Phase::WaitGlowIdle;
                }
            }
            Phase::WaitGlowIdle => {
                if let Some(dl) = st.probe_deadline {
                    if now >= dl {
                        st.probe_deadline = None;
                        st.push("glow.survives_idle_2s", false, "等待 glowIdle 探针超时");
                        self.selftest_done_phase(&mut st, now);
                    }
                }
            }
            Phase::ProbeOverlay2 => {
                if now >= st.next_at {
                    self.shot_probe("overlay2", false);
                    st.probe_deadline = Some(now + Duration::from_secs(PROBE_TIMEOUT_SECS));
                    st.phase = Phase::WaitOverlay2;
                }
            }
            Phase::WaitOverlay2 => {
                if let Some(dl) = st.probe_deadline {
                    if now >= dl {
                        st.probe_deadline = None;
                        st.push("overlay.debug2", false, "等待 window.__prismDebug() 回调超时 5s");
                        self.shot_probe("main", true);
                        st.probe_deadline = Some(now + Duration::from_secs(PROBE_TIMEOUT_SECS));
                        st.phase = Phase::WaitMain;
                    }
                }
            }
            Phase::WaitMain => {
                if let Some(dl) = st.probe_deadline {
                    if now >= dl {
                        st.probe_deadline = None;
                        st.push("main.debug", false, "等待主窗口 window.__prismDebug() 回调超时 5s");
                        st.phase = Phase::Done;
                    }
                }
            }
            Phase::Done => {}
        }
        if st.phase == Phase::Done {
            self.finish_selftest(st);
        } else {
            self.selftest = Some(st);
        }
    }

    /// 空闲探针通过后：只喂 `session.end{reason:done}`（不喂 `__prismReset`），验证辉光自行熄灭并隐藏。
    fn selftest_done_phase(&mut self, st: &mut Selftest, now: Instant) {
        if !st.end_fed {
            st.end_fed = true;
            self.on_cu_event(selftest::end_event());
        }
        st.phase = Phase::ProbeOverlay2;
        st.next_at = now + Duration::from_millis(700);
    }

    fn st_debug(&mut self, which: &str, raw: &str) {
        let Some(mut st) = self.selftest.take() else {
            return;
        };
        let now = Instant::now();
        let debug = selftest::parse_debug(raw);
        win::trace(&format!("selftest: 收到探针 {which}: {}", selftest::truncate(&debug.to_string(), 200)));
        let debug_text = selftest::truncate(&debug.to_string(), 320);
        let basic_ok = debug.is_object() && debug.get("__error").is_none();
        match which {
            "overlay1" => {
                st.debug_overlay1 = Some(debug.clone());
                st.probe_deadline = None;
                let feed_count = debug.get("feedCount").and_then(Value::as_u64).unwrap_or(0);
                let last_event = debug.get("lastEvent").and_then(Value::as_str).unwrap_or("");
                let last_kind = debug.get("lastKind").and_then(Value::as_str).unwrap_or("");
                let visible = debug.get("visible").and_then(Value::as_bool).unwrap_or(false);
                let state_text = debug
                    .get("state")
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "null".to_string());
                st.push("overlay.debug1", basic_ok, format!("debug={debug_text}"));
                st.push(
                    "overlay.feedCount>=3",
                    feed_count >= 3,
                    format!("feedCount={feed_count}"),
                );
                st.push(
                    "overlay.lastEvent==step.begin",
                    last_event == "step.begin",
                    format!("lastEvent={last_event:?}"),
                );
                st.push(
                    "overlay.lastKind==screenshot",
                    last_kind == "screenshot",
                    format!("lastKind={last_kind:?}"),
                );
                st.push(
                    "overlay.visible==true",
                    visible,
                    format!("visible={visible} state={state_text}"),
                );
                // 保持当前活动态（不喂 session.end、不 reset），让 2s 空闲计时器自然跑完再探针。
                st.phase = Phase::ProbeGlowIdleAfter;
                st.next_at = now + Duration::from_millis(2300);
                st.push(
                    "glow.active_on_agent_ops",
                    debug.get("glowActive").and_then(Value::as_bool) == Some(true)
                        && debug.get("glowVisible").and_then(Value::as_bool) == Some(true)
                        && visible,
                    format!("glowActive={:?} glowVisible={:?} glowStage={:?}", debug.get("glowActive"), debug.get("glowVisible"), debug.get("glowStage")),
                );
            }
            "glowIdle" => {
                st.debug_overlay1 = Some(debug.clone());
                st.probe_deadline = None;
                let glow_active = debug.get("glowActive").and_then(Value::as_bool) == Some(true);
                let glow_visible = debug.get("glowVisible").and_then(Value::as_bool) == Some(true);
                let visible_after_idle = debug.get("visible").and_then(Value::as_bool) == Some(true);
                st.push(
                    "glow.survives_idle_2s",
                    glow_active && glow_visible && visible_after_idle && basic_ok,
                    format!("idle 2s 后 glowActive={glow_active} glowVisible={glow_visible} visible={visible_after_idle}"),
                );
                let rr = debug.get("ringRectTest");
                let rc = debug.get("ringRectClampTest");
                let rect_ok = rr.and_then(|v| v.get("w")).and_then(Value::as_i64) == Some(800)
                    && rr.and_then(|v| v.get("h")).and_then(Value::as_i64) == Some(600)
                    && rc.and_then(|v| v.get("x")).and_then(Value::as_i64) == Some(0)
                    && rc.and_then(|v| v.get("y")).and_then(Value::as_i64) == Some(0);
                let wave_count = debug.get("waveCount").and_then(Value::as_u64).unwrap_or(0);
                st.push("glow.wave_layers_built", wave_count == 12, format!("waveCount={wave_count}"));
                let role_cnt = debug.get("cursorRoleCount").and_then(Value::as_u64).unwrap_or(0);
                let cur_ok = role_cnt == 19
                    && debug.get("cursorRole").and_then(Value::as_str).is_some()
                    && debug.get("cursorMapTest").and_then(Value::as_bool) == Some(true);
                st.push("cursor.all_19_shapes_mapped", cur_ok, format!("cursorRoleCount={role_cnt} cursorRole={:?} mapOk={:?}", debug.get("cursorRole"), debug.get("cursorMapTest")));
                let card_ok = debug.get("telemetryOnRight").and_then(Value::as_bool) == Some(true)
                    && debug.get("batchBelowTelemetry").and_then(Value::as_bool) == Some(true);
                st.push("overlay.telemetry_card_top_right", card_ok, format!("right={:?} batchBelow={:?}", debug.get("telemetryOnRight"), debug.get("batchBelowTelemetry")));
                let wave_word_ok = debug.get("waveHalfOpacity").and_then(Value::as_bool) == Some(true)
                    && debug.get("prismAuraOk").and_then(Value::as_bool) == Some(true);
                st.push("overlay.wave_half_and_prism_aura", wave_word_ok, format!("waveHalf={:?} prismAura={:?}", debug.get("waveHalfOpacity"), debug.get("prismAuraOk")));
                st.push("glow.rect_param_extensible", rect_ok, format!("rectTest={rr:?} clampTest={rc:?}"));
                if let Some(owin) = &self.overlay_window {
                    let (cap, outer, client) = win::overlay_frame_probe(owin.hwnd());
                    let (mx, my, mw, mh) = self.overlay_mon_rect;
                    let exact = outer == (mx, my, mx + mw, my + mh) && client == (mx, my);
                    st.push("overlay.no_caption_style", !cap, format!("hasCaption={cap} outer={outer:?} client={client:?}"));
                    st.push("overlay.client_exact_monitor", exact, format!("outer={outer:?} client={client:?} mon=({mx},{my},{mw},{mh})"));
                }
                self.selftest_done_phase(&mut st, now);
            }
            "overlay2" => {
                st.debug_overlay2 = Some(debug.clone());
                st.probe_deadline = None;
                let visible = debug.get("visible").and_then(Value::as_bool);
                let state_text = debug
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let idle = visible == Some(false)
                    || state_text.contains("空闲")
                    || state_text.to_ascii_lowercase().contains("idle");
                st.push("overlay.debug2", basic_ok, format!("debug={debug_text}"));
                let glow_off = debug.get("glowActive").and_then(Value::as_bool) == Some(false)
                    && debug.get("glowOffClass").and_then(Value::as_bool) == Some(true);
                st.push(
                    "overlay.reset_hidden",
                    idle,
                    format!("visible={visible:?} state={state_text:?}"),
                );
                st.push("glow.off_on_done", glow_off, format!("glowActive={:?} glowOffClass={:?}", debug.get("glowActive"), debug.get("glowOffClass")));
                self.eval_overlay(selftest::RESET_JS);
                win::trace("selftest: 探针 main 发出");
                self.shot_probe("main", true);
                st.probe_deadline = Some(now + Duration::from_secs(PROBE_TIMEOUT_SECS));
                st.phase = Phase::WaitMain;
            }
            "main" => {
                st.debug_main = Some(debug.clone());
                st.probe_deadline = None;
                let ready = debug.get("ready").and_then(Value::as_bool).unwrap_or(false);
                let tools_count = debug
                    .get("toolsCount")
                    .and_then(Value::as_u64)
                    .or_else(|| {
                        debug
                            .get("tools")
                            .and_then(Value::as_array)
                            .map(|a| a.len() as u64)
                    })
                    .unwrap_or(0);
                let logs = debug
                    .get("logsReceived")
                    .and_then(Value::as_u64)
                    .or_else(|| {
                        debug
                            .get("logs")
                            .and_then(Value::as_array)
                            .map(|a| a.len() as u64)
                    })
                    .unwrap_or(0);
                let last_text = match debug.get("lastState") {
                    Some(Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                    None => String::new(),
                };
                let backend = self.state.backend.clone();
                let backend_in_state = last_text.contains(&format!("\"backend\":\"{backend}\""))
                    || last_text.contains(&format!("\"backend\": \"{backend}\""))
                    || debug.get("backend").and_then(Value::as_str) == Some(backend.as_str());
                st.push("main.debug", basic_ok, format!("debug={debug_text}"));
                st.push("main.ready", ready, format!("ready={ready}"));
                st.push(
                    "main.toolsCount==18",
                    tools_count == 18,
                    format!("toolsCount={tools_count}"),
                );
                st.push(
                    "main.lastState.backend",
                    backend_in_state,
                    format!(
                        "期望 backend={backend:?}；lastState={}",
                        selftest::truncate(&last_text, 200)
                    ),
                );
                st.push(
                    "main.logsReceived>=3",
                    logs >= 3,
                    format!("logsReceived={logs}"),
                );
                st.phase = Phase::Done;
            }
            _ => {}
        }
        if st.phase == Phase::Done {
            self.finish_selftest(st);
        } else {
            self.selftest = Some(st);
        }
    }

    fn finish_selftest(&mut self, st: Selftest) -> ! {
        win::trace("selftest: 结束，写报告");
        let ok = st.checks.iter().all(|c| c.ok);
        let exit_code = if ok { 0 } else { 1 };
        let report = selftest::build_report(
            ok,
            st.started,
            &self.state.backend,
            self.main_ready,
            self.overlay_ready,
            &st,
            exit_code,
        );
        println!("[selftest] {}", if ok { "PASS" } else { "FAIL" });
        for c in &st.checks {
            println!(
                "[selftest] {} {} — {}",
                if c.ok { "PASS" } else { "FAIL" },
                c.name,
                c.detail
            );
        }
        let passed = st.checks.iter().filter(|c| c.ok).count();
        println!(
            "[selftest] {passed}/{} 检查通过；backend={}",
            st.checks.len(),
            self.state.backend
        );
        match selftest::write_report(&st.out_path, &report) {
            Ok(()) => println!("[selftest] 报告：{}", st.out_path.display()),
            Err(err) => {
                eprintln!("[selftest] {err}");
                let _ = std::io::stdout().flush();
                std::process::exit(2);
            }
        }
        println!("[selftest] exit={exit_code}");
        let _ = std::io::stdout().flush();
        std::process::exit(exit_code);
    }

    pub fn finish_fatal(&mut self, message: &str) -> ! {
        eprintln!("[prism-cu] {message}");
        if let Some(mut st) = self.selftest.take() {
            st.push("ui.init", false, message.to_string());
            let report = selftest::build_report(
                false,
                st.started,
                &self.state.backend,
                self.main_ready,
                self.overlay_ready,
                &st,
                2,
            );
            let _ = selftest::write_report(&st.out_path, &report);
            println!("[selftest] FAIL ui.init — {message}");
            println!("[selftest] 报告：{}", st.out_path.display());
        }
        let _ = std::io::stdout().flush();
        std::process::exit(2);
    }
}

/// 默认报告路径（`--out` 可覆盖）。
pub fn default_selftest_out() -> PathBuf {
    selftest::default_out()
}
