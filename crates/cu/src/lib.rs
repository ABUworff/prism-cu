//! Computer Use 常驻会话。
//!
//! - `Backend` 抽象：无头测试用 `MemoryBackend`；`native` feature 下接入 computer-use-rs；
//! - `Session::step(action)`：执行动作 → 轻量校验（缓存命中）或显式 waitStable → 返回 Observation；
//! - ref 形如 `@snapshot:uid`：结构不变时 uid 跨步稳定，元素真实消失/结构变化才滚动命名空间并旧 ref 失效。

pub mod backend;
mod error;
pub mod events;
pub mod mcp;
mod observer;
mod session;
mod tools;

#[cfg(all(feature = "native", target_os = "windows"))]
pub mod clipboard;
#[cfg(all(feature = "native", target_os = "windows"))]
pub mod input;
#[cfg(feature = "native")]
pub mod native;
#[cfg(all(feature = "native", target_os = "windows"))]
pub mod safety;
#[cfg(all(feature = "native", target_os = "windows"))]
pub mod sidecar;
#[cfg(all(feature = "native", target_os = "windows"))]
pub mod uia;

pub use backend::{
    wait_stable, CuBackend, LightState, MemoryBackend, NodeSnapshot, Snapshot, WindowMeta,
    TINY_PNG,
};
pub use error::{CuError, CuResult};
pub use session::{BatchTag, ModeHint, Session, StepOptions, StepOutcome, StepRecord};

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 便捷入口：打开真实桌面会话（需 `--features native`，仅 Windows 已实现）。
#[cfg(feature = "native")]
pub fn native_session() -> CuResult<Session> {
    let backend = native::NativeDesktop::new()?;
    Ok(Session::new(Box::new(backend)))
}
