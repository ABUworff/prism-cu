//! 少量 Win32 互操作：stdin 是否管道、提权状态/请求、覆盖层穿透样式、本地时间。

use core::ffi::c_void;

use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_PIPE};
use windows::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, GWL_STYLE, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SWP_NOSIZE, SW_SHOWNORMAL,
    WS_CAPTION, WS_CLIPSIBLINGS, WS_EX_APPWINDOW, WS_EX_CLIENTEDGE, WS_EX_DLGMODALFRAME,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_EX_WINDOWEDGE,
    WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP, WS_SIZEBOX, WS_SYSMENU, WS_THICKFRAME,
};

/// 只有真正接到管道（Agent 以 stdio 拉起）才算 MCP 模式；控制台/无句柄/文件重定向都不算。
pub fn stdin_is_pipe() -> bool {
    unsafe {
        let Ok(handle) = GetStdHandle(STD_INPUT_HANDLE) else {
            return false;
        };
        if handle.is_invalid() {
            return false;
        }
        GetFileType(handle) == FILE_TYPE_PIPE
    }
}

/// 当前进程是否以管理员令牌运行（UAC 提升后为 true）。
pub fn is_elevated() -> bool {
    unsafe {
        let mut token = windows::Win32::Foundation::HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut info = TOKEN_ELEVATION::default();
        let mut returned = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut info as *mut _ as *mut c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && info.TokenIsElevated != 0
    }
}

/// 覆盖层窗口：在 tao 的 ignore_cursor_events 之外，再补 NOACTIVATE / TOOLWINDOW / LAYERED / TRANSPARENT，
/// 然后 SWP_FRAMECHANGED 让扩展样式立即生效（不抢焦点、不进任务栏、整窗鼠标穿透）。
/// tao 0.38 的 `to_window_styles()` 无条件带 `WS_CAPTION | WS_SYSMENU`，且每次 `set_visible`
/// 触发 `apply_diff` 都会重写 `GWL_STYLE`/`GWL_EXSTYLE`，把标题栏与我们的穿透扩展样式刷回去。
/// 因此在覆盖层每次显示后都必须重设一次纯 `WS_POPUP` 无边框样式。
fn apply_overlay_styles(h: HWND) {
    unsafe {
        let style = GetWindowLongPtrW(h, GWL_STYLE) as u32;
        let clean_style = (style
            & !(WS_CAPTION.0
                | WS_THICKFRAME.0
                | WS_SYSMENU.0
                | WS_MINIMIZEBOX.0
                | WS_MAXIMIZEBOX.0
                | WS_SIZEBOX.0))
            | WS_POPUP.0
            | WS_CLIPSIBLINGS.0;
        SetWindowLongPtrW(h, GWL_STYLE, clean_style as isize);

        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        let clean_ex = (ex
            & !(WS_EX_WINDOWEDGE.0
                | WS_EX_CLIENTEDGE.0
                | WS_EX_DLGMODALFRAME.0
                | WS_EX_APPWINDOW.0))
            | WS_EX_LAYERED.0
            | WS_EX_TRANSPARENT.0
            | WS_EX_NOACTIVATE.0
            | WS_EX_TOOLWINDOW.0;
        SetWindowLongPtrW(h, GWL_EXSTYLE, clean_ex as isize);

        // DWM 窗口圆角偏好设为不圆角（DWMWA_WINDOW_CORNER_PREFERENCE = 33, DWMWCP_DONOTROUND = 1）
        #[link(name = "dwmapi")]
        extern "system" {
            fn DwmSetWindowAttribute(hwnd: *mut c_void, attr: u32, val: *const c_void, size: u32) -> i32;
        }
        let corner: u32 = 1;
        let _ = DwmSetWindowAttribute(h.0 as *mut c_void, 33, &corner as *const u32 as *const c_void, 4);
    }
}

