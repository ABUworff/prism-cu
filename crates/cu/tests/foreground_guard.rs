//! 前台防抢模式的真实窗口验证（需 `--features native`，仅 Windows）。

#![cfg(all(feature = "native", target_os = "windows"))]

use prism_cu::{ModeHint, StepOptions};
use prism_shared::{Action, MouseButton, Target};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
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
/// 前台借道测试都会切换前台窗口与光标，串行执行避免互相干扰。
static NATIVE_TEST_LOCK: Mutex<()> = Mutex::new(());

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> isize;
}

#[link(name = "imm32")]
extern "system" {
    fn ImmAssociateContextEx(hwnd: HWND, himc: *mut core::ffi::c_void, flags: u32) -> i32;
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
        // 测试断言纯 ASCII 字符，解绑系统中文输入法避免字母进入拼音候选缓冲不提交。
        let _ = ImmAssociateContextEx(edit, std::ptr::null_mut(), 0);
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
    let _serial = NATIVE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let target = spawn_window("Target", 120, 120);
    let user_win = spawn_window("User", 760, 260);
    let pid = std::process::id();
    let target_hwnd = HWND(target.hwnd as *mut core::ffi::c_void);

    unsafe {
        let _ = ShowWindow(HWND(user_win.hwnd as *mut core::ffi::c_void), SW_SHOW);
    }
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

fn edit_text(hwnd_id: u64) -> String {
    let hwnd = HWND(hwnd_id as *mut core::ffi::c_void);
    let mut buf = vec![0u16; 1024];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..len.max(0) as usize])
}

fn send_simulated_user_key(vk: u16) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, VIRTUAL_KEY, KEYBDINPUT, KEYEVENTF_KEYUP,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{MapVirtualKeyW, MAPVK_VK_TO_VSC};
    let scan = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) } as u16;
    let make = |up: bool| windows::Win32::UI::Input::KeyboardAndMouse::INPUT {
        r#type: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD,
        Anonymous: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: if up { KEYEVENTF_KEYUP } else { Default::default() },
                time: 0,
                dwExtraInfo: 0, // 无 PRISM_EXTRA_INFO 标记，代表用户物理按键
            },
        },
    };
    let inputs = [make(false), make(true)];
    unsafe {
        let sent = SendInput(&inputs, std::mem::size_of::<windows::Win32::UI::Input::KeyboardAndMouse::INPUT>() as i32);
        assert_eq!(sent, 2, "模拟用户键 SendInput 应完整注入 2 个事件");
    }
}

