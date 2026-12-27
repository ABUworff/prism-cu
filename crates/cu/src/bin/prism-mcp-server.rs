//! prism-mcp-server：CU MCP stdio 服务端。
//!
//! 默认使用真实桌面；只有显式 `PRISM_CU_BACKEND=memory` 才允许测试后端。
//! `--listen <handshake.json>` 用于用户通过 UAC 启动的管理员实例：仅监听
//! 127.0.0.1 随机端口，每个请求都必须带握手文件中的随机令牌。

use prism_cu::{mcp, CuResult, MemoryBackend, Session};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--help") {
        println!("prism-cu MCP server\n  无参数：MCP stdio\n  --listen <handshake.json>：仅本机回环的授权 MCP 服务");
        return;
    }
    if let Err(err) = run(&args) {
        eprintln!("[prism-cu] {err}");
        std::process::exit(2);
    }
}

fn run(args: &[String]) -> CuResult<()> {
    let listen = args.get(1).map(String::as_str) == Some("--listen");
    let handshake =
        if listen {
            Some(args.get(2).ok_or_else(|| {
                prism_cu::CuError::NotAvailable("--listen 需要握手文件路径".into())
            })?)
        } else {
            None
        };
    let session = open_session()?;
    eprintln!(
        "[prism-cu] backend={} version={} transport={}",
        session.backend_kind(),
        env!("CARGO_PKG_VERSION"),
        if listen { "loopback" } else { "stdio" }
    );
    prism_cu::events::set_enabled(true);
    // 两下 Esc 急停的后端真值：全局监听 VK_ESCAPE（只监听不拦截）。
    #[cfg(all(feature = "native", target_os = "windows"))]
    prism_cu::native::start_esc_watcher();
    let server = Arc::new(mcp::build_server(session));
    if let Some(path) = handshake {
        serve_loopback(server, path)?;
    } else if let Err(err) = server.serve_stdio_concurrent() {
        return Err(prism_cu::CuError::Backend(format!("stdio 错误：{err}")));
    }
    prism_cu::events::emit_session_end_force(json!({ "reason": "shutdown" }));
    Ok(())
}

fn open_session() -> CuResult<Session> {
    let requested = std::env::var("PRISM_CU_BACKEND").unwrap_or_else(|_| "native".into());
    match requested.trim().to_ascii_lowercase().as_str() {
        "memory" => {
            eprintln!("[prism-cu] backend=memory（显式测试模式，不是真实桌面）");
            Ok(Session::new(Box::new(
                MemoryBackend::new().with_screenshot(),
            )))
        }
        "native" | "" => native_session(),
        other => Err(prism_cu::CuError::BackendUnavailable(format!(
            "不认识的 PRISM_CU_BACKEND={other}（只支持 native | memory）"
        ))),
    }
}

fn serve_loopback(server: Arc<prism_mcp::McpServer>, handshake: &str) -> CuResult<()> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|err| prism_cu::CuError::Backend(format!("绑定本机回环失败：{err}")))?;
    let port = listener
        .local_addr()
        .map_err(|err| prism_cu::CuError::Backend(format!("读取监听端口失败：{err}")))?
        .port();
    let mut random = [0u8; 32];
    getrandom::getrandom(&mut random)
        .map_err(|err| prism_cu::CuError::Backend(format!("生成会话令牌失败：{err}")))?;
    let token = random
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let payload = json!({ "version": 1, "port": port, "pid": std::process::id(), "token": token });
    std::fs::write(handshake, serde_json::to_vec(&payload).unwrap_or_default())
        .map_err(|err| prism_cu::CuError::Backend(format!("写入握手文件失败：{err}")))?;

    let expected = Arc::new(payload["token"].as_str().unwrap_or_default().to_string());
    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                let server = Arc::clone(&server);
                let expected = Arc::clone(&expected);
                std::thread::spawn(move || handle_client(stream, server, expected));
            }
            Err(err) => eprintln!("[prism-cu] 接受连接失败：{err}"),
        }
    }
    Ok(())
}

fn handle_client(stream: TcpStream, server: Arc<prism_mcp::McpServer>, expected: Arc<String>) {
    let writer = match stream.try_clone() {
        Ok(writer) => Arc::new(Mutex::new(writer)),
        Err(err) => {
            eprintln!("[prism-cu] 克隆连接失败：{err}");
            return;
        }
    };
    let reader = BufReader::new(stream);
    std::thread::scope(|scope| {
        for line in reader.lines() {
            let Ok(line) = line else { return };
            if line.trim().is_empty() {
                continue;
            }
            let server = Arc::clone(&server);
            let expected = Arc::clone(&expected);
            let writer = Arc::clone(&writer);
            scope.spawn(move || {
                let mut request: Value = match serde_json::from_str(&line) {
                    Ok(value) => value,
                    Err(err) => {
                        write_response(
                            &writer,
                            prism_mcp::err_result(
                                Value::Null,
                                -32700,
                                &format!("JSON 解析失败：{err}"),
                            ),
                        );
                        return;
                    }
                };
                let id = request.get("id").cloned().unwrap_or(Value::Null);
                let shutdown =
                    request.get("method").and_then(Value::as_str) == Some("prism.shutdown");
                let authorized =
                    request.get("token").and_then(Value::as_str) == Some(expected.as_str());
                if !authorized {
                    write_response(
                        &writer,
                        prism_mcp::err_result(id, -32001, "CU 会话令牌无效"),
                    );
                    return;
                }
                if let Some(object) = request.as_object_mut() {
                    object.remove("token");
                }
                let response = if shutdown {
                    Some(prism_mcp::ok_result(id, json!({ "ok": true })))
                } else {
                    match serde_json::to_string(&request) {
                        Ok(line) => server.handle_line(&line),
                        Err(_) => None,
                    }
                };
                if let Some(response) = response {
                    write_response(&writer, response);
                }
                if shutdown {
                    std::process::exit(0);
                }
            });
        }
    });
}

fn write_response(writer: &Arc<Mutex<TcpStream>>, response: Value) {
    let Ok(mut stream) = writer.lock() else {
        return;
    };
    let _ = serde_json::to_writer(&mut *stream, &response);
    let _ = stream.write_all(b"\n");
    let _ = stream.flush();
}

#[cfg(all(feature = "native", target_os = "windows"))]
fn native_session() -> CuResult<Session> {
    prism_cu::native_session()
}

#[cfg(not(all(feature = "native", target_os = "windows")))]
fn native_session() -> CuResult<Session> {
    Err(prism_cu::CuError::BackendUnavailable(
        "该二进制未编译 native 后端（需 --features native，且仅 Windows 已实现）".into(),
    ))
}
