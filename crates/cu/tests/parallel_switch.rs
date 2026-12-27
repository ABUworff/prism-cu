//! 独立实验开关 `PRISM_CU_PARALLEL`：既有原生进程显式接管与多目标并发输入端到端测试。
//!
//! 只在显式设置 `PRISM_CU_DESKTOP_TESTS=1` 且提供 `PRISM_CU_SIDECAR_TEST_EXE` 时运行；
//! 三个测试目标均由普通 `Command::new` 拉起（不经 sidecar::launch），全程不开 `PRISM_CU_SIDECAR`。

#![cfg(all(feature = "native", target_os = "windows"))]

use prism_cu::backend::CuBackend;
use prism_cu::native::NativeDesktop;
use prism_cu::sidecar;
use prism_cu::uia;
use prism_shared::MouseButton;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn ClientToScreen(hwnd: *mut std::ffi::c_void, pt: *mut Point) -> i32;
    fn GetWindowTextW(hwnd: *mut std::ffi::c_void, buf: *mut u16, max: i32) -> i32;
    fn GetDlgItem(hwnd: *mut std::ffi::c_void, id: i32) -> *mut std::ffi::c_void;
    fn GetShellWindow() -> *mut std::ffi::c_void;
    fn GetWindowThreadProcessId(hwnd: *mut std::ffi::c_void, pid: *mut u32) -> u32;
    fn PostMessageW(hwnd: *mut std::ffi::c_void, msg: u32, wp: usize, lp: isize) -> i32;
    fn SendMessageW(hwnd: *mut std::ffi::c_void, msg: u32, wp: usize, lp: isize) -> isize;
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
    m.get(key).and_then(|v| v.parse::<i64>().ok()).unwrap_or(-1)
}

fn read_edit_text(root: u64) -> String {
    unsafe {
        let ed = GetDlgItem(root as *mut std::ffi::c_void, 101);
        if ed.is_null() {
            return String::new();
        }
        let len = SendMessageW(ed, 0x000E, 0, 0).max(0) as usize;
        let mut buf = vec![0u16; len + 2];
        let copied = SendMessageW(ed, 0x000D, buf.len(), buf.as_mut_ptr() as isize).max(0) as usize;
        String::from_utf16_lossy(&buf[..copied.min(len)])
    }
}

