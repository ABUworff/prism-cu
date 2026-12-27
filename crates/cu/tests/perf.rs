//! 性能基线测试。
//!
//! 两个测试，对应 协议 与规格第 5 节 #5 的设计目标：
//! 1. `no_tree_single_step_under_50ms`：无控件树路径（自定义后端，0 节点、无输入注入）
//!    单步 ≤50ms；
//! 2. `cached_multi_step_under_100ms`：`MemoryBackend` 预热物化后连续 10 步，每步 ≤100ms。
//!
//! 阈值是**设计目标**（写死 50/100，避免跟着抖动改），实测值同时打印并落盘，便于回填规格第 8 节。
//! 计时双口径：`StepOutcome.elapsed_ms`（后端自报）与调用方墙钟（含 tokio 调度）。

use prism_cu::backend::{CuBackend, LightState, MemoryBackend, Snapshot};
use prism_cu::{CuResult, Session, StepOptions};
use prism_shared::{Action, MouseButton, Point, Target};
use serde_json::json;
use std::time::Instant;

/// 设计目标（规格第 5 节 #5）：无控件树单步 ≤50ms。
const NO_TREE_BUDGET_MS: u64 = 50;
/// 设计目标（规格第 5 节 #5）：命中缓存连续多步每步 ≤100ms。
const CACHED_BUDGET_MS: u64 = 100;
const NO_TREE_STEPS: usize = 20;
const CACHED_STEPS: usize = 10;

/// 无控件树、无输入注入的后端：模拟「不抓树」的纯几何/轻量路径。
struct BareBackend {
    cursor: Point,
}

impl BareBackend {
    fn new() -> Self {
        Self {
            cursor: Point::default(),
        }
    }
}

impl CuBackend for BareBackend {
    fn backend_kind(&self) -> &'static str {
        "memory"
    }

    fn screen_size(&self) -> (i32, i32) {
        (1920, 1080)
    }

    fn snapshot(&mut self, _include_screenshot: bool) -> CuResult<Snapshot> {
        Ok(Snapshot {
            width: 1920,
            height: 1080,
            nodes: Vec::new(),
            screenshot: None,
            cursor: self.cursor,
            stable: true,
            backend: "memory",
            dpi_scale: 1.0,
            window: None,
            screenshot_frame: None,
            minimized: false,
        })
    }

    fn click(&mut self, x: i32, y: i32, _button: MouseButton, _count: u32) -> CuResult<()> {
        self.cursor = Point { x, y };
        Ok(())
    }

    fn move_to(&mut self, x: i32, y: i32) -> CuResult<()> {
        self.cursor = Point { x, y };
        Ok(())
    }

    fn drag(&mut self, _from: Point, to: Point) -> CuResult<()> {
        self.cursor = to;
        Ok(())
    }

    fn scroll(&mut self, x: i32, y: i32, _dx: i32, _dy: i32) -> CuResult<()> {
        self.cursor = Point { x, y };
        Ok(())
    }

    fn type_text(&mut self, _text: &str) -> CuResult<()> {
        Ok(())
    }

    fn key(&mut self, _keys: &str) -> CuResult<()> {
        Ok(())
    }

    fn light_check(&mut self) -> CuResult<LightState> {
        Ok(LightState {
            width: 1920,
            height: 1080,
            window: None,
            dpi_scale: 1.0,
            minimized: false,
            nodes: Vec::new(),
            cursor: self.cursor,
        })
    }
}

fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = ((sorted.len() as f64 - 1.0) * p).ceil() as usize;
    sorted[rank.min(sorted.len() - 1)]
}

struct Summary {
    p50_elapsed: u64,
    p95_elapsed: u64,
    p50_wall: u64,
    p95_wall: u64,
    p50_us: u64,
    max_elapsed: u64,
    max_wall: u64,
}

