//! prism-cu 会话与事件协议测试。
//!
//! 依据：协议字段与状态流转约定。
//!
//! 事件断言一律走 `events::start_capture()` + `drain_captured()`，并按 `sessionId` 过滤：
//! capture 是**进程全局**的，并发时不能假设「缓冲里只有我的事件」。
//! 但 `start_capture()` 会清空全局缓冲，所以本文件所有用到 capture 的用例共用一把
//! `GLOBAL_LOCK` 串行执行（涉及全局 Esc 冻结 / 取消的用例本来就要求串行）。
//!
//! 铁律：断言失败时先看是「功能未实现」还是「测试写法不符协议」——测试不得为了变绿而放宽。

use prism_cu::backend::{
    CuBackend, LightState, MemNode, MemoryBackend, NodeSnapshot, Snapshot, WindowMeta,
};
use prism_cu::mcp::build_server;
use prism_cu::{events, CuError, CuResult, ModeHint, Session, StepOptions, StepOutcome};
use prism_mcp::McpServer;
use prism_shared::{Action, MouseButton, Point, Target};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/* ------------------------------------------------------------------ 并发闸门 */

static GLOBAL_LOCK: Mutex<()> = Mutex::new(());

fn global_guard() -> MutexGuard<'static, ()> {
    GLOBAL_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/* -------------------------------------------------------------- 事件采集工具 */

/// 采集本会话（按 sessionId 过滤）的事件；每次 `pump` 取走新增部分并累积。
struct Capture {
    sid: String,
    items: Vec<Value>,
}

impl Capture {
    fn start(session: &Session) -> Self {
        let sid = session.session_id().to_string();
        events::start_capture();
        Self {
            sid,
            items: Vec::new(),
        }
    }

    fn pump(&mut self) -> Vec<Value> {
        let fresh: Vec<Value> = events::drain_captured()
            .into_iter()
            .filter(|event| event.get("sessionId").and_then(Value::as_str) == Some(self.sid.as_str()))
            .collect();
        self.items.extend(fresh.iter().cloned());
        fresh
    }

    fn all(&mut self) -> Vec<Value> {
        self.pump();
        self.items.clone()
    }
}

fn drain_for(sid: &str) -> Vec<Value> {
    events::drain_captured()
        .into_iter()
        .filter(|event| event.get("sessionId").and_then(Value::as_str) == Some(sid))
        .collect()
}

fn ev_name(value: &Value) -> &str {
    value.get("event").and_then(Value::as_str).unwrap_or("")
}

fn named<'a>(events: &'a [Value], name: &str) -> Vec<&'a Value> {
    events.iter().filter(|event| ev_name(event) == name).collect()
}

fn count_named(events: &[Value], name: &str) -> usize {
    named(events, name).len()
}

fn dump(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| serde_json::to_string(event).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_keys_subset(event: &Value, allowed: &[&str]) {
    let obj = event.as_object().expect("事件必须是 JSON 对象");
    let mut unexpected: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|key| !allowed.contains(key))
        .collect();
    unexpected.sort_unstable();
    assert!(
        unexpected.is_empty(),
        "事件 {} 出现协议之外的字段：{unexpected:?}\n事件：{}",
        ev_name(event),
        serde_json::to_string(event).unwrap_or_default()
    );
}

fn assert_window_four_fields(window: &Value, ctx: &str) {
    let obj = window
        .as_object()
        .unwrap_or_else(|| panic!("{ctx} 的 window 必须是对象或 null，实际 {window}"));
    let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec!["h", "w", "x", "y"],
        "{ctx} 的 window 必须是 DIP 四字段 {{x,y,w,h}}，实际 {window}"
    );
    for key in keys {
        assert!(
            obj.get(key).map(Value::is_i64).unwrap_or(false),
            "{ctx} 的 window.{key} 必须是整数（DIP），实际 {window}"
        );
    }
}

fn assert_step_begin_shape(event: &Value, kind: &str) {
    assert_eq!(event["kind"], kind, "step.begin.kind：{event}");
    assert_eq!(event["backend"], "memory", "step.begin.backend：{event}");
    for key in ["x", "y"] {
        assert!(
            event.get(key).is_some(),
            "step.begin 缺少 {key}（无坐标点时应为 null）：{event}"
        );
        assert!(
            event[key].is_number() || event[key].is_null(),
            "step.begin.{key} 必须是数字或 null：{event}"
        );
    }
    assert!(event["turnId"].is_string(), "step.begin 缺少 turnId：{event}");
    assert!(
        event["stepSeq"].as_u64().is_some(),
        "step.begin 缺少 stepSeq：{event}"
    );
    assert!(
        matches!(event["mode"].as_str(), Some("pointer") | Some("background")),
        "step.begin.mode 必须是 pointer/background：{event}"
    );
    assert!(
        event.get("window").is_some(),
        "step.begin 缺少 window（可为 null）：{event}"
    );
    if event["window"].is_object() {
        assert_window_four_fields(&event["window"], "step.begin");
    }
    assert!(
        event["dpiScale"].is_number(),
        "step.begin 缺少 dpiScale：{event}"
    );
}

fn assert_step_applied_shape(event: &Value) {
    assert!(
        event["snapshotId"].is_string(),
        "step.applied 缺少 snapshotId：{event}"
    );
    assert!(
        event["turnId"].is_string(),
        "step.applied 缺少 turnId：{event}"
    );
    assert!(
        event["stepSeq"].as_u64().is_some(),
        "step.applied 缺少 stepSeq：{event}"
    );
    assert!(event["kind"].is_string(), "step.applied 缺少 kind：{event}");
    assert!(
        matches!(event["mode"].as_str(), Some("pointer") | Some("background")),
        "step.applied.mode 必须是 pointer/background：{event}"
    );
    assert!(
        event["elapsedMs"].as_u64().is_some(),
        "step.applied.elapsedMs 必须是实测整数：{event}"
    );
    assert!(
        matches!(
            event["verified"].as_str(),
            Some("full") | Some("lightweight")
        ),
        "step.applied.verified 必须是 full/lightweight：{event}"
    );
    assert!(
        event["stable"].is_boolean(),
        "step.applied 缺少 stable：{event}"
    );
    assert!(
        event["changed"].is_boolean(),
        "step.applied 缺少 changed：{event}"
    );
    assert!(
        event.get("window").is_some(),
        "step.applied 缺少 window（可为 null）：{event}"
    );
    if event["window"].is_object() {
        assert_window_four_fields(&event["window"], "step.applied");
    }
    assert!(
        event["dpiScale"].is_number(),
        "step.applied 缺少 dpiScale：{event}"
    );
}

/* ------------------------------------------------------------- 会话/后端工具 */

fn memory_session() -> Session {
    Session::new(Box::new(MemoryBackend::new())).with_timing(120, 5)
}

fn memory_session_with_shot() -> Session {
    Session::new(Box::new(MemoryBackend::new().with_screenshot())).with_timing(120, 5)
}

fn mem(session: &mut Session) -> &mut MemoryBackend {
    session
        .backend_mut()
        .as_memory_mut()
        .expect("测试应使用 MemoryBackend")
}

async fn run_ok(session: &mut Session, action: Action) -> StepOutcome {
    let label = format!("{action:?}");
    session
        .run_action(action, StepOptions::default())
        .await
        .unwrap_or_else(|err| panic!("动作 {label} 应成功，实际 {err:?}"))
}

/* --------------------------------------------------------------- MCP 层工具 */

fn call_tool(server: &McpServer, tool: &str, args: Value) -> (bool, String) {
    let line = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": args }
    })
    .to_string();
    let response = server.handle_line(&line).expect("tools/call 必须有响应");
    let result = &response["result"];
    let is_error = result["isError"].as_bool().expect("result.isError");
    let text = result["content"][0]["text"]
        .as_str()
        .expect("result.content[0].text")
        .to_string();
    (is_error, text)
}

fn call_ok(server: &McpServer, tool: &str, args: Value) -> Value {
    let (is_error, text) = call_tool(server, tool, args);
    assert!(!is_error, "{tool} 失败：{text}");
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("{tool} 结果不是 JSON：{err}\n{text}"))
}

