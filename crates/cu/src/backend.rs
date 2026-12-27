//! 桌面抽象层：真桌面由 computer-use-rs 适配，测试用 MemoryBackend。
//!
//! 坐标一律为屏幕点、左上原点。

use crate::error::{CuError, CuResult};
use prism_shared::{MouseButton, Point};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub struct NodeSnapshot {
    pub index: usize,
    pub role: String,
    pub name: String,
    pub value: Option<String>,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub enabled: bool,
    pub focused: bool,
    pub depth: u32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WindowMeta {
    /// 平台窗口句柄（Windows 为 HWND）。
    pub id: u64,
    pub title: String,
    pub pid: u32,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub width: i32,
    pub height: i32,
    pub nodes: Vec<NodeSnapshot>,
    pub screenshot: Option<Vec<u8>>,
    pub cursor: Point,
    pub stable: bool,
    /// `memory` | `uia` | `pointer`
    pub backend: &'static str,
    /// 逻辑坐标 → 物理坐标的缩放（1.0 = 96 DPI）
    pub dpi_scale: f64,
    /// 本次采样的目标窗口；假桌面也给出，便于统一回包
    pub window: Option<WindowMeta>,
    /// 截图覆盖的屏幕物理像素矩形 `(x, y, w, h)`；仅当截图来自真实窗口时有值。
    ///
    /// 元素坐标是屏幕 DIP，截图是窗口裁剪图，标注必须依赖这个帧才能对齐。
    pub screenshot_frame: Option<(i32, i32, i32, i32)>,
    /// 目标窗口当前是否最小化；坐标仍是「还原后」的屏幕位置。
    pub minimized: bool,
}

impl Snapshot {
    /// 稳定指纹：元素布局与值 + 截图内容。
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.width.hash(&mut hasher);
        self.height.hash(&mut hasher);
        self.cursor.x.hash(&mut hasher);
        self.cursor.y.hash(&mut hasher);
        for node in &self.nodes {
            node.role.hash(&mut hasher);
            node.name.hash(&mut hasher);
            node.value.hash(&mut hasher);
            (node.x, node.y, node.w, node.h).hash(&mut hasher);
            node.enabled.hash(&mut hasher);
            node.focused.hash(&mut hasher);
        }
        if let Some(shot) = &self.screenshot {
            shot.len().hash(&mut hasher);
            shot.hash(&mut hasher);
        }
        hasher.finish()
    }
}

/// v1 协议废弃：旧的「连续 3 次坐标动作限制」，不再由新逻辑产生，
/// 仅保留常量与错误码以兼容旧引用。连续操作改由防无效点击保护。
pub const MAX_POINTER_STREAK: u32 = 3;

/// 轻量校验读到的状态：不等待稳定、不抓截图。
#[derive(Debug, Clone, Default)]
pub struct LightState {
    pub width: i32,
    pub height: i32,
    pub window: Option<WindowMeta>,
    pub dpi_scale: f64,
    pub minimized: bool,
    pub nodes: Vec<NodeSnapshot>,
    pub cursor: Point,
}

fn hash_window_fields<H: std::hash::Hasher>(hasher: &mut H, window: &Option<WindowMeta>) {
    use std::hash::Hash;
    match window {
        Some(w) => {
            1u8.hash(hasher);
            w.id.hash(hasher);
            w.pid.hash(hasher);
            w.title.hash(hasher);
            (w.x, w.y, w.w, w.h).hash(hasher);
        }
        None => 0u8.hash(hasher),
    }
}

impl LightState {
    /// 动作前后指纹：窗口身份/标题/几何/DPI/最小化 + 光标 + 元素状态。
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.width.hash(&mut hasher);
        self.height.hash(&mut hasher);
        hash_window_fields(&mut hasher, &self.window);
        self.dpi_scale.to_bits().hash(&mut hasher);
        self.minimized.hash(&mut hasher);
        (self.cursor.x, self.cursor.y).hash(&mut hasher);
        for node in &self.nodes {
            node.role.hash(&mut hasher);
            node.name.hash(&mut hasher);
            node.value.hash(&mut hasher);
            (node.x, node.y, node.w, node.h).hash(&mut hasher);
            node.enabled.hash(&mut hasher);
            node.focused.hash(&mut hasher);
            node.depth.hash(&mut hasher);
        }
        hasher.finish()
    }
}

