#![allow(non_snake_case, unused_variables)]

use std::cell::Cell;
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use minhook::MinHook;
use windows::core::{s, w, BOOL, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Memory::{MapViewOfFile, OpenFileMappingW, FILE_MAP_ALL_ACCESS, FILE_MAP_READ, FILE_MAP_WRITE};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, ToUnicodeEx, MAP_VIRTUAL_KEY_TYPE, VK_CONTROL, VK_LBUTTON, VK_LCONTROL,
    VK_LMENU, VK_LSHIFT, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::*;

#[path = "proto.rs"]
mod proto;
use proto::*;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn DisableThreadLibraryCalls(hLibModule: HINSTANCE) -> BOOL;
}

static SHM: OnceLock<usize> = OnceLock::new();

thread_local! {
    static IN_AGENT: Cell<bool> = const { Cell::new(false) };
}

static V_CTRL: AtomicBool = AtomicBool::new(false);
static V_SHIFT: AtomicBool = AtomicBool::new(false);
static V_ALT: AtomicBool = AtomicBool::new(false);
static V_LBUTTON: AtomicBool = AtomicBool::new(false);
static CMD_BUSY: AtomicBool = AtomicBool::new(false);

struct ScopeGuard;
impl ScopeGuard {
    fn enter() -> Self {
        reset_virtuals();
        IN_AGENT.with(|c| c.set(true));
        ScopeGuard
    }
}
impl Drop for ScopeGuard {
    fn drop(&mut self) {
        IN_AGENT.with(|c| c.set(false));
        reset_virtuals();
    }
}

fn reset_virtuals() {
    V_CTRL.store(false, Ordering::Relaxed);
    V_SHIFT.store(false, Ordering::Relaxed);
    V_ALT.store(false, Ordering::Relaxed);
    V_LBUTTON.store(false, Ordering::Relaxed);
}

fn in_agent_scope() -> bool {
    let Some(&p) = SHM.get() else { return false; };
    let ok = unsafe { (*(p as *const SharedState)).enabled.load(Ordering::Acquire) == 1 };
    ok && IN_AGENT.with(|c| c.get())
}

fn shm() -> &'static SharedState {
    unsafe { &*(SHM.get().copied().unwrap() as *const SharedState) }
}

fn is_ctrl_vk(vk: i32) -> bool {
    matches!(
        vk,
        v if v == VK_CONTROL.0 as i32 || v == VK_LCONTROL.0 as i32 || v == VK_RCONTROL.0 as i32
    )
}
fn is_shift_vk(vk: i32) -> bool {
    matches!(
        vk,
        v if v == VK_SHIFT.0 as i32 || v == VK_LSHIFT.0 as i32 || v == VK_RSHIFT.0 as i32
    )
}
fn is_alt_vk(vk: i32) -> bool {
    matches!(
        vk,
        v if v == VK_MENU.0 as i32 || v == VK_LMENU.0 as i32 || v == VK_RMENU.0 as i32
    )
}

type GetCursorPosFn = unsafe extern "system" fn(*mut POINT) -> BOOL;
type GetKeyStateFn = unsafe extern "system" fn(i32) -> i16;
type GetKeyboardStateFn = unsafe extern "system" fn(*mut u8) -> BOOL;
type SetFocusFn = unsafe extern "system" fn(HWND) -> HWND;
type SetBoolHwndFn = unsafe extern "system" fn(HWND) -> BOOL;
type GetMessageFn = unsafe extern "system" fn(*mut MSG, HWND, u32, u32) -> BOOL;
type PeekMessageFn = unsafe extern "system" fn(*mut MSG, HWND, u32, u32, u32) -> BOOL;
type GetMessagePosFn = unsafe extern "system" fn() -> u32;
type GetFocusFn = unsafe extern "system" fn() -> HWND;
type SetCursorPosFn = unsafe extern "system" fn(i32, i32) -> BOOL;
type SetCaptureFn = unsafe extern "system" fn(HWND) -> HWND;
type GetCaptureFn = unsafe extern "system" fn() -> HWND;
type ReleaseCaptureFn = unsafe extern "system" fn() -> BOOL;

static ORIG_GETCURSORPOS: OnceLock<GetCursorPosFn> = OnceLock::new();
static ORIG_GETKEYSTATE: OnceLock<GetKeyStateFn> = OnceLock::new();
static ORIG_GETASYNCKEYSTATE: OnceLock<GetKeyStateFn> = OnceLock::new();
static ORIG_GETKEYBOARDSTATE: OnceLock<GetKeyboardStateFn> = OnceLock::new();
static ORIG_SETFOCUS: OnceLock<SetFocusFn> = OnceLock::new();
static ORIG_SETACTIVE: OnceLock<SetFocusFn> = OnceLock::new();
static ORIG_SETFOREGROUND: OnceLock<SetBoolHwndFn> = OnceLock::new();
static ORIG_GETMESSAGE: OnceLock<GetMessageFn> = OnceLock::new();
static ORIG_PEEKMESSAGE: OnceLock<PeekMessageFn> = OnceLock::new();
static ORIG_GETMESSAGEPOS: OnceLock<GetMessagePosFn> = OnceLock::new();
static ORIG_GETFOCUS: OnceLock<GetFocusFn> = OnceLock::new();
static ORIG_SETCURSORPOS: OnceLock<SetCursorPosFn> = OnceLock::new();
static ORIG_SETCAPTURE: OnceLock<SetCaptureFn> = OnceLock::new();
static ORIG_GETCAPTURE: OnceLock<GetCaptureFn> = OnceLock::new();
static ORIG_RELEASECAPTURE: OnceLock<ReleaseCaptureFn> = OnceLock::new();

