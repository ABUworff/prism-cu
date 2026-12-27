//! 原子化 prism-* MCP 工具集（18 个），全部走同一个 Session 与稳定 ref。
//! 动作动词一一对应（click / type / key / scroll / drag / move / wait），
//! 与 prism-batch 的步骤类型同名映射，模型无需猜测嵌套参数。

use crate::mcp::CuMcp;
use crate::observer::{
    look_value, render_read, LookInput, ReadInput, LOOK_LIMIT_DEFAULT, READ_LIMIT_DEFAULT,
    READ_MAX_BYTES_DEFAULT, READ_MAX_EDGE_DEFAULT,
};
use crate::session::{BatchTag, ModeHint, StepOptions, StepOutcome};
use crate::CuResult;
use base64::Engine;
use prism_mcp::{get_bool, get_i64, get_str, McpServer, Tool};
use prism_shared::{Action, MouseButton, Target};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

const REF_RULE: &str = "ref 形如 @s{n}:{index}，跨步稳定；窗口移动、缩放、最小化不失效；元素消失或结构变化后旧 ref 返回 STALE_REF。";

pub(crate) fn register_semantic(server: &mut McpServer, cu: &Arc<CuMcp>) {
    register_status(server, cu);
    register_cancel(server, cu);
    register_attach(server, cu);
    register_locate(server, cu);
    register_look(server, cu);
    register_read(server, cu);
    register_move(server, cu);
    register_resume(server, cu);
    register_click(server, cu);
    register_type(server, cu);
    register_key(server, cu);
    register_scroll(server, cu);
    register_drag(server, cu);
    register_wait(server, cu);
    register_batch(server, cu);
    register_esc(server, cu);
    register_screenshot(server, cu);
    register_done(server, cu);
}

/// 绑定目标窗口：之后 look/read 与动作都作用于该窗口。
fn register_attach(server: &mut McpServer, cu: &Arc<CuMcp>) {
    let cu = Arc::clone(cu);
    server.register(Tool::new(
        "prism-attach",
        format!(
            "绑定一个后台目标窗口（按 pid / hwnd），不激活、不移动光标、不碰剪贴板。绑定后 look/read 与 prism-* 动作都作用于该窗口；background=true 时输入走 UIA / PostMessage，可操作被遮挡或最小化的窗口。{REF_RULE}"
        ),
        json!({
            "type": "object",
            "properties": {
                "pid": { "type": "integer" },
                "hwnd": { "type": "integer" },
                "background": { "type": "boolean" }
            }
        }),
        move |args| {
            let pid = get_i64(args, "pid", 0);
            if pid <= 0 || pid > i64::from(u32::MAX) {
                return Err("prism-attach 需要有效的 pid（正整数）".to_string());
            }
            let hwnd = args.get("hwnd").and_then(Value::as_u64);
            let background = get_bool(args, "background", true);
            let value = cu.with_async(|session| {
                Box::pin(async move {
                    session.attach(pid as u32, hwnd, background)?;
                    let window = session.target_window().map(|window| {
                        json!({
                            "title": window.title,
                            "pid": window.pid,
                            "hwnd": window.id,
                            "rect": { "x": window.x, "y": window.y, "w": window.w, "h": window.h }
                        })
                    });
                    Ok::<Value, crate::CuError>(json!({
                        "attached": true,
                        "background": session.is_background(),
                        "minimized": session.is_minimized(),
                        "window": window,
                        "note": "已绑定；下一步用 prism-look 建立 ref。窗口移动或最小化后无需重新 look，坐标会在动作前自动重定位。"
                    }))
                })
            })?;
            Ok(value)
        },
    ));
}

/* ------------------------------------------------------------- prism-locate */

/// 不抓新快照，原地重读目标窗口几何与元素坐标；旧 ref 继续有效。
fn register_locate(server: &mut McpServer, cu: &Arc<CuMcp>) {
    let cu = Arc::clone(cu);
    server.register(Tool::new(
        "prism-locate",
        format!(
            "不生成新快照，原地重读目标窗口与已有 ref 的最新坐标：窗口移动/缩放/最小化后可直接调用，返回 bbox、窗口状态与 coordinateSpace。最小化时坐标是「还原后」的屏幕 DIP，可直接用于后台 UIA/PostMessage。{REF_RULE}"
        ),
        json!({
            "type": "object",
            "properties": {
                "ref": { "type": "string" },
                "limit": { "type": "integer" }
            }
        }),
        move |args| {
            let ref_id = args
                .get("ref")
                .and_then(Value::as_str)
                .map(str::to_string);
            let limit = get_i64(args, "limit", 400).clamp(1, 400) as usize;
            let value = cu.with_async(|session| {
                Box::pin(async move {
                    let refreshed = session.refresh_geometry_now()?;
                    let minimized = session.is_minimized();
                    let window = session.window().map(|window| {
                        json!({
                            "title": window.title,
                            "pid": window.pid,
                            "hwnd": window.id,
                            "rect": { "x": window.x, "y": window.y, "w": window.w, "h": window.h }
                        })
                    });
                    let describe = |element: &prism_shared::Element| {
                        json!({
                            "ref": element.id,
                            "index": element.index,
                            "role": element.role,
                            "name": element.name,
                            "valuePreview": element.value.as_ref().map(|v| v.chars().take(80).collect::<String>()),
                            "bbox": { "x": element.x, "y": element.y, "w": element.w, "h": element.h },
                            "enabled": element.enabled,
                            "focused": element.focused,
                        })
                    };
                    let elements: Vec<Value> = match ref_id.as_deref() {
                        Some(id) => session
                            .current_elements()
                            .iter()
                            .find(|element| element.id == id)
                            .map(|element| vec![describe(element)])
                            .unwrap_or_default(),
                        None => session
                            .current_elements()
                            .iter()
                            .take(limit)
                            .map(describe)
                            .collect(),
                    };
                    Ok::<Value, crate::CuError>(json!({
                        "snapshotId": session.current_snapshot_id().unwrap_or(""),
                        "refreshed": refreshed,
                        "minimized": minimized,
                        "coordinateSpace": if minimized { "window-normal-restored" } else { "screen-dip" },
                        "window": window,
                        "elements": elements,
                        "note": if minimized {
                            "窗口已最小化：bbox 是还原后的屏幕 DIP，供后台 UIA/PostMessage 使用；无需恢复窗口。"
                        } else {
                            ""
                        },
                    }))
                })
            })?;
            Ok(value)
        },
    ));
}

/* ------------------------------------------------------------- prism-cancel */

/// 全局中止（Esc）：立即使覆盖层与调用方退出，不等待原生动作或会话锁。
///
/// 与 `prism-esc` 一样**不得获取会话锁**：否则在途动作持锁时中止会被自己挡住。
fn register_cancel(server: &mut McpServer, cu: &Arc<CuMcp>) {
    let cu = Arc::clone(cu);
    server.register(Tool::new(
        "prism-cancel",
        format!(
            "立即中止当前桌面会话：先释放覆盖层与后续动作，不移动光标；不取会话锁，立即返回。已经送达操作系统的输入无法撤销。两下 Esc 急停请用 prism-esc。{REF_RULE}"
        ),
        json!({ "type": "object", "properties": {} }),
        move |_args| {
            let _ = &cu;
            crate::events::request_cancel();
            crate::events::emit_session_end_force(
                json!({ "reason": "esc", "immediate": true }),
            );
            Ok(json!({
                "cancelled": true,
                "immediate": true,
                "inputAlreadyDispatchedMayNotBeUndone": true,
            }))
        },
    ));
}

/* -------------------------------------------------------------- prism-status */

