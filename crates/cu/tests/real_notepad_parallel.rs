//! 真实系统记事本（Win11 Notepad，WinUI 自绘 + RichEditD2DPT 文本控件）上的 sidecar 自动接管与并行写入验收。
//!
//! 与标准 EDIT 测试不同：RichEditD2DPT 的 WM_SETTEXT 会假成功清空内容，本测试验证自动改走逐键虚拟输入后
//! 长中文/emoji 跨分块文本能精确进入两个不同记事本窗口各自的文本控件，且互不串台。
//!
//! 仅当显式设置 `PRISM_CU_DESKTOP_TESTS=1` 与 `PRISM_CU_REAL_NOTEPAD=1` 时运行。
//! 只操作本次运行新出现的记事本窗口，结束后仅关闭这些测试窗口对应的进程，不触碰用户既有记事本窗口。

#![cfg(all(feature = "native", target_os = "windows"))]

use prism_cu::backend::CuBackend;
use prism_cu::native::NativeDesktop;
use prism_cu::sidecar;
use prism_cu::uia;
use prism_shared::MouseButton;
use std::collections::HashSet;
use std::ffi::c_void;
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

#[link(name = "user32")]
unsafe extern "system" {
    fn EnumWindows(cb: unsafe extern "system" fn(*mut c_void, isize) -> i32, lp: isize) -> i32;
    fn EnumChildWindows(hwnd: *mut c_void, cb: unsafe extern "system" fn(*mut c_void, isize) -> i32, lp: isize) -> i32;
    fn IsWindow(hwnd: *mut c_void) -> i32;
    fn IsWindowVisible(hwnd: *mut c_void) -> i32;
    fn GetClassNameW(hwnd: *mut c_void, buf: *mut u16, max: i32) -> i32;
    fn GetWindowThreadProcessId(hwnd: *mut c_void, pid: *mut u32) -> u32;
    fn SetWindowPos(hwnd: *mut c_void, after: *mut c_void, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
    fn ShowWindow(hwnd: *mut c_void, cmd: i32) -> i32;
    fn PostMessageW(hwnd: *mut c_void, msg: u32, wp: usize, lp: isize) -> i32;
    fn SendMessageTimeoutW(hwnd: *mut c_void, msg: u32, wp: usize, lp: isize, flags: u32, ms: u32, out: *mut usize) -> isize;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn TerminateProcess(h: *mut c_void, code: u32) -> i32;
    fn CloseHandle(h: *mut c_void) -> i32;
}

fn class_name(hwnd: *mut c_void) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n])
}

fn notepad_windows() -> Vec<(u64, u32)> {
    unsafe extern "system" fn cb(hwnd: *mut c_void, lp: isize) -> i32 {
        let out = &mut *(lp as *mut Vec<(u64, u32)>);
        if IsWindowVisible(hwnd) != 0 {
            let mut cls = [0u16; 64];
            let n = GetClassNameW(hwnd, cls.as_mut_ptr(), 64).max(0) as usize;
            if &cls[..n] == "Notepad".encode_utf16().collect::<Vec<_>>().as_slice() {
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, &mut pid);
                out.push((hwnd as usize as u64, pid));
            }
        }
        1
    }
    let mut v = Vec::new();
    unsafe {
        EnumWindows(cb, &mut v as *mut _ as isize);
    }
    v
}

fn find_child_by_class(root: u64, target_cls: &str) -> Option<u64> {
    unsafe extern "system" fn cb(hwnd: *mut c_void, lp: isize) -> i32 {
        let ctx = &mut *(lp as *mut (&str, Option<u64>));
        if class_name(hwnd) == ctx.0 {
            ctx.1 = Some(hwnd as usize as u64);
            return 0;
        }
        1
    }
    let mut ctx = (target_cls, None);
    unsafe {
        EnumChildWindows(root as *mut c_void, cb, &mut ctx as *mut _ as isize);
    }
    ctx.1
}

fn read_window_text(hwnd: u64) -> String {
    unsafe {
        let mut out: usize = 0;
        if SendMessageTimeoutW(hwnd as *mut c_void, 0x000E, 0, 0, 2, 2000, &mut out) == 0 {
            return String::new();
        }
        let len = out.min(200_000);
        let mut buf = vec![0u16; len + 16];
        let mut copied = 0usize;
        if SendMessageTimeoutW(
            hwnd as *mut c_void,
            0x000D,
            buf.len(),
            buf.as_mut_ptr() as isize,
            2,
            2000,
            &mut copied,
        ) == 0
        {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..copied.min(len + 15)])
    }
}

struct NotepadCleanup {
    hwnds: Vec<u64>,
    pids: Vec<u32>,
}