thread_local! {
    static AGENT_CAPTURE: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CloseHandle(h: *mut c_void) -> BOOL;
}

#[link(name = "user32")]
unsafe extern "system" {
    #[link_name = "IsWindow"]
    fn raw_is_window(hwnd: HWND) -> BOOL;
    #[link_name = "IsChild"]
    fn raw_is_child(parent: HWND, child: HWND) -> BOOL;
    fn VkKeyScanExW(ch: u16, hkl: *mut c_void) -> i16;
    fn GetKeyboardLayout(idThread: u32) -> *mut c_void;
}

fn enabled_on() -> bool {
    SHM.get()
        .map(|&p| unsafe { (*(p as *const SharedState)).enabled.load(Ordering::Acquire) == 1 })
        .unwrap_or(false)
}

unsafe fn set_virtual_focus_inner(target: HWND) {
    if !enabled_on() {
        return;
    }
    let s = shm();
    let old = HWND(s.focus_hwnd.load(Ordering::Relaxed) as *mut c_void);
    if old.0 == target.0 {
        return;
    }
    s.focus_hwnd.store(target.0 as usize, Ordering::Relaxed);
    unsafe {
        if !old.0.is_null() && raw_is_window(old).as_bool() {
            let _ = send_timeout(old, WM_KILLFOCUS, target.0 as usize, 0);
        }
        if !target.0.is_null() && raw_is_window(target).as_bool() {
            let _ = send_timeout(target, WM_SETFOCUS, old.0 as usize, 0);
        }
    }
}

/// Only execute agent commands on the UI thread that owns root_hwnd.
fn is_target_ui_thread() -> bool {
    let s = shm();
    let rh = s.root_hwnd.load(Ordering::Relaxed);
    if rh == 0 {
        return true;
    }
    let mut pid = 0u32;
    let tid = unsafe { GetWindowThreadProcessId(HWND(rh as *mut c_void), Some(&mut pid)) };
    tid != 0 && tid == unsafe { GetCurrentThreadId() }
}

fn maybe_run_pending_cmd(fallback_hwnd: HWND) {
    if SHM.get().is_none() {
        return;
    }
    let s = shm();
    if !is_target_ui_thread() {
        return;
    }
    let req = s.cmd_requested.load(Ordering::Acquire);
    if req == s.cmd_done.load(Ordering::Relaxed) {
        return;
    }
    if CMD_BUSY.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }
    if s.enabled.load(Ordering::Acquire) != 1 {
        s.cmd_result.store(-2, Ordering::Relaxed);
        s.cmd_done.store(req, Ordering::Release);
        CMD_BUSY.store(false, Ordering::SeqCst);
        return;
    }
    let r = catch_unwind(AssertUnwindSafe(|| unsafe { execute_agent_cmd(fallback_hwnd) })).unwrap_or(-500);
    s.cmd_result.store(r, Ordering::Relaxed);
    s.cmd_done.store(req, Ordering::Release);
    CMD_BUSY.store(false, Ordering::SeqCst);
}

unsafe extern "system" fn hk_get_message(msg: *mut MSG, hwnd: HWND, min: u32, max: u32) -> BOOL {
    maybe_run_pending_cmd(hwnd);
    let r = ORIG_GETMESSAGE.get().unwrap()(msg, hwnd, min, max);
    maybe_run_pending_cmd(hwnd);
    r
}

unsafe extern "system" fn hk_peek_message(msg: *mut MSG, hwnd: HWND, min: u32, max: u32, remove: u32) -> BOOL {
    maybe_run_pending_cmd(hwnd);
    ORIG_PEEKMESSAGE.get().unwrap()(msg, hwnd, min, max, remove)
}

unsafe extern "system" fn hk_get_cursor_pos(lp: *mut POINT) -> BOOL {
    if in_agent_scope() && !lp.is_null() {
        let s = shm();
        s.cursor_virt_hits.fetch_add(1, Ordering::Relaxed);
        (*lp).x = s.x.load(Ordering::Relaxed);
        (*lp).y = s.y.load(Ordering::Relaxed);
        return BOOL(1);
    }
    ORIG_GETCURSORPOS.get().unwrap()(lp)
}

unsafe extern "system" fn hk_get_message_pos() -> u32 {
    if in_agent_scope() {
        let s = shm();
        let x = s.x.load(Ordering::Relaxed) as u32;
        let y = s.y.load(Ordering::Relaxed) as u32;
        return ((y & 0xFFFF) << 16) | (x & 0xFFFF);
    }
    ORIG_GETMESSAGEPOS.get().unwrap()()
}

unsafe extern "system" fn hk_get_focus() -> HWND {
    if enabled_on() && is_target_ui_thread() {
        let fh = shm().focus_hwnd.load(Ordering::Relaxed);
        if fh != 0 {
            return HWND(fh as *mut c_void);
        }
    }
    ORIG_GETFOCUS.get().unwrap()()
}

unsafe extern "system" fn hk_set_cursor_pos(x: i32, y: i32) -> BOOL {
    if in_agent_scope() {
        // Never move the physical pointer; retarget the virtual cursor instead.
        let s = shm();
        s.x.store(x, Ordering::Relaxed);
        s.y.store(y, Ordering::Relaxed);
        return BOOL(1);
    }
    ORIG_SETCURSORPOS.get().unwrap()(x, y)
}