fn call_batch(server: &McpServer, actions: Value, continue_on_error: Option<bool>) -> (bool, Value) {
    let mut args = json!({ "actions": actions });
    if let Some(flag) = continue_on_error {
        args["continueOnError"] = json!(flag);
    }
    let (is_error, text) = call_tool(server, "prism-batch", args);
    let value: Value = serde_json::from_str(&text)
        .unwrap_or_else(|err| panic!("prism-batch 结果不是 JSON：{err}\n{text}"));
    (is_error, value)
}

/* ---- 测试分组 ---- */

#[tokio::test]
async fn b1_cached_ten_steps_stay_lightweight() {
    let _guard = global_guard();
    let mut session = memory_session_with_shot();
    let mut cap = Capture::start(&session);

    // prism-look 等价路径：Observe 走完整等待。
    let look = run_ok(&mut session, Action::Observe).await;
    assert_eq!(look.verified, "full", "Observe 必须走完整校验");
    assert!(look.stable, "Observe 必须判稳");
    assert_eq!(look.snapshot_id, "s0");
    assert_eq!(look.elements.len(), 5);
    let snapshots_after_look = mem(&mut session).snapshots;
    let probes_after_look = mem(&mut session).probes;

    for index in 0..10 {
        let started = Instant::now();
        let outcome = run_ok(
            &mut session,
            Action::Move {
                target: Target::point(300 + index as i32 * 7, 320),
            },
        )
        .await;
        let wall_ms = started.elapsed().as_millis() as u64;
        assert_eq!(
            outcome.verified,
            "lightweight",
            "第 {} 步缓存命中必须标 lightweight",
            index + 1
        );
        assert!(!outcome.stable, "轻量校验不得谎称已稳定（第 {} 步）", index + 1);
        assert_eq!(
            outcome.snapshot_id, "s0",
            "结构不变时快照 id 不得滚动（第 {} 步）",
            index + 1
        );
        assert_eq!(
            outcome.elements.len(),
            5,
            "轻量步应复用缓存元素（第 {} 步）",
            index + 1
        );
        assert!(
            outcome.elapsed_ms <= 100,
            "第 {} 步 elapsed_ms={} 超过 100ms 设计目标",
            index + 1,
            outcome.elapsed_ms
        );
        assert!(
            wall_ms <= 100,
            "第 {} 步墙钟 {}ms 超过 100ms 设计目标",
            index + 1,
            wall_ms
        );
    }

    let snapshots_after = mem(&mut session).snapshots;
    let probes_after = mem(&mut session).probes;
    assert_eq!(
        snapshots_after, snapshots_after_look,
        "缓存命中步不得再整树抓快照（snapshots {} → {}）",
        snapshots_after_look, snapshots_after
    );
    assert_eq!(
        probes_after,
        probes_after_look + 10,
        "10 步动作应恰好做 10 次轻量校验（probes {} → {}）",
        probes_after_look,
        probes_after
    );

    let look2 = run_ok(&mut session, Action::Observe).await;
    assert_eq!(look2.verified, "full", "显式 Observe 仍走完整等待");
    assert!(look2.stable);
    assert_eq!(
        mem(&mut session).probes,
        probes_after,
        "Observe 不得走轻量校验（probes 不应增长）"
    );

    let events_all = cap.all();
    let applied = named(&events_all, "step.applied");
    assert_eq!(
        applied.len(),
        12,
        "1(look)+10(动作)+1(look) 应有 12 个 step.applied：\n{}",
        dump(&events_all)
    );
    assert_eq!(applied[0]["verified"], "full");
    assert_eq!(applied[0]["stable"], true);
    for (index, event) in applied[1..11].iter().enumerate() {
        assert_eq!(
            event["verified"], "lightweight",
            "第 {} 步 step.applied.verified：{event}",
            index + 1
        );
        assert_eq!(event["stable"], false, "第 {} 步 step.applied.stable", index + 1);
        assert!(
            event["elapsedMs"].as_u64().is_some(),
            "elapsedMs 必须是实测整数：{event}"
        );
    }
    assert_eq!(applied[11]["verified"], "full");
    assert_eq!(applied[11]["stable"], true);
}

#[test]
fn b1_prism_look_reports_full_verification() {
    let _guard = global_guard();
    let session = memory_session_with_shot();
    let sid = session.session_id().to_string();
    let server = build_server(session);
    events::start_capture();

    let looked = call_ok(&server, "prism-look", json!({ "limit": 40 }));
    assert!(
        looked.get("elements").map(Value::is_array).unwrap_or(false),
        "prism-look 必须仍返回完整 elements：{looked}"
    );

    let events_all = drain_for(&sid);
    let applied = named(&events_all, "step.applied");
    let last = applied.last().expect("prism-look 应产生 step.applied");
    assert_eq!(last["verified"], "full", "prism-look 必须走完整校验：{last}");
    assert_eq!(last["stable"], true, "prism-look 必须判稳：{last}");
    assert_eq!(last["kind"], "observe");
}

#[test]
fn b1_prism_type_response_omits_elements() {
    let _guard = global_guard();
    let server = build_server(memory_session());

    let (is_error, text) = call_tool(
        &server,
        "prism-click", json!({  "point": { "x": 160, "y": 140 } }),
    );
    assert!(!is_error, "prism-type click 失败：{text}");
    assert!(
        !text.contains("\"elements\""),
        "prism-type 响应不得回传全量 elements：{text}"
    );
    let value: Value = serde_json::from_str(&text).expect("prism-type 结果必须是 JSON");
    assert_eq!(value["executed"]["action"], "click");
    assert_eq!(value["background"], false, "memory 前台点击应标 background=false：{value}");
    assert_eq!(value["mode"], "pointer", "pointer 点击 method 应为 pointer：{value}");
}

/* ---- 测试分组 ---- */

#[tokio::test]
async fn b2_stable_refs_survive_five_steps_without_look() {
    let _guard = global_guard();
    let mut session = memory_session();
    let mut cap = Capture::start(&session);

    let look = run_ok(&mut session, Action::Observe).await;
    let refs: Vec<String> = look.elements.iter().map(|element| element.id.clone()).collect();
    assert_eq!(refs[1], "@s0:1", "初始命名空间应为 s0：{refs:?}");

    let actions = vec![
        Action::Move {
            target: Target::element(refs[1].clone()),
        },
        Action::Move {
            target: Target::element(refs[2].clone()),
        },
        Action::Click {
            target: Target::element(refs[1].clone()),
            button: MouseButton::Left,
        },
        Action::Move {
            target: Target::element(refs[3].clone()),
        },
        Action::Click {
            target: Target::element(refs[2].clone()),
            button: MouseButton::Left,
        },
    ];
    for (index, action) in actions.into_iter().enumerate() {
        let outcome = session
            .run_action(action, StepOptions::default())
            .await
            .unwrap_or_else(|err| panic!("第 {} 步用同一批 ref 失败：{err:?}", index + 1));
        assert_eq!(
            outcome.snapshot_id,
            "s0",
            "结构不变时快照 id 不得滚动（第 {} 步）",
            index + 1
        );
        let ids: Vec<&str> = outcome
            .elements
            .iter()
            .map(|element| element.id.as_str())
            .collect();
        for reference in &refs {
            assert!(
                ids.contains(&reference.as_str()),
                "第 {} 步后 ref {reference} 不应消失：{ids:?}",
                index + 1
            );
        }
    }

    let events_all = cap.all();
    assert_eq!(
        count_named(&events_all, "step.failed"),
        0,
        "稳定 ref 路径不应出现失败事件：\n{}",
        dump(&events_all)
    );
    assert!(
        !dump(&events_all).contains("STALE_REF"),
        "不 look 连发 5 步不得出现 STALE_REF：\n{}",
        dump(&events_all)
    );
}

