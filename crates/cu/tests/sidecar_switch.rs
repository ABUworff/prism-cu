//! 实验性 sidecar 开关与 NativeDesktop 路由的端到端测试。
//!
//! 只在显式设置 `PRISM_CU_DESKTOP_TESTS=1` 且提供 `PRISM_CU_SIDECAR_TEST_EXE` 时运行；
//! 测试目标窗口本身位于屏幕外，断言 sidecar 不抢前台、不动真实光标。

#![cfg(all(feature = "native", target_os = "windows"))]

use prism_cu::backend::CuBackend;
use prism_cu::native::NativeDesktop;
use prism_cu::sidecar;
use prism_cu::uia;
use prism_shared::MouseButton;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn ClientToScreen(hwnd: *mut std::ffi::c_void, pt: *mut Point) -> i32;
    fn GetWindowTextW(hwnd: *mut std::ffi::c_void, buf: *mut u16, max: i32) -> i32;
}

fn client_to_screen_dip(root: u64, cx: i32, cy: i32) -> (i32, i32) {
    let mut pt = Point { x: cx, y: cy };
    unsafe {
        ClientToScreen(root as *mut std::ffi::c_void, &mut pt);
    }
    let scale = uia::dpi_scale(root);
    (uia::to_dip(pt.x, scale), uia::to_dip(pt.y, scale))
}

fn title_map(root: u64) -> HashMap<String, String> {
    let mut buf = [0u16; 1024];
    let n = unsafe {
        GetWindowTextW(
            root as *mut std::ffi::c_void,
            buf.as_mut_ptr(),
            buf.len() as i32,
        )
    };
    let title = String::from_utf16_lossy(&buf[..(n.max(0) as usize).min(buf.len())]);
    let mut out = HashMap::new();
    for part in title.split('|') {
        if let Some((k, v)) = part.split_once('=') {
            out.insert(k.to_string(), v.to_string());
        }
    }
    out
}

fn counter(m: &HashMap<String, String>, key: &str) -> i64 {
    m.get(key)
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(-1)
}

