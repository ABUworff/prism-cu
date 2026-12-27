//! prism-cu 桌面应用。
//!
//! 单文件 exe：tao 主窗口（`main.html`，无边框）+ 透明覆盖层（`overlay.html`，穿透/置顶），
//! CU 事件经 `prism_cu::events::set_sink` 进事件循环；被 Agent 以 MCP stdio 拉起时同进程
//! 后台线程跑 `prism_cu::mcp::build_server(session).serve_stdio_concurrent()`。

mod app;
mod assets;
mod coord;
mod selftest;
mod state;
mod win;

use std::sync::Arc;

use tao::event_loop::EventLoopBuilder;

use app::{App, Flags, UserEvent};

#[derive(Default, Debug)]
struct Args {
    mcp: bool,
    ui: bool,
    hidden: bool,
    elevated: bool,
    selftest: bool,
    /// 演示模式：启动后把覆盖层显示出来并循环喂样例事件，让用户能直接看到 layout 界面。
    demo: bool,
    out: Option<String>,
    /// 事件镜像端口：监听 127.0.0.1:<port> 的 UDP 行 JSON 事件并喂给覆盖层
    /// （测试/脚本把真实事件镜像进 layout，不产生假数据）。
    feed_port: Option<u16>,
}

fn parse_args() -> Args {
    let mut args = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--mcp" => args.mcp = true,
            "--ui" => args.ui = true,
            "--hidden" => args.hidden = true,
            "--elevated" => args.elevated = true,
            "--selftest" => args.selftest = true,
            "--demo" => args.demo = true,
            "--out" => args.out = it.next(),
            "--feed-port" => args.feed_port = it.next().and_then(|v| v.trim().parse::<u16>().ok()),
            other => {
                if let Some(v) = other.strip_prefix("--out=") {
                    args.out = Some(v.to_string());
                }
                // 未知参数忽略：保证将来新增开关不会挡住旧壳启动
            }
        }
    }
    args
}

fn main() {
    let args = parse_args();
    let stdin_pipe = win::stdin_is_pipe();
    // 无参数：stdin 是管道（Agent 以 MCP stdio 拉起）时同进程跑 MCP；--mcp 强制跑；--ui / --selftest 强制纯 UI。
    let mcp_mode = args.mcp || (!args.ui && !args.selftest && !args.demo && stdin_pipe);
    win::trace(&format!("args={args:?} stdin_pipe={stdin_pipe} mcp_mode={mcp_mode}"));

    let mut builder = EventLoopBuilder::<UserEvent>::with_user_event();
    let event_loop = builder.build();
    let proxy = event_loop.create_proxy();

    // CU 事件 → 事件循环（sink 可能来自 MCP 工作线程）。
    let sink_proxy = proxy.clone();
    prism_cu::events::set_sink(Some(Arc::new(move |ev: serde_json::Value| {
        let _ = sink_proxy.send_event(UserEvent::Event(ev));
    })));
    prism_cu::events::set_enabled(true);

    let transport = if mcp_mode { "stdio" } else { "idle" };
    let mcp_client = if mcp_mode {
        "Agent（stdio）".to_string()
    } else {
        String::new()
    };
    let mut state = state::AppState::new(args.selftest == false, transport, mcp_client);
    state.elevated = win::is_elevated();
    if args.elevated {
        state.notice = Some(if state.elevated {
            "管理员实例（已提升）".to_string()
        } else {
            "以 --elevated 启动但当前令牌未提升".to_string()
        });
    }

    if let Some(port) = args.feed_port {
        spawn_feed_listener(proxy.clone(), port);
    }

    win::trace("事件循环已创建，启动后端线程");
    // 后端会话在工作线程里建：tao/WebView2 需要主线程是 COM STA，而 computer-use 可能初始化 MTA。
    spawn_backend(proxy.clone(), mcp_mode);

    let selftest = if args.selftest {
        let out = args
            .out
            .clone()
            .map(std::path::PathBuf::from)
            .unwrap_or_else(app::default_selftest_out);
        Some(selftest::Selftest::new(out))
    } else {
        None
    };

    // 多实例辉光协调：收到其它实例的辉光声明时转发给事件循环，本实例立即让出屏幕辉光。
    let claim_proxy = proxy.clone();
    coord::install(Arc::new(move |pid| {
        let _ = claim_proxy.send_event(UserEvent::GlowClaimedBy(pid));
    }));

    let flags = Flags {
        hidden: args.hidden,
        selftest: args.selftest,
        demo: args.demo,
    };
    let mut app = App::new(flags, proxy, state, selftest);
    // 必须在事件循环启动前建窗口/WebView：wry 的 WebView2 初始化会阻塞泵消息。
    if let Err(err) = app.build(&event_loop) {
        app.finish_fatal(&format!("界面初始化失败：{err}"));
    }
    win::trace("窗口与 WebView 就绪，进入事件循环");
    app.run(event_loop);
}

