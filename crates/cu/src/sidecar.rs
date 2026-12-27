//! 原生进程的可选实验性 sidecar 输入通道（默认关闭）。
//!
//! 两条独立开关（默认均关闭，互不依赖）：
//! 1. `PRISM_CU_SIDECAR=1`：目标进程是本进程通过 [`launch`] 亲手 spawn 的子进程。
//! 2. `PRISM_CU_PARALLEL=1`：多原生目标并发通道，额外允许 [`attach_existing`] 显式接管
//!    已经在运行的非黑名单原生进程；接管会话释放时只停用虚拟输入，绝不杀目标进程。
//!
//! 会话释放或关闭开关时只把共享内存 `enabled` 置 0 立即透传，不强卸已挂钩的 DLL。

#[path = "../../vinput/src/proto.rs"]
pub(crate) mod proto;

use proto::*;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

pub const SWITCH_ENV: &str = "PRISM_CU_SIDECAR";
pub const PARALLEL_SWITCH_ENV: &str = "PRISM_CU_PARALLEL";
pub const DLL_ENV: &str = "PRISM_CU_SIDECAR_DLL";

const WM_NULL: u32 = 0x0000;
const WM_CLOSE: u32 = 0x0010;
const GW_OWNER: u32 = 4;
const MEM_COMMIT_RESERVE: u32 = 0x3000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_READWRITE: u32 = 0x04;
const FILE_MAP_ALL_ACCESS: u32 = 0xF001F;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const ERROR_ALREADY_EXISTS: i32 = 183;
const STILL_ACTIVE: u32 = 259;
const INVALID_HANDLE: *mut c_void = -1isize as *mut c_void;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct WinRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CloseHandle(h: *mut c_void) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn VirtualAllocEx(
        h: *mut c_void,
        addr: *mut c_void,
        size: usize,
        alloc: u32,
        protect: u32,
    ) -> *mut c_void;
    fn WriteProcessMemory(
        h: *mut c_void,
        addr: *mut c_void,
        buf: *const c_void,
        size: usize,
        written: *mut usize,
    ) -> i32;
    fn VirtualFreeEx(
        h: *mut c_void,
        addr: *mut c_void,
        size: usize,
        free_type: u32,
    ) -> i32;
    fn CreateRemoteThread(
        h: *mut c_void,
        attr: *mut c_void,
        stack: usize,
        start: *mut c_void,
        param: *mut c_void,
        flags: u32,
        tid: *mut u32,
    ) -> *mut c_void;
    fn WaitForSingleObject(h: *mut c_void, ms: u32) -> u32;
    fn GetExitCodeThread(h: *mut c_void, code: *mut u32) -> i32;
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    fn CreateFileMappingW(
        file: *mut c_void,
        attr: *mut c_void,
        protect: u32,
        high: u32,
        low: u32,
        name: *const u16,
    ) -> *mut c_void;
    fn MapViewOfFile(
        mapping: *mut c_void,
        access: u32,
        high: u32,
        low: u32,
        bytes: usize,
    ) -> *mut c_void;
    fn UnmapViewOfFile(addr: *const c_void) -> i32;
    fn GetExitCodeProcess(h: *mut c_void, code: *mut u32) -> i32;
    fn QueryFullProcessImageNameW(
        h: *mut c_void,
        flags: u32,
        buf: *mut u16,
        size: *mut u32,
    ) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn PostMessageW(hwnd: *mut c_void, msg: u32, wp: usize, lp: isize) -> i32;
    fn EnumWindows(cb: unsafe extern "system" fn(*mut c_void, isize) -> i32, lp: isize) -> i32;
    fn GetWindowThreadProcessId(hwnd: *mut c_void, pid: *mut u32) -> u32;
    fn IsWindow(hwnd: *mut c_void) -> i32;
    fn IsWindowVisible(hwnd: *mut c_void) -> i32;
    fn GetWindow(hwnd: *mut c_void, rel: u32) -> *mut c_void;
    fn GetWindowRect(hwnd: *mut c_void, rect: *mut WinRect) -> i32;
}

struct OwnedHandle(*mut c_void);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn flag_on(v: Option<&str>) -> bool {
    matches!(v.map(str::trim), Some("1") | Some("true") | Some("on"))
}

/// 运行时子进程 sidecar 开关：默认关闭，每次读取环境变量便于现场开关。
pub fn switch_enabled() -> bool {
    flag_on(std::env::var(SWITCH_ENV).ok().as_deref())
}

/// 原生多目标并发与既有进程接管开关：默认关闭，独立于 [`SWITCH_ENV`]。
pub fn parallel_switch_enabled() -> bool {
    flag_on(std::env::var(PARALLEL_SWITCH_ENV).ok().as_deref())
}

