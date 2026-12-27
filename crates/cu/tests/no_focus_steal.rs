//! 零焦点抢占回归：点击与打字全程不改变用户前台窗口，也不转移用户输入框的键盘焦点。
//! 运行需 `--features native`（仅 Windows）。

#![cfg(all(feature = "native", target_os = "windows"))]

use prism_cu::{ModeHint, StepOptions};
use prism_shared::{Action, MouseButton, Target};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
    GetGUIThreadInfo, GetMessageW, GetWindowRect, GetWindowThreadProcessId, PostMessageW, RegisterClassW,
    SendMessageTimeoutW, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
    BS_PUSHBUTTON, CS_HREDRAW, CS_VREDRAW, ES_MULTILINE, GWLP_ID, GUITHREADINFO, HWND_NOTOPMOST,
    HWND_TOPMOST, MSG, GetSystemMetrics, SM_CXSCREEN, SMTO_ABORTIFHUNG, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SW_SHOWNOACTIVATE, WNDCLASSW, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_GETTEXT, WM_GETTEXTLENGTH,
    WM_LBUTTONDOWN, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

static STD_CLICKS: AtomicUsize = AtomicUsize::new(0);
static CUSTOM_DOWN: AtomicUsize = AtomicUsize::new(0);
static STUBBORN_DOWN: AtomicUsize = AtomicUsize::new(0);
static STUBBORN_SETFOCUS: AtomicUsize = AtomicUsize::new(0);
static TEST_LOCK: Mutex<()> = Mutex::new(());

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> isize;
}

#[link(name = "imm32")]
extern "system" {
    fn ImmAssociateContextEx(hwnd: HWND, himc: *mut core::ffi::c_void, flags: u32) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn SetFocus(hwnd: HWND) -> HWND;
}

unsafe extern "system" fn main_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_COMMAND && (wp.0 & 0xffff) == 1 {
        STD_CLICKS.fetch_add(1, Ordering::SeqCst);
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

unsafe extern "system" fn canvas_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_LBUTTONDOWN {
        CUSTOM_DOWN.fetch_add(1, Ordering::SeqCst);
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

unsafe extern "system" fn stubborn_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_LBUTTONDOWN {
        STUBBORN_DOWN.fetch_add(1, Ordering::SeqCst);
        // 模拟自绘控件在鼠标按下时主动调用 SetFocus 拽走键盘焦点
        STUBBORN_SETFOCUS.fetch_add(1, Ordering::SeqCst);
        let _ = SetFocus(hwnd);
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

struct WinSet {
    root: u64,
    btn: u64,
    edit: u64,
    canvas: u64,
    stubborn: u64,
}

fn to_hwnd(id: u64) -> HWND {
    HWND(id as *mut core::ffi::c_void)
}

fn spawn_set(suffix: &str, x: i32, y: i32, width: i32, height: i32) -> WinSet {
    let (tx, rx) = std::sync::mpsc::channel::<WinSet>();
    let suffix = suffix.to_string();
    std::thread::spawn(move || unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let hinstance = windows::Win32::Foundation::HINSTANCE(hinst as *mut core::ffi::c_void);
        for (kind, proc_fn) in [
            ("Main", Some(main_proc as unsafe extern "system" fn(_, _, _, _) -> _)),
            ("Canvas", Some(canvas_proc as _)),
            ("Stubborn", Some(stubborn_proc as _)),
        ] {
            let name: Vec<u16> = format!("A5{kind}{suffix}").encode_utf16().chain(Some(0)).collect();
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: proc_fn,
                hInstance: hinstance,
                lpszClassName: PCWSTR(name.as_ptr()),
                ..Default::default()
            };
            RegisterClassW(&wc);
        }
        let cname: Vec<u16> = format!("A5Main{suffix}").encode_utf16().chain(Some(0)).collect();
        let root = CreateWindowExW(
            Default::default(),
            PCWSTR(cname.as_ptr()),
            w!("ZeroFocusWindow"),
            WS_OVERLAPPEDWINDOW,
            x,
            y,
            width,
            height,
            None,
            None,
            Some(hinstance),
            None,
        )
        .unwrap();
        let mk = |cls: PCWSTR, wx: WINDOW_STYLE, px: i32, py: i32, pw: i32, ph: i32| {
            CreateWindowExW(
                Default::default(),
                cls,
                PCWSTR::null(),
                wx,
                px,
                py,
                pw,
                ph,
                Some(root),
                None,
                Some(hinstance),
                None,
            )
            .unwrap()
        };
        let btn = mk(
            w!("BUTTON"),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            20,
            20,
            180,
            44,
        );
        SetWindowLongPtrW(btn, GWLP_ID, 1);
        let edit = mk(
            w!("EDIT"),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_MULTILINE as u32),
            20,
            80,
            440,
            90,
        );
        // 测试断言 ASCII 文本，解绑系统中文输入法避免字母滞留拼音组词缓冲
        ImmAssociateContextEx(edit, std::ptr::null_mut(), 0);
        let canvas_c: Vec<u16> = format!("A5Canvas{suffix}").encode_utf16().chain(Some(0)).collect();
        let canvas = mk(PCWSTR(canvas_c.as_ptr()), WS_CHILD | WS_VISIBLE, 20, 180, 200, 60);
        let stubborn_c: Vec<u16> = format!("A5Stubborn{suffix}")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let stubborn = mk(PCWSTR(stubborn_c.as_ptr()), WS_CHILD | WS_VISIBLE, 240, 180, 200, 60);
        let _ = ShowWindow(root, SW_SHOWNOACTIVATE);
        tx.send(WinSet {
            root: root.0 as usize as u64,
            btn: btn.0 as usize as u64,
            edit: edit.0 as usize as u64,
            canvas: canvas.0 as usize as u64,
            stubborn: stubborn.0 as usize as u64,
        })
        .unwrap();
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = DestroyWindow(root);
    });
    rx.recv_timeout(Duration::from_secs(5)).expect("window created")
}

