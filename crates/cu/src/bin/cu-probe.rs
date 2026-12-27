//! 原生桌面只读探针（`--features native`）。
//!
//! 只读取窗口标题、UIA 元素、窗口矩形、DPI 与窗口截图，**不发送任何输入**。
//! 用途：前置验证 computer-use-rs 的 Windows 后端是否真的能读真实窗口。

use computer_use::{CaptureOptions, Computer};
use serde_json::json;
use std::path::PathBuf;

fn main() {
    if let Err(err) = run() {
        eprintln!("[cu-probe] 失败：{err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let query = std::env::args().nth(1);
    let mut computer = Computer::new().map_err(|e| format!("创建 Computer 失败：{e}"))?;

    let apps = computer.list_apps().map_err(|e| format!("list_apps 失败：{e}"))?;
    let target = match query {
        Some(q) => q,
        None => foreground_app(&apps)?,
    };

    let options = CaptureOptions::default()
        .include_screenshot(true)
        .max_nodes(2000)
        .max_screenshot_dimension(Some(1920));
    let state = computer
        .get_app_state(&target, &options)
        .map_err(|e| format!("读取 {target} 失败：{e}"))?;

    let frame = state.window.frame;
    let dpi_scale = dpi_scale(state.window.id);
    let nodes: Vec<_> = state
        .elements
        .iter()
        .take(12)
        .map(|element| {
            let frame = element.frame;
            json!({
                "index": element.index,
                "role": element.role,
                "name": element.label().unwrap_or(""),
                "x": frame.map(|f| f.origin.x),
                "y": frame.map(|f| f.origin.y),
                "w": frame.map(|f| f.size.width),
                "h": frame.map(|f| f.size.height),
            })
        })
        .collect();

    let mut png_path = None;
    let mut png_bytes = 0usize;
    if let Some(shot) = state.screenshot.as_ref() {
        let bytes = shot.png();
        png_bytes = bytes.len();
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/e2e/shots");
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建截图目录失败：{e}"))?;
        let safe = target.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_");
        let path = dir.join(format!("probe-{safe}.png"));
        std::fs::write(&path, bytes).map_err(|e| format!("写截图失败：{e}"))?;
        png_path = Some(path);
    }

    let report = json!({
        "probe": "cu-probe",
        "at": prism_cu::now_ms(),
        "app": target,
        "pid": state.app.pid,
        "window": {
            "id": state.window.id,
            "title": state.window.title,
            "rect": { "x": frame.origin.x, "y": frame.origin.y, "w": frame.size.width, "h": frame.size.height },
            "dpiScale": dpi_scale,
        },
        "elementCount": state.elements.len(),
        "truncated": state.truncated,
        "focused": state.focused,
        "sample": nodes,
        "screenshot": {
            "bytes": png_bytes,
            "path": png_path.map(|p| p.display().to_string()),
        },
        "notes": state.notes,
    });
    println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
    Ok(())
}

/// 前台窗口进程属于哪个已运行应用；取不到时退回系统标记的 active 应用。
fn foreground_app(apps: &[computer_use::AppInfo]) -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
        let hwnd = unsafe { GetForegroundWindow() };
        if !hwnd.is_invalid() {
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
            if pid != 0 {
                if let Some(app) = apps.iter().find(|a| a.pid == Some(pid)) {
                    return Ok(app.name.clone());
                }
            }
        }
    }
    apps.iter()
        .find(|a| a.is_active)
        .map(|a| a.name.clone())
        .ok_or_else(|| "没有前台窗口，也没有 active 应用；请显式传入应用名".to_string())
}

#[cfg(target_os = "windows")]
fn dpi_scale(window_id: Option<u64>) -> Option<f64> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    let id = window_id?;
    let hwnd = HWND(std::ptr::without_provenance_mut(id as usize));
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    (dpi > 0).then(|| f64::from(dpi) / 96.0)
}

#[cfg(not(target_os = "windows"))]
fn dpi_scale(_window_id: Option<u64>) -> Option<f64> {
    None
}
