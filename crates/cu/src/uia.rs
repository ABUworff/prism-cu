//! 窗口与 DPI：前台窗口解析、窗口矩形、缩放换算。
//!
//! 规范要求对外返回**逻辑坐标（DIP）**并带 `dpiScale`；
//! computer-use-rs 在 Windows 上返回的是物理像素，所以统一在这里换算。

use crate::backend::WindowMeta;
use prism_shared::MouseButton;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, TRUE, WPARAM};
use windows::core::BOOL;
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    ChildWindowFromPointEx, CWP_SKIPDISABLED, CWP_SKIPINVISIBLE, CWP_SKIPTRANSPARENT,
    EnumChildWindows, GetClassNameW, GetForegroundWindow, GetWindowPlacement, GetWindowRect,
    GetGUIThreadInfo, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, PostMessageW, SetForegroundWindow, ShowWindowAsync, WindowFromPoint,
    GUITHREADINFO, SW_RESTORE, SW_SHOW, WINDOWPLACEMENT,
};

/// 窗口的实时几何：普通状态下是可见窗口矩形；最小化时用 `rcNormalPosition`
/// （还原后的位置）冒充，保证还能算出「如果还原，控件在哪」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowGeometry {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub minimized: bool,
}

fn hwnd_from_id(hwnd_id: u64) -> Option<HWND> {
    let addr = usize::try_from(hwnd_id).ok().filter(|&addr| addr != 0)?;
    Some(HWND(std::ptr::without_provenance_mut(addr)))
}

fn rect_of(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: `rect` 是本栈上可写的 RECT。
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
    (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
}

fn normal_rect_of(hwnd: HWND) -> Option<RECT> {
    let mut placement = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: `placement.length` 已按结构体大小初始化，指针有效。
    unsafe { GetWindowPlacement(hwnd, &mut placement) }.ok()?;
    let rect = placement.rcNormalPosition;
    (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
}

/// 可见窗口边界（DWM 扩展帧，不含 Win10/11 的不可见缩放边框与投影）。
/// GetWindowRect 会把 ~7-8px 的透明边框算进去，直接拿它画覆盖层框会偏移/偏大。
fn visible_rect_of(hwnd: HWND) -> Option<RECT> {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    let mut rect = RECT::default();
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if hr.is_ok() && rect.right > rect.left && rect.bottom > rect.top {
        Some(rect)
    } else {
        None
    }
}

/// 读取窗口几何；最小化时返回还原位置，`minimized=true`。
pub fn geometry(hwnd_id: u64) -> Option<WindowGeometry> {
    let hwnd = hwnd_from_id(hwnd_id)?;
    // SAFETY: 纯查询。
    let minimized = unsafe { IsIconic(hwnd).as_bool() };
    let rect = if minimized {
        normal_rect_of(hwnd).or_else(|| rect_of(hwnd))?
    } else {
        visible_rect_of(hwnd).or_else(|| rect_of(hwnd))?
    };
    Some(WindowGeometry {
        x: rect.left,
        y: rect.top,
        w: rect.right - rect.left,
        h: rect.bottom - rect.top,
        minimized,
    })
}

/// 窗口是否可见（隐藏窗口返回 false）。
pub fn is_window_visible(hwnd_id: u64) -> bool {
    hwnd_from_id(hwnd_id)
        // SAFETY: 纯查询。
        .map(|hwnd| unsafe { IsWindowVisible(hwnd).as_bool() })
        .unwrap_or(false)
}

/// 窗口是否最小化；句柄无效按「不是」处理（调用方另有句柄校验）。
pub fn is_minimized(hwnd_id: u64) -> bool {
    hwnd_from_id(hwnd_id)
        // SAFETY: 纯查询。
        .map(|hwnd| unsafe { IsIconic(hwnd).as_bool() })
        .unwrap_or(false)
}

fn class_name(hwnd: HWND) -> String {
    let mut buffer = [0u16; 256];
    // SAFETY: 缓冲区可写，长度与传入容量一致。
    let len = unsafe { GetClassNameW(hwnd, &mut buffer) };
    String::from_utf16_lossy(&buffer[..usize::try_from(len).unwrap_or(0).min(buffer.len())])
}

/// 用 Win32 消息点按钮：BM_CLICK 不移动光标、不切前台。
///
/// 实测 WinForms 的 PostMessage 鼠标消息会被忽略，但 BM_CLICK 能触发 Click；
/// 最小化窗口的子控件仍然存在，所以这条路径也能操作被最小化的经典按钮。
pub fn click_button_at(root_id: u64, x: i32, y: i32) -> bool {
    const BM_CLICK: u32 = 0x00F5;
    let Some(root) = hwnd_from_id(root_id) else {
        return false;
    };
    let mut current = root;
    for _ in 0..32 {
        let mut point = POINT { x, y };
        // SAFETY: `point` 可写；句柄只在本函数内使用。
        if !unsafe { ScreenToClient(current, &mut point) }.as_bool() {
            return false;
        }
        let flags = CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT;
        // SAFETY: 纯查询 + 值参数。
        let child = unsafe { ChildWindowFromPointEx(current, point, flags) };
        if child.is_invalid() || child == current {
            break;
        }
        current = child;
    }
    if current == root {
        return false;
    }
    let class = class_name(current).to_ascii_lowercase();
    if !class.contains("button") {
        return false;
    }
    // SAFETY: 消息与参数都是纯值；同步投递带超时，确保 BM_CLICK 及按钮内部 SetFocus 在返回前处理完毕。
    unsafe {
        let mut result = 0usize;
        windows::Win32::UI::WindowsAndMessaging::SendMessageTimeoutW(
            current,
            BM_CLICK,
            WPARAM(0),
            LPARAM(0),
            windows::Win32::UI::WindowsAndMessaging::SMTO_ABORTIFHUNG,
            300,
            Some(&mut result),
        )
        .0 != 0
    }
}

unsafe extern "system" fn collect_child(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam 是 click_button_by_name 传入的 Vec<HWND> 指针，生命周期覆盖枚举过程。
    let children = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
    children.push(hwnd);
    TRUE
}

fn window_text(hwnd: HWND) -> String {
    let len = usize::try_from(
        // SAFETY: 纯查询。
        unsafe { GetWindowTextLengthW(hwnd) },
    )
    .unwrap_or(0);
    if len == 0 {
        return String::new();
    }
    let mut buffer = vec![0u16; len + 1];
    // SAFETY: 缓冲区可写，长度与容量一致。
    let written = unsafe { GetWindowTextW(hwnd, &mut buffer) };
    String::from_utf16_lossy(&buffer[..usize::try_from(written).unwrap_or(0)])
}

/// 最小化时 `ChildWindowFromPointEx` 经常找不到子按钮，直接枚举子窗口：
/// 先按按钮文本匹配元素名；只有一个按钮时直接用它。
pub fn click_button_by_name(root_id: u64, name: &str) -> bool {
    const BM_CLICK: u32 = 0x00F5;
    let Some(root) = hwnd_from_id(root_id) else {
        return false;
    };
    let mut children: Vec<HWND> = Vec::new();
    // SAFETY: 回调只在本次调用期间写入 `children`。
    unsafe {
        let _ = EnumChildWindows(
            Some(root),
            Some(collect_child),
            LPARAM(std::ptr::from_mut(&mut children) as isize),
        );
    }
    let buttons: Vec<HWND> = children
        .into_iter()
        .filter(|hwnd| class_name(*hwnd).to_ascii_lowercase().contains("button"))
        .collect();
    if buttons.is_empty() {
        return false;
    }
    let needle = name.trim().to_ascii_lowercase();
    let matched = buttons
        .iter()
        .find(|hwnd| {
            let text = window_text(**hwnd).to_ascii_lowercase();
            !needle.is_empty() && !text.is_empty() && (text == needle || text.contains(&needle) || needle.contains(&text))
        })
        .copied()
        .or_else(|| (buttons.len() == 1).then_some(buttons[0]));
    let Some(target) = matched else {
        return false;
    };
    // SAFETY: 消息与参数都是纯值；BM_CLICK 由目标按钮自己处理。
    unsafe { PostMessageW(Some(target), BM_CLICK, WPARAM(0), LPARAM(0)).is_ok() }
}

/// 把物理屏幕 `(x, y)` 打包进 `lParam`（低 16 位 x、高 16 位 y，均为有符号）。
fn lparam_xy(x: i32, y: i32) -> LPARAM {
    let low = (x as u16) as usize;
    let high = (y as u16) as usize;
    LPARAM((low | (high << 16)) as isize)
}

/// 滚轮格数换算：一格 = 120，最少一格，保留方向。
fn wheel_delta(value: i32) -> i32 {
    if value == 0 {
        return 0;
    }
    let steps = (value.abs() / 120).max(1);
    value.signum() * steps * 120
}

/// 后台滚动：向目标 hwnd `PostMessage` 滚轮消息，不切前台、不动真实光标。
///
/// `screen_x_px` / `screen_y_px` 是物理屏幕坐标（`WM_MOUSEWHEEL` 的 `lParam` 用屏幕坐标）；
/// `dy` 走 `WM_MOUSEWHEEL`（0x020A），`dx` 走 `WM_MOUSEHWHEEL`（0x020E），
/// 高字为滚轮增量（一格 120），低字为按键状态（0）。
pub fn scroll_messages(
    hwnd_id: u64,
    screen_x_px: i32,
    screen_y_px: i32,
    dx: i32,
    dy: i32,
) -> bool {
    const WM_MOUSEWHEEL: u32 = 0x020A;
    const WM_MOUSEHWHEEL: u32 = 0x020E;
    let Some(hwnd) = hwnd_from_id(hwnd_id) else {
        return false;
    };
    let lparam = lparam_xy(screen_x_px, screen_y_px);
    let mut sent = false;
    for (delta, message) in [(dy, WM_MOUSEWHEEL), (dx, WM_MOUSEHWHEEL)] {
        let packed = wheel_delta(delta);
        if packed == 0 {
            continue;
        }
        let wparam = WPARAM((((packed as u32) & 0xFFFF) << 16) as usize);
        // SAFETY: 纯消息投递（值参数），不阻塞、不改前台、不动光标。
        if unsafe { PostMessageW(Some(hwnd), message, wparam, lparam) }.is_ok() {
            sent = true;
        }
    }
    sent
}

/// 后台拖拽：向目标 hwnd `PostMessage` 按下 → 移动 → 抬起序列，不切前台、不动真实光标。
///
/// UIA 没有通用拖拽模式，只能走窗口消息；`from_px` / `to_px` 是物理屏幕坐标，
/// `lParam` 用 `ScreenToClient` 后的客户区坐标。任何一步投递失败都返回 false。
pub fn drag_messages(hwnd_id: u64, from_px: (i32, i32), to_px: (i32, i32)) -> bool {
    const WM_MOUSEMOVE: u32 = 0x0200;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    const WM_LBUTTONUP: u32 = 0x0202;
    const MK_LBUTTON: usize = 0x0001;
    let Some(hwnd) = hwnd_from_id(hwnd_id) else {
        return false;
    };
    let to_client = |(x, y): (i32, i32)| -> Option<(i32, i32)> {
        let mut point = POINT { x, y };
        // SAFETY: `point` 在本栈上可写；ScreenToClient 只做坐标换算。
        unsafe { ScreenToClient(hwnd, &mut point) }
            .as_bool()
            .then_some((point.x, point.y))
    };
    let Some((fx, fy)) = to_client(from_px) else {
        return false;
    };
    let Some((tx, ty)) = to_client(to_px) else {
        return false;
    };
    let post = |message: u32, wparam: WPARAM, lparam: LPARAM| -> bool {
        // SAFETY: 纯消息投递（值参数），句柄在本函数生命周期内有效。
        unsafe { PostMessageW(Some(hwnd), message, wparam, lparam) }.is_ok()
    };
    if !post(WM_LBUTTONDOWN, WPARAM(MK_LBUTTON), lparam_xy(fx, fy)) {
        return false;
    }
    let steps = 4;
    for step in 1..=steps {
        let x = fx + (tx - fx) * step / steps;
        let y = fy + (ty - fy) * step / steps;
        // 消息之间留一点处理时间，避免目标把整段移动合并丢弃。
        std::thread::sleep(std::time::Duration::from_millis(8));
        if !post(WM_MOUSEMOVE, WPARAM(MK_LBUTTON), lparam_xy(x, y)) {
            return false;
        }
    }
    post(WM_LBUTTONUP, WPARAM(0), lparam_xy(tx, ty))
}

/// 当前前台窗口；没有前台窗口时返回 None（调用方报 `NO_FOREGROUND_WINDOW`）。
///
/// 只要求句柄有效且能取到 pid：命令从隐藏控制台启动时，前台句柄本身可能是隐藏窗口，
/// 用可见性过滤会把真实桌面误判成「没有前台窗口」。
pub fn foreground() -> Option<WindowMeta> {
    // SAFETY: 全部是只读查询，句柄不持有。
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return None;
        }
        let meta = meta_of(hwnd);
        (meta.pid != 0).then_some(meta)
    }
}