/// 只读状态：不抓新快照、不动光标，供壳侧分级与控制面板使用。
fn register_status(server: &mut McpServer, cu: &Arc<CuMcp>) {
    let cu = Arc::clone(cu);
    server.register(Tool::new(
        "prism-status",
        format!(
            "只读状态：后端类型、快照 id、窗口、DPI、焦点元素；可选 ref 查询该元素信息。不抓新快照、不动光标。{REF_RULE}"
        ),
        json!({
            "type": "object",
            "properties": { "ref": { "type": "string" } }
        }),
        move |args| {
            let ref_id = args
                .get("ref")
                .and_then(Value::as_str)
                .map(str::to_string);
            let value = cu.with_async(|session| {
                Box::pin(async move {
                    let describe = |e: &prism_shared::Element| {
                        json!({
                            "ref": e.id,
                            "index": e.index,
                            "role": e.role,
                            "name": e.name,
                            "valuePreview": e.value.as_ref().map(|v| v.chars().take(60).collect::<String>()),
                            "enabled": e.enabled,
                        })
                    };
                    let focused = session.current_elements().iter().find(|e| e.focused).map(describe);
                    let target = ref_id
                        .as_deref()
                        .and_then(|id| session.current_elements().iter().find(|e| e.id == id))
                        .map(describe);
                    let window = session.window().map(|w| {
                        json!({ "title": w.title, "pid": w.pid, "w": w.w, "h": w.h })
                    });
                    Ok::<Value, crate::CuError>(json!({
                        "backend": session.backend_kind(),
                        "version": env!("CARGO_PKG_VERSION"),
                        "snapshotId": session.current_snapshot_id(),
                        "dpiScale": session.dpi_scale(),
                        "window": window,
                        "focused": focused,
                        "target": target,
                        "elementCount": session.current_elements().len(),
                    }))
                })
            })?;
            Ok(value)
        },
    ));
}

/* ---------------------------------------------------------------- prism-look */

fn register_look(server: &mut McpServer, cu: &Arc<CuMcp>) {
    let cu = Arc::clone(cu);
    server.register(Tool::new(
        "prism-look",
        format!(
            "只读抓取元素树与坐标（默认不返截图）。scope 只支持 foreground；filter 可按 role / nameIncludes 收窄；limit 默认 {LOOK_LIMIT_DEFAULT}、最大 400；diffFrom 传旧快照 id 只返回变化。{REF_RULE}"
        ),
        json!({
            "type": "object",
            "properties": {
                "scope": { "type": "string", "enum": ["foreground", "app", "screen"] },
                "app": { "type": "string" },
                "filter": {
                    "type": "object",
                    "properties": { "role": { "type": "string" }, "nameIncludes": { "type": "string" } }
                },
                "limit": { "type": "integer" },
                "includeOffscreen": { "type": "boolean" },
                "diffFrom": { "type": "string" },
                "waitStableMs": { "type": "integer" }
            }
        }),
        move |args| {
            let scope = get_str(args, "scope", "foreground");
            if scope != "foreground" {
                return Err(format!(
                    "NOT_AVAILABLE：scope={scope} 本轮未实现（doNotRetry）"
                ));
            }
            let wait = get_i64(args, "waitStableMs", 300).clamp(0, 5_000) as u64;
            let limit = get_i64(args, "limit", LOOK_LIMIT_DEFAULT as i64) as usize;
            let include_offscreen = get_bool(args, "includeOffscreen", false);
            let filter_role = args
                .pointer("/filter/role")
                .and_then(Value::as_str)
                .map(str::to_string);
            let filter_name = args
                .pointer("/filter/nameIncludes")
                .and_then(Value::as_str)
                .map(str::to_string);
            let diff_from = args
                .get("diffFrom")
                .and_then(Value::as_str)
                .map(|s| s.trim_start_matches('@').to_string());

            let value = cu.with_async(|session| Box::pin(async move {
                let observation = session.step_with_wait(Action::Observe, wait).await?;
                let past = diff_from
                    .as_deref()
                    .and_then(|id| session.past_elements(id));
                Ok::<Value, crate::CuError>(look_value(LookInput {
                    snapshot_id: &observation.snapshot_id,
                    at: observation.at,
                    elements: &observation.elements,
                    window: session.window(),
                    dpi_scale: session.dpi_scale(),
                    backend: session.backend_kind(),
                    filter_role: filter_role.as_deref(),
                    filter_name: filter_name.as_deref(),
                    limit,
                    include_offscreen,
                    diff_from: diff_from.as_deref(),
                    past,
                }))
            }))?;
            Ok(value)
        },
    ));
}

/* ---------------------------------------------------------------- prism-read */

fn register_read(server: &mut McpServer, cu: &Arc<CuMcp>) {
    let cu = Arc::clone(cu);
    server.register(Tool::new(
        "prism-read",
        format!(
            "只读截图 + 元素标注：返回真实 PNG（base64）与同快照的元素框，图上编号就是 ref 的 index。长边默认 {READ_MAX_EDGE_DEFAULT}，单帧默认 ≤{READ_MAX_BYTES_DEFAULT} 字节，超限自动降采样/裁中心。UIA 无节点时 elements=[] 且 reason=no-uia-nodes。{REF_RULE}"
        ),
        json!({
            "type": "object",
            "properties": {
                "scope": { "type": "string", "enum": ["foreground"] },
                "region": {
                    "type": "object",
                    "properties": { "x": { "type": "integer" }, "y": { "type": "integer" }, "w": { "type": "integer" }, "h": { "type": "integer" } }
                },
                "maxEdge": { "type": "integer" },
                "maxBytes": { "type": "integer" },
                "annotate": { "type": "boolean" },
                "limit": { "type": "integer" },
                "waitStableMs": { "type": "integer" }
            }
        }),
        move |args| {
            let wait = get_i64(args, "waitStableMs", 1_500).clamp(0, 5_000) as u64;
            let max_edge = get_i64(args, "maxEdge", READ_MAX_EDGE_DEFAULT as i64).clamp(320, 4_096) as u32;
            let max_bytes = get_i64(args, "maxBytes", READ_MAX_BYTES_DEFAULT as i64).clamp(20_000, 4_000_000) as usize;
            let limit = get_i64(args, "limit", READ_LIMIT_DEFAULT as i64).clamp(1, 400) as usize;
            let annotate = get_bool(args, "annotate", true);
            let region = args.get("region").and_then(|r| {
                Some((
                    r.get("x")?.as_i64()? as i32,
                    r.get("y")?.as_i64()? as i32,
                    r.get("w")?.as_i64()? as i32,
                    r.get("h")?.as_i64()? as i32,
                ))
            });

            let value = cu.with_async(|session| Box::pin(async move {
                let observation = session.step_with_wait(Action::Screenshot, wait).await?;
                let meta = (
                    session.window().cloned(),
                    session.dpi_scale(),
                    session.backend_kind().to_string(),
                    session.screenshot_frame(),
                );
                let encoded = observation
                    .screenshot
                    .clone()
                    .ok_or_else(|| crate::CuError::CaptureFailed("后端没有返回截图".into()))?;
                let png = base64::engine::general_purpose::STANDARD
                    .decode(encoded.as_bytes())
                    .map_err(|e| crate::CuError::CaptureFailed(format!("截图 base64 解码失败：{e}")))?;
                let read = render_read(&ReadInput {
                    png: &png,
                    elements: &observation.elements,
                    dpi_scale: meta.1,
                    frame: meta.3,
                    region,
                    max_edge,
                    max_bytes,
                    annotate,
                    limit,
                })?;

                let elements: Vec<Value> = observation
                    .elements
                    .iter()
                    .take(limit)
                    .map(|e| {
                        json!({
                            "index": e.index,
                            "ref": e.id,
                            "role": e.role,
                            "name": e.name,
                            "bbox": { "x": e.x, "y": e.y, "w": e.w, "h": e.h },
                            "enabled": e.enabled,
                            "focused": e.focused,
                        })
                    })
                    .collect();
                let offscreen = observation
                    .elements
                    .iter()
                    .filter(|e| e.w <= 0 || e.h <= 0)
                    .count();
                let reason = if observation.elements.is_empty() {
                    Value::from("no-uia-nodes")
                } else {
                    Value::Null
                };
                Ok::<Value, crate::CuError>(json!({
                    "snapshotId": observation.snapshot_id,
                    "backend": meta.2,
                    "image": {
                        "format": "png",
                        "dataBase64": base64::engine::general_purpose::STANDARD.encode(&read.png),
                        "width": read.width,
                        "height": read.height,
                        "scale": read.scale,
                        "dpiScale": meta.1,
                        "bytes": read.png.len(),
                        // 截图覆盖的屏幕物理像素矩形；元素 bbox 是屏幕 DIP，
                        // 需要对齐截图时按 (bbox * dpiScale - screenRect.origin) 换算。
                        "screenRect": read.screen_rect.map(|(x, y, w, h)| json!({
                            "x": x, "y": y, "w": w, "h": h
                        })),
                    },
                    "elements": elements,
                    "annotated": annotate,
                    "truncated": observation.elements.len() > limit,
                    "offscreenCount": offscreen,
                    "cropped": read.cropped,
                    "reason": reason,
                }))
            }))?;
            Ok(value)
        },
    ));
}