fn close_set(win: &WinSet) {
    unsafe {
        let _ = PostMessageW(Some(to_hwnd(win.root)), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}


fn describe_point_owner(px: i32, py: i32) -> String {
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetAncestor, GetWindowTextW, GetWindowThreadProcessId, WindowFromPoint, GA_ROOT,
        };
        let hit = WindowFromPoint(windows::Win32::Foundation::POINT { x: px, y: py });
        if hit.0.is_null() {
            return "null".into();
        }
        let root = GetAncestor(hit, GA_ROOT);
        let mut pid = 0u32;
        GetWindowThreadProcessId(root, Some(&mut pid));
        let mut buf = [0u16; 128];
        let n = GetWindowTextW(root, &mut buf);
        let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        format!("hit={:?} root={:?} pid={} title={title:?}", hit.0, root.0, pid)
    }
}

fn center_px(hwnd_id: u64) -> (i32, i32) {
    let mut r = RECT::default();
    unsafe { GetWindowRect(to_hwnd(hwnd_id), &mut r).unwrap() };
    ((r.left + r.right) / 2, (r.top + r.bottom) / 2)
}

fn center_dip(hwnd_id: u64, scale: f64) -> (i32, i32) {
    let (cx, cy) = center_px(hwnd_id);
    ((f64::from(cx) / scale).round() as i32, (f64::from(cy) / scale).round() as i32)
}

fn dip_to_px(x: i32, y: i32, scale: f64) -> (i32, i32) {
    ((f64::from(x) * scale).round() as i32, (f64::from(y) * scale).round() as i32)
}

fn current_focus_hwnd() -> u64 {
    unsafe {
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(0, &mut info).is_ok() {
            return info.hwndFocus.0 as usize as u64;
        }
    }
    0
}

fn edit_text(id: u64) -> String {
    unsafe {
        let h = to_hwnd(id);
        let mut len_res = 0usize;
        let _ = SendMessageTimeoutW(
            h,
            WM_GETTEXTLENGTH,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            300,
            Some(&mut len_res),
        );
        let mut buf = vec![0u16; len_res + 2];
        let mut got = 0usize;
        let _ = SendMessageTimeoutW(
            h,
            WM_GETTEXT,
            WPARAM(buf.len()),
            LPARAM(buf.as_mut_ptr() as isize),
            SMTO_ABORTIFHUNG,
            300,
            Some(&mut got),
        );
        String::from_utf16_lossy(&buf[..got.min(buf.len())])
    }
}