/// 完整快照的指纹，与 `LightState::fingerprint` 同一套字段口径。
pub fn snapshot_fingerprint(snapshot: &Snapshot) -> u64 {
    LightState {
        width: snapshot.width,
        height: snapshot.height,
        window: snapshot.window.clone(),
        dpi_scale: snapshot.dpi_scale,
        minimized: snapshot.minimized,
        nodes: snapshot.nodes.clone(),
        cursor: snapshot.cursor,
    }
    .fingerprint()
}

pub trait CuBackend: Send {
    /// 后端类型，进健康状态与每步回包，禁止冒充真实桌面。
    fn backend_kind(&self) -> &'static str {
        "memory"
    }
    fn screen_size(&self) -> (i32, i32);
    /// 抓一次快照；`include_screenshot` 为 false 时允许不返回像素。
    fn snapshot(&mut self, include_screenshot: bool) -> CuResult<Snapshot>;
    fn click(&mut self, x: i32, y: i32, button: MouseButton, count: u32) -> CuResult<()>;
    fn move_to(&mut self, x: i32, y: i32) -> CuResult<()>;
    fn drag(&mut self, from: Point, to: Point) -> CuResult<()>;
    fn scroll(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> CuResult<()>;
    fn type_text(&mut self, text: &str) -> CuResult<()>;
    fn key(&mut self, keys: &str) -> CuResult<()>;
    fn restore_target(&mut self) -> CuResult<()> {
        Err(CuError::NotAvailable("该后端不支持恢复真实目标窗口".into()))
    }
    /// UIA 语义设焦点；后端不支持时返回明确错误，禁止假装成功。
    fn focus(&mut self, _index: usize) -> CuResult<()> {
        Err(CuError::NotAvailable("该后端不支持 UIA 设焦点".into()))
    }
    fn wait(&mut self, ms: u64) {
        if ms > 0 {
            std::thread::sleep(Duration::from_millis(ms.min(5_000)));
        }
    }
    /// 绑定一个后台目标（按 pid + 可选 hwnd），之后不再依赖前台窗口。
    fn attach(&mut self, _pid: u32, _hwnd: Option<u64>, _background: bool) -> CuResult<()> {
        Err(CuError::NotAvailable("该后端不支持绑定后台目标".into()))
    }
    /// 目标窗口相对上次快照是否移动 / 缩放 / 最大最小化。
    fn geometry_changed(&mut self) -> bool {
        false
    }
    fn is_background(&self) -> bool {
        false
    }
    fn is_minimized(&self) -> bool {
        false
    }
    /// 实时窗口几何 `(x, y, w, h, minimized)`；最小化时是还原位置。
    fn live_geometry(&self) -> Option<(i32, i32, i32, i32, bool)> {
        None
    }
    /// 已把最新几何用于重定位，避免每次动作都重复抓树。
    fn acknowledge_geometry(&mut self) {}
    /// 已绑定的目标窗口元数据（无需先抓快照）。
    fn target_window(&self) -> Option<WindowMeta> {
        None
    }
    /// 后台语义点击：UIA 动作优先，其次 PostMessage，禁止退回 SendInput。
    fn background_click(
        &mut self,
        _index: usize,
        _x: i32,
        _y: i32,
        _button: MouseButton,
        _count: u32,
        _prefer_uia: bool,
    ) -> CuResult<&'static str> {
        Err(CuError::NotAvailable("该后端不支持后台点击".into()))
    }
    /// 后台点位点击：按屏幕 DIP 坐标投递点击，不移动真实鼠标、不激活窗口。
    fn background_point_click(
        &mut self,
        x: i32,
        y: i32,
        button: MouseButton,
        count: u32,
    ) -> CuResult<&'static str> {
        self.click(x, y, button, count)?;
        Ok("postmessage")
    }
    /// 后台输入文本：UIA ValuePattern 优先，其次 insert_text / WM_CHAR。
    fn background_type(&mut self, _index: Option<usize>, _text: &str) -> CuResult<&'static str> {
        Err(CuError::NotAvailable("该后端不支持后台输入".into()))
    }
    /// 后台按键：PostMessage 投递到目标窗口，不切前台。
    fn background_key(&mut self, _keys: &str) -> CuResult<&'static str> {
        Err(CuError::NotAvailable("该后端不支持后台按键".into()))
    }
    /// 后台滚动：UIA ScrollPattern 优先，失败退到 PostMessage 滚轮。
    fn background_scroll(
        &mut self,
        _index: Option<usize>,
        _x: i32,
        _y: i32,
        _dx: i32,
        _dy: i32,
    ) -> CuResult<&'static str> {
        Err(CuError::BackgroundUnsupported(
            "该后端不支持后台滚动".into(),
        ))
    }
    /// 后台拖拽：向目标 hwnd PostMessage 按下→移动→抬起。
    fn background_drag(&mut self, _from: Point, _to: Point) -> CuResult<&'static str> {
        Err(CuError::BackgroundUnsupported(
            "该后端不支持后台拖拽".into(),
        ))
    }
    /// 轻量校验：只读一次窗口指纹与元素状态，不等待稳定、不抓截图。
    ///
    /// 默认实现退化为抓一帧（假桌面代价可忽略）；真实后端应覆盖为读缓存状态。
    fn light_check(&mut self) -> CuResult<LightState> {
        let snapshot = self.snapshot(false)?;
        Ok(LightState {
            width: snapshot.width,
            height: snapshot.height,
            window: snapshot.window,
            dpi_scale: snapshot.dpi_scale,
            minimized: snapshot.minimized,
            nodes: snapshot.nodes,
            cursor: snapshot.cursor,
        })
    }
    /// 绑定目标当前是否在前台；默认 true（假桌面没有前台概念）。
    fn target_foreground(&self) -> bool {
        true
    }
    /// 是否检测到真实用户输入（用户接管让出）；默认 false。
    fn poll_user_input(&mut self) -> bool {
        false
    }
    /// 当前输入插入符（caret）的屏幕 DIP 坐标；默认无（输入类步骤退回焦点控件中心）。
    fn caret_point(&mut self) -> Option<(i32, i32)> {
        None
    }
    /// 快速窗口截图（PNG 字节 + 宽高，不读 UIA 树不等稳定）；不可用返回 None。
    fn quick_screenshot_png(&mut self) -> Option<(Vec<u8>, i32, i32)> {
        None
    }
    /// 强制前台控制前：目标若最小化/隐藏则拉起（还原/显示并尝试带到前台）。默认无操作。
    fn ensure_foreground_window(&mut self) {}
    /// 前台防抢模式：开启后前台/pointer 步骤不因用户物理鼠标移动让路死等，
    /// 真桌面后端开启；无头模拟后端默认 false 以保留确定性的让路测试行为。
    fn foreground_guard_enabled(&self) -> bool {
        false
    }
    /// 显式 pointer 通道是否要求真实鼠标输入（SendInput）而非纯窗口消息。
    fn set_real_pointer(&mut self, _real: bool) {}
    /// 将绑定目标拉到前台（可见但非前台时自动激活），供 pointer 通道借用前台。
    fn ensure_target_foreground(&mut self) -> CuResult<()> {
        self.ensure_foreground_window();
        Ok(())
    }
    /// 窗口是否最小化（供会话决定是否拉起）；默认 false。
    fn is_hidden(&self) -> bool {
        false
    }
    /// 测试便捷：拿回 MemoryBackend 本体（真实后端返回 None）。
    fn as_memory_mut(&mut self) -> Option<&mut MemoryBackend> {
        None
    }
}

