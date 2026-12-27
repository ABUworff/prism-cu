//! 常驻 CU 会话引擎（协议§3 的会话语义实现）。
//!
//! 设计要点（与旧版「每步换快照、每步全量 wait_stable」的根本区别）：
//! 1. **稳定 ref 命名空间**：缓存 `ns`（初始 `"s0"`）与每个元素的 `uid`。
//!    树结构不变（节点数相同且逐位 role 相同）→ 保留全部 uid，只刷新属性/坐标；
//!    结构真实变化 → 滚动 `ns = "s{n}"` 并重分配 uid（0..n-1），旧 ref 才失效。
//!    最小化 / 移动 / 缩放 / 还原 / 跨屏 DPI **不滚动 ns、不换 uid**。
//! 2. **缓存 + 轻量校验**：非 Observe/Screenshot 且未显式要求
//!    `wait_stable_ms` 的步骤，动作后只调 `backend.light_check()`；首次物化
//!    （`snapshot(false)`）单独计时到 `first_materialize_ms`，`elapsedMs` 如实包含。
//! 3. **用户接管让出**与 **防无效点击**在动作执行前判定；
//!    视觉兜底直接回传截图，由多模态模型自行定位，不产出 ref / `element.fallback`。
//!
//! 事件字段严格按协议规范 与协议，不新增未定义字段。

use crate::backend::{
    snapshot_fingerprint, wait_stable, CuBackend, LightState, NodeSnapshot, Snapshot, WindowMeta,
};
use crate::error::{CuError, CuResult};
use crate::events;
use base64::Engine;
use prism_shared::{Action, Element, MouseButton, Observation, Point, Target};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// 最多保留的历史快照数（`diffFrom` 只回溯最近几步，避免会话无限膨胀）。
const MAX_PAST_SNAPSHOTS: usize = 8;
/// 用户接管等待的轮询间隔（毫秒）。
const YIELD_POLL_MS: u64 = 20;
/// 事件里 `targetTitle` 的最大字符数（协议规范.4.2）。
const TITLE_MAX_CHARS: usize = 80;
/// `step.failed.message` 的最大字符数（面向日志，避免把长错误无限写进事件）。
const MESSAGE_MAX_CHARS: usize = 200;

/// 调用方希望使用的执行通道。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeHint {
    /// auto：目标不在前台/最小化且动作可后台化时自动转后台语义路径。
    Auto,
    /// 强制 pointer（前台光标/输入）。
    Pointer,
    /// 强制后台语义（UIA / PostMessage）。
    Background,
}

/// 批量内步骤的标记（`prism-batch` 用）：`run_action` 在 `step.begin` 之后立刻发 `batch.step`。
#[derive(Debug, Clone)]
pub struct BatchTag {
    pub batch_id: String,
    pub index: usize,
    pub total: usize,
}

/// 单步选项。
#[derive(Debug, Clone)]
pub struct StepOptions {
    /// 0 = 轻量校验；>0 = 显式完整 `wait_stable` 上限。
    pub wait_stable_ms: u64,
    /// 执行通道提示。
    pub mode: ModeHint,
    /// 后台点击优先走 UIA（`mode=uia`）。
    pub prefer_uia: bool,
    /// 批量内步骤标签：在 `step.begin` 之后立刻发 `batch.step`。
    pub batch: Option<BatchTag>,
}

impl Default for StepOptions {
    fn default() -> Self {
        Self {
            wait_stable_ms: 0,
            mode: ModeHint::Auto,
            prefer_uia: false,
            batch: None,
        }
    }
}

/// 一个动作步骤的结果（含本次合并后的缓存元素；全量 elements 只在
/// `prism-look` / `prism-read` 返回给模型，工具层按需裁剪）。
#[derive(Debug, Clone)]
pub struct StepOutcome {
    /// 当前稳定命名空间 id（如 `"s0"`），不再每步递增。
    pub snapshot_id: String,
    /// observe / screenshot / click / double_click / move / drag / scroll / type / key / wait
    pub kind: &'static str,
    /// click 时 `"left"` / `"right"` / `"middle"`。
    pub button: Option<&'static str>,
    pub turn_id: String,
    pub step_seq: u64,
    /// `"pointer"` | `"background"`
    pub mode: &'static str,
    /// `"pointer"` | `"button-message"` | `"postmessage"` | `"uia"` | `"uia-value"`
    /// | `"background-text"` | `"wait"` | `"observe"` | `"screenshot"`。
    pub method: &'static str,
    /// 目标窗口矩形（DIP）。
    pub window: Option<WindowMeta>,
    pub dpi_scale: f64,
    pub cursor: Point,
    /// 缓存元素。
    pub elements: Vec<Element>,
    pub focused: Option<Element>,
    pub width: i32,
    pub height: i32,
    /// 动作前后目标窗口指纹是否变化。
    pub changed: bool,
    /// `"full"`（完整稳定校验）| `"lightweight"`（缓存 + 轻量校验）。
    pub verified: &'static str,
    pub stable: bool,
    pub elapsed_ms: u64,
    /// 本步解析出的动作目标点（DIP）；无点动作为 None。
    pub point: Option<(i32, i32)>,
    /// 目标窗口标题（≤80 字符）。
    pub target_title: Option<String>,
    /// 仅 observe/screenshot（base64 PNG）。
    pub screenshot: Option<String>,
    pub at: i64,
    /// 轻量校验失败时的原因（保留缓存，不伪造结果）。
    pub verify_error: Option<String>,
}

/// 历史账本记录（保持旧字段形状）。
#[derive(Debug, Clone)]
pub struct StepRecord {
    pub action: Action,
    pub snapshot_id: String,
    pub elapsed_ms: u64,
    pub ok: bool,
    pub detail: Option<String>,
}

/// 防无效点击 guard：同一目标键连续无变化点击计数。
#[derive(Debug, Clone)]
struct ClickGuard {
    key: String,
    hits: u32,
}

/// 单例会话：持有唯一 `CuBackend`，串行执行动作并维护稳定 ref 缓存。
pub struct Session {
    backend: Box<dyn CuBackend>,
    /// 会话 id：事件流与账本共用（`cu_<pid>_<seq>`）。
    session_id: String,

    /* -------------------------------- 稳定 ref 缓存 -------------------------------- */
    /// 当前稳定命名空间（`s0` / `s1` …）。
    ns: String,
    /// `ns` 的滚动计数（0 = s0）。
    ns_counter: u64,
    /// 下一个可分配的 uid（视觉元素与滚动后重分配用）。
    next_uid: u32,
    /// 树元素个数（`elements` 的前 `tree_len` 项是树元素，其后是视觉元素）。
    tree_len: usize,
    /// 是否已完成首次全量物化（之前 `current_snapshot_id()` 为 None）。
    materialized: bool,
    /// 首次整树物化单独计时（毫秒）。
    first_materialize_ms: Option<u64>,
    /// 缓存元素：树元素在前（顺序 = NodeSnapshot.index），视觉元素追加在尾部。
    elements: Vec<Element>,
    /// 与 `elements` 一一对应的 uid（`id = "@{ns}:{uid}"`）。
    uids: Vec<u32>,
    cursor: Point,
    window: Option<WindowMeta>,
    dpi_scale: f64,
    minimized: bool,
    width: i32,
    height: i32,
    /// 截图覆盖的屏幕物理像素矩形；标注时用它把元素坐标映射到截图像素。
    screenshot_frame: Option<(i32, i32, i32, i32)>,

    /* ---------------------------------- 轮次 / 账本 ---------------------------------- */
    session_started: bool,
    turn_counter: u64,
    turn_id: Option<String>,
    step_seq: u64,
    last_step_done: Option<Instant>,
    turn_idle_ms: u64,
    history: Vec<StepRecord>,
    /// 最近若干快照的元素，供 `diffFrom` 使用；超出后丢最旧的。
    past: VecDeque<(String, Vec<Element>)>,

    /* ------------------------------------- 调优 ------------------------------------- */
    max_wait_ms: u64,
    interval_ms: u64,
    invalid_click_threshold: u32,
    last_click: Option<ClickGuard>,
    cursor_hint: Option<String>,
    /// 后台输入目标下标（本步有效）：配合 ValuePattern 免焦点写入，不抢前台焦点。
    input_target_index: Option<usize>,
    yield_debounce_ms: u64,
    yield_timeout_ms: u64,
}