/// NativeDesktop 是否可路由到已注入的 sidecar 会话（两个开关任一开即可，均默认关）。
pub fn routing_enabled() -> bool {
    switch_enabled() || parallel_switch_enabled()
}

fn process_exe_path(pid: u32) -> Result<PathBuf, String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return Err(format!("无法打开目标进程 {pid} 查询镜像路径"));
        }
        let _ph = OwnedHandle(h);
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) == 0 || len == 0 {
            return Err(format!("读取目标进程 {pid} 可执行文件路径失败"));
        }
        Ok(PathBuf::from(String::from_utf16_lossy(
            &buf[..(len as usize).min(buf.len())],
        )))
    }
}

unsafe fn process_alive(h: *mut c_void) -> bool {
    let mut code = 0u32;
    GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE
}

fn open_process_for_inject(pid: u32) -> Result<*mut c_void, String> {
    unsafe {
        let h = OpenProcess(0x0002 | 0x0008 | 0x0010 | 0x0020 | 0x0400, 0, pid);
        if h.is_null() {
            return Err(format!("OpenProcess 失败：{}", std::io::Error::last_os_error()));
        }
        if !process_alive(h) {
            CloseHandle(h);
            return Err(format!("目标进程 {pid} 已退出"));
        }
        Ok(h)
    }
}

fn blacklisted_exe(path: &Path) -> bool {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if stem.is_empty() {
        return true;
    }
    const DENY: &[&str] = &[
        "msedge",
        "chrome",
        "chromium",
        "firefox",
        "brave",
        "opera",
        "vivaldi",
        "explorer",
        "svchost",
        "services",
        "lsass",
        "csrss",
        "smss",
        "wininit",
        "winlogon",
        "dwm",
        "conhost",
        "taskhostw",
        "sihost",
        "runtimebroker",
        "applicationframehost",
        "startmenuexperiencehost",
        "shellexperiencehost",
        "searchhost",
        "msmpeng",
        "taskmgr",
        "workbuddy",
        "prism-cu",
        "prism-app",
        "prism-mcp-server",
        "cu-server",
        "cu-probe",
        "cmd",
        "powershell",
        "pwsh",
        "windowsterminal",
    ];
    DENY.iter().any(|bad| stem == *bad)
}

fn clean_canonical_path(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

fn default_dll_path() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os(DLL_ENV).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("prism_vinput.dll"))
}

fn registry() -> &'static Mutex<HashMap<u32, Weak<SidecarSession>>> {
    static REG: OnceLock<Mutex<HashMap<u32, Weak<SidecarSession>>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_unpoisoned<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn pid_process_alive(pid: u32) -> bool {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let alive = process_alive(h);
        CloseHandle(h);
        alive
    }
}

/// 查询本进程此前登记且目标仍存活的 sidecar 会话；绝不触发注入。
pub fn session_for_pid(pid: u32) -> Option<Arc<SidecarSession>> {
    let found = {
        let mut map = lock_unpoisoned(registry());
        let upgraded = map.get(&pid).and_then(Weak::upgrade);
        if upgraded.is_none() {
            map.remove(&pid);
        }
        upgraded
    }?;
    if found.pid() == pid && pid_process_alive(found.pid()) && found.is_ready() {
        Some(found)
    } else {
        None
    }
}

/// 解析单个组合键为 `(vk, mods)`；多键序列或 Win 修饰键返回 None 交由原路径处理。
pub fn key_chord_spec(keys: &str) -> Option<(u32, u32)> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_LWIN, VK_MENU, VK_SHIFT};
    let (modifiers, key) = crate::input::parse_chord(keys).ok()?;
    if modifiers.contains(&VK_LWIN) {
        return None;
    }
    let mut mods = 0u32;
    for m in &modifiers {
        if *m == VK_CONTROL {
            mods |= MOD_CTRL;
        } else if *m == VK_SHIFT {
            mods |= MOD_SHIFT;
        } else if *m == VK_MENU {
            mods |= MOD_ALT;
        }
    }
    Some((u32::from(key.0), mods))
}

#[derive(Debug)]
pub enum TextInsertError {
    /// 尚未有任何字符写入目标，调用方可安全回落原后台路径。
    NotApplied(String),
    /// 前序分块已写入，避免重复整段写入，直接向调用方报错。
    Partial(String),
}

