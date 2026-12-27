# prism-cu

Windows 桌面 Computer Use 引擎与实时可视化覆盖层。单文件 Rust 可执行程序（`prism-cu.exe`），通过 MCP stdio 向外部多模态大模型暴露 18 个原子工具：模型既可以按控件树 `ref` 操作，也可以直接看截图给出坐标操作。不做本地 OCR，视觉定位交给模型自身读图能力。

## 功能概览

- **18 个 `prism-*` 原子工具**：点击、输入、按键、滚动、拖拽、移动、等待各自独立命名，与批量步骤一一对应，减少模型猜测工具名。
- **多步批量执行（`prism-batch`）**：一次下发有序动作序列，服务端在同一会话锁内串行执行，批内不做整树读取，末尾可附带一次截图或元素树。默认 `verify: "light"` 每步只做轻量校验、不等待界面静止（`"strict"` 默认每步等稳定 200ms），步骤可单独指定 `waitStableMs` 或用 `{"kind":"wait","ms":N}` 插入短停顿。
- **后台窗口绑定（`prism-attach`）**：按 `pid` / `hwnd` 绑定目标窗口，后台模式走 UIA 语义或窗口消息（PostMessage），不动真实鼠标、不抢前台焦点；窗口最小化时也可投递支持的语义动作。后台同时支持 `ref` 与 `point{x,y}` 点位点击（优先 `child_at_point_in` 按目标窗口内几何定位子窗口，遮挡/最小化也能投中）；`prism-move` 在后台只移动覆盖层虚拟光标；`prism-type` 带 `ref` 时后台优先用 `WM_SETTEXT` 纯消息毫秒级直写原生文本框（原生 `EDIT` 的 ValuePattern 会激活窗口），非原生控件回退 ValuePattern 并立即恢复原前台焦点，全程不调用 SetFocus 抢焦点，仅在显式 `mode: "pointer"` 时才拉起最小化窗口。后台写后校验采用短间隔早退轮询（命中即返回），快捷键投递成功即判定送达；防无效点击默认允许同目标 3 次零变化点击、第 4 次拦截（`INVALID_CLICK_SUPPRESSED`）。
- **零焦点抢占点击与打字（用户前台与输入焦点全程不变）**：目标未最小化且不在前台时，点击与打字默认优先走零焦点通道——标准按钮发 `BM_CLICK`、原生编辑框用 `EM_CHARFROMPOS` + `EM_SETSEL` 定位框内插入符（不发按下消息所以不抢焦点）并定向投递 `WM_PASTE` 在插入符处插入文本、点位命中属于目标窗口树且未被遮挡时用临时 `WS_EX_NOACTIVATE` 保护罩做真鼠标点击（自绘控件乃至按下时内部主动 `SetFocus` 的控件也不会激活目标或拽走用户焦点）、点位被其它窗口遮挡时投递窗口消息并配合系统前台锁阻止 `SetFocus` 引起的瞬间前台切换。以上路径从操作开始到结束 `GetForegroundWindow` 与用户输入框 `hwndFocus` 均保持不变；只有目标最小化或个别特殊点位无法免焦点投递时，才回退到下方带守护的瞬时借道。
- **前台瞬时借道与键盘守护（用户打字不被抢）**：`prism-attach` 传 `background: false` 并以 `mode: "pointer"` 动作时，无法免焦点完成的前台操作也无需长时间占用桌面：鼠标拖拽/滚动/回退点击用真鼠标瞬时借道执行，完成即把物理光标归位并归还用户原前台窗口；打字对自绘/富文本输入框才借道前台发 `Ctrl+V`；组合键与前台借道全程开启临时键盘守护，用户在借道期间敲下的物理按键会被暂存而不发往目标窗口，待归还用户原前台与原焦点子控件后按原顺序立即重放（内部采用互斥锁内排空协议，重放完毕才允许后续物理按键直通，不漏键、不插队、不颠倒顺序）。发全局按键前会二次校验目标仍持有前台（抢不到宁可取消也不发向其它窗口）；Esc 与急停始终放行，守护钩子最长 1.5 秒自动卸载兜底。
- **双通道感知**：
  - 控件树：`prism-look` 返回跨步稳定的元素 `ref`（形如 `@s{n}:{index}`），支持过滤、分页上限和 `diffFrom` 增量。
  - 视觉截图：`prism-screenshot` 直接回传 PNG base64 与窗口屏幕矩形（供模型看图给坐标），`prism-read` 返回带元素编号标注的截图。