/// 读窗口标题 / pid / 矩形 / DPI，换成统一结构。
pub fn meta_of(hwnd: HWND) -> WindowMeta {
    let mut pid = 0u32;
    // SAFETY: 传的是本栈上的 u32。
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    let mut rect = RECT::default();
    // SAFETY: 传的是本栈上的 RECT。
    let has_rect = unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok();
    let (x, y, w, h) = if has_rect {
        (
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
        )
    } else {
        (0, 0, 0, 0)
    };
    WindowMeta {
        id: u64::try_from(hwnd.0.addr()).unwrap_or_default(),
        title: title_of(hwnd),
        pid,
        x,
        y,
        w,
        h,
    }
}

pub fn title_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    // SAFETY: 缓冲区长度与实际传入长度一致。
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..usize::try_from(len).unwrap_or(0)])
}

/// 确认后恢复绑定窗口，并复核真实前台句柄；失败不得继续输入。
pub fn activate(hwnd_id: u64) -> crate::CuResult<()> {
    let addr = usize::try_from(hwnd_id)
        .map_err(|_| crate::CuError::NotAvailable("目标窗口句柄超出平台范围".into()))?;
    if addr == 0 {
        return Err(crate::CuError::NotAvailable("目标窗口句柄为空".into()));
    }
    let hwnd = HWND(std::ptr::without_provenance_mut(addr));
    unsafe {
        let _ = ShowWindowAsync(hwnd, SW_RESTORE);
    }
    for attempt in 0..10 {
        if force_foreground_window(hwnd_id) {
            std::thread::sleep(std::time::Duration::from_millis(30));
            if foreground().map(|w| w.id) == Some(hwnd_id) {
                return Ok(());
            }
        }
        unsafe {
            let _ = SetForegroundWindow(hwnd);
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
        let current = foreground().ok_or(crate::CuError::NoForegroundWindow)?;
        if current.id == hwnd_id {
            return Ok(());
        }
        if attempt < 9 {
            crate::input::foreground_pulse()?;
        }
    }
    Err(crate::CuError::NotAvailable(format!(
        "TARGET_CHANGED：恢复后前台窗口仍不是原目标(hwnd={:#x})，本次动作未执行",
        hwnd_id
    )))
}

/// DPI 缩放；取不到按 1.0，调用方不得据此静默跳过换算。
pub fn dpi_scale(hwnd_id: u64) -> f64 {
    let Ok(addr) = usize::try_from(hwnd_id) else {
        return 1.0;
    };
    if addr == 0 {
        return 1.0;
    }
    let hwnd = HWND(std::ptr::without_provenance_mut(addr));
    // SAFETY: 纯读数。
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 {
        1.0
    } else {
        f64::from(dpi) / 96.0
    }
}

/// 物理像素 → 逻辑像素（四舍五入，边界安全）。
pub fn to_dip(value: i32, scale: f64) -> i32 {
    if scale <= 0.0 || (scale - 1.0).abs() < f64::EPSILON {
        return value;
    }
    (f64::from(value) / scale).round() as i32
}

/// 逻辑像素 → 物理像素。
pub fn to_px(value: i32, scale: f64) -> i32 {
    if scale <= 0.0 || (scale - 1.0).abs() < f64::EPSILON {
        return value;
    }
    (f64::from(value) * scale).round() as i32
}

/// UIA ScrollPattern：按物理屏幕点取元素，若该元素本身没有 ScrollPattern，
/// 沿控制视图向上找最近的滚动容器，再按 `dx/dy` 符号做一次 `Scroll`。
///
/// - `expected_pid` 非 None 时要求命中元素属于该进程：窗口被遮挡/最小化后
///   `ElementFromPoint` 会命中别的窗口，绝不能把滚动发给用户的其他应用；
/// - 正数 → `ScrollAmount_LargeIncrement`，负数 → `ScrollAmount_LargeDecrement`，
///   0 → `ScrollAmount_NoAmount`；
/// - UIA 的 `Scroll` 只给「大格」不给像素，实际滚多少由目标应用决定。
pub fn scroll_pattern_at_px(
    screen_x_px: i32,
    screen_y_px: i32,
    dx: i32,
    dy: i32,
    expected_pid: Option<u32>,
) -> bool {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};

    let debug = std::env::var("PRISM_UIA_DEBUG").ok().as_deref() == Some("1");
    if dx == 0 && dy == 0 {
        return false;
    }
    // SAFETY: COM 初始化成对出现；下面全部是 UIA 只读查询 + 目标控件自身的滚动语义。
    let init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let initialized = init.is_ok();
    let result = (|| -> bool {
        let Ok(automation) =
            (unsafe { CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER) })
        else {
            return false;
        };
        let Ok(mut element) = (unsafe {
            automation.ElementFromPoint(POINT {
                x: screen_x_px,
                y: screen_y_px,
            })
        }) else {
            return false;
        };
        if let Some(pid) = expected_pid {
            match unsafe { element.CurrentProcessId() } {
                Ok(hit) if u32::try_from(hit).ok() == Some(pid) => {}
                _ => {
                    if debug {
                        eprintln!("[uia] ElementFromPoint({screen_x_px},{screen_y_px}) 命中别的进程，拒绝滚动");
                    }
                    return false;
                }
            }
        }
        if debug {
            let name = unsafe { element.CurrentName() }.map(|s| s.to_string()).unwrap_or_default();
            let class = unsafe { element.CurrentClassName() }.map(|s| s.to_string()).unwrap_or_default();
            eprintln!("[uia] ElementFromPoint({screen_x_px},{screen_y_px}) -> name={name:?} class={class:?}");
        }
        let walker = unsafe { automation.ControlViewWalker() }.ok();
        for depth in 0..12 {
            if try_scroll_pattern(&element, dx, dy, debug) == Some(true) {
                return true;
            }
            let Some(walker) = walker.as_ref() else {
                break;
            };
            let Ok(parent) = (unsafe { walker.GetParentElement(&element) }) else {
                break;
            };
            element = parent;
            let _ = depth;
        }
        if debug {
            eprintln!("[uia] 向上 12 层没有「可滚且滚动生效」的 ScrollPattern");
        }
        false
    })();
    if initialized {
        // SAFETY: 与上面的 CoInitializeEx 配对。
        unsafe { CoUninitialize() };
    }
    result
}