/// 汇总样本 → `eprintln!("[perf] ...")` + 落盘 `target/e2e/<file>`。
///
/// 毫秒粒度对内存后端很容易读到 0，所以额外记一份微秒样本（`wallUs`），
/// 断言按毫秒设计目标（50/100）执行。
fn summarize(
    label: &str,
    file: &str,
    budget_ms: u64,
    elapsed_ms: &[u64],
    wall_ms: &[u64],
    wall_us: &[u64],
    kinds: &[String],
    meta: serde_json::Value,
) -> Summary {
    let mut sorted_elapsed = elapsed_ms.to_vec();
    sorted_elapsed.sort_unstable();
    let mut sorted_wall = wall_ms.to_vec();
    sorted_wall.sort_unstable();
    let mut sorted_us = wall_us.to_vec();
    sorted_us.sort_unstable();

    let summary = Summary {
        p50_elapsed: percentile(&sorted_elapsed, 0.50),
        p95_elapsed: percentile(&sorted_elapsed, 0.95),
        p50_wall: percentile(&sorted_wall, 0.50),
        p95_wall: percentile(&sorted_wall, 0.95),
        p50_us: percentile(&sorted_us, 0.50),
        max_elapsed: sorted_elapsed.last().copied().unwrap_or(0),
        max_wall: sorted_wall.last().copied().unwrap_or(0),
    };

    let report = json!({
        "at": prism_cu::now_ms(),
        "label": label,
        "backend": "memory",
        "count": elapsed_ms.len(),
        "kinds": kinds,
        "budget": { "singleStepMs": budget_ms },
        "elapsedMs": {
            "samples": elapsed_ms,
            "p50": summary.p50_elapsed,
            "p95": summary.p95_elapsed,
            "max": summary.max_elapsed,
        },
        "wallMs": {
            "samples": wall_ms,
            "p50": summary.p50_wall,
            "p95": summary.p95_wall,
            "max": summary.max_wall,
        },
        "wallUs": {
            "samples": wall_us,
            "p50": percentile(&sorted_us, 0.50),
            "p95": percentile(&sorted_us, 0.95),
            "max": sorted_us.last().copied().unwrap_or(0),
        },
        // 采样环境与脚本参数（合规要求：可判断构建档与单次采样性质）。
        "env": meta,
    });
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/e2e");
    if std::fs::create_dir_all(&dir).is_ok() {
        let _ = std::fs::write(
            dir.join(file),
            serde_json::to_string_pretty(&report).unwrap_or_default(),
        );
    }
    eprintln!(
        "[perf] {}",
        serde_json::to_string(&report).unwrap_or_default()
    );
    summary
}

