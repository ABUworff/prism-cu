//! Task 7 回归：连续坐标动作上限、剪贴板往返恢复。
//!
//! 真实剪贴板用例默认跳过；显式 `PRISM_CU_DESKTOP_TESTS=1` 才跑，且结束会恢复原内容。

use prism_cu::{CuBackend, CuResult, Session, Snapshot};
use prism_shared::{Action, MouseButton, Point, Target};

/// 只用来验证「pointer 后端连续动作计数」的假后端。
struct PointerBackend {
    cursor: Point,
}

impl CuBackend for PointerBackend {
    fn backend_kind(&self) -> &'static str {
        "pointer"
    }
    fn screen_size(&self) -> (i32, i32) {
        (1_000, 1_000)
    }
    fn snapshot(&mut self, _include_screenshot: bool) -> CuResult<Snapshot> {
        Ok(Snapshot {
            width: 1_000,
            height: 1_000,
            nodes: Vec::new(),
            screenshot: None,
            cursor: self.cursor,
            stable: true,
            backend: "pointer",
            dpi_scale: 1.0,
            window: None,
            screenshot_frame: None,
            minimized: false,
        })
    }
    fn click(&mut self, x: i32, y: i32, _b: MouseButton, _c: u32) -> CuResult<()> {
        self.cursor = Point { x, y };
        Ok(())
    }
    fn move_to(&mut self, x: i32, y: i32) -> CuResult<()> {
        self.cursor = Point { x, y };
        Ok(())
    }
    fn drag(&mut self, _f: Point, to: Point) -> CuResult<()> {
        self.cursor = to;
        Ok(())
    }
    fn scroll(&mut self, _x: i32, _y: i32, _dx: i32, _dy: i32) -> CuResult<()> {
        Ok(())
    }
    fn type_text(&mut self, _t: &str) -> CuResult<()> {
        Ok(())
    }
    fn key(&mut self, _k: &str) -> CuResult<()> {
        Ok(())
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

#[test]
fn continuous_pointer_actions_are_not_capped() {
    // v1 协议：废弃「连续 3 次坐标动作即 POINTER_LIMIT」。
    // 连续多步操作是常态，只保留防无效点击（INVALID_CLICK_SUPPRESSED）保护。
    let mut session = Session::new(Box::new(PointerBackend {
        cursor: Point::default(),
    }))
    .with_timing(50, 5);
    runtime().block_on(async {
        for i in 0..10 {
            session
                .step(Action::Move {
                    target: Target::point(10 + i, 10),
                })
                .await
                .expect("连续坐标动作不应再按次数上限拦截");
        }
        // 只读观测仍是合法步骤。
        session.step(Action::Observe).await.expect("观测");
        session
            .step(Action::Move {
                target: Target::point(20, 20),
            })
            .await
            .expect("观测后坐标动作继续放行");
    });
}

#[test]
fn memory_backend_does_not_hit_pointer_limit() {
    let mut session = Session::new(Box::new(prism_cu::MemoryBackend::new())).with_timing(50, 5);
    runtime().block_on(async {
        for _ in 0..6 {
            session
                .step(Action::Move {
                    target: Target::point(10, 10),
                })
                .await
                .expect("假桌面不受 pointer 上限限制");
        }
    });
}

#[cfg(all(feature = "native", target_os = "windows"))]
#[test]
fn clipboard_roundtrip_restores_previous_text() {
    if std::env::var("PRISM_CU_DESKTOP_TESTS").ok().as_deref() != Some("1") {
        eprintln!("SKIP clipboard_roundtrip_restores_previous_text：未设置 PRISM_CU_DESKTOP_TESTS=1");
        return;
    }
    let before = prism_cu::clipboard::read_text().expect("读取剪贴板");
    prism_cu::clipboard::write_text("prism-clip-test-2026").expect("写剪贴板");
    assert_eq!(
        prism_cu::clipboard::read_text().expect("回读").as_deref(),
        Some("prism-clip-test-2026")
    );
    prism_cu::clipboard::restore(before.as_deref()).expect("恢复剪贴板");
    assert_eq!(
        prism_cu::clipboard::read_text().expect("再次回读"),
        before,
        "剪贴板必须恢复到测试前内容"
    );
}
