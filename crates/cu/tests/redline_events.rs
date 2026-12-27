//! 合规红线回归：事件流任何路径都不得泄露完整窗口标题、输入文本、控件 value、截图 base64。
//!
//! 覆盖失败路径（`step.failed.message`）与 `targetTitle`（≤80 字符、不含完整标题）。

use prism_cu::backend::MemoryBackend;
use prism_cu::events;
use prism_cu::{ModeHint, Session, StepOptions};
use prism_shared::{Action, MouseButton, Target};
use serde_json::Value;

#[tokio::test]
async fn event_stream_never_leaks_full_title_or_text_or_value() {
    let mut backend = MemoryBackend::new();
    let full_title = format!("机密标题-{}", "长".repeat(120));
    assert!(full_title.chars().count() > 80);
    backend.nodes[0].name = full_title.clone();
    backend.nodes[4].value = Some("敏感值-4096".into());

    events::start_capture();
    let _ = events::drain_captured();
    let mut session = Session::new(Box::new(backend)).with_timing(60, 5);
    let session_id = session.session_id().to_string();

    // 1) 正常动作链：observe → click → type(secret) → key → scroll。
    let obs = session.step(Action::Observe).await.expect("observe");
    let button_ref = obs
        .elements
        .iter()
        .find(|e| e.name == "确定")
        .unwrap()
        .id
        .clone();
    session
        .step(Action::Click {
            target: Target::element(button_ref),
            button: MouseButton::Left,
        })
        .await
        .expect("click");
    let secret = "secret-text-7071";
    session
        .step(Action::Type {
            text: secret.into(),
        })
        .await
        .expect("type");
    session
        .step(Action::Key {
            keys: "enter".into(),
        })
        .await
        .expect("key");
    session
        .step(Action::Scroll {
            target: None,
            dx: 0,
            dy: 120,
        })
        .await
        .expect("scroll");

    // 2) 失败路径：非前台 + 显式 pointer 必须报 TARGET_NOT_FOREGROUND，且 message 不能带标题。
    session.backend_mut().as_memory_mut().unwrap().target_in_foreground = false;
    let err = session
        .run_action(
            Action::Click {
                target: Target::point(160, 140),
                button: MouseButton::Left,
            },
            StepOptions {
                mode: ModeHint::Pointer,
                ..StepOptions::default()
            },
        )
        .await
        .expect_err("非前台 pointer 必须被拒");
    assert_eq!(err.event_code(), "TARGET_NOT_FOREGROUND");

    events::stop_capture();
    let captured: Vec<Value> = events::drain_captured()
        .into_iter()
        .filter(|event| event.get("sessionId").and_then(Value::as_str) == Some(session_id.as_str()))
        .collect();
    assert!(captured.len() >= 10, "应有完整事件流：{}", captured.len());

    let mut saw_warn_title = false;
    let mut saw_failed = false;
    for event in &captured {
        let name = event["event"].as_str().unwrap_or("");
        let blob = serde_json::to_string(event).unwrap_or_default();
        // 规则 1：完整标题（>80 字符）绝不能出现在任何事件里。
        assert!(
            !blob.contains(&full_title),
            "{name} 泄露了完整窗口标题：{blob}"
        );
        // 允许出现的只有截断到 80 字符的 targetTitle，且不得包含第 81 个字符之后的片段。
        if let Some(title) = event.get("targetTitle").and_then(Value::as_str) {
            saw_warn_title = true;
            assert!(title.chars().count() <= 80, "targetTitle 超长：{name}");
            assert!(!title.contains(&"长".repeat(81)), "targetTitle 未截断");
        }
        // 规则 2：输入文本 / 控件 value 不进任何事件。
        assert!(!blob.contains(secret), "{name} 泄露输入文本：{blob}");
        assert!(!blob.contains("敏感值-4096"), "{name} 泄露控件 value：{blob}");
        // 规则 3：事件不带截图字段与 base64。
        assert!(event.get("screenshot").is_none(), "{name} 不应带 screenshot 字段");
        assert!(!blob.contains("iVBOR"), "{name} 泄露 base64 截图");
        // 规则 4：失败事件 message 只能是简短日志文本（≤200 字符）。
        if name == "step.failed" {
            saw_failed = true;
            if let Some(message) = event.get("message").and_then(Value::as_str) {
                assert!(message.chars().count() <= 200, "message 超长：{message}");
                assert!(!message.contains("机密标题"), "message 泄露窗口标题：{message}");
            }
        }
    }
    assert!(saw_warn_title, "正常路径应产出至少一条带 targetTitle 的事件");
    assert!(saw_failed, "失败路径必须产出 step.failed");
}