#[test]
fn native_keyboard_guard_stashes_user_keys_and_replays_to_user_window() {
    use prism_shared::Point;

    let _serial = NATIVE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let target = spawn_window("KbTarget", 110, 110);
    let user_win = spawn_window("KbUser", 780, 260);
    let scale = prism_cu::uia::dpi_scale(target.hwnd);

    // 激活用户窗口并用真鼠标点击其 EDIT，确保焦点在用户窗口的 EDIT 内。
    assert!(prism_cu::uia::force_foreground_window(user_win.hwnd));
    std::thread::sleep(Duration::from_millis(60));
    let (ux, uy) = center_dip(user_win.edit, scale);
    let scale_px = |v: i32| (f64::from(v) * scale).round() as i32;
    let _ = prism_cu::input::click_at(
        Point { x: scale_px(ux), y: scale_px(uy) },
        MouseButton::Left,
        1,
    );
    assert!(prism_cu::uia::focus_hwnd_by_id(user_win.edit));
    std::thread::sleep(Duration::from_millis(60));

    assert!(prism_cu::clipboard::write_text("agent-paste-ok").is_ok());
    let prev_fg = Some(user_win.hwnd);

    let guarded = prism_cu::input::with_keyboard_guard(prev_fg, 80, || {
        // 把目标 EDIT 拉到前台并借道点击聚焦，模拟 agent 前台输入前的准备。
        if let Some(bound_hwnd) = u64::try_from(target.hwnd).ok() {
            prism_cu::uia::activate(bound_hwnd)?;
        }
        std::thread::sleep(Duration::from_millis(40));
        let (tx, ty) = center_dip(target.edit, scale);
        prism_cu::input::click_at(
            Point { x: scale_px(tx), y: scale_px(ty) },
            MouseButton::Left,
            1,
        )?;
        std::thread::sleep(Duration::from_millis(20));

        // 模拟用户在 agent 打字期间敲了 x、z（没有 PRISM_EXTRA_INFO 标记，应被钩子暂存）。
        send_simulated_user_key(u16::from(b'X'));
        send_simulated_user_key(u16::from(b'Z'));
        std::thread::sleep(Duration::from_millis(30));

        // agent 发送自己的 Ctrl+V 粘贴（带 PRISM_EXTRA_INFO 标记，应直接放行给目标窗口）。
        if unsafe { GetForegroundWindow() } != HWND(target.hwnd as *mut core::ffi::c_void) {
            return Err(prism_cu::CuError::BackendUnavailable("测试期间前台被外部切走".into()));
        }
        prism_cu::input::press_ctrl_v()?;
        std::thread::sleep(Duration::from_millis(120));
        Ok(())
    });
    assert!(guarded.is_ok(), "键盘守护执行失败：{guarded:?}");
    std::thread::sleep(Duration::from_millis(100));

    let target_text = edit_text(target.edit);
    let user_text = edit_text(user_win.edit);
    let fg_after = unsafe { GetForegroundWindow() };

    assert!(
        target_text.contains("agent-paste-ok"),
        "目标 EDIT 应收到 agent 粘贴内容，实际：{target_text:?}"
    );
    assert!(
        !target_text.contains('x') && !target_text.contains('z'),
        "用户物理键不得串进 agent 目标窗口，目标实际内容：{target_text:?}"
    );
    let pos_x = user_text.find('x');
    let pos_z = user_text.find('z');
    assert!(
        pos_x.is_some() && pos_z.is_some() && pos_x < pos_z,
        "暂存的用户按键应在归还前台后按序重放进用户窗口，用户 EDIT 实际内容：{user_text:?}"
    );
    assert_eq!(
        fg_after,
        HWND(user_win.hwnd as *mut core::ffi::c_void),
        "键盘守护结束后前台应归还用户原窗口"
    );

    unsafe {
        let _ = DestroyWindow(HWND(target.hwnd as *mut core::ffi::c_void));
        let _ = DestroyWindow(HWND(user_win.hwnd as *mut core::ffi::c_void));
    }
}