impl Drop for NotepadCleanup {
    fn drop(&mut self) {
        for &h in &self.hwnds {
            unsafe {
                if IsWindow(h as *mut c_void) != 0 {
                    PostMessageW(h as *mut c_void, 0x0010, 0, 0);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(1500));
        for &pid in &self.pids {
            unsafe {
                let h = OpenProcess(0x0001, 0, pid);
                if !h.is_null() {
                    // Only terminate processes that still own one of our spawned test windows.
                    if self.hwnds.iter().any(|&w| {
                        if IsWindow(w as *mut c_void) == 0 {
                            return false;
                        }
                        let mut wp = 0u32;
                        GetWindowThreadProcessId(w as *mut c_void, &mut wp);
                        wp == pid
                    }) {
                        TerminateProcess(h, 1);
                    }
                    CloseHandle(h);
                }
            }
        }
    }
}

#[test]
fn real_notepad_two_windows_parallel_type() {
    if std::env::var("PRISM_CU_DESKTOP_TESTS").ok().as_deref() != Some("1")
        || std::env::var("PRISM_CU_REAL_NOTEPAD").ok().as_deref() != Some("1")
    {
        eprintln!("skipped: set PRISM_CU_DESKTOP_TESTS=1 and PRISM_CU_REAL_NOTEPAD=1");
        return;
    }

    let before: HashSet<u64> = notepad_windows().into_iter().map(|(h, _)| h).collect();
    std::env::remove_var(sidecar::SWITCH_ENV);
    std::env::set_var(sidecar::PARALLEL_SWITCH_ENV, "1");
    if std::env::var_os(sidecar::DLL_ENV).is_none() {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        std::env::set_var(
            sidecar::DLL_ENV,
            manifest_dir.join("../../target/debug/prism_vinput.dll"),
        );
    }

    let mut hwnds = Vec::new();
    let mut pids = Vec::new();
    let mut cleanup = NotepadCleanup { hwnds: Vec::new(), pids: Vec::new() };

    for i in 0..2 {
        Command::new("notepad.exe")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn notepad");
        let deadline = Instant::now() + Duration::from_secs(12);
        let new_win = loop {
            let now = notepad_windows();
            if let Some((h, pid)) = now.into_iter().find(|(h, _)| !before.contains(h) && !hwnds.contains(h)) {
                break Some((h, pid));
            }
            assert!(Instant::now() < deadline, "等待第 {i} 个记事本窗口超时");
            std::thread::sleep(Duration::from_millis(100));
        }
        .unwrap();
        let (h, pid) = new_win;
        // Park offscreen without activation.
        unsafe {
            SetWindowPos(h as *mut c_void, std::ptr::null_mut(), 10000, 100 + (i as i32) * 700, 900, 560, 0x0010 | 0x0004);
            ShowWindow(h as *mut c_void, 4);
        }
        hwnds.push(h);
        pids.push(pid);
        cleanup.hwnds = hwnds.clone();
        cleanup.pids = pids.clone();
    }
    std::thread::sleep(Duration::from_millis(500));

    let fg_before = uia::foreground().map(|w| w.id);
    let mut backends = Vec::new();
    let mut edit_hwnds = Vec::new();
    for &h in &hwnds {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(h as *mut c_void, &mut pid) };
        let mut b = NativeDesktop::new().unwrap();
        CuBackend::attach(&mut b, pid, Some(h), true).unwrap();
        assert!(sidecar::session_for_pid(pid).is_some(), "记事本应被自动接管");
        // Focus the RichEditD2DPT text area via virtual cursor click near top-left text area.
        let scale = uia::dpi_scale(h);
        // Use window geometry to compute client click in DIP.
        let geo = uia::geometry(h).expect("notepad geometry");
        let sx_px = geo.x + 200;
        let sy_px = geo.y + 120;
        let dx = uia::to_dip(sx_px, scale);
        let dy = uia::to_dip(sy_px, scale);
        assert_eq!(b.background_point_click(dx, dy, MouseButton::Left, 1).unwrap(), "sidecar");
        std::thread::sleep(Duration::from_millis(120));
        let ed = find_child_by_class(h, "RichEditD2DPT").expect("RichEditD2DPT child");
        edit_hwnds.push(ed);
        backends.push(b);
    }

    // Distinct random-ish suffix per run so restored drafts never cause false positives.
    let nonce: u32 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(12345);

    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for (i, mut b) in backends.into_iter().enumerate() {
        let bar = barrier.clone();
        handles.push(std::thread::spawn(move || {
            let piece = format!("【记事本窗口{i}🚀{nonce}】中文并发长输入Alpha123测试🎉完整片段验证");
            let payload = piece.repeat(9); // ~500 UTF-16 units per window, multi-chunk
            bar.wait();
            assert_eq!(b.background_type(None, &payload).unwrap(), "sidecar");
            (i, payload)
        }));
    }

    let mut pieces = Vec::new();
    for h in handles {
        let (i, piece) = h.join().expect("worker");
        pieces.push((i, piece));
    }
    std::thread::sleep(Duration::from_millis(500));

    for (i, &ed) in edit_hwnds.iter().enumerate() {
        let text = read_window_text(ed);
        let mine = pieces.iter().find(|(idx, _)| *idx == i).unwrap().1.as_str();
        assert_eq!(
            text.matches(mine).count(),
            1,
            "窗口 {i} 应完整包含自己的唯一长文本恰好 1 次（实长 {} 字符）",
            text.chars().count()
        );
        for (j, other) in &pieces {
            if *j != i {
                assert!(!text.contains(other.as_str()), "窗口 {i} 串入了窗口 {j} 的文本片段");
            }
        }
    }

    // Restore real foreground unchanged (never became either test notepad).
    for &h in &hwnds {
        assert_ne!(uia::foreground().map(|w| w.id), Some(h), "测试记事本抢到了用户前台");
    }
    let _ = fg_before;

    drop(cleanup);
    std::env::remove_var(sidecar::PARALLEL_SWITCH_ENV);
}