#[tokio::test]
async fn no_tree_single_step_under_50ms() {
    let mut session = Session::new(Box::new(BareBackend::new())).with_timing(50, 5);

    // 预热：首步要物化缓存（首次物化不计入单步预算，见 规则）。
    let warm = session
        .run_action(
            Action::Move {
                target: Target::point(10, 10),
            },
            StepOptions::default(),
        )
        .await
        .expect("预热步应成功");
    assert_eq!(warm.verified, "lightweight", "预热后应命中缓存");

    let mut elapsed_samples: Vec<u64> = Vec::with_capacity(NO_TREE_STEPS);
    let mut wall_samples: Vec<u64> = Vec::with_capacity(NO_TREE_STEPS);
    let mut wall_us_samples: Vec<u64> = Vec::with_capacity(NO_TREE_STEPS);
    let mut kinds: Vec<String> = Vec::with_capacity(NO_TREE_STEPS);
    for index in 0..NO_TREE_STEPS {
        let started = Instant::now();
        let outcome = session
            .run_action(
                Action::Move {
                    target: Target::point(100 + index as i32 * 3, 200),
                },
                StepOptions::default(),
            )
            .await
            .unwrap_or_else(|err| panic!("第 {} 步无树路径动作失败：{err:?}", index + 1));
        let wall = started.elapsed();
        assert_eq!(
            outcome.verified,
            "lightweight",
            "无树路径也应走轻量校验（第 {} 步）",
            index + 1
        );
        assert!(!outcome.stable, "轻量步不得谎称稳定（第 {} 步）", index + 1);
        elapsed_samples.push(outcome.elapsed_ms);
        wall_samples.push(wall.as_millis() as u64);
        wall_us_samples.push(wall.as_micros() as u64);
        kinds.push(outcome.kind.to_string());
    }

    let summary = summarize(
        "no-tree",
        "perf-no-tree.json",
        NO_TREE_BUDGET_MS,
        &elapsed_samples,
        &wall_samples,
        &wall_us_samples,
        &kinds,
        json!({
            "profile": if cfg!(debug_assertions) { "dev/test（未优化，opt-level=0）" } else { "optimized" },
            "target": "x86_64-pc-windows-msvc（测试报告机）",
            "runs": 1,
            "scope": "no-tree BareBackend（0 节点、无输入注入），样本仅 Move；不代表真实 UIA/输入耗时",
            "firstMaterializeObserveMs": serde_json::Value::Null,
        }),
    );

    assert_eq!(elapsed_samples.len(), NO_TREE_STEPS);
    assert!(
        summary.p50_elapsed <= NO_TREE_BUDGET_MS,
        "无控件树单步 P50(elapsed_ms)={}ms 超过 {}ms 设计目标；样本 {elapsed_samples:?}",
        summary.p50_elapsed,
        NO_TREE_BUDGET_MS
    );
    assert!(
        summary.p50_wall <= NO_TREE_BUDGET_MS,
        "无控件树单步 P50(墙钟)={}ms 超过 {}ms 设计目标；样本 {wall_samples:?}",
        summary.p50_wall,
        NO_TREE_BUDGET_MS
    );
    assert!(
        summary.max_elapsed <= 500,
        "无控件树单步出现异常尖刺 {}ms；样本 {elapsed_samples:?}",
        summary.max_elapsed
    );
    eprintln!(
        "[perf] no-tree: P50 elapsed={}ms wall={}ms (wall={}us), P95 elapsed={}ms wall={}ms, max elapsed={}ms wall={}ms (budget {}ms)",
        summary.p50_elapsed,
        summary.p50_wall,
        summary.p50_us,
        summary.p95_elapsed,
        summary.p95_wall,
        summary.max_elapsed,
        summary.max_wall,
        NO_TREE_BUDGET_MS
    );
}