/// 在单个 UIA 元素上尝试 ScrollPattern：Some(true)=滚动生效（百分比真变化），
/// Some(false)=有可滚 Pattern 但未生效/失败，None=没有可滚的 ScrollPattern。
fn try_scroll_pattern(
    element: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    dx: i32,
    dy: i32,
    debug: bool,
) -> Option<bool> {
    use windows::Win32::UI::Accessibility::{
        IUIAutomationElement, IUIAutomationScrollPattern, ScrollAmount,
        ScrollAmount_LargeDecrement, ScrollAmount_LargeIncrement, ScrollAmount_NoAmount,
        UIA_ScrollPatternId,
    };
    fn amount(value: i32) -> ScrollAmount {
        if value > 0 {
            ScrollAmount_LargeIncrement
        } else if value < 0 {
            ScrollAmount_LargeDecrement
        } else {
            ScrollAmount_NoAmount
        }
    }
    fn usable_pct(p: Option<f64>) -> Option<f64> {
        p.filter(|v| v.is_finite() && *v >= -0.5)
    }
    fn changed_of(before: Option<f64>, after: Option<f64>) -> Option<bool> {
        match (usable_pct(before), usable_pct(after)) {
            (Some(b), Some(a)) => Some((a - b).abs() > 0.05),
            _ => None,
        }
    }
    if dx == 0 && dy == 0 {
        return None;
    }
    // SAFETY: 纯 UIA 查询 + 控件自身滚动语义。
    let pattern = unsafe {
        element.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
    }
    .ok()?;
    let h_scrollable = unsafe { pattern.CurrentHorizontallyScrollable() }
        .map(|b| b.as_bool())
        .unwrap_or(false);
    let v_scrollable = unsafe { pattern.CurrentVerticallyScrollable() }
        .map(|b| b.as_bool())
        .unwrap_or(false);
    let want_h = dx != 0;
    let want_v = dy != 0;
    let can = (!want_h || h_scrollable) && (!want_v || v_scrollable);
    if !can {
        return None;
    }
    let before = (
        unsafe { pattern.CurrentHorizontalScrollPercent() }.ok(),
        unsafe { pattern.CurrentVerticalScrollPercent() }.ok(),
    );
    let result = unsafe { pattern.Scroll(amount(dx), amount(dy)) };
    // Scroll 的实际滚动是异步的：轮询百分比最多 ~500ms，确认真的变了才算数
    // （Chromium 的 Scroll 返回 S_OK 但百分比 0→0 恒不动，必须识破）。
    let mut changed: Option<bool> = None;
    let mut after = before;
    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        after = (
            unsafe { pattern.CurrentHorizontalScrollPercent() }.ok(),
            unsafe { pattern.CurrentVerticalScrollPercent() }.ok(),
        );
        changed = match (want_h, want_v) {
            (true, false) => changed_of(before.0, after.0),
            (false, true) => changed_of(before.1, after.1),
            _ => match (changed_of(before.0, after.0), changed_of(before.1, after.1)) {
                (Some(a), Some(b)) => Some(a || b),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            },
        };
        if changed != Some(false) {
            break;
        }
    }
    if debug {
        let name = unsafe { element.CurrentName() }.map(|s| s.to_string()).unwrap_or_default();
        eprintln!(
            "[uia] ScrollPattern name={name:?} scrollable(h={h_scrollable},v={v_scrollable}) Scroll({dx},{dy}) -> {result:?}; pct h {:?}->{:?} v {:?}->{:?}; changed={changed:?}",
            before.0, after.0, before.1, after.1
        );
    }
    let _: Option<IUIAutomationElement> = None;
    Some(result.is_ok() && changed != Some(false))
}