unsafe extern "system" fn hk_set_capture(hwnd: HWND) -> HWND {
    if in_agent_scope() {
        // Never let the target capture the user's physical mouse from background automation.
        let prev = AGENT_CAPTURE.with(|c| c.replace(hwnd));
        return prev;
    }
    ORIG_SETCAPTURE.get().unwrap()(hwnd)
}

unsafe extern "system" fn hk_get_capture() -> HWND {
    if in_agent_scope() {
        return AGENT_CAPTURE.with(|c| c.get());
    }
    ORIG_GETCAPTURE.get().unwrap()()
}

unsafe extern "system" fn hk_release_capture() -> BOOL {
    if in_agent_scope() {
        AGENT_CAPTURE.with(|c| c.set(HWND(std::ptr::null_mut())));
        return BOOL(1);
    }
    ORIG_RELEASECAPTURE.get().unwrap()()
}

#[inline]
fn virt_mods(s: &SharedState) -> (bool, bool, bool) {
    let m = s.mods.load(Ordering::Relaxed);
    (
        V_CTRL.load(Ordering::Relaxed) || (m & MOD_CTRL != 0),
        V_SHIFT.load(Ordering::Relaxed) || (m & MOD_SHIFT != 0),
        V_ALT.load(Ordering::Relaxed) || (m & MOD_ALT != 0),
    )
}

unsafe extern "system" fn hk_get_key_state(vk: i32) -> i16 {
    if in_agent_scope() {
        let s = shm();
        let (c, sh, al) = virt_mods(s);
        // Pure virtual state: never fall back to physical keyboard modifier state.
        if is_ctrl_vk(vk) {
            s.key_virt_hits.fetch_add(1, Ordering::Relaxed);
            return if c { 0x8000u16 as i16 } else { 0 };
        }
        if is_shift_vk(vk) {
            return if sh { 0x8000u16 as i16 } else { 0 };
        }
        if is_alt_vk(vk) {
            return if al { 0x8000u16 as i16 } else { 0 };
        }
        if vk == VK_LBUTTON.0 as i32 {
            return if V_LBUTTON.load(Ordering::Relaxed) { 0x8000u16 as i16 } else { 0 };
        }
    }
    ORIG_GETKEYSTATE.get().unwrap()(vk)
}

unsafe extern "system" fn hk_get_async_key_state(vk: i32) -> i16 {
    if in_agent_scope() {
        let (c, sh, al) = virt_mods(shm());
        if is_ctrl_vk(vk) {
            return if c { 0x8000u16 as i16 } else { 0 };
        }
        if is_shift_vk(vk) {
            return if sh { 0x8000u16 as i16 } else { 0 };
        }
        if is_alt_vk(vk) {
            return if al { 0x8000u16 as i16 } else { 0 };
        }
        if vk == VK_LBUTTON.0 as i32 {
            return if V_LBUTTON.load(Ordering::Relaxed) { 0x8000u16 as i16 } else { 0 };
        }
    }
    ORIG_GETASYNCKEYSTATE.get().unwrap()(vk)
}

unsafe extern "system" fn hk_get_keyboard_state(buf: *mut u8) -> BOOL {
    let ok = ORIG_GETKEYBOARDSTATE.get().unwrap()(buf);
    if in_agent_scope() && !buf.is_null() {
        let (c, sh, al) = virt_mods(shm());
        *buf.add(VK_CONTROL.0 as usize) = if c { 0x80 } else { 0 };
        *buf.add(VK_LCONTROL.0 as usize) = if c { 0x80 } else { 0 };
        *buf.add(VK_RCONTROL.0 as usize) = if c { 0x80 } else { 0 };
        *buf.add(VK_SHIFT.0 as usize) = if sh { 0x80 } else { 0 };
        *buf.add(VK_MENU.0 as usize) = if al { 0x80 } else { 0 };
    }
    ok
}

unsafe extern "system" fn hk_set_focus(hwnd: HWND) -> HWND {
    if in_agent_scope() {
        shm().focus_blocked.fetch_add(1, Ordering::Relaxed);
        return hwnd;
    }
    ORIG_SETFOCUS.get().unwrap()(hwnd)
}

unsafe extern "system" fn hk_set_foreground(hwnd: HWND) -> BOOL {
    if in_agent_scope() {
        shm().focus_blocked.fetch_add(1, Ordering::Relaxed);
        return BOOL(1);
    }
    ORIG_SETFOREGROUND.get().unwrap()(hwnd)
}

unsafe extern "system" fn hk_set_active(hwnd: HWND) -> HWND {
    if in_agent_scope() {
        shm().focus_blocked.fetch_add(1, Ordering::Relaxed);
        return hwnd;
    }
    ORIG_SETACTIVE.get().unwrap()(hwnd)
}

fn lparam_xy(cx: i32, cy: i32) -> LPARAM {
    LPARAM((((cy as u16 as u32) << 16) | (cx as u16 as u32)) as isize)
}

#[link(name = "user32")]
unsafe extern "system" {
    #[link_name = "SendMessageTimeoutW"]
    fn raw_send_message_timeout(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, flags: u32, timeout: u32, out: *mut usize) -> LRESULT;
}

unsafe fn send_timeout(hwnd: HWND, msg: u32, wp: usize, lp: isize) -> LRESULT {
    send_checked(hwnd, msg, wp, lp).unwrap_or(LRESULT(0))
}

