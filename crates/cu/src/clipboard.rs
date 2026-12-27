//! 剪贴板安全：整段文本读写与恢复。
//!
//! 规则（规范 §3.5）：
//! - 粘贴前保存剪贴板文本，粘贴后恢复；
//! - 正文上限 64KB，超限拒绝；
//! - 剪贴板被占用最多重试 2 次，仍失败返回 `CLIPBOARD_BUSY`；
//! - 正文**永不**写入日志 / 账本 / 模型上下文。

use crate::error::{CuError, CuResult};
use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

const CF_UNICODETEXT: u32 = 13;
/// 正文上限 64KB（按 UTF-16 字节算）。
pub const MAX_CLIPBOARD_BYTES: usize = 64 * 1024;

fn open_with_retry() -> CuResult<()> {
    for attempt in 0..3 {
        // SAFETY: 传 None 表示当前任务；失败只重试，不改变其它窗口。
        if unsafe { OpenClipboard(None) }.is_ok() {
            return Ok(());
        }
        if attempt < 2 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    Err(CuError::ClipboardBusy)
}

/// 读当前剪贴板文本：
/// - 没有文本（空 / 图片 / 文件）→ Ok(None)；
/// - 有文本 → Ok(Some(text))。
pub fn read_text() -> CuResult<Option<String>> {
    // SAFETY: 纯查询。
    let has_text = unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) }.is_ok();
    if !has_text {
        return Ok(None);
    }
    open_with_retry()?;
    // SAFETY: 已在打开的剪贴板上取数据；句柄归系统所有，只读不改。
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
    let result = match handle {
        Ok(handle) if !handle.is_invalid() => {
            let global = HGLOBAL(handle.0);
            // SAFETY: 锁定后立即读取，解锁在下方。
            let ptr = unsafe { GlobalLock(global) };
            if ptr.is_null() {
                Err(CuError::ClipboardBusy)
            } else {
                let wide = unsafe { copy_wide(ptr as *const u16) };
                let _ = unsafe { GlobalUnlock(global) };
                Ok(Some(String::from_utf16_lossy(&wide)))
            }
        }
        _ => Ok(None),
    };
    // SAFETY: 与 open_with_retry 成对。
    let _ = unsafe { CloseClipboard() };
    result
}

/// 写文本到剪贴板（覆盖当前内容）。
pub fn write_text(text: &str) -> CuResult<()> {
    let bytes = (text.len() + 1) * 2;
    if bytes > MAX_CLIPBOARD_BYTES {
        return Err(CuError::Backend(format!(
            "剪贴板正文 {bytes} 字节超过上限 {MAX_CLIPBOARD_BYTES}"
        )));
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let size = wide.len() * 2;
    // SAFETY: 申请可移动全局内存，随后立刻锁定写入。
    let global = unsafe { GlobalAlloc(GMEM_MOVEABLE, size) };
    let global = match global {
        Ok(handle) if !handle.is_invalid() => handle,
        _ => return Err(CuError::ClipboardBusy),
    };
    // SAFETY: global 有效且 size 足够。
    let ptr = unsafe { GlobalLock(global) };
    if ptr.is_null() {
        return Err(CuError::ClipboardBusy);
    }
    // SAFETY: 目标缓冲是刚申请的 size 字节。
    unsafe { std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr.cast::<u16>(), wide.len()) };
    let _ = unsafe { GlobalUnlock(global) };

    open_with_retry()?;
    // SAFETY: 清空与写入成对；成功后内存归系统所有，不再释放。
    let result = unsafe {
        let _ = EmptyClipboard();
        SetClipboardData(CF_UNICODETEXT, Some(windows::Win32::Foundation::HANDLE(global.0)))
    };
    let _ = unsafe { CloseClipboard() };
    result.map(|_| ()).map_err(|_| CuError::ClipboardBusy)
}

/// 恢复之前的剪贴板文本；原来是 None（无文本）时清空，避免把 Prism 的输入留在剪贴板。
pub fn restore(previous: Option<&str>) -> CuResult<()> {
    match previous {
        Some(text) => write_text(text),
        None => {
            open_with_retry()?;
            // SAFETY: 清空剪贴板；失败不致命。
            let _ = unsafe { EmptyClipboard() };
            let _ = unsafe { CloseClipboard() };
            Ok(())
        }
    }
}

/// 从 UTF-16 零结尾指针复制到 Vec（遇到 0 或 64K 元素为止）。
unsafe fn copy_wide(mut ptr: *const u16) -> Vec<u16> {
    let mut out = Vec::new();
    if ptr.is_null() {
        return out;
    }
    while out.len() < 32_768 {
        let value = unsafe { *ptr };
        if value == 0 {
            break;
        }
        out.push(value);
        ptr = unsafe { ptr.add(1) };
    }
    out
}