/// 按窗口句柄在 UIA 子树里找有 ScrollPattern 的控件并滚动（不依赖屏幕点命中）。
///
/// 覆盖层常驻置顶时 `ElementFromPoint` 可能命中覆盖层而不是目标窗口；这里从目标
/// 窗口的 UIA 元素出发广度优先找可滚节点，并用滚动百分比变化做写后校验。
pub fn scroll_window_via_uia(hwnd_id: u64, dx: i32, dy: i32) -> bool {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};

    let Some(hwnd) = hwnd_from_id(hwnd_id) else {
        return false;
    };
    if dx == 0 && dy == 0 {
        return false;
    }
    let debug = std::env::var("PRISM_UIA_DEBUG").ok().as_deref() == Some("1");
    // SAFETY: COM 初始化成对出现；UIA 只读查询 + 目标控件自身滚动语义。
    let init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let initialized = init.is_ok();
    let result = (|| -> bool {
        let Ok(automation) =
            (unsafe { CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER) })
        else {
            return false;
        };
        let Ok(root) = (unsafe { automation.ElementFromHandle(hwnd) }) else {
            return false;
        };
        if try_scroll_pattern(&root, dx, dy, debug) == Some(true) {
            return true;
        }
        let Ok(walker) = (unsafe { automation.ControlViewWalker() }) else {
            return false;
        };
        // ControlViewWalker 深度优先遍历目标窗口子树（上限 900 个节点，防超大页面卡住）。
        let mut stack = vec![root];
        let mut visited = 0usize;
        while let Some(element) = stack.pop() {
            if visited >= 900 {
                break;
            }
            visited += 1;
            if try_scroll_pattern(&element, dx, dy, debug) == Some(true) {
                if debug {
                    eprintln!("[uia] scroll_window_via_uia: 第 {visited} 个节点滚动生效");
                }
                return true;
            }
            if stack.len() > 2000 {
                continue;
            }
            let Ok(mut child) = (unsafe { walker.GetFirstChildElement(&element) }) else {
                continue;
            };
            loop {
                stack.push(child.clone());
                match unsafe { walker.GetNextSiblingElement(&child) } {
                    Ok(next) => child = next,
                    Err(_) => break,
                }
            }
        }
        false
    })();
    if initialized {
        // SAFETY: 与上面的 CoInitializeEx 配对。
        unsafe { CoUninitialize() };
    }
    result
}

/// 屏幕物理像素处、属于 `expected_pid` 的最深窗口句柄；命中别的进程返回 None。
///
/// 用于后台滚轮/点击时把消息投给真正位于该点的子窗口（经典 Win32 子控件
/// 只认自己的窗口过程），同时保证不会把消息发给遮挡在上面的其他应用窗口。
pub fn window_at_px(screen_x_px: i32, screen_y_px: i32, expected_pid: u32) -> Option<u64> {
    let hwnd = unsafe {
        WindowFromPoint(POINT {
            x: screen_x_px,
            y: screen_y_px,
        })
    };
    if hwnd.is_invalid() {
        return None;
    }
    let mut pid = 0u32;
    // SAFETY: 本栈上的 pid 可写；纯查询。
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid != expected_pid {
        return None;
    }
    u64::try_from(hwnd.0.addr()).ok().filter(|&id| id != 0)
}

/// 快速抓取屏幕矩形像素（GDI BitBlt，约 20-60ms，不读 UIA 树）。
/// 用于后台滚动的写后校验：比较滚动前后画面是否真的变化。
pub fn quick_rect_pixels(x: i32, y: i32, w: i32, h: i32) -> Option<Vec<u8>> {
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        DIB_RGB_COLORS, SRCCOPY,
    };
    if w <= 0 || h <= 0 || w > 4096 || h > 3072 {
        return None;
    }
    // SAFETY: GDI 资源在函数内成对创建/释放；缓冲区大小与位图尺寸一致。
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return None;
        }
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp.into());
        let blt = BitBlt(mem, 0, 0, w, h, Some(screen), x, y, SRCCOPY);
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        let lines = if blt.is_ok() {
            GetDIBits(
                mem,
                bmp,
                0,
                h as u32,
                Some(buf.as_mut_ptr().cast()),
                &mut bi,
                DIB_RGB_COLORS,
            )
        } else {
            0
        };
        let _ = SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        (lines as i32 == h).then_some(buf)
    }
}

/// 两帧像素变化比例（逐字节比较；只看变化幅度 >8 的通道）。
pub fn pixels_changed_ratio(a: &[u8], b: &[u8]) -> f64 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let changed = a
        .iter()
        .zip(b.iter())
        .filter(|(x, y)| (**x as i32 - **y as i32).abs() > 8)
        .count();
    changed as f64 / a.len() as f64
}

/// 不移动真实光标的坐标点击：向屏幕物理点处属于 `expected_pid` 的窗口 PostMessage 鼠标消息。
///
/// `WM_LBUTTONDOWN/UP` 的 lParam 用目标窗口客户区坐标（`ScreenToClient`）。
/// 命中别的进程窗口时返回 false（不向别人的窗口投递消息）。
pub fn click_messages_at_px(
    screen_x_px: i32,
    screen_y_px: i32,
    expected_pid: u32,
    button: MouseButton,
    count: u32,
) -> bool {
    let Some(id) = window_at_px(screen_x_px, screen_y_px, expected_pid) else {
        return false;
    };
    click_messages_on_hwnd(id, screen_x_px, screen_y_px, button, count)
}

fn click_messages_on_hwnd(
    id: u64,
    screen_x_px: i32,
    screen_y_px: i32,
    button: MouseButton,
    count: u32,
) -> bool {
    const WM_MOUSEMOVE: u32 = 0x0200;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    const WM_LBUTTONUP: u32 = 0x0202;
    const WM_LBUTTONDBLCLK: u32 = 0x0203;
    const WM_RBUTTONDOWN: u32 = 0x0204;
    const WM_RBUTTONUP: u32 = 0x0205;
    const WM_RBUTTONDBLCLK: u32 = 0x0206;
    const WM_MBUTTONDOWN: u32 = 0x0207;
    const WM_MBUTTONUP: u32 = 0x0208;
    const WM_MBUTTONDBLCLK: u32 = 0x0209;
    const MK_LBUTTON: usize = 0x0001;
    const MK_RBUTTON: usize = 0x0002;
    const MK_MBUTTON: usize = 0x0010;
    let Some(hwnd) = hwnd_from_id(id) else {
        return false;
    };
    let mut pt = POINT {
        x: screen_x_px,
        y: screen_y_px,
    };
    // SAFETY: 纯坐标换算。
    unsafe {
        let _ = ScreenToClient(hwnd, &mut pt);
    }
    let lp = lparam_xy(pt.x, pt.y);
    let (down, dbl, up, held) = match button {
        MouseButton::Left => (WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONUP, MK_LBUTTON),
        MouseButton::Right => (WM_RBUTTONDOWN, WM_RBUTTONDBLCLK, WM_RBUTTONUP, MK_RBUTTON),
        MouseButton::Middle => (WM_MBUTTONDOWN, WM_MBUTTONDBLCLK, WM_MBUTTONUP, MK_MBUTTON),
    };
    let mut msgs: Vec<(u32, usize)> = vec![(WM_MOUSEMOVE, 0)];
    for i in 0..count.max(1) {
        msgs.push((if i % 2 == 1 { dbl } else { down }, held));
        msgs.push((up, 0));
    }
    let mut all_ok = true;
    for (msg, wparam) in msgs {
        // SAFETY: 纯消息投递（值参数），不阻塞、不改前台、不动光标。
        if unsafe { PostMessageW(Some(hwnd), msg, WPARAM(wparam), lp) }.is_err() {
            all_ok = false;
            break;
        }
    }
    all_ok
}