/// Returns None when SendMessageTimeoutW failed/timed out (so 0-valued message results are not conflated with failure).
unsafe fn send_checked(hwnd: HWND, msg: u32, wp: usize, lp: isize) -> Option<LRESULT> {
    let mut out: usize = 0;
    let r = unsafe {
        raw_send_message_timeout(hwnd, msg, WPARAM(wp), LPARAM(lp), SMTO_ABORTIFHUNG.0 as u32, 800, &mut out as *mut usize)
    };
    // When lResult out-ptr is non-null, SendMessageTimeoutW returns success flag in r and message result in out.
    if r.0 != 0 { Some(LRESULT(out as isize)) } else { None }
}

unsafe fn find_child_at(root: HWND, sx: i32, sy: i32) -> HWND {
    // Walk down by Z-order-aware hit-testing instead of EnumChildWindows reverse-Z overwrite.
    let mut current = root;
    for _ in 0..16 {
        let mut pt = POINT { x: sx, y: sy };
        if !unsafe { ScreenToClient(current, &mut pt) }.as_bool() {
            break;
        }
        let flags = CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT;
        let child = unsafe { ChildWindowFromPointEx(current, pt, flags) };
        if child.0.is_null() || child.0 == current.0 {
            break;
        }
        current = child;
    }
    current
}

fn resolve_target(root: HWND, explicit_hwnd: usize) -> HWND {
    if explicit_hwnd != 0 {
        HWND(explicit_hwnd as *mut c_void)
    } else {
        root
    }
}

fn resolve_key_target(root: HWND, explicit_hwnd: usize) -> HWND {
    if explicit_hwnd != 0 {
        return HWND(explicit_hwnd as *mut c_void);
    }
    let vf = shm().focus_hwnd.load(Ordering::Relaxed);
    if vf != 0 {
        let h = HWND(vf as *mut c_void);
        if unsafe { raw_is_window(h) }.as_bool() {
            return h;
        }
    }
    unsafe {
        let mut gti = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let tid = GetWindowThreadProcessId(root, None);
        let _ = GetGUIThreadInfo(tid, &mut gti);
        if !gti.hwndFocus.0.is_null() && (gti.hwndFocus.0 == root.0 || raw_is_child(root, gti.hwndFocus).as_bool()) {
            gti.hwndFocus
        } else {
            root
        }
    }
}

unsafe fn do_click(root: HWND, s: &SharedState) -> i32 {
    let sx = s.x.load(Ordering::Relaxed);
    let sy = s.y.load(Ordering::Relaxed);
    let explicit = s.target_hwnd.load(Ordering::Relaxed);
    let target = if explicit != 0 {
        HWND(explicit as *mut c_void)
    } else {
        let f = unsafe { find_child_at(root, sx, sy) };
        if f.0.is_null() { root } else { f }
    };
    let mut pt = POINT { x: sx, y: sy };
    unsafe {
        let _ = ScreenToClient(target, &mut pt);
    }
    let lp = lparam_xy(pt.x, pt.y).0;
    let (down, up, mk, dbl) = match s.button.load(Ordering::Relaxed) {
        1 => (WM_RBUTTONDOWN, WM_RBUTTONUP, 0x0002usize, WM_RBUTTONDBLCLK),
        2 => (WM_MBUTTONDOWN, WM_MBUTTONUP, 0x0010usize, WM_MBUTTONDBLCLK),
        _ => (WM_LBUTTONDOWN, WM_LBUTTONUP, 0x0001usize, WM_LBUTTONDBLCLK),
    };

    if s.button.load(Ordering::Relaxed) == 0 {
        // Clicking focuses the hit control in virtual focus space only.
        unsafe { set_virtual_focus_inner(target) };
    }

    unsafe {
        let _ = send_timeout(target, WM_MOUSEMOVE, 0, lp);
        std::thread::sleep(Duration::from_millis(6));
        let ht = send_timeout(target, WM_NCHITTEST, 0, lparam_xy(sx, sy).0).0 as u32 & 0xFFFF;
        let ht = if ht == 0 { 1 } else { ht }; // HTCLIENT fallback
        let ma_lp = ((ht as u32) | ((down as u32) << 16)) as isize;
        let _ = send_timeout(target, WM_MOUSEACTIVATE, root.0 as usize, ma_lp);
    }

    let count = s.count.load(Ordering::Relaxed).max(1).min(3);
    for i in 0..count {
        let msg_down = if i > 0 { dbl } else { down };
        if down == WM_LBUTTONDOWN {
            V_LBUTTON.store(true, Ordering::Relaxed);
        }
        unsafe {
            let _ = send_timeout(target, msg_down, mk, lp);
        }
        V_LBUTTON.store(false, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(10));
        unsafe {
            let _ = send_timeout(target, up, 0, lp);
        }
        if i + 1 < count {
            std::thread::sleep(Duration::from_millis(30));
        }
    }
    1
}

unsafe fn do_focus(root: HWND, s: &SharedState) -> i32 {
    let t = resolve_target(root, s.target_hwnd.load(Ordering::Relaxed));
    // Pure virtual focus: never touches OS thread focus or foreground.
    unsafe { set_virtual_focus_inner(t) };
    1
}