#[tokio::test]
async fn b2_structural_change_rolls_snapshot_and_stales_old_refs() {
    let _guard = global_guard();
    let mut session = memory_session();
    let mut cap = Capture::start(&session);

    let look = run_ok(&mut session, Action::Observe).await;
    let old_ref = look.elements[1].id.clone();
    assert_eq!(old_ref, "@s0:1");

    // 结构真实变化：节点数 5 → 6。
    mem(&mut session)
        .nodes
        .push(MemNode::new("button", "新增", 600, 400, 80, 30));

    // 先做一步不带 ref 的动作：轻量校验发现结构变化 → 滚动命名空间。
    let rolled = run_ok(
        &mut session,
        Action::Move {
            target: Target::point(10, 10),
        },
    )
    .await;
    assert_ne!(
        rolled.snapshot_id, "s0",
        "节点数变化后快照 id 必须滚动（仍是 {}）",
        rolled.snapshot_id
    );
    assert_eq!(rolled.snapshot_id, "s1", "首次滚动应为 s1");
    assert_eq!(session.current_snapshot_id(), Some("s1"));
    assert_eq!(rolled.elements.len(), 6, "滚动后应有 6 个元素");
    let ids: Vec<&str> = rolled
        .elements
        .iter()
        .map(|element| element.id.as_str())
        .collect();
    assert!(
        ids.iter().all(|id| id.starts_with("@s1:")),
        "滚动后 ref 必须全部换到新命名空间：{ids:?}"
    );

    // 旧 ref 再用 → STALE_REF。
    let err = session
        .run_action(
            Action::Move {
                target: Target::element(old_ref.clone()),
            },
            StepOptions::default(),
        )
        .await
        .expect_err("结构滚动后旧 ref 必须失效");
    assert!(
        matches!(err, CuError::StaleRef { .. }),
        "旧 ref 应得 StaleRef，实际 {err:?}"
    );
    assert_eq!(err.event_code(), "STALE_REF");

    let events_all = cap.all();
    let failed = named(&events_all, "step.failed");
    let last = failed.last().expect("旧 ref 失败应有 step.failed");
    assert_eq!(last["code"], "STALE_REF");
    assert_eq!(last["kind"], "move");
}

#[tokio::test]
async fn b2_repeated_inert_click_is_suppressed_then_other_target_works() {
    let _guard = global_guard();
    let mut session = memory_session();
    let mut cap = Capture::start(&session);

    let look = run_ok(&mut session, Action::Observe).await;
    assert!(look.elements.iter().all(|element| !element.focused));
    let confirm_ref = look.elements[1].id.clone();
    let cancel_ref = look.elements[2].id.clone();

    // 第一击改变界面（焦点落到「确定」）→ 放行。
    let first = run_ok(
        &mut session,
        Action::Click {
            target: Target::element(confirm_ref.clone()),
            button: MouseButton::Left,
        },
    )
    .await;
    assert!(first.changed, "第一次点击改变了焦点，应标 changed=true");

    // 同一目标继续连点：默认允许 threshold(=3) 次「无变化」点击，第 4 次（总第 5 击）必须被拦截。
    let mut suppressed_at = None;
    for attempt in 2..=6 {
        let clicks_before = mem(&mut session).clicks;
        let result = session
            .run_action(
                Action::Click {
                    target: Target::element(confirm_ref.clone()),
                    button: MouseButton::Left,
                },
                StepOptions::default(),
            )
            .await;
        let clicks_after = mem(&mut session).clicks;
        match result {
            Ok(outcome) => {
                assert!(
                    !outcome.changed,
                    "第 {attempt} 次同目标点击应无界面变化（changed 应为 false）"
                );
            }
            Err(err) => {
                assert!(
                    matches!(err, CuError::InvalidClickSuppressed { .. }),
                    "第 {attempt} 次同目标连点应被 INVALID_CLICK_SUPPRESSED 拦截，实际 {err:?}"
                );
                assert_eq!(err.event_code(), "INVALID_CLICK_SUPPRESSED");
                assert_eq!(
                    clicks_after, clicks_before,
                    "被拦截的点击不得落到后端（clicks {clicks_before} → {clicks_after}）"
                );
                suppressed_at = Some(attempt);
                break;
            }
        }
    }
    assert_eq!(
        suppressed_at,
        Some(5),
        "默认阈值 3：应允许 3 次无变化连点，并在第 5 次总点击（第 4 次无变化）拦截"
    );

    let events_all = cap.all();
    let failed = named(&events_all, "step.failed");
    let last = failed.last().expect("拦截应发 step.failed");
    assert_eq!(last["code"], "INVALID_CLICK_SUPPRESSED");
    assert_eq!(last["kind"], "click");

    // 换目标：正常放行、会话不终止。
    let other = run_ok(
        &mut session,
        Action::Click {
            target: Target::element(cancel_ref),
            button: MouseButton::Left,
        },
    )
    .await;
    assert_eq!(other.kind, "click");
    assert_eq!(
        other.focused.as_ref().map(|element| element.name.as_str()),
        Some("取消"),
        "点别的目标后焦点应落到「取消」"
    );
}

#[tokio::test]
async fn b2_ten_pointer_actions_never_hit_pointer_limit() {
    let _guard = global_guard();
    let mut session = memory_session();
    let mut cap = Capture::start(&session);
    run_ok(&mut session, Action::Observe).await;

    for index in 0..10 {
        let x = 100 + index * 3;
        run_ok(
            &mut session,
            Action::Move {
                target: Target::point(x, 300),
            },
        )
        .await;
        run_ok(
            &mut session,
            Action::Drag {
                from: Target::point(x, 310),
                to: Target::point(x + 20, 340),
            },
        )
        .await;
        run_ok(
            &mut session,
            Action::Scroll {
                target: None,
                dx: 0,
                dy: 40,
            },
        )
        .await;
    }

    let events_all = cap.all();
    assert_eq!(
        count_named(&events_all, "step.applied"),
        31,
        "Observe + 30 次 pointer 动作应全部成功：\n{}",
        dump(&events_all)
    );
    assert_eq!(
        count_named(&events_all, "step.failed"),
        0,
        "连续 pointer 动作不得失败：\n{}",
        dump(&events_all)
    );
    assert!(
        !dump(&events_all).contains("POINTER_LIMIT"),
        "旧 POINTER_LIMIT 不得再产生：\n{}",
        dump(&events_all)
    );
}

/* ---- 测试分组 ---- */

#[tokio::test]
async fn b3_ten_steps_share_turn_then_idle_rolls_new_turn() {
    let _guard = global_guard();
    // 用可配置 idle（300ms）替代真睡 2s；默认值 2000ms 见 协议默认值。
    let mut session = memory_session().with_turn_idle_ms(300);
    let mut cap = Capture::start(&session);

    let mut outcomes = Vec::new();
    for index in 0..10 {
        outcomes.push(
            run_ok(
                &mut session,
                Action::Move {
                    target: Target::point(200 + index * 5, 400),
                },
            )
            .await,
        );
    }

    let turn = outcomes[0].turn_id.clone();
    assert!(!turn.is_empty(), "turnId 不能为空");
    assert_eq!(outcomes[0].step_seq, 1, "首步 stepSeq 应为 1");
    for (index, outcome) in outcomes.iter().enumerate() {
        assert_eq!(
            outcome.turn_id,
            turn,
            "同一轮 turnId 不得变（第 {} 步）",
            index + 1
        );
        assert_eq!(
            outcome.step_seq,
            index as u64 + 1,
            "stepSeq 应从 1 连续递增（第 {} 步）",
            index + 1
        );
        assert_eq!(
            session.turn_id(),
            Some(turn.as_str()),
            "session.turn_id() 应与事件一致（第 {} 步）",
            index + 1
        );
    }

    let events_all = cap.all();
    assert_eq!(
        count_named(&events_all, "session.start"),
        1,
        "session.start 只应发一次：\n{}",
        dump(&events_all)
    );
    let begins = named(&events_all, "step.begin");
    let applies = named(&events_all, "step.applied");
    assert_eq!(begins.len(), 10, "10 步应有 10 个 step.begin");
    assert_eq!(applies.len(), 10, "10 步应有 10 个 step.applied");
    for (index, event) in begins.iter().enumerate() {
        assert_eq!(event["turnId"], json!(turn));
        assert_eq!(event["stepSeq"], json!(index + 1));
        assert_eq!(applies[index]["turnId"], json!(turn));
        assert_eq!(applies[index]["stepSeq"], json!(index + 1));
        assert_eq!(
            applies[index]["elapsedMs"],
            json!(outcomes[index].elapsed_ms),
            "step.applied.elapsedMs 必须等于 outcome.elapsed_ms（第 {} 步）",
            index + 1
        );
        assert!(
            applies[index]["elapsedMs"].as_u64().is_some(),
            "elapsedMs 必须是实测整数：{}",
            applies[index]
        );
    }

    // 空闲超过 turn_idle_ms → 下一步换轮、stepSeq 归 1。
    std::thread::sleep(Duration::from_millis(400));
    let fresh = run_ok(
        &mut session,
        Action::Move {
            target: Target::point(500, 500),
        },
    )
    .await;
    assert_ne!(fresh.turn_id, turn, "空闲超过 turn_idle_ms 后必须换轮");
    assert_eq!(fresh.step_seq, 1, "新轮 stepSeq 归 1");

    let events_all = cap.all();
    let begins = named(&events_all, "step.begin");
    assert_eq!(begins.len(), 11);
    assert_eq!(begins[10]["turnId"], json!(fresh.turn_id));
    assert_eq!(begins[10]["stepSeq"], json!(1));
}