/// 后台坐标点击（绑定根窗口版本）：优先投给目标窗口内部位于该点的子窗口，
/// 不受其它窗口/覆盖层遮挡影响；最小化窗口跳过屏幕命中、直接按窗口内几何找子窗口。
/// 坐标不在目标窗口几何范围内时拒绝投递（避免误点屏幕其它位置）。
pub fn click_messages_at_root(
    root_id: u64,
    screen_x_px: i32,
    screen_y_px: i32,
    expected_pid: u32,
    button: MouseButton,
    count: u32,
) -> bool {
    let in_bounds = geometry(root_id)
        .map(|g| {
            screen_x_px >= g.x
                && screen_x_px < g.x + g.w
                && screen_y_px >= g.y
                && screen_y_px < g.y + g.h
        })
        .unwrap_or(false);
    if !in_bounds {
        return false;
    }
    let minimized = hwnd_from_id(root_id)
        .map(|h| unsafe { IsIconic(h) }.as_bool())
        .unwrap_or(false);
    let target_id = if minimized {
        child_at_point_in(root_id, screen_x_px, screen_y_px)
    } else {
        window_at_px(screen_x_px, screen_y_px, expected_pid)
            .or_else(|| child_at_point_in(root_id, screen_x_px, screen_y_px))
    };
    let id = target_id.unwrap_or(root_id);
    click_messages_on_hwnd(id, screen_x_px, screen_y_px, button, count)
}

/// 将键盘焦点恢复到指定子控件句柄（用于键盘守护归还前台后还原用户原始插入符位置）。
pub fn focus_hwnd_by_id(hwnd_id: u64) -> bool {
    use windows::Win32::System::Threading::GetCurrentThreadId;
    #[link(name = "user32")]
    extern "system" {
        fn AttachThreadInput(idAttach: u32, idAttachTo: u32, fAttach: i32) -> i32;
        fn SetFocus(hwnd: HWND) -> HWND;
        fn GetFocus() -> HWND;
    }
    unsafe {
        let Some(hwnd) = hwnd_from_id(hwnd_id) else {
            return false;
        };
        let my_tid = GetCurrentThreadId();
        let mut dummy = 0u32;
        let tid = GetWindowThreadProcessId(hwnd, Some(&mut dummy));
        let attached = tid != 0 && tid != my_tid && AttachThreadInput(my_tid, tid, 1) != 0;
        let _ = SetFocus(hwnd);
        let now_focus = GetFocus();
        if attached {
            let _ = AttachThreadInput(my_tid, tid, 0);
        }
        now_focus == hwnd
    }
}

/// 用 AttachThreadInput 共享目标前台线程输入队列权限后恢复前台窗口。
///
/// 相比裸 `SetForegroundWindow` 不受 Windows 前台锁拦截；相比 Alt 脉冲不发任何按键输入。
pub fn restore_foreground_window(prev_fg_id: u64) -> bool {
    force_foreground_window(prev_fg_id)
}

/// 同时附着「当前前台线程」与「目标窗口线程」输入队列后切换前台，绕过前台锁且不发送 Alt/鼠标脉冲。
pub fn force_foreground_window(target_id: u64) -> bool {
    use windows::Win32::System::Threading::GetCurrentThreadId;
    #[link(name = "user32")]
    extern "system" {
        fn AttachThreadInput(idAttach: u32, idAttachTo: u32, fAttach: i32) -> i32;
    }
    unsafe {
        let Some(target) = hwnd_from_id(target_id) else {
            return false;
        };
        let now = GetForegroundWindow();
        if now == target {
            return true;
        }
        let my_tid = GetCurrentThreadId();
        let mut dummy = 0u32;
        let fg_tid = GetWindowThreadProcessId(now, Some(&mut dummy));
        let target_tid = GetWindowThreadProcessId(target, Some(&mut dummy));
        let mut attached: Vec<u32> = Vec::new();
        for tid in [fg_tid, target_tid] {
            if tid != 0 && tid != my_tid && !attached.contains(&tid) {
                if AttachThreadInput(my_tid, tid, 1) != 0 {
                    attached.push(tid);
                }
            }
        }
        let ok = SetForegroundWindow(target).as_bool();
        for tid in attached {
            let _ = AttachThreadInput(my_tid, tid, 0);
        }
        ok
    }
}

fn is_edit_like_class(class_name: &str) -> bool {
    class_name.split('.').any(|part| {
        let part = part.to_ascii_lowercase();
        part == "edit" || part.starts_with("richedit")
    })
}

/// 纯消息后台写入 Win32 文本框（WM_SETTEXT + WM_GETTEXT 即时校验）。
///
/// 背景：Windows 自带 Win32 `EDIT` 的 UIA ValuePattern `SetValue` 会把目标窗口推到前台，
/// 而 `WM_SETTEXT` 只改文本缓冲，不激活窗口、不动光标、不改键盘焦点。
/// 仅对 `Edit`/`RichEdit*` 类名且非只读（ES_READONLY）的控件生效；调用前校验 PID 必须匹配。
/// 若控件不响应或读回文本不含写入内容，返回 false 交由上层回退 ValuePattern。
fn edit_class_matches(hwnd: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
    let mut cls_buf = [0u16; 128];
    let cls_len = unsafe { GetClassNameW(hwnd, &mut cls_buf) };
    let len = usize::try_from(cls_len.max(0) as usize).unwrap_or(0).min(cls_buf.len());
    let cls = String::from_utf16_lossy(&cls_buf[..len]);
    is_edit_like_class(&cls)
}

unsafe extern "system" fn enum_collect_edit_children(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let list = &mut *(lparam.0 as *mut Vec<u64>);
    if edit_class_matches(hwnd) {
        if let Ok(id) = u64::try_from(hwnd.0.addr()) {
            list.push(id);
        }
    }
    TRUE
}