unsafe fn do_scroll(root: HWND, s: &SharedState) -> i32 {
    let sx = s.x.load(Ordering::Relaxed);
    let sy = s.y.load(Ordering::Relaxed);
    let target = resolve_target(root, s.target_hwnd.load(Ordering::Relaxed));
    let target = if target.0 == root.0 && s.target_hwnd.load(Ordering::Relaxed) == 0 {
        let f = unsafe { find_child_at(root, sx, sy) };
        if f.0.is_null() { root } else { f }
    } else {
        target
    };
    let dx = s.scroll_dx.load(Ordering::Relaxed);
    let dy = s.scroll_dy.load(Ordering::Relaxed);
    if dx == 0 && dy == 0 {
        return -110;
    }
    unsafe {
        let mut pt = POINT { x: sx, y: sy };
        let _ = ScreenToClient(target, &mut pt);
        let _ = send_timeout(target, WM_MOUSEMOVE, 0, lparam_xy(pt.x, pt.y).0);
        let align = |v: i32| -> i32 {
            if v == 0 { 0 } else { v.signum() * (v.abs() / 120).max(1) * 120 }
        };
        let lparam = lparam_xy(sx, sy).0 as usize;
        if dy != 0 {
            let packed = (align(dy) as u32) << 16;
            if send_checked(target, WM_MOUSEWHEEL, packed as usize, lparam as isize).is_none() {
                return -111;
            }
        }
        if dx != 0 {
            let packed = (align(dx) as u32) << 16;
            if send_checked(target, WM_MOUSEHWHEEL, packed as usize, lparam as isize).is_none() {
                return -112;
            }
        }
    }
    1
}

unsafe fn do_drag(root: HWND, s: &SharedState) -> i32 {
    let fx = s.x.load(Ordering::Relaxed);
    let fy = s.y.load(Ordering::Relaxed);
    let tx = s.x2.load(Ordering::Relaxed);
    let ty = s.y2.load(Ordering::Relaxed);
    let steps = s.count.load(Ordering::Relaxed).clamp(2, 40) as i32;
    let ftarget = find_child_at(root, fx, fy);
    let ftarget = if ftarget.0.is_null() { root } else { ftarget };
    let screen_pt = |x: i32, y: i32| {
        let mut p = POINT { x, y };
        unsafe {
            let _ = ScreenToClient(ftarget, &mut p);
        }
        lparam_xy(p.x, p.y).0
    };

    unsafe {
        set_virtual_focus_inner(ftarget);
        s.x.store(fx, Ordering::Relaxed);
        s.y.store(fy, Ordering::Relaxed);
        let lp0 = screen_pt(fx, fy);
        let _ = send_timeout(ftarget, WM_MOUSEMOVE, 0, lp0);
        let ht = send_timeout(ftarget, WM_NCHITTEST, 0, lparam_xy(fx, fy).0).0 as u32 & 0xFFFF;
        let ht = if ht == 0 { 1 } else { ht };
        let _ = send_timeout(ftarget, WM_MOUSEACTIVATE, root.0 as usize, ((ht as u32) | ((WM_LBUTTONDOWN as u32) << 16)) as isize);

        V_LBUTTON.store(true, Ordering::Relaxed);
        if send_checked(ftarget, WM_LBUTTONDOWN, 0x0001, lp0).is_none() {
            V_LBUTTON.store(false, Ordering::Relaxed);
            return -120;
        }
        std::thread::sleep(Duration::from_millis(18));
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            let cx = fx + ((tx - fx) as f32 * t).round() as i32;
            let cy = fy + ((ty - fy) as f32 * t).round() as i32;
            s.x.store(cx, Ordering::Relaxed);
            s.y.store(cy, Ordering::Relaxed);
            let lp = screen_pt(cx, cy);
            if send_checked(ftarget, WM_MOUSEMOVE, 0x0001, lp).is_none() {
                V_LBUTTON.store(false, Ordering::Relaxed);
                return -121;
            }
            std::thread::sleep(Duration::from_millis(14));
        }
        let lpend = screen_pt(tx, ty);
        let up_ok = send_checked(ftarget, WM_LBUTTONUP, 0, lpend).is_some();
        V_LBUTTON.store(false, Ordering::Relaxed);
        if !up_ok {
            return -122;
        }
    }
    1
}