/* ---------------------------------------------------------------- prism-move */

fn register_move(server: &mut McpServer, cu: &Arc<CuMcp>) {
    let cu = Arc::clone(cu);
    server.register(Tool::new(
        "prism-move",
        format!(
            "悬停或设焦点（轻写）。四种互斥语义：{{ref,hover:true}} / {{point:{{x,y}}}} / {{ref,focus:true}} / {{focus:null}}。hover 走坐标移动并归位，focus 走 UIA SetFocus 不动光标。{REF_RULE}"
        ),
        json!({
            "type": "object",
            "properties": {
                "ref": { "type": "string" },
                "point": {
                    "type": "object",
                    "properties": { "x": { "type": "integer" }, "y": { "type": "integer" } }
                },
                "hover": { "type": "boolean" },
                "focus": { "type": ["boolean", "null"] },
                "cursor": { "type": "string" }
            }
        }),
        move |args| {
            let args = args.clone();
            let hover = get_bool(&args, "hover", false);
            // focus 字段「出现即代表本次要做焦点动作」：true = 设焦点，null = 主动失焦。
            let explicit_focus = args.get("focus").is_some();
            let focus_null = args.get("focus").map(Value::is_null).unwrap_or(false);

            if hover && explicit_focus {
                return Err("prism-move 的 hover 与 focus 互斥，一次只做一件事".to_string());
            }
            let value = cu.with_async(|session| Box::pin(async move {
                let args = &args;
                session.set_cursor_hint(args.get("cursor").and_then(Value::as_str).map(str::to_string));
                if hover {
                    let target = resolve_target(session, args)?;
                    let before = session.cursor();
                    let outcome = session
                        .run_action(
                            Action::Move { target },
                            StepOptions {
                                wait_stable_ms: 0,
                                mode: ModeHint::Auto,
                                prefer_uia: false,
                                batch: None,
                            },
                        )
                        .await?;
                    return Ok::<Value, crate::CuError>(json!({
                        "snapshotId": outcome.snapshot_id,
                        "mode": outcome.method,
                        "cursorBefore": { "x": before.0, "y": before.1 },
                        "hovered": true,
                        "restoredCursor": true,
                    }));
                }
                if explicit_focus {
                    if focus_null {
                        return Err(crate::CuError::UiaUnavailable(
                            "主动失焦（focus:null）本轮未实现".into(),
                        ));
                    }
                    let ref_id = get_str(args, "ref", "").to_string();
                    if ref_id.is_empty() {
                        return Err(crate::CuError::NotAvailable("focus 需要 ref".into()));
                    }
                    // 稳定 ref：交给会话按「uid 是否仍在 + 命名空间是否滚动」判定，
                    // 不再手工比 snapshot id；@s999:1 会得到 StaleRef。
                    let target_id = session.element_of_ref(&ref_id)?.id.clone();
                    let index = session.ref_index_of(&ref_id)?;
                    let from = session
                        .current_elements()
                        .iter()
                        .find(|e| e.focused)
                        .map(|e| e.id.clone());
                    session.focus_index(index as u32).await?;
                    // focus 后做一次短等待观测，确认焦点真的落到同一 ref 上。
                    let observation = session.step_with_wait(Action::Observe, 80).await?;
                    let now = observation
                        .elements
                        .iter()
                        .find(|e| e.focused)
                        .map(|e| e.id.clone());
                    if now.as_deref() != Some(target_id.as_str()) {
                        return Err(crate::CuError::VerifyFailed {
                            expected: format!("焦点落到目标元素 {target_id}"),
                            actual: now.unwrap_or_else(|| "没有任何元素获得焦点".into()),
                        });
                    }
                    return Ok::<Value, crate::CuError>(json!({
                        "snapshotId": observation.snapshot_id,
                        "mode": "uia",
                        "focusChanged": { "from": from, "to": now },
                        "hoverChanged": Value::Null,
                        "restoredCursor": false,
                    }));
                }

                // 只有 point / ref 没给 hover（默认悬停）
                let target = resolve_target(session, args)?;
                let before = session.cursor();
                let outcome = session
                    .run_action(
                        Action::Move { target },
                        StepOptions {
                            wait_stable_ms: 0,
                            mode: ModeHint::Auto,
                            prefer_uia: false,
                            batch: None,
                        },
                    )
                    .await?;
                Ok::<Value, crate::CuError>(json!({
                    "snapshotId": outcome.snapshot_id,
                    "mode": outcome.method,
                    "cursorBefore": { "x": before.0, "y": before.1 },
                    "hovered": true,
                    "restoredCursor": true,
                }))
            }))?;
            Ok(value)
        },
    ));
}

/* ---------------------------------------------------------------- prism-type */

/// 主进程确认通道：不暴露给 AgentDecision，不能由模型用来任意切窗。
fn register_resume(server: &mut McpServer, cu: &Arc<CuMcp>) {
    let cu = Arc::clone(cu);
    server.register(Tool::new(
        "prism-resume",
        format!("仅供主进程 L3 确认路径恢复绑定窗口；第三方窗口在前台时拒绝抢占焦点。{REF_RULE}"),
        json!({ "type": "object", "properties": {} }),
        move |_args| {
            let value = cu.with_async(|session| {
                Box::pin(async move {
                    session.restore_target().await?;
                    let window = session
                        .window()
                        .map(|w| json!({ "title": w.title, "pid": w.pid, "hwnd": w.id }));
                    Ok::<Value, crate::CuError>(json!({ "resumed": true, "window": window }))
                })
            })?;
            Ok(value)
        },
    ));
}

