//! Task 8 回归：Esc 中止语义（事件输出由 `desktop/scripts/verify-cu-events.cjs` 验证）。

use prism_cu::{events, CuBackend, CuError, MemoryBackend, Session};
use prism_shared::{Action, MouseButton, Point};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

#[test]
fn esc_cancels_the_next_step_once() {
    let mut session = Session::new(Box::new(MemoryBackend::new())).with_timing(50, 5);
    runtime().block_on(async {
        events::request_cancel();
        let err = session
            .step(Action::Observe)
            .await
            .expect_err("中止标记必须让下一步让路");
        assert!(
            matches!(err, CuError::Yielded { .. }),
            "期望 YIELDED，实际 {err}"
        );
        // 标记只消费一次：后续动作恢复正常。
        session.step(Action::Observe).await.expect("中止后应可继续");
    });
}

#[test]
fn session_id_is_stable_and_prefixed() {
    let session = Session::new(Box::new(MemoryBackend::new()));
    let id = session.session_id().to_string();
    assert!(id.starts_with("cu_"), "会话 id 形如 cu_...，实际 {id}");
    assert_eq!(id, session.session_id());
}

struct BlockingBackend {
    inner: MemoryBackend,
    entered: Arc<Mutex<Option<mpsc::Sender<()>>>>,
    release: Arc<(Mutex<bool>, Condvar)>,
}

impl CuBackend for BlockingBackend {
    fn screen_size(&self) -> (i32, i32) {
        self.inner.screen_size()
    }

    fn snapshot(&mut self, include_screenshot: bool) -> prism_cu::CuResult<prism_cu::Snapshot> {
        self.inner.snapshot(include_screenshot)
    }

    fn click(&mut self, x: i32, y: i32, button: MouseButton, count: u32) -> prism_cu::CuResult<()> {
        self.inner.click(x, y, button, count)
    }

    fn move_to(&mut self, x: i32, y: i32) -> prism_cu::CuResult<()> {
        self.inner.move_to(x, y)
    }

    fn drag(&mut self, from: Point, to: Point) -> prism_cu::CuResult<()> {
        self.inner.drag(from, to)
    }

    fn scroll(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> prism_cu::CuResult<()> {
        self.inner.scroll(x, y, dx, dy)
    }

    fn type_text(&mut self, _text: &str) -> prism_cu::CuResult<()> {
        if let Some(entered) = self.entered.lock().expect("entered").take() {
            entered.send(()).expect("entered receiver");
        }
        let (lock, wake) = &*self.release;
        let mut released = lock.lock().expect("release");
        while !*released {
            released = wake.wait(released).expect("release wait");
        }
        Ok(())
    }

    fn key(&mut self, keys: &str) -> prism_cu::CuResult<()> {
        self.inner.key(keys)
    }
}

#[test]
fn regression_cancel_returns_while_native_action_holds_session_lock() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (cancel_tx, cancel_rx) = mpsc::channel();
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let backend = BlockingBackend {
        inner: MemoryBackend::new(),
        entered: Arc::new(Mutex::new(Some(entered_tx))),
        release: Arc::clone(&release),
    };
    let server = Arc::new(prism_cu::mcp::build_server(Session::new(Box::new(backend))));

    let action_server = Arc::clone(&server);
    let action = std::thread::spawn(move || {
        action_server.handle_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"prism-type","arguments":{"text":"blocked"}}}"#,
        )
    });
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("测试动作必须进入阻塞后端");

    let cancel_server = Arc::clone(&server);
    let cancel = std::thread::spawn(move || {
        let response = cancel_server.handle_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"prism-cancel","arguments":{}}}"#,
        );
        cancel_tx.send(response).expect("cancel receiver");
    });
    let immediate = cancel_rx.recv_timeout(Duration::from_millis(300));

    let (lock, wake) = &*release;
    *lock.lock().expect("release") = true;
    wake.notify_all();
    action.join().expect("动作线程必须结束");
    cancel.join().expect("取消线程必须结束");
    events::take_cancelled();

    let response = immediate.expect("取消不能等待正在执行的 CU 动作释放会话锁");
    let payload = response.expect("取消必须有 JSON-RPC 响应");
    assert_eq!(payload["result"]["isError"], false, "取消应成功：{payload}");
}