unsafe fn do_key(root: HWND, s: &SharedState) -> i32 {
    let vk = s.vk.load(Ordering::Relaxed);
    let mods = s.mods.load(Ordering::Relaxed);
    let target = resolve_key_target(root, s.target_hwnd.load(Ordering::Relaxed));
    unsafe { set_virtual_focus_inner(target) };

    if mods & MOD_CTRL != 0 {
        V_CTRL.store(true, Ordering::Relaxed);
        let sc = unsafe { MapVirtualKeyW(VK_CONTROL.0 as u32, MAP_VIRTUAL_KEY_TYPE(0)) } << 16;
        unsafe {
            let _ = send_timeout(target, WM_KEYDOWN, VK_CONTROL.0 as usize, ((sc | 1) & 0xFFFF_FFFF) as isize);
        }
    }
    if mods & MOD_SHIFT != 0 {
        V_SHIFT.store(true, Ordering::Relaxed);
        let sc = unsafe { MapVirtualKeyW(VK_SHIFT.0 as u32, MAP_VIRTUAL_KEY_TYPE(0)) } << 16;
        unsafe {
            let _ = send_timeout(target, WM_KEYDOWN, VK_SHIFT.0 as usize, ((sc | 1) & 0xFFFF_FFFF) as isize);
        }
    }
    if mods & MOD_ALT != 0 {
        V_ALT.store(true, Ordering::Relaxed);
        let sc = unsafe { MapVirtualKeyW(VK_MENU.0 as u32, MAP_VIRTUAL_KEY_TYPE(0)) } << 16;
        unsafe {
            let _ = send_timeout(target, WM_SYSKEYDOWN, VK_MENU.0 as usize, ((sc | 1) & 0xFFFF_FFFF) as isize);
        }
    }

    let sc = unsafe { MapVirtualKeyW(vk, MAP_VIRTUAL_KEY_TYPE(0)) } << 16;
    let down_msg = if mods & MOD_ALT != 0 { WM_SYSKEYDOWN } else { WM_KEYDOWN };
    unsafe {
        let _ = send_timeout(target, down_msg, vk as usize, ((sc | 1) & 0xFFFF_FFFF) as isize);
    }

    // Generate WM_CHAR when appropriate (Ctrl suppresses plain char; Alt handled via sys char if needed).
    if mods & MOD_CTRL == 0 {
        let mut ks = [0u8; 256];
        if mods & MOD_SHIFT != 0 {
            ks[VK_SHIFT.0 as usize] = 0x80;
        }
        let mut buf = [0u16; 4];
        let n = unsafe {
            ToUnicodeEx(
                vk,
                MapVirtualKeyW(vk, MAP_VIRTUAL_KEY_TYPE(0)),
                &ks,
                &mut buf,
                0,
                None,
            )
        };
        if n > 0 {
            for ch in &buf[..n as usize] {
                if *ch >= 32 || *ch == 13 || *ch == 8 || *ch == 9 {
                    unsafe {
                        let _ = send_timeout(target, WM_CHAR, *ch as usize, ((sc | 1) & 0xFFFF_FFFF) as isize);
                    }
                }
            }
        }
    }

    let up_msg = if mods & MOD_ALT != 0 { WM_SYSKEYUP } else { WM_KEYUP };
    unsafe {
        let _ = send_timeout(target, up_msg, vk as usize, ((sc | 1 | 0xC000_0000u32)) as isize);
    }

    if mods & MOD_ALT != 0 {
        V_ALT.store(false, Ordering::Relaxed);
        unsafe {
            let _ = send_timeout(target, WM_SYSKEYUP, VK_MENU.0 as usize, 0xC0380001u32 as isize);
        }
    }
    if mods & MOD_SHIFT != 0 {
        V_SHIFT.store(false, Ordering::Relaxed);
        unsafe {
            let _ = send_timeout(target, WM_KEYUP, VK_SHIFT.0 as usize, 0xC02A0001u32 as isize);
        }
    }
    if mods & MOD_CTRL != 0 {
        V_CTRL.store(false, Ordering::Relaxed);
        unsafe {
            let _ = send_timeout(target, WM_KEYUP, VK_CONTROL.0 as usize, 0xC01D0001u32 as isize);
        }
        // Standard EDIT controls: ensure Ctrl+A selects all via native selection message as well.
        if vk == 0x41 {
            let mut cls = [0u16; 64];
            let n = unsafe { GetClassNameW(target, &mut cls).max(0) as usize };
            let cn = String::from_utf16_lossy(&cls[..n]).to_lowercase();
            if cn == "edit" || cn.starts_with("richedit") {
                unsafe {
                    let _ = send_timeout(target, 0x00B1 /* EM_SETSEL */, 0, -1);
                }
            }
        }
    }
    1
}