fn run_write(cu: &Arc<CuMcp>, action: &'static str, args: Value) -> Result<Value, String> {
    let wait_stable_ms = args
        .get("waitStableMs")
        .and_then(Value::as_i64)
        .map(|value| value.clamp(0, 5_000) as u64)
        .unwrap_or(0);
    let value = cu.with_async(move |session| Box::pin(async move {
        let args = &args;
        session.set_cursor_hint(args.get("cursor").and_then(Value::as_str).map(str::to_string));
        let (mode, prefer_uia) = match get_str(args, "mode", "auto") {
            "auto" | "" => (ModeHint::Auto, false),
            "pointer" => (ModeHint::Pointer, false),
            "uia" => (ModeHint::Background, true),
            "postmessage" | "background" => (ModeHint::Background, false),
            other => {
                return Err(crate::CuError::NotAvailable(format!(
                    "mode 只支持 auto / pointer / background / uia / postmessage，收到 {other}"
                )))
            }
        };
        if matches!(action, "text" | "paste" | "key") {
            if let Some(ref_id) = args.get("ref").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                let index = session.ref_index_of(ref_id)?;
                let background_write = matches!(mode, ModeHint::Background)
                    || (matches!(mode, ModeHint::Auto)
                        && (session.is_background() || !session.target_is_foreground()));
                if background_write {
                    // 后台/auto 非前台：不调用 SetFocus（会抢输入焦点/前台），
                    // 只把目标下标交给后台写入路径（优先 ValuePattern 直接写值）。
                    session.set_input_target_index(Some(index));
                } else {
                    session.focus_index(index as u32).await?;
                }
            }
        }
        let before_cursor = session.cursor();
        let mut click_count: u32 = 1;
        let mut typed_chars = 0usize;
        let mut key_combo = String::new();
        let mut scroll_dx = 0i32;
        let mut scroll_dy = 0i32;
        let parsed = match action {
            "click" | "doubleClick" | "rightClick" => {
                let target = resolve_target(session, args)?;
                let button = if action == "rightClick" {
                    MouseButton::Right
                } else {
                    match get_str(args, "button", "left") {
                        "right" => MouseButton::Right,
                        "middle" => MouseButton::Middle,
                        _ => MouseButton::Left,
                    }
                };
                click_count = if action == "doubleClick" {
                    2
                } else {
                    args.get("count")
                        .and_then(Value::as_i64)
                        .or_else(|| args.get("clickCount").and_then(Value::as_i64))
                        .unwrap_or(1)
                        .clamp(1, 2) as u32
                };
                if action == "doubleClick" || click_count == 2 {
                    click_count = 2;
                    Action::DoubleClick { target }
                } else {
                    Action::Click { target, button }
                }
            }
            "text" | "paste" => {
                if !args.get("text").map(Value::is_string).unwrap_or(false) {
                    return Err(crate::CuError::NotAvailable("需要字符串 text".into()));
                }
                let text = get_str(args, "text", "").to_string();
                typed_chars = text.chars().count();
                Action::Type { text }
            }
            "key" => {
                let keys = keys_list(args);
                if keys.is_empty() {
                    return Err(crate::CuError::NotAvailable("需要 keys 数组或非空按键字符串".into()));
                }
                key_combo = normalize_keys(&keys)?;
                Action::Key {
                    keys: key_combo.clone(),
                }
            }
            "scroll" => {
                scroll_dx = get_i64(args, "dx", 0) as i32;
                scroll_dy = get_i64(args, "dy", 0) as i32;
                Action::Scroll {
                    target: optional_scroll_target(args),
                    dx: scroll_dx,
                    dy: scroll_dy,
                }
            }
            "drag" => {
                let from = args
                    .get("from")
                    .and_then(target_from_value)
                    .map(Ok)
                    .unwrap_or_else(|| resolve_target(session, args))?;
                let to = args
                    .get("to")
                    .and_then(target_from_value)
                    .or_else(|| {
                        let x = args.get("toX").and_then(Value::as_i64)? as i32;
                        let y = args.get("toY").and_then(Value::as_i64)? as i32;
                        Some(Target::point(x, y))
                    })
                    .ok_or_else(|| {
                        crate::CuError::NotAvailable("drag 需要 to 坐标 {x,y} 或 ref".into())
                    })?;
                Action::Drag { from, to }
            }
            other => {
                return Err(crate::CuError::NotAvailable(format!("不支持的写动作 {other}")));
            }
        };
        let outcome = session
            .run_action(
                parsed,
                StepOptions {
                    wait_stable_ms,
                    mode,
                    prefer_uia,
                    batch: None,
                },
            )
            .await?;
        let minimized = session.is_minimized();
        let after = session.cursor();
        let executed = match action {
            "click" | "doubleClick" | "rightClick" => json!({
                "action": action,
                "at": outcome.point.map(|(x, y)| json!({ "x": x, "y": y })),
                "clickCount": click_count,
                "method": outcome.method,
            }),
            "text" | "paste" => json!({
                "action": "text",
                "chars": typed_chars,
                "method": outcome.method,
            }),
            "key" => json!({
                "action": "key",
                "keys": key_combo,
                "method": outcome.method,
            }),
            "scroll" => json!({
                "action": "scroll",
                "dx": scroll_dx,
                "dy": scroll_dy,
            }),
            _ => json!({ "action": "drag" }),
        };
        let verify = if let Some(reason) = outcome.verify_error.clone() {
            json!({ "ok": Value::Null, "reason": reason })
        } else if minimized {
            json!({
                "ok": Value::Null,
                "reason": "目标窗口最小化，值校验不可用；动作已投递",
            })
        } else {
            verify_action(action, args, &outcome)
        };
        Ok::<Value, crate::CuError>(json!({
            "snapshotId": outcome.snapshot_id,
            "mode": outcome.method,
            "background": outcome.mode == "background",
            "minimized": minimized,
            "executed": executed,
            "verify": verify,
            "cursorBefore": { "x": before_cursor.0, "y": before_cursor.1 },
            "cursor": { "x": after.0, "y": after.1 },
            "clipboardRestored": true,
        }))
    }))?;
    Ok(value)
}

const MODE_SCHEMA: &str = "auto / pointer / background / uia / postmessage";
const TARGET_PROPS_DESC: &str = "ref 或 point{x,y}（也可直接给顶层 x,y）二选一；都不给用当前光标。";

fn target_schema_props(extra: Value) -> Value {
    let mut props = json!({
        "ref": { "type": "string" },
        "point": { "type": "object", "properties": { "x": { "type": "integer" }, "y": { "type": "integer" } } },
        "x": { "type": "integer" },
        "y": { "type": "integer" },
        "mode": { "type": "string", "enum": ["auto", "pointer", "background", "uia", "postmessage"] },
        "cursor": { "type": "string" },
        "waitStableMs": { "type": "integer" },
        "expect": { "type": "object" }
    });
    if let (Some(dst), Some(src)) = (props.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    props
}

fn register_click(server: &mut McpServer, cu: &Arc<CuMcp>) {
    let cu = Arc::clone(cu);
    server.register(Tool::new(
        "prism-click",
        format!("点击目标：{TARGET_PROPS_DESC}button 可选 left/right/middle（默认 left），count 2 或 double=true 为双击。后台与 auto 非前台模式支持 ref 和 point{{x,y}} 点位点击，均不动真实鼠标、不抢前台。"),
        json!({
            "type": "object",
            "properties": target_schema_props(json!({
                "button": { "type": "string", "enum": ["left", "right", "middle"] },
                "count": { "type": "integer" },
                "double": { "type": "boolean" }
            }))
        }),
        move |args| {
            let args = args.clone();
            let act: &'static str = match get_str(&args, "button", "left") {
                "right" => "rightClick",
                _ if get_bool(&args, "double", false)
                    || get_i64(&args, "count", 1) == 2
                    || get_i64(&args, "clickCount", 1) == 2 => "doubleClick",
                _ => "click",
            };
            run_write(&cu, act, args)
        },
    ));
}

fn register_type(server: &mut McpServer, cu: &Arc<CuMcp>) {
    let cu = Arc::clone(cu);
    server.register(Tool::new(
        "prism-type",
        "向输入框输入整段文本 text。可选 ref 指定目标输入框（后台/auto 非前台时不调 SetFocus 抢焦点，直接按 ref 写值）；不给 ref 则优先在最近点击的原生输入框插入符处定向 WM_PASTE（零焦点，不覆盖原内容），非原生输入框再按守护规则输入。不动真实鼠标。",
        json!({
            "type": "object",
            "properties": target_schema_props(json!({ "text": { "type": "string" } }))
        }),
        move |args| {
            let args = args.clone();
            if !args.get("text").map(Value::is_string).unwrap_or(false) {
                return Err("prism-type 需要字符串 text".to_string());
            }
            run_write(&cu, "text", args)
        },
    ));
}

fn register_key(server: &mut McpServer, cu: &Arc<CuMcp>) {
    let cu = Arc::clone(cu);
    server.register(Tool::new(
        "prism-key",
        "按一个按键或组合键，例如 keys=[\"ctrl\",\"s\"] 或直接字符串 \"ctrl+s\"、\"enter\"。可选 ref 先聚焦再按键。一次只发一个组合键。",
        json!({
            "type": "object",
            "properties": target_schema_props(json!({
                "keys": { "type": ["array", "string"] }
            }))
        }),
        move |args| {
            let args = args.clone();
            if keys_list(&args).is_empty() {
                return Err("prism-key 需要非空 keys（如 [\"ctrl\",\"s\"] 或 \"enter\"）".to_string());
            }
            run_write(&cu, "key", args)
        },
    ));
}

fn register_scroll(server: &mut McpServer, cu: &Arc<CuMcp>) {
    let cu = Arc::clone(cu);
    server.register(Tool::new(
        "prism-scroll",
        "滚动页面：dx 正数向右、dy 正数向下（或向上传负数）。可选 ref / point / x,y 指定滚动位置，缺省在当前光标处滚动。",
        json!({
            "type": "object",
            "properties": target_schema_props(json!({
                "dx": { "type": "integer" },
                "dy": { "type": "integer" }
            }))
        }),
        move |args| run_write(&cu, "scroll", args.clone()),
    ));
}

fn register_drag(server: &mut McpServer, cu: &Arc<CuMcp>) {
    let cu = Arc::clone(cu);
    server.register(Tool::new(
        "prism-drag",
        "拖拽：from 与 to（各支持 {x,y} 或 ref），也可给 ref + to {x,y}（或直接 toX/toY）。只发一次按下-移动-抬起。",
        json!({
            "type": "object",
            "properties": target_schema_props(json!({
                "from": {},
                "to": {},
                "toX": { "type": "integer" },
                "toY": { "type": "integer" }
            }))
        }),
        move |args| run_write(&cu, "drag", args.clone()),
    ));
}