/* ---- 测试分组 ---- */

fn batch_actions_ok() -> Value {
    json!([
        { "kind": "move", "point": { "x": 300, "y": 300 } },
        { "kind": "move", "point": { "x": 310, "y": 310 } },
        { "kind": "scroll", "dx": 0, "dy": 60 },
        { "kind": "move", "point": { "x": 320, "y": 320 } },
        { "kind": "drag", "point": { "x": 100, "y": 100 }, "to": { "x": 200, "y": 200 } },
        { "kind": "move", "point": { "x": 330, "y": 330 } },
        { "kind": "wait", "ms": 1 },
        { "kind": "click", "point": { "x": 160, "y": 140 } }
    ])
}

fn batch_actions_with_fourth_failure() -> Value {
    json!([
        { "kind": "move", "point": { "x": 300, "y": 300 } },
        { "kind": "move", "point": { "x": 310, "y": 310 } },
        { "kind": "scroll", "dx": 0, "dy": 60 },
        { "kind": "click", "ref": "@s0:99" },
        { "kind": "move", "point": { "x": 320, "y": 320 } },
        { "kind": "move", "point": { "x": 330, "y": 330 } },
        { "kind": "move", "point": { "x": 340, "y": 340 } },
        { "kind": "move", "point": { "x": 350, "y": 350 } }
    ])
}

#[test]
fn b4_batch_eight_steps_emits_progress_and_summary() {
    let _guard = global_guard();
    let session = memory_session();
    let sid = session.session_id().to_string();
    let server = build_server(session);
    events::start_capture();

    let (is_error, value) = call_batch(&server, batch_actions_ok(), None);
    assert!(!is_error, "8 步批量不应报错：{value}");
    assert_eq!(value["total"], 8, "{value}");
    assert_eq!(value["applied"], 8, "{value}");
    assert_eq!(value["failed"], 0, "{value}");
    assert_eq!(value["failedAt"], Value::Null, "{value}");
    assert_eq!(value["stopped"], false, "{value}");
    assert!(
        value["batchId"]
            .as_str()
            .map(|id| !id.is_empty())
            .unwrap_or(false),
        "batchId 必须是非空字符串：{value}"
    );
    assert!(
        value["elapsedMs"].as_u64().is_some(),
        "批量 elapsedMs 必须是实测整数：{value}"
    );
    assert!(
        value.get("elements").is_none(),
        "批量结果不得回传 elements：{value}"
    );
    let batch_id = value["batchId"].clone();

    let events_all = drain_for(&sid);
    let names: Vec<String> = events_all
        .iter()
        .map(|event| ev_name(event).to_string())
        .collect();

    let batch_begin = named(&events_all, "batch.begin");
    assert_eq!(
        batch_begin.len(),
        1,
        "batch.begin 只应发一次：{names:?}"
    );
    assert_eq!(batch_begin[0]["total"], 8);
    assert_eq!(batch_begin[0]["batchId"], batch_id);

    let step_positions: Vec<usize> = names
        .iter()
        .enumerate()
        .filter(|(_, name)| name.as_str() == "step.begin")
        .map(|(index, _)| index)
        .collect();
    assert_eq!(
        step_positions.len(),
        8,
        "8 步应有 8 个 step.begin：{names:?}"
    );
    for (index, position) in step_positions.iter().enumerate() {
        let next = events_all
            .get(position + 1)
            .unwrap_or_else(|| panic!("第 {} 步 step.begin 后没有事件：{names:?}", index + 1));
        assert_eq!(
            ev_name(next),
            "batch.step",
            "第 {} 步 step.begin 之后必须紧跟 batch.step，实际 {}：{names:?}",
            index + 1,
            ev_name(next)
        );
        assert_eq!(next["batchId"], batch_id, "{next}");
        assert_eq!(next["index"], json!(index + 1), "{next}");
        assert_eq!(next["total"], json!(8), "{next}");
        assert!(
            next["stepSeq"].as_u64().is_some(),
            "batch.step 必须带 stepSeq：{next}"
        );
        assert!(
            next["kind"].is_string(),
            "batch.step 必须带 kind：{next}"
        );
    }

    let batch_end = named(&events_all, "batch.end");
    assert_eq!(batch_end.len(), 1, "batch.end 只应发一次：{names:?}");
    let end = batch_end[0];
    assert_eq!(end["batchId"], batch_id);
    assert_eq!(end["applied"], 8);
    assert_eq!(end["failed"], 0);
    assert_eq!(end["total"], 8);
    assert_eq!(end["failedAt"], Value::Null);
    assert_eq!(end["stopped"], false);
    assert!(
        end["elapsedMs"].as_u64().is_some(),
        "batch.end.elapsedMs 必须是整数：{end}"
    );
    assert_eq!(
        names.last().map(String::as_str),
        Some("batch.end"),
        "batch.end 必须是整批最后一条事件：{names:?}"
    );
}

#[test]
fn b4_batch_fail_fast_and_continue_on_error() {
    let _guard = global_guard();

    /* ---------------- 默认 fail-fast ---------------- */
    let session = memory_session();
    let sid = session.session_id().to_string();
    let server = build_server(session);
    events::start_capture();

    let (_, fast) = call_batch(&server, batch_actions_with_fourth_failure(), None);
    assert_eq!(
        fast["applied"], 3,
        "fail-fast：第 4 步失败后应只成功 3 步：{fast}"
    );
    assert_eq!(fast["failed"], 1, "{fast}");
    assert_eq!(fast["failedAt"], 4, "{fast}");
    assert_eq!(fast["total"], 8, "{fast}");
    assert_eq!(
        fast["stopped"], false,
        "普通失败不是 stopped（stopped 只表示被 Esc/取消中途停止）：{fast}"
    );
    let results = fast["results"].as_array().expect("results 必须是数组");
    let failed_item = results
        .iter()
        .find(|item| item["ok"] == false)
        .unwrap_or_else(|| panic!("results 里应有失败项：{fast}"));
    assert_eq!(failed_item["index"], 4, "{failed_item}");
    assert!(
        failed_item["code"].is_string(),
        "失败项必须带 code：{failed_item}"
    );

    let events_all = drain_for(&sid);
    let end = named(&events_all, "batch.end")
        .last()
        .cloned()
        .unwrap_or_else(|| panic!("应有 batch.end：\n{}", dump(&events_all)));
    assert_eq!(end["applied"], 3, "{end}");
    assert_eq!(end["failed"], 1, "{end}");
    assert_eq!(end["failedAt"], 4, "{end}");
    assert_eq!(end["stopped"], false, "{end}");
    assert_eq!(
        count_named(&events_all, "step.begin"),
        4,
        "fail-fast 下剩余动作不得执行：\n{}",
        dump(&events_all)
    );

    /* ---------------- continueOnError = true ---------------- */
    let session = memory_session();
    let sid = session.session_id().to_string();
    let server = build_server(session);
    events::start_capture();

    let (_, cont) = call_batch(&server, batch_actions_with_fourth_failure(), Some(true));
    assert_eq!(cont["applied"], 7, "continueOnError 下剩 7 步成功：{cont}");
    assert_eq!(cont["failed"], 1, "{cont}");
    assert_eq!(cont["failedAt"], 4, "{cont}");
    assert_eq!(cont["total"], 8, "{cont}");
    assert_eq!(cont["stopped"], false, "{cont}");

    let events_all = drain_for(&sid);
    assert_eq!(
        count_named(&events_all, "step.begin"),
        8,
        "continueOnError 下 8 步都要执行：\n{}",
        dump(&events_all)
    );
    assert_eq!(count_named(&events_all, "step.applied"), 7);
    assert_eq!(count_named(&events_all, "step.failed"), 1);
}

