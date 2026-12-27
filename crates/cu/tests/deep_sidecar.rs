//! `PRISM_CU_PARALLEL` 深度输入能力端到端测试：后台 attach 自动接管既有进程、释放会话后二次接管复用、
//! 非 EDIT 自绘输入框长中文/emoji 输入（FNV-1a 全文哈希核对）、虚拟内部焦点路由、GetMessagePos、
//! sidecar 滚轮与拖拽、防鼠标捕获拦截。
//!
//! 仅在显式设置 `PRISM_CU_DESKTOP_TESTS=1` 与 `PRISM_CU_SIDECAR_TEST_EXE` 时运行；
//! 目标由普通 `Command::new` 拉起，全程不开启 `PRISM_CU_SIDECAR`。

#![cfg(all(feature = "native", target_os = "windows"))]

use prism_cu::backend::CuBackend;
use prism_cu::native::NativeDesktop;
use prism_cu::sidecar;
use prism_cu::uia;
use prism_shared::{MouseButton, Point};

#[repr(C)]
struct CPoint {
    x: i32,
    y: i32,
}
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const WM_CLOSE: u32 = 0x0010;
const MSG_CUST_LEN: u32 = 0x0460;
const MSG_CUST_HASH: u32 = 0x0461;
const MSG_CUST_VFOCUS: u32 = 0x0462;
const MSG_DRAG_STATS: u32 = 0x0463;
const MSG_CAP_FLAGS: u32 = 0x0464;

#[link(name = "user32")]
unsafe extern "system" {
    fn ClientToScreen(hwnd: *mut c_void, pt: *mut CPoint) -> i32;
    fn PostMessageW(hwnd: *mut c_void, msg: u32, wp: usize, lp: isize) -> i32;
    fn SendMessageTimeoutW(
        hwnd: *mut c_void,
        msg: u32,
        wp: usize,
        lp: isize,
        flags: u32,
        ms: u32,
        out: *mut usize,
    ) -> isize;
    fn GetCapture() -> *mut c_void;
}

struct ChildGuard {
    child: Child,
    root: u64,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        unsafe {
            PostMessageW(self.root as *mut c_void, WM_CLOSE, 0, 0);
        }
        let deadline = Instant::now() + Duration::from_millis(1200);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(40)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
            }
        }
    }
}

fn send_ret(hwnd: u64, msg: u32) -> isize {
    let mut out: usize = 0;
    let ok = unsafe {
        SendMessageTimeoutW(hwnd as *mut c_void, msg, 0, 0, 0x0002, 2000, &mut out)
    };
    assert_ne!(ok, 0, "SendMessageTimeoutW msg={msg:#x} 超时或失败");
    out as isize
}

fn fnv1a_units(units: &[u16]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &u in units {
        for b in u.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    h
}

fn click_screen_dip(root: u64, cx: i32, cy: i32) -> (i32, i32) {
    let mut pt = CPoint { x: cx, y: cy };
    unsafe {
        ClientToScreen(root as *mut c_void, &mut pt);
    }
    let scale = uia::dpi_scale(root);
    (uia::to_dip(pt.x, scale), uia::to_dip(pt.y, scale))
}

fn test_dll_path() -> PathBuf {
    std::env::var_os(sidecar::DLL_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/prism_vinput.dll")
        })
}

fn spawn_plain(exe: &Path) -> ChildGuard {
    let child = Command::new(exe)
        .env("TEST_INFO_FILE", std::env::temp_dir().join(format!("ns-info-{}.txt", std::process::id())))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn plain ns-target");
    let pid = child.id();
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(root) = find_top_window_for_pid(pid) {
            return ChildGuard { child, root };
        }
        assert!(Instant::now() < deadline, "样本进程 {pid} 未出现顶层窗口");
        std::thread::sleep(Duration::from_millis(60));
    }
}

