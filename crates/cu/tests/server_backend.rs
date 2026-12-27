//! 服务进程默认真实后端，禁止静默退回假桌面。
//!
//! 覆盖：
//! - 显式 `PRISM_CU_BACKEND=memory` 才允许假桌面，且回包与 stderr 都如实标注；
//! - 未编译 native 后端时，默认启动必须 `BACKEND_UNAVAILABLE` 退出，而不是偷偷用 memory；
//! - 非法后端值同样拒绝。

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_prism-mcp-server");

fn initialize_line() -> String {
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#
        .to_string()
}

/// 起进程、握手一次、返回 (stdout 首行, stderr 全文, 退出码)。
fn handshake(envs: &[(&str, &str)]) -> (String, String, Option<i32>) {
    let mut command = Command::new(BIN);
    command
        .env_remove("PRISM_CU_BACKEND")
        .env_remove("PRISM_CU_TARGET_PID")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        command.env(key, value);
    }
    let mut child = command.spawn().expect("启动 prism-cu");
    {
        let stdin = child.stdin.as_mut().expect("stdin");
        writeln!(stdin, "{}", initialize_line()).expect("写入 initialize");
        stdin.flush().expect("flush");
    }
    // 关闭 stdin：服务端读到 EOF 才会退出，wait 不会挂死。
    drop(child.stdin.take());
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);
    let mut first = String::new();
    let _ = reader.read_line(&mut first);

    let status = child.wait().ok();
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        use std::io::Read;
        let _ = pipe.read_to_string(&mut stderr);
    }
    (first, stderr, status.and_then(|s| s.code()))
}

#[test]
fn memory_backend_must_be_explicit_and_is_labeled() {
    let (line, err, _) = handshake(&[("PRISM_CU_BACKEND", "memory")]);
    assert!(line.contains("serverInfo"), "应返回 serverInfo：{line}");
    assert!(
        err.contains("backend=memory"),
        "stderr 必须如实标注假桌面：{err}"
    );
}

#[test]
fn unknown_backend_value_is_rejected() {
    let (_, err, code) = handshake(&[("PRISM_CU_BACKEND", "uia-ish")]);
    assert!(
        err.contains("BACKEND_UNAVAILABLE"),
        "非法后端值必须报 BACKEND_UNAVAILABLE：{err}"
    );
    assert_eq!(code, Some(2), "应直接退出，不得继续服务");
}

#[cfg(not(all(feature = "native", target_os = "windows")))]
#[test]
fn native_without_feature_exits_instead_of_falling_back() {
    let (_, err, code) = handshake(&[]);
    assert!(
        err.contains("BACKEND_UNAVAILABLE"),
        "未编译 native 时默认启动必须拒绝，不得静默退回假桌面：{err}"
    );
    assert_eq!(code, Some(2));
    assert!(!err.contains("backend=memory"), "禁止静默退回 memory");
}