fn register_wait(server: &mut McpServer, cu: &Arc<CuMcp>) {
    let cu = Arc::clone(cu);
    server.register(Tool::new(
        "prism-wait",
        "等待 ms 毫秒（默认 200，上限 10000），不读控件树。可选 windowTitleContains：窗口标题一旦出现该子串就立即提前返回。",
        json!({
            "type": "object",
            "properties": {
                "ms": { "type": "integer" },
                "windowTitleContains": { "type": "string" }
            }
        }),
        move |args| {
            let ms = get_i64(args, "ms", 200).clamp(0, crate::mcp::MAX_WAIT_MS as i64) as u64;
            let title_sub = get_str(args, "windowTitleContains", "").to_string();
            let value = cu.with_async(move |session| Box::pin(async move {
                let started = std::time::Instant::now();
                let mut matched = false;
                if title_sub.is_empty() {
                    if ms > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                    }
                } else {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(ms.max(1));
                    loop {
                        if session.window().map(|w| w.title.contains(&title_sub)).unwrap_or(false) {
                            matched = true;
                            break;
                        }
                        if std::time::Instant::now() >= deadline {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
                Ok::<Value, crate::CuError>(json!({
                    "ok": if title_sub.is_empty() { true } else { matched },
                    "matched": matched,
                    "ms": ms,
                    "elapsedMs": started.elapsed().as_millis() as u64,
                    "title": session.window().map(|w| w.title.clone()),
                }))
            }))?;
            Ok(value)
        },
    ));
}

/* ------------------------------------------------------------------ 小工具 */
/* ------------------------------------------------------------------ 小工具 */

fn verify_action(action: &str, args: &Value, outcome: &StepOutcome) -> Value {
    let mut failures: Vec<String> = Vec::new();
    let focused = outcome.focused.as_ref();
    let focused_value = focused.and_then(|element| element.value.as_deref());
    if matches!(action, "text" | "paste") {
        let text = get_str(args, "text", "");
        if text.is_empty() {
            failures.push("输入文本为空，未产生可验证内容".into());
        } else if focused_value.is_some()
            && !focused_value.map(|value| value.contains(text)).unwrap_or(false)
            && !outcome.elements.iter().any(|element| {
                element
                    .value
                    .as_deref()
                    .map(|value| value.contains(text))
                    .unwrap_or(false)
            })
        {
            // 后端写入路径内部已做写后读回校验；此处仅在快照确实带有焦点元素值时做辅助核对，
            // 避免零焦点打字（focusedValue 为 None）或缓存快照未刷新导致误报失败。
            failures.push("焦点字段的值不包含本次输入文本".into());
        }
    }

    // 快照 id 稳定是正确行为：不再把「动作后快照 id 没变」当作失败项，
    // 只按当前元素树 / 焦点 / 稳定态 / 窗口标题与显式 expect 判定。
    let haystack = outcome
        .elements
        .iter()
        .map(|element| {
            format!(
                "{}\n{}",
                element.name,
                element.value.as_deref().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let window_title = outcome
        .window
        .as_ref()
        .map(|window| window.title.as_str());
    if let Some(expect) = args.get("expect") {
        if let Some(expected) = expect.get("textContains").and_then(Value::as_str) {
            if !haystack.contains(expected) {
                failures.push(format!("新状态不包含预期文本「{expected}」"));
            }
        }
        if let Some(expected) = expect.get("textAbsent").and_then(Value::as_str) {
            if haystack.contains(expected) {
                failures.push(format!("新状态仍包含禁止文本「{expected}」"));
            }
        }
        if let Some(expected) = expect.get("focusedRef").and_then(Value::as_str) {
            if !focused
                .map(|element| element.id == expected)
                .unwrap_or(false)
            {
                failures.push(format!("预期焦点元素 {expected} 未获得焦点"));
            }
        }
        if let Some(expected) = expect.get("stable").and_then(Value::as_bool) {
            if outcome.stable != expected {
                failures.push(format!(
                    "stable 预期为 {expected}，实际为 {}",
                    outcome.stable
                ));
            }
        }
        if let Some(expected) = expect.get("windowTitleContains").and_then(Value::as_str) {
            if !window_title
                .map(|title| title.contains(expected))
                .unwrap_or(false)
            {
                failures.push(format!("窗口标题不包含「{expected}」"));
            }
        }
    }

    let expected = args
        .get("expect")
        .map(|value| value.to_string())
        .unwrap_or_else(|| "动作已执行并返回当前稳定快照；文本输入落在焦点字段".into());
    let actual = if failures.is_empty() {
        format!(
            "snapshot {} stable={} focusedValue={}",
            outcome.snapshot_id,
            outcome.stable,
            focused_value.unwrap_or("<none>")
        )
    } else {
        format!(
            "{}；snapshot {} stable={} focusedValue={}",
            failures.join("；"),
            outcome.snapshot_id,
            outcome.stable,
            focused_value.unwrap_or("<none>")
        )
    };
    json!({ "ok": failures.is_empty(), "expected": expected, "actual": actual })
}

/// 可选目标：显式给了 ref / point 才带上，否则交给会话用当前 cursor（滚动默认）。
fn optional_scroll_target(args: &Value) -> Option<Target> {
    if let Some(ref_id) = args.get("ref").and_then(Value::as_str) {
        if !ref_id.trim().is_empty() {
            return Some(Target::element(ref_id));
        }
    }
    args.get("point")
        .and_then(point_from_value)
        .or_else(|| match (args.get("x").and_then(Value::as_i64), args.get("y").and_then(Value::as_i64)) {
            (Some(x), Some(y)) => Some((x as i32, y as i32)),
            _ => None,
        })
        .map(|(x, y)| Target::point(x, y))
}

fn target_from_value(value: &Value) -> Option<Target> {
    if let Some(ref_id) = value.as_str().filter(|s| !s.trim().is_empty()) {
        return Some(Target::element(ref_id));
    }
    point_from_value(value).map(|(x, y)| Target::point(x, y))
}

fn resolve_target(session: &crate::Session, args: &Value) -> CuResult<Target> {
    if let Some(ref_id) = args.get("ref").and_then(Value::as_str) {
        if !ref_id.trim().is_empty() {
            return Ok(Target::element(ref_id));
        }
    }
    if let Some(point) = args.get("point").and_then(point_from_value) {
        return Ok(Target::point(point.0, point.1));
    }
    if let (Some(x), Some(y)) = (args.get("x").and_then(Value::as_i64), args.get("y").and_then(Value::as_i64)) {
        return Ok(Target::point(x as i32, y as i32));
    }
    let (x, y) = session.cursor();
    Ok(Target::point(x, y))
}

fn keys_list(args: &Value) -> Vec<String> {
    match args.get("keys") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// 进程内批次序号：`b1`, `b2`, …（只在后端/模型侧可见，前端只消费 `batch.*` 事件）。
static BATCH_COUNTER: AtomicU64 = AtomicU64::new(0);

struct BatchStep {
    kind: &'static str,
    action: Action,
    mode: ModeHint,
    prefer_uia: bool,
    cursor: Option<String>,
    wait_stable_ms: u64,
    /// text/key 步骤的目标 ref（后台写入时免焦点投递）。
    target_ref: Option<String>,
}

fn next_batch_id() -> String {
    let next = BATCH_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
    format!("b{next}")
}

/// 冻结/取消检查不在这里做：逐个步骤交给 `run_action`，
/// 让它按协议发 `step.failed{code:"YIELDED"}` / `step.yielded{reason:"esc"}` 并返回 `Err(Yielded)`。
fn parse_batch_steps(args: &Value) -> Result<Vec<BatchStep>, String> {
    let default_wait_ms = match args.get("verify").and_then(Value::as_str).unwrap_or("light") {
        "light" | "" => 0,
        "strict" => 200,
        other => return Err(format!("prism-batch verify 只支持 light / strict，收到 {other}")),
    };
    let actions = args
        .get("actions")
        .and_then(Value::as_array)
        .ok_or_else(|| "prism-batch 需要 actions 数组（有序动作列表）".to_string())?;
    if actions.is_empty() {
        return Err("prism-batch 的 actions 不能为空".to_string());
    }
    let mut steps = Vec::with_capacity(actions.len());
    for (offset, item) in actions.iter().enumerate() {
        let pos = offset + 1;
        let (mode, prefer_uia) = match item.get("mode").and_then(Value::as_str).unwrap_or("auto") {
            "auto" | "" => (ModeHint::Auto, false),
            "pointer" => (ModeHint::Pointer, false),
            "background" | "postmessage" => (ModeHint::Background, false),
            "uia" => (ModeHint::Background, true),
            other => {
                return Err(format!(
                    "prism-batch 第 {pos} 步 mode={other} 不支持（auto / pointer / background / uia）"
                ))
            }
        };
        let kind_raw = item.get("kind").or_else(|| item.get("action")).and_then(Value::as_str).unwrap_or("");
        let (kind, action) = match kind_raw {
            "click" => {
                let target = batch_target(item, pos, "click")?;
                let double = get_bool(item, "double", false)
                    || item.get("count").and_then(Value::as_i64) == Some(2);
                let count = item
                    .get("clickCount")
                    .and_then(Value::as_i64)
                    .unwrap_or(1)
                    .clamp(1, 2);
                if double || count == 2 {
                    ("click", Action::DoubleClick { target })
                } else {
                    let button = match item.get("button").and_then(Value::as_str).unwrap_or("left") {
                        "right" => MouseButton::Right,
                        "middle" => MouseButton::Middle,
                        _ => MouseButton::Left,
                    };
                    ("click", Action::Click { target, button })
                }
            }
            "doubleClick" => {
                let target = batch_target(item, pos, "doubleClick")?;
                ("doubleClick", Action::DoubleClick { target })
            }
            "rightClick" => {
                let target = batch_target(item, pos, "rightClick")?;
                (
                    "rightClick",
                    Action::Click {
                        target,
                        button: MouseButton::Right,
                    },
                )
            }
            "move" => {
                let target = batch_target(item, pos, "move")?;
                ("move", Action::Move { target })
            }
            "drag" => {
                let from = batch_target(item, pos, "drag")?;
                let to = item
                    .get("to")
                    .and_then(point_from_value)
                    .map(|(x, y)| Target::point(x, y))
                    .ok_or_else(|| format!("prism-batch 第 {pos} 步 drag 需要 to {{x,y}}"))?;
                ("drag", Action::Drag { from, to })
            }
            "scroll" => {
                let dx = item.get("dx").and_then(Value::as_i64).unwrap_or(0) as i32;
                let dy = item.get("dy").and_then(Value::as_i64).unwrap_or(0) as i32;
                let target = optional_scroll_target(item);
                ("scroll", Action::Scroll { target, dx, dy })
            }
            "text" | "type" => {
                let text = item
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("prism-batch 第 {pos} 步 text 需要字符串 text"))?;
                (
                    "text",
                    Action::Type {
                        text: text.to_string(),
                    },
                )
            }
            "key" => {
                let keys = keys_list(item);
                if keys.is_empty() {
                    return Err(format!("prism-batch 第 {pos} 步 key 需要非空 keys"));
                }
                let combo = normalize_keys(&keys)
                    .map_err(|err| format!("prism-batch 第 {pos} 步：{err}"))?;
                ("key", Action::Key { keys: combo })
            }
            "wait" => {
                let ms = item
                    .get("ms")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    .max(0) as u64;
                (
                    "wait",
                    Action::Wait {
                        ms: ms.min(crate::mcp::MAX_WAIT_MS),
                    },
                )
            }
            other => {
                return Err(format!(
                    "prism-batch 第 {pos} 步 kind={other} 不支持（click / doubleClick / rightClick / move / drag / scroll / text / key / wait）"
                ))
            }
        };
        let target_ref = if matches!(kind, "text" | "key") {
            item.get("ref")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        } else {
            None
        };
        let wait_stable_ms = item
            .get("waitStableMs")
            .and_then(Value::as_i64)
            .map(|v| v.clamp(0, 5_000) as u64)
            .unwrap_or(default_wait_ms);
        steps.push(BatchStep {
            kind,
            action,
            mode,
            prefer_uia,
            cursor: item.get("cursor").and_then(Value::as_str).map(str::to_string),
            wait_stable_ms,
            target_ref,
        });
    }
    Ok(steps)
}

/// 批量步骤的目标：`ref` 优先，其次 `point`（drag 里 point 当作 from）。
fn batch_target(item: &Value, pos: usize, kind: &str) -> Result<Target, String> {
    if let Some(ref_id) = item.get("ref").and_then(Value::as_str) {
        if !ref_id.trim().is_empty() {
            return Ok(Target::element(ref_id));
        }
    }
    if let Some(point) = item.get("point").and_then(point_from_value) {
        return Ok(Target::point(point.0, point.1));
    }
    if let (Some(x), Some(y)) = (item.get("x").and_then(Value::as_i64), item.get("y").and_then(Value::as_i64)) {
        return Ok(Target::point(x as i32, y as i32));
    }
    Err(format!(
        "prism-batch 第 {pos} 步 {kind} 需要 ref 或 point{{x,y}}（或 x,y）"
    ))
}

/// 批量执行：整批放进**同一次** `with_async` 闭包，避免会话锁被别的请求插进两步之间。
fn register_batch(server: &mut McpServer, cu: &Arc<CuMcp>) {
    let cu = Arc::clone(cu);
    server.register(Tool::new(
        "prism-batch",
        format!(
            "一次调用串行执行多个动作（批量内不 look）：每步发 step.begin → batch.step → step.applied|step.failed，整批发 batch.begin / batch.end。默认 fail-fast（失败即停，剩余不执行），continueOnError=true 时继续执行并逐条记录；Esc/取消/冻结立即停（stopped=true）。返回 {{batchId,total,applied,failed,elapsedMs,failedAt,stopped,results}}，不含 elements。verify=light（默认，每步轻量校验不等稳定）/ strict（默认每步等稳定 200ms）；步骤可用 waitStableMs 单独指定，或用 kind=wait + ms 插入短停顿；后台模式 click 支持 point{{x,y}}。{REF_RULE}"
        ),
        json!({
            "type": "object",
            "properties": {
                "actions": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "kind": {
                                "type": "string",
                                "enum": ["click", "doubleClick", "rightClick", "move", "drag", "scroll", "text", "type", "key", "wait"]
                            },
                            "ref": { "type": "string" },
                            "point": {
                                "type": "object",
                                "properties": { "x": { "type": "integer" }, "y": { "type": "integer" } }
                            },
                            "to": {
                                "type": "object",
                                "properties": { "x": { "type": "integer" }, "y": { "type": "integer" } }
                            },
                            "text": { "type": "string" },
                            "keys": { "type": ["array", "string"] },
                            "button": { "type": "string" },
                            "x": { "type": "integer" },
                            "y": { "type": "integer" },
                            "dx": { "type": "integer" },
                            "dy": { "type": "integer" },
                            "ms": { "type": "integer" },
                            "cursor": { "type": "string" },
                            "waitStableMs": { "type": "integer" },
                            "mode": { "type": "string", "enum": ["auto", "pointer", "background", "uia", "postmessage"] }
                        }
                    }
                },
                "verify": { "type": "string", "enum": ["light", "strict"] },
                "continueOnError": { "type": "boolean" },
                "endWith": { "type": "string", "enum": ["none", "screenshot", "look"] }
            },
            "required": ["actions"]
        }),
        move |args| {
            let steps = parse_batch_steps(args)?;
            let continue_on_error = get_bool(args, "continueOnError", false);
            let end_with = get_str(args, "endWith", "none").to_string();
            let value = cu.with_async(move |session| Box::pin(async move {
                let total = steps.len();
                let batch_id = next_batch_id();
                let started = Instant::now();
                let mut begin = json!({ "batchId": batch_id, "total": total });
                if let Some(turn) = session.turn_id() {
                    begin["turnId"] = json!(turn);
                }
                crate::events::emit("batch.begin", begin);

                let mut applied = 0usize;
                let mut failed = 0usize;
                let mut failed_at: Option<usize> = None;
                let mut stopped = false;
                let mut results: Vec<Value> = Vec::with_capacity(total);
                for (offset, step) in steps.into_iter().enumerate() {
                    let index = offset + 1;
                    let opts = StepOptions {
                        wait_stable_ms: step.wait_stable_ms,
                        mode: step.mode,
                        prefer_uia: step.prefer_uia,
                        batch: Some(BatchTag {
                            batch_id: batch_id.clone(),
                            index,
                            total,
                        }),
                    };
                    session.set_cursor_hint(step.cursor.clone());
                    if let Some(ref_id) = &step.target_ref {
                        if let Ok(index) = session.ref_index_of(ref_id) {
                            let bg_write = matches!(step.mode, ModeHint::Background)
                                || (matches!(step.mode, ModeHint::Auto)
                                    && (session.is_background() || !session.target_is_foreground()));
                            if bg_write {
                                session.set_input_target_index(Some(index));
                            } else {
                                let _ = session.focus_index(index as u32).await;
                            }
                        }
                    }
                    match session.run_action(step.action, opts).await {
                        Ok(outcome) => {
                            applied += 1;
                            results.push(json!({
                                "index": index,
                                "kind": step.kind,
                                "ok": true,
                                "method": outcome.method,
                                "elapsedMs": outcome.elapsed_ms,
                            }));
                        }
                        Err(err) => {
                            failed += 1;
                            if failed_at.is_none() {
                                failed_at = Some(index);
                            }
                            results.push(json!({
                                "index": index,
                                "kind": step.kind,
                                "ok": false,
                                "code": err.event_code(),
                            }));
                            // 急停/取消/冻结：停止剩余步骤（stopped=true），与 fail-fast 区分。
                            if matches!(&err, crate::CuError::Yielded { .. })
                                || crate::events::is_frozen()
                            {
                                stopped = true;
                                break;
                            }
                            if !continue_on_error {
                                break;
                            }
                        }
                    }
                }
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let mut end = json!({
                    "batchId": batch_id,
                    "applied": applied,
                    "failed": failed,
                    "total": total,
                    "elapsedMs": elapsed_ms,
                    "failedAt": failed_at,
                    "stopped": stopped,
                });
                if let Some(turn) = session.turn_id() {
                    end["turnId"] = json!(turn);
                }
                crate::events::emit("batch.end", end);

                let mut result = json!({
                    "batchId": batch_id,
                    "total": total,
                    "applied": applied,
                    "failed": failed,
                    "elapsedMs": elapsed_ms,
                    "failedAt": failed_at,
                    "stopped": stopped,
                    "results": results,
                });
                if end_with == "screenshot" {
                    if let Some((png_bytes, w, h)) = session.backend_mut().quick_screenshot_png() {
                        use base64::Engine as _;
                        result["image"] = json!({
                            "format": "png",
                            "dataBase64": base64::engine::general_purpose::STANDARD.encode(png_bytes),
                            "width": w,
                            "height": h
                        });
                    }
                } else if end_with == "look" {
                    if let Ok(obs) = session.step_with_wait(Action::Observe, 0).await {
                        result["snapshotId"] = json!(obs.snapshot_id);
                        result["elements"] = serde_json::to_value(&obs.elements).unwrap_or(Value::Null);
                    }
                }
                Ok::<Value, crate::CuError>(result)
            }))?;
            Ok(value)
        },
    ));
}

/* ----------------------------------------------------------------- prism-esc */

/// 两下 Esc 急停的显式入口：**不取会话锁**（与 prism-cancel 同），
/// 否则在途动作持锁时这一步会被自己挡住，急停就失效了。
fn register_esc(server: &mut McpServer, _cu: &Arc<CuMcp>) {
    server.register(Tool::new(
        "prism-esc",
        format!(
            "两下 Esc 急停的显式入口（不取会话锁，立即返回）：默认等价于按一次 Esc——首次只预警 esc.warn（windowMs 1400，可继续操作），窗口内第二次冻结并发 session.end{{reason:\"esc\"}}；confirm=true 表示用户确认恢复冻结并发 session.resume。{REF_RULE}"
        ),
        json!({
            "type": "object",
            "properties": { "confirm": { "type": "boolean" } }
        }),
        move |args| {
            if get_bool(args, "confirm", false) {
                let resumed = crate::events::confirm_resume("user-confirm");
                return Ok(json!({ "resumed": resumed, "frozen": false }));
            }
            let (warned, frozen) = match crate::events::handle_esc_press() {
                crate::events::EscOutcome::Warn { .. } => (true, false),
                crate::events::EscOutcome::Frozen => (false, true),
                crate::events::EscOutcome::Ignored => (false, true),
            };
            Ok(json!({
                "warned": warned,
                "frozen": frozen,
                "windowMs": crate::events::ESC_WINDOW_MS,
            }))
        },
    ));
}

/* -------------------------------------------------------------- prism-screenshot */

fn register_screenshot(server: &mut McpServer, cu: &Arc<CuMcp>) {
    let cu = Arc::clone(cu);
    server.register(Tool::new(
        "prism-screenshot",
        "纯截图（不做 OCR）：直接返回窗口 PNG base64、尺寸、screenRect 与 DPI，供多模态模型看图定位坐标。window 为最上层时走快速通道。用图中坐标换算屏幕 DIP：screenRect.x + px * screenRect.w / width。",
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "目标描述（仅提示记录，不参与识别）" },
                "waitStableMs": { "type": "integer", "description": "非快速通道下等待稳定上限 ms，0-5000，默认 0" }
            }
        }),
        move |args| {
            let query = get_str(args, "query", "").trim().to_string();
            let wait = get_i64(args, "waitStableMs", 0).clamp(0, 5_000) as u64;
            let value = cu.with_async(move |session| Box::pin(async move {
                if let Some((png_bytes, width, height)) = session.backend_mut().quick_screenshot_png() {
                    use base64::Engine as _;
                    let png = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
                    let window = session.window().map(|w| json!({
                        "x": w.x, "y": w.y, "w": w.w, "h": w.h, "title": w.title
                    }));
                    let dpi_fast = session.dpi_scale();
                    let screen_rect = session
                        .window()
                        .map(|w| json!({
                            "x": (w.x as f64 * dpi_fast).round() as i32,
                            "y": (w.y as f64 * dpi_fast).round() as i32,
                            "w": width,
                            "h": height
                        }))
                        .unwrap_or(json!({ "x": 0, "y": 0, "w": width, "h": height }));
                    let hint = format!("直接读图给出目标屏幕 DIP 坐标后调 prism-click 等动作（point 或 x,y）。{}", if query.is_empty() { String::new() } else { format!("备注：{query}") });
                    return Ok::<Value, crate::CuError>(json!({
                        "snapshotId": session.current_snapshot_id(),
                        "via": "screenshot",
                        "fast": true,
                        "image": {
                            "format": "png",
                            "dataBase64": png,
                            "width": width,
                            "height": height,
                            "screenRect": screen_rect
                        },
                        "window": window,
                        "dpiScale": session.dpi_scale(),
                        "hint": hint
                    }));
                }
                let observation = session.step_with_wait(Action::Screenshot, wait).await?;
                let png = observation.screenshot.clone().ok_or_else(|| {
                    crate::CuError::CaptureFailed("后端没有返回截图".into())
                })?;
                let window = session.window().map(|w| json!({
                    "x": w.x, "y": w.y, "w": w.w, "h": w.h, "title": w.title
                }));
                let screen_rect = session.screenshot_frame().map(|(x, y, w, h)| json!({
                    "x": x, "y": y, "w": w, "h": h
                }));
                Ok::<Value, crate::CuError>(json!({
                    "snapshotId": observation.snapshot_id,
                    "via": "screenshot",
                    "image": {
                        "format": "png",
                        "dataBase64": png,
                        "width": observation.width,
                        "height": observation.height,
                        "screenRect": screen_rect
                    },
                    "window": window,
                    "dpiScale": session.dpi_scale(),
                    "hint": "直接读图给出目标屏幕 DIP 坐标后调 prism-click 等动作（point 或 x,y）。"
                }))
            }))?;
            Ok(value)
        },
    ));
}

