//! 多目标并发压测与热切换稳定性验证：多进程自动接管、反复开关回落恢复、会话释放后重建再接管。

#![cfg(all(feature = "native", target_os = "windows"))]

use prism_cu::backend::CuBackend;
use prism_cu::native::NativeDesktop;
use prism_cu::sidecar;
use prism_cu::uia;
use prism_shared::MouseButton;
use std::ffi::c_void;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

#[repr(C)]
struct CPoint {
    x: i32,
    y: i32,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn ClientToScreen(hwnd: *mut c_void, pt: *mut CPoint) -> i32;
    fn EnumWindows(cb: unsafe extern "system" fn(*mut c_void, isize) -> i32, lp: isize) -> i32;
    fn GetWindowThreadProcessId(hwnd: *mut c_void, pid: *mut u32) -> u32;
    fn IsWindowVisible(hwnd: *mut c_void) -> i32;
    fn GetWindow(hwnd: *mut c_void, rel: u32) -> *mut c_void;
    fn PostMessageW(hwnd: *mut c_void, msg: u32, wp: usize, lp: isize) -> i32;
    fn SendMessageTimeoutW(hwnd: *mut c_void, msg: u32, wp: usize, lp: isize, flags: u32, ms: u32, out: *mut usize) -> isize;
    fn GetWindowTextW(hwnd: *mut c_void, buf: *mut u16, max: i32) -> i32;
}

struct RootGuard {
    child: Child,
    root: u64,
}

