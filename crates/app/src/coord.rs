//! 多实例辉光协调：同一时刻桌面上只保留「最近活跃实例」的海浪辉光。
//!
//! 背景：Agent 客户端可能同时拉起多个 `prism-cu.exe --mcp` 实例。每个实例各有一张全屏透明覆盖层，
//! 若各自点亮辉光就会出现多层海浪叠加；某个实例断开退出后，另一个空闲实例的海浪仍留在屏幕上，
//! 视觉上像「进程退出了但辉光没灭」。
//!
//! 机制：主线程创建一个 0×0 不可见顶层窗口（由 tao 事件循环的消息泵顺带分发，不占额外线程），
//! 注册全局窗口消息 `prism-cu/glow-claim-v1`。本实例开始 agent 动作时用 `SendNotifyMessageW`
//! 非阻塞广播自己的 PID（不等任何窗口处理，绝不卡死本进程）；收到其它实例声明的实例在本地
//! 立即收起辉光环并隐藏覆盖层（不发 `@@event` 到 stderr，不污染各自的会话事件流）。

use std::sync::{Arc, OnceLock};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, RegisterClassW, RegisterWindowMessageW, SendNotifyMessageW,
    HWND_BROADCAST, WNDCLASSW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};

type ClaimCallback = Arc<dyn Fn(u32) + Send + Sync>;

static CLAIM_CB: OnceLock<ClaimCallback> = OnceLock::new();
static GLOW_MSG: OnceLock<u32> = OnceLock::new();

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let coord_msg = GLOW_MSG.get().copied().unwrap_or(0);
    if coord_msg != 0 && msg == coord_msg {
        let pid = wparam.0 as u32;
        if pid != 0 && pid != std::process::id() {
            if let Some(cb) = CLAIM_CB.get() {
                cb(pid);
            }
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// 必须在主线程、进入 tao 事件循环前调用一次：创建协调窗口并挂上回调。
pub fn install(on_other_claim: ClaimCallback) -> bool {
    if CLAIM_CB.set(on_other_claim).is_err() {
        return false;
    }
    let msg_name = wide("prism-cu/glow-claim-v1");
    let msg = unsafe { RegisterWindowMessageW(PCWSTR(msg_name.as_ptr())) };
    if msg == 0 {
        return false;
    }
    let _ = GLOW_MSG.set(msg);

    let class_name = wide(&format!("prism-cu-coord-{}", std::process::id()));
    let Ok(module) = (unsafe { GetModuleHandleW(None) }) else {
        return false;
    };
    let hinst = HINSTANCE(module.0);
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinst,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    unsafe { RegisterClassW(&wc) };
    // 不能用 HWND_MESSAGE：HWND_BROADCAST 只投递给顶层窗口。
    // 0×0 不可见 + WS_EX_TOOLWINDOW，不显示、不进任务栏、不抢焦点。
    let created = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(class_name.as_ptr()),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst),
            None,
        )
    };
    created.is_ok()
}

/// 非阻塞广播「本实例正在活跃使用辉光」。
pub fn claim_glow() {
    if let Some(msg) = GLOW_MSG.get().copied() {
        unsafe {
            let _ = SendNotifyMessageW(
                HWND_BROADCAST,
                msg,
                WPARAM(std::process::id() as usize),
                LPARAM(0),
            );
        }
    }
}