/// 硬件级并发压测（需显式 --ignored 运行，运行期间请让出键盘鼠标以免真人按键混入测试窗口）。
/// 模拟用户持续敲物理键的同时，agent 对另一窗口做 pointer 点击 / 打字 / 组合键借道，
/// 验证模拟键按序到达用户窗口、目标窗口零串入、agent 任务全部完成。
#[test]
#[ignore]
fn native_concurrent_user_typing_survives_agent_borrows_without_loss_or_cross_talk() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    let _serial = NATIVE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let user_win = spawn_window("ConcU", 60, 100);
    let target = spawn_window("ConcT", 720, 100);
    let scale = prism_cu::uia::dpi_scale(target.hwnd);
    let scale_px = |v: i32| (f64::from(v) * scale).round() as i32;
    let (bx, by) = center_dip(target.button, scale);
    let (ex, ey) = center_dip(target.edit, scale);

    let mut session = prism_cu::Session::new(Box::new(
        prism_cu::native::NativeDesktop::new().unwrap(),
    ));
    session
        .attach(std::process::id(), Some(target.hwnd), false)
        .expect("attach target");

    assert!(prism_cu::uia::force_foreground_window(user_win.hwnd));
    std::thread::sleep(Duration::from_millis(50));
    assert!(prism_cu::uia::focus_hwnd_by_id(user_win.edit));
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(
        unsafe { GetForegroundWindow() },
        HWND(user_win.hwnd as *mut core::ffi::c_void)
    );

    let sent = Arc::new(AtomicUsize::new(0));
    let stop_sim = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sim_handle = {
        let sent = Arc::clone(&sent);
        let stop_sim = Arc::clone(&stop_sim);
        std::thread::spawn(move || {
            let vks = [u16::from(b'B'), u16::from(b'C'), u16::from(b'F'), u16::from(b'G')];
            let mut i = 0usize;
            while !stop_sim.load(Ordering::SeqCst) {
                send_simulated_user_key(vks[i % vks.len()]);
                sent.fetch_add(1, Ordering::SeqCst);
                i += 1;
                std::thread::sleep(Duration::from_millis(32));
            }
        })
    };

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let before_clicks = BUTTON_CLICKS.load(Ordering::SeqCst);
    let mut agent_ok = 0usize;
    let mut agent_total = 0usize;
    for _round in 0..4 {
        let actions = [
            (Action::Click {
                target: Target::Point { x: scale_px(bx), y: scale_px(by) },
                button: MouseButton::Left,
            }, ModeHint::Pointer),
            (Action::Click {
                target: Target::Point { x: scale_px(ex), y: scale_px(ey) },
                button: MouseButton::Left,
            }, ModeHint::Pointer),
            (Action::Type { text: "Q".to_string() }, ModeHint::Pointer),
            (Action::Key { keys: "right".to_string() }, ModeHint::Auto),
        ];
        for (act, mode) in actions {
            agent_total += 1;
            if rt.block_on(session.run_action(act, StepOptions { mode, ..Default::default() })).is_ok() {
                agent_ok += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    std::thread::sleep(Duration::from_millis(150));
    stop_sim.store(true, Ordering::SeqCst);
    sim_handle.join().unwrap();
    std::thread::sleep(Duration::from_millis(150));

    let user_text = edit_text(user_win.edit);
    let target_text = edit_text(target.edit);
    let fg_end = unsafe { GetForegroundWindow() };
    let clicks_delta = BUTTON_CLICKS.load(Ordering::SeqCst) - before_clicks;

    unsafe {
        let _ = DestroyWindow(HWND(target.hwnd as *mut core::ffi::c_void));
        let _ = DestroyWindow(HWND(user_win.hwnd as *mut core::ffi::c_void));
    }

    let total_sent = sent.load(Ordering::SeqCst);
    // 期望循环序列的有序贪心子序列匹配：滤掉真人偶然敲入的少量杂字后，精确检验模拟键的相对顺序与数量。
    let seq = ['b', 'c', 'f', 'g'];
    let mut expect_pos = 0usize;
    for ch in user_text.chars() {
        if expect_pos < total_sent && ch == seq[expect_pos % 4] {
            expect_pos += 1;
        }
    }
    let missed = total_sent.saturating_sub(expect_pos);
    eprintln!(
        "[conc] agent_ok={}/{} sim_sent={} matched_in_order={} missed={} leaked_to_target={} fg_is_user={}",
        agent_ok, agent_total, total_sent, expect_pos, missed,
        target_text.chars().filter(|c| matches!(c, 'b' | 'c' | 'f' | 'g')).count(),
        fg_end == HWND(user_win.hwnd as *mut core::ffi::c_void),
    );

    assert_eq!(agent_ok, agent_total, "agent 前台动作应全部成功");
    assert_eq!(fg_end, HWND(user_win.hwnd as *mut core::ffi::c_void));
    assert!(
        !target_text.contains(['b', 'c', 'f', 'g']),
        "模拟用户物理键不得串入 agent 目标窗口，目标文本：{target_text:?}"
    );
    assert!(
        missed <= (total_sent / 20).max(3),
        "模拟用户键按序到达数 {} 低于发送数 {}（丢失/乱序 {} 个）；user_text={:?}", expect_pos, total_sent, missed, user_text
    );
    assert!(clicks_delta >= 4);
}
