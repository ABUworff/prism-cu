//! CU 错误与协议拒绝码映射。
//!
//! 约定：`Display` 文本一律以稳定字符串码开头（`STALE_REF：…`），
//! 模型与回归测试都按码前缀判断，不允许「假成功」。

use prism_shared::ReasonCode;

#[derive(Debug, Clone, thiserror::Error)]
pub enum CuError {
    #[error("STALE_REF：{ref_id} 属于过期快照 {snapshot}，当前 {current}")]
    StaleRef {
        ref_id: String,
        snapshot: String,
        current: String,
    },
    #[error("REF_NOT_FOUND：还没有可用的快照，请先 observe")]
    RefNotFound,
    #[error("REF_OUT_OF_RANGE：{ref_id} 超出元素范围")]
    RefOutOfRange { ref_id: String },
    #[error("NO_FOREGROUND_WINDOW：没有可操作的前台窗口")]
    NoForegroundWindow,
    /// 窗口标题不进入 Display：错误文本会被 `step.failed.message` 事件携带，
    /// 事件红线是「标题 ≤80 字符且可关闭」，完整标题只能走 `targetTitle` 通道。
    #[error("ELEVATED_WINDOW：目标窗口完整性级别高于 Prism，拒绝操作")]
    ElevatedWindow { title: String },
    #[error("UIA_UNAVAILABLE：{0}")]
    UiaUnavailable(String),
    #[error("TARGET_OFFSCREEN：{ref_id} 不在屏幕可见区域")]
    TargetOffscreen { ref_id: String },
    #[error("YIELDED：{reason}")]
    Yielded { reason: String },
    #[error("VERIFY_FAILED：期望「{expected}」，实际「{actual}」")]
    VerifyFailed { expected: String, actual: String },
    #[error("BACKEND_UNAVAILABLE：{0}")]
    BackendUnavailable(String),
    #[error("CAPTURE_FAILED：{0}")]
    CaptureFailed(String),
    #[error("REGION_OUT_OF_BOUNDS：区域 {x},{y} {w}×{h} 超出窗口 {width}×{height}")]
    RegionOutOfBounds {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        width: i32,
        height: i32,
    },
    #[error("CLIPBOARD_BUSY：剪贴板被其它程序占用，已重试 2 次")]
    ClipboardBusy,
    #[error("POINTER_DISABLED：{0}")]
    PointerDisabled(String),
    /// 废弃（v1 协议）：不再由新逻辑产生，仅保留错误码表兼容。
    #[error("POINTER_LIMIT：连续坐标动作超过 {limit} 次，必须回模型重新规划")]
    PointerLimit { limit: u32 },
    /// 同上：窗口标题不进入 Display（`step.failed.message` 不得泄露完整标题）。
    #[error("TARGET_NOT_FOREGROUND：目标窗口不在前台，动作未执行")]
    TargetNotForeground { title: String },
    #[error("TARGET_CHANGED：{message}")]
    TargetChanged { message: String },
    #[error("INVALID_CLICK_SUPPRESSED：{message}")]
    InvalidClickSuppressed { message: String },
    #[error("BACKGROUND_UNSUPPORTED：{0}")]
    BackgroundUnsupported(String),
    #[error("MODEL_UNAVAILABLE：写操作需要模型复核，但模型当前不可用")]
    ModelUnavailable,
    #[error("DANGEROUS_REQUIRES_APPROVAL：{target} 属于高危目标，必须由用户确认")]
    DangerousRequiresApproval { target: String },
    #[error("SHOT_DISABLED：截图外发未获用户授权")]
    ShotDisabled,
    #[error("NOT_AVAILABLE：{0}")]
    NotAvailable(String),
    #[error("BACKEND：{0}")]
    Backend(String),
}