fn register_done(server: &mut McpServer, cu: &Arc<CuMcp>) {
    let cu = Arc::clone(cu);
    server.register(Tool::new(
        "prism-done",
        "确认整个桌面任务已全部完成时调用一次：结束本轮并发 session.end{reason:done}，覆盖层辉光与状态随之收起；之后仍可继续发起新任务。",
        json!({ "type": "object", "properties": {} }),
        move |_args| {
            let value = cu.with_async(|session| Box::pin(async move {
                session.finish_turn();
                crate::events::emit_session_done();
                Ok::<Value, crate::CuError>(json!({ "done": true }))
            }))?;
            Ok(value)
        },
    ));
}

fn point_from_value(value: &Value) -> Option<(i32, i32)> {
    if let Some(arr) = value.as_array() {
        if arr.len() >= 2 {
            return Some((arr[0].as_i64()? as i32, arr[1].as_i64()? as i32));
        }
    }
    Some((
        value.get("x")?.as_i64()? as i32,
        value.get("y")?.as_i64()? as i32,
    ))
}

/// 把一个 keys 数组归一成单个 chord（如 ["Win","R"] -> "win+r"）。
///
/// 只接受一个组合键：修饰键在前、主键在后。连按（如 ["ctrl+c","enter"]）会让
/// 一次调用同时完成打开与提交两步，绕过针对单个动作的复核，因此直接拒绝。
pub(crate) fn normalize_keys(raw: &[String]) -> CuResult<String> {
    let mut tokens: Vec<String> = Vec::new();
    for item in raw {
        tokens.extend(split_chord(item));
    }
    let key = match tokens.pop() {
        Some(key) => key,
        None => {
            return Err(crate::CuError::NotAvailable(
                "key 动作需要至少一个按键".into(),
            ))
        }
    };
    let mut mods: Vec<&'static str> = Vec::new();
    for token in &tokens {
        match canonical_modifier(token) {
            Some(modifier) => {
                if !mods.contains(&modifier) {
                    mods.push(modifier);
                }
            }
            None => {
                return Err(crate::CuError::NotAvailable(format!(
                    "keys 只支持单个组合键（修饰键在前、主键在后），不支持连按：{}",
                    raw.join("+")
                )))
            }
        }
    }
    mods.sort_by_key(|modifier| modifier_rank(modifier));
    let raw_key = key.clone();
    let key = canonical_key(&key).ok_or_else(|| {
        crate::CuError::NotAvailable(format!("非法键名：{raw_key}（只接受常见按键与单个可打印字符）"))
    })?;
    if mods.is_empty() {
        return Ok(key);
    }
    Ok(format!("{}+{key}", mods.join("+")))
}