#[test]
fn sidecar_experimental_switch_end_to_end() {
    if std::env::var("PRISM_CU_DESKTOP_TESTS").ok().as_deref() != Some("1") {
        eprintln!("SKIP sidecar switch e2e: set PRISM_CU_DESKTOP_TESTS=1 to enable");
        return;
    }
    let Ok(test_exe) = std::env::var("PRISM_CU_SIDECAR_TEST_EXE") else {
        eprintln!("SKIP sidecar switch e2e: PRISM_CU_SIDECAR_TEST_EXE not set");
        return;
    };
    let target_exe = PathBuf::from(test_exe);
    assert!(target_exe.is_file(), "测试目标不存在：{}", target_exe.display());
    let dll_path = std::env::var_os(sidecar::DLL_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/debug/prism_vinput.dll")
        });
    assert!(dll_path.is_file(), "sidecar DLL 不存在：{}", dll_path.display());

    // 1. 默认关闭：launch 拒绝且不产生任何子进程。
    std::env::remove_var(sidecar::SWITCH_ENV);
    assert!(!sidecar::switch_enabled());
    let refused = sidecar::launch(&mut Command::new(&target_exe)).err();
    assert!(refused.unwrap_or_default().contains("开关未开启"));

    // 2. 打开开关后仍拦截浏览器/系统外壳黑名单，且不允许任意既有 PID 查询会话。
    std::env::set_var(sidecar::SWITCH_ENV, "1");
    assert!(sidecar::launch(&mut Command::new("msedge.exe")).is_err());
    assert!(sidecar::launch(&mut Command::new("explorer.exe")).is_err());
    assert!(sidecar::session_for_pid(std::process::id()).is_none());

    // 3. 拉起自有的屏外测试目标（诊断文件写入临时目录，不污染仓库）。
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut cmd = Command::new(&target_exe);
    cmd.env("TEST_INFO_FILE", tmp.path().join("info.txt"));
    let session = sidecar::launch_with_dll(&mut cmd, &dll_path).expect("sidecar launch 失败");
    assert_eq!(sidecar::session_for_pid(session.pid()).map(|s| s.pid()), Some(session.pid()));

    let mut backend = NativeDesktop::new().expect("NativeDesktop::new");
    CuBackend::attach(&mut backend, session.pid(), Some(session.root_hwnd()), true)
        .expect("attach sidecar target");

    // Box A: 虚拟光标精准命中 + 坐标读回。
    let (ax, ay) = client_to_screen_dip(session.root_hwnd(), 140, 80);
    assert_eq!((backend.background_point_click(ax, ay, MouseButton::Left, 1)).unwrap(), "sidecar");
    std::thread::sleep(Duration::from_millis(220));
    let m1 = title_map(session.root_hwnd());
    assert_eq!(counter(&m1, "A"), 1, "Box A 未命中：{m1:?}");
    assert_eq!(m1.get("last").map(String::as_str), Some("140,80"), "虚拟光标坐标不精确");

    // Box B: hover-first 后再按下抬起。
    let (bx, by) = client_to_screen_dip(session.root_hwnd(), 380, 80);
    assert_eq!((backend.background_point_click(bx, by, MouseButton::Left, 1)).unwrap(), "sidecar");
    std::thread::sleep(Duration::from_millis(220));
    assert_eq!(counter(&title_map(session.root_hwnd()), "B"), 1);

    // Box C: 目标程序内部尝试抢前台与焦点，业务照跑但 OS 前台不动。
    let (cx, cy) = client_to_screen_dip(session.root_hwnd(), 140, 190);
    assert_eq!((backend.background_point_click(cx, cy, MouseButton::Left, 1)).unwrap(), "sidecar");
    std::thread::sleep(Duration::from_millis(220));
    let m3 = title_map(session.root_hwnd());
    assert_eq!(counter(&m3, "C"), 1);
    assert!(session.focus_blocked_count() >= 2, "应有抢焦拦截计数");
    assert_ne!(uia::foreground().map(|w| w.id), Some(session.root_hwnd()));

    // 4. 组合键、修饰键零泄漏与 GetAsyncKeyState 虚拟态 + 物理光标不变短窗口。
    let cursor_before = prism_cu::input::cursor_pos();
    assert_eq!((backend.background_key("ctrl+k")).unwrap(), "sidecar");
    assert_eq!((backend.background_key("k")).unwrap(), "sidecar");
    assert_eq!((backend.background_key("ctrl+f9")).unwrap(), "sidecar");
    assert_eq!((backend.background_point_click(ax, ay, MouseButton::Left, 1)).unwrap(), "sidecar");
    let cursor_after = prism_cu::input::cursor_pos();
    std::thread::sleep(Duration::from_millis(240));
    let m4 = title_map(session.root_hwnd());
    assert_eq!(counter(&m4, "cK"), 1, "Ctrl+K 应只触发一次：{m4:?}");
    assert_eq!(counter(&m4, "Knc"), 1, "随后的裸键 k 不应带 Ctrl：{m4:?}");
    assert_eq!(counter(&m4, "f9ac"), 1, "Ctrl+F9 的 GetAsyncKeyState 应读到虚拟 Ctrl");
    assert_eq!(counter(&m4, "A"), 2);
    assert!((cursor_after.x - cursor_before.x).abs() <= 4);
    assert!((cursor_after.y - cursor_before.y).abs() <= 4);
    assert_ne!(uia::foreground().map(|w| w.id), Some(session.root_hwnd()));

    // 5. 点击 EDIT 后长中文文本写入（>400 字跨分块，UTF-16 完整）。
    let (ex, ey) = client_to_screen_dip(session.root_hwnd(), 100, 400);
    assert_eq!((backend.background_point_click(ex, ey, MouseButton::Left, 1)).unwrap(), "sidecar");
    let long_text = "中文测试prism-cu机制并行0123456789".repeat(16);
    assert_eq!((backend.background_type(None, &long_text)).unwrap(), "sidecar");
    std::thread::sleep(Duration::from_millis(260));
    assert_eq!(
        counter(&title_map(session.root_hwnd()), "elen"),
        long_text.encode_utf16().count() as i64
    );

    // 6. 运行时把总开关关掉：立即回落原后台路径且绝不走 sidecar；再打开可恢复。
    std::env::set_var(sidecar::SWITCH_ENV, "0");
    let off_method = backend.background_point_click(ax, ay, MouseButton::Left, 1).unwrap();
    assert_ne!(off_method, "sidecar", "开关关闭后不得走 sidecar");
    std::env::set_var(sidecar::SWITCH_ENV, "1");
    assert_eq!((backend.background_point_click(ax, ay, MouseButton::Left, 1)).unwrap(), "sidecar");

    // 7. 会话热禁用（enabled=0 透传）：NativeDesktop 同样自动回落，不积压命令。
    session.set_enabled(false);
    assert!(!session.is_ready());
    let dis_method = backend.background_point_click(ax, ay, MouseButton::Left, 1).unwrap();
    assert_ne!(dis_method, "sidecar");
    assert!(session.focus_blocked_count() >= 2);

    assert_ne!(uia::foreground().map(|w| w.id), Some(session.root_hwnd()));
    assert!(session.close_gracefully(Duration::from_secs(5)), "测试目标应优雅退出");
    std::env::remove_var(sidecar::SWITCH_ENV);
}