impl CuError {
    pub fn code(&self) -> ReasonCode {
        match self {
            CuError::StaleRef { .. } => ReasonCode::OpRefMismatch,
            CuError::RefNotFound | CuError::RefOutOfRange { .. } => ReasonCode::ResourceNotFound,
            CuError::NoForegroundWindow
            | CuError::TargetOffscreen { .. }
            | CuError::RegionOutOfBounds { .. } => ReasonCode::ResourceNotFound,
            CuError::ElevatedWindow { .. }
            | CuError::DangerousRequiresApproval { .. }
            | CuError::PointerDisabled(_)
            | CuError::PointerLimit { .. }
            | CuError::TargetNotForeground { .. }
            | CuError::TargetChanged { .. }
            | CuError::InvalidClickSuppressed { .. }
            | CuError::ShotDisabled
            | CuError::ModelUnavailable => ReasonCode::PolicyDenied,
            CuError::Yielded { .. } => ReasonCode::TaskCancelled,
            CuError::UiaUnavailable(_) | CuError::BackgroundUnsupported(_) => ReasonCode::Unsupported,
            CuError::NotAvailable(_) => ReasonCode::NotAvailable,
            CuError::VerifyFailed { .. }
            | CuError::BackendUnavailable(_)
            | CuError::CaptureFailed(_)
            | CuError::ClipboardBusy
            | CuError::Backend(_) => ReasonCode::Internal,
        }
    }

    /// 事件流用的稳定码：兼容把稳定码写在 `NotAvailable` 文本前缀里的旧路径。
    pub fn event_code(&self) -> &'static str {
        if let CuError::NotAvailable(message) = self {
            for token in [
                "TARGET_NOT_FOREGROUND",
                "TARGET_CHANGED",
                "BACKGROUND_UNSUPPORTED",
                "TARGET_NOT_FOUND",
                "TARGET_OFFSCREEN",
            ] {
                if message.contains(token) {
                    return token;
                }
            }
        }
        self.code_str()
    }

    pub fn code_str(&self) -> &'static str {
        match self {
            CuError::StaleRef { .. } => "STALE_REF",
            CuError::RefNotFound => "REF_NOT_FOUND",
            CuError::RefOutOfRange { .. } => "REF_OUT_OF_RANGE",
            CuError::NoForegroundWindow => "NO_FOREGROUND_WINDOW",
            CuError::ElevatedWindow { .. } => "ELEVATED_WINDOW",
            CuError::UiaUnavailable(_) => "UIA_UNAVAILABLE",
            CuError::TargetOffscreen { .. } => "TARGET_OFFSCREEN",
            CuError::Yielded { .. } => "YIELDED",
            CuError::VerifyFailed { .. } => "VERIFY_FAILED",
            CuError::BackendUnavailable(_) => "BACKEND_UNAVAILABLE",
            CuError::CaptureFailed(_) => "CAPTURE_FAILED",
            CuError::RegionOutOfBounds { .. } => "REGION_OUT_OF_BOUNDS",
            CuError::ClipboardBusy => "CLIPBOARD_BUSY",
            CuError::PointerDisabled(_) => "POINTER_DISABLED",
            CuError::PointerLimit { .. } => "POINTER_LIMIT",
            CuError::TargetNotForeground { .. } => "TARGET_NOT_FOREGROUND",
            CuError::TargetChanged { .. } => "TARGET_CHANGED",
            CuError::InvalidClickSuppressed { .. } => "INVALID_CLICK_SUPPRESSED",
            CuError::BackgroundUnsupported(_) => "BACKGROUND_UNSUPPORTED",
            CuError::ModelUnavailable => "MODEL_UNAVAILABLE",
            CuError::DangerousRequiresApproval { .. } => "DANGEROUS_REQUIRES_APPROVAL",
            CuError::ShotDisabled => "SHOT_DISABLED",
            CuError::NotAvailable(_) => "NOT_AVAILABLE",
            CuError::Backend(_) => "BACKEND",
        }
    }
}

pub type CuResult<T> = Result<T, CuError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_messages_never_embed_window_titles() {
        let secret = "机密文档.docx - 记事本";
        let elevated = CuError::ElevatedWindow {
            title: secret.into(),
        };
        assert!(!elevated.to_string().contains("机密"));
        assert!(elevated.to_string().starts_with("ELEVATED_WINDOW"));
        let not_fg = CuError::TargetNotForeground {
            title: secret.into(),
        };
        assert!(!not_fg.to_string().contains("机密"));
        assert!(not_fg.to_string().starts_with("TARGET_NOT_FOREGROUND"));
        assert_eq!(not_fg.event_code(), "TARGET_NOT_FOREGROUND");
    }
}