/// 按 xdotool 风格拆开 chord；"+" 本身也是合法主键（"ctrl++" 表示 ctrl 加加号）。
pub(crate) fn split_chord(item: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut chars = item.trim().chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '+' {
            if current.is_empty() {
                parts.push("+".to_string());
                while matches!(chars.peek(), Some('+')) {
                    chars.next();
                }
            } else {
                parts.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

fn canonical_modifier(token: &str) -> Option<&'static str> {
    match token.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" | "control_l" | "control_r" | "ctrl_l" | "ctrl_r" => Some("ctrl"),
        "shift" | "shift_l" | "shift_r" => Some("shift"),
        "alt" | "option" | "opt" | "alt_l" | "alt_r" | "mod1" => Some("alt"),
        "super" | "cmd" | "command" | "meta" | "win" | "windows" | "mod4" | "lwin" | "rwin" => {
            Some("win")
        }
        "fn" | "function" => Some("fn"),
        _ => None,
    }
}

fn modifier_rank(modifier: &str) -> u8 {
    match modifier {
        "ctrl" => 0,
        "shift" => 1,
        "alt" => 2,
        "win" => 3,
        _ => 4,
    }
}

/// 主键统一成小写规范名；computer-use-rs 对小写修饰键另有大小写语义，
/// 归一后 "Ctrl","C" 不会被解析成 ctrl+shift+c。
///
/// 只放行三类：已知命名键 / F1–F24 / 单个可打印 ASCII 字符；其余一律视为非法键名，
/// 避免把 "c enter" 这类连按或拼写错误静默送进原生层。
fn canonical_key(token: &str) -> Option<String> {
    let key = token.trim().to_ascii_lowercase();
    if key.is_empty() {
        return None;
    }
    let named = match key.as_str() {
        "ctrl" | "control" => "ctrl",
        "shift" => "shift",
        "alt" | "option" | "opt" => "alt",
        "super" | "cmd" | "command" | "meta" | "win" | "windows" => "win",
        "fn" | "function" => "fn",
        "return" | "enter" | "kp_enter" => "enter",
        "home" | "begin" => "home",
        "end" => "end",
        "esc" | "escape" => "esc",
        "space" | "spacebar" | "space_bar" => "space",
        "back_space" | "backspace" => "backspace",
        "del" | "delete" | "forwarddelete" | "forward_delete" => "delete",
        "ins" | "insert" | "help" => "insert",
        "page_up" | "pageup" | "prior" => "pageup",
        "page_down" | "pagedown" | "next" => "pagedown",
        "caps_lock" | "capslock" => "capslock",
        "up" | "uparrow" | "arrow_up" | "arrowup" => "up",
        "down" | "arrow_down" | "arrowdown" => "down",
        "left" | "arrow_left" | "arrowleft" => "left",
        "right" | "arrow_right" | "arrowright" => "right",
        "print" | "print_screen" | "printscreen" => "printscreen",
        _ => "",
    };
    if !named.is_empty() {
        return Some(named.to_string());
    }
    if let Some(n) = key.strip_prefix('f').and_then(|rest| rest.parse::<u8>().ok()) {
        if (1..=24).contains(&n) {
            return Some(format!("f{n}"));
        }
    }
    let mut chars = key.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        if ch.is_ascii_graphic() {
            return Some(ch.to_string());
        }
    }
    None
}