fn window_pid(id: u64) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(to_hwnd(id), Some(&mut pid)) };
    pid
}

struct FocusMonitor {
    stop: std::sync::Arc<AtomicBool>,
    fg_bad: std::sync::Arc<AtomicUsize>,
    focus_bad: std::sync::Arc<AtomicUsize>,
    samples: std::sync::Arc<AtomicUsize>,
    last_fg: std::sync::Arc<AtomicU64>,
    last_focus: std::sync::Arc<AtomicU64>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl FocusMonitor {
    fn start(expected_root: u64, expected_focus: u64) -> Self {
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let fg_bad = std::sync::Arc::new(AtomicUsize::new(0));
        let focus_bad = std::sync::Arc::new(AtomicUsize::new(0));
        let samples = std::sync::Arc::new(AtomicUsize::new(0));
        let last_fg = std::sync::Arc::new(AtomicU64::new(0));
        let last_focus = std::sync::Arc::new(AtomicU64::new(0));
        let handle = {
            let stop = std::sync::Arc::clone(&stop);
            let fg_bad = std::sync::Arc::clone(&fg_bad);
            let focus_bad = std::sync::Arc::clone(&focus_bad);
            let samples = std::sync::Arc::clone(&samples);
            let last_fg = std::sync::Arc::clone(&last_fg);
            let last_focus = std::sync::Arc::clone(&last_focus);
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let fg = unsafe { GetForegroundWindow() }.0 as usize as u64;
                    let fc = current_focus_hwnd();
                    if fg != expected_root {
                        fg_bad.fetch_add(1, Ordering::SeqCst);
                        last_fg.store(fg, Ordering::SeqCst);
                    }
                    if fc != expected_focus {
                        focus_bad.fetch_add(1, Ordering::SeqCst);
                        last_focus.store(fc, Ordering::SeqCst);
                    }
                    samples.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
        };
        Self {
            stop,
            fg_bad,
            focus_bad,
            samples,
            last_fg,
            last_focus,
            handle: Some(handle),
        }
    }

    fn assert_clean(&mut self, label: &str) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        assert_eq!(
            self.fg_bad.load(Ordering::SeqCst),
            0,
            "{label}：监视期间出现前台切换！最后一次异常前台 hwnd={:#x}，异常次数={}，采样总数={}",
            self.last_fg.load(Ordering::SeqCst),
            self.fg_bad.load(Ordering::SeqCst),
            self.samples.load(Ordering::SeqCst),
        );
        assert_eq!(
            self.focus_bad.load(Ordering::SeqCst),
            0,
            "{label}：监视期间出现键盘焦点切换！异常焦点次数={}，采样总数={}，最后异常焦点 hwnd={:#x}，当前焦点 hwnd={:#x}",
            self.focus_bad.load(Ordering::SeqCst),
            self.samples.load(Ordering::SeqCst),
            self.last_focus.load(Ordering::SeqCst),
            current_focus_hwnd(),
        );
    }
}

impl Drop for FocusMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn clicks_and_typing_never_steal_foreground_or_input_focus() {
    let _serial = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let user_x = 40;
    let target_x = (screen_w - 540).max(620);
    let user = spawn_set("User", user_x, 120, 500, 440);
    let target = spawn_set("Tgt", target_x, 120, 500, 440);
    let pid = std::process::id();
    let scale = prism_cu::uia::dpi_scale(target.root);

    // 把用户窗口置前并聚焦其输入框
    assert!(prism_cu::uia::force_foreground_window(user.root));
    std::thread::sleep(Duration::from_millis(80));
    assert!(prism_cu::uia::focus_hwnd_by_id(user.edit));
    std::thread::sleep(Duration::from_millis(40));

    // 用户输入框先有一段正在编辑的文字，之后绝不能多一个字或少一个字
    assert!(prism_cu::clipboard::write_text("USER-BASE|").is_ok());
    assert!(prism_cu::uia::paste_edit_messages(user.edit, None, pid));
    std::thread::sleep(Duration::from_millis(30));
    let user_before = edit_text(user.edit);
    assert!(user_before.contains("USER-BASE|"), "基线预写失败：{user_before:?}");

