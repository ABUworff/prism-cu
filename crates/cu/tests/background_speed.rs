//! 第 3 批回归：多步短时、提速与后台不抢鼠标 / 不抢输入焦点。
//!
//! 用共享 `MemoryBackend` 包装成 MCP 后端，验证：
//! - 后台/auto 非前台支持点位点击与虚拟移动，不动真实光标、不调用 ensure_foreground_window；
//! - 后台 `prism-type` 带 `ref` 时不调用 `focus()`（SetFocus 会抢焦点），直接走 ValuePattern 目标写入；
//! - `prism-batch` 的 `verify`（light/strict）与步骤级 `waitStableMs` 生效，批量 text 带 ref 免焦点写值。

use std::sync::{Arc, Mutex};

use prism_cu::backend::{CuBackend, LightState, Snapshot};
use prism_cu::mcp::build_server;
use prism_cu::{CuError, MemoryBackend, Session};
use prism_mcp::McpServer;
use prism_cu::ModeHint;
use prism_shared::{Action, MouseButton, Point, Target};
use serde_json::{json, Value};

struct SharedMem {
    inner: Arc<Mutex<MemoryBackend>>,
    background: bool,
}

impl CuBackend for SharedMem {
    fn screen_size(&self) -> (i32, i32) {
        self.inner.lock().unwrap().screen_size()
    }

    fn snapshot(&mut self, include_screenshot: bool) -> Result<Snapshot, CuError> {
        self.inner
            .lock()
            .unwrap()
            .snapshot(include_screenshot)
    }

    fn click(&mut self, x: i32, y: i32, button: MouseButton, count: u32) -> Result<(), CuError> {
        self.inner
            .lock()
            .unwrap()
            .click(x, y, button, count)
    }

    fn move_to(&mut self, x: i32, y: i32) -> Result<(), CuError> {
        self.inner.lock().unwrap().move_to(x, y)
    }

    fn drag(&mut self, from: Point, to: Point) -> Result<(), CuError> {
        self.inner.lock().unwrap().drag(from, to)
    }

    fn scroll(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> Result<(), CuError> {
        self.inner.lock().unwrap().scroll(x, y, dx, dy)
    }

    fn type_text(&mut self, text: &str) -> Result<(), CuError> {
        self.inner.lock().unwrap().type_text(text)
    }

    fn key(&mut self, keys: &str) -> Result<(), CuError> {
        self.inner.lock().unwrap().key(keys)
    }

    fn focus(&mut self, index: usize) -> Result<(), CuError> {
        self.inner.lock().unwrap().focus(index)
    }

    fn light_check(&mut self) -> Result<LightState, CuError> {
        self.inner.lock().unwrap().light_check()
    }

    fn is_background(&self) -> bool {
        self.background
    }

    fn target_foreground(&self) -> bool {
        self.inner.lock().unwrap().target_in_foreground
    }

    fn ensure_foreground_window(&mut self) {
        self.inner.lock().unwrap().ensure_foreground_window();
    }

    fn background_click(
        &mut self,
        index: usize,
        x: i32,
        y: i32,
        button: MouseButton,
        count: u32,
        prefer_uia: bool,
    ) -> Result<&'static str, CuError> {
        self.inner
            .lock()
            .unwrap()
            .background_click(index, x, y, button, count, prefer_uia)
    }

    fn background_point_click(
        &mut self,
        x: i32,
        y: i32,
        button: MouseButton,
        count: u32,
    ) -> Result<&'static str, CuError> {
        self.inner
            .lock()
            .unwrap()
            .background_point_click(x, y, button, count)
    }

    fn background_type(
        &mut self,
        index: Option<usize>,
        text: &str,
    ) -> Result<&'static str, CuError> {
        self.inner.lock().unwrap().background_type(index, text)
    }

    fn background_key(&mut self, keys: &str) -> Result<&'static str, CuError> {
        self.inner.lock().unwrap().background_key(keys)
    }

    fn background_scroll(
        &mut self,
        index: Option<usize>,
        x: i32,
        y: i32,
        dx: i32,
        dy: i32,
    ) -> Result<&'static str, CuError> {
        self.inner
            .lock()
            .unwrap()
            .background_scroll(index, x, y, dx, dy)
    }

    fn background_drag(&mut self, from: Point, to: Point) -> Result<&'static str, CuError> {
        self.inner.lock().unwrap().background_drag(from, to)
    }
}