- **操作可视化覆盖层**：纯 `WS_POPUP` 无系统标题栏（强制去除 `WS_CAPTION`/`WS_SYSMENU` 与 `undecorated_shadow` 内边距，避免框架层把 32px 原生标题栏写回）、客户区精确等于主屏矩形；全程鼠标穿透、不抢焦点；agent 光标采用圆角矢量造型（浅色主体 + 深色描边 + 青色呼吸光晕），支持 19 种鼠标样式（正常/帮助/后台运行/忙碌/十字准星/文本工字/手写/禁止/四向与斜向调整/移动/链接手型/人物/图钉/分栏分行）并按动作类型与目标控件角色自动切换，也支持在工具参数里显式传 `cursor` 指定；遥测卡片固定在右上角，批量进度卡位于其下方；窗口边缘框、读树扫描线与截图辉光由真实事件驱动。
- **海浪周界辉光（雪暖色）**：agent 首次操作（观察或动作）时，暖色海浪辉光（`#A07C5B` / `#C9AE93`）从主屏底部涌潮升起，左右两侧浪流向上涌动爬升、顶部随后合拢成环绕整屏的连续海潮。每条边由 3 层不同波长与流速的波浪带叠加干涉、前层带柔亮水光描边，四角用柔光池衔接；波浪持续流动并整圈轻柔呼吸。路径只在初始化或尺寸变化时生成一次，运行时只走 `transform` / `opacity` 合成层动画（无 `backdrop-filter`、无逐帧 JS），鼠标穿透，熄灭后隐藏休眠。辉光一直亮到 agent 调用 `prism-done` 确认整项任务完全结束才淡出——agent 思考/生成的空闲间隙不提前熄灭；急停（`prism-esc` / 两下 Esc）、取消（`prism-cancel`）、MCP 断开或进程退出也会立即熄灭。第一版仅主屏，渲染矩形已通过 `window.__prismGlowRect(rect)` 参数化，便于后续按多显示器矩形逐屏驱动。多个 `prism-cu.exe` 实例并存时（例如同一客户端同时拉起多个 MCP 实例），同一时刻只有最近活跃的一个实例持有屏幕辉光：新实例开始操作时通过全局窗口消息声明接管，其余实例立即收起本地辉光环并隐藏覆盖层（不改动各自会话状态），因此某实例断开或退出后不会留下其它实例的残留海浪。
- **安全控制**：支持空闲让出与急停（两下 Esc），急停/取消接口不取会话锁立即生效；`prism-done` 用于模型确认整项任务结束后正常收尾。

## 构建

环境要求：Windows 10/11、Rust 1.91+（edition 2021）、已安装 WebView2 Runtime（Windows 11 自带）。

```bash
cargo build --release -p prism-app
```

构建产物位于 `target/release/prism-cu.exe`，所有前端页面、样式与字体均已内嵌，单文件拷走即可运行。

## 运行模式与命令行参数

| 参数 | 作用 |
| --- | --- |
| 无参数 | 启动主窗口与覆盖层；若 stdin 为管道（被 Agent 以 MCP stdio 拉起），同时在后台线程运行 MCP stdio 服务 |
| `--mcp` | 强制运行 MCP stdio 服务（即使 stdin 非管道）；与 GUI/覆盖层同进程工作，事件实时推送 |
| `--mcp --hidden` | 运行 MCP stdio 服务，主窗口初始隐藏，仅保留覆盖层与后台会话 |
| `--ui` | 强制纯桌面界面，即使 stdin 是管道也不开 MCP 服务 |
| `--hidden` | 主窗口初始不显示 |
| `--elevated` | 标记管理员模式实例（界面显示实际令牌提升状态） |
| `--selftest` | 运行内置界面与事件链路自检，输出 JSON 报告后自动退出 |
| `--out <path>` | 指定 `--selftest` 报告输出路径 |

MCP stdio 模式下：stdout 只输出 JSON-RPC 消息，stderr 输出启动横幅与 `@@event` 事件流。stdin 关闭（EOF）后服务先发出 session.end（reason=disconnect）让覆盖层辉光熄灭，随后进程退出，避免后台残留孤儿实例。

## 接入 MCP 客户端

客户端配置示例（将 `command` 改为本机 `prism-cu.exe` 的实际路径，或将其加入 PATH）：

```json
{
  "mcpServers": {
    "prism-cu": {
      "command": "prism-cu.exe",
      "args": ["--mcp", "--hidden"]
    }
  }
}
```

若需操作本身以管理员权限运行的目标程序（受 Windows UIPI 权限隔离限制），请让 `prism-cu` 也以管理员身份启动，否则跨权限输入会被系统拦截。

## 工具清单（18 个）