/// 1×1 透明 PNG，用于无头假桌面的截图占位。
/// 注意：必须是 CRC 正确的合法 PNG，否则 `prism-read` 解码会失败。
pub const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0x64, 0x60, 0xF8, 0x5F,
    0x0F, 0x00, 0x02, 0x87, 0x01, 0x80, 0xEB, 0x47, 0xBA, 0x92, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

#[derive(Debug, Clone)]
pub struct MemNode {
    pub role: String,
    pub name: String,
    pub value: Option<String>,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub enabled: bool,
    pub focused: bool,
    pub depth: u32,
}

impl MemNode {
    pub fn new(role: &str, name: &str, x: i32, y: i32, w: i32, h: i32) -> Self {
        Self {
            role: role.into(),
            name: name.into(),
            value: None,
            x,
            y,
            w,
            h,
            enabled: true,
            focused: false,
            depth: 1,
        }
    }

    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && x <= self.x + self.w && y >= self.y && y <= self.y + self.h
    }
}

/// 内存假桌面：可断言动作效果，可模拟前几帧不稳定。
pub struct MemoryBackend {
    pub width: i32,
    pub height: i32,
    pub nodes: Vec<MemNode>,
    pub clicks: usize,
    pub typed: String,
    pub keys: Vec<String>,
    pub snapshots: usize,
    /// 前 N 次快照返回 stable=false（测 waitStable）。
    pub unstable_ticks: u32,
    pub cursor: Point,
    pub screenshot: Option<Vec<u8>>,
    pub fail_snapshot: bool,
    /// 轻量校验次数（与整树 `snapshots` 分开计数，验证 缓存命中路径）。
    pub probes: usize,
    /// 模拟用户接管：置 true 后会触发 `step.yielded{reason:"user-input"}`。
    pub user_input: Arc<AtomicBool>,
    /// 模拟绑定目标是否在前台；false 时 auto 模式转后台语义路径。
    pub target_in_foreground: bool,
    /// 后台语义动作调用记录（ 验收用）。
    pub background_ops: Vec<String>,
    /// `ensure_foreground_window` 被调次数（验证 auto/background 绝不拉起前台）。
    pub foreground_restore_calls: usize,
}

