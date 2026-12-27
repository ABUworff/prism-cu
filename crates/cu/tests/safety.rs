//! Task 6 回归：安全分级与提权判定（Rust 侧）。
//!
//! 壳侧的短思考 / 用户确认在 `desktop/src/main/agent/cuPolicy.ts` 与 `session.ts`，
//! 这里只验证阈值规则本身与「不把本进程误判成提权」。

#![cfg(all(feature = "native", target_os = "windows"))]

use prism_cu::safety::{classify, is_elevated_target, Level};

#[test]
fn dangerous_targets_are_level3() {
    for (title, role, name) in [
        ("无标题 - 记事本", "button", "删除"),
        ("确认订单", "button", "继续"),
        ("写邮件", "button", "发送"),
        ("结算", "button", "支付"),
        ("设置", "button", "OK"),
        ("设置", "button", "重置"),
    ] {
        assert_eq!(
            classify(false, title, role, name),
            Level::L3,
            "{title}/{role}/{name} 应判为 L3"
        );
    }
}

#[test]
fn reads_are_level1_and_safe_writes_are_level2() {
    assert_eq!(classify(true, "确认订单", "button", "删除"), Level::L1);
    assert_eq!(classify(false, "记事本", "edit", "文本编辑器"), Level::L2);
}

#[test]
fn own_process_is_not_elevated() {
    // 单元测试进程与 Prism 同权限；读不到也必须按「拒绝」而不是「放行」设计，
    // 但本进程一定能读到自己的 token。
    assert!(!is_elevated_target(std::process::id()));
}