#[tokio::test]
async fn cached_multi_step_under_100ms() {
    let mut session =
        Session::new(Box::new(MemoryBackend::new().with_screenshot())).with_timing(120, 5);

    // 预热：首次整树物化 + 完整 wait_stable（首次物化时间单列，不计入 10 步预算）。
    let started_look = Instant::now();
    let look = session
        .run_action(Action::Observe, StepOptions::default())
        .await
        .expect("预热 observe 应成功");
    let first_materialize_ms = started_look.elapsed().as_millis() as u64;
    assert_eq!(look.verified, "full", "Observe 必须走完整校验");
    assert!(look.stable, "Observe 必须判稳");
    eprintln!("[perf] 首次物化+完整等待 {first_materialize_ms}ms（单列，不计入单步预算）");

    let actions = [
        Action::Move {
            target: Target::point(300, 300),
        },
        Action::Move {
            target: Target::point(310, 310),
        },
        Action::Scroll {
            target: None,
            dx: 0,
            dy: 60,
        },
        Action::Move {
            target: Target::point(320, 320),
        },
        Action::Click {
            target: Target::point(160, 140),
            button: MouseButton::Left,
        },
        Action::Move {
            target: Target::point(330, 330),
        },
        Action::Drag {
            from: Target::point(100, 100),
            to: Target::point(200, 200),
        },
        Action::Scroll {
            target: None,
            dx: 0,
            dy: -60,
        },
        Action::Move {
            target: Target::point(340, 340),
        },
        Action::Key {
            keys: "enter".into(),
        },
    ];
    assert_eq!(actions.len(), CACHED_STEPS);

    let mut elapsed_samples: Vec<u64> = Vec::with_capacity(CACHED_STEPS);
    let mut wall_samples: Vec<u64> = Vec::with_capacity(CACHED_STEPS);
    let mut wall_us_samples: Vec<u64> = Vec::with_capacity(CACHED_STEPS);
    let mut kinds: Vec<String> = Vec::with_capacity(CACHED_STEPS);
    for (index, action) in actions.into_iter().enumerate() {
        let started = Instant::now();
        let outcome = session
            .run_action(action, StepOptions::default())
            .await
            .unwrap_or_else(|err| panic!("第 {} 步缓存命中动作失败：{err:?}", index + 1));
        let wall = started.elapsed();
        let wall_ms = wall.as_millis() as u64;
        assert_eq!(
            outcome.verified,
            "lightweight",
            "缓存命中步必须标 lightweight（第 {} 步，实际 {}）",
            index + 1,
            outcome.verified
        );
        assert!(!outcome.stable, "轻量步不得谎称稳定（第 {} 步）", index + 1);
        assert!(
            outcome.elapsed_ms <= CACHED_BUDGET_MS,
            "第 {} 步 elapsed_ms={} 超过 {}ms 设计目标",
            index + 1,
            outcome.elapsed_ms,
            CACHED_BUDGET_MS
        );
        assert!(
            wall_ms <= CACHED_BUDGET_MS,
            "第 {} 步墙钟 {}ms 超过 {}ms 设计目标",
            index + 1,
            wall_ms,
            CACHED_BUDGET_MS
        );
        elapsed_samples.push(outcome.elapsed_ms);
        wall_samples.push(wall_ms);
        wall_us_samples.push(wall.as_micros() as u64);
        kinds.push(outcome.kind.to_string());
    }

    let summary = summarize(
        "memory-cached",
        "perf-memory.json",
        CACHED_BUDGET_MS,
        &elapsed_samples,
        &wall_samples,
        &wall_us_samples,
        &kinds,
        json!({
            "profile": if cfg!(debug_assertions) { "dev/test（未优化，opt-level=0）" } else { "optimized" },
            "target": "x86_64-pc-windows-msvc（测试报告机）",
            "runs": 1,
            "scope": "MemoryBackend 无头假桌面，命中缓存；不代表真实 UIA 抓树/输入耗时",
            "firstMaterializeObserveMs": first_materialize_ms,
            "firstMaterializeNote": "预热 Observe 的墙钟（含一次 snapshot(false) + 完整 waitStable 的 5ms 间隔），单列不计入 10 步预算",
        }),
    );

    assert_eq!(elapsed_samples.len(), CACHED_STEPS);
    assert!(
        summary.p50_elapsed <= CACHED_BUDGET_MS,
        "缓存命中多步 P50(elapsed_ms)={}ms 超过 {}ms；样本 {elapsed_samples:?}",
        summary.p50_elapsed,
        CACHED_BUDGET_MS
    );
    assert!(
        summary.p50_wall <= CACHED_BUDGET_MS,
        "缓存命中多步 P50(墙钟)={}ms 超过 {}ms；样本 {wall_samples:?}",
        summary.p50_wall,
        CACHED_BUDGET_MS
    );
    eprintln!(
        "[perf] memory-cached: P50 elapsed={}ms wall={}ms (wall={}us), P95 elapsed={}ms wall={}ms, max elapsed={}ms wall={}ms (budget {}ms/步)",
        summary.p50_elapsed,
        summary.p50_wall,
        summary.p50_us,
        summary.p95_elapsed,
        summary.p95_wall,
        summary.max_elapsed,
        summary.max_wall,
        CACHED_BUDGET_MS
    );
}