#[test]
fn b4_batch_while_frozen_stops_with_zero_applied() {
    let _guard = global_guard();
    // 清理上一用例可能留下的冻结/取消状态。
    let _ = events::confirm_resume("test-reset");
    let _ = events::take_cancelled();

    let session = memory_session();
    let sid = session.session_id().to_string();
    let server = build_server(session);
    events::start_capture();

    // 两次 Esc → 冻结（当前没有在途步骤，session.end 立即发出）。
    let first = events::handle_esc_press();
    assert!(
        matches!(first, events::EscOutcome::Warn { .. }),
        "首次 Esc 只预警：{first:?}"
    );
    let second = events::handle_esc_press();
    assert_eq!(second, events::EscOutcome::Frozen, "1.4s 内第二下应冻结");
    assert!(events::is_frozen());

    let (_, result) = call_batch(&server, batch_actions_ok(), None);
    assert_eq!(result["applied"], 0, "冻结期间批量不得有成功步骤：{result}");
    assert_eq!(
        result["stopped"], true,
        "冻结/取消中断批量必须 stopped=true：{result}"
    );
    assert_eq!(result["total"], 8, "{result}");

    let events_all = drain_for(&sid);
    assert_eq!(
        count_named(&events_all, "step.begin"),
        0,
        "冻结期间不得发新的 step.begin：\n{}",
        dump(&events_all)
    );
    assert_eq!(
        count_named(&events_all, "step.applied"),
        0,
        "冻结期间不得有 step.applied：\n{}",
        dump(&events_all)
    );
    let failed = named(&events_all, "step.failed");
    assert!(
        !failed.is_empty(),
        "冻结期间应至少发一次 step.failed{{code:YIELDED}}：\n{}",
        dump(&events_all)
    );
    assert!(
        failed.iter().all(|event| event["code"] == "YIELDED"),
        "冻结期间失败码只能是 YIELDED：{failed:?}"
    );
    let end = named(&events_all, "batch.end")
        .last()
        .cloned()
        .unwrap_or_else(|| panic!("应有 batch.end：\n{}", dump(&events_all)));
    assert_eq!(end["stopped"], true, "{end}");
    assert_eq!(end["applied"], 0, "{end}");

    // 复位全局状态。
    assert!(
        events::confirm_resume("user-confirm"),
        "冻结后 confirm_resume 应返回 true"
    );
    let _ = events::take_cancelled();
    assert!(!events::is_frozen());
}

/* ---- 测试分组 ---- */

#[tokio::test]
async fn b5_two_esc_presses_freeze_and_user_confirm_resumes() {
    let _guard = global_guard();
    let _ = events::confirm_resume("test-reset");
    let _ = events::take_cancelled();

    let mut session = memory_session();
    let mut cap = Capture::start(&session);

    let first = run_ok(
        &mut session,
        Action::Move {
            target: Target::point(120, 120),
        },
    )
    .await;
    let turn = first.turn_id.clone();
    assert_eq!(first.step_seq, 1);

    // 第一次 Esc：只预警。
    let outcome = events::handle_esc_press();
    assert_eq!(
        outcome,
        events::EscOutcome::Warn {
            window_ms: events::ESC_WINDOW_MS
        },
        "首次 Esc 只预警"
    );
    assert_eq!(
        events::ESC_WINDOW_MS,
        1400,
        "Esc 时间窗固定为 1400ms"
    );
    assert!(!events::is_frozen(), "首次 Esc 不得冻结");

    let events_all = cap.all();
    let warn = named(&events_all, "esc.warn");
    assert_eq!(
        warn.len(),
        1,
        "首次 Esc 应发一条 esc.warn：\n{}",
        dump(&events_all)
    );
    assert_eq!(warn[0]["press"], 1, "{:?}", warn[0]);
    assert_eq!(warn[0]["windowMs"], 1400, "{:?}", warn[0]);

    // 预警期间动作照常继续。
    let second = run_ok(
        &mut session,
        Action::Move {
            target: Target::point(130, 130),
        },
    )
    .await;
    assert_eq!(second.turn_id, turn, "预警不换轮");
    assert_eq!(second.step_seq, 2, "预警不打断步序");

    // 1.4s 内第二次 Esc：冻结。
    let outcome = events::handle_esc_press();
    assert_eq!(outcome, events::EscOutcome::Frozen, "第二下应冻结");
    assert!(events::is_frozen());

    let events_all = cap.all();
    let ends = named(&events_all, "session.end");
    assert_eq!(
        ends.len(),
        1,
        "冻结应发一条 session.end：\n{}",
        dump(&events_all)
    );
    assert_eq!(ends[0]["reason"], "esc", "{:?}", ends[0]);
    assert_eq!(ends[0]["immediate"], true, "{:?}", ends[0]);

    // 冻结期间：零新 step.begin、零注入，只发 step.failed{YIELDED}。
    let begins_before = count_named(&events_all, "step.begin");
    let err = session
        .run_action(
            Action::Move {
                target: Target::point(140, 140),
            },
            StepOptions::default(),
        )
        .await
        .expect_err("冻结期间动作必须被拒");
    assert!(
        matches!(err, CuError::Yielded { .. }),
        "冻结期间应得 Yielded，实际 {err:?}"
    );
    assert_eq!(err.event_code(), "YIELDED");

    let events_all = cap.all();
    assert_eq!(
        count_named(&events_all, "step.begin"),
        begins_before,
        "冻结期间不得发新的 step.begin：\n{}",
        dump(&events_all)
    );
    let failed = named(&events_all, "step.failed");
    let last_failed = failed.last().expect("冻结期间应发 step.failed{code:YIELDED}");
    assert_eq!(last_failed["code"], "YIELDED", "{last_failed}");
    assert_eq!(last_failed["kind"], "move", "{last_failed}");
    assert_eq!(
        count_named(&events_all, "step.applied"),
        2,
        "冻结期间不得有 step.applied：\n{}",
        dump(&events_all)
    );

    // 用户确认恢复。
    assert!(
        events::confirm_resume("user-confirm"),
        "冻结后 confirm_resume 应返回 true"
    );
    assert!(!events::is_frozen(), "确认后应解冻");

    let events_all = cap.all();
    let resumed = named(&events_all, "session.resume");
    let last_resume = resumed.last().expect("恢复必须发 session.resume");
    assert_eq!(last_resume["by"], "user-confirm", "{last_resume}");

    let after = run_ok(
        &mut session,
        Action::Move {
            target: Target::point(150, 150),
        },
    )
    .await;
    assert_ne!(after.turn_id, turn, "恢复后的首步必须换轮");
    assert_eq!(after.step_seq, 1, "恢复后的首步 stepSeq 归 1");

    let events_all = cap.all();
    assert_eq!(
        count_named(&events_all, "step.applied"),
        3,
        "恢复后应能再正常完成一步：\n{}",
        dump(&events_all)
    );
    assert_eq!(
        count_named(&events_all, "session.end"),
        1,
        "普通步骤不得再发 session.end（只在急停/禁用/退出发）：\n{}",
        dump(&events_all)
    );
}

/* ---- 测试分组 ---- */