impl Session {
    pub fn new(backend: Box<dyn CuBackend>) -> Self {
        let session_id = events::next_session_id();
        events::set_session_id(&session_id);
        Self {
            backend,
            session_id,
            ns: "s0".to_string(),
            ns_counter: 0,
            next_uid: 0,
            tree_len: 0,
            materialized: false,
            first_materialize_ms: None,
            elements: Vec::new(),
            uids: Vec::new(),
            cursor: Point::default(),
            window: None,
            dpi_scale: 1.0,
            minimized: false,
            width: 0,
            height: 0,
            screenshot_frame: None,
            session_started: false,
            turn_counter: 0,
            turn_id: None,
            step_seq: 0,
            last_step_done: None,
            turn_idle_ms: 2_000,
            history: Vec::new(),
            past: VecDeque::new(),
            max_wait_ms: 1_500,
            interval_ms: 20,
            invalid_click_threshold: 3,
            last_click: None,
            cursor_hint: None,
            input_target_index: None,
            yield_debounce_ms: 800,
            yield_timeout_ms: 10_000,
        }
    }

    pub fn memory() -> Self {
        Self::new(Box::new(crate::backend::MemoryBackend::new()))
    }

    pub fn with_timing(mut self, max_wait_ms: u64, interval_ms: u64) -> Self {
        self.max_wait_ms = max_wait_ms.max(interval_ms);
        self.interval_ms = interval_ms.max(1);
        self
    }

    /// 距上一步结束空闲超过该值（毫秒）时，下一步视为新一轮（默认 2000）。
    pub fn with_turn_idle_ms(mut self, ms: u64) -> Self {
        self.turn_idle_ms = ms;
        self
    }

    /// 防无效点击阈值（默认 1：前 1 次无变化点击后，第 2 次起拦截）。
    pub fn with_invalid_click_threshold(mut self, hits: u32) -> Self {
        self.invalid_click_threshold = hits;
        self
    }

    /// 用户接管后判定「连续无输入」的去抖窗口（毫秒，默认 800）。
    pub fn with_yield_debounce_ms(mut self, ms: u64) -> Self {
        self.yield_debounce_ms = ms;
        self
    }

    /// 用户接管等待的总超时（毫秒，默认 10_000）。
    pub fn with_yield_timeout_ms(mut self, ms: u64) -> Self {
        self.yield_timeout_ms = ms;
        self
    }

    pub fn backend(&self) -> &dyn CuBackend {
        self.backend.as_ref()
    }

    pub fn backend_mut(&mut self) -> &mut dyn CuBackend {
        self.backend.as_mut()
    }

    pub fn history(&self) -> &[StepRecord] {
        &self.history
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// 首次全量物化耗时（毫秒）；尚未物化为 None。
    pub fn first_materialize_ms(&self) -> Option<u64> {
        self.first_materialize_ms
    }

    /// 当前轮次 id（尚未开始任何步骤为 None）。
    pub fn turn_id(&self) -> Option<&str> {
        self.turn_id.as_deref()
    }

    /// 当前轮内最近一步的步序（尚未开始为 0）。
    pub fn step_seq(&self) -> u64 {
        self.step_seq
    }

    /// 主动收尾当前轮次：下一轮动作立即开启新 turn，不等空闲超时。
    pub fn finish_turn(&mut self) {
        self.turn_id = None;
        self.step_seq = 0;
        self.last_step_done = None;
    }

    /// 当前稳定 ref 命名空间（`s0` / `s1` …）；未物化前为 None。
    pub fn current_snapshot_id(&self) -> Option<&str> {
        if self.materialized {
            Some(self.ns.as_str())
        } else {
            None
        }
    }

    /// 后端类型：`memory` / `pointer` / `uia`，健康状态与回包都如实带出。
    pub fn backend_kind(&self) -> &'static str {
        self.backend.backend_kind()
    }

    /// 最近一次校验读到的 DPI 缩放（无快照时为 1.0）。
    pub fn dpi_scale(&self) -> f64 {
        self.dpi_scale
    }

    /// 最近一次校验读到的目标窗口（DIP）。
    pub fn window(&self) -> Option<&WindowMeta> {
        self.window.as_ref()
    }

    /// 最近一次截图的屏幕物理像素矩形 `(x, y, w, h)`。
    pub fn screenshot_frame(&self) -> Option<(i32, i32, i32, i32)> {
        self.screenshot_frame
    }

    /// 已绑定的目标窗口元数据（无需先抓快照）。
    pub fn target_window(&self) -> Option<WindowMeta> {
        self.backend.target_window()
    }

    /// 目标窗口当前是否最小化；坐标仍是「还原后」的屏幕位置。
    pub fn is_minimized(&self) -> bool {
        self.backend.is_minimized()
    }

    /// 是否已切到后台投递（UIA / PostMessage）。
    pub fn is_background(&self) -> bool {
        self.backend.is_background()
    }

    /// 绑定后台目标；不激活窗口、不动光标。
    pub fn attach(&mut self, pid: u32, hwnd: Option<u64>, background: bool) -> CuResult<()> {
        self.backend.attach(pid, hwnd, background)
    }

    /// 窗口移动 / 缩放 / 最小化后，用同一目标重读并原地更新坐标；
    /// **不滚动 ns、不换 uid**，旧 ref 继续可用。
    pub fn refresh_geometry_if_needed(&mut self) -> CuResult<bool> {
        if !self.materialized {
            return Ok(false);
        }
        if !self.backend.geometry_changed() {
            return Ok(false);
        }
        self.refresh_geometry()
    }

    /// 强制重定位（`prism-locate` 用），即使几何没变也重读一次；同样不滚动 ns。
    pub fn refresh_geometry_now(&mut self) -> CuResult<bool> {
        if !self.materialized {
            return Ok(false);
        }
        self.refresh_geometry()
    }

    /// 重读几何并**原位**更新元素坐标（不滚动 ns、不换 uid）。
    fn refresh_geometry(&mut self) -> CuResult<bool> {
        if !self.materialized {
            return Ok(false);
        }
        let old_window = self.window.clone();
        let snapshot = match self.backend.snapshot(false) {
            Ok(snapshot) => snapshot,
            Err(err) => {
                // 最小化时很多应用抓不到 DWM 帧；保留旧坐标 + 还原位置偏移，
                // 不能因为「读不到新帧」就把已经能用的坐标清空。
                if self.minimized || self.backend.is_minimized() {
                    if let Some((nx, ny, nw, nh, minimized)) = self.backend.live_geometry() {
                        let delta = old_window
                            .as_ref()
                            .map(|w| (nx - w.x, ny - w.y))
                            .unwrap_or((0, 0));
                        for element in self.elements.iter_mut() {
                            if element.w > 0 && element.h > 0 {
                                element.x += delta.0;
                                element.y += delta.1;
                            }
                        }
                        if let Some(window) = self.window.as_mut() {
                            window.x = nx;
                            window.y = ny;
                            window.w = nw;
                            window.h = nh;
                        }
                        self.minimized = minimized;
                        self.backend.acknowledge_geometry();
                    }
                    return Ok(false);
                }
                return Err(err);
            }
        };
        let delta = window_delta(old_window.as_ref(), snapshot.window.as_ref());
        let mut nodes = snapshot.nodes.clone();
        // 窗口刚移动时 UIA 返回的 BoundingRectangle 可能还是旧坐标（WinUI 异步刷新）：
        // 同位置 role 一致且坐标完全没变时，按窗口位移补偿，避免旧坐标被当成新位置。
        if !snapshot.minimized && (delta.0 != 0 || delta.1 != 0) {
            for (i, node) in nodes.iter_mut().enumerate() {
                if let Some(old) = self.elements.get(i) {
                    if old.role == node.role
                        && node.w > 0
                        && node.h > 0
                        && node.x == old.x
                        && node.y == old.y
                    {
                        node.x += delta.0;
                        node.y += delta.1;
                    }
                }
                if node.w <= 0 && node.h <= 0 {
                    node.x += delta.0;
                    node.y += delta.1;
                }
            }
        }
        self.update_geometry_in_place(
            &nodes,
            snapshot.minimized,
            delta,
            snapshot.window.as_ref(),
        );
        let mut absorb = snapshot;
        absorb.nodes = nodes;
        self.absorb_snapshot_state(&absorb);
        Ok(true)
    }