/// 事件镜像监听：UDP 收到的一行 JSON 事件直接送进事件循环（覆盖层/状态机按真实事件渲染）。
fn spawn_feed_listener(proxy: tao::event_loop::EventLoopProxy<UserEvent>, port: u16) {
    let _ = std::thread::Builder::new()
        .name("prism-cu-feed".to_string())
        .spawn(move || {
            let sock = match std::net::UdpSocket::bind(("127.0.0.1", port)) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("[prism-cu] feed 绑定 127.0.0.1:{port} 失败：{err}");
                    return;
                }
            };
            eprintln!("[prism-cu] feed listening on 127.0.0.1:{port}");
            let mut buf = [0u8; 65535];
            loop {
                let Ok((n, _)) = sock.recv_from(&mut buf) else {
                    continue;
                };
                let Ok(text) = std::str::from_utf8(&buf[..n]) else {
                    continue;
                };
                for line in text.lines() {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    if let Ok(ev) = serde_json::from_str::<serde_json::Value>(line) {
                        let _ = proxy.send_event(UserEvent::Event(ev));
                    }
                }
            }
        });
}

fn spawn_backend(proxy: tao::event_loop::EventLoopProxy<UserEvent>, mcp_mode: bool) {
    let _ = std::thread::Builder::new()
        .name("prism-cu-backend".to_string())
        .spawn(move || {
            win::trace("backend: 开始 native_session()");
            let session = match prism_cu::native_session() {
                Ok(session) => session,
                Err(err) => {
                    let _ = proxy.send_event(UserEvent::Backend {
                        backend: "unavailable".to_string(),
                        tools: Vec::new(),
                    });
                    if mcp_mode {
                        eprintln!("[prism-cu] backend=unavailable version={} error={err}", state::VERSION);
                    }
                    return;
                }
            };
            let backend = session.backend_kind().to_string();
            win::trace(&format!("backend: session 就绪 backend={backend}"));
            let server = Arc::new(prism_cu::mcp::build_server(session));
            let tools: Vec<String> = server
                .tool_names()
                .into_iter()
                .map(str::to_string)
                .collect();
            win::trace(&format!("backend: server 就绪 tools={}", tools.len()));
            let _ = proxy.send_event(UserEvent::Backend {
                backend: backend.clone(),
                tools,
            });
            if mcp_mode {
                eprintln!(
                    "[prism-cu] backend={} version={} transport=stdio",
                    backend,
                    state::VERSION
                );
                if let Err(err) = server.serve_stdio_concurrent() {
                    eprintln!("[prism-cu] MCP stdio 退出：{err}");
                }
                // MCP 客户端断开（stdin EOF）：先发强制结束事件让覆盖层辉光熄灭，再退出进程避免孤儿实例常驻。
                prism_cu::events::emit_session_end_force(serde_json::json!({ "reason": "disconnect" }));
                std::thread::sleep(std::time::Duration::from_millis(520));
                std::process::exit(0);
            } else {
                // 纯 UI / selftest：不对外服务，但把 server（含 native 后端会话）保活到进程退出。
                loop {
                    std::thread::park();
                }
            }
        });
}
