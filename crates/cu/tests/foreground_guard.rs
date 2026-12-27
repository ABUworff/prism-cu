//! 前台防抢模式的真实窗口验证（需 `--features native`，仅 Windows）。

#![cfg(all(feature = "native", target_os = "windows"))]

use prism_cu::{ModeHint, StepOptions};
use prism_shared::{Action, MouseButton, Target};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetWindowRect, GetWindowTextW, RegisterClassW, ShowWindow,
    TranslateMessage, BS_PUSHBUTTON, CS_HREDRAW, CS_VREDRAW, ES_MULTILINE, MSG, SW_SHOW,
    SW_SHOWNOACTIVATE, WNDCLASSW, WINDOW_STYLE, WM_COMMAND, WS_CHILD, WS_OVERLAPPEDWINDOW,
    WS_VISIBLE,
};

static BUTTON_CLICKS: AtomicUsize = AtomicUsize::new(0);

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> isize;
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_COMMAND {
        BUTTON_CLICKS.fetch_add(1, Ordering::SeqCst);
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

struct TestWindow {
    hwnd: u64,
    button: u64,
    edit: u64,
}

fn spawn_window(class_suffix: &str, x: i32, y: i32) -> TestWindow {
    let (tx, rx) = std::sync::mpsc::channel::<TestWindow>();
    let suffix = class_suffix.to_string();
    std::thread::spawn(move || unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_MULTITHREADED,
        );
        let hinst = GetModuleHandleW(std::ptr::null());
        let class_name: Vec<u16> = format!("PrismFgGuard{suffix}")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: windows::Win32::Foundation::HINSTANCE(hinst as *mut core::ffi::c_void),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let title: Vec<u16> = format!("PrismFgWindow{suffix}")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let hwnd = CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            x,
            y,
            460,
            340,
            None,
            None,
            Some(windows::Win32::Foundation::HINSTANCE(hinst as *mut core::ffi::c_void)),
            None,
        )
        .unwrap();
        let button = CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            w!("TargetButton"),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            20,
            20,
            180,
            44,
            Some(hwnd),
            None,
            Some(windows::Win32::Foundation::HINSTANCE(hinst as *mut core::ffi::c_void)),
            None,
        )
        .unwrap();
        let edit = CreateWindowExW(
            Default::default(),
            w!("EDIT"),
            PCWSTR::null(),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_MULTILINE as u32),
            20,
            84,
            410,
            200,
            Some(hwnd),
            None,
            Some(windows::Win32::Foundation::HINSTANCE(hinst as *mut core::ffi::c_void)),
            None,
        )
        .unwrap();
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = tx.send(TestWindow {
            hwnd: hwnd.0 as usize as u64,
            button: button.0 as usize as u64,
            edit: edit.0 as usize as u64,
        });
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = DestroyWindow(hwnd);
    });
    rx.recv_timeout(Duration::from_secs(5)).expect("window created")
}

fn center_dip(hwnd_id: u64, scale: f64) -> (i32, i32) {
    let hwnd = HWND(hwnd_id as *mut core::ffi::c_void);
    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut r).unwrap() };
    let cx = ((r.left + r.right) / 2) as f64;
    let cy = ((r.top + r.bottom) / 2) as f64;
    ((cx / scale).round() as i32, (cy / scale).round() as i32)
}

#[test]
fn native_pointer_real_click_and_type_work_without_stealing_user_context() {
    let target = spawn_window("Target", 120, 120);
    let user_win = spawn_window("User", 760, 260);
    let pid = std::process::id();
    let target_hwnd = HWND(target.hwnd as *mut core::ffi::c_void);

    unsafe { ShowWindow(HWND(user_win.hwnd as *mut core::ffi::c_void), SW_SHOW) };
    assert!(prism_cu::uia::force_foreground_window(user_win.hwnd));
    std::thread::sleep(Duration::from_millis(80));


    let mut session = prism_cu::Session::new(Box::new(prism_cu::native::NativeDesktop::new().unwrap()));
    session
        .attach(pid, Some(target.hwnd), false)
        .expect("attach target");

    // attach 后模拟用户切回自己的窗口：目标此时可见但不在前台。
    assert!(prism_cu::uia::force_foreground_window(user_win.hwnd));
    std::thread::sleep(Duration::from_millis(80));

    let scale = prism_cu::uia::dpi_scale(target.hwnd);
    let (bx, by) = center_dip(target.button, scale);
    let (ex, ey) = center_dip(target.edit, scale);

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(session.step(Action::Observe)).expect("observe");

    let before_clicks = BUTTON_CLICKS.load(Ordering::SeqCst);
    let fg_before_click = unsafe { GetForegroundWindow() };
    let cursor_before_click = {
        let mut p = windows::Win32::Foundation::POINT::default();
        unsafe { GetCursorPos(&mut p).unwrap() };
        (p.x, p.y)
    };
    let clicked = rt.block_on(session.run_action(
        Action::Click {
            target: Target::Point { x: bx, y: by },
            button: MouseButton::Left,
        },
        StepOptions { mode: ModeHint::Pointer, ..Default::default() },
    ));
    assert!(clicked.is_ok(), "pointer 真鼠标借道点击应成功：{:?}", clicked.err());
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        BUTTON_CLICKS.load(Ordering::SeqCst),
        before_clicks + 1,
        "自绘/标准按钮应收到真实点击 WM_COMMAND"
    );

    let mut after_cursor = windows::Win32::Foundation::POINT::default();
    unsafe { GetCursorPos(&mut after_cursor).unwrap() };
    assert!(
        (after_cursor.x - cursor_before_click.0).abs() <= 40
            && (after_cursor.y - cursor_before_click.1).abs() <= 40,
        "点击归位后真实光标应回到借道起点附近，借道前 ({},{}) 现 ({},{})",
        cursor_before_click.0,
        cursor_before_click.1,
        after_cursor.x,
        after_cursor.y
    );
    assert_eq!(
        unsafe { GetForegroundWindow() },
        fg_before_click,
        "pointer 借道点击完成后应把前台还给借道前的前台窗口"
    );

    // 目标非前台时 pointer 打字：自动拉前台并粘贴进目标 EDIT。
    let typed = rt.block_on(session.run_action(
        Action::Click {
            target: Target::Point { x: ex, y: ey },
            button: MouseButton::Left,
        },
        StepOptions { mode: ModeHint::Pointer, ..Default::default() },
    ));
    assert!(typed.is_ok(), "聚焦 EDIT 失败：{:?}", typed.err());
    let fg_before_type = unsafe { GetForegroundWindow() };
    let typed = rt.block_on(session.run_action(
        Action::Type { text: "guard-type-ok".to_string() },
        StepOptions { mode: ModeHint::Pointer, ..Default::default() },
    ));
    assert!(typed.is_ok(), "pointer 打字应成功：{:?}", typed.err());
    std::thread::sleep(Duration::from_millis(120));

    let mut buf = vec![0u16; 512];
    let len = unsafe { GetWindowTextW(HWND(target.edit as *mut core::ffi::c_void), &mut buf) };
    let text = String::from_utf16_lossy(&buf[..len.max(0) as usize]);
    assert!(text.contains("guard-type-ok"), "目标 EDIT 应包含输入文本，实际：{text:?}");
    assert_eq!(unsafe { GetForegroundWindow() }, fg_before_type, "打字完成后前台不应被改写");

    unsafe {
        let _ = DestroyWindow(target_hwnd);
        let _ = DestroyWindow(HWND(user_win.hwnd as *mut core::ffi::c_void));
    }
}
