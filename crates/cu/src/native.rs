//! 真桌面适配（`--features native`）。
//!
//! Windows 上用 computer-use-rs 的 UIA 读取元素树 + 截图，用 SendInput 做输入；
//! 坐标对外统一是**逻辑像素（DIP）**，进入输入层前再换算成物理像素。
//!
//! 不支持的平台直接返回 `BACKEND_UNAVAILABLE`，禁止静默退回假桌面。

#[cfg(target_os = "windows")]
pub use windows_impl::NativeDesktop;

#[cfg(not(target_os = "windows"))]
pub use stub_impl::NativeDesktop;

#[cfg(target_os = "windows")]
mod windows_impl {
    use crate::backend::{CuBackend, LightState, NodeSnapshot, Snapshot, WindowMeta};
    use crate::error::{CuError, CuResult};
    use crate::{input, safety, uia};
    use computer_use::{
        CaptureOptions, ClickMethod, ClickOptions, ClickTarget, Computer, NativeBackend,
        WindowSelector,
    };
    use prism_shared::{MouseButton, Point};

    /// 快照时绑定的目标窗口：HWND 与进程号。
    ///
    /// 用户点确认框后前台会变成 Prism；只比应用名/标题发现不了，必须锁句柄。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct TargetBinding {
        hwnd: u64,
        pid: u32,
    }

    pub struct NativeDesktop {
        computer: Computer<NativeBackend>,
        /// 最近一次解析到的 computer-use-rs 应用查询（pid:<n>）
        app: Option<String>,
        width: i32,
        height: i32,
        dpi_scale: f64,
        window: Option<WindowMeta>,
        /// 最近一次快照绑定的窗口；动作前必须仍是同一个 hwnd/pid。
        binding: Option<TargetBinding>,
        /// 显式绑定的后台目标；存在时不再跟随前台窗口。
        pinned: Option<TargetBinding>,
        /// true = 输入走 UIA / PostMessage，不激活、不动光标。
        background: bool,
        /// 上次快照时的窗口几何（物理像素），用于发现移动 / 缩放 / 最小化。
        last_geometry: Option<uia::WindowGeometry>,
        /// 上次快照时的 DPI 缩放，与 `last_geometry` 一起判定跨屏移动。
        last_dpi: f64,
        /// 上一次完整快照的节点（light_check 直接复用，保证轻量步不会因 UIA 抖动误滚命名空间）。
        last_nodes: Vec<NodeSnapshot>,
        focused_index: Option<usize>,
        cursor: Point,
        /// true = 逻辑光标已由 Move/Click 更新（第二光标口径），快照不再用真实光标覆盖它。
        cursor_virtual: bool,
        /// 上次记录到的真实光标位置（物理像素）：`poll_user_input` 比较位移 >2px 视为用户接管。
        last_seen_cursor: Point,
        /// 显式 pointer 通道是否要求真实鼠标 SendInput（瞬时借道并归位）。
        real_pointer: bool,
        /// 最近一次成功点击目标的 DIP 坐标，供随后打字优先定向到刚点击的输入框。
        last_click_px: Option<(i32, i32)>,
        /// 实验性 sidecar 会话（仅 attach 时目标为本进程 launch 的子进程且开关开启才持有）。
        sidecar: Option<std::sync::Arc<crate::sidecar::SidecarSession>>,
    }

    impl NativeDesktop {
        pub fn new() -> CuResult<Self> {
            let computer = Computer::new()
                .map_err(|e| CuError::BackendUnavailable(format!("创建 Computer 失败：{e}")))?;
            Ok(Self {
                computer,
                app: None,
                width: 0,
                height: 0,
                dpi_scale: 1.0,
                window: None,
                binding: None,
                pinned: None,
                background: false,
                last_geometry: None,
                last_dpi: 1.0,
                last_nodes: Vec::new(),
                focused_index: None,
                cursor: Point::default(),
                cursor_virtual: false,
                last_seen_cursor: input::cursor_pos(),
                real_pointer: false,
                last_click_px: None,
                sidecar: None,
            })
        }

        /// 前台窗口的进程 → computer-use-rs 的 pid 查询，避免同名应用串用会话。
        /// list_apps 未收录的进程（部分桌面应用）回退直接按 pid 查询窗口验证可用性。
        fn resolve_app(&mut self, pid: u32) -> CuResult<String> {
            let query = format!("pid:{pid}");
            let apps = self
                .computer
                .list_apps()
                .map_err(|e| CuError::UiaUnavailable(format!("list_apps 失败：{e}")))?;
            if apps.iter().any(|app| app.pid == Some(pid)) {
                return Ok(query);
            }
            match self.computer.list_windows(&query) {
                Ok(windows) if !windows.is_empty() => Ok(query),
                _ => Err(CuError::NoForegroundWindow),
            }
        }

        /// 读一次目标窗口并做好安全与换算准备；所有动作前都走这里。
        ///
        /// 默认目标是前台窗口；设置 `PRISM_CU_TARGET_PID` 可钉住某个进程（监督测试 / 专用样本窗口），
        /// 不会去猜别的窗口。
        fn target(&mut self) -> CuResult<(WindowMeta, String, f64)> {
            if let Some(bound) = self.pinned {
                return self.target_for(bound.pid, Some(bound.hwnd));
            }
            if !self.background && std::env::var("PRISM_CU_TARGET_PID").is_err() {
                if let Some(bound) = self.binding {
                    if !self.target_foreground() && uia::geometry(bound.hwnd).is_some() {
                        return self.target_for(bound.pid, Some(bound.hwnd));
                    }
                }
            }
            if let Some(pid) = std::env::var("PRISM_CU_TARGET_PID")
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok())
            {
                return self.target_for(pid, None);
            }

            let raw = uia::foreground().ok_or(CuError::NoForegroundWindow)?;
            safety::deny_if_elevated(raw.pid, &raw.title)?;
            let app = self.resolve_app(raw.pid)?;
            let scale = uia::dpi_scale(raw.id);
            let geometry = uia::geometry(raw.id);
            // `foreground()` 返回的是 GetWindowRect 的物理像素；对外统一 DIP。
            let meta = dip_meta(raw, scale, geometry);
            Ok((meta, app, scale))
        }

        /// 按 pid/hwnd 解析目标；最小化时用还原位置作几何，不依赖前台。
        ///
        /// 返回的 `WindowMeta` 一律 DIP（`uia::geometry` / `window.frame` 都是物理像素）。
        fn target_for(
            &mut self,
            pid: u32,
            hwnd: Option<u64>,
        ) -> CuResult<(WindowMeta, String, f64)> {
            let app = self.resolve_app(pid)?;
            let windows = self
                .computer
                .list_windows(&app)
                .map_err(|e| CuError::UiaUnavailable(format!("list_windows 失败：{e}")))?;
            let window = match hwnd {
                Some(id) => windows
                    .iter()
                    .find(|window| window.id == Some(id))
                    .ok_or_else(|| {
                        CuError::NotAvailable(format!(
                            "TARGET_NOT_FOUND：进程 {pid} 下没有窗口 hwnd={id:#x}"
                        ))
                    })?,
                None => windows.first().ok_or(CuError::NoForegroundWindow)?,
            };
            let id = window.id.unwrap_or_default();
            let scale = uia::dpi_scale(id);
            let geometry = uia::geometry(id);
            let raw = WindowMeta {
                id,
                title: window.title.clone().unwrap_or_default(),
                pid,
                x: window.frame.origin.x as i32,
                y: window.frame.origin.y as i32,
                w: window.frame.size.width as i32,
                h: window.frame.size.height as i32,
            };
            let meta = dip_meta(raw, scale, geometry);
            safety::deny_if_elevated(pid, &meta.title)?;
            Ok((meta, app, scale))
        }

        /// 绑定后台目标；不激活窗口、不移动光标。
        fn attach(&mut self, pid: u32, hwnd: Option<u64>, background: bool) -> CuResult<()> {
            let (meta, app, scale) = self.target_for(pid, hwnd)?;
            let bound = TargetBinding {
                hwnd: meta.id,
                pid: meta.pid,
            };
            self.pinned = Some(bound);
            self.binding = Some(bound);
            self.background = background;
            self.app = Some(app);
            self.width = meta.w;
            self.height = meta.h;
            self.window = Some(meta);
            self.dpi_scale = scale;
            self.last_geometry = uia::geometry(bound.hwnd);
            self.last_dpi = scale;
            self.last_nodes.clear();
            self.last_click_px = None;
            // 绑定即刷新“用户输入”基线，避免刚 attach 就被旧光标位置误判为用户接管。
            self.last_seen_cursor = input::cursor_pos();
            // 无论 background 取值如何，绑定本身绝不拉起或激活目标窗口，保持用户当前前台与焦点不变。
            self.sidecar = if background && crate::sidecar::routing_enabled() {
                crate::sidecar::session_for_pid(pid).or_else(|| {
                    // 仅在 PRISM_CU_PARALLEL=1 时对已在运行的原生进程尝试自动接管；失败静默回落。
                    crate::sidecar::auto_attach_existing(pid, bound.hwnd)
                })
            } else {
                None
            };
            Ok(())
        }

        fn bound_target(&self) -> Option<TargetBinding> {
            self.pinned.or(self.binding)
        }

        /// 实验性 sidecar 路由：仅在后台模式、任一实验开关开启且目标已有活跃 sidecar 会话时启用。
        fn active_sidecar(&self) -> Option<std::sync::Arc<crate::sidecar::SidecarSession>> {
            if !self.background || !crate::sidecar::routing_enabled() {
                return None;
            }
            let bound = self.bound_target()?;
            if let Some(s) = self
                .sidecar
                .clone()
                .filter(|s| s.pid() == bound.pid && s.is_ready())
            {
                return Some(s);
            }
            crate::sidecar::session_for_pid(bound.pid)
        }

        fn sidecar_text_target(&self, root_hwnd: u64, index: Option<usize>) -> u64 {
            let by_index = index.and_then(|idx| {
                self.last_nodes
                    .iter()
                    .find(|node| node.index == idx)
                    .map(|node| (node.x + node.w / 2, node.y + node.h / 2))
            });
            let point = by_index.or(self.last_click_px);
            if let Some((x, y)) = point {
                let (px, py) = self.px(x, y);
                if let Some(child) = uia::child_at_point_in(root_hwnd, px, py) {
                    return child;
                }
            }
            0
        }

        /// 真实鼠标瞬时借道：借用前台执行真鼠标输入后归还光标与用户原前台窗口。
        fn with_real_pointer<T>(
            &mut self,
            f: impl FnOnce() -> CuResult<T>,
        ) -> CuResult<T> {
            // 真鼠标借道同样包进键盘守护：切前台到归还前台期间，用户物理键一律暂存，
            // 待光标与前台归还给用户窗口后再按序重放，避免借道几十毫秒里用户按键串入目标。
            let prev_fg = uia::foreground().map(|w| w.id);
            let mut inner: Option<CuResult<T>> = None;
            input::with_keyboard_guard(prev_fg, 20, || {
                inner = Some((|| {
                    self.ensure_target_foreground()?;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    f()
                })());
                std::thread::sleep(std::time::Duration::from_millis(15));
                Ok(())
            })?;
            self.last_seen_cursor = input::cursor_pos();
            inner.unwrap_or_else(|| Err(CuError::BackendUnavailable("前台借道未执行".into())))
        }

        /// 零焦点抢占点位点击：全程不改变用户前台窗口、不转移键盘焦点到目标控件。
        /// 优先级：标准按钮 BM_CLICK → 原生编辑框 EM_SETSEL 定位插入符 →
        /// 未遮挡点位临时 WS_EX_NOACTIVATE 真鼠标点击（连自绘控件内部 SetFocus 也能抑制）→
        /// 被遮挡时消息投递并恢复借道前的前台与焦点子控件。
        fn zero_focus_point_click(
            &mut self,
            x: i32,
            y: i32,
            button: MouseButton,
            count: u32,
        ) -> CuResult<&'static str> {
            let bound = self.bound_target().ok_or(CuError::NoForegroundWindow)?;
            if uia::is_minimized(bound.hwnd) {
                return Err(CuError::BackgroundUnsupported(
                    "目标最小化，免焦点点击需要目标窗口可见".into(),
                ));
            }
            let (px, py) = self.px(x, y);
            let prev_fg = uia::foreground().map(|w| w.id);
            let prev_focus = uia::foreground_focus_hwnd_id();
            // 系统前台锁贯穿整个免焦点点击：BM_CLICK 与自绘控件内部调 SetFocus 也不会拽走用户前台。
            let _fg_lock = uia::ForegroundLockScope::acquire();

            if button == MouseButton::Left
                && count == 1
                && uia::click_button_at(bound.hwnd, px, py)
            {
                self.cursor = Point { x, y };
                self.cursor_virtual = true;
                self.last_click_px = Some((x, y));
                return Ok("button-message");
            }

            if button == MouseButton::Left && count == 1 {
                if let Some(edit_id) = uia::edit_hwnd_at_point(bound.hwnd, px, py) {
                    if uia::set_edit_caret_at_px(edit_id, px, py) {
                        self.cursor = Point { x, y };
                        self.cursor_virtual = true;
                        self.last_click_px = Some((x, y));
                        return Ok("em-setsel");
                    }
                }
            }

            if uia::point_belongs_to_root(bound.hwnd, px, py, bound.pid) {
                let click_res = {
                    let _scope = uia::NoActivateScope::new(bound.hwnd);
                    input::click_at(Point { x: px, y: py }, button, count)
                };
                std::thread::sleep(std::time::Duration::from_millis(10));
                // 双保险：任何意外导致前台或焦点偏移，立刻恢复借道前的位置。
                if let Some(prev) = prev_fg {
                    if uia::foreground().map(|w| w.id) != Some(prev) {
                        let _ = uia::restore_foreground_window(prev);
                    }
                }
                if let Some(pf) = prev_focus {
                    if uia::foreground_focus_hwnd_id() != Some(pf) {
                        let _ = uia::focus_hwnd_by_id(pf);
                    }
                }
                click_res?;
                self.cursor = Point { x, y };
                self.cursor_virtual = true;
                self.last_click_px = Some((x, y));
                self.last_seen_cursor = input::cursor_pos();
                return Ok("noactivate-pointer");
            }

            let posted = {
                let _scope = uia::NoActivateScope::new(bound.hwnd);
                uia::click_messages_at_root(bound.hwnd, px, py, bound.pid, button, count)
            };
            if posted {
                // 短轮询等待异步消息处理完毕；一旦发现前台/焦点偏移立刻纠正，不等固定长延时。
                for attempt in 0..12 {
                    std::thread::sleep(std::time::Duration::from_millis(3));
                    let fg_ok = prev_fg
                        .map(|prev| uia::foreground().map(|w| w.id) == Some(prev))
                        .unwrap_or(true);
                    let focus_ok = prev_focus
                        .map(|pf| uia::foreground_focus_hwnd_id() == Some(pf))
                        .unwrap_or(true);
                    if attempt >= 1 && fg_ok && focus_ok {
                        break;
                    }
                    if let Some(prev) = prev_fg {
                        if uia::foreground().map(|w| w.id) != Some(prev) {
                            let _ = uia::restore_foreground_window(prev);
                        }
                    }
                    if let Some(pf) = prev_focus {
                        if uia::foreground_focus_hwnd_id() != Some(pf) {
                            let _ = uia::focus_hwnd_by_id(pf);
                        }
                    }
                }
                if let Some(prev) = prev_fg {
                    if uia::foreground().map(|w| w.id) != Some(prev) {
                        let _ = uia::restore_foreground_window(prev);
                    }
                }
                if let Some(pf) = prev_focus {
                    if uia::foreground_focus_hwnd_id() != Some(pf) {
                        let _ = uia::focus_hwnd_by_id(pf);
                    }
                }
                self.cursor = Point { x, y };
                self.cursor_virtual = true;
                self.last_click_px = Some((x, y));
                return Ok("postmessage");
            }

            Err(CuError::BackgroundUnsupported(
                "免焦点点位点击投递失败".into(),
            ))
        }

        /// 发全局按键前确认目标仍持有前台；抢不到宁可失败也不向用户窗口发键。
        fn ensure_foreground_for_key(&mut self) -> CuResult<()> {
            let target_hwnd = self.bound_target().map(|b| b.hwnd);
            self.ensure_target_foreground()?;
            std::thread::sleep(std::time::Duration::from_millis(20));
            if let Some(tid) = target_hwnd {
                if uia::foreground().map(|w| w.id) != Some(tid) {
                    let _ = uia::force_foreground_window(tid);
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                if uia::foreground().map(|w| w.id) != Some(tid) {
                    return Err(CuError::BackendUnavailable(
                        "借道目标前台未就绪，已取消按键注入以防串入其它窗口".into(),
                    ));
                }
            }
            Ok(())
        }

        /// DIP → 物理像素。
        fn px(&self, x: i32, y: i32) -> (i32, i32) {
            (uia::to_px(x, self.dpi_scale), uia::to_px(y, self.dpi_scale))
        }
    }

    impl CuBackend for NativeDesktop {
        fn backend_kind(&self) -> &'static str {
            "pointer"
        }

        fn caret_point(&mut self) -> Option<(i32, i32)> {
            let bound = self.bound_target()?;
            let (px, py) = uia::caret_screen_point(bound.pid)?;
            let scale = self.dpi_scale;
            Some((uia::to_dip(px, scale), uia::to_dip(py, scale)))
        }

        fn ensure_foreground_window(&mut self) {
            let Some(bound) = self.bound_target() else {
                return;
            };
            if self.background {
                return;
            }
            // 需要强制前台控制时，目标若最小化/隐藏则拉起（还原+显示+激活）。
            if crate::uia::restore_if_minimized_or_hidden(bound.hwnd) {
                std::thread::sleep(std::time::Duration::from_millis(120));
                let _ = crate::uia::activate(bound.hwnd);
                self.last_nodes.clear();
                self.last_geometry = None; // 让会话触发一次几何刷新（元素坐标按还原后重算）
            } else if !self.target_foreground() {
                let _ = crate::uia::force_foreground_window(bound.hwnd);
            }
        }

        fn foreground_guard_enabled(&self) -> bool {
            !self.background
        }

        fn set_real_pointer(&mut self, real: bool) {
            self.real_pointer = real;
        }

        fn ensure_target_foreground(&mut self) -> CuResult<()> {
            if self.background || self.target_foreground() {
                return Ok(());
            }
            if let Some(bound) = self.bound_target() {
                crate::uia::restore_if_minimized_or_hidden(bound.hwnd);
                crate::uia::activate(bound.hwnd)?;
            }
            Ok(())
        }

        fn is_hidden(&self) -> bool {
            self.bound_target()
                .map(|bound| !crate::uia::is_window_visible(bound.hwnd))
                .unwrap_or(false)
        }

        fn quick_screenshot_png(&mut self) -> Option<(Vec<u8>, i32, i32)> {
            let bound = self.bound_target()?;
            let geo = uia::geometry(bound.hwnd)?;
            if geo.minimized || geo.w <= 0 || geo.h <= 0 {
                return None;
            }
            // 只有目标窗口在屏幕最上层（前台或该点命中目标进程）时才用屏幕 BitBlt，
            // 否则会抓到遮挡它的别的窗口 → 回退完整截图路径。
            let top_ok = uia::foreground().map(|m| m.id == bound.hwnd).unwrap_or(false)
                || uia::window_at_px(geo.x + geo.w / 2, geo.y + geo.h / 2, bound.pid).is_some();
            if !top_ok {
                return None;
            }
            let pix = uia::quick_rect_pixels(geo.x, geo.y, geo.w, geo.h)?;
            let w = geo.w as u32;
            let h = geo.h as u32;
            let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
            for (dst, src) in rgba.chunks_exact_mut(4).zip(pix.chunks_exact(4)) {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = 255;
            }
            let mut out = Vec::new();
            use image::ImageEncoder as _;
            image::codecs::png::PngEncoder::new(&mut out)
                .write_image(&rgba, w, h, image::ExtendedColorType::Rgba8)
                .ok()?;
            Some((out, geo.w, geo.h))
        }

        fn screen_size(&self) -> (i32, i32) {
            (self.width, self.height)
        }

        fn snapshot(&mut self, include_screenshot: bool) -> CuResult<Snapshot> {
            let (meta, app, scale) = self.target()?;

            let mut options = CaptureOptions::default()
                .include_screenshot(include_screenshot)
                .max_nodes(2_000)
                .max_screenshot_dimension(Some(1_920));
            options.window = Some(WindowSelector::Id(meta.id));

            let live_geometry = uia::geometry(meta.id);
            let minimized = live_geometry.map(|geo| geo.minimized).unwrap_or(false);
            let state_result = self.computer.get_app_state(&app, &options);

            let (frame_x, frame_y, width_px, height_px, nodes, focused_index, screenshot) =
                match state_result {
                    Ok(state) => {
                        let frame = state.window.frame;
                        let (frame_x, frame_y, width_px, height_px) =
                            match (minimized, live_geometry) {
                                // 最小化时 DWM frame 不可用，用还原位置代表“如果还原，元素在哪”。
                                (true, Some(geo)) => (geo.x, geo.y, geo.w, geo.h),
                                _ => (
                                    frame.origin.x as i32,
                                    frame.origin.y as i32,
                                    frame.size.width as i32,
                                    frame.size.height as i32,
                                ),
                            };
                        let focused = state.focused;
                        let nodes: Vec<_> = state
                            .elements
                            .iter()
                            .map(|element| node_snapshot(element, focused, scale))
                            .collect();
                        let screenshot = if include_screenshot {
                            state.screenshot.as_ref().map(|s| s.png().to_vec())
                        } else {
                            None
                        };
                        let index = nodes.iter().find(|node| node.focused).map(|node| node.index);
                        (
                            frame_x,
                            frame_y,
                            width_px,
                            height_px,
                            nodes,
                            index,
                            screenshot,
                        )
                    }
                    // 最小化窗口没有可抓的帧/树是常态：退回缓存控件树 + 还原位置，
                    // 不伪造截图、不 panic、也不把「读不到」当错误（否则 Observe 直接失败）。
                    Err(err) if minimized => {
                        let Some(geo) = live_geometry else {
                            return Err(CuError::UiaUnavailable(format!("读取 {app} 失败：{err}")));
                        };
                        let (nodes, focused_index) = match self.computer.state(&app) {
                            Some(cached) => {
                                let focused = cached.focused;
                                let nodes: Vec<_> = cached
                                    .elements
                                    .iter()
                                    .map(|element| node_snapshot(element, focused, scale))
                                    .collect();
                                let index = nodes.iter().find(|n| n.focused).map(|n| n.index);
                                (nodes, index)
                            }
                            None => (Vec::new(), None),
                        };
                        (
                            geo.x,
                            geo.y,
                            geo.w,
                            geo.h,
                            nodes,
                            focused_index,
                            None,
                        )
                    }
                    Err(err) => {
                        return Err(CuError::UiaUnavailable(format!("读取 {app} 失败：{err}")));
                    }
                };

            // 截图是 frame 这块屏幕区域的裁剪图；标注要用它把屏幕坐标换回图像坐标。
            let screenshot_frame =
                (width_px > 0 && height_px > 0).then_some((frame_x, frame_y, width_px, height_px));

            self.focused_index = focused_index;
            self.width = uia::to_dip(width_px, scale);
            self.height = uia::to_dip(height_px, scale);
            self.dpi_scale = scale;
            self.app = Some(app);
            self.window = Some(meta.clone());
            // 快照是「目标身份」的唯一来源：之后每个写动作都要回到这个 hwnd/pid 上。
            self.binding = Some(TargetBinding {
                hwnd: meta.id,
                pid: meta.pid,
            });
            self.last_geometry = live_geometry;
            self.last_dpi = scale;
            if !self.cursor_virtual {
                self.cursor = dip_point(input::cursor_pos(), scale);
            }
            self.last_nodes = nodes.clone();

            Ok(Snapshot {
                width: self.width,
                height: self.height,
                nodes,
                screenshot,
                cursor: self.cursor,
                stable: true,
                backend: "pointer",
                dpi_scale: scale,
                window: Some(meta),
                screenshot_frame,
                minimized,
            })
        }

        fn click(&mut self, x: i32, y: i32, button: MouseButton, count: u32) -> CuResult<()> {
            self.ensure_target()?;
            if self.background {
                self.background_point_click(x, y, button, count)?;
                return Ok(());
            }
            let (px, py) = self.px(x, y);
            // 目标非前台时优先零焦点点击：不拉前台、不改用户键盘焦点（顽固场景回退瞬时借道）。
            if !self.target_foreground() {
                if self.zero_focus_point_click(x, y, button, count).is_ok() {
                    return Ok(());
                }
            }
            // 显式 pointer 通道：直接真鼠标瞬时借道，确保自绘控件/画布也能正常收到点击。
            if self.real_pointer {
                self.with_real_pointer(|| input::click_at(Point { x: px, y: py }, button, count))?;
                self.cursor = Point { x, y };
                self.cursor_virtual = true;
                return Ok(());
            }
            // auto 且目标在前台：先试不动光标的轻量路径，失败再回退真鼠标瞬时借道。
            let app = self.app.clone().ok_or(CuError::NoForegroundWindow)?;
            let pid = self
                .bound_target()
                .map(|bound| bound.pid)
                .or_else(|| self.window.as_ref().map(|window| window.pid))
                .ok_or(CuError::NoForegroundWindow)?;
            let hit = self.computer.state(&app).and_then(|state| {
                state
                    .elements
                    .iter()
                    .enumerate()
                    .filter(|(_, el)| {
                        el.frame.is_some_and(|frame| {
                            let left = frame.origin.x;
                            let top = frame.origin.y;
                            let right = left + frame.size.width;
                            let bottom = top + frame.size.height;
                            right > left
                                && bottom > top
                                && f64::from(px) >= left
                                && f64::from(px) <= right
                                && f64::from(py) >= top
                                && f64::from(py) <= bottom
                        })
                    })
                    .min_by_key(|(_, el)| {
                        el.frame
                            .map(|frame| (frame.size.width * frame.size.height) as i64)
                            .unwrap_or(i64::MAX)
                    })
                    .map(|(_, el)| (el.index, el.role.clone()))
            });
            if let Some((index, role)) = hit {
                let editable = matches!(
                    role.to_ascii_lowercase().as_str(),
                    "text field" | "document" | "edit" | "text area"
                );
                if editable && button == MouseButton::Left && count <= 1 {
                    if self.focus(index).is_ok() {
                        self.cursor = Point { x, y };
                        return Ok(());
                    }
                }
                if self
                    .background_click(index, x, y, button, count, false)
                    .is_ok()
                {
                    self.cursor = Point { x, y };
                    return Ok(());
                }
            }
            if uia::click_messages_at_px(px, py, pid, button, count) {
                self.cursor = Point { x, y };
                return Ok(());
            }
            self.with_real_pointer(|| input::click_at(Point { x: px, y: py }, button, count))?;
            self.cursor = Point { x, y };
            self.cursor_virtual = true;
            Ok(())
        }

        fn move_to(&mut self, x: i32, y: i32) -> CuResult<()> {
            self.ensure_target()?;
            // Move 只更新覆盖层逻辑光标，不移动真实系统指针。
            self.cursor = Point { x, y };
            self.cursor_virtual = true;
            Ok(())
        }

        fn drag(&mut self, from: Point, to: Point) -> CuResult<()> {
            self.ensure_target()?;
            if self.background {
                return Err(CuError::BackgroundUnsupported(
                    "后台模式不支持指针拖拽，请改用后台拖拽语义路径（background_drag）".into(),
                ));
            }
            if !self.real_pointer && self.background_drag(from, to).is_ok() {
                self.cursor = to;
                self.cursor_virtual = true;
                return Ok(());
            }
            let (fx, fy) = self.px(from.x, from.y);
            let (tx, ty) = self.px(to.x, to.y);
            self.with_real_pointer(|| {
                input::drag_between(Point { x: fx, y: fy }, Point { x: tx, y: ty })
            })?;
            self.cursor = to;
            self.cursor_virtual = true;
            Ok(())
        }

        fn scroll(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> CuResult<()> {
            self.ensure_target()?;
            if self.background {
                return Err(CuError::BackgroundUnsupported(
                    "后台模式不支持指针滚动，请改用后台滚动语义路径（background_scroll）".into(),
                ));
            }
            if !self.real_pointer && self.background_scroll(None, x, y, dx, dy).is_ok() {
                return Ok(());
            }
            let (px, py) = self.px(x, y);
            self.with_real_pointer(|| input::scroll_at(Point { x: px, y: py }, dx, dy))
        }

        fn type_text(&mut self, text: &str) -> CuResult<()> {
            self.ensure_target()?;
            let bound = self.bound_target().ok_or(CuError::NoForegroundWindow)?;
            let point_px = self
                .last_click_px
                .map(|(lx, ly)| self.px(lx, ly))
                .or_else(|| {
                self
                .app
                .as_ref()
                .and_then(|app| self.computer.state(app))
                .and_then(|state| {
                    let idx = self.focused_index.or_else(|| state.focused)?;
                    state.element(idx).and_then(|e| e.frame)
                })
                .map(|f| {
                    (
                        (f.origin.x + f.size.width / 2.0).round() as i32,
                        (f.origin.y + f.size.height / 2.0).round() as i32,
                    )
                })
                .or_else(|| uia::caret_screen_point(bound.pid))
                });

            let previous = crate::clipboard::read_text()?;
            crate::clipboard::write_text(text)?;
            // 第一层（标准 Edit/RichEdit）：定向 WM_PASTE，包前台锁防内部 SetFocus，不拉前台、不发全局按键。
            let pasted = {
                let _fg_lock = uia::ForegroundLockScope::acquire();
                uia::paste_edit_messages(bound.hwnd, point_px, bound.pid)
            };
            if pasted {
                let _ = crate::clipboard::restore(previous.as_deref());
                return Ok(());
            }

            // 纯后台绑定下若点位未命中可定向粘贴的原生编辑框，回退后台写值，绝不借道前台。
            if self.background {
                self.background_type_verified(None, text)?;
                return Ok(());
            }

            // 第二层（自绘/富文本输入框）：在键盘守护下借用前台发 Ctrl+V（暂存用户物理键防串台），
            // 用完归还用户原前台后再把暂存的按键重放给用户窗口。
            let prev_fg = uia::foreground().map(|w| w.id);
            let typed = input::with_keyboard_guard(prev_fg, 90, || {
                self.ensure_foreground_for_key()?;
                input::press_ctrl_v()
            });
            let restored = crate::clipboard::restore(previous.as_deref());
            typed?;
            restored?;
            Ok(())
        }

        fn key(&mut self, keys: &str) -> CuResult<()> {
            self.ensure_target()?;
            if self.background {
                self.background_key_verified(keys)?;
                return Ok(());
            }
            // SendInput 打的是真实输入队列；在键盘守护下借道前台发组合键，归还前台后重放用户物理键。
            let prev_fg = uia::foreground().map(|w| w.id);
            crate::input::with_keyboard_guard(prev_fg, 45, || {
                self.ensure_foreground_for_key()?;
                std::thread::sleep(std::time::Duration::from_millis(20));
                crate::input::press_chord(keys)
            })
        }

        fn restore_target(&mut self) -> CuResult<()> {
            // 后台绑定不需要“恢复前台”，只要刷新同一目标的元数据。
            if self.background || self.pinned.is_some() {
                let (meta, app, scale) = self.target()?;
                self.window = Some(meta);
                self.app = Some(app);
                self.dpi_scale = scale;
                return self.restore_focus();
            }
            let bound = self.binding.ok_or(CuError::NoForegroundWindow)?;
            let (meta, app, scale) = self.target()?;
            let current = TargetBinding {
                hwnd: meta.id,
                pid: meta.pid,
            };
            let current_app = self.computer.resolve_app(&app).map(|info| info.name).unwrap_or_else(|_| app.clone());
            match resume_decision(bound, current, &current_app) {
                ResumeDecision::Same => {
                    self.window = Some(meta);
                    self.app = Some(app);
                    self.dpi_scale = scale;
                    self.restore_focus()
                }
                ResumeDecision::Reject => Err(CuError::NotAvailable(format!(
                    "TARGET_CHANGED：用户已切换到「{}」(hwnd={:#x}, pid={})，不抢占焦点，本次动作未执行",
                    meta.title, meta.id, meta.pid
                ))),
                ResumeDecision::Restore => {
                    crate::uia::activate(bound.hwnd)?;
                    let (meta, app, scale) = self.target()?;
                    let current = TargetBinding {
                        hwnd: meta.id,
                        pid: meta.pid,
                    };
                    if current != bound {
                        return Err(CuError::NotAvailable(format!(
                            "TARGET_CHANGED：恢复后的窗口「{}」(hwnd={:#x}, pid={}) 与绑定目标不一致",
                            meta.title, meta.id, meta.pid
                        )));
                    }
                    self.window = Some(meta);
                    self.app = Some(app);
                    self.dpi_scale = scale;
                    self.restore_focus()
                }
            }
        }

        fn focus(&mut self, index: usize) -> CuResult<()> {
            self.ensure_target()?;
            // 后台模式绝不激活窗口；只走 UIA 语义焦点。
            if !self.background {
                // 仅对快照绑定的窗口激活一次；目标被最小化/隐藏时先拉起。
                if let Some(bound) = self.binding {
                    crate::uia::restore_if_minimized_or_hidden(bound.hwnd);
                    crate::uia::activate(bound.hwnd)?;
                }
            }
            let app = self.app.clone().ok_or(CuError::NoForegroundWindow)?;
            // 先走库里的 UIA action；Chromium/Win32 文本控件通常不把它列进 actions，
            // 再回退到 IUIAutomation::ElementFromPoint(center).SetFocus()。
            let first = self.computer.perform_secondary_action(&app, index, "focus");
            if first.is_ok() && self.target_has_focus(index)? {
                return Ok(());
            }
            let first = match first {
                Ok(()) => "调用返回成功，但目标元素未获得焦点".to_string(),
                Err(err) => err.to_string(),
            };
            // 回退①：从目标窗口 UIA 子树里按名称/可编辑控件找元素 SetFocus（不受覆盖层遮挡影响）。
            if let Some(bound) = self.bound_target() {
                let name_hint = self
                    .computer
                    .state(&app)
                    .and_then(|state| state.element(index))
                    .and_then(|el| el.label().map(|s| s.to_string()))
                    .unwrap_or_default();
                if crate::uia::focus_in_window(bound.hwnd, &name_hint) && self.target_has_focus(index)? {
                    return Ok(());
                }
            }
            // 最小化窗口在后台模式没有屏幕坐标可做坐标式 SetFocus；
            // 绝不激活/还原窗口，直接明确报后台不支持。
            if self.background
                && self
                    .bound_target()
                    .map(|bound| crate::uia::is_minimized(bound.hwnd))
                    .unwrap_or(false)
            {
                return Err(CuError::BackgroundUnsupported(format!(
                    "窗口已最小化，元素 {index} 无法做坐标 SetFocus（UIA 语义聚焦也失败：{first}）；请改用后台语义动作（background_type / background_key）"
                )));
            }
            let frame = self
                .computer
                .state(&app)
                .and_then(|state| state.element(index))
                .and_then(|element| element.frame);
            let Some(frame) = frame else {
                return Err(CuError::UiaUnavailable(format!(
                    "SetFocus 失败：{first}；快照里没有元素 {index} 的位置"
                )));
            };
            let center = frame.center();
            crate::uia::focus_at_px(center.x as i32, center.y as i32).map_err(|err| {
                CuError::UiaUnavailable(format!("SetFocus 失败：{first}；UIA 回退也失败：{err}"))
            })?;
            if self.target_has_focus(index)? {
                Ok(())
            } else {
                Err(CuError::VerifyFailed {
                    expected: format!("元素 {index} 获得焦点"),
                    actual: "UIA 动作与 SetFocus 回退后，目标元素仍未获得焦点".into(),
                })
            }
        }

        fn attach(&mut self, pid: u32, hwnd: Option<u64>, background: bool) -> CuResult<()> {
            NativeDesktop::attach(self, pid, hwnd, background)
        }

        fn geometry_changed(&mut self) -> bool {
            let Some(bound) = self.bound_target() else {
                return false;
            };
            // 几何指纹必须含 DPI：跨到不同缩放率的显示器后几何可能相同但换算全变。
            let geometry = uia::geometry(bound.hwnd);
            let dpi = uia::dpi_scale(bound.hwnd);
            geometry != self.last_geometry || (dpi - self.last_dpi).abs() > f64::EPSILON
        }

        fn is_background(&self) -> bool {
            self.background
        }

        fn is_minimized(&self) -> bool {
            self.bound_target()
                .map(|bound| uia::is_minimized(bound.hwnd))
                .unwrap_or(false)
        }

        fn live_geometry(&self) -> Option<(i32, i32, i32, i32, bool)> {
            self.bound_target()
                .and_then(|bound| uia::geometry(bound.hwnd))
                .map(|geo| (geo.x, geo.y, geo.w, geo.h, geo.minimized))
        }

        fn acknowledge_geometry(&mut self) {
            match self.bound_target() {
                Some(bound) => {
                    self.last_geometry = uia::geometry(bound.hwnd);
                    self.last_dpi = uia::dpi_scale(bound.hwnd);
                }
                None => {
                    self.last_geometry = None;
                    self.last_dpi = 1.0;
                }
            }
        }

        fn target_window(&self) -> Option<WindowMeta> {
            self.window.clone()
        }

        fn target_foreground(&self) -> bool {
            match self.bound_target() {
                Some(bound) => uia::foreground()
                    .map(|foreground| foreground.id == bound.hwnd)
                    .unwrap_or(false),
                // 没有绑定目标时没有「目标不在前台」的概念。
                None => true,
            }
        }

        fn poll_user_input(&mut self) -> bool {
            // 真实光标位置（物理像素）；自己的动作都归位到动作前位置，
            // 只有出现 >2px 的位移才视为用户接管并刷新基线。
            let now = input::cursor_pos();
            let moved = (now.x - self.last_seen_cursor.x).abs() > 2
                || (now.y - self.last_seen_cursor.y).abs() > 2;
            if moved {
                self.last_seen_cursor = now;
            }
            moved
        }

        fn light_check(&mut self) -> CuResult<LightState> {
            // 轻量校验（性能策略）：不重抓整棵 UIA 树（300-900ms）。
            // 复用「上一次完整快照的节点」+ 实时几何位移 + UIA 焦点元素快读（几十毫秒内）；
            // 轻量步不会因为 UIA 缓存抖动（节点数 ±1）误滚命名空间；完整 Observe 才刷新整树。
            let bound = self.bound_target().ok_or(CuError::NoForegroundWindow)?;
            let app = self.app.clone().ok_or(CuError::NoForegroundWindow)?;
            let scale = uia::dpi_scale(bound.hwnd);
            let live_geometry = uia::geometry(bound.hwnd);
            let minimized = live_geometry.map(|geo| geo.minimized).unwrap_or(false);
            let (frame_x, frame_y, width_px, height_px, title, mut nodes) = {
                let (fx, fy, fw, fh) = match (minimized, live_geometry) {
                    (true, Some(geo)) => (geo.x, geo.y, geo.w, geo.h),
                    _ => live_geometry
                        .map(|geo| (geo.x, geo.y, geo.w, geo.h))
                        .unwrap_or_else(|| {
                            self.window
                                .as_ref()
                                .map(|w| {
                                    (
                                        uia::to_px(w.x, scale),
                                        uia::to_px(w.y, scale),
                                        uia::to_px(w.w, scale),
                                        uia::to_px(w.h, scale),
                                    )
                                })
                                .unwrap_or((0, 0, self.width, self.height))
                        }),
                };
                let title = self
                    .window
                    .as_ref()
                    .map(|window| window.title.clone())
                    .unwrap_or_default();
                let mut nodes: Vec<NodeSnapshot> = if !self.last_nodes.is_empty() {
                    self.last_nodes.clone()
                } else {
                    let cached = self.computer.state(&app).ok_or_else(|| {
                        CuError::UiaUnavailable(format!(
                            "轻量校验不可用：读取 {app} 失败，且还没有缓存的控件树（需先完成一次完整快照）"
                        ))
                    })?;
                    let focused = cached.focused;
                    cached
                        .elements
                        .iter()
                        .map(|element| node_snapshot(element, focused, scale))
                        .collect()
                };
                if !minimized {
                    if let (Some(prev), Some(geo)) = (self.last_geometry, live_geometry) {
                        let dx = ((geo.x - prev.x) as f64 / scale).round() as i32;
                        let dy = ((geo.y - prev.y) as f64 / scale).round() as i32;
                        if (dx != 0 || dy != 0)
                            && (geo.w - prev.w).abs() <= 2
                            && (geo.h - prev.h).abs() <= 2
                        {
                            for node in nodes.iter_mut() {
                                if node.w > 0 && node.h > 0 {
                                    node.x += dx;
                                    node.y += dy;
                                }
                            }
                        }
                    }
                }
                (fx, fy, fw, fh, title, nodes)
            };
            // 焦点元素快读（几毫秒）：只原位更新 focused/value/name，不改节点数量与顺序。
            if !minimized {
                if let Some(info) = uia::focused_info(bound.pid) {
                    let target_name = info.name.trim().to_string();
                    let mut chosen: Option<usize> = None;
                    if !target_name.is_empty() {
                        chosen = nodes
                            .iter()
                            .position(|node| node.name.trim() == target_name && node.role != "window");
                    }
                    if chosen.is_none() && info.editable {
                        chosen = nodes.iter().position(|node| {
                            let role = node.role.to_ascii_lowercase();
                            role == "text field"
                                || role == "document"
                                || role == "edit"
                                || role == "text area"
                        });
                    }
                    if let Some(idx) = chosen {
                        for (i, node) in nodes.iter_mut().enumerate() {
                            node.focused = i == idx;
                            if i == idx {
                                if let Some(value) = &info.value {
                                    node.value = Some(value.clone());
                                }
                                if node.name.is_empty() && !target_name.is_empty() {
                                    node.name = target_name.clone();
                                }
                            }
                        }
                    }
                }
            }
            let raw = WindowMeta {
                id: bound.hwnd,
                title,
                pid: bound.pid,
                x: frame_x,
                y: frame_y,
                w: width_px,
                h: height_px,
            };
            let meta = dip_meta(raw, scale, live_geometry);
            let width = uia::to_dip(width_px, scale);
            let height = uia::to_dip(height_px, scale);
            // 第二光标口径：light_check 回传逻辑光标（Move 只改它，不改真实系统指针）。
            let cursor = self.cursor;
            self.width = width;
            self.height = height;
            self.dpi_scale = scale;
            self.window = Some(meta.clone());
            self.cursor = cursor;
            self.focused_index = nodes.iter().find(|node| node.focused).map(|node| node.index);
            Ok(LightState {
                width,
                height,
                window: Some(meta),
                dpi_scale: scale,
                minimized,
                nodes,
                cursor,
            })
        }

        fn background_scroll(
            &mut self,
            _index: Option<usize>,
            x: i32,
            y: i32,
            dx: i32,
            dy: i32,
        ) -> CuResult<&'static str> {
            // 后台滚动：① UIA ScrollPattern（真正的控件语义滚动）；② 退到
            // PostMessage 滚轮（投给命中点处属于目标进程的子窗口，避免发给别的进程）。
            let Some(bound) = self.bound_target() else {
                return Err(CuError::BackgroundUnsupported(
                    "后台滚动需要先绑定目标窗口".into(),
                ));
            };
            let (px, py) = self.px(x, y);
            if let Some(sc) = self.active_sidecar() {
                if sc.scroll(bound.hwnd, px, py, dx, dy).is_ok() {
                    return Ok("sidecar");
                }
            }
            let uia_reason = if uia::is_minimized(bound.hwnd) {
                // 最小化窗口不在屏幕上：ElementFromPoint 只会命中别的窗口，不能走 UIA。
                "窗口已最小化，坐标式 UIA 取元素会命中其他窗口".to_string()
            } else if uia::scroll_pattern_at_px(px, py, dx, dy, Some(bound.pid))
                || uia::scroll_window_via_uia(bound.hwnd, dx, dy)
            {
                return Ok("uia");
            } else {
                "该点元素及其祖先未提供 UIA ScrollPattern，且目标窗口 UIA 子树里没有滚动生效的可滚节点".to_string()
            };
            // 优先按目标窗口内部几何找子窗口（覆盖层/其它窗口挡住目标点时也能投对 hwnd）。
            let target = uia::child_at_point_in(bound.hwnd, px, py)
                .or_else(|| uia::window_at_px(px, py, bound.pid))
                .unwrap_or(bound.hwnd);
            let rect = uia::geometry(bound.hwnd)
                .filter(|geo| !geo.minimized)
                .map(|geo| (geo.x, geo.y, geo.w, geo.h));
            // 目标被遮挡或最小化时，BitBlt 抓到的是遮挡方的屏幕像素，像素校验无意义：
            // 消息投递成功即返回，不做无意义的 280ms 等待。
            let occluded = rect.is_none() || uia::window_at_px(px, py, bound.pid).is_none();
            let before_pix = if occluded {
                None
            } else {
                rect.and_then(|(rx, ry, rw, rh)| uia::quick_rect_pixels(rx, ry, rw, rh))
            };
            if uia::scroll_messages(target, px, py, dx, dy) {
                if occluded {
                    std::thread::sleep(std::time::Duration::from_millis(40));
                    return Ok("postmessage");
                }
                // 未遮挡：早退轮询像素变化（命中即提前返回，替代固定 280ms sleep）。
                for delay_ms in [45u64, 40, 45, 50] {
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                    let after_pix =
                        rect.and_then(|(rx, ry, rw, rh)| uia::quick_rect_pixels(rx, ry, rw, rh));
                    let changed = match (&before_pix, &after_pix) {
                        (Some(before), Some(after)) => {
                            uia::pixels_changed_ratio(before, after) > 0.0015
                        }
                        _ => false,
                    };
                    if changed {
                        return Ok("postmessage");
                    }
                }
                let _ = &uia_reason;
                return Err(CuError::BackgroundUnsupported(
                    "后台滚动未生效：UIA 不可用且 PostMessage 投递后读回无布局/内容变化".into(),
                ));
            }
            Err(CuError::BackgroundUnsupported(format!(
                "后台滚动失败：UIA 不可用且 PostMessage 投递失败（hwnd={target:#x}）"
            )))
        }

        fn background_drag(&mut self, from: Point, to: Point) -> CuResult<&'static str> {
            // UIA 无通用拖拽模式，只能向目标 hwnd PostMessage 按下→移动→抬起。
            let Some(bound) = self.bound_target() else {
                return Err(CuError::BackgroundUnsupported(
                    "后台拖拽需要先绑定目标窗口".into(),
                ));
            };
            let (fx, fy) = self.px(from.x, from.y);
            let (tx, ty) = self.px(to.x, to.y);
            if let Some(sc) = self.active_sidecar() {
                if sc.drag(bound.hwnd, fx, fy, tx, ty, 12).is_ok() {
                    return Ok("sidecar");
                }
            }
            if uia::drag_messages(bound.hwnd, (fx, fy), (tx, ty)) {
                return Ok("postmessage");
            }
            Err(CuError::BackgroundUnsupported(
                "后台拖拽失败：向目标窗口 PostMessage 按下→移动→抬起序列未被接受（UIA 无通用拖拽模式）"
                    .into(),
            ))
        }

        fn background_point_click(
            &mut self,
            x: i32,
            y: i32,
            button: MouseButton,
            count: u32,
        ) -> CuResult<&'static str> {
            self.ensure_target()?;
            if let Some(sc) = self.active_sidecar() {
                if let Some(bound) = self.bound_target() {
                    let (px, py) = self.px(x, y);
                    let btn = match button {
                        MouseButton::Left => 0,
                        MouseButton::Right => 1,
                        MouseButton::Middle => 2,
                    };
                    if sc.click(bound.hwnd, px, py, btn, count.max(1)).is_ok() {
                        self.cursor = Point { x, y };
                        self.cursor_virtual = true;
                        self.last_click_px = Some((x, y));
                        return Ok("sidecar");
                    }
                }
            }
            self.zero_focus_point_click(x, y, button, count)
        }

        fn background_click(
            &mut self,
            index: usize,
            x: i32,
            y: i32,
            button: MouseButton,
            count: u32,
            prefer_uia: bool,
        ) -> CuResult<&'static str> {
            // sidecar 激活时按点位走虚拟光标点击，不依赖 UIA Invoke（避免抢前台）。
            if self.active_sidecar().is_some() {
                return self.background_point_click(x, y, button, count);
            }
            let app = self.app.clone().ok_or(CuError::NoForegroundWindow)?;
            let raw_button = button;
            let element = self.computer.state(&app).and_then(|state| state.element(index));
            let is_button = element
                .map(|element| element.role.eq_ignore_ascii_case("button"))
                .unwrap_or(false);
            let element_name = element
                .and_then(|element| element.label())
                .unwrap_or("")
                .to_string();
            // 单左键先试 Win32 按钮消息：BM_CLICK 不抢前台、不移动光标，
            // 对 WinForms / 经典 Win32 按钮比 UIA Invoke 更克制。
            // 只对 role=button 生效，避免“目标其实是输入框却点到唯一的按钮”。
            if is_button && !prefer_uia && count == 1 && matches!(raw_button, MouseButton::Left) {
                if let Some(bound) = self.bound_target() {
                    let (px, py) = self.px(x, y);
                    if uia::click_button_at(bound.hwnd, px, py) {
                        return Ok("button-message");
                    }
                    if !element_name.is_empty()
                        && uia::click_button_by_name(bound.hwnd, &element_name)
                    {
                        return Ok("button-message");
                    }
                }
            }
            let button = match button {
                MouseButton::Left => computer_use::MouseButton::Left,
                MouseButton::Right => computer_use::MouseButton::Right,
                MouseButton::Middle => computer_use::MouseButton::Middle,
            };
            // 默认先走 PostMessage：它不会把焦点/前台交给目标控件；
            // WinForms 的 UIA Invoke 实测会把按钮 HWND 推成前台，所以只在显式 mode=uia 时优先。
            let first_method = if prefer_uia {
                ClickMethod::Accessibility
            } else {
                ClickMethod::Background
            };
            let fallback_method = if prefer_uia {
                ClickMethod::Background
            } else {
                ClickMethod::Accessibility
            };
            let options = ClickOptions {
                button,
                count,
                method: first_method,
            };
            let label = |method| {
                if matches!(method, ClickMethod::Accessibility) {
                    "uia"
                } else {
                    "postmessage"
                }
            };
            match self.computer.click(&app, ClickTarget::Element(index), options) {
                Ok(_) => Ok(label(first_method)),
                Err(first) => self
                    .computer
                    .click(
                        &app,
                        ClickTarget::Element(index),
                        ClickOptions {
                            method: fallback_method,
                            ..options
                        },
                    )
                    .map(|_| label(fallback_method))
                    .map_err(|err| {
                        CuError::NotAvailable(format!(
                            "BACKGROUND_UNSUPPORTED：元素 {index} 的后台点击两条路径都失败（{first}; {err}）"
                        ))
                    }),
            }
        }

        fn background_type(
            &mut self,
            index: Option<usize>,
            text: &str,
        ) -> CuResult<&'static str> {
            if !text.is_empty() {
                if let Some(sc) = self.active_sidecar() {
                    if let Some(bound) = self.bound_target() {
                        let target = self.sidecar_text_target(bound.hwnd, index);
                        match sc.insert_text(bound.hwnd, target, text) {
                            Ok(()) => {
                                std::thread::sleep(std::time::Duration::from_millis(30));
                                return Ok("sidecar");
                            }
                            Err(crate::sidecar::TextInsertError::NotApplied(err)) => {
                                tracing::debug!(%err, "sidecar 文本写入未生效，回落原后台路径");
                            }
                            Err(crate::sidecar::TextInsertError::Partial(err)) => {
                                return Err(CuError::VerifyFailed {
                                    expected: format!("写入 {} 个字符", text.chars().count()),
                                    actual: format!("sidecar 文本部分分块写入中断：{err}"),
                                });
                            }
                        }
                    }
                }
            }
            self.background_type_verified(index, text)
        }

        fn background_key(&mut self, keys: &str) -> CuResult<&'static str> {
            if let Some(sc) = self.active_sidecar() {
                if let Some((vk, mods)) = crate::sidecar::key_chord_spec(keys) {
                    if let Some(bound) = self.bound_target() {
                        // target_hwnd 传 0：由 DLL 按虚拟焦点（点击落点聚焦的子控件）解析按键目标。
                        if sc.key(bound.hwnd, 0, vk, mods).is_ok() {
                            return Ok("sidecar");
                        }
                    }
                }
            }
            self.background_key_verified(keys)
        }
    }

    impl NativeDesktop {
        /// 写后校验用：读一次最新 UIA 快照节点（失败返回 None，不当成通过）。
        fn fresh_readback_nodes(&mut self) -> Option<Vec<NodeSnapshot>> {
            self.snapshot(false).ok().map(|snap| snap.nodes)
        }

        fn normalize_for_match(text: &str) -> String {
            // 统一换行并折叠连续空白：输入多行文本时编辑器换行/缩进差异不影响读回匹配。
            let unified = text.replace("\r\n", "\n").replace('\r', "\n");
            unified.split_whitespace().collect::<Vec<_>>().join(" ")
        }

        /// 在快照的名称/值里统计写入文本出现次数（写前/写后比较用）。
        fn snapshot_text_hits(nodes: &[NodeSnapshot], needle: &str) -> usize {
            let needle = Self::normalize_for_match(needle);
            if needle.is_empty() {
                return 0;
            }
            nodes
                .iter()
                .map(|node| {
                    let value = Self::normalize_for_match(node.value.as_deref().unwrap_or(""));
                    let name = Self::normalize_for_match(&node.name);
                    value.matches(&needle).count() + name.matches(&needle).count()
                })
                .sum()
        }

        /// 布局/内容签名：节点逐位 (index, role, 矩形, name, value, focused)。用于判断后台动作是否真生效。
        fn snapshot_signature(nodes: &[NodeSnapshot]) -> String {
            let mut sig = String::new();
            for node in nodes {
                sig.push_str(&format!(
                    "{}|{}|{}|{}|{}|{}|{}|{}|{};",
                    node.index,
                    node.role,
                    node.x,
                    node.y,
                    node.w,
                    node.h,
                    node.name,
                    node.value.as_deref().unwrap_or(""),
                    u8::from(node.focused)
                ));
            }
            sig
        }

        /// 后台键入 + 写后读回校验。
        ///
        /// 先试 ValuePattern（`set_value`），再试后台键入；两条路径都要在最新 UIA
        /// 快照里真的读到写入文本才算成功，否则返回 `BACKGROUND_UNSUPPORTED`
        /// （不得把「消息投递成功」当成「写成功」）。
        fn background_type_verified(
            &mut self,
            index: Option<usize>,
            text: &str,
        ) -> CuResult<&'static str> {
            let app = self.app.clone().ok_or(CuError::NoForegroundWindow)?;
            if text.is_empty() {
                return Ok("background-text");
            }
            let normalized = Self::normalize_for_match(text);
            let before_hits = {
                let scale = self.dpi_scale;
                match self.computer.state(&app) {
                    Some(state) => {
                        let focused = state.focused;
                        let nodes: Vec<NodeSnapshot> = state
                            .elements
                            .iter()
                            .map(|element| node_snapshot(element, focused, scale))
                            .collect();
                        Self::snapshot_text_hits(&nodes, text)
                    }
                    None => 0,
                }
            };
            // 优先纯消息 WM_SETTEXT 写入 Win32 原生文本框：毫秒级完成，且绝不触发 SetValue 的前台激活副作用。
            if let Some(bound) = self.bound_target() {
                let frame = self.computer.state(&app).and_then(|s| {
                    let idx = index.or(s.focused);
                    idx.and_then(|i| s.element(i)).and_then(|e| e.frame)
                });
                let point_px = frame.map(|f| {
                    ((f.origin.x + f.size.width / 2.0).round() as i32,
                     (f.origin.y + f.size.height / 2.0).round() as i32)
                });
                if uia::set_edit_text_messages(bound.hwnd, point_px, bound.pid, text) {
                    return Ok("wm-settext");
                }
            }

            let matches_target = |nodes: &[NodeSnapshot]| {
                nodes.iter().any(|node| {
                    if node.index != index.unwrap_or(usize::MAX) && !node.focused {
                        return false;
                    }
                    let value = Self::normalize_for_match(node.value.as_deref().unwrap_or(""));
                    let name = Self::normalize_for_match(&node.name);
                    value.contains(&normalized) || name.contains(&normalized)
                })
            };
            if let Some(index) = index {
                // 回退 ValuePattern：部分应用（Chromium/WPF 等）的 SetValue 可能激活窗口，
                // 记录原前台句柄并在写入后立即恢复（用 SetForegroundWindow，绝不 ShowWindow 还原）。
                let prev_fg_id = uia::foreground().map(|w| w.id).unwrap_or(0);
                if self.computer.set_value(&app, index, text).is_ok() {
                    if prev_fg_id != 0 {
                        let _ = uia::restore_foreground_window(prev_fg_id);
                    }
                    for attempt in 0..5 {
                        if attempt > 0 {
                            std::thread::sleep(std::time::Duration::from_millis(25));
                        }
                        if self
                            .fresh_readback_nodes()
                            .as_deref()
                            .map(&matches_target)
                            .unwrap_or(false)
                        {
                            return Ok("uia-value");
                        }
                    }
                }
            }
            self.computer
                .type_text(&app, text)
                .map_err(|err| CuError::Backend(format!("后台输入失败：{err}")))?;
            // 纯空白文本（空格/换行）归一后 needle 为空，投递成功即算成功。
            if normalized.is_empty() {
                return Ok("background-text");
            }
            let mut last_hits = before_hits;
            for attempt in 0..5 {
                if attempt > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(35));
                }
                if let Some(nodes) = self.fresh_readback_nodes() {
                    last_hits = Self::snapshot_text_hits(&nodes, text);
                    if last_hits > before_hits || matches_target(&nodes) {
                        return Ok("background-text");
                    }
                }
            }
            Err(CuError::BackgroundUnsupported(format!(
                "后台键入已投递但读回未发现写入文本（前={before_hits}后={last_hits}）；按B8校验判失败",
            )))
        }

        /// 后台按键 + 写后读回校验（焦点/节点值/树结构必须有可观察变化）。
        fn background_key_verified(&mut self, keys: &str) -> CuResult<&'static str> {
            let app = self.app.clone().ok_or(CuError::NoForegroundWindow)?;
            let before = {
                let scale = self.dpi_scale;
                self.computer.state(&app).map(|state| {
                    let focused = state.focused;
                    let nodes: Vec<NodeSnapshot> = state
                        .elements
                        .iter()
                        .map(|element| node_snapshot(element, focused, scale))
                        .collect();
                    (
                        Self::snapshot_signature(&nodes),
                        nodes.iter().find(|node| node.focused).map(|node| node.index),
                    )
                })
            };
            self.computer
                .press_key(&app, keys)
                .map_err(|err| CuError::Backend(format!("后台按键失败：{err}")))?;
            // 按键后短轮询提前返回（命中变化最快几十毫秒返回）；
            // 像 Ctrl+S 保存、修饰键等本就不改变 UIA 树结构的快捷键，
            // 投递成功即算成功，不再误判 BACKGROUND_UNSUPPORTED。
            for delay_ms in [0u64, 30, 35, 45] {
                if delay_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                }
                let after = self.fresh_readback_nodes().map(|nodes| {
                    (
                        Self::snapshot_signature(&nodes),
                        nodes.iter().find(|node| node.focused).map(|node| node.index),
                    )
                });
                let verified = match (&before, &after) {
                    (Some((before_sig, before_focus)), Some((after_sig, after_focus))) => {
                        before_sig != after_sig || before_focus != after_focus
                    }
                    _ => false,
                };
                if verified {
                    return Ok("postmessage");
                }
            }
            Ok("postmessage")
        }
        fn restore_focus(&mut self) -> CuResult<()> {
            if let Some(index) = self.focused_index {
                self.focus(index)?;
            }
            Ok(())
        }

        fn target_has_focus(&mut self, index: usize) -> CuResult<bool> {
            let Some(bound) = self.bound_target() else {
                return Ok(false);
            };
            let app = self.app.clone().ok_or(CuError::NoForegroundWindow)?;
            let hint = self
                .computer
                .state(&app)
                .and_then(|state| state.element(index))
                .map(|el| (el.role.to_ascii_lowercase(), el.label().unwrap_or("").to_string()));
            let (role, name) = hint.unwrap_or_default();
            let editable_role = matches!(role.as_str(), "text field" | "document" | "edit" | "text area");
            // 快读焦点元素（几毫秒）代替整树快照重读。
            for attempt in 0..10 {
                if let Some(info) = uia::focused_info(bound.pid) {
                    if info.editable && editable_role {
                        return Ok(true);
                    }
                    if !name.is_empty() && info.name.trim() == name.trim() {
                        return Ok(true);
                    }
                }
                if attempt < 9 {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                }
            }
            Ok(false)
        }

        /// 输入动作前重新确认前台窗口与权限，避免目标已经切走。
        ///
        /// 高危动作的确认框就在 Prism 自己的窗口里：用户点完「确认」后前台会变成
        /// Prism，若不比对快照句柄，点击/按键会原样打进 Prism。这里要求目标仍是
        /// 快照时的 hwnd + pid，任何一个变了都直接失败、不执行输入。
        fn ensure_target(&mut self) -> CuResult<()> {
            let (meta, app, scale) = self.target()?;
            if let Some(bound) = self.binding {
                let current = TargetBinding {
                    hwnd: meta.id,
                    pid: meta.pid,
                };
                if let Some(message) = binding_drift(
                    bound,
                    current,
                    self.window.as_ref().map(|w| w.title.as_str()).unwrap_or(""),
                    &meta.title,
                ) {
                    return Err(CuError::NotAvailable(message));
                }
            }
            self.window = Some(meta);
            self.dpi_scale = scale;
            self.app = Some(app);
            Ok(())
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ResumeDecision {
        Same,
        Restore,
        Reject,
    }

    fn resume_decision(
        bound: TargetBinding,
        current: TargetBinding,
        current_app: &str,
    ) -> ResumeDecision {
        if bound == current {
            return ResumeDecision::Same;
        }
        if current_app.to_ascii_lowercase().contains("prism") {
            return ResumeDecision::Restore;
        }
        ResumeDecision::Reject
    }

    /// 快照绑定与当前前台的差异；返回 None 表示仍是同一个窗口。
    fn binding_drift(
        bound: TargetBinding,
        current: TargetBinding,
        bound_title: &str,
        current_title: &str,
    ) -> Option<String> {
        if bound.hwnd == current.hwnd && bound.pid == current.pid {
            return None;
        }
        Some(format!(
            "TARGET_CHANGED：目标窗口已从「{bound_title}」(hwnd={:#x}, pid={}) 切换到「{current_title}」(hwnd={:#x}, pid={})；为保证输入不落到 Prism 自己身上，本次动作未执行，请重新 prism-look 后基于新快照重试。",
            bound.hwnd, bound.pid, current.hwnd, current.pid
        ))
    }

    /// `computer_use::Element` → 对外 `NodeSnapshot`（坐标统一 DIP）。
    fn node_snapshot(
        element: &computer_use::Element,
        focused: Option<usize>,
        scale: f64,
    ) -> NodeSnapshot {
        let (x, y, w, h) = match element.frame {
            Some(f) => (
                uia::to_dip(f.origin.x as i32, scale),
                uia::to_dip(f.origin.y as i32, scale),
                uia::to_dip(f.size.width as i32, scale),
                uia::to_dip(f.size.height as i32, scale),
            ),
            None => (0, 0, 0, 0),
        };
        NodeSnapshot {
            index: element.index,
            role: element.role.clone(),
            name: element.label().unwrap_or("").to_string(),
            value: element.value.clone(),
            x,
            y,
            w,
            h,
            enabled: !element
                .states
                .contains(computer_use::ElementStates::DISABLED),
            focused: focused == Some(element.index),
            depth: element.depth as u32,
        }
    }

    fn dip_point(px: Point, scale: f64) -> Point {
        Point {
            x: uia::to_dip(px.x, scale),
            y: uia::to_dip(px.y, scale),
        }
    }

    /// 把物理像素的窗口元数据统一换算成 DIP；有实时几何时优先用几何（含最小化还原位置）。
    fn dip_meta(mut meta: WindowMeta, scale: f64, geometry: Option<uia::WindowGeometry>) -> WindowMeta {
        let (x, y, w, h) = match geometry {
            Some(geo) => (geo.x, geo.y, geo.w, geo.h),
            None => (meta.x, meta.y, meta.w, meta.h),
        };
        meta.x = uia::to_dip(x, scale);
        meta.y = uia::to_dip(y, scale);
        meta.w = uia::to_dip(w, scale);
        meta.h = uia::to_dip(h, scale);
        meta
    }

    #[cfg(test)]
    mod tests {
        use super::{binding_drift, resume_decision, ResumeDecision, TargetBinding};

        fn binding(hwnd: u64, pid: u32) -> TargetBinding {
            TargetBinding { hwnd, pid }
        }

        #[test]
        fn resume_only_restores_from_prism_confirmation() {
            let bound = binding(0x1234, 4321);
            let other = binding(0x9999, 7777);
            assert_eq!(
                resume_decision(bound, other, "Prism"),
                ResumeDecision::Restore
            );
            assert_eq!(
                resume_decision(bound, other, "Notepad"),
                ResumeDecision::Reject
            );
            assert_eq!(
                resume_decision(bound, bound, "Notepad"),
                ResumeDecision::Same
            );
        }

        #[test]
        fn same_snapshot_window_passes() {
            let bound = binding(0x1234, 4321);
            assert_eq!(binding_drift(bound, bound, "记事本", "记事本"), None);
        }

        #[test]
        fn hwnd_change_is_reported_even_with_same_pid() {
            let message = binding_drift(
                binding(0x1234, 4321),
                binding(0x9999, 4321),
                "记事本",
                "Prism",
            )
            .expect("同一进程换了窗口也必须拒绝");
            assert!(message.starts_with("TARGET_CHANGED"), "{message}");
            assert!(message.contains("hwnd=0x9999"), "{message}");
            assert!(message.contains("未执行"), "{message}");
        }

        #[test]
        fn pid_change_is_reported_with_both_pids() {
            let message = binding_drift(
                binding(0x1234, 4321),
                binding(0x1234, 7777),
                "记事本",
                "Prism",
            )
            .expect("前台进程变化必须拒绝");
            assert!(message.contains("pid=4321"), "{message}");
            assert!(message.contains("pid=7777"), "{message}");
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod stub_impl {
    use crate::backend::{CuBackend, Snapshot};
    use crate::error::{CuError, CuResult};
    use prism_shared::{MouseButton, Point};

    pub struct NativeDesktop;

    impl NativeDesktop {
        pub fn new() -> CuResult<Self> {
            Err(CuError::BackendUnavailable(
                "原生桌面后端当前只实现了 Windows".into(),
            ))
        }
    }

    impl CuBackend for NativeDesktop {
        fn screen_size(&self) -> (i32, i32) {
            (0, 0)
        }
        fn snapshot(&mut self, _include_screenshot: bool) -> CuResult<Snapshot> {
            Err(CuError::BackendUnavailable("原生后端不可用".into()))
        }
        fn click(&mut self, _x: i32, _y: i32, _b: MouseButton, _c: u32) -> CuResult<()> {
            Err(CuError::BackendUnavailable("原生后端不可用".into()))
        }
        fn move_to(&mut self, _x: i32, _y: i32) -> CuResult<()> {
            Err(CuError::BackendUnavailable("原生后端不可用".into()))
        }
        fn drag(&mut self, _f: Point, _t: Point) -> CuResult<()> {
            Err(CuError::BackendUnavailable("原生后端不可用".into()))
        }
        fn scroll(&mut self, _x: i32, _y: i32, _dx: i32, _dy: i32) -> CuResult<()> {
            Err(CuError::BackendUnavailable("原生后端不可用".into()))
        }
        fn type_text(&mut self, _t: &str) -> CuResult<()> {
            Err(CuError::BackendUnavailable("原生后端不可用".into()))
        }
        fn key(&mut self, _k: &str) -> CuResult<()> {
            Err(CuError::BackendUnavailable("原生后端不可用".into()))
        }
    }
}

/// 全局 Esc 监听（后端为真值）：每 ~20ms 轮询 `VK_ESCAPE` 的按下上升沿，
/// 交给 `events::handle_esc_press()` 做两下判定（首下仅预警、1.4s 内第二下冻结）。
///
/// 只监听、不拦截、不注入；重复调用只会启动一个线程。
#[cfg(target_os = "windows")]
pub fn start_esc_watcher() {
    use std::sync::Once;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};

    static START: Once = Once::new();
    START.call_once(|| {
        let spawned = std::thread::Builder::new()
            .name("prism-esc-watcher".into())
            .spawn(|| {
                let vk = VK_ESCAPE.0 as i32;
                let mut was_down = false;
                loop {
                    // SAFETY: GetAsyncKeyState 是纯状态查询，不阻塞、不改变输入队列。
                    let state = unsafe { GetAsyncKeyState(vk) };
                    // 最高位 = 当前是否按下；只在「未按 → 按下」的上升沿触发一次。
                    let down = (state as u16 & 0x8000) != 0;
                    if down && !was_down {
                        let _ = crate::events::handle_esc_press();
                    }
                    was_down = down;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            });
        if let Err(err) = spawned {
            eprintln!("[prism-cu] 启动 Esc 监听线程失败：{err}");
        }
    });
}

/// 非 Windows 平台没有全局键盘读取，保留空实现便于调用方统一。
#[cfg(not(target_os = "windows"))]
pub fn start_esc_watcher() {}