/// 纯消息后台写入 Win32 文本框（WM_SETTEXT + WM_GETTEXT 即时校验）。
///
/// 背景：Windows 自带 Win32 `EDIT` 的 UIA ValuePattern `SetValue` 会把目标窗口推到前台，
/// 而 `WM_SETTEXT` 只改文本缓冲，不激活窗口、不动光标、不改键盘焦点。
/// 仅对 `Edit`/`RichEdit*` 类名且非只读（ES_READONLY）的控件生效；调用前校验 PID 必须匹配。
/// 若控件不响应或读回文本不含写入内容，返回 false 交由上层回退 ValuePattern。
pub fn set_edit_text_messages(
    root_id: u64,
    point_px: Option<(i32, i32)>,
    expected_pid: u32,
    text: &str,
) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, GetWindowLongW, SendMessageTimeoutW, SMTO_ABORTIFHUNG, GWL_STYLE,
    };
    const WM_SETTEXT_MSG: u32 = 0x000C;
    const ES_MULTILINE_STYLE: u32 = 0x0004;
    const ES_READONLY_STYLE: u32 = 0x0800;

    let mut candidates: Vec<u64> = Vec::new();
    if let Some((x, y)) = point_px {
        if let Some(id) = child_at_point_in(root_id, x, y) {
            candidates.push(id);
        }
    }
    candidates.push(root_id);
    // 点位换算偏差、UIA frame 缺失或略偏时，兜底收集目标窗口内全部 Edit 子控件候选
    // （列表首位仍是点位命中的子窗口，优先级不变）。
    if let Some(root) = hwnd_from_id(root_id) {
        let mut list: Vec<u64> = Vec::new();
        unsafe {
            let _ = EnumChildWindows(
                Some(root),
                Some(enum_collect_edit_children),
                LPARAM(&mut list as *mut Vec<u64> as isize),
            );
        }
        for id in list {
            if !candidates.contains(&id) {
                candidates.push(id);
            }
        }
    }

    let normalized_input = text.replace("\r\n", "\n").replace('\r', "\n");
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");

    for id in candidates {
        let Some(hwnd) = hwnd_from_id(id) else {
            continue;
        };
        // SAFETY: 纯窗口属性读取与带超时的 WM_SETTEXT 同步消息。
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != expected_pid || !edit_class_matches(hwnd) {
                continue;
            }
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            if style & ES_READONLY_STYLE != 0 {
                continue;
            }
            let multiline = style & ES_MULTILINE_STYLE != 0;
            let body = if multiline {
                normalized_input.replace('\n', "\r\n")
            } else {
                normalized_input.replace('\n', "")
            };
            let wide: Vec<u16> = body.encode_utf16().chain(std::iter::once(0)).collect();
            let mut result = 0usize;
            let sent = SendMessageTimeoutW(
                hwnd,
                WM_SETTEXT_MSG,
                WPARAM(0),
                LPARAM(wide.as_ptr() as isize),
                SMTO_ABORTIFHUNG,
                300,
                Some(&mut result),
            );
            if sent.0 == 0 {
                continue;
            }
            // 用 WM_GETTEXT 消息读回（GetWindowTextW 跨进程对子控件读 caption 会返回空）。
            let mut len_res = 0usize;
            let len_sent = SendMessageTimeoutW(
                hwnd,
                0x000E, // WM_GETTEXTLENGTH
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                300,
                Some(&mut len_res),
            );
            if len_sent.0 == 0 || len_res > 262144 {
                continue;
            }
            let mut buf = vec![0u16; len_res + 2];
            let mut got = 0usize;
            let get_sent = SendMessageTimeoutW(
                hwnd,
                0x000D, // WM_GETTEXT
                WPARAM(buf.len()),
                LPARAM(buf.as_mut_ptr() as isize),
                SMTO_ABORTIFHUNG,
                300,
                Some(&mut got),
            );
            if get_sent.0 == 0 {
                continue;
            }
            let end = usize::try_from(got).unwrap_or(0).min(buf.len());
            let actual = String::from_utf16_lossy(&buf[..end]);
            let needle = norm(&body);
            if needle.is_empty() || norm(&actual).contains(&needle) {
                return true;
            }
        }
    }
    false
}

fn read_hwnd_text(hwnd: HWND) -> Option<String> {
    use windows::Win32::UI::WindowsAndMessaging::{SendMessageTimeoutW, SMTO_ABORTIFHUNG};
    unsafe {
        let mut len_res = 0usize;
        let len_sent = SendMessageTimeoutW(
            hwnd,
            0x000E, // WM_GETTEXTLENGTH
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            300,
            Some(&mut len_res),
        );
        if len_sent.0 == 0 || len_res > 262144 {
            return None;
        }
        let mut buf = vec![0u16; len_res + 2];
        let mut got = 0usize;
        let get_sent = SendMessageTimeoutW(
            hwnd,
            0x000D, // WM_GETTEXT
            WPARAM(buf.len()),
            LPARAM(buf.as_mut_ptr() as isize),
            SMTO_ABORTIFHUNG,
            300,
            Some(&mut got),
        );
        if get_sent.0 == 0 {
            return None;
        }
        let end = usize::try_from(got).unwrap_or(0).min(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]))
    }
}

/// 向目标窗口的 Edit 控件定向投递 `WM_PASTE`（读取当前剪贴板插入光标处），随后读回校验内容变化。
///
/// 与 `WM_SETTEXT` 的区别：尊重现有光标与选区，追加/替换语义与真实 Ctrl+V 一致，但不激活窗口、
/// 不需要键盘焦点、不发送按键。多个输入框且无点位锚定时拒绝盲贴，交由前台键盘通道处理。
pub fn paste_edit_messages(
    root_id: u64,
    point_px: Option<(i32, i32)>,
    expected_pid: u32,
) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, GetWindowLongW, SendMessageTimeoutW, SMTO_ABORTIFHUNG, GWL_STYLE,
    };
    const WM_PASTE_MSG: u32 = 0x0302;
    const ES_READONLY_STYLE: u32 = 0x0800;

    let mut candidates: Vec<u64> = Vec::new();
    if let Some((x, y)) = point_px {
        // 点位锚定严格只认该点命中的编辑框：若最近点击落在按钮/画布上，绝不改投到窗口内其它编辑框。
        let hit_id = child_at_point_in(root_id, x, y).unwrap_or(root_id);
        let Some(hit_hwnd) = hwnd_from_id(hit_id) else {
            return false;
        };
        if !edit_class_matches(hit_hwnd) {
            return false;
        }
        candidates.push(hit_id);
    } else {
        candidates.push(root_id);
        let mut enumerated = Vec::new();
        if let Some(root) = hwnd_from_id(root_id) {
            unsafe {
                let _ = EnumChildWindows(
                    Some(root),
                    Some(enum_collect_edit_children),
                    LPARAM(&mut enumerated as *mut Vec<u64> as isize),
                );
            }
        }
        if enumerated.len() > 1 {
            return false;
        }
        for id in enumerated {
            if !candidates.contains(&id) {
                candidates.push(id);
            }
        }
    }

    for id in candidates {
        let Some(hwnd) = hwnd_from_id(id) else {
            continue;
        };
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != expected_pid || !edit_class_matches(hwnd) {
                continue;
            }
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            if style & ES_READONLY_STYLE != 0 {
                continue;
            }
            let Some(before) = read_hwnd_text(hwnd) else {
                continue;
            };
            let mut result = 0usize;
            let sent = SendMessageTimeoutW(
                hwnd,
                WM_PASTE_MSG,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                400,
                Some(&mut result),
            );
            if sent.0 == 0 {
                continue;
            }
            for _ in 0..15 {
                if let Some(after) = read_hwnd_text(hwnd) {
                    if after != before {
                        return true;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
    false
}

/// 目标窗口 `root_id` 内部在屏幕物理点处的最深子窗口（不依赖窗口是否被遮挡/顶层置顶）。
///
/// 用于后台滚轮：覆盖层/主窗口挡住命中点时 `WindowFromPoint` 会命中遮挡窗口，
/// 这里改为从目标窗口自身按子窗口几何向下找，保证消息投给目标进程的子控件。
pub fn child_at_point_in(root_id: u64, screen_x_px: i32, screen_y_px: i32) -> Option<u64> {
    let root = hwnd_from_id(root_id)?;
    let mut current = root;
    for _ in 0..32 {
        let mut client = POINT { x: screen_x_px, y: screen_y_px };
        // SAFETY: 纯坐标换算与子窗口查询。
        if !unsafe { ScreenToClient(current, &mut client) }.as_bool() {
            break;
        }
        let flags = CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT;
        let child = unsafe { ChildWindowFromPointEx(current, client, flags) };
        if child.is_invalid() || child == current {
            break;
        }
        current = child;
    }
    if current == root {
        None
    } else {
        u64::try_from(current.0.addr()).ok().filter(|&id| id != 0)
    }
}

/// 强制前台控制前：目标窗口若最小化或隐藏，先还原/显示并等它变成可见非最小化状态。
/// 返回 true 表示做过拉起动作。
pub fn restore_if_minimized_or_hidden(hwnd_id: u64) -> bool {
    let Some(hwnd) = hwnd_from_id(hwnd_id) else {
        return false;
    };
    let mut changed = false;
    // SAFETY: 纯窗口状态查询 + ShowWindowAsync（不阻塞）。
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            changed = true;
        } else if !IsWindowVisible(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_SHOW);
            changed = true;
        }
    }
    if changed {
        for _ in 0..25 {
            std::thread::sleep(std::time::Duration::from_millis(30));
            // SAFETY: 纯查询。
            let ready = unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() };
            if ready {
                break;
            }
        }
    }
    changed
}

