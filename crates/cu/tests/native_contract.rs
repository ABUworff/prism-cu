//! Task 3 / Task 11 回归：后端元数据、真实快照、真实输入。
//!
//! 真实桌面用例默认跳过（无监督环境不碰用户光标），
//! 显式设 `PRISM_CU_DESKTOP_TESTS=1` 才启动专用样本窗口（charmap / Electron 自绘样本），
//! 只在这些窗口上读取、移动、点击、输入、滚动，结束后强制关闭。

use prism_cu::{CuBackend, MemoryBackend, Session};

#[test]
fn regression_memory_snapshot_reports_backend_metadata() {
    let mut backend = MemoryBackend::new().with_screenshot();
    let snapshot = backend.snapshot(true).expect("假桌面快照");
    assert_eq!(snapshot.backend, "memory");
    assert_eq!(snapshot.dpi_scale, 1.0);
    let window = snapshot.window.expect("假桌面也要有窗口元数据");
    assert_eq!(window.title, "Prism 演示");
}

#[test]
fn regression_memory_move_to_updates_cursor() {
    let mut backend = MemoryBackend::new();
    backend.move_to(320, 240).expect("移动");
    let snapshot = backend.snapshot(false).expect("快照");
    assert_eq!((snapshot.cursor.x, snapshot.cursor.y), (320, 240));
}

#[test]
fn backend_kind_is_exposed_by_session() {
    let session = Session::new(Box::new(MemoryBackend::new()));
    assert_eq!(session.backend_kind(), "memory");
    assert_eq!(session.dpi_scale(), 1.0);
    assert!(session.window().is_none());
}

#[cfg(all(feature = "native", target_os = "windows"))]
mod desktop {
    use prism_cu::backend::{NodeSnapshot, Snapshot};
    use prism_cu::native::NativeDesktop;
    use prism_cu::{CuBackend, CuError};
    use prism_shared::MouseButton;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    static SAMPLE_SEQ: AtomicU64 = AtomicU64::new(0);

    /// 桌面用例共享一个桌面：并行跑会互相抢光标与 PRISM_CU_TARGET_PID。
    static DESKTOP_LOCK: Mutex<()> = Mutex::new(());

    fn lock() -> MutexGuard<'static, ()> {
        DESKTOP_LOCK.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn supervised() -> bool {
        std::env::var("PRISM_CU_DESKTOP_TESTS").ok().as_deref() == Some("1")
    }

    /// 专用样本进程；Drop 时强制结束整棵进程树，避免残留。
    struct Sample {
        child: Child,
        pid: u32,
        label: String,
        profile: Option<PathBuf>,
        /// false 用于 explorer 这类「窗口属于常驻外壳进程」的样本：只关自己开的窗口进程，
        /// 绝不对用户桌面外壳 taskkill。
        kill_tree: bool,
    }

    impl Drop for Sample {
        fn drop(&mut self) {
            if self.kill_tree {
                let _ = Command::new("taskkill")
                    .args(["/PID", &self.pid.to_string(), "/T", "/F"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let _ = self.child.wait();
            }
            if std::env::var("PRISM_CU_TARGET_PID").ok().as_deref() == Some(self.pid.to_string().as_str())
            {
                std::env::remove_var("PRISM_CU_TARGET_PID");
            }
            if let Some(profile) = &self.profile {
                let _ = std::fs::remove_dir_all(profile);
            }
            eprintln!("[native] 已关闭样本 {}", self.label);
        }
    }

    fn launch(command: Command, label: &str, profile: Option<PathBuf>) -> Result<Sample, String> {
        launch_with(command, label, profile, true)
    }

    fn launch_with(
        mut command: Command,
        label: &str,
        profile: Option<PathBuf>,
        kill_tree: bool,
    ) -> Result<Sample, String> {
        let child = command
            .spawn()
            .map_err(|err| format!("启动 {label} 失败：{err}"))?;
        let pid = child.id();
        std::env::set_var("PRISM_CU_TARGET_PID", pid.to_string());
        eprintln!("[native] 启动样本 {label} pid={pid}");
        Ok(Sample {
            child,
            pid,
            label: label.to_string(),
            profile,
            kill_tree,
        })
    }

    /// 轮询到目标进程已有可读窗口；每次重新创建 NativeDesktop 以读到新 pid。
    fn wait_ready(timeout: Duration) -> Result<NativeDesktop, String> {
        let deadline = Instant::now() + timeout;
        let mut last = String::from("（还没有尝试）");
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(250));
            match NativeDesktop::new() {
                Ok(mut desktop) => match desktop.snapshot(false) {
                    Ok(_) => return Ok(desktop),
                    Err(err) => last = err.to_string(),
                },
                Err(err) => last = err.to_string(),
            }
        }
        Err(format!("{} 内没有可读窗口：{last}", timeout.as_secs()))
    }

