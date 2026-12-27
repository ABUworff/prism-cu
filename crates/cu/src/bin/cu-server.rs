//! CU MCP stdio 离线演示服务端：使用内存后端，暴露全部 prism-* 工具。

use prism_cu::{mcp, MemoryBackend, Session};

fn main() {
    let backend = MemoryBackend::new().with_screenshot();
    let session = Session::new(Box::new(backend));
    let server = mcp::build_server(session);
    let count = server.tool_names().len();
    eprintln!("[prism-cu] MemoryBackend 离线后端，注册 {count} 个 prism-* 工具");
    if let Err(err) = server.serve_stdio() {
        eprintln!("[prism-cu] stdio 错误：{err}");
    }
}