    /// 兼容旧入口：按当前缓存的下标触发后台点击。
    pub fn background_click(
        &mut self,
        index: usize,
        button: MouseButton,
        count: u32,
        prefer_uia: bool,
    ) -> CuResult<&'static str> {
        let (x, y) = self
            .element_center(index as u32)
            .ok_or_else(|| CuError::RefOutOfRange {
                ref_id: format!("@{index}"),
            })?;
        self.backend
            .background_click(index, x, y, button, count, prefer_uia)
    }

    pub fn background_type(&mut self, index: Option<usize>, text: &str) -> CuResult<&'static str> {
        self.backend.background_type(index, text)
    }

    pub fn background_key(&mut self, keys: &str) -> CuResult<&'static str> {
        self.backend.background_key(keys)
    }

    pub fn current_elements(&self) -> &[Element] {
        self.elements.as_slice()
    }

    /// 取历史快照的元素（`diffFrom` 用）；过期或不存在返回 None。
    pub fn past_elements(&self, snapshot_id: &str) -> Option<&[Element]> {
        self.past
            .iter()
            .find(|(id, _)| id == snapshot_id)
            .map(|(_, elements)| elements.as_slice())
    }

    /// 元素中心点（按缓存下标；兼容旧入口）。
    pub fn element_center(&self, index: u32) -> Option<(i32, i32)> {
        self.elements.get(index as usize).map(Element::center)
    }

    /// 最近一次校验读到的光标位置（DIP）。
    /// 设置下一次 `step.begin` 携带的显式光标样式提示（消费一次即清除）。
    pub fn set_cursor_hint(&mut self, hint: Option<String>) {
        self.cursor_hint = hint;
    }

    /// 设置本步后台输入/按键的目标元素下标（不调用 UIA SetFocus，不抢前台焦点）。
    pub fn set_input_target_index(&mut self, index: Option<usize>) {
        self.input_target_index = index;
    }

    /// 绑定目标当前是否在前台。
    pub fn target_is_foreground(&self) -> bool {
        self.backend.target_foreground()
    }

    pub fn cursor(&self) -> (i32, i32) {
        (self.cursor.x, self.cursor.y)
    }

    /// 仅供主进程确认路径恢复绑定窗口；普通模型动作不能调用。
    pub async fn restore_target(&mut self) -> CuResult<()> {
        self.backend.restore_target()
    }

    /// UIA 设焦点（不动光标）；失败必须如实返回错误，不得伪成功。
    pub async fn focus_index(&mut self, index: u32) -> CuResult<()> {
        self.backend.focus(index as usize)
    }

    /* ---------------------------------- 稳定 ref 解析 ---------------------------------- */

    /// 解析 ref 得到 `Element.index`（= 树下标，后台语义动作用）。
    ///
    /// 缓存为空 → `RefNotFound`；解析失败 → `RefOutOfRange`；
    /// 命名空间不等于当前 ns → `StaleRef`；同 ns 但 id 不存在 → `RefOutOfRange`。
    pub fn ref_index_of(&self, ref_id: &str) -> CuResult<usize> {
        let element = self.element_of_ref(ref_id)?;
        Ok(element.index as usize)
    }

    /// 取 ref 对应的缓存元素；失效规则同 `ref_index_of`。
    pub fn element_of_ref(&self, ref_id: &str) -> CuResult<&Element> {
        if !self.materialized {
            return Err(CuError::RefNotFound);
        }
        let (ns, _index) = prism_shared::parse_element_ref(ref_id).ok_or_else(|| {
            CuError::RefOutOfRange {
                ref_id: ref_id.to_string(),
            }
        })?;
        if ns != self.ns.as_str() {
            return Err(CuError::StaleRef {
                ref_id: ref_id.to_string(),
                snapshot: ns.to_string(),
                current: self.ns.clone(),
            });
        }
        self.elements.iter().find(|e| e.id == ref_id).ok_or_else(|| {
            CuError::RefOutOfRange {
                ref_id: ref_id.to_string(),
            }
        })
    }

    /// 解析目标点：元素引用走稳定 ref → 元素中心；坐标直接透传。
    fn resolve_target(&self, target: &Target) -> CuResult<(i32, i32)> {
        match target {
            Target::Point { x, y } => Ok((*x, *y)),
            Target::ElementRef { ref_id } => {
                let element = self.element_of_ref(ref_id)?;
                Ok(element.center())
            }
        }
    }

    /* ------------------------------------- 一步生命周期 ------------------------------------- */

    /// 完整一步：冻结/取消检查 → 轮次与步序 → 首次物化 → 几何同步 → 事件 →
    /// 用户接管 → 防无效点击 → 执行（在途守卫）→ 校验（full / lightweight）→ step.applied。
    pub async fn run_action(&mut self, action: Action, opts: StepOptions) -> CuResult<StepOutcome> {
        let started = Instant::now();
        let kind = action_kind(&action);

        // 1. 冻结：不发 step.begin，只发 step.failed{YIELDED}。
        if events::is_frozen() {
            let message = "会话已冻结：等待用户确认恢复";
            self.emit_step_failed(kind, "YIELDED", message, None, None);
            self.record_failure(&action, message, started);
            return Err(CuError::Yielded {
                reason: "会话已冻结，等待用户确认恢复".into(),
            });
        }

        // 2. 取消标记：消费一次，让路。
        if events::take_cancelled() {
            let turn = self.turn_id.clone();
            self.emit_step_yielded(kind, "esc", turn.as_deref(), None);
            self.record_failure(&action, "用户按 Esc 中止了桌面操作", started);
            return Err(CuError::Yielded {
                reason: "用户按 Esc 中止了桌面操作".into(),
            });
        }

        // 2.5 确认这一步真正进入执行：复位上一轮结束去重标记（取消/急停后再继续也能正常收尾）。
        events::reset_session_end_guard();

        // 3. 轮次 / 步序：首次 / resume 后 / 上步结束空闲 > turn_idle_ms → 新轮。
        let resumed = events::take_resumed();
        let idle_expired = self
            .last_step_done
            .map(|t| t.elapsed() > Duration::from_millis(self.turn_idle_ms))
            .unwrap_or(true);
        if self.turn_id.is_none() || resumed || idle_expired {
            self.turn_counter += 1;
            self.turn_id = Some(format!("t{}", self.turn_counter));
            self.step_seq = 0;
        }
        self.step_seq += 1;
        let turn_id = self
            .turn_id
            .clone()
            .unwrap_or_else(|| "t1".to_string());
        let step_seq = self.step_seq;
        events::set_turn(&turn_id, step_seq);

        // 4. session.start 只发一次。
        if !self.session_started {
            self.session_started = true;
            events::emit(
                "session.start",
                json!({
                    "sessionId": self.session_id,
                    "backend": self.backend.backend_kind(),
                    "turnId": turn_id,
                }),
            );
        }

        // 5. 首次全量物化（单独计时；elapsedMs 如实包含）。
        //    带 ElementRef 的动作在尚未物化时不悄悄建基线：模型还没 observe/look 过，
        //    所谓 ref 没有来源，必须按「无可用快照」报 REF_NOT_FOUND（交给 execute 的
        //    element_of_ref 判定），否则猜测的 @s0:1 会意外命中自动物化的元素。
        if !self.materialized && !action_uses_element_ref(&action) {
            if let Err(err) = self.try_materialize() {
                self.finish_step_failure(&action, &err.to_string(), started);
                self.emit_step_failed(
                    kind,
                    err.event_code(),
                    &err.to_string(),
                    Some(&turn_id),
                    Some(step_seq),
                );
                return Err(err);
            }
        }

        // 5.5 只有显式 mode=pointer 才允许拉起最小化/隐藏窗口并带到前台；
        // auto 与 background 绝不还原最小化窗口、绝不抢用户前台焦点。
        if opts.mode == ModeHint::Pointer
            && !self.backend.is_background()
            && !self.backend.foreground_guard_enabled()
        {
            self.backend.ensure_foreground_window();
        }

        // 6. 几何同步：变了才重读并原位合并（不滚动 ns）。
        if self.backend.geometry_changed() {
            if let Err(err) = self.refresh_geometry() {
                self.finish_step_failure(&action, &err.to_string(), started);
                self.emit_step_failed(
                    kind,
                    err.event_code(),
                    &err.to_string(),
                    Some(&turn_id),
                    Some(step_seq),
                );
                return Err(err);
            }
        }

        // 7. 解析动作目标点与计划通道。
        // 输入/按键：优先取真实插入符（caret）位置（覆盖层光标跑到真正输入的地方），
        // 读不到再退回焦点控件中心。
        let point = if matches!(action, Action::Type { .. } | Action::Key { .. }) {
            self.backend.caret_point().or_else(|| self.action_point(&action))
        } else {
            self.action_point(&action)
        };
        let mut mode: &'static str = self.planned_mode(&action, &opts);

        // 8. step.begin（+ 批量进度）。
        let cursor_hint = self.cursor_hint.take();
        if !matches!(action, Action::Type { .. }) {
            self.input_target_index = None;
        }
        self.emit_step_begin(&action, kind, point, &turn_id, step_seq, mode, cursor_hint);
        if let Some(tag) = &opts.batch {
            events::emit(
                "batch.step",
                json!({
                    "sessionId": self.session_id,
                    "turnId": turn_id,
                    "batchId": tag.batch_id,
                    "index": tag.index,
                    "total": tag.total,
                    "stepSeq": step_seq,
                    "kind": kind,
                }),
            );
        }

        // 9. 用户接管：让出 → 等静默 → 自动恢复 → 继续执行本步（同一 stepSeq）。
        // 后台步骤与前台防抢模式下不因物理鼠标移动让路：用户正常用鼠标不应打断 agent 操作。
        if !self.backend.foreground_guard_enabled()
            && mode != "background"
            && !self.backend.is_background()
            && self.backend.poll_user_input()
        {
            self.emit_step_yielded(kind, "user-input", Some(&turn_id), Some(step_seq));
            match self.wait_user_idle().await {
                Ok(()) => {}
                Err(err) => {
                    self.finish_step_failure(&action, &err.to_string(), started);
                    return Err(err);
                }
            }
            events::request_resume("auto");
        }

        // 10. 防无效点击：同键且 hits >= threshold → 拦截，不执行动作。
        let is_click = matches!(action, Action::Click { .. } | Action::DoubleClick { .. });
        let click_key = if is_click {
            self.click_target_key(&action)
        } else {
            None
        };
        if let Some(key) = &click_key {
            if let Some(guard) = &self.last_click {
                if guard.key == *key && guard.hits >= self.invalid_click_threshold {
                    let message =
                        "同一目标连续无变化，已拦截重复点击；请先 prism-look 或更换目标后重试";
                    let err = CuError::InvalidClickSuppressed {
                        message: message.to_string(),
                    };
                    self.finish_step_failure(&action, message, started);
                    self.emit_step_failed(
                        kind,
                        err.event_code(),
                        message,
                        Some(&turn_id),
                        Some(step_seq),
                    );
                    return Err(err);
                }
            }
        }

        // 动作前指纹（用于 changed 判定）。
        let before_fp = self.cache_fingerprint();

        // 11. 在途守卫内执行动作。
        let mut method: &'static str = "pointer";
        let exec_result = {
            let _in_flight = events::enter_in_flight();
            self.execute(
                &action,
                &mut mode,
                &mut method,
                &opts,
                &turn_id,
                step_seq,
            )
            .await
        };
        if let Err(err) = exec_result {
            if events::is_frozen() || events::take_cancelled() {
                self.emit_step_yielded(kind, "esc", Some(&turn_id), Some(step_seq));
                events::flush_pending_session_end();
                self.finish_step_failure(&action, "用户按 Esc 中止了桌面操作", started);
                return Err(CuError::Yielded {
                    reason: "用户按 Esc 中止了桌面操作".into(),
                });
            }
            if matches!(err, CuError::Yielded { .. }) && !self.backend.foreground_guard_enabled() {
                self.emit_step_yielded(kind, "user-input", Some(&turn_id), Some(step_seq));
                let _ = self.wait_user_idle().await;
                events::request_resume("auto");
                self.finish_step_failure(&action, &err.to_string(), started);
                return Err(err);
            }
            self.emit_step_failed(
                kind,
                err.event_code(),
                &err.to_string(),
                Some(&turn_id),
                Some(step_seq),
            );
            self.finish_step_failure(&action, &err.to_string(), started);
            return Err(err);
        }

        // 12. 校验：full（Observe/Screenshot 或显式 wait_stable_ms）vs lightweight。
        let include_screenshot = matches!(action, Action::Observe | Action::Screenshot);
        let full = include_screenshot || opts.wait_stable_ms > 0;
        let verified: &'static str;
        let stable: bool;
        let changed: bool;
        let mut verify_error: Option<String> = None;
        let mut screenshot: Option<String> = None;
        let mut structure_rolled = false;

        if full {
            let wait_ms = if opts.wait_stable_ms > 0 {
                opts.wait_stable_ms
            } else {
                self.max_wait_ms
            };
            let result = wait_stable(
                self.backend.as_mut(),
                include_screenshot,
                wait_ms,
                self.interval_ms,
            )
            .await;
            let (snapshot, is_stable) = match result {
                Ok(pair) => pair,
                Err(err) => {
                    self.finish_step_failure(&action, &err.to_string(), started);
                    self.emit_step_failed(
                        kind,
                        err.event_code(),
                        &err.to_string(),
                        Some(&turn_id),
                        Some(step_seq),
                    );
                    return Err(err);
                }
            };
            changed = snapshot_fingerprint(&snapshot) != before_fp;
            structure_rolled = self.apply_full_snapshot(&snapshot);
            if include_screenshot {
                screenshot = snapshot
                    .screenshot
                    .as_ref()
                    .map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes));
            }
            verified = "full";
            stable = is_stable;
        } else {
            match self.backend.light_check() {
                Ok(light) => {
                    changed = light.fingerprint() != before_fp;
                    structure_rolled = self.apply_light(&light);
                }
                Err(err) => {
                    // 保留缓存，不伪造 changed；原因写进 verify_error。
                    changed = false;
                    verify_error = Some(err.to_string());
                }
            }
            verified = "lightweight";
            stable = false;
        }

        // 防无效点击 guard 更新：有变化 → hits=0；无变化同键 → hits+=1；换键 → hits=1；
        // 结构滚动 / 任意非点击动作 → 清空 guard。
        if structure_rolled || !is_click {
            self.last_click = None;
        } else if let Some(key) = click_key {
            match &mut self.last_click {
                Some(guard) if guard.key == key => {
                    if changed {
                        guard.hits = 0;
                    } else {
                        guard.hits += 1;
                    }
                }
                slot => {
                    *slot = Some(ClickGuard {
                        key,
                        hits: if changed { 0 } else { 1 },
                    });
                }
            }
        }

        // 13. step.applied + 账本 + 返回。
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let outcome = StepOutcome {
            snapshot_id: self.ns.clone(),
            kind,
            button: button_of(&action),
            turn_id: turn_id.clone(),
            step_seq,
            mode,
            method,
            window: self.window.clone(),
            dpi_scale: self.dpi_scale,
            cursor: self.cursor,
            elements: self.elements.clone(),
            focused: self.elements.iter().find(|e| e.focused).cloned(),
            width: self.width,
            height: self.height,
            changed,
            verified,
            stable,
            elapsed_ms,
            point,
            target_title: self
                .window
                .as_ref()
                .map(|w| truncate_chars(&w.title, TITLE_MAX_CHARS)),
            screenshot,
            at: crate::now_ms(),
            verify_error: verify_error.clone(),
        };

        events::emit(
            "step.applied",
            json!({
                "sessionId": self.session_id,
                "snapshotId": self.ns,
                "turnId": turn_id,
                "stepSeq": step_seq,
                "kind": kind,
                "mode": mode,
                "elapsedMs": elapsed_ms,
                "verified": verified,
                "stable": stable,
                "changed": changed,
                "window": self.window.as_ref().map(|w| json!({
                    "x": w.x, "y": w.y, "w": w.w, "h": w.h
                })),
                "dpiScale": self.dpi_scale,
            }),
        );

        self.past.push_back((self.ns.clone(), self.elements.clone()));
        while self.past.len() > MAX_PAST_SNAPSHOTS {
            self.past.pop_front();
        }
        self.history.push(StepRecord {
            action,
            snapshot_id: self.ns.clone(),
            elapsed_ms,
            ok: true,
            detail: verify_error,
        });
        self.last_step_done = Some(Instant::now());
        Ok(outcome)
    }

    /// 兼容包装（协议）：`step(action)`。
    /// Observe/Screenshot 用 `max_wait_ms` 做完整校验；其他动作走轻量校验。
    pub async fn step(&mut self, action: Action) -> CuResult<Observation> {
        let wait = if matches!(action, Action::Observe | Action::Screenshot) {
            self.max_wait_ms
        } else {
            0
        };
        self.step_observation(action, wait).await
    }

    /// 兼容包装（协议）：`step_with_wait(action, wait_ms)`。
    /// `wait_ms = 0` 表示轻量；Observe/Screenshot 传 0 时用 `max_wait_ms`。
    pub async fn step_with_wait(&mut self, action: Action, wait_ms: u64) -> CuResult<Observation> {
        let include_screenshot = matches!(action, Action::Observe | Action::Screenshot);
        let wait = if include_screenshot && wait_ms == 0 {
            self.max_wait_ms
        } else {
            wait_ms
        };
        self.step_observation(action, wait).await
    }

    async fn step_observation(&mut self, action: Action, wait_stable_ms: u64) -> CuResult<Observation> {
        let opts = StepOptions {
            wait_stable_ms,
            mode: ModeHint::Auto,
            prefer_uia: false,
            batch: None,
        };
        let outcome = self.run_action(action, opts).await?;
        Ok(Observation {
            snapshot_id: outcome.snapshot_id,
            at: outcome.at,
            elements: outcome.elements,
            screenshot: outcome.screenshot,
            width: outcome.width,
            height: outcome.height,
            cursor: outcome.cursor,
            stable: outcome.stable,
            elapsed_ms: outcome.elapsed_ms,
        })
    }

    /* --------------------------------------- 动作执行 --------------------------------------- */

    /// 在途守卫内执行动作本体；`mode` 可能从 pointer 切到 background，`method` 回填。
    async fn execute(
        &mut self,
        action: &Action,
        mode: &mut &'static str,
        method: &mut &'static str,
        opts: &StepOptions,
        turn_id: &str,
        step_seq: u64,
    ) -> CuResult<()> {
        self.backend.set_real_pointer(*mode == "pointer");
        match action {
            Action::Observe => {
                *method = "observe";
                Ok(())
            }
            Action::Screenshot => {
                *method = "screenshot";
                Ok(())
            }
            Action::Wait { ms } => {
                *method = "wait";
                let mut remaining = *ms;
                while remaining > 0 {
                    if events::is_frozen() || events::is_cancelled() {
                        return Err(CuError::Yielded {
                            reason: "等待被急停中断".into(),
                        });
                    }
                    if !self.backend.foreground_guard_enabled()
                        && *mode != "background"
                        && !self.backend.is_background()
                        && self.backend.poll_user_input()
                    {
                        self.emit_step_yielded("wait", "user-input", Some(turn_id), Some(step_seq));
                        self.wait_user_idle().await?;
                        events::request_resume("auto");
                    }
                    let chunk = remaining.min(20);
                    tokio::time::sleep(Duration::from_millis(chunk)).await;
                    remaining -= chunk;
                }
                Ok(())
            }
            Action::Click { target, button } => {
                self.execute_click(target, *button, 1, mode, method, opts)
            }
            Action::DoubleClick { target } => {
                self.execute_click(target, MouseButton::Left, 2, mode, method, opts)
            }
            Action::Move { target } => {
                let (x, y) = self.resolve_target(target)?;
                if *mode == "background"
                    || (!self.backend.target_foreground() && opts.mode == ModeHint::Auto)
                {
                    self.backend.move_to(x, y)?;
                    *mode = "background";
                    *method = "virtual-cursor";
                } else {
                    self.prepare_pointer_foreground(opts)?;
                    self.backend.move_to(x, y)?;
                    *mode = "pointer";
                    *method = "pointer";
                }
                Ok(())
            }
            Action::Drag { from, to } => {
                let (fx, fy) = self.resolve_target(from)?;
                let (tx, ty) = self.resolve_target(to)?;
                let mut background = *mode == "background";
                self.resolve_pointer_route(opts, &mut background)?;
                if background {
                    *method = self.backend.background_drag(
                        Point { x: fx, y: fy },
                        Point { x: tx, y: ty },
                    )?;
                    *mode = "background";
                } else {
                    self.backend
                        .drag(Point { x: fx, y: fy }, Point { x: tx, y: ty })?;
                    *mode = "pointer";
                    *method = "pointer";
                }
                Ok(())
            }
            Action::Scroll { target, dx, dy } => {
                let (index_opt, (x, y)) = match target {
                    Some(t) => {
                        let coords = self.resolve_target(t)?;
                        let index = match t {
                            Target::ElementRef { ref_id } => Some(self.ref_index_of(ref_id)?),
                            Target::Point { .. } => None,
                        };
                        (index, coords)
                    }
                    None => (None, (self.cursor.x, self.cursor.y)),
                };
                let mut background = *mode == "background";
                self.resolve_pointer_route(opts, &mut background)?;
                if background {
                    *method = self.backend.background_scroll(index_opt, x, y, *dx, *dy)?;
                    *mode = "background";
                } else {
                    self.backend.scroll(x, y, *dx, *dy)?;
                    *mode = "pointer";
                    *method = "pointer";
                }
                Ok(())
            }
            Action::Type { text } => {
                let mut background = *mode == "background";
                self.resolve_pointer_route(opts, &mut background)?;
                // 未指定 ref 的 auto 输入保持「在点击/插入符位置输入」语义：
                // 优先定向 WM_PASTE 到最近点击的原生编辑框（零焦点、不整框覆盖），
                // 非原生输入框再由后端在键盘守护下瞬时借道。带 ref 仍走后台按值写入。
                if background
                    && self.input_target_index.is_none()
                    && matches!(opts.mode, ModeHint::Auto)
                {
                    background = false;
                }
                if background {
                    let index = self.input_target_index.take().or_else(|| {
                        self.elements
                            .iter()
                            .find(|e| e.focused)
                            .map(|e| e.index as usize)
                    });
                    *method = self.backend.background_type(index, text)?;
                    *mode = "background";
                } else {
                    self.backend.type_text(text)?;
                    *mode = "pointer";
                    *method = "pointer";
                }
                Ok(())
            }
            Action::Key { keys } => {
                let mut background = *mode == "background";
                self.resolve_pointer_route(opts, &mut background)?;
                if background {
                    *method = self.backend.background_key(keys)?;
                    *mode = "background";
                } else {
                    self.backend.key(keys)?;
                    *mode = "pointer";
                    *method = "pointer";
                }
                Ok(())
            }
        }
    }

    /// 解析非前台时的 pointer 通道走向：auto 转后台；显式 pointer 在防抢模式下保留 pointer，
    /// 由后端借道器在执行时记录用户原前台、临时拉起目标并在结束后归还，避免路由层提前改写 prev_fg。
    fn resolve_pointer_route(
        &mut self,
        opts: &StepOptions,
        background: &mut bool,
    ) -> CuResult<()> {
        if *background || self.backend.target_foreground() {
            return Ok(());
        }
        if opts.mode == ModeHint::Pointer && self.backend.foreground_guard_enabled() {
            return Ok(());
        }
        if opts.mode == ModeHint::Auto {
            *background = true;
        }
        Ok(())
    }

    fn pointer_not_foreground_allowed(&self, opts: &StepOptions) -> bool {
        opts.mode == ModeHint::Pointer && self.backend.foreground_guard_enabled()
    }

    fn prepare_pointer_foreground(&mut self, opts: &StepOptions) -> CuResult<()> {
        let mut background = false;
        self.resolve_pointer_route(opts, &mut background)?;
        if background
            || (!self.backend.target_foreground() && !self.pointer_not_foreground_allowed(opts))
        {
            return Err(CuError::TargetNotForeground {
                title: self.foreground_title(),
            });
        }
        Ok(())
    }

    fn execute_click(
        &mut self,
        target: &Target,
        button: MouseButton,
        count: u32,
        mode: &mut &'static str,
        method: &mut &'static str,
        opts: &StepOptions,
    ) -> CuResult<()> {
        let mut background = *mode == "background";
        self.resolve_pointer_route(opts, &mut background)?;
        if !background
            && !self.backend.target_foreground()
            && !self.pointer_not_foreground_allowed(opts)
        {
            return Err(CuError::TargetNotForeground {
                title: self.foreground_title(),
            });
        }
        if background {
            match target {
                Target::ElementRef { ref_id } => {
                    let (index, x, y) = {
                        let element = self.element_of_ref(ref_id)?;
                        let (x, y) = element.center();
                        (element.index as usize, x, y)
                    };
                    *method = self.backend.background_click(
                        index,
                        x,
                        y,
                        button,
                        count,
                        opts.prefer_uia,
                    )?;
                }
                Target::Point { x, y } => {
                    *method = self.backend.background_point_click(*x, *y, button, count)?;
                }
            }
            *mode = "background";
        } else {
            let (x, y) = self.resolve_target(target)?;
            self.backend.click(x, y, button, count)?;
            *mode = "pointer";
            *method = "pointer";
        }
        Ok(())
    }

    /// 等待用户「连续 `yield_debounce_ms` 无输入」；期间遇到冻结/取消/总超时返回 `Yielded`。
    async fn wait_user_idle(&mut self) -> CuResult<()> {
        let start = Instant::now();
        let mut quiet_since = Instant::now();
        loop {
            if events::is_frozen() || events::is_cancelled() {
                return Err(CuError::Yielded {
                    reason: "用户接管等待期间收到急停".into(),
                });
            }
            if self.backend.poll_user_input() {
                quiet_since = Instant::now();
            } else if quiet_since.elapsed() >= Duration::from_millis(self.yield_debounce_ms) {
                return Ok(());
            }
            if start.elapsed() >= Duration::from_millis(self.yield_timeout_ms) {
                return Err(CuError::Yielded {
                    reason: "用户接管等待超时".into(),
                });
            }
            tokio::time::sleep(Duration::from_millis(YIELD_POLL_MS)).await;
        }
    }

    /* ---------------------------------------- 缓存合并 ---------------------------------------- */

    /// 首次物化：一次 `snapshot(false)` 原地建立 `s0` 缓存，单独计时。
    fn try_materialize(&mut self) -> CuResult<()> {
        if self.materialized {
            return Ok(());
        }
        let started = Instant::now();
        let snapshot = self.backend.snapshot(false)?;
        self.install_initial(&snapshot);
        self.first_materialize_ms = Some(started.elapsed().as_millis() as u64);
        self.materialized = true;
        Ok(())
    }

    fn install_initial(&mut self, snapshot: &Snapshot) {
        let ns = "s0".to_string();
        self.ns = ns.clone();
        self.ns_counter = 0;
        self.elements.clear();
        self.uids.clear();
        for node in &snapshot.nodes {
            let uid = node.index as u32;
            self.uids.push(uid);
            self.elements.push(element_from_node(node, &ns, uid));
        }
        self.tree_len = snapshot.nodes.len();
        self.next_uid = self
            .uids
            .iter()
            .copied()
            .max()
            .map(|max| max + 1)
            .unwrap_or(0)
            .max(self.tree_len as u32);
        self.absorb_snapshot_state(snapshot);
    }

    fn absorb_snapshot_state(&mut self, snapshot: &Snapshot) {
        self.width = snapshot.width;
        self.height = snapshot.height;
        self.window = snapshot.window.clone();
        self.dpi_scale = snapshot.dpi_scale;
        self.minimized = snapshot.minimized;
        self.cursor = snapshot.cursor;
        self.screenshot_frame = snapshot.screenshot_frame;
    }

    /// 完整校验快照合并（5.12 full 路径与几何刷新共用）。返回是否发生结构滚动（ns 变化）。
    fn apply_full_snapshot(&mut self, snapshot: &Snapshot) -> bool {
        let delta = window_delta(self.window.as_ref(), snapshot.window.as_ref());
        let rolled = if snapshot.minimized {
            // 最小化：不滚动 ns、不换 uid；树为空/不可信时按窗口位移平移。
            self.update_geometry_in_place(
                &snapshot.nodes,
                true,
                delta,
                snapshot.window.as_ref(),
            );
            false
        } else {
            self.merge_structure(&snapshot.nodes)
        };
        self.absorb_snapshot_state(snapshot);
        rolled
    }

    /// 轻量校验合并。返回是否发生结构滚动。
    fn apply_light(&mut self, light: &LightState) -> bool {
        let delta = window_delta(self.window.as_ref(), light.window.as_ref());
        let rolled = if light.minimized {
            self.update_geometry_in_place(&light.nodes, true, delta, light.window.as_ref());
            false
        } else if self.backend.backend_kind() == "pointer" && light.nodes.len() != self.tree_len {
            // 真桌面 UIA 树会抖动（例如 Win11 记事本悬停/聚焦时滚动条节点 ±1）：
            // 轻量步不因此滚动命名空间失效旧 ref，原位刷新已有元素；结构真实变化由完整 Observe 滚动。
            self.update_geometry_in_place(&light.nodes, false, delta, light.window.as_ref());
            false
        } else {
            self.merge_structure(&light.nodes)
        };
        self.width = light.width;
        self.height = light.height;
        self.window = light.window.clone();
        self.dpi_scale = light.dpi_scale;
        self.minimized = light.minimized;
        self.cursor = light.cursor;
        rolled
    }

    /// 非最小化时的标准合并：
    /// - 结构不变（节点数相同且逐位 role 相同）→ 保留全部 uid（含尾部视觉元素），只刷新属性；
    /// - 结构真实变化 → 滚动 `ns = s{n}`，重分配 uid（树 0..n-1，视觉接续），旧 ref 失效。
    fn merge_structure(&mut self, nodes: &[NodeSnapshot]) -> bool {
        let same = nodes.len() == self.tree_len
            && nodes.iter().enumerate().all(|(i, node)| {
                self.elements
                    .get(i)
                    .map(|element| element.role == node.role)
                    .unwrap_or(false)
            });
        if same {
            for (i, node) in nodes.iter().enumerate() {
                let uid = self.uids.get(i).copied().unwrap_or(node.index as u32);
                let element = element_from_node(node, &self.ns, uid);
                self.elements[i] = element;
            }
            return false;
        }

        // 结构真实变化：滚动命名空间并重分配 uid。
        self.ns_counter += 1;
        self.ns = format!("s{}", self.ns_counter);
        self.elements.clear();
        self.uids.clear();
        for (i, node) in nodes.iter().enumerate() {
            let uid = i as u32;
            self.uids.push(uid);
            self.elements.push(element_from_node(node, &self.ns, uid));
        }
        self.tree_len = nodes.len();
        self.next_uid = self.tree_len as u32;
        true
    }

    /// 原位几何更新（几何刷新 / 最小化场景）：**不滚动 ns、不换 uid**。
    /// - 同位置 role 一致且有可信框 → 原位刷新属性/坐标；
    /// - 最小化且取不到可信框 → 按窗口位移平移（保持相对窗口位置）。
    fn update_geometry_in_place(
        &mut self,
        nodes: &[NodeSnapshot],
        minimized: bool,
        delta: (i32, i32),
        window: Option<&WindowMeta>,
    ) {
        let rect = window.map(|w| (w.x, w.y, w.x + w.w, w.y + w.h));
        for i in 0..self.elements.len() {
            let fresh = if i < self.tree_len {
                nodes.get(i).filter(|node| {
                    node.role == self.elements[i].role
                        && node.w > 0
                        && node.h > 0
                        && (!minimized
                            || rect
                                .map(|(left, top, right, bottom)| {
                                    node.x + node.w > left
                                        && node.x < right
                                        && node.y + node.h > top
                                        && node.y < bottom
                                })
                                .unwrap_or(false))
                })
            } else {
                None
            };
            match fresh {
                Some(node) => {
                    let element = &mut self.elements[i];
                    element.x = node.x;
                    element.y = node.y;
                    element.w = node.w;
                    element.h = node.h;
                    element.name = node.name.clone();
                    element.value = node.value.clone();
                    element.enabled = node.enabled;
                    element.focused = node.focused;
                    element.depth = node.depth;
                }
                None if minimized && self.elements[i].w > 0 && self.elements[i].h > 0 => {
                    self.elements[i].x += delta.0;
                    self.elements[i].y += delta.1;
                }
                None => {}
            }
        }
    }

    /// 缓存侧指纹：与 `LightState::fingerprint` 完全同一字段顺序。
    fn cache_fingerprint(&self) -> u64 {
        let nodes: Vec<NodeSnapshot> = self
            .elements
            .iter()
            .enumerate()
            .filter(|(i, _)| *i < self.tree_len)
            .map(|(i, element)| NodeSnapshot {
                index: i,
                role: element.role.clone(),
                name: element.name.clone(),
                value: element.value.clone(),
                x: element.x,
                y: element.y,
                w: element.w,
                h: element.h,
                enabled: element.enabled,
                focused: element.focused,
                depth: element.depth,
            })
            .collect();
        LightState {
            width: self.width,
            height: self.height,
            window: self.window.clone(),
            dpi_scale: self.dpi_scale,
            minimized: self.minimized,
            nodes,
            cursor: self.cursor,
        }
        .fingerprint()
    }

    /* --------------------------------------- 事件与判定辅助 --------------------------------------- */

    fn planned_mode(&self, action: &Action, opts: &StepOptions) -> &'static str {
        match opts.mode {
            ModeHint::Background => "background",
            ModeHint::Pointer => "pointer",
            ModeHint::Auto => {
                if self.backend.is_background() {
                    "background"
                } else if !self.backend.target_foreground() && action_backgroundable(action) {
                    "background"
                } else {
                    "pointer"
                }
            }
        }
    }

    fn action_point(&self, action: &Action) -> Option<(i32, i32)> {
        match action {
            Action::Click { target, .. }
            | Action::DoubleClick { target }
            | Action::Move { target } => self.resolve_target(target).ok(),
            Action::Drag { from, .. } => self.resolve_target(from).ok(),
            // 输入/按键没有坐标参数：锚到当前焦点控件中心，让覆盖层 agent 光标跑到输入位置。
            Action::Type { .. } | Action::Key { .. } => self
                .elements
                .iter()
                .find(|e| e.focused)
                .map(|e| e.center()),
            Action::Scroll { target, .. } => match target {
                Some(t) => self.resolve_target(t).ok(),
                None => Some((self.cursor.x, self.cursor.y)),
            },
            _ => None,
        }
    }

    /// 防无效点击的目标键：成功解析的 ref 与其坐标归一为 `pt:x,y`（与点位点击同键）。
    fn click_target_key(&self, action: &Action) -> Option<String> {
        let target = match action {
            Action::Click { target, .. } => target,
            Action::DoubleClick { target } => target,
            _ => return None,
        };
        match target {
            Target::Point { x, y } => Some(format!("pt:{x},{y}")),
            Target::ElementRef { ref_id } => match self.element_of_ref(ref_id) {
                Ok(element) => {
                    let (x, y) = element.center();
                    Some(format!("pt:{x},{y}"))
                }
                Err(_) => Some(format!("ref:{ref_id}")),
            },
        }
    }

    fn foreground_title(&self) -> String {
        self.window
            .as_ref()
            .map(|w| w.title.clone())
            .or_else(|| self.backend.target_window().map(|w| w.title))
            .unwrap_or_default()
    }

    /// 事件里的 `targetTitle`：默认发（≤80 字符），`PRISM_CU_EVENT_TITLE=0` 时省略。
    fn event_target_title(&self) -> Option<String> {
        if std::env::var("PRISM_CU_EVENT_TITLE").ok().as_deref() == Some("0") {
            return None;
        }
        self.window
            .as_ref()
            .map(|w| truncate_chars(&w.title, TITLE_MAX_CHARS))
    }

    fn emit_step_begin(
        &self,
        action: &Action,
        kind: &str,
        point: Option<(i32, i32)>,
        turn_id: &str,
        step_seq: u64,
        mode: &'static str,
        cursor_hint: Option<String>,
    ) {
        let mut payload = json!({
            "sessionId": self.session_id,
            "kind": kind,
            "backend": self.backend.backend_kind(),
            "x": point.map(|p| p.0),
            "y": point.map(|p| p.1),
            "turnId": turn_id,
            "stepSeq": step_seq,
            "mode": mode,
            "window": self.window.as_ref().map(|w| json!({
                "x": w.x, "y": w.y, "w": w.w, "h": w.h
            })),
            "dpiScale": self.dpi_scale,
        });
        if let Some(button) = button_of(action) {
            payload["button"] = json!(button);
        }
        if let Some(hint) = cursor_hint.filter(|s| !s.trim().is_empty()) {
            payload["cursor"] = json!(hint);
        }
        let role_target = match action {
            Action::Click { target, .. }
            | Action::DoubleClick { target }
            | Action::Move { target } => Some(target),
            Action::Scroll { target, .. } => target.as_ref(),
            _ => None,
        };
        if let Some(Target::ElementRef { ref_id }) = role_target {
            if let Ok(el) = self.element_of_ref(ref_id) {
                payload["targetRole"] = json!(el.role);
            }
        }
        if let Some(title) = self.event_target_title() {
            payload["targetTitle"] = json!(title);
        }
        events::emit("step.begin", payload);
    }

    fn emit_step_failed(
        &self,
        kind: &str,
        code: &str,
        message: &str,
        turn_id: Option<&str>,
        step_seq: Option<u64>,
    ) {
        let mut payload = json!({
            "sessionId": self.session_id,
            "kind": kind,
            "code": code,
            "message": truncate_chars(message, MESSAGE_MAX_CHARS),
        });
        if let Some(turn) = turn_id {
            payload["turnId"] = json!(turn);
        }
        if let Some(seq) = step_seq {
            payload["stepSeq"] = json!(seq);
        }
        events::emit("step.failed", payload);
    }

    fn emit_step_yielded(
        &self,
        kind: &str,
        reason: &str,
        turn_id: Option<&str>,
        step_seq: Option<u64>,
    ) {
        let mut payload = json!({
            "sessionId": self.session_id,
            "kind": kind,
            "reason": reason,
        });
        if let Some(turn) = turn_id {
            payload["turnId"] = json!(turn);
        }
        if let Some(seq) = step_seq {
            payload["stepSeq"] = json!(seq);
        }
        events::emit("step.yielded", payload);
    }

    fn record_failure(&mut self, action: &Action, detail: &str, started: Instant) {
        self.history.push(StepRecord {
            action: action.clone(),
            snapshot_id: if self.materialized {
                self.ns.clone()
            } else {
                String::new()
            },
            elapsed_ms: started.elapsed().as_millis() as u64,
            ok: false,
            detail: Some(detail.to_string()),
        });
        self.last_step_done = Some(Instant::now());
    }

    fn finish_step_failure(&mut self, action: &Action, detail: &str, started: Instant) {
        self.record_failure(action, detail, started);
    }
}