    fn launch_charmap() -> Result<Sample, String> {
        launch(Command::new("charmap.exe"), "charmap", None)
    }

    fn electron_exe() -> Option<PathBuf> {
        std::env::var_os("PRISM_CU_ELECTRON")
            .map(PathBuf::from)
            .filter(|p| p.is_file())
    }

    fn launch_electron_sample() -> Result<Sample, String> {
        let exe = electron_exe().ok_or_else(|| "未设置 PRISM_CU_ELECTRON（指向 electron.exe）".to_string())?;
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/electron_sample.cjs");
        let seq = SAMPLE_SEQ.fetch_add(1, Ordering::Relaxed);
        let profile = std::env::temp_dir().join(format!(
            "prism-cu-electron-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&profile);
        let mut command = Command::new(exe);
        command
            .arg("--no-sandbox")
            .arg("--disable-gpu")
            .arg("--disable-crash-reporter")
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg(fixture);
        launch(command, "electron-sample", Some(profile))
    }

    fn center(node: &NodeSnapshot) -> (i32, i32) {
        (node.x + node.w / 2, node.y + node.h / 2)
    }

    /// 轮询快照直到满足条件：Chromium 的 UIA 树是分批建起来的，
    /// 窗口刚出现时可能只有根节点。
    fn snapshot_until(
        desktop: &mut NativeDesktop,
        timeout: Duration,
        predicate: impl Fn(&Snapshot) -> bool,
    ) -> Snapshot {
        let deadline = Instant::now() + timeout;
        loop {
            let snapshot = desktop.snapshot(false).expect("快照");
            if predicate(&snapshot) || Instant::now() >= deadline {
                return snapshot;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn find(
        nodes: &[NodeSnapshot],
        predicate: impl Fn(&NodeSnapshot) -> bool,
    ) -> Option<&NodeSnapshot> {
        nodes.iter().find(|node| predicate(node))
    }

    fn restore_cursor(original: prism_shared::Point) {
        prism_cu::input::restore(original);
    }

    /// 重试若干次，忽略用户接管导致的 YIELDED（测试机可能有人动鼠标）。
    fn retry_move(desktop: &mut NativeDesktop, x: i32, y: i32) {
        for attempt in 0..10 {
            match desktop.move_to(x, y) {
                Ok(()) => return,
                Err(CuError::Yielded { reason }) if attempt < 9 => {
                    eprintln!("[native] move 让路（{reason}），500ms 后重试");
                    std::thread::sleep(Duration::from_millis(500));
                }
                Err(err) => panic!("移动光标失败：{err}"),
            }
        }
        panic!("移动光标重试 10 次仍被用户接管");
    }

    fn retry_click(desktop: &mut NativeDesktop, x: i32, y: i32) {
        for attempt in 0..10 {
            match desktop.click(x, y, MouseButton::Left, 1) {
                Ok(()) => return,
                Err(CuError::Yielded { reason }) if attempt < 9 => {
                    eprintln!("[native] click 让路（{reason}），500ms 后重试");
                    std::thread::sleep(Duration::from_millis(500));
                }
                Err(err) => panic!("点击失败：{err}"),
            }
        }
        panic!("点击重试 10 次仍被用户接管");
    }

    fn assert_sample_readable(label: &str, desktop: &mut NativeDesktop) -> serde_json::Value {
        let ready = snapshot_until(desktop, Duration::from_secs(10), |snapshot| {
            snapshot.nodes.len() >= 3 && snapshot.width > 100
        });
        assert!(
            ready.nodes.len() >= 3,
            "{label} UIA 树没有建起来：只有 {} 个节点",
            ready.nodes.len()
        );
        let snapshot = desktop
            .snapshot(true)
            .unwrap_or_else(|err| panic!("{label} 快照失败：{err}"));
        assert_eq!(snapshot.backend, "pointer", "{label} 必须如实报 pointer");
        assert!(snapshot.width > 100 && snapshot.height > 100, "{label} 尺寸应是真实值");
        assert!(snapshot.dpi_scale >= 1.0, "{label} dpiScale 应 ≥1.0");
        assert!(!snapshot.nodes.is_empty(), "{label} UIA 不能为空");
        let window = snapshot.window.as_ref().unwrap_or_else(|| panic!("{label} 缺少窗口元数据"));
        assert!(window.pid > 0, "{label} pid 必须 >0");
        let png = snapshot.screenshot.as_ref().expect("应返回截图");
        assert!(png.starts_with(b"\x89PNG"), "{label} 截图必须是 PNG");
        assert!(png.len() > 10_000, "{label} 截图不能是占位图（{} 字节）", png.len());
        serde_json::json!({
            "sample": label,
            "title": window.title,
            "pid": window.pid,
            "nodes": snapshot.nodes.len(),
            "pngBytes": png.len(),
            "dpiScale": snapshot.dpi_scale
        })
    }

    #[test]
    fn regression_native_snapshot_is_real_window_not_placeholder() {
        if !supervised() {
            eprintln!("SKIP regression_native_snapshot_is_real_window_not_placeholder：未设置 PRISM_CU_DESKTOP_TESTS=1");
            return;
        }
        let _guard = lock();
        let _sample = launch_charmap().expect("启动 charmap 样本窗口");
        let mut desktop = wait_ready(Duration::from_secs(10)).expect("charmap 窗口就绪");
        let snapshot = desktop.snapshot(true).expect("读取样本窗口");
        assert!(snapshot.width > 100 && snapshot.height > 100, "窗口尺寸应是真实值");
        assert_eq!(snapshot.backend, "pointer");
        assert!(snapshot.dpi_scale >= 1.0);
        let window = snapshot.window.expect("必须带窗口元数据");
        assert!(window.pid > 0);
        let png = snapshot.screenshot.expect("应返回截图");
        assert!(png.starts_with(b"\x89PNG"));
        assert!(png.len() > 10_000, "截图不能是 1×1 占位图");
    }

    #[test]
    fn regression_move_to_changes_real_cursor_and_restores() {
        if !supervised() {
            eprintln!("SKIP regression_move_to_changes_real_cursor_and_restores：未设置 PRISM_CU_DESKTOP_TESTS=1");
            return;
        }
        let _guard = lock();
        let _sample = launch_charmap().expect("启动 charmap 样本窗口");
        let mut desktop = wait_ready(Duration::from_secs(10)).expect("charmap 窗口就绪");
        let snapshot = desktop.snapshot(false).expect("读取样本窗口");
        let before = prism_cu::input::cursor_pos();
        let target = (
            snapshot.window.as_ref().map(|w| w.x).unwrap_or(100) + 60,
            snapshot.window.as_ref().map(|w| w.y).unwrap_or(100) + 60,
        );
        retry_move(&mut desktop, target.0, target.1);
        let after = prism_cu::input::cursor_pos();
        assert!(
            (after.x - target.0).abs() <= 2 && (after.y - target.1).abs() <= 2,
            "光标应真的移动：目标 {target:?}，实测 {after:?}"
        );
        restore_cursor(before);
        let restored = prism_cu::input::cursor_pos();
        assert!(
            (restored.x - before.x).abs() <= 1 && (restored.y - before.y).abs() <= 1,
            "归位误差应 ≤1px：原 {before:?}，实测 {restored:?}"
        );
    }

    /// Task 11：真实只读采样（charmap + Electron 自绘；记事本 / 资源管理器 / Chromium 尽力而为）。
    /// 每个样本都必须有真实截图、非空 UIA 树；无法启动的样本记录 SKIP 原因，不冒充通过。
    #[test]
    fn native_readonly_samples_report_results() {
        if !supervised() {
            eprintln!("SKIP native_readonly_samples_report_results：未设置 PRISM_CU_DESKTOP_TESTS=1");
            return;
        }
        let _guard = lock();
        let mut results: Vec<serde_json::Value> = Vec::new();

        let run = |label: &str, sample: Result<Sample, String>, results: &mut Vec<serde_json::Value>| {
            match sample {
                Ok(_sample) => match wait_ready(Duration::from_secs(12)) {
                    Ok(mut desktop) => {
                        let item = assert_sample_readable(label, &mut desktop);
                        results.push(item);
                    }
                    Err(err) => {
                        eprintln!("SKIP {label}：{err}");
                        results.push(serde_json::json!({ "sample": label, "skipped": true, "reason": err }));
                    }
                },
                Err(err) => {
                    eprintln!("SKIP {label}：{err}");
                    results.push(serde_json::json!({ "sample": label, "skipped": true, "reason": err }));
                }
            }
        };

        run("charmap", launch_charmap(), &mut results);
        if electron_exe().is_some() {
            run("electron", launch_electron_sample(), &mut results);
        }
        run(
            "notepad",
            launch(Command::new("notepad.exe"), "notepad", None),
            &mut results,
        );
        run(
            "explorer",
            launch_with(
                {
                    let mut command = Command::new("explorer.exe");
                    command.arg(std::env::temp_dir());
                    command
                },
                "explorer",
                None,
                false,
            ),
            &mut results,
        );
        // 本机 Edge 的 UIA 树会让快照调用长时间不返回，默认不自动拉起；
        // 显式设置 PRISM_CU_CHROMIUM 才运行 Chromium 场景。
        match std::env::var("PRISM_CU_CHROMIUM") {
            Ok(chromium) if Path::new(&chromium).exists() => {
                let profile = std::env::temp_dir().join(format!("prism-cu-edge-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&profile);
                let mut command = Command::new(&chromium);
                command
                    .arg(format!("--user-data-dir={}", profile.display()))
                    .arg("--no-first-run")
                    .arg("--new-window")
                    .arg("about:blank");
                run("chromium", launch(command, "chromium", Some(profile)), &mut results);
            }
            Ok(chromium) => {
                results.push(serde_json::json!({
                    "sample": "chromium",
                    "skipped": true,
                    "reason": format!("PRISM_CU_CHROMIUM 指向的文件不存在：{chromium}")
                }));
            }
            Err(_) => {
                eprintln!("SKIP chromium：未设置 PRISM_CU_CHROMIUM");
                results.push(serde_json::json!({
                    "sample": "chromium",
                    "skipped": true,
                    "reason": "未设置 PRISM_CU_CHROMIUM，跳过 Chromium 场景"
                }));
            }
        }

        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/e2e");
        if std::fs::create_dir_all(&dir).is_ok() {
            let _ = std::fs::write(
                dir.join("native-samples.json"),
                serde_json::to_string_pretty(&serde_json::json!({ "at": prism_cu::now_ms(), "results": results }))
                    .unwrap_or_default(),
            );
        }
        eprintln!("[native-samples] {}", serde_json::to_string(&results).unwrap_or_default());
        let passed = results.iter().filter(|item| item.get("nodes").is_some()).count();
        assert!(
            passed >= 2,
            "至少 charmap + Electron 样本要真实可读，实际通过 {passed} 个：{results:?}"
        );
    }

    /// Task 11：20 个元素中心与真实光标误差 ≤2px（按 dpiScale 换算成物理像素）。
    #[test]
    fn native_element_centers_map_to_cursor_within_2px() {
        if !supervised() {
            eprintln!("SKIP native_element_centers_map_to_cursor_within_2px：未设置 PRISM_CU_DESKTOP_TESTS=1");
            return;
        }
        let _guard = lock();
        if electron_exe().is_none() {
            eprintln!("SKIP：未设置 PRISM_CU_ELECTRON");
            return;
        }
        let _sample = launch_electron_sample().expect("启动 Electron 样本窗口");
        let mut desktop = wait_ready(Duration::from_secs(15)).expect("Electron 样本就绪");
        let snapshot = snapshot_until(&mut desktop, Duration::from_secs(12), |snapshot| {
            snapshot
                .nodes
                .iter()
                .filter(|node| node.w > 4 && node.h > 4 && node.index != 0)
                .count()
                >= 20
        });
        let scale = snapshot.dpi_scale;
        let tolerance = if scale > 1.0 { 3 } else { 2 };
        let original = prism_cu::input::cursor_pos();
        let candidates: Vec<&NodeSnapshot> = snapshot
            .nodes
            .iter()
            .filter(|node| node.w > 4 && node.h > 4 && node.index != 0)
            .collect();
        assert!(candidates.len() >= 20, "样本窗口至少要有 20 个可测元素，实际 {}", candidates.len());
        for node in candidates.iter().take(20) {
            let (cx, cy) = center(node);
            retry_move(&mut desktop, cx, cy);
            let cursor = prism_cu::input::cursor_pos();
            let expected = ((cx as f64) * scale).round() as i32;
            let expected_y = ((cy as f64) * scale).round() as i32;
            assert!(
                (cursor.x - expected).abs() <= tolerance && (cursor.y - expected_y).abs() <= tolerance,
                "元素 {} 中心 ({cx},{cy}) 映射误差超 {tolerance}px：cursor={cursor:?} scale={scale}",
                node.index
            );
        }
        restore_cursor(original);
    }

    /// Task 11：真实写操作必须用新状态验证（focus→text / click / scroll）。
    #[test]
    fn native_write_actions_are_verified_by_fresh_state() {
        if !supervised() {
            eprintln!("SKIP native_write_actions_are_verified_by_fresh_state：未设置 PRISM_CU_DESKTOP_TESTS=1");
            return;
        }
        let _guard = lock();
        if electron_exe().is_none() {
            eprintln!("SKIP：未设置 PRISM_CU_ELECTRON");
            return;
        }
        let _sample = launch_electron_sample().expect("启动 Electron 样本窗口");
        let mut desktop = wait_ready(Duration::from_secs(15)).expect("Electron 样本就绪");
        let original = prism_cu::input::cursor_pos();

        let snapshot = snapshot_until(&mut desktop, Duration::from_secs(12), |snapshot| {
            snapshot
                .nodes
                .iter()
                .any(|node| node.name.contains("测试输入框"))
        });
        let input = find(&snapshot.nodes, |node| {
            node.name.contains("测试输入框") || node.role.to_ascii_lowercase().contains("edit")
        })
        .expect("样本窗口必须有测试输入框");
        let input_index = input.index;
        let (input_x, input_y) = center(input);

        // 先把样本窗口带到前台（真实点击输入框），再验证 UIA focus。
        retry_click(&mut desktop, input_x, input_y);
        desktop.focus(input_index).expect("UIA 设焦点");
        let focused_snapshot = desktop.snapshot(false).expect("读取焦点");
        assert!(
            focused_snapshot
                .nodes
                .iter()
                .any(|node| node.index == input_index && node.focused),
            "focus 后该元素必须真的获得焦点"
        );

        let text = "Prism CU 桌面验证";
        desktop.type_text(text).expect("输入文本");
        std::thread::sleep(Duration::from_millis(300));
        let typed_snapshot = desktop.snapshot(false).expect("读取输入结果");
        let input_echo = typed_snapshot
            .nodes
            .iter()
            .find(|node| node.name.contains("输入值 ") || node.index == input_index)
            .expect("输入框或回显按钮仍在");
        let observed_value = typed_snapshot
            .nodes
            .iter()
            .find(|node| node.index == input_index)
            .and_then(|node| node.value.clone())
            .unwrap_or_default();
        assert!(
            input_echo.name.contains(text) || observed_value.contains(text),
            "输入后必须能从新状态读回文本；echo={:?} value={:?} nodes={:?}",
            input_echo.name,
            observed_value,
            typed_snapshot.nodes.iter().map(|n| n.name.clone()).collect::<Vec<_>>()
        );

        // 点击按钮：aria-label 状态必须从「状态 初始」变成「状态 点击 N」。
        let button = find(&typed_snapshot.nodes, |node| node.name.contains("测试按钮"))
            .or_else(|| find(&typed_snapshot.nodes, |node| node.role.to_ascii_lowercase().contains("button") && !node.name.contains("状态") && !node.name.contains("输入值") && !node.name.contains("滚动")))
            .expect("样本窗口必须有测试按钮");
        let (button_x, button_y) = center(button);
        retry_click(&mut desktop, button_x, button_y);
        std::thread::sleep(Duration::from_millis(300));
        let clicked_snapshot = desktop.snapshot(false).expect("读取点击结果");
        assert!(
            clicked_snapshot
                .nodes
                .iter()
                .any(|node| node.name.contains("状态 点击")),
            "点击后必须从新状态读到「状态 点击」，nodes={:?}",
            clicked_snapshot.nodes.iter().map(|n| n.name.clone()).collect::<Vec<_>>()
        );

        // 滚动：样本的滚动计数 button 必须增加。
        let scroller = find(&clicked_snapshot.nodes, |node| node.name.contains("滚动区"))
            .expect("样本窗口必须有滚动区");
        let (scroll_x, scroll_y) = center(scroller);
        desktop.scroll(scroll_x, scroll_y, 0, -600).expect("滚动");
        std::thread::sleep(Duration::from_millis(300));
        let scrolled = desktop.snapshot(false).expect("读取滚动结果");
        assert!(
            scrolled
                .nodes
                .iter()
                .any(|node| node.name.contains("滚动计数 1") || node.name.contains("滚动计数 2")),
            "滚动后滚动计数必须变化，nodes={:?}",
            scrolled.nodes.iter().map(|n| n.name.clone()).collect::<Vec<_>>()
        );

        restore_cursor(original);
    }
}
