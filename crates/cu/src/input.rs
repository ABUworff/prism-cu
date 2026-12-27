//! 真实输入原语（Windows）。
//!
//! 设计原则：
//! - 前台鼠标动作走「瞬时借道」：不检查用户空闲门、不因物理鼠标移动报错，完成后无条件把光标归位；
//! - 键盘事件统一携带 `PRISM_EXTRA_INFO` 标记，供临时键盘守护识别并放行自身注入事件；
//! - 全程使用 `SendInput` 相对移动与虚拟键事件，不锁定用户键鼠。

use crate::error::{CuError, CuResult};
use prism_shared::{MouseButton, Point};
use std::time::Duration;
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, MOUSE_EVENT_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};

/// 本引擎通过 SendInput 注入的事件专属标记（"PRIS"），与系统/用户输入区分。
pub const PRISM_EXTRA_INFO: usize = 0x5052_4953;
/// 连续 pointer 动作上限，超过必须回模型重规划。
pub use crate::backend::MAX_POINTER_STREAK;

pub fn cursor_pos() -> Point {
    let mut point = POINT::default();
    // SAFETY: 传的是本栈上的有效 POINT。
    let _ = unsafe { GetCursorPos(&mut point) };
    Point {
        x: point.x,
        y: point.y,
    }
}

fn send_mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: u32) -> CuResult<()> {
    send_mouse_with_extra(flags, dx, dy, data, PRISM_EXTRA_INFO)
}

fn send_mouse_with_extra(
    flags: MOUSE_EVENT_FLAGS,
    dx: i32,
    dy: i32,
    data: u32,
    extra: usize,
) -> CuResult<()> {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: extra,
            },
        },
    };
    // SAFETY: 一个已完整初始化的 INPUT，长度为结构体大小。
    let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        return Err(CuError::Backend(
            "SendInput 被系统拒绝（目标可能提权或桌面已锁定）".into(),
        ));
    }
    Ok(())
}

/// 绝对坐标定位到屏幕点：不受系统指针加速度影响；尽力校准但不因用户同时移动光标而报错中断。
fn move_unchecked(x: i32, y: i32) -> CuResult<Point> {
    const MOUSEEVENTF_VIRTUALDESK: MOUSE_EVENT_FLAGS = MOUSE_EVENT_FLAGS(0x4000);
    for _ in 0..4 {
        let current = cursor_pos();
        if (current.x - x).abs() <= 1 && (current.y - y).abs() <= 1 {
            return Ok(current);
        }
        let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
        let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
        let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) }.max(1);
        let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) }.max(1);
        let nx = ((f64::from(x - vx) / f64::from((vw - 1).max(1))) * 65535.0).round() as i32;
        let ny = ((f64::from(y - vy) / f64::from((vh - 1).max(1))) * 65535.0).round() as i32;
        send_mouse(
            MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE | MOUSEEVENTF_VIRTUALDESK,
            nx,
            ny,
            0,
        )?;
        std::thread::sleep(Duration::from_millis(4));
    }
    Ok(cursor_pos())
}

/// 归位：只做闭环相对移动，不受任何用户输入状态限制。
pub fn restore(point: Point) {
    let _ = move_unchecked(point.x, point.y);
}

pub fn foreground_pulse() -> CuResult<()> {
    send_mouse(MOUSEEVENTF_MOVE, 0, 0, 0)
}

fn button_flags(button: MouseButton) -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS) {
    match button {
        MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    }
}

/// 瞬时借道点击：移到目标 → 真实按下抬起 → 立即归还光标（无论成败）。
pub fn click_at(target: Point, button: MouseButton, count: u32) -> CuResult<()> {
    let before = cursor_pos();
    let result = (|| -> CuResult<()> {
        move_unchecked(target.x, target.y)?;
        let (down, up) = button_flags(button);
        for _ in 0..count.max(1) {
            send_mouse(down, 0, 0, 0)?;
            send_mouse(up, 0, 0, 0)?;
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    })();
    restore(before);
    result
}

/// 瞬时借道拖拽：按下 → 移动到终点 → 抬起 → 归还光标；中途出错也保证左键抬起并归位。
pub fn drag_between(from: Point, to: Point) -> CuResult<()> {
    let before = cursor_pos();
    let mut down_sent = false;
    let result = (|| -> CuResult<()> {
        move_unchecked(from.x, from.y)?;
        send_mouse(MOUSEEVENTF_LEFTDOWN, 0, 0, 0)?;
        down_sent = true;
        std::thread::sleep(Duration::from_millis(25));
        move_unchecked(to.x, to.y)?;
        send_mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0)?;
        down_sent = false;
        std::thread::sleep(Duration::from_millis(15));
        Ok(())
    })();
    if down_sent {
        let _ = send_mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0);
    }
    restore(before);
    result
}