    let mut session = prism_cu::Session::new(Box::new(
        prism_cu::native::NativeDesktop::new().unwrap(),
    ));
    session.attach(pid, Some(target.root), false).expect("attach target");

    // 绑定本身（含非后台绑定）不得拉起或激活目标窗口，不得改动用户前台与输入焦点。
    assert_eq!(
        unsafe { GetForegroundWindow() },
        to_hwnd(user.root),
        "attach 后前台窗口必须仍是用户窗口"
    );
    assert_eq!(
        current_focus_hwnd(),
        user.edit,
        "attach 后键盘焦点必须仍在用户输入框"
    );
    assert!(prism_cu::uia::force_foreground_window(user.root));
    std::thread::sleep(Duration::from_millis(80));
    assert!(prism_cu::uia::focus_hwnd_by_id(user.edit));
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(unsafe { GetForegroundWindow() }, to_hwnd(user.root));
    assert_eq!(current_focus_hwnd(), user.edit);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let click = |session: &mut prism_cu::Session, hwnd_id: u64, mode: ModeHint| {
        let (dx, dy) = center_dip(hwnd_id, scale);
        rt.block_on(session.run_action(
            Action::Click {
                target: Target::Point { x: dx, y: dy },
                button: MouseButton::Left,
            },
            StepOptions {
                mode,
                ..Default::default()
            },
        ))
    };