/* ------------------------------------------- 纯函数辅助 ------------------------------------------- */

/// 节点快照 → 缓存元素（`id = "@{ns}:{uid}"`，`index = NodeSnapshot.index`）。
fn element_from_node(node: &NodeSnapshot, ns: &str, uid: u32) -> Element {
    Element {
        id: format!("@{ns}:{uid}"),
        index: node.index as u32,
        role: node.role.clone(),
        name: node.name.clone(),
        value: node.value.clone(),
        x: node.x,
        y: node.y,
        w: node.w,
        h: node.h,
        enabled: node.enabled,
        focused: node.focused,
        depth: node.depth,
    }
}

fn window_delta(old: Option<&WindowMeta>, new: Option<&WindowMeta>) -> (i32, i32) {
    match (old, new) {
        (Some(old), Some(new)) => (new.x - old.x, new.y - old.y),
        _ => (0, 0),
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// 动作是否可自动转后台路径（点击含点位点击与移动虚拟光标均可后台；视觉/观察/等待不在其列）。
fn action_backgroundable(action: &Action) -> bool {
    match action {
        Action::Click { .. }
        | Action::DoubleClick { .. }
        | Action::Move { .. }
        | Action::Drag { .. }
        | Action::Scroll { .. }
        | Action::Type { .. }
        | Action::Key { .. } => true,
        _ => false,
    }
}

/// 动作的目标是否引用 `Target::ElementRef`（决定空缓存时是否跳过自动物化）。
fn action_uses_element_ref(action: &Action) -> bool {
    let is_ref = |target: &Target| matches!(target, Target::ElementRef { .. });
    match action {
        Action::Click { target, .. }
        | Action::DoubleClick { target }
        | Action::Move { target } => is_ref(target),
        Action::Drag { from, to } => is_ref(from) || is_ref(to),
        Action::Scroll { target, .. } => target.as_ref().map(is_ref).unwrap_or(false),
        _ => false,
    }
}

/// 动作类型：只进事件流，不含参数正文（避免把输入文本带进事件）。
fn action_kind(action: &Action) -> &'static str {
    match action {
        Action::Observe => "observe",
        Action::Screenshot => "screenshot",
        Action::Click { .. } => "click",
        Action::DoubleClick { .. } => "double_click",
        Action::Move { .. } => "move",
        Action::Drag { .. } => "drag",
        Action::Scroll { .. } => "scroll",
        Action::Type { .. } => "type",
        Action::Key { .. } => "key",
        Action::Wait { .. } => "wait",
    }
}

fn button_of(action: &Action) -> Option<&'static str> {
    match action {
        Action::Click { button, .. } => Some(match button {
            MouseButton::Left => "left",
            MouseButton::Right => "right",
            MouseButton::Middle => "middle",
        }),
        Action::DoubleClick { .. } => Some("left"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_counts_chars_not_bytes() {
        let long = "窗".repeat(100);
        assert_eq!(truncate_chars(&long, 80).chars().count(), 80);
        assert_eq!(truncate_chars("short", 80), "short");
    }

    #[test]
    fn window_delta_handles_missing_meta() {
        let a = WindowMeta {
            id: 1,
            title: "a".into(),
            pid: 1,
            x: 10,
            y: 20,
            w: 100,
            h: 100,
        };
        let b = WindowMeta {
            x: 30,
            y: 5,
            ..a.clone()
        };
        assert_eq!(window_delta(Some(&a), Some(&b)), (20, -15));
        assert_eq!(window_delta(None, Some(&a)), (0, 0));
        assert_eq!(window_delta(Some(&a), None), (0, 0));
    }

    #[tokio::test]
    async fn engine_smoke_contract_behaviors() {
        use crate::backend::{MemNode, MemoryBackend};
        use crate::events;
        use std::sync::atomic::Ordering;
        use std::sync::Arc;

        events::start_capture();
        let backend = MemoryBackend::new();
        let user_flag = backend.user_input_flag();
        let mut session = Session::new(Box::new(backend))
            .with_timing(200, 5)
            .with_turn_idle_ms(300)
            .with_yield_debounce_ms(40)
            .with_yield_timeout_ms(1_000);

        // 1. 首次 Observe：full + stable + s0 + 5 元素，首次物化单独计时。
        let obs = session
            .run_action(Action::Observe, StepOptions::default())
            .await
            .expect("首次 observe");
        assert_eq!(obs.verified, "full");
        assert!(obs.stable);
        assert_eq!(obs.snapshot_id, "s0");
        assert_eq!(obs.elements.len(), 5);
        assert!(session.first_materialize_ms().is_some());
        let probes0 = session.backend_mut().as_memory_mut().unwrap().probes;
        let snaps0 = session.backend_mut().as_memory_mut().unwrap().snapshots;

        // 2. 缓存命中连续 3 步：lightweight、不炸 snapshots、每步 probes +1、ns 不变。
        for _ in 0..3 {
            let o = session
                .run_action(
                    Action::Move {
                        target: Target::point(10, 10),
                    },
                    StepOptions::default(),
                )
                .await
                .expect("缓存命中 move");
            assert_eq!(o.verified, "lightweight");
            assert!(!o.stable);
            assert_eq!(o.snapshot_id, "s0");
            assert_eq!(o.elements.len(), 5);
        }
        assert_eq!(
            session.backend_mut().as_memory_mut().unwrap().probes,
            probes0 + 3
        );
        assert_eq!(
            session.backend_mut().as_memory_mut().unwrap().snapshots,
            snaps0
        );
        assert_eq!(session.turn_id(), Some("t1"));
        assert_eq!(session.step_seq(), 4);

        // 3. 用户接管：step.begin → step.yielded{user-input} → session.resume{auto} → step.applied。
        user_flag.store(true, Ordering::Relaxed);
        let flag = Arc::clone(&user_flag);
        let resetter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            flag.store(false, Ordering::Relaxed);
        });
        events::drain_captured();
        let o = session
            .run_action(
                Action::Move {
                    target: Target::point(20, 20),
                },
                StepOptions::default(),
            )
            .await
            .expect("让出后继续执行");
        resetter.join().unwrap();
        assert_eq!(o.verified, "lightweight");
        let evs = events::drain_captured();
        let names: Vec<&str> = evs
            .iter()
            .map(|e| e["event"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(
            names,
            vec!["step.begin", "step.yielded", "session.resume", "step.applied"]
        );
        assert_eq!(evs[1]["reason"], "user-input");
        assert_eq!(evs[2]["by"], "auto");
        // auto resume 后下一步新轮。
        session
            .run_action(Action::Observe, StepOptions::default())
            .await
            .expect("新轮 observe");
        assert_eq!(session.turn_id(), Some("t2"));
        assert_eq!(session.step_seq(), 1);

        // 4. 结构真实变化（5→6 节点）→ 下一动作结束后滚动 s1，旧 ref 变 STALE_REF。
        session
            .backend_mut()
            .as_memory_mut()
            .unwrap()
            .nodes
            .push(MemNode::new("button", "新增", 10, 400, 50, 20));
        let o = session
            .run_action(
                Action::Move {
                    target: Target::point(30, 30),
                },
                StepOptions::default(),
            )
            .await
            .expect("结构变化后的 move");
        assert_eq!(o.snapshot_id, "s1");
        assert!(o.elements.iter().all(|e| e.id.starts_with("@s1:")));
        let err = session
            .run_action(
                Action::Move {
                    target: Target::element("@s0:1"),
                },
                StepOptions::default(),
            )
            .await
            .expect_err("旧 ref 必须失效");
        assert!(matches!(err, CuError::StaleRef { .. }), "{err:?}");

        // 5. auto + 目标不在前台：ref 点击与点位点击都转后台；显式 Pointer → TARGET_NOT_FOREGROUND。
        //    前台光标不动，且绝不触发 ensure_foreground_window。
        {
            let mem = session.backend_mut().as_memory_mut().unwrap();
            mem.target_in_foreground = false;
            mem.cursor = Point::default();
        }
        let o = session
            .run_action(
                Action::Click {
                    target: Target::element("@s1:1"),
                    button: MouseButton::Left,
                },
                StepOptions::default(),
            )
            .await
            .expect("auto 转后台点击");
        assert_eq!(o.mode, "background");
        assert!(
            matches!(o.method, "postmessage" | "uia" | "uia-value" | "button-message"),
            "method {}",
            o.method
        );
        let cursor = session.backend_mut().as_memory_mut().unwrap().cursor;
        assert_eq!((cursor.x, cursor.y), (0, 0), "后台点击不得移动真实光标");
        let point_out = session
            .run_action(
                Action::Click {
                    target: Target::point(110, 130),
                    button: MouseButton::Left,
                },
                StepOptions::default(),
            )
            .await
            .expect("auto 非前台点位点击应转后台投递");
        assert_eq!(point_out.mode, "background");
        let mem = session.backend_mut().as_memory_mut().unwrap();
        assert_eq!((mem.cursor.x, mem.cursor.y), (0, 0), "后台点位点击不得移动真实光标");
        assert_eq!(mem.foreground_restore_calls, 0, "auto 模式不得拉起前台");
        assert_eq!(mem.clicks, 0, "后台点位点击不走前台 click");
        let err = session
            .run_action(
                Action::Click {
                    target: Target::element("@s1:1"),
                    button: MouseButton::Left,
                },
                StepOptions {
                    mode: ModeHint::Pointer,
                    ..Default::default()
                },
            )
            .await
            .expect_err("显式 pointer 必须拒绝");
        assert!(matches!(err, CuError::TargetNotForeground { .. }), "{err:?}");
        session
            .backend_mut()
            .as_memory_mut()
            .unwrap()
            .target_in_foreground = true;

        // 7. 防无效点击：首击放行（changed），随后同点无变化默认放行 3 次，第 4 次无变化被拦。
        let click_at = |x: i32, y: i32| Action::Click {
            target: Target::point(x, y),
            button: MouseButton::Left,
        };
        session
            .run_action(click_at(5, 5), StepOptions::default())
            .await
            .expect("首次点击");
        for inert in 1..=3 {
            session
                .run_action(click_at(5, 5), StepOptions::default())
                .await
                .unwrap_or_else(|err| panic!("第 {inert} 次无变化点击仍应放行：{err}"));
        }
        let clicks_before = session.backend_mut().as_memory_mut().unwrap().clicks;
        let err = session
            .run_action(click_at(5, 5), StepOptions::default())
            .await
            .expect_err("第 4 次无变化点击应被拦截");
        assert!(
            matches!(err, CuError::InvalidClickSuppressed { .. }),
            "{err:?}"
        );
        assert_eq!(
            session.backend_mut().as_memory_mut().unwrap().clicks,
            clicks_before,
            "被拦截的点击不得真正注入"
        );
        session
            .run_action(click_at(160, 140), StepOptions::default())
            .await
            .expect("换目标后应立即恢复");

        // 8. 冻结：不发 step.begin，只发 step.failed{YIELDED}。
        assert!(matches!(
            events::handle_esc_press(),
            events::EscOutcome::Warn { .. }
        ));
        assert_eq!(events::handle_esc_press(), events::EscOutcome::Frozen);
        events::drain_captured();
        let err = session
            .run_action(Action::Observe, StepOptions::default())
            .await
            .expect_err("冻结期间动作必须被拒");
        assert!(matches!(err, CuError::Yielded { .. }), "{err:?}");
        let evs = events::drain_captured();
        assert_eq!(evs.len(), 1, "冻结只允许一条 step.failed：{evs:?}");
        assert_eq!(evs[0]["event"], "step.failed");
        assert_eq!(evs[0]["code"], "YIELDED");
        assert!(events::confirm_resume("test"));
        assert!(!events::is_frozen());
        events::drain_captured();
        events::stop_capture();
    }

    #[test]
    fn clicks_and_moves_are_backgroundable() {
        assert!(action_backgroundable(&Action::Click {
            target: Target::point(1, 2),
            button: MouseButton::Left,
        }));
        assert!(action_backgroundable(&Action::Click {
            target: Target::element("@s0:1"),
            button: MouseButton::Left,
        }));
        assert!(action_backgroundable(&Action::Move {
            target: Target::point(1, 2),
        }));
        assert!(action_backgroundable(&Action::Scroll {
            target: None,
            dx: 0,
            dy: 1,
        }));
    }
}
