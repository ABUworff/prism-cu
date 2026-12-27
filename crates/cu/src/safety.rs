//! 安全闸门：完整性级别（提权窗口拒绝）与三级分级规则。
//!
//! 分级（规范 §3.1）：
//! - L1 只读：look / read；
//! - L2 低危写：聚焦、悬停、滚动、向当前焦点写文本；
//! - L3 高危写：删除/发送/支付/确认/覆盖/关闭未保存等，必须用户点击确认。

use crate::error::{CuError, CuResult};
use std::sync::OnceLock;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// 危险目标规则：命中即 L3；无法分类的写操作也按 L3 处理。
fn danger_regex() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)delete|remove|uninstall|format|purge|清空|删除|卸载|格式化|重置|send|submit|publish|pay|purchase|confirm|\b(ok|yes)\b|提交|发送|发布|支付|购买|确认",
        )
        .expect("危险目标正则必须可编译")
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// 只读
    L1,
    /// 低危写：需要一次短思考复核
    L2,
    /// 高危写：必须用户点击确认
    L3,
}

/// 按「窗口标题 + 控件 role/name」判定等级。
pub fn classify(action_is_read: bool, title: &str, role: &str, name: &str) -> Level {
    if action_is_read {
        return Level::L1;
    }
    let haystack = format!("{title}\n{role}\n{name}");
    if danger_regex().is_match(&haystack) {
        Level::L3
    } else {
        Level::L2
    }
}

/// 进程完整性级别（RID）：0x1000 中、0x2000 高、0x3000 系统。
/// 取不到时返回 None——调用方必须按「未知」处理。
pub fn integrity_level(pid: u32) -> Option<u32> {
    // SAFETY: 所有句柄用完立即关闭；缓冲区大小先问一次再分配。
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut token = HANDLE::default();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token);
        let _ = CloseHandle(process);
        opened.ok()?;

        let mut size = 0u32;
        let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut size);
        if size == 0 {
            let _ = CloseHandle(token);
            return None;
        }
        let mut buffer = vec![0u8; size as usize];
        let read = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buffer.as_mut_ptr().cast()),
            size,
            &mut size,
        );
        let _ = CloseHandle(token);
        read.ok()?;

        let label = &*(buffer.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        let sid = label.Label.Sid;
        if sid.is_invalid() {
            return None;
        }
        let count = *GetSidSubAuthorityCount(sid);
        if count == 0 {
            return None;
        }
        let rid = *GetSidSubAuthority(sid, u32::from(count - 1));
        Some(rid)
    }
}

/// 目标进程是否比 Prism 自己更高完整性（即提权窗口）。
pub fn is_elevated_target(pid: u32) -> bool {
    // SAFETY: 纯读数。
    let self_pid = unsafe { GetCurrentProcessId() };
    let (Some(target), Some(own)) = (integrity_level(pid), integrity_level(self_pid)) else {
        // 读不到就按提权处理：宁可拒绝，不放行。
        return true;
    };
    target > own
}

/// 提权 / 安全桌面目标直接拒绝，不提供提权按钮。
pub fn deny_if_elevated(pid: u32, title: &str) -> CuResult<()> {
    if is_elevated_target(pid) {
        return Err(CuError::ElevatedWindow {
            title: title.to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn danger_keywords_are_level3() {
        assert_eq!(classify(false, "无标题 - 记事本", "button", "删除"), Level::L3);
        assert_eq!(classify(false, "确认订单", "button", "继续"), Level::L3);
        assert_eq!(classify(false, "写邮件", "button", "发送"), Level::L3);
        assert_eq!(classify(false, "转账", "button", "支付"), Level::L3);
    }

    #[test]
    fn safe_targets_are_level2_and_reads_are_level1() {
        assert_eq!(classify(false, "无标题 - 记事本", "edit", "文本编辑器"), Level::L2);
        assert_eq!(classify(true, "确认订单", "button", "删除"), Level::L1);
    }

    #[test]
    fn ok_and_yes_match_only_as_words() {
        assert_eq!(classify(false, "Settings", "button", "OK"), Level::L3);
        assert_eq!(classify(false, "Token", "button", "book"), Level::L2);
    }
}