/// 瞬时借道滚轮：dy 正数向下、dx 正数向右（Windows WHEEL 正数向上，这里做方向翻转），结束归还光标。
pub fn scroll_at(target: Point, dx: i32, dy: i32) -> CuResult<()> {
    let before = cursor_pos();
    let result = (|| -> CuResult<()> {
        move_unchecked(target.x, target.y)?;
        if dy != 0 {
            send_mouse(MOUSEEVENTF_WHEEL, 0, 0, wheel_data(-dy))?;
        }
        if dx != 0 {
            const MOUSEEVENTF_HWHEEL: MOUSE_EVENT_FLAGS = MOUSE_EVENT_FLAGS(0x01000);
            send_mouse(MOUSEEVENTF_HWHEEL, 0, 0, wheel_data(-dx))?;
        }
        std::thread::sleep(Duration::from_millis(15));
        Ok(())
    })();
    restore(before);
    result
}

/// 一格滚轮 = 120；把像素增量折算成滚轮格数（最少一格）。
fn wheel_data(delta: i32) -> u32 {
    let steps = (delta.abs().max(1) / 120).max(1);
    let signed = steps * 120 * delta.signum();
    signed as u32
}

/// 发一次 Ctrl+V（用于整段文本粘贴）。
pub fn press_ctrl_v() -> CuResult<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        VIRTUAL_KEY, VK_CONTROL, VK_V, KEYBDINPUT, KEYEVENTF_KEYUP,
    };
    fn key(vk: VIRTUAL_KEY, up: bool) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: if up { KEYEVENTF_KEYUP } else { Default::default() },
                    time: 0,
                    dwExtraInfo: PRISM_EXTRA_INFO,
                },
            },
        }
    }
    let inputs = [
        key(VK_CONTROL, false),
        key(VK_V, false),
        key(VK_V, true),
        key(VK_CONTROL, true),
    ];
    // SAFETY: 四个完整初始化的键盘事件。
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        return Err(CuError::Backend("SendInput 发送 Ctrl+V 被系统拒绝".into()));
    }
    Ok(())
}

/* ------------------------------------------------------------ 组合键（SendInput） */

/// 修饰键 token → 左侧虚拟键。
fn modifier_vk(token: &str) -> Option<windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_LWIN, VK_MENU, VK_SHIFT};
    match token {
        "ctrl" => Some(VK_CONTROL),
        "shift" => Some(VK_SHIFT),
        "alt" => Some(VK_MENU),
        "win" => Some(VK_LWIN),
        _ => None,
    }
}

