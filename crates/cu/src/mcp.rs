//! 注册常驻 CU 会话的 18 个原子 MCP 工具（统一 prism- 前缀），全部共用同一个 Session。
//!
//! ref 约定：形如 @s{n}:{index}，跨步稳定；窗口移动、缩放、最小化或 DPI 变化不会让其失效，
//! 只有元素真实消失或窗口控件结构变化后才返回 StaleRef（错误码 STALE_REF）。

use crate::session::Session;
use prism_mcp::{McpServer};
use std::sync::{Arc, Mutex};

/// 单次等待上限（毫秒），防止把会话挂死。
pub const MAX_WAIT_MS: u64 = 10_000;

pub(crate) struct CuMcp {
    session: Mutex<Session>,
}

impl CuMcp {
    fn new(session: Session) -> Self {
        Self {
            session: Mutex::new(session),
        }
    }

    /// 在带 runtime 的独立线程里执行一段会话逻辑。
    ///
    /// 锁的粒度是整段闭包：prism-batch 这类多步串行工具必须把整批逻辑放进同一次
    /// with_async 闭包里，否则别的请求会在两步之间插进会话。
    pub(crate) fn with_async<T: Send>(
        &self,
        f: impl for<'a> FnOnce(&'a mut Session) -> BoxFut<'a, T> + Send,
    ) -> Result<T, String> {
        let mut session = self
            .session
            .lock()
            .map_err(|_| "CU 会话锁中毒".to_string())?;
        let session_ref: &mut Session = &mut session;
        let joined = std::thread::scope(|scope| {
            scope
                .spawn(move || -> Result<T, String> {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|err| format!("创建 CU 运行时失败：{err}"))?;
                    runtime
                        .block_on(f(session_ref))
                        .map_err(|err| err.to_string())
                })
                .join()
        });
        match joined {
            Ok(result) => result,
            Err(_) => Err("CU 执行线程 panic".to_string()),
        }
    }
}

/// 工具闭包用的装箱 future：与 Session 借用生命周期绑定。
pub(crate) type BoxFut<'a, T> = std::pin::Pin<
    Box<dyn std::future::Future<Output = crate::error::CuResult<T>> + Send + 'a>,
>;

/// 注册全部 18 个原子工具到指定 McpServer。
pub fn register_tools(server: &mut McpServer, session: Session) {
    let cu = Arc::new(CuMcp::new(session));
    crate::tools::register_semantic(server, &cu);
}

/// 便捷构造：stdio 服务端与测试共用同一份工具定义。
pub fn build_server(session: Session) -> McpServer {
    let mut server = McpServer::new("prism-cu", env!("CARGO_PKG_VERSION"));
    register_tools(&mut server, session);
    server
}