#[cfg(test)]
mod key_normalization_tests {
    use super::normalize_keys;
    use crate::CuError;

    fn chord(parts: &[&str]) -> String {
        let raw: Vec<String> = parts.iter().map(|part| part.to_string()).collect();
        normalize_keys(&raw).expect("应能归一")
    }

    fn rejected(parts: &[&str]) -> String {
        let raw: Vec<String> = parts.iter().map(|part| part.to_string()).collect();
        match normalize_keys(&raw) {
            Err(CuError::NotAvailable(message)) => message,
            other => panic!("应拒绝，实际 {other:?}"),
        }
    }

    #[test]
    fn win_r_is_one_lowercase_chord() {
        assert_eq!(chord(&["Win", "R"]), "win+r");
        assert_eq!(chord(&["super+r"]), "win+r");
    }

    #[test]
    fn modifiers_are_sorted_and_deduplicated() {
        assert_eq!(chord(&["Ctrl", "Shift", "T"]), "ctrl+shift+t");
        assert_eq!(chord(&["ctrl+c"]), "ctrl+c");
        assert_eq!(chord(&["Ctrl", "Ctrl", "C"]), "ctrl+c");
        assert_eq!(chord(&["ctrl+shift", "t"]), "ctrl+shift+t");
    }

    #[test]
    fn key_aliases_are_canonical() {
        assert_eq!(chord(&["Return"]), "enter");
        assert_eq!(chord(&["alt", "F4"]), "alt+f4");
        assert_eq!(chord(&["shift"]), "shift");
        assert_eq!(chord(&["ctrl++"]), "ctrl++");
    }

    #[test]
    fn sequential_chords_are_rejected() {
        let message = rejected(&["ctrl+c", "enter"]);
        assert!(message.contains("不支持连按"), "{message}");
        let message = rejected(&["ctrl", "alt", "c", "d"]);
        assert!(message.contains("不支持连按"), "{message}");
    }

    #[test]
    fn empty_keys_are_rejected() {
        let message = rejected(&["  "]);
        assert!(message.contains("至少一个按键"), "{message}");
    }

    #[test]
    fn illegal_key_names_are_rejected() {
        let message = rejected(&["ctrl+c enter"]);
        assert!(message.contains("非法键名"), "{message}");
        let message = rejected(&["ctrl+unknownkey"]);
        assert!(message.contains("非法键名"), "{message}");
    }

    #[test]
    fn function_keys_and_printable_keys_stay_valid() {
        assert_eq!(chord(&["alt", "F4"]), "alt+f4");
        assert_eq!(chord(&["F12"]), "f12");
        assert_eq!(chord(&["ctrl", "/"]), "ctrl+/");
    }
}