/// 主键 token → (虚拟键, 是否隐含 Shift)。
///
/// 命名键走固定表；单字母/数字直接用 ASCII 大写；其它可打印字符用 `VkKeyScanW`
/// 按当前键盘布局换算，需要 Shift 的（如 `?`）自动补上 Shift。
fn key_vk(token: &str) -> CuResult<(windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY, bool)> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        VIRTUAL_KEY, VK_BACK, VK_CAPITAL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_HOME,
        VK_INSERT, VK_LEFT, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SNAPSHOT, VK_SPACE,
        VK_TAB, VK_UP, VkKeyScanW,
    };
    let named = match token {
        "enter" => Some(VK_RETURN),
        "esc" => Some(VK_ESCAPE),
        "space" => Some(VK_SPACE),
        "tab" => Some(VK_TAB),
        "backspace" => Some(VK_BACK),
        "delete" => Some(VK_DELETE),
        "insert" => Some(VK_INSERT),
        "home" => Some(VK_HOME),
        "end" => Some(VK_END),
        "pageup" => Some(VK_PRIOR),
        "pagedown" => Some(VK_NEXT),
        "up" => Some(VK_UP),
        "down" => Some(VK_DOWN),
        "left" => Some(VK_LEFT),
        "right" => Some(VK_RIGHT),
        "capslock" => Some(VK_CAPITAL),
        "printscreen" => Some(VK_SNAPSHOT),
        _ => None,
    };
    if let Some(vk) = named {
        return Ok((vk, false));
    }
    if let Some(n) = token
        .strip_prefix('f')
        .and_then(|rest| rest.parse::<u16>().ok())
        .filter(|n| (1..=24).contains(n))
    {
        return Ok((VIRTUAL_KEY(VK_F1.0 + n - 1), false));
    }
    let mut chars = token.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        if ch.is_ascii_alphanumeric() {
            return Ok((VIRTUAL_KEY(ch.to_ascii_uppercase() as u16), false));
        }
        if ch.is_ascii_graphic() {
            // SAFETY: 传的是单个 UTF-16 码元。
            let scan = unsafe { VkKeyScanW(ch as u16) };
            let vk = scan & 0xff;
            let implied = (scan >> 8) & 0xff;
            if vk == 0 || vk == 0xff || implied & 0b110 != 0 {
                return Err(CuError::NotAvailable(format!(
                    "键「{token}」需要 Ctrl/Alt 参与，暂不支持"
                )));
            }
            return Ok((VIRTUAL_KEY(vk as u16), implied & 0b001 != 0));
        }
    }
    Err(CuError::NotAvailable(format!(
        "非法键名：{token}（只接受常见按键与单个可打印字符）"
    )))
}

/// 规范 chord（如 `ctrl+shift+t`）→ (修饰键列表, 主键)。
///
/// 只接受单个组合键，修饰键只能是 ctrl / shift / alt / win。
pub(crate) fn parse_chord(
    chord: &str,
) -> CuResult<(
    Vec<windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY>,
    windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY,
)> {
    use windows::Win32::UI::Input::KeyboardAndMouse::VK_SHIFT;
    let tokens = crate::tools::split_chord(chord);
    let Some((key_token, modifier_tokens)) = tokens.split_last() else {
        return Err(CuError::NotAvailable("keys 不能为空".into()));
    };
    let mut modifiers = Vec::new();
    for token in modifier_tokens {
        let vk = match modifier_vk(token) {
            Some(vk) => vk,
            None => {
                return Err(CuError::NotAvailable(format!(
                    "不支持的修饰键「{token}」：只支持 ctrl / shift / alt / win（组合键：{chord}）"
                )))
            }
        };
        if !modifiers.contains(&vk) {
            modifiers.push(vk);
        }
    }
    let (key, implied_shift) = match modifier_vk(key_token) {
        Some(vk) => (vk, false),
        None => key_vk(key_token)?,
    };
    if implied_shift && !modifiers.contains(&VK_SHIFT) {
        modifiers.push(VK_SHIFT);
    }
    Ok((modifiers, key))
}

/// 组装 SendInput 事件：修饰键按下 → 主键按下/抬起 → 修饰键逆序抬起。
///
/// 全程只用虚拟键（不带 `KEYEVENTF_UNICODE`），从结构上杜绝「组合键退化成普通字母」。
pub(crate) fn chord_inputs(
    modifiers: &[windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY],
    key: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY,
) -> Vec<INPUT> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{KEYBDINPUT, KEYEVENTF_KEYUP};
    fn event(vk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY, up: bool) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: if up { KEYEVENTF_KEYUP } else { Default::default() },
                    time: 0,
                    dwExtraInfo: PRISM_EXTRA_INFO,
                },
            },
        }
    }
    let mut inputs = Vec::with_capacity(modifiers.len() * 2 + 2);
    for vk in modifiers {
        inputs.push(event(*vk, false));
    }
    inputs.push(event(key, false));
    inputs.push(event(key, true));
    for vk in modifiers.iter().rev() {
        inputs.push(event(*vk, true));
    }
    inputs
}