struct NoisyMouseBackend {
    inner: Arc<Mutex<MemoryBackend>>,
    guard: bool,
}

impl CuBackend for NoisyMouseBackend {
    fn screen_size(&self) -> (i32, i32) { self.inner.lock().unwrap().screen_size() }
    fn snapshot(&mut self, s: bool) -> Result<Snapshot, CuError> { self.inner.lock().unwrap().snapshot(s) }
    fn click(&mut self, x: i32, y: i32, b: MouseButton, c: u32) -> Result<(), CuError> { self.inner.lock().unwrap().click(x, y, b, c) }
    fn move_to(&mut self, x: i32, y: i32) -> Result<(), CuError> { self.inner.lock().unwrap().move_to(x, y) }
    fn drag(&mut self, f: Point, t: Point) -> Result<(), CuError> { self.inner.lock().unwrap().drag(f, t) }
    fn scroll(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> Result<(), CuError> { self.inner.lock().unwrap().scroll(x, y, dx, dy) }
    fn type_text(&mut self, s: &str) -> Result<(), CuError> { self.inner.lock().unwrap().type_text(s) }
    fn key(&mut self, k: &str) -> Result<(), CuError> { self.inner.lock().unwrap().key(k) }
    fn focus(&mut self, i: usize) -> Result<(), CuError> { self.inner.lock().unwrap().focus(i) }
    fn light_check(&mut self) -> Result<LightState, CuError> { self.inner.lock().unwrap().light_check() }
    fn target_foreground(&self) -> bool { true }
    fn poll_user_input(&mut self) -> bool { true }
    fn foreground_guard_enabled(&self) -> bool { self.guard }
}

#[test]
fn foreground_steps_with_guard_ignore_physical_mouse_movement() {
    let mem = Arc::new(Mutex::new(MemoryBackend::new()));
    let backend = NoisyMouseBackend { inner: Arc::clone(&mem), guard: true };
    let mut session = Session::new(Box::new(backend)).with_timing(200, 5);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(session.step(prism_shared::Action::Observe)).expect("observe");
    for i in 0..5u32 {
        rt.block_on(session.run_action(
            Action::Click { target: Target::Point { x: 120 + i as i32, y: 140 }, button: MouseButton::Left },
            prism_cu::StepOptions { mode: ModeHint::Pointer, ..Default::default() },
        )).expect("前台 pointer 步骤不应因用户物理鼠标移动而中断让路");
    }
}

#[test]
fn background_steps_ignore_physical_mouse_movement() {
    let mem = Arc::new(Mutex::new(MemoryBackend::new()));
    let server = build_server(Session::new(Box::new(NoisyMouseBackend { inner: Arc::clone(&mem), guard: false })).with_timing(200, 5));
    let t0 = std::time::Instant::now();
    let out = call_ok(
        &server,
        "prism-batch",
        json!({
            "verify": "light",
            "continueOnError": false,
            "actions": [
                { "kind": "move", "point": { "x": 200, "y": 180 }, "mode": "background" },
                { "kind": "wait", "ms": 90, "mode": "background" },
                { "kind": "move", "point": { "x": 360, "y": 260 }, "mode": "background" },
                { "kind": "wait", "ms": 90, "mode": "background" },
                { "kind": "move", "point": { "x": 480, "y": 320 }, "mode": "background" }
            ]
        }),
    );
    let dt = t0.elapsed();
    assert_eq!(out["applied"], 5, "用户动鼠标时后台批量也必须全部完成：{out}");
    assert_eq!(out["stopped"], false, "后台批量不得因用户鼠标移动而中断：{out}");
    assert!(dt.as_millis() < 3000, "后台批量不应卡在等待用户停手：{dt:?}");
}

fn shared_server(inner: Arc<Mutex<MemoryBackend>>, background: bool) -> McpServer {
    build_server(Session::new(Box::new(SharedMem { inner, background })).with_timing(200, 5))
}

fn call_raw(server: &McpServer, tool: &str, args: Value) -> (bool, Value) {
    let line = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": args }
    })
    .to_string();
    let response = server.handle_line(&line).expect("tools/call 必须有响应");
    let result = &response["result"];
    let is_error = result["isError"].as_bool().unwrap_or(true);
    let text = result["content"][0]["text"].as_str().unwrap_or("");
    let value = serde_json::from_str(text).unwrap_or_else(|_| json!({ "raw": text }));
    (is_error, value)
}