impl MemoryBackend {
    pub fn new() -> Self {
        Self {
            width: 1280,
            height: 800,
            nodes: vec![
                MemNode::new("window", "Prism 演示", 0, 0, 1280, 800),
                MemNode::new("button", "确定", 100, 120, 120, 40),
                MemNode::new("button", "取消", 240, 120, 120, 40),
                MemNode::new("text field", "输入内容", 100, 200, 400, 36),
                MemNode::new("list item", "第一项", 100, 280, 400, 32),
            ],
            clicks: 0,
            typed: String::new(),
            keys: Vec::new(),
            snapshots: 0,
            unstable_ticks: 0,
            cursor: Point::default(),
            screenshot: None,
            fail_snapshot: false,
            probes: 0,
            user_input: Arc::new(AtomicBool::new(false)),
            target_in_foreground: true,
            background_ops: Vec::new(),
            foreground_restore_calls: 0,
        }
    }

    /// 测试便捷：共享的用户输入开关句柄。
    pub fn user_input_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.user_input)
    }

    /// 按当前节点表构造节点快照（整树快照与轻量校验共用同一份）。
    fn node_snapshots(&self) -> Vec<NodeSnapshot> {
        let mut nodes = Vec::with_capacity(self.nodes.len());
        for (index, node) in self.nodes.iter().enumerate() {
            let mut value = node.value.clone();
            if node.role == "text field" && node.focused {
                value = Some(self.typed.clone());
            }
            nodes.push(NodeSnapshot {
                index,
                role: node.role.clone(),
                name: node.name.clone(),
                value,
                x: node.x,
                y: node.y,
                w: node.w,
                h: node.h,
                enabled: node.enabled,
                focused: node.focused,
                depth: node.depth,
            });
        }
        nodes
    }

    /// 首帧不稳定两次，之后稳定：验证 waitStable 不是「抓一次就算」。
    pub fn jittery(mut self, ticks: u32) -> Self {
        self.unstable_ticks = ticks;
        self
    }

    pub fn with_screenshot(mut self) -> Self {
        self.screenshot = Some(TINY_PNG.to_vec());
        self
    }

    pub fn focused_index(&self) -> Option<usize> {
        self.nodes.iter().position(|n| n.focused)
    }

    /// 假桌面的「窗口」取第一个 window 角色的节点；没有就返回 None。
    fn window_meta(&self) -> Option<WindowMeta> {
        self.nodes
            .iter()
            .find(|n| n.role == "window")
            .map(|n| WindowMeta {
                id: 0,
                title: n.name.clone(),
                pid: 0,
                x: n.x,
                y: n.y,
                w: n.w,
                h: n.h,
            })
    }
}

