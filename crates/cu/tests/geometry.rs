//! 窗口移动 / 最小化后的自动重定位：快照 id 不变，旧 ref 继续可用。

use prism_cu::{CuBackend, CuError, CuResult, NodeSnapshot, Session, Snapshot, WindowMeta};
use prism_shared::{Action, MouseButton, Point};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// 可在测试中切换“已移动”和“已最小化”的后端。
struct MovingBackend {
    moved: Arc<AtomicBool>,
    minimized: Arc<AtomicBool>,
}

impl MovingBackend {
    fn new() -> (Self, Arc<AtomicBool>, Arc<AtomicBool>) {
        let moved = Arc::new(AtomicBool::new(false));
        let minimized = Arc::new(AtomicBool::new(false));
        (
            Self {
                moved: Arc::clone(&moved),
                minimized: Arc::clone(&minimized),
            },
            moved,
            minimized,
        )
    }

    fn origin(&self) -> (i32, i32) {
        if self.moved.load(Ordering::Relaxed) {
            (140, 130)
        } else {
            (100, 100)
        }
    }
}

impl CuBackend for MovingBackend {
    fn backend_kind(&self) -> &'static str {
        "pointer"
    }

    fn screen_size(&self) -> (i32, i32) {
        (1_000, 1_000)
    }

    fn snapshot(&mut self, _include_screenshot: bool) -> CuResult<Snapshot> {
        let (x, y) = self.origin();
        let minimized = self.minimized.load(Ordering::Relaxed);
        let nodes = if minimized {
            // 最小化时很多应用读不到元素框：模拟空树，走还原位置回退。
            Vec::new()
        } else {
            vec![NodeSnapshot {
                index: 0,
                role: "button".into(),
                name: "目标".into(),
                value: None,
                x,
                y,
                w: 80,
                h: 30,
                enabled: true,
                focused: false,
                depth: 1,
            }]
        };
        Ok(Snapshot {
            width: 700,
            height: 500,
            nodes,
            screenshot: None,
            cursor: Point::default(),
            stable: true,
            backend: "pointer",
            dpi_scale: 1.0,
            window: Some(WindowMeta {
                id: 0x1234,
                title: "Moving".into(),
                pid: 42,
                x,
                y,
                w: 700,
                h: 500,
            }),
            screenshot_frame: None,
            minimized,
        })
    }

    fn click(&mut self, _x: i32, _y: i32, _b: MouseButton, _c: u32) -> CuResult<()> {
        Ok(())
    }
    fn move_to(&mut self, _x: i32, _y: i32) -> CuResult<()> {
        Ok(())
    }
    fn drag(&mut self, _f: Point, _t: Point) -> CuResult<()> {
        Ok(())
    }
    fn scroll(&mut self, _x: i32, _y: i32, _dx: i32, _dy: i32) -> CuResult<()> {
        Ok(())
    }
    fn type_text(&mut self, _t: &str) -> CuResult<()> {
        Ok(())
    }
    fn key(&mut self, _k: &str) -> CuResult<()> {
        Err(CuError::NotAvailable("test".into()))
    }
    fn geometry_changed(&mut self) -> bool {
        true
    }
    fn is_minimized(&self) -> bool {
        self.minimized.load(Ordering::Relaxed)
    }
    fn live_geometry(&self) -> Option<(i32, i32, i32, i32, bool)> {
        let (x, y) = self.origin();
        Some((x, y, 700, 500, self.minimized.load(Ordering::Relaxed)))
    }
    fn acknowledge_geometry(&mut self) {}
}

#[tokio::test]
async fn move_updates_coords_without_changing_snapshot_id() {
    let (backend, moved, _) = MovingBackend::new();
    let mut session = Session::new(Box::new(backend));
    let observation = session.step(Action::Observe).await.expect("第一次快照");
    assert_eq!(observation.snapshot_id, "s0");
    assert_eq!(session.current_elements()[0].x, 100);

    moved.store(true, Ordering::Relaxed);
    assert!(session.refresh_geometry_if_needed().expect("重定位"));

    assert_eq!(
        session.current_snapshot_id(),
        Some("s0"),
        "重定位不能生成新快照，否则旧 ref 会失效"
    );
    let element = &session.current_elements()[0];
    assert_eq!((element.x, element.y), (140, 130));
}

#[tokio::test]
async fn minimized_window_keeps_refs_and_shifts_to_restored_coords() {
    let (backend, moved, minimized) = MovingBackend::new();
    let mut session = Session::new(Box::new(backend));
    session.step(Action::Observe).await.expect("第一次快照");

    moved.store(true, Ordering::Relaxed);
    minimized.store(true, Ordering::Relaxed);
    session.refresh_geometry_if_needed().expect("最小化重定位");

    assert_eq!(session.current_snapshot_id(), Some("s0"));
    assert!(session.is_minimized());
    let element = &session.current_elements()[0];
    // 元素相对窗口不变：窗口从 (100,100) 移到 (140,130)，坐标同步加 (40,30)。
    assert_eq!((element.x, element.y), (140, 130));
}