fn call_ok(server: &McpServer, tool: &str, args: Value) -> Value {
    let (is_error, value) = call_raw(server, tool, args);
    assert!(!is_error, "{tool} 失败：{value}");
    value
}

#[test]
fn background_point_click_and_move_never_touch_cursor_or_foreground() {
    let mem = Arc::new(Mutex::new(MemoryBackend::new()));
    mem.lock().unwrap().target_in_foreground = false;
    let server = shared_server(mem.clone(), true);

    call_ok(&server, "prism-look", json!({}));
    let clicked = call_ok(
        &server,
        "prism-click",
        json!({ "point": { "x": 110, "y": 130 }, "mode": "background" }),
    );
    assert_eq!(clicked["background"], true);
    assert_eq!(clicked["mode"], "postmessage");

    let c0 = { let g = mem.lock().unwrap(); (g.cursor.x, g.cursor.y) };
    assert_eq!(c0, (0, 0), "后台点位点击不得移动光标");
    let moved = call_ok(
        &server,
        "prism-move",
        json!({ "point": { "x": 310, "y": 220 }, "mode": "background" }),
    );
    assert!(moved.get("error").is_none(), "后台移动应成功：{moved}");

    let m = mem.lock().unwrap();
    // MemoryBackend 的 cursor 字段模拟虚拟光标位置；真实后端只更新逻辑光标不调 SetCursorPos。
    assert_eq!((m.cursor.x, m.cursor.y), (310, 220));
    assert_eq!(m.clicks, 0, "不得走前台 click()");
    assert_eq!(m.foreground_restore_calls, 0, "不得拉起前台窗口");
    assert!(
        m.background_ops.iter().any(|op| op == "pointclick:110,130"),
        "应产生后台点位点击：{:?}",
        m.background_ops
    );
}

#[test]
fn auto_mode_point_click_backgrounds_without_foreground_restore() {
    let mem = Arc::new(Mutex::new(MemoryBackend::new()));
    mem.lock().unwrap().target_in_foreground = false;
    let server = shared_server(mem.clone(), false);

    call_ok(&server, "prism-look", json!({}));
    let clicked = call_ok(&server, "prism-click", json!({ "x": 115, "y": 125 }));
    assert_eq!(clicked["background"], true);
    assert_eq!(clicked["mode"], "postmessage");
    assert_eq!(mem.lock().unwrap().foreground_restore_calls, 0);

    // 显式 mode=pointer 且目标非前台：必须报 TARGET_NOT_FOREGROUND，且此时才允许拉起前台。
    let (is_error, err) = call_raw(
        &server,
        "prism-click",
        json!({ "x": 115, "y": 125, "mode": "pointer" }),
    );
    assert!(is_error, "显式 pointer 非前台必须拒绝：{err}");
    assert!(err.to_string().contains("TARGET_NOT_FOREGROUND"), "错误应含错误码：{err}");
    assert_eq!(mem.lock().unwrap().foreground_restore_calls, 1);
}