impl Default for MemoryBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl CuBackend for MemoryBackend {
    fn screen_size(&self) -> (i32, i32) {
        (self.width, self.height)
    }

    fn snapshot(&mut self, include_screenshot: bool) -> CuResult<Snapshot> {
        if self.fail_snapshot {
            return Err(CuError::Backend("假桌面被设置为抓取失败".into()));
        }
        self.snapshots += 1;
        let stable = if self.unstable_ticks > 0 {
            self.unstable_ticks -= 1;
            false
        } else {
            true
        };
        let nodes = self.node_snapshots();
        let cursor = if stable {
            self.cursor
        } else {
            Point {
                x: self.cursor.x + self.unstable_ticks as i32,
                y: self.cursor.y,
            }
        };
        Ok(Snapshot {
            width: self.width,
            height: self.height,
            nodes,
            screenshot: if include_screenshot {
                self.screenshot.clone()
            } else {
                None
            },
            cursor,
            stable,
            backend: "memory",
            dpi_scale: 1.0,
            window: self.window_meta(),
            screenshot_frame: None,
            minimized: false,
        })
    }

    fn click(&mut self, x: i32, y: i32, _button: MouseButton, _count: u32) -> CuResult<()> {
        self.clicks += 1;
        self.cursor = Point { x, y };
        let hit = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.role != "window" && n.contains(x, y))
            .map(|(i, _)| i)
            .next_back();
        for (index, node) in self.nodes.iter_mut().enumerate() {
            node.focused = hit == Some(index);
        }
        Ok(())
    }

    fn move_to(&mut self, x: i32, y: i32) -> CuResult<()> {
        self.cursor = Point { x, y };
        Ok(())
    }

    fn drag(&mut self, from: Point, to: Point) -> CuResult<()> {
        self.cursor = to;
        let _ = from;
        Ok(())
    }

    fn scroll(&mut self, x: i32, y: i32, _dx: i32, _dy: i32) -> CuResult<()> {
        self.cursor = Point { x, y };
        Ok(())
    }

    fn type_text(&mut self, text: &str) -> CuResult<()> {
        self.typed.push_str(text);
        if let Some(node) = self
            .nodes
            .iter_mut()
            .find(|n| n.role == "text field" && n.focused)
        {
            node.value = Some(self.typed.clone());
        }
        Ok(())
    }

    fn key(&mut self, keys: &str) -> CuResult<()> {
        self.keys.push(keys.to_string());
        // 归一后的 chord 用 "enter"；兼容旧写法 "Return"/"Enter"。
        if keys.contains("Return") || keys == "Enter" || keys == "enter" {
            self.typed.push('\n');
        }
        Ok(())
    }

    fn focus(&mut self, index: usize) -> CuResult<()> {
        if index >= self.nodes.len() {
            return Err(CuError::NotAvailable(format!("元素 {index} 不存在")));
        }
        for (i, node) in self.nodes.iter_mut().enumerate() {
            node.focused = i == index;
        }
        Ok(())
    }

    fn light_check(&mut self) -> CuResult<LightState> {
        if self.fail_snapshot {
            return Err(CuError::Backend("假桌面被设置为抓取失败".into()));
        }
        self.probes += 1;
        Ok(LightState {
            width: self.width,
            height: self.height,
            window: self.window_meta(),
            dpi_scale: 1.0,
            minimized: false,
            nodes: self.node_snapshots(),
            cursor: self.cursor,
        })
    }

    fn target_foreground(&self) -> bool {
        self.target_in_foreground
    }

    fn ensure_foreground_window(&mut self) {
        self.foreground_restore_calls += 1;
    }

    fn poll_user_input(&mut self) -> bool {
        self.user_input.load(Ordering::Relaxed)
    }

    fn as_memory_mut(&mut self) -> Option<&mut MemoryBackend> {
        Some(self)
    }

    fn background_click(
        &mut self,
        index: usize,
        _x: i32,
        _y: i32,
        _button: MouseButton,
        _count: u32,
        prefer_uia: bool,
    ) -> CuResult<&'static str> {
        if index >= self.nodes.len() {
            return Err(CuError::RefOutOfRange {
                ref_id: format!("@{index}"),
            });
        }
        // 后台语义点击：只改焦点/状态，不动真实光标。
        for (i, node) in self.nodes.iter_mut().enumerate() {
            node.focused = i == index;
        }
        self.background_ops.push(format!("click:{index}"));
        Ok(if prefer_uia { "uia" } else { "postmessage" })
    }

    fn background_point_click(
        &mut self,
        x: i32,
        y: i32,
        _button: MouseButton,
        _count: u32,
    ) -> CuResult<&'static str> {
        // 后台点位点击：只更新节点状态，不动真实光标（self.cursor 保持不变）。
        let hit = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.role != "window" && n.contains(x, y))
            .map(|(i, _)| i)
            .next_back();
        for (index, node) in self.nodes.iter_mut().enumerate() {
            node.focused = hit == Some(index);
        }
        self.background_ops.push(format!("pointclick:{x},{y}"));
        Ok("postmessage")
    }

    fn background_type(&mut self, index: Option<usize>, text: &str) -> CuResult<&'static str> {
        match index {
            Some(i) if i < self.nodes.len() => {
                for (n, node) in self.nodes.iter_mut().enumerate() {
                    node.focused = n == i;
                }
                self.nodes[i].value = Some(text.to_string());
                self.background_ops.push(format!("value:{i}"));
                Ok("uia-value")
            }
            _ => {
                self.typed.push_str(text);
                self.background_ops.push("type".into());
                Ok("background-text")
            }
        }
    }

    fn background_key(&mut self, keys: &str) -> CuResult<&'static str> {
        self.keys.push(keys.to_string());
        self.background_ops.push(format!("key:{keys}"));
        Ok("postmessage")
    }

    fn background_scroll(
        &mut self,
        _index: Option<usize>,
        x: i32,
        y: i32,
        dx: i32,
        dy: i32,
    ) -> CuResult<&'static str> {
        self.background_ops.push(format!("scroll:{x},{y},{dx},{dy}"));
        Ok("postmessage")
    }

    fn background_drag(&mut self, from: Point, to: Point) -> CuResult<&'static str> {
        self.background_ops
            .push(format!("drag:{},{}->{},{}", from.x, from.y, to.x, to.y));
        Ok("postmessage")
    }
}

/// 以固定间隔采样，直到连续两次指纹相同（或超时）。
pub async fn wait_stable<B: CuBackend + ?Sized>(
    backend: &mut B,
    include_screenshot: bool,
    max_ms: u64,
    interval_ms: u64,
) -> CuResult<(Snapshot, bool)> {
    let start = Instant::now();
    let mut last = backend.snapshot(include_screenshot)?;
    // 真桌面后端：一次实时 UIA/截屏读完就是当前帧（snapshot 自带 stable=true），
    // 不再循环等两次一致快照（否则 Observe/Screenshot 动辄 3-4 秒）。
    if backend.backend_kind() == "pointer" {
        return Ok((last, true));
    }
    let mut previous = last.fingerprint();
    while start.elapsed().as_millis() < max_ms as u128 {
        tokio::time::sleep(Duration::from_millis(interval_ms)).await;
        let next = backend.snapshot(include_screenshot)?;
        let fingerprint = next.fingerprint();
        if fingerprint == previous {
            return Ok((next, true));
        }
        previous = fingerprint;
        last = next;
    }
    Ok((last, false))
}