/// 当前输入插入符（caret）的屏幕物理像素点：通过焦点线程的 GUI 信息取 caret 矩形，
/// 再换成屏幕坐标。用于让覆盖层 agent 光标跑到「真正要输入的位置」。
pub fn caret_screen_point(expected_pid: u32) -> Option<(i32, i32)> {
    // SAFETY: 纯查询；GUITHREADINFO 大小已初始化。
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return None;
        }
        let mut pid = 0u32;
        let tid = GetWindowThreadProcessId(fg, Some(&mut pid));
        if pid != expected_pid || tid == 0 {
            return None;
        }
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(tid, &mut info).is_err() {
            return None;
        }
        let caret = info.hwndCaret;
        if caret.is_invalid() || (info.rcCaret.right == info.rcCaret.left && info.rcCaret.bottom == info.rcCaret.top) {
            return None;
        }
        // rcCaret 是相对 caret 窗口客户区的坐标：左上角换屏幕坐标（零宽 caret 取左边）。
        let mut pt = POINT {
            x: info.rcCaret.left,
            y: info.rcCaret.top,
        };
        if !windows::Win32::Graphics::Gdi::ClientToScreen(caret, &mut pt).as_bool() {
            return None;
        }
        Some((pt.x, pt.y))
    }
}

/// 实时焦点元素快读（UIA GetFocusedElement + ValuePattern）：用于轻量校验与焦点确认。
///
/// 只读焦点元素，不遍历整棵树（毫秒级）；焦点不在 `expected_pid` 里返回 None。
pub struct FocusedInfo {
    pub name: String,
    pub value: Option<String>,
    pub editable: bool,
}

pub fn focused_info(expected_pid: u32) -> Option<FocusedInfo> {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationValuePattern, UIA_ValuePatternId,
    };
    // SAFETY: COM 初始化成对出现；下面都是只读 UIA 查询。
    let init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let initialized = init.is_ok();
    let result = (|| -> Option<FocusedInfo> {
        let automation: IUIAutomation = unsafe {
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
        }
        .ok()?;
        let element = unsafe { automation.GetFocusedElement() }.ok()?;
        let pid = u32::try_from(unsafe { element.CurrentProcessId() }.ok()?).ok()?;
        if pid != expected_pid {
            return None;
        }
        let name = unsafe { element.CurrentName() }
            .map(|s| s.to_string())
            .unwrap_or_default();
        let value = unsafe {
            element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
        }
        .ok()
        .and_then(|pattern| unsafe { pattern.CurrentValue() }.ok())
        .map(|s| s.to_string());
        Some(FocusedInfo {
            editable: value.is_some(),
            name,
            value,
        })
    })();
    if initialized {
        // SAFETY: 与上面的 CoInitializeEx 配对。
        unsafe { CoUninitialize() };
    }
    result
}

/// 在目标窗口的 UIA 树里按「名称提示 + 可编辑控件」找元素并 `SetFocus`（不依赖屏幕点命中）。
///
/// 覆盖层常驻置顶时 ElementFromPoint 可能命中覆盖层；这里从窗口 UIA 根节点出发遍历子树，
/// 优先匹配名称提示的可编辑控件（Edit/Document），找不到则取第一个可编辑控件。
pub fn focus_in_window(root_id: u64, name_hint: &str) -> bool {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationElement, UIA_DocumentControlTypeId,
        UIA_EditControlTypeId,
    };
    let Some(root) = hwnd_from_id(root_id) else {
        return false;
    };
    // SAFETY: COM 初始化成对出现；只做 UIA 查询 + SetFocus。
    let init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let initialized = init.is_ok();
    let result = (|| -> bool {
        let Ok(automation) =
            (unsafe { CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER) })
        else {
            return false;
        };
        let Ok(window) = (unsafe { automation.ElementFromHandle(root) }) else {
            return false;
        };
        let Ok(walker) = (unsafe { automation.ControlViewWalker() }) else {
            return false;
        };
        let hint = name_hint.trim();
        let is_editable = |el: &IUIAutomationElement| -> bool {
            let ctype = unsafe { el.CurrentControlType() }.map(|c| c.0).unwrap_or(0);
            ctype == UIA_EditControlTypeId.0 || ctype == UIA_DocumentControlTypeId.0
        };
        let mut stack: Vec<IUIAutomationElement> = vec![window];
        let mut visited = 0usize;
        let mut first_editable: Option<IUIAutomationElement> = None;
        while let Some(el) = stack.pop() {
            if visited >= 900 {
                break;
            }
            visited += 1;
            if is_editable(&el) {
                if !hint.is_empty() {
                    let name = unsafe { el.CurrentName() }.map(|s| s.to_string()).unwrap_or_default();
                    if name.trim() == hint {
                        if unsafe { el.SetFocus() }.is_ok() {
                            return true;
                        }
                    }
                } else if unsafe { el.SetFocus() }.is_ok() {
                    return true;
                }
                if first_editable.is_none() {
                    first_editable = Some(el.clone());
                }
            }
            if stack.len() > 2000 {
                continue;
            }
            let Ok(mut child) = (unsafe { walker.GetFirstChildElement(&el) }) else {
                continue;
            };
            loop {
                stack.push(child.clone());
                match unsafe { walker.GetNextSiblingElement(&child) } {
                    Ok(next) => child = next,
                    Err(_) => break,
                }
            }
        }
        if let Some(el) = first_editable {
            return unsafe { el.SetFocus() }.is_ok();
        }
        false
    })();
    if initialized {
        // SAFETY: 与上面的 CoInitializeEx 配对。
        unsafe { CoUninitialize() };
    }
    result
}