unsafe fn do_text(root: HWND, s: &SharedState) -> i32 {
    let target = resolve_key_target(root, s.target_hwnd.load(Ordering::Relaxed));
    let len = s.text_len.load(Ordering::Relaxed).min((TEXT_CAP - 1) as u32) as usize;
    if len == 0 {
        return 0;
    }
    unsafe { set_virtual_focus_inner(target) };
    // Runs ON the target UI thread inside the target process: local pointers are 100% valid.
    let mut cls = [0u16; 64];
    let n = GetClassNameW(target, &mut cls).max(0) as usize;
    let cls_name = String::from_utf16_lossy(&cls[..n]).to_lowercase();
    // RichEditD2DPT (WinUI Notepad) reports WM_SETTEXT success while wiping content without writing it.
    // Route it to the VK_PACKET keystroke path instead; classic EDIT/RichEdit keep exact read-modify-write.
    if cls_name == "edit" || (cls_name.starts_with("richedit") && cls_name != "richeditd2dpt") {
        let cur_len = send_timeout(target, 0x000E /* WM_GETTEXTLENGTH */, 0, 0).0.max(0) as usize;
        let cap_chars = cur_len.saturating_add(4096).min(65_000);
        let mut existing = vec![0u16; cap_chars];
        let copied = raw_send_message_timeout_raw_gettext(
            target,
            cap_chars,
            existing.as_mut_ptr(),
        )
        .min(cur_len);
        existing.truncate(copied);

        // Read packed selection via SendMessageW on same thread (LOWORD=start, HIWORD=end).
        #[link(name = "user32")]
        unsafe extern "system" {
            #[link_name = "SendMessageW"]
            fn raw_sm(hwnd: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT;
        }
        let sel_r = raw_sm(target, 0x00B0 /* EM_GETSEL */, WPARAM(0), LPARAM(0)).0 as usize;
        let mut start = sel_r & 0xFFFF;
        let mut end = (sel_r >> 16) & 0xFFFF;
        if start > existing.len() || end > existing.len() || start > end {
            start = existing.len();
            end = existing.len();
        }
        let expected_total = existing.len() - (end - start) + len;
        let mut next: Vec<u16> = Vec::with_capacity(expected_total + 1);
        next.extend_from_slice(&existing[..start]);
        next.extend_from_slice(&s.text[..len]);
        next.extend_from_slice(&existing[end..]);
        next.push(0); // null terminator

        let mut wm_out: usize = 0;
        let r = raw_send_message_timeout(
            target,
            WM_SETTEXT,
            WPARAM(0),
            LPARAM(next.as_ptr() as isize),
            SMTO_ABORTIFHUNG.0 as u32,
            1500,
            &mut wm_out as *mut usize,
        );
        if r.0 == 0 {
            return -78;
        }
        let new_caret = (start + len) as isize;
        let _ = raw_sm(target, 0x00B1 /* EM_SETSEL */, WPARAM(new_caret as usize), LPARAM(new_caret));
        let after_len = send_timeout(target, 0x000E, 0, 0).0 as usize;
        s.last_text_after_len.store(after_len as u32, Ordering::Relaxed);
        s.last_text_expected_len.store(expected_total as u32, Ordering::Relaxed);
        if after_len != expected_total {
            return -30000 - (after_len as i32); // mismatch: report negative actual length, never fake success
        }
        return len as i32;
    }
    // Non-EDIT custom-drawn controls: send VK-bearing key sequences instead of bare WM_CHAR.
    // Bare WM_CHAR streams are filtered by active TSF/IME hooks; VK_PACKET is the official
    // Windows channel for Unicode text injected via keyboard packets (IME/panel style).
    reset_virtuals();
    let hkl = unsafe { GetKeyboardLayout(0) };
    let key_down_up = |vk: u32, ch: u16| -> bool {
        let sc = unsafe { MapVirtualKeyW(vk, MAP_VIRTUAL_KEY_TYPE(0)) } << 16;
        let lparam_down = ((sc | 1) & 0xFFFF_FFFF) as isize;
        if unsafe { send_checked(target, WM_KEYDOWN, vk as usize, lparam_down) }.is_none() {
            return false;
        }
        if ch != 0 {
            let ok = unsafe { send_checked(target, WM_CHAR, ch as usize, lparam_down) }.is_some();
            if !ok {
                return false;
            }
        }
        unsafe {
            send_checked(target, WM_KEYUP, vk as usize, ((sc | 1 | 0xC000_0000u32) as isize)).is_some()
        }
    };

    let mut idx = 0usize;
    while idx < len {
        let u = s.text[idx];
        if (u as u32) >= 0xD800 && (u as u32) <= 0xDFFF || u > 127 {
            // Non-ASCII run (CJK, emoji surrogate pair, accents): wrap in VK_PACKET down/up.
            let sc = unsafe { MapVirtualKeyW(0xE7, MAP_VIRTUAL_KEY_TYPE(0)) } << 16;
            let lp_down = ((sc | 1) & 0xFFFF_FFFF) as isize;
            if unsafe { send_checked(target, WM_KEYDOWN, 0xE7, lp_down) }.is_none() {
                return -31000 - idx as i32;
            }
            let start_run = idx;
            while idx < len {
                let c = s.text[idx];
                if c <= 127 && (c as u32) < 0xD800 {
                    break;
                }
                if unsafe { send_checked(target, WM_CHAR, c as usize, lp_down) }.is_none() {
                    let _ = send_checked(target, WM_KEYUP, 0xE7, ((sc | 1 | 0xC000_0000u32) as isize));
                    return -31100 - idx as i32;
                }
                idx += 1;
            }
            if idx == start_run {
                return -31200;
            }
            if unsafe { send_checked(target, WM_KEYUP, 0xE7, ((sc | 1 | 0xC000_0000u32) as isize)) }.is_none() {
                return -31300;
            }
        } else {
            // ASCII or control character: map to virtual key and emit keydown -> WM_CHAR -> keyup.
            let (vk, ch, need_shift) = if u == b'\n' as u16 || u == 13 {
                (0x0Du32, 13u16, false)
            } else if u == 9 {
                (0x09u32, 9u16, false)
            } else if u == 8 {
                (0x08u32, 8u16, false)
            } else {
                let ks = unsafe { VkKeyScanExW(u, hkl) };
                if ks == -1 || (ks as u16 & 0xFF) == 0xFF {
                    (u as u32, u, false)
                } else {
                    let kv = (ks as u16 & 0xFF) as u32;
                    let sh = (ks as u16 & 0x100) != 0;
                    (kv, u, sh)
                }
            };
            if need_shift {
                let sc_sh = unsafe { MapVirtualKeyW(VK_SHIFT.0 as u32, MAP_VIRTUAL_KEY_TYPE(0)) } << 16;
                if unsafe { send_checked(target, WM_KEYDOWN, VK_SHIFT.0 as usize, ((sc_sh | 1) as isize)) }.is_none() {
                    return -31400 - idx as i32;
                }
            }
            let ok = key_down_up(vk, ch);
            if need_shift {
                let sc_sh = unsafe { MapVirtualKeyW(VK_SHIFT.0 as u32, MAP_VIRTUAL_KEY_TYPE(0)) } << 16;
                let _ = send_checked(target, WM_KEYUP, VK_SHIFT.0 as usize, (sc_sh | 1 | 0xC000_0000u32) as isize);
            }
            if !ok {
                return -31500 - idx as i32;
            }
            idx += 1;
        }
    }
    len as i32
}

unsafe fn raw_send_message_timeout_raw_gettext(
    target: HWND,
    cap_chars: usize,
    ptr: *mut u16,
) -> usize {
    // Same-thread direct SendMessageW copies UTF-16 locally and returns copied units.
    #[link(name = "user32")]
    unsafe extern "system" {
        #[link_name = "SendMessageW"]
        fn raw_send_msg(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT;
    }
    let r = raw_send_msg(target, 0x000D /* WM_GETTEXT */, WPARAM(cap_chars), LPARAM(ptr as isize));
    r.0.max(0) as usize
}

unsafe fn execute_agent_cmd(fallback_hwnd: HWND) -> i32 {
    let s = shm();
    if s.magic.load(Ordering::Acquire) != SHM_MAGIC || s.abi_version.load(Ordering::Relaxed) != ABI_VERSION {
        return -901;
    }
    let _guard = ScopeGuard::enter();
    let rhw = s.root_hwnd.load(Ordering::Relaxed);
    let root = if rhw != 0 { HWND(rhw as *mut c_void) } else { fallback_hwnd };
    match s.cmd_kind.load(Ordering::Relaxed) {
        CMD_CLICK => do_click(root, s),
        CMD_KEY => do_key(root, s),
        CMD_TEXT => do_text(root, s),
        CMD_FOCUS => do_focus(root, s),
        CMD_SCROLL => do_scroll(root, s),
        CMD_DRAG => do_drag(root, s),
        _ => -99,
    }
}

fn init_worker() {
    unsafe {
        // launch 子进程通过环境变量传入随机名；接管已在运行的外部进程时按 PID 约定名打开。
        let val = match std::env::var("PRISM_VINPUT_SHM").ok().filter(|v| !v.is_empty()) {
            Some(v) => v,
            None => {
                extern "system" {
                    fn GetCurrentProcessId() -> u32;
                }
                format!("Local\\PrismVInput_{}", GetCurrentProcessId())
            }
        };
        let name: Vec<u16> = val.encode_utf16().chain(std::iter::once(0)).collect();
        let Ok(hmap) = OpenFileMappingW(FILE_MAP_READ.0 | FILE_MAP_WRITE.0, false, PCWSTR(name.as_ptr())) else {
            return;
        };
        let view = MapViewOfFile(hmap, FILE_MAP_ALL_ACCESS, 0, 0, std::mem::size_of::<SharedState>());
        if view.Value.is_null() {
            return;
        }
        let s = &*(view.Value as *const SharedState);
        if s.magic.load(Ordering::Acquire) != SHM_MAGIC || s.abi_version.load(Ordering::Relaxed) != ABI_VERSION {
            return;
        }
        SHM.set(view.Value as usize).ok();
        shm().init_stage.store(1, Ordering::Relaxed);

        macro_rules! hk {
            ($modname:expr, $fname:expr, $slot:expr, $detour:ident) => {{
                if let Ok(hm) = LoadLibraryW(w!($modname)) {
                    if let Some(f) = GetProcAddress(hm, s!($fname)) {
                        let addr = f as *mut c_void;
                        if let Ok(orig) = MinHook::create_hook(addr, $detour as *mut c_void) {
                            $slot.set(std::mem::transmute(orig)).ok();
                            let _ = MinHook::enable_hook(addr);
                        }
                    }
                }
            }};
        }
        hk!("user32.dll", "GetMessageW", ORIG_GETMESSAGE, hk_get_message);
        hk!("user32.dll", "PeekMessageW", ORIG_PEEKMESSAGE, hk_peek_message);
        hk!("user32.dll", "GetCursorPos", ORIG_GETCURSORPOS, hk_get_cursor_pos);
        hk!("user32.dll", "GetKeyState", ORIG_GETKEYSTATE, hk_get_key_state);
        hk!("user32.dll", "GetAsyncKeyState", ORIG_GETASYNCKEYSTATE, hk_get_async_key_state);
        hk!("user32.dll", "GetKeyboardState", ORIG_GETKEYBOARDSTATE, hk_get_keyboard_state);
        hk!("user32.dll", "SetFocus", ORIG_SETFOCUS, hk_set_focus);
        hk!("user32.dll", "SetForegroundWindow", ORIG_SETFOREGROUND, hk_set_foreground);
        hk!("user32.dll", "SetActiveWindow", ORIG_SETACTIVE, hk_set_active);
        hk!("user32.dll", "GetMessagePos", ORIG_GETMESSAGEPOS, hk_get_message_pos);
        hk!("user32.dll", "GetFocus", ORIG_GETFOCUS, hk_get_focus);
        hk!("user32.dll", "SetCursorPos", ORIG_SETCURSORPOS, hk_set_cursor_pos);
        hk!("user32.dll", "SetCapture", ORIG_SETCAPTURE, hk_set_capture);
        hk!("user32.dll", "GetCapture", ORIG_GETCAPTURE, hk_get_capture);
        hk!("user32.dll", "ReleaseCapture", ORIG_RELEASECAPTURE, hk_release_capture);

        shm().init_stage.store(2, Ordering::Relaxed);
    }
}

#[no_mangle]
pub extern "system" fn DllMain(inst: HINSTANCE, reason: u32, _res: *mut c_void) -> BOOL {
    if reason == 1 {
        unsafe {
            let _ = DisableThreadLibraryCalls(inst);
        }
        std::thread::spawn(init_worker);
    }
    BOOL(1)
}