fn find_top_window_for_pid(pid: u32) -> Option<u64> {
    unsafe extern "system" fn cb(hwnd: *mut c_void, lp: isize) -> i32 {
        let (target_pid, found) = &mut *(lp as *mut (u32, u64));
        let mut wp = 0u32;
        GetWindowThreadProcessId(hwnd, &mut wp);
        if wp == *target_pid && IsWindowVisible(hwnd) != 0 && GetWindow(hwnd, 4).is_null() {
            *found = hwnd as usize as u64;
            return 0;
        }
        1
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(cb: unsafe extern "system" fn(*mut c_void, isize) -> i32, lp: isize) -> i32;
        fn IsWindowVisible(hwnd: *mut c_void) -> i32;
        fn GetWindow(hwnd: *mut c_void, rel: u32) -> *mut c_void;
        fn GetWindowThreadProcessId(hwnd: *mut c_void, pid: *mut u32) -> u32;
    }
    let mut ctx = (pid, 0u64);
    unsafe {
        EnumWindows(cb, &mut ctx as *mut _ as isize);
    }
    if ctx.1 != 0 { Some(ctx.1) } else { None }
}

#[test]
fn deep_sidecar_auto_reclaim_custom_input_and_gestures() {
    if std::env::var("PRISM_CU_DESKTOP_TESTS").ok().as_deref() != Some("1") {
        eprintln!("skipped: PRISM_CU_DESKTOP_TESTS != 1");
        return;
    }
    let Some(exe) = std::env::var_os("PRISM_CU_SIDECAR_TEST_EXE").map(PathBuf::from) else {
        eprintln!("skipped: PRISM_CU_SIDECAR_TEST_EXE not set");
        return;
    };
    assert!(exe.is_file(), "测试样本不存在：{}", exe.display());
    let dll = test_dll_path();
    assert!(dll.is_file(), "sidecar DLL 不存在：{}", dll.display());

    std::env::remove_var(sidecar::SWITCH_ENV);
    std::env::remove_var(sidecar::PARALLEL_SWITCH_ENV);
    std::env::set_var(sidecar::DLL_ENV, &dll);

    let mut g1 = spawn_plain(&exe);
    let pid = g1.child.id();
    let root = g1.root;

    // 1. 默认关闭：后台 attach 不自动注入外部既有进程。
    {
        let mut b = NativeDesktop::new().unwrap();
        CuBackend::attach(&mut b, pid, Some(root), true).unwrap();
        assert!(sidecar::session_for_pid(pid).is_none(), "开关关闭时不应自动接管");
    }

    // 2. 仅开 PRISM_CU_PARALLEL=1：后台 attach 自动接管已在运行的目标。
    std::env::set_var(sidecar::PARALLEL_SWITCH_ENV, "1");
    let mut b = NativeDesktop::new().unwrap();
    CuBackend::attach(&mut b, pid, Some(root), true).unwrap();
    assert!(
        sidecar::session_for_pid(pid).is_some(),
        "PARALLEL=1 时后台 attach 应自动完成接管注入"
    );
    let (ax, ay) = click_screen_dip(root, 140, 80);
    assert_eq!(b.background_point_click(ax, ay, MouseButton::Left, 1).unwrap(), "sidecar");

    // 3. 会话全部释放后二次接管：应复用存活 DLL 的共享内存，不重复注入且不误报占用失败。
    drop(b);
    assert!(sidecar::session_for_pid(pid).is_none(), "释放会话后注册表不应残留活跃会话");
    let mut b = NativeDesktop::new().unwrap();
    CuBackend::attach(&mut b, pid, Some(root), true).unwrap();
    assert_eq!(
        b.background_point_click(ax, ay, MouseButton::Left, 1).unwrap(),
        "sidecar",
        "二次接管复用已有共享内存后仍应走 sidecar 通道"
    );

    // 4. 非 EDIT 自绘输入框：长中文 + emoji + ASCII 混合跨分块写入，长度与 FNV-1a 哈希精确比对。
    let (ex, ey) = click_screen_dip(root, 300, 310);
    assert_eq!(b.background_point_click(ex, ey, MouseButton::Left, 1).unwrap(), "sidecar");
    let unit_text = "中文并行🚀Alpha123「测试」🎉汉字混排Test456";
    let payload = unit_text.repeat(10); // > 200 UTF-16 units, forces chunk boundary crossing
    assert_eq!(b.background_type(None, &payload).unwrap(), "sidecar");
    let expected_units: Vec<u16> = payload.encode_utf16().collect();
    assert_eq!(
        send_ret(root, MSG_CUST_LEN) as usize,
        expected_units.len(),
        "非 EDIT 自绘输入框写入码元数不符"
    );
    assert_eq!(
        send_ret(root, MSG_CUST_HASH) as u64,
        fnv1a_units(&expected_units),
        "非 EDIT 自绘输入框文本哈希不符（丢字/重复/顺序错）"
    );
    assert_eq!(
        send_ret(root, MSG_CUST_VFOCUS),
        1,
        "点击后 GetFocus 钩子应返回自绘输入框虚拟焦点，且收到虚拟 WM_SETFOCUS"
    );

    // 5. 按键路由到虚拟焦点子窗口：输入字母 a，自绘框码元 +1（不带入修饰键）。
    assert_eq!(b.background_key("a").unwrap(), "sidecar");
    assert_eq!(
        send_ret(root, MSG_CUST_LEN) as usize,
        expected_units.len() + 1,
        "background_key 应路由到虚拟焦点自绘输入框"
    );

    // 6. 滚轮与拖拽走 sidecar 虚拟光标；GetMessagePos 与 lParam 一致；鼠标捕获被虚拟化。
    let (wx, wy) = click_screen_dip(root, 560, 250);
    assert_eq!(b.background_scroll(None, wx, wy, 0, -240).unwrap(), "sidecar");
    std::thread::sleep(Duration::from_millis(120));
    let (fx, fy) = click_screen_dip(root, 320, 460);
    let (tx, ty) = click_screen_dip(root, 520, 495);
    assert_eq!(
        b.background_drag(Point { x: fx, y: fy }, Point { x: tx, y: ty }).unwrap(),
        "sidecar"
    );
    std::thread::sleep(Duration::from_millis(120));

    let dstat = send_ret(root, MSG_DRAG_STATS) as u64;
    let drag_moves = (dstat & 0xFFFF_FFFF) as u32;
    let drag_ups = (dstat >> 32) as u32;
    assert!(drag_moves >= 8, "拖拽过程中带左键的移动事件不足：{drag_moves}");
    assert!(drag_ups >= 1, "拖拽未收到抬起事件");

    let flags = send_ret(root, MSG_CAP_FLAGS) as u64;
    let cap_ok = flags & 0xFFFF;
    let mp_mismatch = (flags >> 16) & 0xFFFF;
    assert_eq!(cap_ok, 1, "拖拽中的 SetCapture 应被虚拟化并让目标读到已捕获");
    assert_eq!(mp_mismatch, 0, "目标在点击中读到的 GetMessagePos 与消息坐标不一致");
    assert!(unsafe { GetCapture() }.is_null(), "测试窗口不应持有测试进程/系统的鼠标捕获");

    // 7. 运行时关闭 parallel 开关立即回落；外部目标不因会话释放而退出。
    std::env::set_var(sidecar::PARALLEL_SWITCH_ENV, "0");
    assert_ne!(b.background_point_click(ax, ay, MouseButton::Left, 1).unwrap(), "sidecar");
    std::env::set_var(sidecar::PARALLEL_SWITCH_ENV, "1");
    drop(b);
    assert!(sidecar::session_for_pid(pid).is_none());
    assert!(g1.child.try_wait().unwrap().is_none(), "接管会话释放后外部目标进程必须继续存活");

    std::env::remove_var(sidecar::PARALLEL_SWITCH_ENV);
    drop(g1);
}