/// 按 UTF-16 码元预算切分文本，绝不拆开代理对（emoji 等）。
fn text_chunks(text: &str) -> Vec<String> {
    const BUDGET: usize = 200;
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut units = 0usize;
    for ch in text.chars() {
        let u = ch.len_utf16();
        if units > 0 && units + u > BUDGET {
            out.push(std::mem::take(&mut cur));
            units = 0;
        }
        cur.push(ch);
        units += u;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

unsafe extern "system" fn enum_root_cb(hwnd: *mut c_void, lp: isize) -> i32 {
    let ctx = &mut *(lp as *mut (u32, *mut c_void));
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid != ctx.0 || IsWindowVisible(hwnd) == 0 || !GetWindow(hwnd, GW_OWNER).is_null() {
        return 1;
    }
    let mut r = WinRect::default();
    if GetWindowRect(hwnd, &mut r) != 0 && (r.right - r.left) >= 40 && (r.bottom - r.top) >= 40 {
        ctx.1 = hwnd;
        return 0;
    }
    1
}

fn find_root_hwnd(pid: u32, timeout: Duration) -> Option<*mut c_void> {
    let deadline = Instant::now() + timeout;
    loop {
        let mut ctx = (pid, std::ptr::null_mut::<c_void>());
        unsafe {
            EnumWindows(
                enum_root_cb,
                (&mut ctx as *mut (u32, *mut c_void)) as isize,
            );
        }
        if !ctx.1.is_null() {
            return Some(ctx.1);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn inject_library(pid: u32, dll_path: &Path) -> Result<(), String> {
    let dll_str = clean_canonical_path(dll_path).to_string_lossy().into_owned();
    let wpath = wide(&dll_str);
    let bytes = wpath.len() * 2;
    unsafe {
        let h = OpenProcess(0x0002 | 0x0008 | 0x0010 | 0x0020 | 0x0400, 0, pid);
        if h.is_null() {
            return Err(format!("OpenProcess 被拒绝：{}", std::io::Error::last_os_error()));
        }
        let _proc_h = OwnedHandle(h);
        let mem = VirtualAllocEx(h, std::ptr::null_mut(), bytes, MEM_COMMIT_RESERVE, PAGE_READWRITE);
        if mem.is_null() {
            return Err(format!("VirtualAllocEx 失败：{}", std::io::Error::last_os_error()));
        }
        let mut ok = WriteProcessMemory(
            h,
            mem,
            wpath.as_ptr() as *const c_void,
            bytes,
            std::ptr::null_mut(),
        );
        if ok != 0 {
            let k32 = GetModuleHandleW(wide("kernel32.dll").as_ptr());
            let load_fn = if k32.is_null() {
                std::ptr::null_mut()
            } else {
                GetProcAddress(k32, b"LoadLibraryW\0".as_ptr())
            };
            if load_fn.is_null() {
                ok = 0;
            } else {
                let th = CreateRemoteThread(
                    h,
                    std::ptr::null_mut(),
                    0,
                    load_fn,
                    mem,
                    0,
                    std::ptr::null_mut(),
                );
                if th.is_null() {
                    ok = 0;
                } else {
                    let _th_h = OwnedHandle(th);
                    let w = WaitForSingleObject(th, 10_000);
                    let mut code = 0u32;
                    GetExitCodeThread(th, &mut code);
                    if w != 0 || code == 0 {
                        ok = 0;
                    }
                }
            }
        }
        VirtualFreeEx(h, mem, 0, MEM_RELEASE);
        if ok == 0 {
            return Err("远程加载 sidecar DLL 未完成或被拒绝".into());
        }
    }
    Ok(())
}

/// 一个已完成 sidecar 注入的进程会话（自持子进程或显式接管的外部进程）。
///
/// Drop 只关闭虚拟输入透传并释放映射，不强卸 DLL、不强杀目标进程。
pub struct SidecarSession {
    child: Mutex<Option<Child>>,
    owns_child: bool,
    pid: u32,
    map_handle: usize,
    view_addr: usize,
    root_hwnd: usize,
    cmd_lock: Mutex<()>,
}

unsafe impl Send for SidecarSession {}
unsafe impl Sync for SidecarSession {}

impl SidecarSession {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn root_hwnd(&self) -> u64 {
        self.root_hwnd as u64
    }

    pub fn is_ready(&self) -> bool {
        let s = self.shm();
        unsafe {
            (*s).magic.load(Ordering::Acquire) == SHM_MAGIC
                && (*s).enabled.load(Ordering::Acquire) == 1
        }
    }

    pub fn set_enabled(&self, on: bool) {
        let s = self.shm();
        unsafe {
            (*s).enabled.store(if on { 1 } else { 0 }, Ordering::Release);
        }
        if let Some(root) = self.active_root(None) {
            unsafe {
                PostMessageW(root as *mut c_void, WM_NULL, 0, 0);
            }
        }
    }

    pub fn focus_blocked_count(&self) -> u32 {
        unsafe { (*self.shm()).focus_blocked.load(Ordering::Relaxed) }
    }

    fn shm(&self) -> *mut SharedState {
        self.view_addr as *mut SharedState
    }

    fn active_root(&self, override_root: Option<u64>) -> Option<usize> {
        let r = override_root.unwrap_or(self.root_hwnd as u64) as usize;
        if r != 0 {
            Some(r)
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn send_locked(
        &self,
        kind: u32,
        root_hwnd: u64,
        target_hwnd: u64,
        x: i32,
        y: i32,
        button: u32,
        count: u32,
        vk: u32,
        mods: u32,
        text: &str,
        ext: (i32, i32, i32, i32),
    ) -> Result<i32, String> {
        if !self.is_ready() {
            return Err("sidecar 会话未启用或已释放".into());
        }
        let Some(root) = self.active_root(Some(root_hwnd)) else {
            return Err("缺少 root_hwnd".into());
        };
        let s = self.shm();
        unsafe {
            (*s).cmd_kind.store(kind, Ordering::Relaxed);
            (*s).root_hwnd.store(root, Ordering::Relaxed);
            (*s).target_hwnd.store(target_hwnd as usize, Ordering::Relaxed);
            (*s).x.store(x, Ordering::Relaxed);
            (*s).y.store(y, Ordering::Relaxed);
            (*s).button.store(button, Ordering::Relaxed);
            (*s).count.store(count, Ordering::Relaxed);
            (*s).vk.store(vk, Ordering::Relaxed);
            (*s).mods.store(mods, Ordering::Relaxed);
            (*s).x2.store(ext.0, Ordering::Relaxed);
            (*s).y2.store(ext.1, Ordering::Relaxed);
            (*s).scroll_dx.store(ext.2, Ordering::Relaxed);
            (*s).scroll_dy.store(ext.3, Ordering::Relaxed);
            let units: Vec<u16> = text.encode_utf16().take(TEXT_CAP - 1).collect();
            for i in 0..TEXT_CAP {
                std::ptr::write_volatile(
                    (*s).text.as_mut_ptr().add(i),
                    if i < units.len() { units[i] } else { 0 },
                );
            }
            (*s).text_len.store(units.len() as u32, Ordering::Relaxed);

            let req = (*s).cmd_requested.load(Ordering::Relaxed).wrapping_add(1);
            (*s).cmd_requested.store(req, Ordering::Release);
            PostMessageW(root as *mut c_void, WM_NULL, 0, 0);
            let deadline = Instant::now() + Duration::from_millis(1_200);
            while Instant::now() < deadline {
                if (*s).cmd_done.load(Ordering::Acquire) == req {
                    return Ok((*s).cmd_result.load(Ordering::Relaxed));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        Err("sidecar 指令等待应答超时".into())
    }

    pub fn click(
        &self,
        root_hwnd: u64,
        screen_px_x: i32,
        screen_px_y: i32,
        button: u32,
        count: u32,
    ) -> Result<(), String> {
        let _guard = lock_unpoisoned(&self.cmd_lock);
        let ret = self.send_locked(
            CMD_CLICK,
            root_hwnd,
            0,
            screen_px_x,
            screen_px_y,
            button,
            count.max(1),
            0,
            0,
            "",
            (0, 0, 0, 0),
        )?;
        if ret > 0 {
            Ok(())
        } else {
            Err(format!("sidecar click 返回 {ret}"))
        }
    }

    pub fn key(&self, root_hwnd: u64, target_hwnd: u64, vk: u32, mods: u32) -> Result<(), String> {
        let _guard = lock_unpoisoned(&self.cmd_lock);
        let ret = self.send_locked(
            CMD_KEY,
            root_hwnd,
            target_hwnd,
            0,
            0,
            0,
            1,
            vk,
            mods,
            "",
            (0, 0, 0, 0),
        )?;
        if ret > 0 {
            Ok(())
        } else {
            Err(format!("sidecar key 返回 {ret}"))
        }
    }

    pub fn insert_text(
        &self,
        root_hwnd: u64,
        target_hwnd: u64,
        text: &str,
    ) -> Result<(), TextInsertError> {
        let _guard = lock_unpoisoned(&self.cmd_lock);
        let chunks = text_chunks(text);
        for (idx, chunk) in chunks.iter().enumerate() {
            let expected = chunk.encode_utf16().count() as i32;
            let r = self.send_locked(
                CMD_TEXT,
                root_hwnd,
                target_hwnd,
                0,
                0,
                0,
                1,
                0,
                0,
                chunk,
                (0, 0, 0, 0),
            );
            match r {
                Ok(v) if v == expected => {}
                Ok(v) if idx == 0 => {
                    return Err(TextInsertError::NotApplied(format!(
                        "sidecar text 首块返回 {v}，预期 {expected}"
                    )))
                }
                Ok(v) => {
                    return Err(TextInsertError::Partial(format!(
                        "sidecar text 第 {idx} 块返回 {v}，预期 {expected}"
                    )))
                }
                Err(e) if idx == 0 => return Err(TextInsertError::NotApplied(e)),
                Err(e) => return Err(TextInsertError::Partial(e)),
            }
        }
        Ok(())
    }

    pub fn scroll(&self, root_hwnd: u64, x: i32, y: i32, dx: i32, dy: i32) -> Result<(), String> {
        let _guard = lock_unpoisoned(&self.cmd_lock);
        let ret = self.send_locked(
            CMD_SCROLL, root_hwnd, 0, x, y, 0, 1, 0, 0, "", (0, 0, dx, dy),
        )?;
        if ret > 0 { Ok(()) } else { Err(format!("sidecar scroll 返回 {ret}")) }
    }

    pub fn drag(
        &self,
        root_hwnd: u64,
        fx: i32,
        fy: i32,
        tx: i32,
        ty: i32,
        steps: u32,
    ) -> Result<(), String> {
        let _guard = lock_unpoisoned(&self.cmd_lock);
        let ret = self.send_locked(
            CMD_DRAG, root_hwnd, 0, fx, fy, 0, steps.clamp(2, 40), 0, 0, "", (tx, ty, 0, 0),
        )?;
        if ret > 0 { Ok(()) } else { Err(format!("sidecar drag 返回 {ret}")) }
    }

    pub fn set_virtual_focus(&self, root_hwnd: u64, target_hwnd: u64) -> Result<(), String> {
        let _guard = lock_unpoisoned(&self.cmd_lock);
        let ret = self.send_locked(
            CMD_FOCUS, root_hwnd, target_hwnd, 0, 0, 0, 1, 0, 0, "", (0, 0, 0, 0),
        )?;
        if ret > 0 { Ok(()) } else { Err(format!("sidecar focus 返回 {ret}")) }
    }

    pub fn close_gracefully(&self, timeout: Duration) -> bool {
        self.set_enabled(false);
        if !self.owns_child {
            // 外部既有进程不归本宿主所有：这里只停用虚拟输入，绝不发送 WM_CLOSE。
            return true;
        }
        if let Some(root) = self.active_root(None) {
            unsafe {
                PostMessageW(root as *mut c_void, WM_CLOSE, 0, 0);
            }
        }
        let deadline = Instant::now() + timeout;
        let mut guard = lock_unpoisoned(&self.child);
        let Some(child) = guard.as_mut() else {
            return false;
        };
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return true,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                _ => return false,
            }
        }
    }
}

impl Drop for SidecarSession {
    fn drop(&mut self) {
        self.set_enabled(false);
        unsafe {
            if self.view_addr != 0 {
                UnmapViewOfFile(self.view_addr as *const c_void);
            }
            if self.map_handle != 0 {
                CloseHandle(self.map_handle as *mut c_void);
            }
        }
    }
}

/// 拉起子进程并注入 sidecar；需要 `PRISM_CU_SIDECAR=1`。
pub fn launch(command: &mut Command) -> Result<Arc<SidecarSession>, String> {
    if !switch_enabled() {
        return Err(format!("实验开关未开启（需设置 {SWITCH_ENV}=1）"));
    }
    let dll = default_dll_path().ok_or("无法解析 prism_vinput.dll 路径")?;
    launch_with_dll(command, &dll)
}

/// 指定 DLL 路径拉起子进程并注入；同样要求实验开关开启。
pub fn launch_with_dll(command: &mut Command, dll_path: &Path) -> Result<Arc<SidecarSession>, String> {
    if !switch_enabled() {
        return Err(format!("实验开关未开启（需设置 {SWITCH_ENV}=1）"));
    }
    let exe = clean_canonical_path(command.get_program().as_ref());
    if blacklisted_exe(&exe) {
        return Err(format!("目标程序在 sidecar 黑名单内：{}", exe.display()));
    }
    let current = std::env::current_exe().map_err(|e| e.to_string())?;
    if let (Ok(a), Ok(b)) = (exe.canonicalize(), current.canonicalize()) {
        if a == b {
            return Err("拒绝向当前 prism-cu 自身进程注入".into());
        }
    }
    let dll_canon = dll_path
        .canonicalize()
        .map_err(|e| format!("sidecar DLL 不存在（{}）：{e}", dll_path.display()))?;
    if dll_canon.extension().and_then(|s| s.to_str()) != Some("dll") {
        return Err("sidecar 目标文件必须是 .dll".into());
    }

    let mut nonce = [0u8; 16];
    getrandom::getrandom(&mut nonce).map_err(|e| format!("随机数生成失败：{e}"))?;
    let nonce_hex: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let shm_name = format!("Local\\PrismVInput_{nonce_hex}");
    let shm_name_w = wide(&shm_name);

    unsafe {
        let map_h = CreateFileMappingW(
            INVALID_HANDLE,
            std::ptr::null_mut(),
            PAGE_READWRITE,
            0,
            std::mem::size_of::<SharedState>() as u32,
            shm_name_w.as_ptr(),
        );
        if map_h.is_null() {
            return Err(format!("CreateFileMappingW 失败：{}", std::io::Error::last_os_error()));
        }
        let map_guard = OwnedHandle(map_h);
        let view = MapViewOfFile(
            map_h,
            FILE_MAP_ALL_ACCESS,
            0,
            0,
            std::mem::size_of::<SharedState>(),
        );
        if view.is_null() {
            return Err("MapViewOfFile 失败".into());
        }
        let s = view as *mut SharedState;
        std::ptr::write_bytes(s, 0, 1);
        (*s).magic.store(SHM_MAGIC, Ordering::Release);
        (*s).abi_version.store(ABI_VERSION, Ordering::Release);
        (*s).owner_pid.store(std::process::id(), Ordering::Relaxed);
        (*s).enabled.store(1, Ordering::Release);

        command
            .env("PRISM_VINPUT_SHM", &shm_name)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = match command.spawn() {
            Ok(c) => c,
            Err(e) => {
                UnmapViewOfFile(view);
                drop(map_guard);
                return Err(format!("spawn 子进程失败：{e}"));
            }
        };
        let pid = child.id();

        macro_rules! abort_launch {
            ($msg:expr) => {{
                let _ = child.kill();
                let _ = child.wait();
                UnmapViewOfFile(view);
                drop(map_guard);
                return Err($msg);
            }};
        }

        let root = match find_root_hwnd(pid, Duration::from_secs(10)) {
            Some(r) => r as usize,
            None => abort_launch!("等待目标顶层可见窗口超时".into()),
        };
        if let Err(e) = inject_library(pid, &dll_canon) {
            abort_launch!(e);
        }
        (*s).root_hwnd.store(root, Ordering::Relaxed);

        let init_deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < init_deadline {
            if (*s).init_stage.load(Ordering::Acquire) >= 2 {
                break;
            }
            if let Ok(Some(_)) = child.try_wait() {
                abort_launch!("目标子进程在 sidecar 初始化前退出".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if (*s).init_stage.load(Ordering::Acquire) < 2 {
            abort_launch!("sidecar 挂钩初始化超时".into());
        }
        (*s).enabled.store(1, Ordering::Release);

        let session = Arc::new(SidecarSession {
            child: Mutex::new(Some(child)),
            owns_child: true,
            pid,
            map_handle: map_h as usize,
            view_addr: view as usize,
            root_hwnd: root,
            cmd_lock: Mutex::new(()),
        });
        std::mem::forget(map_guard);
        lock_unpoisoned(registry()).insert(pid, Arc::downgrade(&session));
        Ok(session)
    }
}

/// 显式接管一个已经在运行的原生进程；要求独立开关 `PRISM_CU_PARALLEL=1`。
///
/// 安全边界：黑名单（浏览器/系统/外壳/自身）拦截、拒绝本进程与提权目标、校验窗口归属；
/// 目标进程不属于本会话所有，注入失败、会话释放或热关闭都只停用虚拟输入，绝不杀目标或发 WM_CLOSE。
pub fn attach_existing(pid: u32, hwnd: Option<u64>) -> Result<Arc<SidecarSession>, String> {
    let dll = default_dll_path().ok_or("无法解析 prism_vinput.dll 路径")?;
    attach_existing_with_dll(pid, hwnd, &dll)
}

/// 指定 DLL 路径接管既有进程；同样要求 `PRISM_CU_PARALLEL=1`。
pub fn attach_existing_with_dll(
    pid: u32,
    hwnd: Option<u64>,
    dll_path: &Path,
) -> Result<Arc<SidecarSession>, String> {
    if !parallel_switch_enabled() {
        return Err(format!("并行实验开关未开启（需设置 {PARALLEL_SWITCH_ENV}=1）"));
    }
    if pid == 0 || pid == std::process::id() {
        return Err("拒绝向当前进程自身注入 sidecar".into());
    }
    let exe = process_exe_path(pid)?;
    if blacklisted_exe(&exe) {
        return Err(format!(
            "目标程序在 sidecar 黑名单内：{}",
            exe.display()
        ));
    }
    crate::safety::deny_if_elevated(pid, "")
        .map_err(|e| format!("目标进程为提权或不可信完整性级别，拒绝接管：{e}"))?;

    let root = match hwnd {
        Some(id) => {
            let raw = id as usize as *mut c_void;
            unsafe {
                if IsWindow(raw) == 0 || IsWindowVisible(raw) == 0 {
                    return Err(format!("指定窗口 hwnd={id:#x} 不存在或不可见"));
                }
                let mut wp = 0u32;
                GetWindowThreadProcessId(raw, &mut wp);
                if wp != pid {
                    return Err(format!("指定窗口 hwnd={id:#x} 不属于进程 {pid}"));
                }
            }
            raw as usize
        }
        None => find_root_hwnd(pid, Duration::from_secs(5))
            .map(|h| h as usize)
            .ok_or_else(|| format!("进程 {pid} 在限定时间内没有可见顶层窗口"))?,
    };

    if let Some(existing) = session_for_pid(pid) {
        return Ok(existing);
    }

    let dll_canon = dll_path
        .canonicalize()
        .map_err(|e| format!("sidecar DLL 不存在（{}）：{e}", dll_path.display()))?;
    if dll_canon.extension().and_then(|s| s.to_str()) != Some("dll") {
        return Err("sidecar 目标文件必须是 .dll".into());
    }

    unsafe {
        let proc_h = open_process_for_inject(pid)?;
        let _proc_guard = OwnedHandle(proc_h);
        if !pid_process_alive(pid) {
            return Err(format!("目标进程 {pid} 已退出"));
        }

        let shm_name = format!("Local\\PrismVInput_{pid}");
        let shm_name_w = wide(&shm_name);
        let map_h = CreateFileMappingW(
            INVALID_HANDLE,
            std::ptr::null_mut(),
            PAGE_READWRITE,
            0,
            std::mem::size_of::<SharedState>() as u32,
            shm_name_w.as_ptr(),
        );
        if map_h.is_null() {
            return Err(format!("CreateFileMappingW 失败：{}", std::io::Error::last_os_error()));
        }
        let already_exists = std::io::Error::last_os_error().raw_os_error() == Some(ERROR_ALREADY_EXISTS);
        let view = MapViewOfFile(
            map_h,
            FILE_MAP_ALL_ACCESS,
            0,
            0,
            std::mem::size_of::<SharedState>(),
        );
        if view.is_null() {
            CloseHandle(map_h);
            return Err("MapViewOfFile 失败".into());
        }
        let s = view as *mut SharedState;
        let mut reuse_live_dll = false;
        if already_exists {
            let magic = (*s).magic.load(Ordering::Acquire);
            let abi = (*s).abi_version.load(Ordering::Relaxed);
            let owner = (*s).owner_pid.load(Ordering::Relaxed);
            if magic != SHM_MAGIC || abi != ABI_VERSION {
                UnmapViewOfFile(view);
                CloseHandle(map_h);
                return Err(format!("进程 {pid} 的共享内存被不兼容的映射占用，拒绝接管"));
            }
            if owner != 0 && owner != std::process::id() && pid_process_alive(owner) {
                UnmapViewOfFile(view);
                CloseHandle(map_h);
                return Err(format!("进程 {pid} 正被另一个活跃宿主（pid={owner}）接管"));
            }
            // Previous session released or crashed: the in-target DLL view keeps the section alive.
            // Reuse it without injecting a second DLL copy.
            reuse_live_dll = (*s).init_stage.load(Ordering::Acquire) >= 2;
            if !reuse_live_dll {
                std::ptr::write_bytes(s, 0, 1);
                (*s).magic.store(SHM_MAGIC, Ordering::Release);
                (*s).abi_version.store(ABI_VERSION, Ordering::Release);
            }
        } else {
            std::ptr::write_bytes(s, 0, 1);
            (*s).magic.store(SHM_MAGIC, Ordering::Release);
            (*s).abi_version.store(ABI_VERSION, Ordering::Release);
        }
        // Disable input and align command counters before re-enabling, so stale queued commands never replay.
        (*s).enabled.store(0, Ordering::Release);
        (*s).owner_pid.store(std::process::id(), Ordering::Relaxed);
        (*s).root_hwnd.store(root, Ordering::Relaxed);
        (*s).cmd_done.store((*s).cmd_requested.load(Ordering::Relaxed), Ordering::Relaxed);
        (*s).focus_hwnd.store(0, Ordering::Relaxed);

        let cleanup = || {
            (*s).enabled.store(0, Ordering::Release);
            UnmapViewOfFile(view);
            CloseHandle(map_h);
        };

        if !reuse_live_dll {
            if let Err(e) = inject_library(pid, &dll_canon) {
                cleanup();
                return Err(e);
            }
        }

        let init_deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < init_deadline {
            if (*s).init_stage.load(Ordering::Acquire) >= 2 {
                break;
            }
            if !process_alive(proc_h) {
                cleanup();
                return Err("目标进程在 sidecar 初始化期间退出".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if (*s).init_stage.load(Ordering::Acquire) < 2 {
            cleanup();
            return Err("既有目标进程 sidecar 挂钩初始化超时".into());
        }
        (*s).enabled.store(1, Ordering::Release);

        let session = Arc::new(SidecarSession {
            child: Mutex::new(None),
            owns_child: false,
            pid,
            map_handle: map_h as usize,
            view_addr: view as usize,
            root_hwnd: root,
            cmd_lock: Mutex::new(()),
        });
        lock_unpoisoned(registry()).insert(pid, Arc::downgrade(&session));
        Ok(session)
    }
}

/// 后台自动接管入口：仅在 `PRISM_CU_PARALLEL=1` 时尝试，DLL 缺失、黑名单、提权或注入失败
/// 一律返回 `None` 并写 debug 日志，由调用方回落原有后台路径，绝不因实验通道失败阻断绑定。
pub fn auto_attach_existing(pid: u32, hwnd: u64) -> Option<Arc<SidecarSession>> {
    if !parallel_switch_enabled() || hwnd == 0 {
        return None;
    }
    if let Some(existing) = session_for_pid(pid) {
        return Some(existing);
    }
    let Some(dll) = default_dll_path() else {
        tracing::debug!(pid, "sidecar DLL 路径不可用，跳过自动接管");
        return None;
    };
    if !dll.is_file() {
        tracing::debug!(pid, dll = %dll.display(), "prism_vinput.dll 不在主程序旁，跳过自动接管");
        return None;
    }
    match attach_existing_with_dll(pid, Some(hwnd), &dll) {
        Ok(session) => Some(session),
        Err(err) => {
            tracing::debug!(pid, %err, "后台自动接管未完成，回落原后台通道");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn switch_is_off_by_default_and_explicit_values_only() {
        assert!(!flag_on(None));
        assert!(!flag_on(Some("0")));
        assert!(!flag_on(Some("off")));
        assert!(flag_on(Some("1")));
        assert!(flag_on(Some(" true ")));
    }

    #[test]
    fn blacklisted_process_names_cover_browsers_system_and_self() {
        for name in ["msedge.exe", "chrome.exe", "explorer.exe", "prism-cu.exe", "workbuddy.exe"] {
            assert!(blacklisted_exe(Path::new(OsStr::new(name))), "{name} 应被拦截");
        }
        assert!(!blacklisted_exe(Path::new("ns-target.exe")));
        assert!(!blacklisted_exe(Path::new("notepad.exe")));
    }

    #[test]
    fn key_chord_mapping_uses_virtual_modifier_bits() {
        assert_eq!(key_chord_spec("ctrl+k"), Some((0x4B, MOD_CTRL)));
        assert_eq!(key_chord_spec("ctrl+shift+p"), Some((0x50, MOD_CTRL | MOD_SHIFT)));
        assert_eq!(key_chord_spec("alt+f4"), Some((0x73, MOD_ALT)));
        assert_eq!(key_chord_spec("enter"), Some((0x0D, 0)));
        assert!(key_chord_spec("win+e").is_none());
        assert!(key_chord_spec("ctrl+c enter").is_none());
    }

    #[test]
    fn text_chunks_keep_surrogate_pairs_and_stay_under_capacity() {
        let sample = format!("{}🚀🚀", "中文abc".repeat(150));
        let chunks = text_chunks(&sample);
        let joined = chunks.concat();
        assert_eq!(joined, sample);
        for c in &chunks {
            assert!(c.encode_utf16().count() <= 200);
            assert!(c.encode_utf16().count() <= TEXT_CAP - 1);
        }
    }

    #[test]
    fn parallel_and_sidecar_switches_are_independent() {
        let old_s = std::env::var(SWITCH_ENV).ok();
        let old_p = std::env::var(PARALLEL_SWITCH_ENV).ok();
        let restore = || {
            match &old_s {
                Some(v) => std::env::set_var(SWITCH_ENV, v),
                None => std::env::remove_var(SWITCH_ENV),
            }
            match &old_p {
                Some(v) => std::env::set_var(PARALLEL_SWITCH_ENV, v),
                None => std::env::remove_var(PARALLEL_SWITCH_ENV),
            }
        };
        std::env::remove_var(SWITCH_ENV);
        std::env::remove_var(PARALLEL_SWITCH_ENV);
        assert!(!switch_enabled() && !parallel_switch_enabled() && !routing_enabled());
        std::env::set_var(PARALLEL_SWITCH_ENV, "1");
        assert!(!switch_enabled() && parallel_switch_enabled() && routing_enabled());
        std::env::set_var(PARALLEL_SWITCH_ENV, "0");
        std::env::set_var(SWITCH_ENV, "1");
        assert!(switch_enabled() && !parallel_switch_enabled() && routing_enabled());
        std::env::set_var(PARALLEL_SWITCH_ENV, "1");
        assert!(switch_enabled() && parallel_switch_enabled() && routing_enabled());
        restore();
    }

    #[test]
    fn clean_canonical_path_strips_verbatim_prefix() {
        let p = Path::new(r"\\?\work\dir\prism_vinput.dll");
        assert_eq!(clean_canonical_path(p), PathBuf::from(r"work\dir\prism_vinput.dll"));
    }
}