#[tokio::test]
async fn b6_user_input_yields_then_auto_resumes_and_applies() {
    let _guard = global_guard();
    let backend = MemoryBackend::new();
    let user_input = backend.user_input_flag();
    let mut session = Session::new(Box::new(backend))
        .with_timing(120, 5)
        .with_yield_debounce_ms(60)
        .with_yield_timeout_ms(3_000);
    let mut cap = Capture::start(&session);

    // 先把缓存物化出来，避免首次整树抓取混进让出计时。
    let warm = run_ok(
        &mut session,
        Action::Move {
            target: Target::point(200, 200),
        },
    )
    .await;
    assert_eq!(warm.step_seq, 1);
    cap.pump();

    user_input.store(true, Ordering::SeqCst);
    let flag = user_input.clone();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        flag.store(false, Ordering::SeqCst);
    });

    let started = Instant::now();
    let outcome = session
        .run_action(
            Action::Click {
                target: Target::point(160, 140),
                button: MouseButton::Left,
            },
            StepOptions::default(),
        )
        .await
        .expect("用户停手后应自动恢复并完成本步");
    let wall_ms = started.elapsed().as_millis() as u64;
    stopper.join().expect("清理线程不应 panic");

    assert!(
        outcome.elapsed_ms >= 150,
        "让出必须真的等到用户停手（elapsed_ms={}）",
        outcome.elapsed_ms
    );
    assert!(
        outcome.elapsed_ms <= 2_000,
        "停手后应及时恢复（elapsed_ms={}）",
        outcome.elapsed_ms
    );
    assert!(
        wall_ms >= 150,
        "墙钟只有 {wall_ms}ms，说明没有真的让出"
    );
    assert_eq!(
        outcome.focused.as_ref().map(|element| element.name.as_str()),
        Some("确定"),
        "让出恢复后动作仍要真正生效"
    );

    let fresh = cap.pump();
    let names: Vec<&str> = fresh.iter().map(ev_name).collect();
    let begin_at = names
        .iter()
        .position(|name| *name == "step.begin")
        .unwrap_or_else(|| panic!("click 步应有 step.begin：{names:?}"));
    assert_eq!(
        fresh[begin_at]["kind"], "click",
        "让出的这一步应是 click：{names:?}"
    );
    let tail: Vec<&str> = names[begin_at..].to_vec();
    assert_eq!(
        tail.get(0).copied(),
        Some("step.begin"),
        "顺序：{tail:?}"
    );
    assert_eq!(
        tail.get(1).copied(),
        Some("step.yielded"),
        "step.begin 后必须立刻是 step.yielded{{reason:user-input}}：{tail:?}"
    );
    let yielded = &fresh[begin_at + 1];
    assert_eq!(yielded["reason"], "user-input", "{yielded}");
    assert_eq!(yielded["kind"], "click", "{yielded}");
    assert_eq!(
        tail.get(2).copied(),
        Some("session.resume"),
        "停手后必须发 session.resume{{by:auto}}：{tail:?}"
    );
    let resume = &fresh[begin_at + 2];
    assert_eq!(resume["by"], "auto", "{resume}");
    assert_eq!(
        tail.get(3).copied(),
        Some("step.applied"),
        "恢复后继续执行本步（同一 stepSeq）：{tail:?}"
    );
    assert_eq!(fresh[begin_at + 3]["kind"], "click");
}

/* ---- 测试分组 ---- */

#[tokio::test]
async fn b7_ground_screenshot_returns_png_without_ref_or_fallback() {
    use base64::Engine as _;
    let _guard = global_guard();
    let backend = MemoryBackend::new().with_screenshot();
    let mut session = Session::new(Box::new(backend)).with_timing(120, 5);
    let mut cap = Capture::start(&session);

    // 先物化一次，记录命名空间与 ref 集合。
    run_ok(&mut session, Action::Observe).await;
    let before: Vec<String> = session
        .current_elements()
        .iter()
        .map(|element| element.id.clone())
        .collect();
    let before_ns = session.current_snapshot_id().map(String::from);
    cap.pump();

    // 规则：视觉兜底 = 直接回传截图；不做 OCR、不产出 ref、不发 element.fallback。
    let obs = session
        .step_with_wait(Action::Screenshot, 0)
        .await
        .expect("截图直传步骤应成功");
    let shot = obs.screenshot.as_deref().expect("必须回传 PNG base64");
    let png = base64::engine::general_purpose::STANDARD
        .decode(shot.as_bytes())
        .expect("截图必须是合法 base64");
    assert!(
        png.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
        "必须回传真实 PNG"
    );
    assert!(obs.width > 0 && obs.height > 0, "截图必须带尺寸");

    let after: Vec<String> = session
        .current_elements()
        .iter()
        .map(|element| element.id.clone())
        .collect();
    assert_eq!(after, before, "截图直传不得向命名空间加入任何伪造 ref");
    assert!(
        session.current_elements().iter().all(|element| element.role != "visual"),
        "不得再产出 visual 元素"
    );
    assert_eq!(
        session.current_snapshot_id().map(String::from),
        before_ns,
        "截图直传不得滚动命名空间"
    );

    let fresh = cap.pump();
    let names: Vec<&str> = fresh.iter().map(ev_name).collect();
    assert!(
        !names.contains(&"element.fallback"),
        "截图直传不得发 element.fallback：{names:?}"
    );
    assert!(
        fresh.iter().all(|event| !event.to_string().contains("iVBOR")),
        "截图 base64 不得进入事件流：{names:?}"
    );
    let applied = fresh
        .iter()
        .find(|event| ev_name(event) == "step.applied" && event["kind"] == "screenshot")
        .unwrap_or_else(|| panic!("截图步骤应有 step.applied(kind=screenshot)：{names:?}"));
    assert_eq!(applied["kind"], "screenshot");

    // 截图步骤后轻量动作仍保持同一命名空间（不得因截图滚动 ns）。
    let moved = run_ok(
        &mut session,
        Action::Move {
            target: Target::point(40, 40),
        },
    )
    .await;
    assert_eq!(moved.snapshot_id, before_ns.unwrap_or_default());
}

/* ---- 测试分组 ---- */

#[tokio::test]
async fn b8_auto_mode_backgrounds_click_when_target_not_foreground() {
    let _guard = global_guard();
    let mut backend = MemoryBackend::new();
    backend.target_in_foreground = false;
    let mut session = Session::new(Box::new(backend)).with_timing(120, 5);
    let mut cap = Capture::start(&session);

    let look = run_ok(&mut session, Action::Observe).await;
    let button_ref = look.elements[1].id.clone();
    cap.pump();
    let cursor_before = session.cursor();
    assert_eq!(cursor_before, (0, 0));

    let outcome = session
        .run_action(
            Action::Click {
                target: Target::element(button_ref),
                button: MouseButton::Left,
            },
            StepOptions {
                mode: ModeHint::Auto,
                ..StepOptions::default()
            },
        )
        .await
        .expect("目标非前台时 auto 模式应自动转后台语义路径");
    assert_eq!(
        outcome.mode, "background",
        "auto + 目标非前台 → mode 必须记 background"
    );
    assert!(
        matches!(
            outcome.method,
            "postmessage" | "uia" | "uia-value" | "button-message"
        ),
        "后台点击 method 必须是后台语义路径，实际 {}",
        outcome.method
    );
    assert_eq!(
        session.cursor(),
        cursor_before,
        "后台点击不得改变会话光标"
    );
    assert_eq!(
        mem(&mut session).cursor,
        Point::default(),
        "后台点击不得移动真实光标"
    );
    let ops = mem(&mut session).background_ops.clone();
    assert!(
        ops.iter().any(|op| op.starts_with("click:")),
        "background_ops 应记录后台点击：{ops:?}"
    );
    assert!(
        outcome.focused.is_some(),
        "后台语义点击后应能给出焦点元素"
    );

    // 只看 click 这一步的事件（pump 只返回新增部分）。
    let fresh = cap.pump();
    let begin = fresh
        .iter()
        .find(|event| ev_name(event) == "step.begin")
        .unwrap_or_else(|| panic!("click 步应有 step.begin：\n{}", dump(&fresh)));
    assert_eq!(begin["kind"], "click", "{begin}");
    assert_eq!(
        begin["mode"], "background",
        "auto + 目标非前台，step.begin.mode 必须记 background：{begin}"
    );
    assert_eq!(begin["button"], "left", "click 的 step.begin 必须带 button：{begin}");
    let window = &begin["window"];
    assert!(
        window.is_object(),
        "memory 后端有窗口元数据，step.begin.window 应是对象：{begin}"
    );
    assert_window_four_fields(window, "step.begin");
    assert_eq!(window["x"], 0, "{window}");
    assert_eq!(window["y"], 0, "{window}");
    assert_eq!(window["w"], 1280, "{window}");
    assert_eq!(window["h"], 800, "{window}");

    let applied = fresh
        .iter()
        .find(|event| ev_name(event) == "step.applied")
        .unwrap_or_else(|| panic!("应有 step.applied：\n{}", dump(&fresh)));
    assert_eq!(applied["mode"], "background", "{applied}");
    assert_window_four_fields(&applied["window"], "step.applied");
}

