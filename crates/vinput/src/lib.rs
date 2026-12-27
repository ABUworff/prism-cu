#![allow(non_snake_case, unused_variables)]

use std::cell::Cell;
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use minhook::MinHook;
use windows::core::{s, w, BOOL, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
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

static ORIG_GETCURSORPOS: OnceLock<GetCursorPosFn> = OnceLock::new();
static ORIG_GETKEYSTATE: OnceLock<GetKeyStateFn> = OnceLock::new();
static ORIG_GETASYNCKEYSTATE: OnceLock<GetKeyStateFn> = OnceLock::new();
static ORIG_GETKEYBOARDSTATE: OnceLock<GetKeyboardStateFn> = OnceLock::new();
static ORIG_SETFOCUS: OnceLock<SetFocusFn> = OnceLock::new();
static ORIG_SETACTIVE: OnceLock<SetFocusFn> = OnceLock::new();
static ORIG_SETFOREGROUND: OnceLock<SetBoolHwndFn> = OnceLock::new();
static ORIG_GETMESSAGE: OnceLock<GetMessageFn> = OnceLock::new();
static ORIG_PEEKMESSAGE: OnceLock<PeekMessageFn> = OnceLock::new();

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
    let mut out: usize = 0;
    let r = unsafe {
        raw_send_message_timeout(hwnd, msg, WPARAM(wp), LPARAM(lp), SMTO_ABORTIFHUNG.0 as u32, 800, &mut out as *mut usize)
    };
    // When lResult out-ptr is non-null, SendMessageTimeoutW returns success flag in r and message result in out.
    if r.0 != 0 { LRESULT(out as isize) } else { LRESULT(0) }
}

unsafe fn find_child_at(root: HWND, sx: i32, sy: i32) -> HWND {
    unsafe extern "system" fn cb(child: HWND, l: LPARAM) -> BOOL {
        let ctx = &mut *(l.0 as *mut (i32, i32, HWND));
        let mut r = RECT::default();
        if GetWindowRect(child, &mut r).is_ok()
            && ctx.0 >= r.left && ctx.0 < r.right && ctx.1 >= r.top && ctx.1 < r.bottom
            && IsWindowVisible(child).as_bool()
        {
            ctx.2 = child;
        }
        BOOL(1)
    }
    let mut ctx = (sx, sy, HWND::default());
    let _ = EnumChildWindows(Some(root), Some(cb), LPARAM(&mut ctx as *mut _ as isize));
    ctx.2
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
    unsafe {
        let mut gti = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let tid = GetWindowThreadProcessId(root, None);
        let _ = GetGUIThreadInfo(tid, &mut gti);
        if !gti.hwndFocus.0.is_null() {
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

    unsafe {
        let _ = send_timeout(target, WM_MOUSEMOVE, 0, lp);
        std::thread::sleep(Duration::from_millis(6));
        let ht = send_timeout(target, WM_NCHITTEST, 0, lparam_xy(sx, sy).0).0 as u32 & 0xFFFF;
        let ht = if ht == 0 { 1 } else { ht }; // HTCLIENT fallback
        let ma_lp = ((ht as u32) | ((WM_LBUTTONDOWN as u32) << 16)) as isize;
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
    // Call original SetFocus trampoline directly: sets thread focus without OS foreground change.
    let _ = unsafe { ORIG_SETFOCUS.get().unwrap()(t) };
    1
}

unsafe fn do_key(root: HWND, s: &SharedState) -> i32 {
    let vk = s.vk.load(Ordering::Relaxed);
    let mods = s.mods.load(Ordering::Relaxed);
    let target = resolve_key_target(root, s.target_hwnd.load(Ordering::Relaxed));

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
    // Runs ON the target UI thread inside the target process: local pointers are 100% valid.
    let mut cls = [0u16; 64];
    let n = GetClassNameW(target, &mut cls).max(0) as usize;
    let cls_name = String::from_utf16_lossy(&cls[..n]).to_lowercase();
    if cls_name == "edit" || cls_name.starts_with("richedit") {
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
    for i in 0..len {
        let _ = send_timeout(target, WM_CHAR, s.text[i] as usize, 1);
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
