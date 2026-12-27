//! 嵌入前端资源 + `prism://` 自定义协议分发 + JS↔Rust 桥注入。
//!
//! Windows 上 wry 把 `prism://localhost/main.html` 映射成
//! `http://prism.localhost/main.html`，回调里按 `request.uri().path()` 分发；
//! 所有资源都 `include_str!` / `include_bytes!` 进二进制，运行时不依赖仓库目录。
//!
//! 页面 → Rust 的 IPC 走**自定义协议 `/__ipc`** 而不是 `wry::with_ipc_handler`：
//! wry 0.58 的 `with_ipc_handler` 内部用 `AddScriptToExecuteOnDocumentCreated`
//! 配合阻塞泵消息（`wait_with_pump`），在本机 WebView2 运行时上会永久阻塞；
//! 这里改成在服务 HTML 时注入一段等价 shim（`window.ipc.postMessage` → `fetch`），
//! 由协议回调把消息转给事件循环，行为与 wry 的 `window.ipc.postMessage` 一致。

use std::borrow::Cow;

pub const MAIN_HTML: &str = include_str!("../assets/main.html");
pub const OVERLAY_HTML: &str = include_str!("../assets/overlay.html");
pub const TOKENS_CSS: &[u8] = include_bytes!("../assets/assets/tokens.css");
pub const FONT_TTF: &[u8] = include_bytes!("../assets/assets/fonts/Allison-Regular.ttf");
/// 主窗口图标，64×64 RGBA 原始像素（由 assets/cu-icon.ico 同源图标导出）。
pub const ICON_64_RGBA: &[u8] = include_bytes!("../assets/cu-icon-64.rgba");

const NOT_FOUND: &[u8] = b"not found";

fn shim(from: &str) -> String {
    format!(
        r#"<script>(function(){{try{{if(window.ipc&&window.ipc.postMessage)return;var send=function(payload){{try{{var p=typeof payload==="string"?payload:JSON.stringify(payload);var u="http://prism.localhost/__ipc?from={from}&m="+encodeURIComponent(p);if(window.fetch){{fetch(u,{{cache:"no-store"}}).catch(function(){{}});}}}}catch(e){{}}}};Object.defineProperty(window,"ipc",{{value:Object.freeze({{postMessage:send}}),configurable:false}});}}catch(e){{}}}})();</script>"#
    )
}

/// 在 `<head>` 之后插入 shim（找不到 `<head>` 就插到最前面），保持原页面字节不变。
fn inject_shim(html: &str, from: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let tag = shim(from);
    if let Some(pos) = lower.find("<head") {
        if let Some(rel_end) = lower[pos..].find('>') {
            let insert_at = pos + rel_end + 1;
            let mut out = String::with_capacity(html.len() + tag.len());
            out.push_str(&html[..insert_at]);
            out.push_str(&tag);
            out.push_str(&html[insert_at..]);
            return out;
        }
    }
    let mut out = String::with_capacity(html.len() + tag.len());
    out.push_str(&tag);
    out.push_str(html);
    out
}

fn decode_component(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(decode_component(v));
        }
    }
    None
}

/// 取 IPC 载荷里的 `from` 字段判断来源页面（`main` / `overlay`）。
pub fn ipc_from_main(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            v.get("from")
                .and_then(serde_json::Value::as_str)
                .map(|s| s == "main")
        })
        .unwrap_or(false)
}

/// 静态资源路由：`(status, content-type, body)`；`/main.html`、`/overlay.html` 会注入 IPC shim。
pub fn route(path: &str) -> (u16, &'static str, Cow<'static, [u8]>) {
    match path {
        "/" | "/index.html" | "/main.html" => (
            200,
            "text/html; charset=utf-8",
            Cow::Owned(inject_shim(MAIN_HTML, "main").into_bytes()),
        ),
        "/overlay.html" => (
            200,
            "text/html; charset=utf-8",
            Cow::Owned(inject_shim(OVERLAY_HTML, "overlay").into_bytes()),
        ),
        "/assets/tokens.css" => (200, "text/css; charset=utf-8", Cow::Borrowed(TOKENS_CSS)),
        "/assets/fonts/Allison-Regular.ttf" => (200, "font/ttf", Cow::Borrowed(FONT_TTF)),
        _ => (404, "text/plain; charset=utf-8", Cow::Borrowed(NOT_FOUND)),
    }
}

/// 自定义协议入口：`/__ipc` 转 IPC，其余走静态资源。
pub fn handle_protocol(
    request: wry::http::Request<Vec<u8>>,
    on_ipc: impl Fn(String),
) -> wry::http::Response<Cow<'static, [u8]>> {
    let uri = request.uri();
    crate::win::trace(&format!("proto: {}", uri));
    if uri.path() == "/__ipc" {
        if let Some(msg) = uri.query().and_then(|q| query_param(q, "m")) {
            if !msg.is_empty() {
                on_ipc(msg);
            }
        }
        return wry::http::Response::builder()
            .status(204)
            .header("Cache-Control", "no-store")
            .body(Cow::Borrowed(&b""[..]))
            .unwrap_or_else(|_| wry::http::Response::new(Cow::Borrowed(&b""[..])));
    }
    let path = uri.path().to_string();
    let (status, ctype, body) = route(&path);
    wry::http::Response::builder()
        .status(status)
        .header("Content-Type", ctype)
        .header("Cache-Control", "no-store")
        .header("Access-Control-Allow-Origin", "*")
        .body(body)
        .unwrap_or_else(|_| wry::http::Response::new(Cow::Borrowed(&b""[..])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_news_assets() {
        assert_eq!(route("/main.html").0, 200);
        assert_eq!(route("/overlay.html").1, "text/html; charset=utf-8");
        assert_eq!(route("/assets/tokens.css").1, "text/css; charset=utf-8");
        assert_eq!(route("/assets/fonts/Allison-Regular.ttf").1, "font/ttf");
        assert_eq!(route("/favicon.ico").0, 404);
        assert!(MAIN_HTML.len() > 10);
    }

    #[test]
    fn shim_is_injected_after_head_with_original_bytes_kept() {
        let (_, _, body) = route("/main.html");
        let html = String::from_utf8_lossy(&body).to_string();
        let tag = shim("main");
        assert!(html.contains("window.ipc"), "shim 必须注入");
        assert!(html.contains("from=main"));
        // 去掉注入的 shim 后必须与原始 main.html 逐字节相同
        assert_eq!(html.replacen(&tag, "", 1), MAIN_HTML);
        let head_end = html.find("<head>").map(|p| p + 6).unwrap_or(0);
        let shim_pos = html.find("window.ipc").unwrap();
        assert!(shim_pos > head_end, "shim 应在 <head> 之后");
        let (_, _, overlay) = route("/overlay.html");
        let overlay_html = String::from_utf8_lossy(&overlay).to_string();
        assert!(overlay_html.contains("from=overlay"));
        assert_eq!(overlay_html.replacen(&shim("overlay"), "", 1), OVERLAY_HTML);
    }

    #[test]
    fn query_decoding_roundtrip() {
        let raw = "%7B%22from%22%3A%22main%22%2C%22a%22%3A%22%E4%B8%AD%E6%96%87%22%7D";
        let decoded = query_param(&format!("from=main&m={raw}"), "m").unwrap();
        assert_eq!(decoded, "{\"from\":\"main\",\"a\":\"中文\"}");
        assert!(ipc_from_main(&decoded));
        assert!(!ipc_from_main("{\"from\":\"overlay\"}"));
    }
}