#[tokio::test]
async fn b8_forced_pointer_reports_target_not_foreground() {
    let _guard = global_guard();
    let mut backend = MemoryBackend::new();
    backend.target_in_foreground = false;
    let mut session = Session::new(Box::new(backend)).with_timing(120, 5);
    let mut cap = Capture::start(&session);

    let look = run_ok(&mut session, Action::Observe).await;
    let button_ref = look.elements[1].id.clone();
    cap.pump();

    // 非 auto：明确返回 TARGET_NOT_FOREGROUND，不静默误点别的前台窗口。
    let err = session
        .run_action(
            Action::Click {
                target: Target::element(button_ref),
                button: MouseButton::Left,
            },
            StepOptions {
                mode: ModeHint::Pointer,
                ..StepOptions::default()
            },
        )
        .await
        .expect_err("强制 pointer 且目标不在前台必须拒绝");
    assert!(
        matches!(err, CuError::TargetNotForeground { .. }),
        "应得 TargetNotForeground，实际 {err:?}"
    );
    assert_eq!(err.event_code(), "TARGET_NOT_FOREGROUND");

    let fresh = cap.pump();
    let failed = fresh
        .iter()
        .find(|event| ev_name(event) == "step.failed")
        .unwrap_or_else(|| panic!("应发 step.failed：\n{}", dump(&fresh)));
    assert_eq!(failed["code"], "TARGET_NOT_FOREGROUND", "{failed}");
    assert_eq!(failed["kind"], "click", "{failed}");

    // 点位点击也可后台化：auto + 非前台时走后台消息投递，不抢前台、不动真实光标。
    let restores_before_point = mem(&mut session).foreground_restore_calls;
    cap.pump();
    let point_out = session
        .run_action(
            Action::Click {
                target: Target::point(160, 140),
                button: MouseButton::Left,
            },
            StepOptions::default(),
        )
        .await
        .expect("auto + 非前台 + 点位点击应转后台投递");
    assert_eq!(point_out.mode, "background", "点位点击应标记 background 模式");

    let fresh = cap.pump();
    let point_failed = fresh
        .iter()
        .find(|event| ev_name(event) == "step.failed" && event["kind"] == "click");
    // 前一条显式 Pointer 的 step.failed 已由 cap.pump() 消费；这里不应新增失败事件。
    assert!(point_failed.is_none(), "后台点位点击不应产生 step.failed：{fresh:?}");

    assert_eq!(mem(&mut session).clicks, 0, "后台点击不得走前台 click");
    assert_eq!(mem(&mut session).foreground_restore_calls, restores_before_point, "auto 模式不得额外拉起前台");
    let ops = mem(&mut session).background_ops.clone();
    assert!(
        ops.iter().any(|op| op.starts_with("pointclick:")),
        "点位点击应产生后台点位投递记录：{ops:?}"
    );
}

#[tokio::test]
async fn b8_background_scroll_and_drag_go_through_backend() {
    let _guard = global_guard();
    let mut backend = MemoryBackend::new();
    backend.target_in_foreground = false;
    let mut session = Session::new(Box::new(backend)).with_timing(120, 5);
    let mut cap = Capture::start(&session);

    run_ok(&mut session, Action::Observe).await;
    cap.pump();

    let scrolled = session
        .run_action(
            Action::Scroll {
                target: None,
                dx: 0,
                dy: 120,
            },
            StepOptions {
                mode: ModeHint::Background,
                ..StepOptions::default()
            },
        )
        .await
        .expect("后台滚动应走通（可用或明确报错，这里 memory 后端可用）");
    assert_eq!(scrolled.mode, "background");
    assert_eq!(scrolled.method, "postmessage", "后台滚动 method：{}", scrolled.method);

    let dragged = session
        .run_action(
            Action::Drag {
                from: Target::point(120, 160),
                to: Target::point(220, 260),
            },
            StepOptions {
                mode: ModeHint::Background,
                ..StepOptions::default()
            },
        )
        .await
        .expect("后台拖拽应走通");
    assert_eq!(dragged.mode, "background");
    assert_eq!(dragged.method, "postmessage", "后台拖拽 method：{}", dragged.method);

    let ops = mem(&mut session).background_ops.clone();
    assert!(
        ops.iter().any(|op| op.starts_with("scroll:")),
        "background_ops 应记录后台滚动：{ops:?}"
    );
    assert!(
        ops.iter().any(|op| op == "drag:120,160->220,260"),
        "background_ops 应记录后台拖拽：{ops:?}"
    );
    assert_eq!(
        mem(&mut session).cursor,
        Point::default(),
        "后台滚动/拖拽不得移动真实光标"
    );

    let fresh = cap.pump();
    let applied = named(&fresh, "step.applied");
    assert_eq!(
        applied.len(),
        2,
        "滚动 + 拖拽应有 2 个 step.applied：\n{}",
        dump(&fresh)
    );
    assert!(applied.iter().all(|event| event["mode"] == "background"));
    assert_eq!(applied[0]["kind"], "scroll");
    assert_eq!(applied[1]["kind"], "drag");
}

#[test]
fn b8_prism_type_background_response_fields() {
    let _guard = global_guard();
    let mut backend = MemoryBackend::new();
    backend.target_in_foreground = false;
    let server = build_server(Session::new(Box::new(backend)).with_timing(120, 5));

    let obs = call_ok(&server, "prism-look", json!({}));
    let button_ref = obs["elements"][1]["ref"]
        .as_str()
        .expect("observe 应给出元素 id")
        .to_string();

    let (is_error, text) = call_tool(
        &server,
        "prism-click", json!({  "ref": button_ref }),
    );
    assert!(
        !is_error,
        "目标非前台时 prism-type click 应走后台语义路径成功：{text}"
    );
    assert!(
        !text.contains("\"elements\""),
        "prism-type 响应不得含全量 elements：{text}"
    );
    let value: Value = serde_json::from_str(&text).expect("prism-type 结果必须是 JSON");
    assert_eq!(
        value["background"], true,
        "应如实标 background=true：{value}"
    );
    assert!(
        matches!(value["mode"].as_str(), Some("postmessage") | Some("uia")),
        "mode 应是后台 method（postmessage/uia）：{value}"
    );
    assert_eq!(
        value["executed"]["method"], value["mode"],
        "executed.method 与 mode 必须一致：{value}"
    );
    assert_eq!(
        value["cursor"],
        json!({ "x": 0, "y": 0 }),
        "后台动作不得改变光标：{value}"
    );
}

/// 最小自定义后端：只用于跨屏 DPI 变化（`MemoryBackend` 的 dpi 写死 1.0）。
struct DpiBackend {
    dpi: Arc<Mutex<f64>>,
    cursor: Point,
}

impl DpiBackend {
    fn new(dpi: Arc<Mutex<f64>>) -> Self {
        Self {
            dpi,
            cursor: Point::default(),
        }
    }

    fn dpi_now(&self) -> f64 {
        *self
            .dpi
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn nodes(&self) -> Vec<NodeSnapshot> {
        vec![
            NodeSnapshot {
                index: 0,
                role: "window".into(),
                name: "DPI 演示".into(),
                value: None,
                x: 0,
                y: 0,
                w: 1280,
                h: 800,
                enabled: true,
                focused: false,
                depth: 0,
            },
            NodeSnapshot {
                index: 1,
                role: "button".into(),
                name: "确定".into(),
                value: None,
                x: 100,
                y: 120,
                w: 120,
                h: 40,
                enabled: true,
                focused: false,
                depth: 1,
            },
        ]
    }

    fn window(&self) -> Option<WindowMeta> {
        Some(WindowMeta {
            id: 1,
            title: "DPI 演示".into(),
            pid: 1,
            x: 0,
            y: 0,
            w: 1280,
            h: 800,
        })
    }
}

impl CuBackend for DpiBackend {
    fn backend_kind(&self) -> &'static str {
        "memory"
    }

    fn screen_size(&self) -> (i32, i32) {
        (1280, 800)
    }

    fn snapshot(&mut self, _include_screenshot: bool) -> CuResult<Snapshot> {
        Ok(Snapshot {
            width: 1280,
            height: 800,
            nodes: self.nodes(),
            screenshot: None,
            cursor: self.cursor,
            stable: true,
            backend: "memory",
            dpi_scale: self.dpi_now(),
            window: self.window(),
            screenshot_frame: None,
            minimized: false,
        })
    }

    fn click(&mut self, x: i32, y: i32, _button: MouseButton, _count: u32) -> CuResult<()> {
        self.cursor = Point { x, y };
        Ok(())
    }

    fn move_to(&mut self, x: i32, y: i32) -> CuResult<()> {
        self.cursor = Point { x, y };
        Ok(())
    }

    fn drag(&mut self, _from: Point, to: Point) -> CuResult<()> {
        self.cursor = to;
        Ok(())
    }

    fn scroll(&mut self, x: i32, y: i32, _dx: i32, _dy: i32) -> CuResult<()> {
        self.cursor = Point { x, y };
        Ok(())
    }