fn wait_counters<F: Fn(&HashMap<String, String>) -> bool>(
    root: u64,
    desc: &str,
    pred: F,
) -> HashMap<String, String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let m = title_map(root);
        if pred(&m) {
            return m;
        }
        if Instant::now() >= deadline {
            panic!("等待标题状态超时（{desc}）：{m:?}");
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn spawn_plain_target(exe: &Path, tmp: &Path, idx: usize) -> (Child, u64) {
    let mut cmd = Command::new(exe);
    cmd.env("TEST_INFO_FILE", tmp.join(format!("target-{idx}.txt")))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = cmd.spawn().expect("spawn plain ns-target");
    let pid = child.id();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let root = find_visible_root_for_test(pid);
        if let Some(r) = root {
            return (child, r);
        }
        if Instant::now() >= deadline {
            panic!("普通子进程 {pid} 未出现可见顶层窗口");
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn find_visible_root_for_test(pid: u32) -> Option<u64> {
    unsafe extern "system" fn cb(
        hwnd: *mut std::ffi::c_void,
        lp: isize,
    ) -> i32 {
        let ctx = &mut *(lp as *mut (u32, u64));
        let mut wp = 0u32;
        GetWindowThreadProcessId(hwnd, &mut wp);
        if wp == ctx.0 && uia::is_window_visible(hwnd as usize as u64) {
            let mut buf = [0u16; 16];
            let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32).max(0) as usize;
            if n >= 2 && &buf[..2] == [b'N' as u16, b'S' as u16] {
                ctx.1 = hwnd as usize as u64;
                return 0;
            }
        }
        1
    }
    unsafe extern "system" {
        fn EnumWindows(
            cb: unsafe extern "system" fn(*mut std::ffi::c_void, isize) -> i32,
            lp: isize,
        ) -> i32;
    }
    let mut ctx = (pid, 0u64);
    unsafe {
        EnumWindows(cb, &mut ctx as *mut (u32, u64) as isize);
    }
    if ctx.1 == 0 { None } else { Some(ctx.1) }
}

struct ChildrenGuard {
    children: Vec<Child>,
    roots: Vec<u64>,
}

impl ChildrenGuard {
    fn close_gracefully(&mut self) {
        for &root in &self.roots {
            unsafe {
                PostMessageW(root as *mut std::ffi::c_void, 0x0010, 0, 0);
            }
        }
        std::thread::sleep(Duration::from_millis(400));
    }
}

impl Drop for ChildrenGuard {
    fn drop(&mut self) {
        self.close_gracefully();
        for child in self.children.iter_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn parallel_switch_attach_existing_and_multi_target_concurrency() {
    if std::env::var("PRISM_CU_DESKTOP_TESTS").ok().as_deref() != Some("1") {
        eprintln!("SKIP parallel switch e2e: set PRISM_CU_DESKTOP_TESTS=1 to enable");
        return;
    }
    let Ok(test_exe) = std::env::var("PRISM_CU_SIDECAR_TEST_EXE") else {
        eprintln!("SKIP parallel switch e2e: PRISM_CU_SIDECAR_TEST_EXE not set");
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

    let tmp = tempfile::tempdir().expect("tempdir");
    let mut guard = ChildrenGuard { children: Vec::new(), roots: Vec::new() };
    for i in 0..3 {
        let (c, r) = spawn_plain_target(&target_exe, tmp.path(), i);
        guard.children.push(c);
        guard.roots.push(r);
    }

    std::env::remove_var(sidecar::SWITCH_ENV);
    std::env::remove_var(sidecar::PARALLEL_SWITCH_ENV);
    std::env::remove_var("PRISM_CU_TARGET_PID");

    // 1. 独立开关默认关闭：未开时拒绝接管；只开 PRISM_CU_SIDECAR 也不能开启接管。
    let r = sidecar::attach_existing_with_dll(guard.children[0].id(), None, &dll_path);
    assert!(r.err().unwrap_or_default().contains("开关未开启"));
    std::env::set_var(sidecar::SWITCH_ENV, "1");
    let r = sidecar::attach_existing_with_dll(guard.children[0].id(), None, &dll_path);
    assert!(r.err().unwrap_or_default().contains("开关未开启"));
    std::env::remove_var(sidecar::SWITCH_ENV);

    // 打开独立并发开关后：自身进程、黑名单外壳（explorer）、跨进程 HWND 全部拒绝。
    std::env::set_var(sidecar::PARALLEL_SWITCH_ENV, "1");
    assert!(sidecar::parallel_switch_enabled());
    assert!(!sidecar::switch_enabled(), "parallel 开关不得隐式打开 sidecar 开关");
    assert!(
        sidecar::attach_existing_with_dll(std::process::id(), None, &dll_path).is_err(),
        "不得允许注入宿主自身进程"
    );
    unsafe {
        let shell = GetShellWindow();
        let mut explorer_pid = 0u32;
        if !shell.is_null() {
            GetWindowThreadProcessId(shell, &mut explorer_pid);
        }
        if explorer_pid != 0 {
            assert!(
                sidecar::attach_existing_with_dll(explorer_pid, None, &dll_path).is_err(),
                "explorer 黑名单必须拦截接管"
            );
        }
    }
    assert!(
        sidecar::attach_existing_with_dll(guard.children[0].id(), Some(guard.roots[1]), &dll_path).is_err(),
        "指定其他进程的窗口句柄必须被拒绝"
    );

    // 2. 接管三个已经在运行的普通原生进程（普通 Command 拉起，不是 sidecar::launch）。
    let fg_before = uia::foreground().map(|w| w.id);
    let cursor_before = prism_cu::input::cursor_pos();
    let roots = guard.roots.clone();
    let mut sessions = Vec::new();
    for i in 0..3 {
        let sc = sidecar::attach_existing_with_dll(guard.children[i].id(), Some(guard.roots[i]), &dll_path)
            .unwrap_or_else(|e| panic!("接管第 {i} 个既有进程失败：{e}"));
        assert_eq!(sc.pid(), guard.children[i].id());
        sessions.push(sc);
    }

    // 3. 每个目标一个独立 NativeDesktop(background=true)，多线程 Barrier 同步并发压测。
    let mut backends = Vec::new();
    for i in 0..3 {
        let mut b = NativeDesktop::new().expect("NativeDesktop::new");
        CuBackend::attach(&mut b, guard.children[i].id(), Some(guard.roots[i]), true)
            .expect("attach parallel target");
        backends.push(b);
    }

    const ROUNDS: i64 = 5;
    let barrier = Arc::new(Barrier::new(3));
    let mut handles = Vec::new();
    for (i, mut b) in backends.into_iter().enumerate() {
        let bar = barrier.clone();
        let root = roots[i];
        handles.push(std::thread::spawn(move || {
            let (ax, ay) = client_to_screen_dip(root, 140, 80);
            let (bx, by) = client_to_screen_dip(root, 380, 80);
            let (cx, cy) = client_to_screen_dip(root, 140, 190);
            let (ex, ey) = client_to_screen_dip(root, 100, 400);
            let payload = format!("目标{i}并发开始🚀{}", format!("片段{i}中文测试abc🚀").repeat(28));

            // 第一阶段：多目标同步并发点击、组合键与抢焦尝试。
            bar.wait();
            assert_eq!(
                b.background_click(99999, bx, by, MouseButton::Left, 1, false).unwrap(),
                "sidecar"
            );
            for _ in 0..ROUNDS {
                assert_eq!(
                    b.background_point_click(ax, ay, MouseButton::Left, 1).unwrap(),
                    "sidecar"
                );
                assert_eq!(b.background_key("ctrl+k").unwrap(), "sidecar");
                assert_eq!(b.background_key("k").unwrap(), "sidecar");
                assert_eq!(
                    b.background_point_click(cx, cy, MouseButton::Left, 1).unwrap(),
                    "sidecar"
                );
            }

            // 第二阶段：并发点击各自输入框后一次写入长中文（跨多个 200 码元分块，中间不插鼠标点击）。
            assert_eq!(
                b.background_point_click(ex, ey, MouseButton::Left, 1).unwrap(),
                "sidecar"
            );
            assert_eq!(b.background_type(None, &payload).unwrap(), "sidecar");
            (b, payload)
        }));
    }

    let mut returned = Vec::new();
    for h in handles {
        returned.push(h.join().expect("worker thread panic"));
    }

    // 4. 精确核对每个目标独立收到自己的点击、组合键与长文本，零跨目标串台。
    for i in 0..roots.len() {
        let r = roots[i];
        let m = wait_counters(r, &format!("target {i} 计数"), |m| {
            counter(m, "A") == ROUNDS && counter(m, "C") == ROUNDS
        });
        assert_eq!(counter(&m, "B"), 1, "目标 {i} Box B 应各命中 1 次：{m:?}");
        assert_eq!(counter(&m, "cK"), ROUNDS, "目标 {i} Ctrl+K 串台：{m:?}");
        assert_eq!(counter(&m, "Knc"), ROUNDS, "目标 {i} 裸 k 混入修饰键：{m:?}");
        assert_eq!(
            m.get("last").map(String::as_str),
            Some("140,190"),
            "根窗口最后收到的 Box C 点击坐标不对（EDIT 子控件点击不冒泡到根）：{m:?}"
        );

        let expected_payload = &returned[i].1;
        let got = read_edit_text(r);
        assert_eq!(
            &got, expected_payload,
            "目标 {i} EDIT 长文本与期望不一致（跨目标串台、丢字或重复）"
        );
        assert!(sessions[i].focus_blocked_count() >= ROUNDS as u32 * 2);
    }

    // 5. 全程用户前台与物理光标不动，三个目标均未抢到前台。
    let cursor_after = prism_cu::input::cursor_pos();
    let fg_mid = uia::foreground().map(|w| w.id);
    assert!(
        (cursor_after.x - cursor_before.x).abs() <= 4 && (cursor_after.y - cursor_before.y).abs() <= 4,
        "物理光标发生位移：before=({},{}) after=({},{})，fg_before={fg_before:?} fg_now={fg_mid:?}",
        cursor_before.x, cursor_before.y, cursor_after.x, cursor_after.y
    );
    assert_eq!(uia::foreground().map(|w| w.id), fg_before, "并发期间前台窗口发生变化");
    for &root in &roots {
        assert_ne!(uia::foreground().map(|w| w.id), Some(root));
    }

    // 6. 运行时关掉 parallel 独立开关即回落；打开恢复。
    let mut b0 = returned.into_iter().next().map(|(b, _)| b).unwrap();
    std::env::set_var(sidecar::PARALLEL_SWITCH_ENV, "0");
    let (ax, ay) = client_to_screen_dip(roots[0], 140, 80);
    assert_ne!(
        b0.background_point_click(ax, ay, MouseButton::Left, 1).unwrap(),
        "sidecar"
    );
    std::env::set_var(sidecar::PARALLEL_SWITCH_ENV, "1");

    // 7. 外部既有进程非本宿主所有：close_gracefully 与 Drop 均不得关闭或杀死目标。
    assert!(sessions[0].close_gracefully(Duration::from_millis(500)));
    drop(b0);
    drop(sessions);
    for child in guard.children.iter_mut() {
        assert_eq!(
            child.try_wait().unwrap(),
            None,
            "接管会话释放或热关闭后目标进程被意外终止"
        );
    }

    std::env::remove_var(sidecar::PARALLEL_SWITCH_ENV);
    guard.close_gracefully();
}
