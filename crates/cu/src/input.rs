//! 真实输入原语（Windows）。
//!
//! 红线：
//! - 只用 `SendInput` 的**相对**移动，禁止 `SetCursorPos` 绝对跳跃；
//! - 不装任何全局键鼠钩子，不调 `BlockInput` / `ClipCursor`；
//! - 动作前过空闲门（≥300ms），动作后检测用户是否介入（→ `YIELDED`）；
//! - pointer 动作结束 120ms 内把光标恢复到动作前位置（误差 ≤1px）。

use crate::error::{CuError, CuResult};
use prism_shared::{MouseButton, Point};
use std::time::Duration;
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetLastInputInfo, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, LASTINPUTINFO,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT,
    MOUSE_EVENT_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows::Win32::System::SystemInformation::GetTickCount;

/// pointer 动作前要求的用户空闲时长。
pub const IDLE_GATE_MS: u32 = 300;
/// 动作结束到光标归位的上限。
pub const RESTORE_MS: u64 = 120;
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

/// 距离上一次真实用户输入过去了多少毫秒；取不到时返回 None（按「未知」处理，不放行）。
pub fn last_input_age_ms() -> Option<u32> {
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: 结构体已按 cbSize 初始化。
    let ok = unsafe { GetLastInputInfo(&mut info) };
    if !ok.as_bool() {
        return None;
    }
    // SAFETY: 纯读数。
    let now = unsafe { GetTickCount() };
    Some(now.wrapping_sub(info.dwTime))
}

/// 空闲门：用户刚动过键鼠就拒绝，绝不和用户抢控制权。
///
/// 高轮询率鼠标即使静止也会刷新 `GetLastInputInfo`（1–2px 抖动），
/// 所以「时间没到」时再看光标是否真的移动过：稳定 ≤2px 视为空闲，
/// 真的在动才让路。
pub fn ensure_idle() -> CuResult<()> {
    let age = last_input_age_ms().ok_or_else(|| CuError::Yielded {
        reason: "无法读取用户空闲状态，保守放弃".into(),
    })?;
    if age >= IDLE_GATE_MS {
        return Ok(());
    }
    let first = cursor_pos();
    std::thread::sleep(Duration::from_millis(160));
    let second = cursor_pos();
    let moved = (second.x - first.x).abs() > 2 || (second.y - first.y).abs() > 2;
    if moved {
        return Err(CuError::Yielded {
            reason: format!("用户正在移动光标，未满 {IDLE_GATE_MS}ms 空闲门"),
        });
    }
    Ok(())
}

fn send_mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: u32) -> CuResult<()> {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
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

/// 相对移动一步。
fn nudge(dx: i32, dy: i32) -> CuResult<()> {
    if dx == 0 && dy == 0 {
        return Ok(());
    }
    send_mouse(MOUSEEVENTF_MOVE, dx, dy, 0)
}

/// 移动真实光标到目标点：分次相对移动 + 实测校正，误差 ≤1px。
/// 注意：不做任何 idle 判断，调用方必须先过空闲门。
fn move_unchecked(x: i32, y: i32) -> CuResult<Point> {
    for _ in 0..4 {
        let current = cursor_pos();
        let (dx, dy) = (x - current.x, y - current.y);
        if dx == 0 && dy == 0 {
            return Ok(current);
        }
        nudge(dx, dy)?;
        std::thread::sleep(Duration::from_millis(6));
        let now = cursor_pos();
        if (now.x - x).abs() <= 1 && (now.y - y).abs() <= 1 {
            return Ok(now);
        }
    }
    let now = cursor_pos();
    Err(CuError::Backend(format!(
        "光标未能移动到 ({x},{y})，实测 ({},{})",
        now.x, now.y
    )))
}

/// 带空闲门的移动：命中用户输入即 `YIELDED`。
pub fn move_to(x: i32, y: i32) -> CuResult<Point> {
    ensure_idle()?;
    let landed = move_unchecked(x, y)?;
    ensure_not_taken_over(landed)?;
    Ok(landed)
}

/// 归位：不受空闲门限制（否则用户一介入就永远回不去），但只做一次相对移动。
pub fn restore(point: Point) {
    let _ = move_unchecked(point.x, point.y);
}

pub fn foreground_pulse() -> CuResult<()> {
    send_mouse(MOUSEEVENTF_MOVE, 0, 0, 0)
}

/// 动作结束后检测用户是否介入：光标相对动作终点移动 >2px 视为接管。
fn ensure_not_taken_over(expected: Point) -> CuResult<()> {
    let now = cursor_pos();
    if (now.x - expected.x).abs() > 2 || (now.y - expected.y).abs() > 2 {
        return Err(CuError::Yielded {
            reason: "动作期间检测到用户输入，已交还控制".into(),
        });
    }
    Ok(())
}

fn button_flags(button: MouseButton) -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS) {
    match button {
        MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    }
}

/// 真实点击：移动到目标 → 按下抬起 → 归位。
pub fn click_at(target: Point, button: MouseButton, count: u32) -> CuResult<Point> {
    let before = cursor_pos();
    ensure_idle()?;
    move_unchecked(target.x, target.y)?;
    let (down, up) = button_flags(button);
    for _ in 0..count.max(1) {
        send_mouse(down, 0, 0, 0)?;
        send_mouse(up, 0, 0, 0)?;
        std::thread::sleep(Duration::from_millis(12));
    }
    let after = cursor_pos();
    ensure_not_taken_over(after)?;
    restore(before);
    Ok(after)
}

/// 拖拽：按下 → 相对移动到终点 → 抬起 → 归位。只发一次按下-移动-抬起。
pub fn drag_between(from: Point, to: Point) -> CuResult<Point> {
    let before = cursor_pos();
    ensure_idle()?;
    move_unchecked(from.x, from.y)?;
    send_mouse(MOUSEEVENTF_LEFTDOWN, 0, 0, 0)?;
    std::thread::sleep(Duration::from_millis(30));
    move_unchecked(to.x, to.y)?;
    send_mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0)?;
    std::thread::sleep(Duration::from_millis(20));
    let after = cursor_pos();
    ensure_not_taken_over(after)?;
    restore(before);
    Ok(after)
}

/// 滚轮：dy 正数向下、dx 正数向右。
pub fn scroll_at(target: Point, dx: i32, dy: i32) -> CuResult<Point> {
    let before = cursor_pos();
    ensure_idle()?;
    move_unchecked(target.x, target.y)?;
    if dy != 0 {
        send_mouse(MOUSEEVENTF_WHEEL, 0, 0, wheel_data(dy))?;
    }
    if dx != 0 {
        const MOUSEEVENTF_HWHEEL: MOUSE_EVENT_FLAGS = MOUSE_EVENT_FLAGS(0x01000);
        send_mouse(MOUSEEVENTF_HWHEEL, 0, 0, wheel_data(dx))?;
    }
    std::thread::sleep(Duration::from_millis(20));
    let after = cursor_pos();
    ensure_not_taken_over(after)?;
    restore(before);
    Ok(after)
}

/// 一格滚轮 = 120；这里把「逻辑像素」折算成滚轮格数（每 120px 一格，最少一格）。
fn wheel_data(delta: i32) -> u32 {
    let steps = (delta.abs().max(1) / 120).max(1);
    let signed = steps * 120 * delta.signum();
    signed as u32
}

/// 发一次 Ctrl+V（用于整段文本粘贴）。键盘事件同样走 SendInput，不装钩子。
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
                    dwExtraInfo: 0,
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
                    dwExtraInfo: 0,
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