#[test]
fn background_type_with_ref_skips_set_focus_and_batch_ref_writes_target() {
    let mut initial = MemoryBackend::new();
    // 预先把焦点放在「取消」（index=2），测试向「输入内容」（index=3）后台写入时不改变焦点抢占路径。
    for (i, node) in initial.nodes.iter_mut().enumerate() {
        node.focused = i == 2;
    }
    initial.cursor = Point { x: 33, y: 44 };
    let mem = Arc::new(Mutex::new(initial));
    let server = shared_server(mem.clone(), true);

    let look = call_ok(&server, "prism-look", json!({}));
    let input_ref = look["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|el| el["name"] == "输入内容")
        .unwrap()["ref"]
        .as_str()
        .unwrap()
        .to_string();

    let typed = call_ok(
        &server,
        "prism-type",
        json!({ "ref": input_ref, "text": "后台你好", "mode": "background" }),
    );
    assert_eq!(typed["mode"], "uia-value");
    assert_eq!(typed["background"], true);

    // 再来一批带 ref 的批量 text：无需任何 SetFocus，直接对目标下标写值。
    let batch = call_ok(
        &server,
        "prism-batch",
        json!({
            "verify": "light",
            "actions": [
                { "kind": "text", "ref": input_ref, "text": "批内第二行", "mode": "background" },
                { "kind": "key", "keys": "enter", "mode": "background" }
            ]
        }),
    );
    assert_eq!(batch["applied"], 2, "批量两步应全部成功：{batch}");
    assert_eq!(batch["failed"], 0);

    let m = mem.lock().unwrap();
    assert_eq!(m.background_ops.iter().filter(|op| *op == "value:3").count(), 2, "{:?}", m.background_ops);
    assert!(m.keys.iter().any(|k| k.contains("enter")), "批量 key 步骤应投递 enter：{:?}", m.keys);
    assert_eq!((m.cursor.x, m.cursor.y), (33, 44), "后台输入/批量不得移动真实光标");
    assert_eq!(m.foreground_restore_calls, 0);
}

#[test]
fn batch_verify_modes_and_step_wait_stable_ms_are_accepted() {
    let mem = Arc::new(Mutex::new(MemoryBackend::new()));
    let server = shared_server(mem, true);

    call_ok(&server, "prism-look", json!({}));
    let strict = call_ok(
        &server,
        "prism-batch",
        json!({
            "verify": "strict",
            "actions": [
                { "kind": "click", "point": { "x": 110, "y": 130 }, "waitStableMs": 0 },
                { "kind": "wait", "ms": 20 }
            ]
        }),
    );
    assert_eq!(strict["applied"], 2, "strict + 步骤覆盖 waitStableMs=0 应可用：{strict}");

    let light = call_ok(
        &server,
        "prism-batch",
        json!({
            "verify": "light",
            "actions": [
                { "kind": "click", "point": { "x": 250, "y": 130 } }
            ]
        }),
    );
    assert_eq!(light["applied"], 1);

    let (is_error, bad) = call_raw(
        &server,
        "prism-batch",
        json!({ "verify": "bogus", "actions": [{ "kind": "wait", "ms": 1 }] }),
    );
    assert!(is_error, "非法 verify 必须报错：{bad}");
}

#[cfg(all(feature = "native", target_os = "windows"))]
mod native_bg_tests {
    use std::time::Duration;
    use prism_cu::ModeHint;
    use prism_shared::Action;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    #[link(name = "kernel32")]
    extern "system" { fn GetModuleHandleW(name: *const u16) -> isize; }
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowExW,
        GetForegroundWindow, GetMessageW, GetWindowRect, GetWindowTextW, RegisterClassW,
        ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW, ES_MULTILINE, MSG,
        SW_SHOWNOACTIVATE, WNDCLASSW, WINDOW_STYLE, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };
    use windows::core::{w, PCWSTR};

    unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        DefWindowProcW(hwnd, msg, wp, lp)
    }

    fn spawn_win32_window() -> u64 {
        let (tx, rx) = std::sync::mpsc::channel::<u64>();
        std::thread::spawn(move || unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_MULTITHREADED,
            );
            let hinst = GetModuleHandleW(std::ptr::null());
            let class_name: Vec<u16> = "PrismB3NativeTestCls".encode_utf16().chain(Some(0)).collect();
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wnd_proc),
                hInstance: windows::Win32::Foundation::HINSTANCE(hinst as *mut core::ffi::c_void),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let title: Vec<u16> = "PrismB3NativeTest".encode_utf16().chain(Some(0)).collect();
            let hwnd = CreateWindowExW(
                Default::default(),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_OVERLAPPEDWINDOW,
                150, 150, 520, 380,
                None, None, Some(windows::Win32::Foundation::HINSTANCE(hinst as *mut core::ffi::c_void)), None,
            ).unwrap();
            let edit = CreateWindowExW(
                Default::default(),
                w!("EDIT"),
                PCWSTR::null(),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_MULTILINE as u32),
                20, 20, 460, 300,
                Some(hwnd), None, Some(windows::Win32::Foundation::HINSTANCE(hinst as *mut core::ffi::c_void)), None,
            ).unwrap();
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = tx.send(hwnd.0 as usize as u64);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = DestroyWindow(hwnd);
        });
        rx.recv_timeout(Duration::from_secs(5)).expect("window created")
    }

    #[test]
    fn native_background_wm_settext_and_type_do_not_steal_foreground() {
        let hwnd_u64 = spawn_win32_window();
        let hwnd = HWND(hwnd_u64 as *mut core::ffi::c_void);
        let edit_hwnd = unsafe { FindWindowExW(Some(hwnd), None, w!("EDIT"), None) }.unwrap();
        let mut er = RECT::default();
        unsafe { GetWindowRect(edit_hwnd, &mut er).unwrap(); }
        let ex = (er.left + er.right) / 2;
        let ey = (er.top + er.bottom) / 2;
        let pid = std::process::id();

        assert!(prism_cu::uia::set_edit_text_messages(hwnd_u64, Some((ex, ey)), pid, "msg-write-ok"));
        let mut buf = vec![0u16; 256];
        let got = unsafe { GetWindowTextW(edit_hwnd, &mut buf) };
        let text = String::from_utf16_lossy(&buf[..got.max(0) as usize]);
        assert!(text.contains("msg-write-ok"), "EDIT 内容不符：{text}");

        let fg0 = unsafe { GetForegroundWindow() };
        let mut session = prism_cu::Session::new(Box::new(prism_cu::native::NativeDesktop::new().unwrap()));
        session.attach(pid, Some(hwnd_u64), true).expect("attach");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(session.step(Action::Observe)).expect("observe");
        let edit_idx = session.current_elements().iter()
            .find(|e| e.role.to_ascii_lowercase().contains("text") || e.role.eq_ignore_ascii_case("edit"))
            .map(|e| e.index as usize);
        assert!(edit_idx.is_some(), "应找到文本输入元素");
        session.set_input_target_index(edit_idx);
        let out = rt.block_on(session.run_action(
            Action::Type { text: "native-bg-ok".to_string() },
            prism_cu::StepOptions { mode: ModeHint::Background, ..Default::default() },
        ));
        let (method, elapsed) = out.as_ref().map(|o| (o.method, o.elapsed_ms)).unwrap_or(("err", 0));
        println!("native bg type method={method} elapsed={elapsed}ms");
        assert!(out.is_ok(), "后台 type 失败：{:?}", out.err());
        let fg1 = unsafe { GetForegroundWindow() };
        assert_eq!(fg0, fg1, "后台输入不得改变前台窗口");

        unsafe { let _ = DestroyWindow(hwnd); }
    }
}