| 工具 | 说明 | 关键参数 |
| --- | --- | --- |
| `prism-look` | 读取控件树与元素坐标（稳定 `ref`） | `limit`、`filter`、`diffFrom`、`waitStableMs`（默认 300） |
| `prism-screenshot` | 纯截图 PNG + 窗口 `screenRect` + DPI，供模型看图定位 | `waitStableMs`（默认 0，最上层走快速通道） |
| `prism-read` | 截图 + 元素编号标注（编号对应 `ref` 索引） | `limit`、`maxEdge`、`annotate` |
| `prism-click` | 点击（左/右/中键、双击） | `ref` 或 `point{x,y}`（或 `x,y`）、`button`、`count` / `double`、`mode` |
| `prism-type` | 输入整段文本（`ref` 在后台免焦点按目标写值） | `text`、`ref`、`mode` |
| `prism-key` | 按一个键或组合键 | `keys`（数组 `["ctrl","s"]` 或字符串 `"ctrl+s"`）、`ref` |
| `prism-scroll` | 滚动 | `dx`、`dy`，可选 `ref` / `point` |
| `prism-drag` | 一次按下-移动-抬起拖拽 | `from`、`to`（`{x,y}` 或 `ref`），或 `ref` + `to` |
| `prism-move` | 悬停或 UIA 设焦点 | `ref` / `point`、`hover`、`focus` |
| `prism-wait` | 等待毫秒或等窗口标题出现 | `ms`、`windowTitleContains` |
| `prism-batch` | 多步串行批量执行 | `actions`、`verify`、`continueOnError`、`endWith` |
| `prism-attach` | 绑定目标窗口，之后动作不再跟随前台 | `pid`、`hwnd`、`background` |
| `prism-locate` | 原地重读已有 `ref` 的最新坐标 | `ref`（可选） |
| `prism-status` | 只读会话状态查询 | 无 |
| `prism-cancel` | 立即中止在途动作（不取会话锁） | 无 |
| `prism-esc` | 急停预警/冻结，或确认恢复 | `confirm`（恢复时传 `true`） |
| `prism-resume` | 恢复绑定窗口 | 无 |
| `prism-done` | 整项任务确认完成后的收尾（熄灭周界辉光并收起覆盖层） | 无 |

### 坐标、ref 与批量写法约定

- `point` 与 `x, y` 使用**屏幕 DIP 坐标**（与窗口几何 `window.x/y` 同一坐标系）。模型读 `prism-screenshot` 返回的图像后，换算公式为：
  `x = screenRect.x + 图像像素x * screenRect.w / width`，`y` 同理。
- `ref` 形如 `@s{n}:{index}`，跨步稳定：窗口移动、缩放、最小化或 DPI 变化不会让 `ref` 失效；只有元素消失或窗口结构真实变化后才返回 `STALE_REF`，此时重新 `prism-look` 获取即可。
- `mode` 可选：`auto`（默认，点击在目标非前台时优先走后台/零焦点通道；不带 `ref` 的打字优先在最近点击的原生编辑框插入符处定向 `WM_PASTE`，不整框覆盖已有内容）/ `background`（或 `postmessage`）/ `uia` / `pointer`（配 `background: false` 绑定时，目标非前台优先零焦点点击与定向 `WM_PASTE` 打字；特殊需前台场景才走带键盘守护的瞬时借道，并归位光标/前台）。无论 `background` 取值如何，`prism-attach` 绑定本身都不激活目标窗口、不改变用户前台与焦点。
- 后台通道与后台批量不抢占真实鼠标与前台焦点，也不会因为用户移动物理鼠标而中途让路或打断批量。
- `prism-batch` 的 `actions` 每项用 `kind` 指定动作类型，支持 `click`、`doubleClick`、`rightClick`、`move`、`drag`、`scroll`、`type`（或 `text`）、`key`、`wait`；步骤可带 `mode`、`waitStableMs`、`cursor`，`text`/`key` 也可带 `ref` 指定目标。`endWith` 设为 `"screenshot"` 可在批末直接带回一帧截图，设为 `"look"` 可带回最新元素数组，省去一次工具往返。

批量示例：

```json
{
  "actions": [
    { "kind": "click", "ref": "@s1:4" },
    { "kind": "type", "text": "季度汇总" },
    { "kind": "key", "keys": ["ctrl", "s"] },
    { "kind": "wait", "ms": 150 }
  ],
  "endWith": "screenshot"
}
```

典型多模态看图流程：`prism-attach` 绑定目标 → `prism-screenshot` 读图 → `prism-batch` 连续执行多步（带 `endWith: "screenshot"` 看结果）→ 整项任务完成后调用 `prism-done`。

## 测试与自检

```bash
# 全 workspace 离线内存后端单元/集成测试（不触碰真实桌面）
cargo test --workspace

# Windows 原生后端编译与测试（真实桌面用例默认跳过，需显式设 PRISM_CU_DESKTOP_TESTS=1 才运行）
cargo test -p prism-cu --features native

# MCP 进程级离线回放自测（自带模拟服务，不启动真机窗口）
node tools/e2e-mcp-selftest.mjs

# 整机 WebView / 覆盖层自检（自动退出）
./target/release/prism-cu.exe --selftest
```

## 目录结构

- `crates/cu`：会话引擎、UIA 与原生截图/输入后端、安全护栏、`prism-*` 工具注册与 MCP 服务封装。
- `crates/mcp`：精简 MCP JSON-RPC stdio 服务实现（并发处理、请求取消）。
- `crates/shared`：共享数据结构（动作、目标、快照、元素模型）。
- `crates/app`：`prism-cu.exe` 桌面程序（tao + wry WebView2 主窗口与穿透覆盖层、事件桥接、状态持久化与自检）。

## 许可

MIT（见 `LICENSE`）。