    fn type_text(&mut self, _text: &str) -> CuResult<()> {
        Ok(())
    }

    fn key(&mut self, _keys: &str) -> CuResult<()> {
        Ok(())
    }

    fn light_check(&mut self) -> CuResult<LightState> {
        Ok(LightState {
            width: 1280,
            height: 800,
            window: self.window(),
            dpi_scale: self.dpi_now(),
            minimized: false,
            nodes: self.nodes(),
            cursor: self.cursor,
        })
    }
}

#[tokio::test]
async fn b8_dpi_scale_refresh_updates_step_applied() {
    let _guard = global_guard();
    let dpi = Arc::new(Mutex::new(1.0_f64));
    let mut session =
        Session::new(Box::new(DpiBackend::new(Arc::clone(&dpi)))).with_timing(120, 5);
    let mut cap = Capture::start(&session);

    let look = run_ok(&mut session, Action::Observe).await;
    assert_eq!(look.dpi_scale, 1.0, "初始 DPI 应为 1.0");
    assert_eq!(look.snapshot_id, "s0");
    cap.pump();

    // 跨屏：DPI 1.0 → 1.5。
    *dpi.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = 1.5;

    let moved = run_ok(
        &mut session,
        Action::Move {
            target: Target::point(400, 300),
        },
    )
    .await;
    assert_eq!(moved.verified, "lightweight", "缓存命中步应走轻量校验");
    assert_eq!(
        moved.dpi_scale, 1.5,
        "轻量校验后 DPI 必须跟着更新（实际 {}）",
        moved.dpi_scale
    );
    assert_eq!(
        moved.snapshot_id, "s0",
        "跨屏 DPI 变化不得滚动 ref 命名空间"
    );
    assert_eq!(
        moved.elements[1].id, "@s0:1",
        "跨屏 DPI 变化不得重分配 uid：{:?}",
        moved
            .elements
            .iter()
            .map(|element| &element.id)
            .collect::<Vec<_>>()
    );

    let events_all = cap.all();
    let applied = named(&events_all, "step.applied");
    let last = applied.last().expect("应有 step.applied");
    assert_eq!(
        last["dpiScale"], 1.5,
        "step.applied.dpiScale 必须是最新 DPI：{last}"
    );
    let begins = named(&events_all, "step.begin");
    assert!(
        begins.last().map(|event| event["dpiScale"].is_number()).unwrap_or(false),
        "step.begin.dpiScale 必须是数字：{:?}",
        begins.last()
    );
}

/* ---- 测试分组 ---- */

#[tokio::test]
async fn b9_events_carry_fields_and_never_leak_text() {
    let _guard = global_guard();
    let mut backend = MemoryBackend::new().with_screenshot();
    backend.nodes[4].value = Some("敏感值".to_string());
    let mut session = Session::new(Box::new(backend)).with_timing(120, 5);
    let sid = session.session_id().to_string();
    let mut cap = Capture::start(&session);

    let obs = run_ok(&mut session, Action::Observe).await;
    let field = obs
        .elements
        .iter()
        .find(|element| element.role == "text field")
        .expect("应有输入框")
        .clone();
    run_ok(
        &mut session,
        Action::Click {
            target: Target::element(field.id.clone()),
            button: MouseButton::Left,
        },
    )
    .await;
    run_ok(
        &mut session,
        Action::Type {
            text: "secret-text-123".into(),
        },
    )
    .await;
    run_ok(&mut session, Action::Screenshot).await;
    run_ok(
        &mut session,
        Action::Key {
            keys: "enter".into(),
        },
    )
    .await;

    let events_all = cap.all();

    // 1) 每条事件都有 event 与 sessionId。
    for event in &events_all {
        assert!(
            event["event"]
                .as_str()
                .map(|name| !name.is_empty())
                .unwrap_or(false),
            "事件缺少 event 字段：{event}"
        );
        assert_eq!(
            event["sessionId"],
            json!(sid),
            "事件缺少/错配 sessionId：{event}"
        );
    }

    // 2) 绝不出现输入文本、控件 value、截图 base64。
    let blob = serde_json::to_string(&events_all).unwrap_or_default();
    assert!(
        !blob.contains("secret-text-123"),
        "事件流泄漏了输入文本：\n{}",
        dump(&events_all)
    );
    assert!(
        !blob.contains("敏感值"),
        "事件流泄漏了控件 value：\n{}",
        dump(&events_all)
    );
    assert!(
        !blob.contains("iVBORw0KGgo"),
        "事件流泄漏了截图 base64：\n{}",
        dump(&events_all)
    );
    for event in &events_all {
        assert!(
            event.get("screenshot").is_none(),
            "事件不得携带 screenshot 字段：{event}"
        );
    }

    // 3) 字段齐备。
    assert_eq!(
        count_named(&events_all, "session.start"),
        1,
        "session.start 只应发一次：\n{}",
        dump(&events_all)
    );
    let begins = named(&events_all, "step.begin");
    assert_eq!(begins.len(), 5, "5 步应有 5 个 step.begin：\n{}", dump(&events_all));
    for event in &begins {
        let kind = event["kind"].as_str().unwrap_or("");
        assert_step_begin_shape(event, kind);
    }
    let click_begin = begins
        .iter()
        .find(|event| event["kind"] == "click")
        .expect("应有 click 的 step.begin");
    assert_eq!(click_begin["button"], "left", "click 必须带 button：{click_begin}");
    assert_eq!(click_begin["x"], 300, "click 的 step.begin 应带目标点 DIP x：{click_begin}");
    assert_eq!(click_begin["y"], 218, "click 的 step.begin 应带目标点 DIP y：{click_begin}");

    let type_begin = begins
        .iter()
        .find(|event| event["kind"] == "type")
        .expect("应有 type 的 step.begin");
    assert!(
        (type_begin["x"].is_null() && type_begin["y"].is_null()) || (type_begin["x"].is_number() && type_begin["y"].is_number()),
        "type 的 x/y 应为 null 或插入符坐标数字：{type_begin}"
    );

    let applies = named(&events_all, "step.applied");
    assert_eq!(applies.len(), 5, "5 步应有 5 个 step.applied：\n{}", dump(&events_all));
    for event in &applies {
        assert_step_applied_shape(event);
    }
    let click_applied = applies
        .iter()
        .find(|event| event["kind"] == "click")
        .expect("应有 click 的 step.applied");
    assert_eq!(click_applied["verified"], "lightweight", "{click_applied}");
    assert_eq!(click_applied["stable"], false, "{click_applied}");
    let shot_applied = applies
        .iter()
        .find(|event| event["kind"] == "screenshot")
        .expect("应有 screenshot 的 step.applied");
    assert_eq!(shot_applied["verified"], "full", "Screenshot 走完整校验：{shot_applied}");
    assert_eq!(shot_applied["stable"], true, "{shot_applied}");
}

#[tokio::test]
async fn b9_step_event_field_whitelist() {
    let _guard = global_guard();
    let mut session = memory_session();
    let mut cap = Capture::start(&session);

    run_ok(&mut session, Action::Observe).await;
    run_ok(
        &mut session,
        Action::Click {
            target: Target::point(160, 140),
            button: MouseButton::Left,
        },
    )
    .await;
    run_ok(
        &mut session,
        Action::Move {
            target: Target::point(200, 200),
        },
    )
    .await;

    let events_all = cap.all();
    // 协议：不得新增未定义字段（只做加法是指跨版本，本版字段表已冻结）。
    let begin_allowed = [
        "event",
        "sessionId",
        "kind",
        "button",
        "backend",
        "x",
        "y",
        "turnId",
        "stepSeq",
        "mode",
        "window",
        "dpiScale",
        "targetTitle",
        "ts",
    ];
    let applied_allowed = [
        "event",
        "sessionId",
        "snapshotId",
        "turnId",
        "stepSeq",
        "kind",
        "mode",
        "elapsedMs",
        "verified",
        "stable",
        "changed",
        "window",
        "dpiScale",
        "button",
        "ts",
    ];
    let start_allowed = ["event", "sessionId", "backend", "turnId", "ts"];

    for event in named(&events_all, "step.begin") {
        assert_keys_subset(event, &begin_allowed);
    }
    for event in named(&events_all, "step.applied") {
        assert_keys_subset(event, &applied_allowed);
    }
    for event in named(&events_all, "session.start") {
        assert_keys_subset(event, &start_allowed);
    }
}