/// 发一个组合键。
///
/// 必须走 `SendInput`：computer-use-rs 的 Background 投递是 PostMessage，
/// 修饰键状态不会进入目标线程键盘状态（实测 Ctrl+W 会被当成普通 `w` 输入）。
pub fn press_chord(chord: &str) -> CuResult<()> {
    let (modifiers, key) = parse_chord(chord)?;
    let inputs = chord_inputs(&modifiers, key);
    // SAFETY: 事件数组完整初始化，长度与结构体大小匹配。
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        return Err(CuError::Backend(format!("SendInput 发送 {chord} 被系统拒绝")));
    }
    Ok(())
}

/* ------------------------------------------------------- 前台键盘守护（防串台） */

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VIRTUAL_KEY, VK_ESCAPE, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, PeekMessageW, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, KBDLLHOOKSTRUCT, MSG, PM_REMOVE, WH_KEYBOARD_LL, WM_KEYUP, WM_SYSKEYUP,
};

/// 键盘钩子守护最长拦截窗口：超时强制失效并卸载钩子，保证任何情况下用户键盘都不会被卡住。
const GUARD_MAX_LIFETIME_MS: u64 = 1500;

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> isize;
}

#[derive(Debug, Clone, Copy)]
struct StashedKey {
    vk: u16,
    extended: bool,
    is_up: bool,
}

struct GuardShared {
    active: AtomicBool,
    stop: AtomicBool,
    installed: AtomicBool,
    buffer: Mutex<Vec<StashedKey>>,
}

thread_local! {
    static LOCAL_GUARD_PTR: Cell<usize> = const { Cell::new(0) };
}

unsafe extern "system" fn ll_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code < 0 {
            return CallNextHookEx(None, code, wparam, lparam);
        }
        let kbd = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        // Esc 始终放行（急停最高优先级）；自身带 PRISM_EXTRA_INFO 标记的注入事件直接放行。
        if kbd.vkCode == VK_ESCAPE.0 as u32 || kbd.dwExtraInfo == PRISM_EXTRA_INFO {
            return CallNextHookEx(None, code, wparam, lparam);
        }
        let is_user_stashed = LOCAL_GUARD_PTR.with(|slot| {
            let ptr = slot.get() as *const GuardShared;
            if ptr.is_null() {
                false
            } else {
                // 在同一把锁内完成「检查 active → 入队」，与停止阶段的「检查空队列 → 关闭 active」严格互斥，
                // 保证既不漏键、也不与重放键乱序。
                let mut buf = (*ptr).buffer.lock().unwrap_or_else(|p| p.into_inner());
                if !(*ptr).active.load(Ordering::SeqCst) {
                    false
                } else {
                    let msg = wparam.0 as u32;
                    buf.push(StashedKey {
                        vk: kbd.vkCode as u16,
                        extended: (kbd.flags.0 & 0x01) != 0,
                        is_up: msg == WM_KEYUP || msg == WM_SYSKEYUP,
                    });
                    true
                }
            }
        });
        if is_user_stashed { LRESULT(1) } else { CallNextHookEx(None, code, wparam, lparam) }
    }
}