/// 创建期调用：只改样式、不移动隐藏窗口的位置。
pub fn overlay_click_through(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let h = HWND(hwnd as *mut c_void);
    apply_overlay_styles(h);
    unsafe {
        let _ = SetWindowPos(
            h,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

/// 显示覆盖层后调用：在 tao `set_visible(true)` 之后再次加固无边框与穿透样式，
/// 并把外框精确放到主屏矩形 `(x, y, w, h)`（此时已无 `WS_CAPTION`，外框即客户区，WebView2 铺满全屏）。
pub fn enforce_overlay_frameless(hwnd: isize, x: i32, y: i32, w: i32, h_px: i32) {
    if hwnd == 0 {
        return;
    }
    let h = HWND(hwnd as *mut c_void);
    apply_overlay_styles(h);
    unsafe {
        let _ = SetWindowPos(
            h,
            None,
            x,
            y,
            w.max(1),
            h_px.max(1),
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

/// 覆盖层显隐：显示一律用 SW_SHOWNOACTIVATE，隐藏用 SW_HIDE，绝不激活或抢走前台焦点。
pub fn set_overlay_visible_noactivate(hwnd: isize, show: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE, SW_SHOWNOACTIVATE};
    if hwnd == 0 {
        return;
    }
    let h = HWND(hwnd as *mut c_void);
    if show {
        apply_overlay_styles(h);
    }
    unsafe {
        let _ = ShowWindow(h, if show { SW_SHOWNOACTIVATE } else { SW_HIDE });
    }
}

/// 自检探针：返回 `(是否带 WS_CAPTION, 外框矩形 l,t,r,b, 客户区原点 x,y)`。
pub fn overlay_frame_probe(hwnd: isize) -> (bool, (i32, i32, i32, i32), (i32, i32)) {
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    let h = HWND(hwnd as *mut c_void);
    unsafe {
        let has_caption = (GetWindowLongPtrW(h, GWL_STYLE) as u32 & WS_CAPTION.0) != 0;
        let mut r = RECT::default();
        let _ = GetWindowRect(h, &mut r);
        let mut p = POINT { x: 0, y: 0 };
        let _ = ClientToScreen(h, &mut p);
        (has_caption, (r.left, r.top, r.right, r.bottom), (p.x, p.y))
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `ShellExecuteW("runas", 自身 exe, params)`；返回 false 表示用户取消（ERROR_CANCELLED）或失败。

/// 让无边框窗口的**客户区原点**对齐屏幕 `(target_x, target_y)`。
///
/// Win10/11 的窗口可能带 DWM 隐形边框：外框在 (0,0) 时客户区实际从 (8,1) 开始，
/// 导致覆盖层所有 CSS 坐标整体右/下偏移。按客户区实测原点修正外框位置。
pub fn align_client_origin(hwnd: isize, target_x: i32, target_y: i32) -> (i32, i32) {
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
    };
    let h = HWND(hwnd as *mut core::ffi::c_void);
    let mut origin = POINT { x: 0, y: 0 };
    let mut rect = RECT::default();
    // SAFETY: 纯查询 + 调整窗口位置（不改大小/层级/激活状态）。
    unsafe {
        let _ = ClientToScreen(h, &mut origin);
        let _ = GetWindowRect(h, &mut rect);
    }
    let dx = target_x - origin.x;
    let dy = target_y - origin.y;
    if dx != 0 || dy != 0 {
        // SAFETY: 同上。
        let _ = unsafe {
            SetWindowPos(
                h,
                None,
                rect.left + dx,
                rect.top + dy,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
    }
    (dx, dy)
}

pub fn launch_elevated(params: &str) -> bool {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    if exe.is_empty() {
        return false;
    }
    let verb = wide("runas");
    let file = wide(&exe);
    let args = wide(params);
    unsafe {
        let result = ShellExecuteW(
            None,
            windows::core::PCWSTR(verb.as_ptr()),
            windows::core::PCWSTR(file.as_ptr()),
            windows::core::PCWSTR(args.as_ptr()),
            windows::core::PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        result.0 as isize > 32
    }
}

/// 本地时间 `HH:MM:SS`（操作记录里的 time 字段）。
pub fn local_hms() -> String {
    let t = unsafe { GetLocalTime() };
    format!("{:02}:{:02}:{:02}", t.wHour, t.wMinute, t.wSecond)
}

/// 本地时间戳 `YYYYMMDD-HHMMSS`（导出文件名用）。
pub fn local_stamp() -> String {
    let t = unsafe { GetLocalTime() };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

/// 本地时间 `YYYY-MM-DD HH:MM:SS`（自检报告用）。
pub fn local_datetime() -> String {
    let t = unsafe { GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

/// `PRISM_CU_TRACE=1` 时把关键步骤打到 stderr（默认安静，便于诊断启动卡点）。
pub fn trace(msg: &str) {
    if std::env::var_os("PRISM_CU_TRACE").is_some() {
        eprintln!("[prism-cu:trace] {msg}");
    }
}

/// 当前进程是否已加载某个 DLL（用于识别自动化沙箱注入的 tsbx.dll）。
pub fn has_module(name: &str) -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    if name.is_empty() {
        return false;
    }
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { GetModuleHandleW(PCWSTR(wide.as_ptr())).is_ok() }
}