impl Drop for RootGuard {
    fn drop(&mut self) {
        unsafe {
            PostMessageW(self.root as *mut c_void, 0x0010, 0, 0);
        }
        std::thread::sleep(Duration::from_millis(300));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn find_root_for_pid(pid: u32) -> Option<u64> {
    unsafe extern "system" fn cb(hwnd: *mut c_void, lp: isize) -> i32 {
        let ctx = &mut *(lp as *mut (u32, u64));
        let mut wp = 0u32;
        GetWindowThreadProcessId(hwnd, &mut wp);
        if wp == ctx.0 && IsWindowVisible(hwnd) != 0 && GetWindow(hwnd, 4).is_null() {
            ctx.1 = hwnd as usize as u64;
            return 0;
        }
        1
    }
    let mut ctx = (pid, 0u64);
    unsafe {
        EnumWindows(cb, &mut ctx as *mut _ as isize);
    }
    if ctx.1 != 0 { Some(ctx.1) } else { None }
}

fn dip_of(root: u64, cx: i32, cy: i32) -> (i32, i32) {
    let mut pt = CPoint { x: cx, y: cy };
    unsafe { ClientToScreen(root as *mut c_void, &mut pt) };
    let scale = uia::dpi_scale(root);
    (uia::to_dip(pt.x, scale), uia::to_dip(pt.y, scale))
}

fn cust_len(root: u64) -> i32 {
    let mut out = 0usize;
    let ok = unsafe { SendMessageTimeoutW(root as *mut c_void, 0x0460, 0, 0, 2, 2000, &mut out) };
    assert_ne!(ok, 0, "查询自绘输入框长度超时");
    out as i32
}

fn title_a_count(root: u64) -> i64 {
    let mut buf = [0u16; 1024];
    let n = unsafe { GetWindowTextW(root as *mut c_void, buf.as_mut_ptr(), 1024) }.max(0) as usize;
    let t = String::from_utf16_lossy(&buf[..n]);
    for kv in t.split('|') {
        if let Some(("A", v)) = kv.split_once('=') {
            return v.parse().unwrap_or(-1);
        }
    }
    -1
}

#[test]
fn parallel_soak_waves_and_hot_switch() {
    if std::env::var("PRISM_CU_DESKTOP_TESTS").ok().as_deref() != Some("1") {
        return;
    }
    let Some(exe) = std::env::var_os("PRISM_CU_SIDECAR_TEST_EXE").map(PathBuf::from) else {
        return;
    };
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dll = std::env::var_os(sidecar::DLL_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest.join("../../target/debug/prism_vinput.dll"));
    assert!(dll.is_file());

    std::env::remove_var(sidecar::SWITCH_ENV);
    std::env::set_var(sidecar::PARALLEL_SWITCH_ENV, "1");
    std::env::set_var(sidecar::DLL_ENV, &dll);

    const N: usize = 3;
    const ROUNDS: usize = 16;
    let mut guards = Vec::new();
    for _ in 0..N {
        let child = Command::new(&exe)
            .env("TEST_INFO_FILE", std::env::temp_dir().join(format!("ns-info-{}.txt", std::process::id())))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(8);
        let root = loop {
            if let Some(r) = find_root_for_pid(pid) {
                break r;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(50));
        };
        guards.push(RootGuard { child, root });
    }

    let mut backends = Vec::new();
    for g in &guards {
        let mut b = NativeDesktop::new().unwrap();
        CuBackend::attach(&mut b, g.child.id(), Some(g.root), true).unwrap();
        backends.push(b);
    }

    // Wave 1: 3-thread concurrent input.
    run_wave(&mut backends, &guards, ROUNDS);

    // Hot switch off -> every backend must fall back (non-sidecar channel).
    std::env::set_var(sidecar::PARALLEL_SWITCH_ENV, "0");
    let (ax, ay) = dip_of(guards[0].root, 140, 80);
    let via = backends[0].background_point_click(ax, ay, MouseButton::Left, 1).unwrap();
    assert_ne!(via, "sidecar", "关闭 PARALLEL 后应立即回落原后台通道");
    std::env::set_var(sidecar::PARALLEL_SWITCH_ENV, "1");
    assert_eq!(backends[0].background_point_click(ax, ay, MouseButton::Left, 1).unwrap(), "sidecar");

    // Release all sessions -> external processes must survive -> re-attach auto-reclaims existing DLL mapping.
    drop(backends);
    std::thread::sleep(Duration::from_millis(200));
    for g in &mut guards {
        assert!(sidecar::session_for_pid(g.child.id()).is_none());
        assert!(g.child.try_wait().unwrap().is_none(), "会话释放后外部目标不得退出");
    }
    let mut backends2 = Vec::new();
    for g in &guards {
        let mut b = NativeDesktop::new().unwrap();
        CuBackend::attach(&mut b, g.child.id(), Some(g.root), true).unwrap();
        backends2.push(b);
    }

    // Wave 2: after reclaim, per-target Box A clicks and custom-box UTF-16 length must accumulate exactly.
    let base_lens: Vec<i32> = guards.iter().map(|g| cust_len(g.root)).collect();
    let a_before: Vec<i64> = guards.iter().map(|g| { std::thread::sleep(Duration::from_millis(180)); title_a_count(g.root) }).collect();
    run_wave(&mut backends2, &guards, ROUNDS);
    std::thread::sleep(Duration::from_millis(250));
    for (i, g) in guards.iter().enumerate() {
        let added = cust_len(g.root) - base_lens[i];
        assert_eq!(added, ROUNDS as i32 * 8, "目标 {i} 自绘框写入码元数必须精确为 {0}*8", ROUNDS);
        let a_now = title_a_count(g.root);
        assert_eq!(a_now - a_before[i], ROUNDS as i64, "目标 {i} Box A 点击计数增量异常（before={} now={a_now}）", a_before[i]);
    }

    drop(backends2);
    std::env::remove_var(sidecar::PARALLEL_SWITCH_ENV);
    drop(guards);
}

fn run_wave(backends: &mut [NativeDesktop], guards: &[RootGuard], rounds: usize) {
    let bar = Arc::new(Barrier::new(backends.len()));
    std::thread::scope(|s| {
        for (i, b) in backends.iter_mut().enumerate() {
            let bar = bar.clone();
            let root = guards[i].root;
            s.spawn(move || {
                let (ax, ay) = dip_of(root, 140, 80);
                let (cx, cy) = dip_of(root, 300, 310);
                bar.wait();
                for _ in 0..rounds {
                    assert_eq!(b.background_point_click(ax, ay, MouseButton::Left, 1).unwrap(), "sidecar");
                    assert_eq!(b.background_key("ctrl+k").unwrap(), "sidecar");
                    assert_eq!(b.background_key("k").unwrap(), "sidecar");
                    assert_eq!(b.background_point_click(cx, cy, MouseButton::Left, 1).unwrap(), "sidecar");
                    assert_eq!(b.background_type(None, "压测文本AB🚀").unwrap(), "sidecar");
                }
            });
        }
    });

}