/// 前台键盘守护器：在独立泵消息线程安装 `WH_KEYBOARD_LL`，暂存用户物理键。
struct KeyboardGuard {
    shared: Arc<GuardShared>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl KeyboardGuard {
    /// 启动守护并等待钩子安装完成（最多 60ms）；若钩子安装失败则返回空守护（不拦截，功能降级放行）。
    fn start() -> Self {
        let shared = Arc::new(GuardShared {
            active: AtomicBool::new(true),
            stop: AtomicBool::new(false),
            installed: AtomicBool::new(false),
            buffer: Mutex::new(Vec::new()),
        });
        let thread_shared = Arc::clone(&shared);
        let handle = std::thread::spawn(move || unsafe {
            LOCAL_GUARD_PTR.with(|slot| slot.set(Arc::as_ptr(&thread_shared) as usize));
            let hinst = GetModuleHandleW(std::ptr::null()) as *mut core::ffi::c_void;
            let hook = SetWindowsHookExW(
                WH_KEYBOARD_LL,
                Some(ll_keyboard_proc),
                Some(HINSTANCE(hinst)),
                0,
            )
            .ok();
            thread_shared.installed.store(true, Ordering::SeqCst);
            let Some(hook) = hook else {
                LOCAL_GUARD_PTR.with(|slot| slot.set(0));
                return;
            };
            let started = std::time::Instant::now();
            let mut msg = MSG::default();
            while !thread_shared.stop.load(Ordering::SeqCst)
                && started.elapsed() < Duration::from_millis(GUARD_MAX_LIFETIME_MS)
            {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            // 锁保护排空协议：只要还有暂存键就循环重放；直到在锁内确认队列为空才关闭 active（放行直通），
            // 最后卸载钩子。重放键带 PRISM_EXTRA_INFO 会被回调直接放行，不会再次入队。
            loop {
                let batch = {
                    let mut buf = thread_shared.buffer.lock().unwrap_or_else(|p| p.into_inner());
                    if buf.is_empty() {
                        thread_shared.active.store(false, Ordering::SeqCst);
                        break;
                    }
                    std::mem::take(&mut *buf)
                };
                replay_stashed(&batch);
            }
            let _ = UnhookWindowsHookEx(hook);
            LOCAL_GUARD_PTR.with(|slot| slot.set(0));
        });
        let wait_start = std::time::Instant::now();
        while !shared.installed.load(Ordering::SeqCst)
            && wait_start.elapsed() < Duration::from_millis(60)
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        Self {
            shared,
            handle: Some(handle),
        }
    }

    /// 请求守护线程退出：线程内完成「停暂存 → 卸钩子 → 立即重放」，返回后钩子已完全卸载。
    fn stop_and_join(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for KeyboardGuard {
    fn drop(&mut self) {
        if self.handle.is_some() {
            self.stop_and_join();
        }
    }
}

/// 将暂存的用户物理键按原始按下/抬起顺序重放回当前前台窗口。
fn replay_stashed(keys: &[StashedKey]) {
    if keys.is_empty() {
        return;
    }
    let inputs: Vec<INPUT> = keys
        .iter()
        .map(|k| {
            let mut flags = Default::default();
            if k.is_up {
                flags |= KEYEVENTF_KEYUP;
            }
            if k.extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: windows::Win32::UI::Input::KeyboardAndMouse::KEYBDINPUT {
                        wVk: VIRTUAL_KEY(k.vk),
                        wScan: unsafe {
                            windows::Win32::UI::Input::KeyboardAndMouse::MapVirtualKeyW(
                                u32::from(k.vk),
                                windows::Win32::UI::Input::KeyboardAndMouse::MAPVK_VK_TO_VSC,
                            )
                        } as u16,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: PRISM_EXTRA_INFO,
                    },
                },
            }
        })
        .collect();
    unsafe {
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

/// 查询当前前台线程的键盘焦点子控件句柄（`GetGUIThreadInfo(0, ...)`）。
fn foreground_focus_hwnd_id() -> Option<u64> {
    use windows::Win32::UI::WindowsAndMessaging::{GetGUIThreadInfo, GUITHREADINFO};
    unsafe {
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(0, &mut info).is_ok() {
            let f = info.hwndFocus;
            if !f.is_invalid() {
                return Some(f.0 as usize as u64);
            }
        }
        None
    }
}

/// 在键盘守护下执行前台键盘输入：期间用户物理键被暂存不发给目标；
/// 结束后先归还 `prev_fg` 与用户原焦点子控件，再按序重放暂存按键。
pub fn with_keyboard_guard<F>(
    prev_fg: Option<u64>,
    settle_ms: u64,
    body: F,
) -> CuResult<()>
where
    F: FnOnce() -> CuResult<()>,
{
    let user_focus_hwnd = foreground_focus_hwnd_id();
    let mut guard = KeyboardGuard::start();
    let result = body();
    std::thread::sleep(Duration::from_millis(settle_ms));
    // 在钩子仍在岗时先归还用户前台与焦点子控件：归还途中产生的用户物理键继续被暂存，
    // 不会在「已卸载钩子、目标仍在前台」的时间缝隙里漏进目标窗口。
    if let Some(prev) = prev_fg.filter(|id| *id != 0) {
        if unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }
            != windows::Win32::Foundation::HWND(prev as *mut core::ffi::c_void)
        {
            let _ = crate::uia::restore_foreground_window(prev);
            std::thread::sleep(Duration::from_millis(20));
        }
        if let Some(fh) = user_focus_hwnd {
            let _ = crate::uia::focus_hwnd_by_id(fh);
        }
        std::thread::sleep(Duration::from_millis(10));
        if unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }
            != windows::Win32::Foundation::HWND(prev as *mut core::ffi::c_void)
        {
            let _ = crate::uia::restore_foreground_window(prev);
            std::thread::sleep(Duration::from_millis(15));
            if let Some(fh) = user_focus_hwnd {
                let _ = crate::uia::focus_hwnd_by_id(fh);
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    // 前台与焦点就位后停止守护；守护线程在同一上下文内卸载钩子并立即重放暂存键。
    guard.stop_and_join();
    result
}

#[cfg(test)]
mod chord_tests {
    use super::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_RETURN, VK_SHIFT, KEYEVENTF_KEYUP,
        KEYEVENTF_UNICODE,
    };

    fn vk_of(input: &INPUT) -> VIRTUAL_KEY {
        // SAFETY: 测试里读的是自己刚构造的键盘事件。
        unsafe { input.Anonymous.ki.wVk }
    }

    fn flags_of(input: &INPUT) -> u32 {
        // SAFETY: 同上。
        unsafe { input.Anonymous.ki.dwFlags.0 }
    }

    #[test]
    fn ctrl_w_keeps_modifier_and_letter_as_virtual_keys() {
        let (modifiers, key) = parse_chord("ctrl+w").expect("ctrl+w 应能解析");
        assert_eq!(modifiers, vec![VK_CONTROL], "修饰键必须包含 Ctrl");
        assert_eq!(key.0, u16::from(b'W'), "主键必须是 W 的虚拟键");
        let inputs = chord_inputs(&modifiers, key);
        assert_eq!(inputs.len(), 4, "Ctrl 按下/抬起 + W 按下/抬起");
        assert_eq!(vk_of(&inputs[0]), VK_CONTROL);
        assert_eq!(flags_of(&inputs[0]) & KEYEVENTF_KEYUP.0, 0);
        assert_eq!(vk_of(&inputs[1]), VIRTUAL_KEY(u16::from(b'W')));
        assert_eq!(flags_of(&inputs[1]) & KEYEVENTF_KEYUP.0, 0);
        assert_eq!(vk_of(&inputs[2]), VIRTUAL_KEY(u16::from(b'W')));
        assert_ne!(flags_of(&inputs[2]) & KEYEVENTF_KEYUP.0, 0);
        assert_eq!(vk_of(&inputs[3]), VK_CONTROL);
        assert_ne!(flags_of(&inputs[3]) & KEYEVENTF_KEYUP.0, 0);
    }

    #[test]
    fn chords_never_degrade_to_unicode_text() {
        for chord in ["ctrl+w", "ctrl+a", "alt+f4", "win+r", "ctrl+shift+t"] {
            let (modifiers, key) = parse_chord(chord).unwrap();
            for input in chord_inputs(&modifiers, key) {
                assert_eq!(
                    flags_of(&input) & KEYEVENTF_UNICODE.0,
                    0,
                    "{chord} 不能退化成 Unicode 字符注入"
                );
                assert_ne!(vk_of(&input).0, 0, "{chord} 每个事件都必须带虚拟键");
            }
        }
    }

    #[test]
    fn all_common_modifiers_map_to_left_keys() {
        let (modifiers, key) = parse_chord("ctrl+shift+alt+win+t").unwrap();
        assert_eq!(modifiers, vec![VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN]);
        assert_eq!(key.0, u16::from(b'T'));
    }

    #[test]
    fn named_and_function_keys_map() {
        assert_eq!(parse_chord("enter").unwrap().1, VK_RETURN);
        let (_, f4) = parse_chord("alt+f4").unwrap();
        assert_eq!(f4.0, 0x73); // VK_F4
        assert_eq!(parse_chord("shift").unwrap().1, VK_SHIFT);
    }

    #[test]
    fn sequential_and_unknown_chords_are_rejected() {
        assert!(matches!(
            parse_chord("ctrl+c enter"),
            Err(CuError::NotAvailable(_))
        ));
        assert!(matches!(
            parse_chord("ctrl+notakey"),
            Err(CuError::NotAvailable(_))
        ));
        assert!(matches!(
            parse_chord("fn+a"),
            Err(CuError::NotAvailable(_))
        ));
    }
}