/// UIA SetFocus：按物理屏幕点取元素并设焦点，不动光标、不发任何输入事件。
///
/// computer-use-rs 的 `perform_secondary_action("focus")` 会先校验元素的 actions 列表，
/// 而 Chromium / Win32 文本控件通常不暴露名为 focus 的自定义 action（SetFocus 是接口），
/// 所以这里直接走 IUIAutomation，作为「真正 UIA 设焦点」的回退路径。
pub fn focus_at_px(x: i32, y: i32) -> crate::CuResult<()> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};

    // SAFETY: COM 初始化成对出现；ElementFromPoint / SetFocus 都是只读+焦点操作。
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let initialized = init.is_ok();
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                .map_err(|err| crate::CuError::UiaUnavailable(format!("初始化 UIA 失败：{err}")))?;
        let result = (|| {
            let element = automation.ElementFromPoint(POINT { x, y }).map_err(|err| {
                crate::CuError::UiaUnavailable(format!("ElementFromPoint 失败：{err}"))
            })?;
            element
                .SetFocus()
                .map_err(|err| crate::CuError::UiaUnavailable(format!("SetFocus 失败：{err}")))
        })();
        if initialized {
            CoUninitialize();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dip_conversion_is_lossless_at_100_percent() {
        for value in [-100, -1, 0, 1, 640, 1920] {
            assert_eq!(to_dip(value, 1.0), value);
            assert_eq!(to_px(value, 1.0), value);
        }
    }

    #[test]
    fn dip_conversion_handles_125_and_150_percent() {
        assert_eq!(to_dip(1250, 1.25), 1000);
        assert_eq!(to_px(1000, 1.25), 1250);
        assert_eq!(to_dip(1500, 1.5), 1000);
        assert_eq!(to_px(1000, 1.5), 1500);
        // 物理 1906 / 1.5 = 1270.67 → 1271
        assert_eq!(to_dip(1906, 1.5), 1271);
    }

    #[test]
    fn wheel_delta_is_at_least_one_notch_and_keeps_sign() {
        assert_eq!(wheel_delta(0), 0);
        assert_eq!(wheel_delta(1), 120, "不足一格的位移也要按一格算");
        assert_eq!(wheel_delta(60), 120);
        assert_eq!(wheel_delta(-60), -120);
        assert_eq!(wheel_delta(120), 120);
        assert_eq!(wheel_delta(-240), -240);
        assert_eq!(wheel_delta(300), 240);
    }

    #[test]
    fn lparam_packs_signed_screen_coordinates_in_low_high_words() {
        let packed = lparam_xy(-1, -2);
        assert_eq!((packed.0 as u32) & 0xFFFF, 0xFFFF, "低 16 位是 x");
        assert_eq!(((packed.0 as u32) >> 16) & 0xFFFF, 0xFFFE, "高 16 位是 y");
        let positive = lparam_xy(0x1234, 0x00AB);
        assert_eq!((positive.0 as u32) & 0xFFFF, 0x1234);
        assert_eq!(((positive.0 as u32) >> 16) & 0xFFFF, 0x00AB);
    }
}

/// 查询当前前台线程的键盘焦点子控件句柄（只读 `GetGUIThreadInfo`，用于校验与还原焦点位置）。
pub fn foreground_focus_hwnd_id() -> Option<u64> {
    use windows::Win32::UI::WindowsAndMessaging::{GetGUIThreadInfo, GUITHREADINFO};
    unsafe {
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(0, &mut info).is_ok() {
            let f = info.hwndFocus;
            if !f.is_invalid() {
                return u64::try_from(f.0.addr()).ok().filter(|&id| id != 0);
            }
        }
    }
    None
}

/// 临时给窗口挂上 `WS_EX_NOACTIVATE` 的 RAII 保护罩：在作用域内点击该窗口不会激活它、
/// 也不会把键盘焦点从用户当前窗口夺走，离开作用域自动恢复原扩展样式。
pub struct NoActivateScope {
    hwnd: HWND,
    old_style: isize,
}

impl NoActivateScope {
    pub fn new(hwnd_id: u64) -> Self {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE,
        };
        const WS_EX_NOACTIVATE_BITS: isize = 0x0800_0000;
        let mut applied = (None, 0isize);
        if let Some(hwnd) = hwnd_from_id(hwnd_id) {
            unsafe {
                let old = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, old | WS_EX_NOACTIVATE_BITS);
                if GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & WS_EX_NOACTIVATE_BITS != 0 {
                    applied = (Some(hwnd), old);
                }
            }
        }
        Self {
            hwnd: applied.0.unwrap_or(HWND(std::ptr::null_mut())),
            old_style: applied.1,
        }
    }
}

impl Drop for NoActivateScope {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            unsafe {
                windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
                    self.hwnd,
                    windows::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE,
                    self.old_style,
                );
            }
        }
    }
}

/// 判断目标点位命中的子控件是否为原生文本框，返回其句柄 id。
pub fn edit_hwnd_at_point(root_id: u64, x_px: i32, y_px: i32) -> Option<u64> {
    let target_id = child_at_point_in(root_id, x_px, y_px).unwrap_or(root_id);
    let hwnd = hwnd_from_id(target_id)?;
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    let _ = root_id;
    if edit_class_matches(hwnd) {
        Some(target_id)
    } else {
        None
    }
}

/// 不激活窗口、不转移键盘焦点，仅通过 `EM_CHARFROMPOS` + `EM_SETSEL` 把原生编辑框内部插入符
/// 定位到指定屏幕物理像素位置（不触发 `WM_LBUTTONDOWN`，避免编辑框自行 SetFocus 抢焦点）。
pub fn set_edit_caret_at_px(edit_id: u64, x_px: i32, y_px: i32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{SendMessageTimeoutW, SMTO_ABORTIFHUNG};
    const EM_CHARFROMPOS: u32 = 0x00D7;
    const EM_SETSEL: u32 = 0x00B1;
    let Some(hwnd) = hwnd_from_id(edit_id) else {
        return false;
    };
    let mut pt = POINT { x: x_px, y: y_px };
    unsafe {
        if !ScreenToClient(hwnd, &mut pt).as_bool() {
            return false;
        }
        let mut result: usize = 0;
        let lparam = LPARAM((((pt.y as u16 as u32) << 16) | (pt.x as u16 as u32)) as isize);
        let ok = SendMessageTimeoutW(
            hwnd,
            EM_CHARFROMPOS,
            WPARAM(0),
            lparam,
            SMTO_ABORTIFHUNG,
            200,
            Some(&mut result),
        );
        if ok.0 == 0 {
            return false;
        }
        let char_index = (result & 0xFFFF) as usize;
        let mut sel_res: usize = 0;
        let _ = SendMessageTimeoutW(
            hwnd,
            EM_SETSEL,
            WPARAM(char_index),
            LPARAM(char_index as isize),
            SMTO_ABORTIFHUNG,
            200,
            Some(&mut sel_res),
        );
        true
    }
}

/// 系统前台锁 RAII：在投递后台鼠标消息期间禁止任何进程切换前台窗口，离开作用域立即解锁。
pub struct ForegroundLockScope {
    locked: bool,
}

impl ForegroundLockScope {
    pub fn acquire() -> Self {
        #[link(name = "user32")]
        extern "system" {
            fn LockSetForegroundWindow(fLock: i32) -> i32;
        }
        let locked = unsafe { LockSetForegroundWindow(1) != 0 };
        Self { locked }
    }
}

impl Drop for ForegroundLockScope {
    fn drop(&mut self) {
        if self.locked {
            #[link(name = "user32")]
            extern "system" {
                fn LockSetForegroundWindow(fLock: i32) -> i32;
            }
            unsafe {
                let _ = LockSetForegroundWindow(0);
            }
        }
    }
}

/// 判断屏幕物理点当前最上层可见窗口是否就是目标根窗口或其直属子控件（而非同进程弹窗或其它应用）。
/// 只有返回 true 时，才允许对目标根窗口加临时免激活样式后做真鼠标点击。
pub fn point_belongs_to_root(root_id: u64, x_px: i32, y_px: i32, expected_pid: u32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GA_ROOT};
    let root = match hwnd_from_id(root_id) {
        Some(h) => h,
        None => return false,
    };
    let hit = unsafe { WindowFromPoint(POINT { x: x_px, y: y_px }) };
    if hit.0.is_null() {
        return false;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hit, Some(&mut pid)) };
    if pid != expected_pid {
        return false;
    }
    let ancestor = unsafe { GetAncestor(hit, GA_ROOT) };
    ancestor == root
}