    // ---------------- 阶段一：目标可见且无遮挡，走真鼠标免激活路径 ----------------
    unsafe {
        let _ = SetWindowPos(
            to_hwnd(target.root),
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
    std::thread::sleep(Duration::from_millis(60));
    let mut mon = FocusMonitor::start(user.root, user.edit);

    let std0 = STD_CLICKS.load(Ordering::SeqCst);
    let r_btn = click(&mut session, target.btn, ModeHint::Pointer);
    assert!(r_btn.is_ok(), "可见目标标准按钮点击失败：{:?}", r_btn.err());
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(STD_CLICKS.load(Ordering::SeqCst), std0 + 1, "标准按钮应收到点击");

    // 画布与顽固控件必须确认未被遮挡，确保走的是真鼠标 NOACTIVATE 分支而非回退借道
    for (label, hwnd_id) in [("画布", target.canvas), ("顽固控件", target.stubborn)] {
        let (dx, dy) = center_dip(hwnd_id, scale);
        let (px, py) = dip_to_px(dx, dy, scale);
        assert!(
            prism_cu::uia::point_belongs_to_root(target.root, px, py, pid),
            "阶段一{label}点位 ({px},{py}) 未被目标窗口占据（实际命中窗口详情：{}），无法验证真鼠标免激活路径",
            describe_point_owner(px, py)
        );
    }

    let cv0 = CUSTOM_DOWN.load(Ordering::SeqCst);
    assert!(click(&mut session, target.canvas, ModeHint::Pointer).is_ok());
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(CUSTOM_DOWN.load(Ordering::SeqCst), cv0 + 1, "自绘画布应收到点击");

    let sb0 = STUBBORN_DOWN.load(Ordering::SeqCst);
    assert!(click(&mut session, target.stubborn, ModeHint::Pointer).is_ok());
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(STUBBORN_DOWN.load(Ordering::SeqCst), sb0 + 1, "顽固自绘控件应收到点击");
    assert!(STUBBORN_SETFOCUS.load(Ordering::SeqCst) > 0, "顽固控件应尝试过 SetFocus");

    // 点击目标输入框定位插入符，再输入文本
    assert!(click(&mut session, target.edit, ModeHint::Pointer).is_ok());
    let t_type = rt.block_on(session.run_action(
        Action::Type {
            text: "AGENT-OK".to_string(),
        },
        StepOptions {
            mode: ModeHint::Pointer,
            ..Default::default()
        },
    ));
    assert!(t_type.is_ok(), "目标非前台打字失败：{:?}", t_type.err());
    std::thread::sleep(Duration::from_millis(50));
    let t_after_type = edit_text(target.edit);
    assert!(
        t_after_type.contains("AGENT-OK"),
        "目标输入框应收到打字内容，实际为 {t_after_type:?}"
    );

    // 不带 ref 的 auto 打字应保持「在点击插入符处粘贴」语义：不整框覆盖已有文本、不抢前台。
    assert!(prism_cu::uia::set_edit_text_messages(
        target.root,
        None,
        pid,
        "ABCDEFGHIJKLMNOP"
    ));
    assert!(click(&mut session, target.edit, ModeHint::Auto).is_ok());
    let t_auto_type = rt.block_on(session.run_action(
        Action::Type {
            text: "-MID-".to_string(),
        },
        StepOptions {
            mode: ModeHint::Auto,
            ..Default::default()
        },
    ));
    assert!(t_auto_type.is_ok(), "auto 不带 ref 打字失败：{:?}", t_auto_type.err());
    std::thread::sleep(Duration::from_millis(50));
    let after_auto = edit_text(target.edit);
    assert!(
        after_auto.contains("-MID-")
            && after_auto.replace("-MID-", "") == "ABCDEFGHIJKLMNOP",
        "auto 不带 ref 打字应在插入符处插入而非覆盖原文，实际为 {after_auto:?}"
    );

    // auto 模式在目标非前台时走后台点位点击，同样不得抢焦点
    let cv_auto0 = CUSTOM_DOWN.load(Ordering::SeqCst);
    assert!(click(&mut session, target.canvas, ModeHint::Auto).is_ok());
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(CUSTOM_DOWN.load(Ordering::SeqCst), cv_auto0 + 1);

    mon.assert_clean("阶段一（目标可见）");
    assert_eq!(unsafe { GetForegroundWindow() }, to_hwnd(user.root));
    assert_eq!(current_focus_hwnd(), user.edit);
    assert_eq!(edit_text(user.edit), user_before, "用户输入框内容与插入符位置不得改变");

    // ---------------- 阶段二：目标被其它顶层窗口遮挡，走消息投递路径 ----------------
    let mut tr = RECT::default();
    unsafe { GetWindowRect(to_hwnd(target.root), &mut tr).unwrap() };
    unsafe {
        let _ = SetWindowPos(
            to_hwnd(target.root),
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
    let cover = spawn_set("Cover", tr.left, tr.top, tr.right - tr.left, tr.bottom - tr.top);
    unsafe {
        let _ = SetWindowPos(
            to_hwnd(cover.root),
            Some(HWND_TOPMOST),
            tr.left,
            tr.top,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        unsafe { GetForegroundWindow() },
        to_hwnd(user.root),
        "抬出遮挡窗口本身也不得改变用户前台"
    );
    let (cdx, cdy) = center_dip(target.canvas, scale);
    let (cpx, cpy) = dip_to_px(cdx, cdy, scale);
    assert!(
        !prism_cu::uia::point_belongs_to_root(target.root, cpx, cpy, window_pid(cover.root)),
        "阶段二画布点位应处于被遮挡状态"
    );

    let mut mon2 = FocusMonitor::start(user.root, user.edit);
    let sb_occ0 = STUBBORN_DOWN.load(Ordering::SeqCst);
    let cv_occ0 = CUSTOM_DOWN.load(Ordering::SeqCst);
    let btn_occ0 = STD_CLICKS.load(Ordering::SeqCst);
    for hwnd_id in [target.canvas, target.stubborn, target.btn] {
        assert!(click(&mut session, hwnd_id, ModeHint::Pointer).is_ok());
    }
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(CUSTOM_DOWN.load(Ordering::SeqCst), cv_occ0 + 1, "遮挡下自绘画布应通过消息收到点击");
    assert_eq!(STUBBORN_DOWN.load(Ordering::SeqCst), sb_occ0 + 1, "遮挡下顽固控件应通过消息收到点击");
    assert_eq!(STD_CLICKS.load(Ordering::SeqCst), btn_occ0 + 1, "遮挡下标准按钮应收到点击");
    mon2.assert_clean("阶段二（目标被遮挡）");

    assert_eq!(unsafe { GetForegroundWindow() }, to_hwnd(user.root));
    assert_eq!(current_focus_hwnd(), user.edit);
    assert_eq!(edit_text(user.edit), user_before);

    close_set(&cover);
    close_set(&target);
    close_set(&user);
}
