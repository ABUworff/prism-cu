<p align="center">
  <img src="docs/assets/logo.png" width="116" alt="prism-cu logo">
</p>

<h1 align="center">prism-cu</h1>

<p align="center">
  <b>你在前台敲你的字，它在后台点它的鼠标。</b><br>
  面向 Windows 的多模态桌面 Computer Use 引擎，附带一层有温度、不抢焦点的实时可视化覆盖层。
</p>

<p align="center">
  <code>Windows 10 / 11</code> &nbsp;·&nbsp; <code>Rust 单文件可执行</code> &nbsp;·&nbsp; <code>MCP stdio · 18 个原子工具</code> &nbsp;·&nbsp; <code>MIT</code>
</p>

---

大多数桌面自动化 Agent 一跑起来就像抢方向盘：鼠标被拽走、窗口弹到最前，你正打到一半的聊天消息，下一秒就被切去点了别的按钮。人只能停下手里的活，坐在旁边看它「表演操作电脑」。

`prism-cu` 反过来做这件事：**把前台窗口、物理光标和你的插入符留给你，让模型在后台把活干完。**

- 想点按钮？发 `BM_CLICK`；想定位自绘控件？套一层临时 `WS_EX_NOACTIVATE` 保护罩再发真鼠标消息，就算对方控件内部主动 `SetFocus`，也拽不走你的焦点。
- 想打字？原生输入框按你刚点好的插入符精准投递 `WM_PASTE`，在已有文本中间插入，而不是粗暴地整框覆盖。
- 只有个别自绘富文本框或组合键实在绕不开前台时，它才**借道一瞬间**——借道期间你敲下的物理按键会被键盘守护单独收好，等前台归还给你后，再按原顺序一字不差地还回你的输入框。

而当你想看它正在干什么时，屏幕边缘会涌起一圈雪暖色海浪辉光，纸飞机虚拟光标、遥测卡片和批量进度会实时告诉你：它正盯着哪个窗口、第几步、做得对不对。

## 实机效果

<p align="center">
  <img src="docs/assets/live-glow.png" alt="海浪辉光、遥测卡、批量进度与虚拟光标" width="100%">
</p>

<p align="center"><sub>一次后台批量任务的执行瞬间：四周海浪辉光升起，顶部状态胶囊、右上角遥测卡与批量进度卡实时联动，虚拟光标正落在目标按钮上。<br>（画面由真实覆盖层前端 <code>overlay.html</code> 驱动渲染，背景为演示笔记窗口，不含任何桌面私人信息。）</sub></p>

<details>
<summary><b>展开查看主窗口控制面板实机截图</b>（服务状态、急停开关、权限与覆盖层预览、实时事件流）</summary>
<p align="center">
  <img src="docs/assets/main-ui.png" alt="prism-cu 主窗口概览界面" width="100%">
</p>
</details>

## 核心亮点速览

- **18 个 `prism-*` 原子工具**：点击、打字、按键、滚动、拖拽、移动、等待各自独立命名，模型不用猜工具名；`prism-batch` 支持一次下发一整串动作。
- **后台窗口绑定（`prism-attach`）**：按 `pid` / `hwnd` 绑定后动作不再跟随前台窗口乱跑；绑定本身**任何模式都不激活窗口**。窗口最小化时也能投递支持的语义与消息动作。
- **零焦点点击与打字**：目标不在前台时，`GetForegroundWindow` 与用户输入框焦点 `hwndFocus` 全程不变（用 1ms 高频监视线程实测验证）。
- **双通道感知**：控件树 `prism-look` 返回跨步稳定的元素 `ref`；截图 `prism-screenshot` / `prism-read` 直接回传 PNG 供多模态模型读图定位，**不做本地 OCR**。
- **看得见的执行过程**：19 种样式的纸飞机虚拟光标按动作和目标角色自动切换；海浪辉光从底部涨潮合拢，任务完成（`prism-done`）、急停或 MCP 断开才熄灭。
- **多实例不抢灯**：同一客户端同时挂着多个 `prism-cu.exe` 时，同一时刻只亮「最近正在干活」的那个实例的海浪，断开任何一个都不会留下残留辉光。
- **随时接管控制权**：`prism-cancel` / 急停（两下 Esc）**不取会话锁立即生效**，绝不卡在排队里。

## 当前进展与下一步

| 阶段 | 状态 | 能力概览 |
| --- | --- | --- |
| **原生软件后台零焦点** | 已稳定 | 18 个 `prism-*` 工具；后台绑定不激活窗口；标准按钮 `BM_CLICK`、自绘控件免激活保护罩点击、插入符处定向 `WM_PASTE` 打字；组合键瞬时借道配键盘守护；海浪辉光与虚拟光标实时反馈。 |
| **非浏览器原生多目标并行** | 实验开关（默认关闭） | `PRISM_CU_SIDECAR`（接管本进程拉起的子进程）与 `PRISM_CU_PARALLEL`（接管已在运行的原生进程、支持多进程并发）。详见下文实验开关一节。 |
| **浏览器专用扩展** | 下一步主线（方案暂定，尚未动工） | 浏览器场景定死走**「插件内控制 + 插件回传图」**：由浏览器扩展在标签页内部做 DOM 感知与点击/输入，并由扩展直接截图回传；多标签后台并行不依赖全局物理鼠标，也不在浏览器进程里做原生注入。 |

浏览器进程（`msedge`、`chrome` 等）和系统关键进程**始终在原生 sidecar 的硬黑名单内**，两套机制互不混用。

---

## 实现思路（带图详解）

下面这部分讲清楚 `prism-cu` 是怎么做到的，以及我们在真机实测里踩过的坑和对应的解法。

### 1. 整体架构：一个进程里同时装下「大脑」和「画笔」

<p align="center"><img src="docs/assets/arch-overview.png" alt="prism-cu 整体架构图" width="100%"></p>

很多 Computer Use 方案把执行引擎和可视化界面拆成两个进程，结果鼠标点一下、界面那边半天才收到消息。`prism-cu` 把**会话引擎（`crates/cu`）和 WebView2 覆盖层（`crates/app`）放在同一个可执行文件、同一个进程里**：

- 对模型暴露的是标准的 **MCP stdio** 服务（`crates/mcp`）：`stdout` 严格只走 JSON-RPC 协议消息，`stderr` 承载启动横幅和 `@@event` 实时事件流。stdin 关闭（EOF）时服务先发出 `session.end(reason=disconnect)` 熄灭辉光再退出，不留孤儿进程。
- 对内，引擎发出的 `@@event` 直接经 tao 的事件循环转成 `UserEvent`，调用 WebView2 里的 `window.__prismFeed(ev)` 更新覆盖层，没有跨进程转发延迟。
- **感知双通道**：UIA 控件树给精确的元素身份和坐标（`ref`），截图给模型完整的视觉上下文。坐标统一使用**屏幕 DIP 坐标**，截图返回里附带 `screenRect` 和 `dpiScale`，模型按 `x = screenRect.x + 像素x * screenRect.w / 图片宽` 换算即可。
- **安全护栏独立于会话锁**：`prism-cancel` 和急停接口不排队拿锁，避免 Agent 卡住时连「刹车」都按不下去。

### 2. 零焦点路由：点击有四条路，打字分清「写值」与「插入」

<p align="center"><img src="docs/assets/zero-focus-routing.png" alt="零焦点点击与打字决策图" width="100%"></p>

这是 `prism-cu` 最核心的部分。普通后台自动化只有两招——发窗口消息（自绘控件常常不理）或强行激活窗口发键鼠（抢用户焦点）。`prism-cu` 在 `native.rs` 和 `uia.rs` 里把路径拆得更细：

**点击的四级分流**：
1. 标准按钮有 `ref`：直接发 `BM_CLICK`，连鼠标都不用动。
2. 点位消息投递：用 `child_at_point_in` 按目标窗口内部的几何层级找到真正接收点击的子窗口再投递，所以即使目标窗口被遮挡甚至最小化，也能投中正确位置。
3. **临时保护罩真鼠标**：如果点位没被遮挡、需要真实鼠标事件才能触发（比如复杂的自绘控件），就在点击的一瞬间给目标窗口临时加上 `WS_EX_NOACTIVATE` 样式。这样系统会派发真实鼠标消息，但点击**不会激活窗口**——哪怕目标控件自己在鼠标按下处理函数里调 `SetFocus()`，保护罩也能挡住它，点完立即撤掉保护罩。
4. 最后兜底才是瞬时借道前台，并附带键盘守护和光标归位。

**打字最容易踩的坑——`WM_SETTEXT` 和 `WM_PASTE` 的区别**：
- **带 `ref` 的打字是「写值」**：直接替换这个输入框的内容。这里有个反直觉的实测发现：**原生 EDIT 控件的 UIA `ValuePattern` 在写入时会激活窗口**。所以我们对原生框直接用 `WM_SETTEXT` 毫秒级直写，非原生控件才回退 `ValuePattern` 并立即把前台还给用户原窗口。
- **不带 `ref` 的打字是「接着刚才点的位置打字」**：我们在实机测试里真抓到过旧版的一个 bug——路由层把非前台的 `mode:"auto"` 统一改写成了后台模式，导致刚在输入框点好位置，结果程序走 `WM_SETTEXT` 把 `"AGENT-OK"` 整框覆盖成了 `"-MID-"`。
  修复后，不带 `ref` 的打字优先走 `paste_edit_messages`：用刚才点击记录的屏幕坐标（`last_click_px`），通过 `EM_CHARFROMPOS` 算出框内的**字符索引**，发 `EM_SETSEL` 设置插入符（只发消息不发鼠标按下，不抢焦点），再向那个具体的输入框定向投递 `WM_PASTE`。最后还原剪贴板，文本准确插在光标处（例如 `"0123456789"` 在第 4 位插入 `"NEW"` 得到 `"0123NEW456789"`），插入符自动后移，全程焦点不动。
- **结果校验也不误报**：零焦点下目标框本来就不持有键盘焦点，所以不能只看「前台焦点字段的值」。引擎后端本身在 `paste_edit_messages` / `background_type_verified` 里就做了写后读回校验，`verify` 层不再拿缓存旧快照误报 `ok:false`。

### 3. 键盘守护与前台瞬时借道：借道期间你打字也不会丢字

<p align="center"><img src="docs/assets/keyboard-guard.png" alt="键盘守护与前台借道时序图" width="100%"></p>

总有一些场景绕不开前台，比如 Electron/Qt 自绘富文本编辑器（不吃 `WM_PASTE` 消息，必须 `Ctrl+V`）、组合快捷键（`prism-key`）、真鼠标拖拽和滚轮。既然要借道，最大的风险就是：**Agent 借道前台的那一两百毫秒里，用户正好在聊天框里敲了几个字**——不处理的话，这几个字就会被打进 Agent 的目标窗口里。

我们的解法是「快照 → 挂守护 → 校验执行 → 归还 → 排空重放」五步闭环：

1. **快照**：记下借道前的 `prev_fg`、原焦点子控件（`GUITHREADINFO.hwndFocus`）和物理光标坐标 `(cx, cy)`。
2. **挂守护**：安装 Windows 低级键盘钩子（`WH_KEYBOARD_LL`），暂时接管键盘消息路由。进入守护态后，你物理键盘敲下的键**不再进入系统正常分发**，而是被按顺序存进守护队列；但 Esc 和急停组合永远直接放行，保证你随时能打断 Agent。
3. **校验执行**：发全局组合键前**再检查一次 `GetForegroundWindow() == target`**——如果这一瞬间前台被别人抢了，宁可报错取消这一步，也绝不把快捷键发进别的窗口。
4. **归还**：执行完立刻把前台还给 `prev_fg`、把焦点还给原来的子控件、把鼠标光标放回 `(cx, cy)`。
5. **互斥锁内排空重放**：把暂存队列里你刚才敲的键按**原始先后顺序**逐个重放回你的输入框。这里用了互斥锁内排空协议：重放还没结束时，新到的物理按键也在锁内排队，等队列彻底排空才解锁恢复正常直通——从机制上保证**不漏键、不插队、不颠倒顺序**。
6. **超时兜底**：守护钩子最长 **1.5 秒**自动卸载，任何意外路径都不会让你的键盘被钩子「钩死」。

实测中 `prism-key`（`mode:"pointer"`）瞬时借道发组合键，前台停留在目标窗口约 **150ms** 即归还，期间输入无损。

### 4. 稳定 `ref` 与 `prism-batch`：省掉的不只是点击，更是模型推理轮数

<p align="center"><img src="docs/assets/ref-and-batch.png" alt="稳定 ref 与批量执行流水线" width="100%"></p>

在 Agent 场景里，**每一次工具往返都是一次完整的模型推理**，延迟以秒计、上下文 token 也在滚雪球。`prism-cu` 针对这一点做了两件事：

- **`ref` 跨步稳定**：形如 `@s0:3` 的引用绑定的是会话内的元素身份，而不是一次性像素坐标。窗口被拖动、缩放、最小化甚至 DPI 变了，`ref` 照样有效；只有元素真从树上消失了才返回 `STALE_REF` 提示重抓。配合 `prism-locate` 原地查坐标和 `diffFrom` 增量快照，抓树开销压到很低。
- **批内不抓整树，一次下发跑完**：`prism-batch` 在同一会话锁内把 `actions` 里的点击、打字、快捷键、等待一口气串行执行完，中间不做多余的整树遍历，也不会因为你动了一下物理鼠标就中断让路。
  - `verify` 默认 `"light"`：只检查动作是否成功投递，不每步傻等界面静止（`"strict"` 才会默认每步等稳定 200ms）。
  - **防无效点击 3+1 熔断**：模型偶尔会对着打不开的按钮反复点击死循环。我们允许同一目标连续 3 次零变化点击（兼容动画加载延迟），第 4 次直接拦截并返回 `INVALID_CLICK_SUPPRESSED`，帮模型止损。
  - **`endWith` 一次带回结果**：设 `endWith: "screenshot"` 批末直接返回结果截图，或设 `"look"` 带回最新元素列表，省去单独再调一次截图工具的往返。

### 5. 海浪辉光与多实例协调：好看，更要懂分寸

<p align="center"><img src="docs/assets/glow-and-multi.png" alt="海浪辉光渲染与多实例独占协调" width="100%"></p>

覆盖层存在的意义是「让用户余光一瞥就知道 Agent 在不在干活」，前提是**它自己绝不能添乱**：

- **海浪动画走纯 GPU 合成层**：四条边分阶段入场（底边先涨、两侧爬升、顶部合拢），每边 3 层不同波长和流速的波浪叠加干涉。入场升降（`.w-rise`）和波浪流动（`.wwave`）拆在两个嵌套元素上分别做 `transform` 动画，避免互相覆盖；全程没有逐帧 JS，也不用开销巨大的 `backdrop-filter` 毛玻璃。
- **常亮到 `prism-done`，不提前熄灭**：Agent 在两次操作之间经常会花十几秒思考，如果按固定几秒超时灭灯，海浪就会一直闪个不停。所以辉光点亮后一直保持，直到收到明确的完成信号（`prism-done`）、急停、取消、MCP 断开或让位。
- **覆盖层显示本身也不能抢前台**：实机排查时发现框架 tao 的 `set_visible(true)` 内部会调 `ShowWindow(SW_SHOW)`，结果把透明覆盖层窗口自己推成了系统前台。现在改为直接调用 Win32 `SetWindowPos` 配合 `SW_SHOWNOACTIVATE` 显示，并在创建窗口时声明 `with_focused(false)`，点亮辉光全程系统前台窗口句柄零变化。
- **多实例独占协调（`coord.rs`）**：像 WorkBuddy 这类客户端可能会同时拉起两个甚至更多 MCP 服务进程。如果不协调，A 退出后 B 的海浪还亮在屏幕上，用户会以为「进程退出了海浪没关」。现在每个实例维护一个不可见的 Win32 协调窗口，谁开始干活就通过注册窗口消息广播一次「接管辉光」；其它实例收到后只静默收起自己的辉光和覆盖层（调用 `__prismYieldGlow`），**不改自己的会话状态、不弹误导性的「进程退出」提示**。最后谁干活谁亮灯，断开谁都不会留残影。

---

## 快速开始

### 构建

环境要求：Windows 10/11、Rust 1.91+（edition 2021）、已安装 WebView2 Runtime（Windows 11 自带）。

```bash
cargo build --release -p prism-app
```

产物位于 `target/release/prism-cu.exe`，所有前端页面、样式与字体均已内嵌：**不开启实验性 sidecar 开关时，单文件拷走即可运行**。

如果需要开启下面的原生 sidecar 实验开关，需一并编译 DLL 并放到主程序旁边：

```bash
cargo build --release -p prism-app -p prism-vinput
# 将 target/release/prism_vinput.dll 复制到与 prism-cu.exe 相同的目录
```

### 接入 MCP 客户端

在客户端的 MCP 配置中加入（如果 `prism-cu.exe` 不在 PATH 里，把 `command` 改成本机实际可执行文件路径）：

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

> **权限提示**：受 Windows UIPI 权限隔离限制，如果要操作本身以管理员权限运行的目标程序，请让 `prism-cu` 也以管理员身份运行，否则跨权限输入会被系统拦截。

### 运行模式与命令行参数

| 参数 | 作用 |
| --- | --- |
| 无参数 | 启动主窗口与覆盖层；若 stdin 为管道（被 Agent 以 MCP stdio 拉起），同时在后台线程运行 MCP stdio 服务 |
| `--mcp` | 强制运行 MCP stdio 服务（即使 stdin 非管道）；与 GUI/覆盖层同进程工作，事件实时推送 |
| `--mcp --hidden` | 运行 MCP stdio 服务，主窗口初始隐藏，仅保留覆盖层与后台会话（推荐客户端配置使用） |
| `--ui` | 强制纯桌面界面，即使 stdin 是管道也不开 MCP 服务 |
| `--hidden` | 主窗口初始不显示 |
| `--elevated` | 标记管理员模式实例（界面显示实际令牌提升状态） |
| `--selftest` | 运行内置界面与事件链路自检，输出 JSON 报告后自动退出 |
| `--out <path>` | 指定 `--selftest` 报告输出路径 |

### 工具清单（18 个）

| 工具 | 说明 | 关键参数 |
| --- | --- | --- |
| `prism-look` | 读取控件树与元素坐标（稳定 `ref`） | `limit`、`filter`、`diffFrom`、`waitStableMs`（默认 300） |
| `prism-screenshot` | 纯截图 PNG + 窗口 `screenRect` + DPI，供模型看图定位 | `waitStableMs`（默认 0，最上层走快速通道） |
| `prism-read` | 截图 + 元素编号标注（编号对应 `ref` 索引） | `limit`、`maxEdge`、`annotate` |
| `prism-click` | 点击（左/右/中键、双击） | `ref` 或 `point{x,y}`（或 `x,y`）、`button`、`count` / `double`、`mode` |
| `prism-type` | 输入整段文本（带 `ref` 按目标写值；不带 `ref` 在点击处插入） | `text`、`ref`、`mode` |
| `prism-key` | 按一个键或组合键 | `keys`（数组 `["ctrl","s"]` 或字符串 `"ctrl+s"`）、`ref` |
| `prism-scroll` | 滚动 | `dx`、`dy`，可选 `ref` / `point` |
| `prism-drag` | 一次按下-移动-抬起拖拽 | `from`、`to`（`{x,y}` 或 `ref`），或 `ref` + `to` |
| `prism-move` | 悬停或 UIA 设焦点；后台模式只移动覆盖层虚拟光标 | `ref` / `point`、`hover`、`focus` |
| `prism-wait` | 等待毫秒或等窗口标题出现 | `ms`、`windowTitleContains` |
| `prism-batch` | 多步串行批量执行 | `actions`、`verify`、`continueOnError`、`endWith` |
| `prism-attach` | 绑定目标窗口，之后动作不再跟随前台（本身不激活窗口） | `pid`、`hwnd`、`background` |
| `prism-locate` | 原地重读已有 `ref` 的最新坐标 | `ref`（可选） |
| `prism-status` | 只读会话状态查询 | 无 |
| `prism-cancel` | 立即中止在途动作（不取会话锁） | 无 |
| `prism-esc` | 急停预警/冻结，或确认恢复 | `confirm`（恢复时传 `true`） |
| `prism-resume` | 恢复绑定窗口 | 无 |
| `prism-done` | 整项任务确认完成后的收尾（熄灭周界辉光并收起覆盖层） | 无 |

### 坐标、`ref` 与批量约定

- `point` 与 `x, y` 使用**屏幕 DIP 坐标**（与窗口几何 `window.x/y` 同一坐标系）。模型读截图后换算：
  `x = screenRect.x + 图像像素x * screenRect.w / width`，`y` 同理。
- `mode` 可选：
  - `auto`（默认）：点击在目标非前台时优先走零焦点/后台通道；不带 `ref` 的打字优先在最近点击的原生编辑框插入符处定向 `WM_PASTE`。
  - `background`（或 `postmessage`）：强制后台消息/语义通道。
  - `uia`：优先 UIA 语义模式。
  - `pointer`：优先指针/键盘通道；在 `background: false` 绑定的非前台目标上同样优先走零焦点保护罩点击与定向 `WM_PASTE`，只有无法免焦点完成的步骤才瞬时借道并开启键盘守护。

典型多模态流程：`prism-attach` 绑定目标 → `prism-look` 或 `prism-screenshot` 感知 → `prism-batch` 连续执行多步（`endWith` 带回结果）→ 整项任务完成后调用 `prism-done`。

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

## 测试与自检

```bash
# 全 workspace 测试（开启 native 特性时部分用例会创建真实桌面窗口，建议串行避免前台与遮挡互相干扰）
cargo test --workspace -- --test-threads=1

# Windows 原生后端编译与测试
cargo test -p prism-cu --features native -- --test-threads=1

# MCP 进程级离线回放自测（自带模拟服务，不启动真机窗口）
node tools/e2e-mcp-selftest.mjs

# 整机 WebView / 覆盖层自检（23 项，输出 JSON 报告后自动退出）
./target/release/prism-cu.exe --selftest
```

### 实验性原生 sidecar 输入开关（默认关闭）

两个开关彼此独立，不设环境变量时行为与旧版完全一致。启用前需编译 `prism-vinput`，让 `prism_vinput.dll` 位于 `prism-cu.exe` 同目录（或用环境变量 `PRISM_CU_SIDECAR_DLL` 指定路径）。

| 开关 | 目标来源 | 后台 `attach` 行为 | 会话结束（释放 / 禁用 / Drop） |
| --- | --- | --- | --- |
| `PRISM_CU_SIDECAR=1` | 仅限 `prism_cu::sidecar::launch` 亲手拉起的子进程 | 查找已注入的托管会话；不会自动接管外部已运行进程 | `enabled=0` 透传；调用 `close_gracefully` 可关闭子进程 |
| `PRISM_CU_PARALLEL=1` | **已经在运行的原生进程**（也可调 `sidecar::attach_existing(pid, hwnd)` 显式接管） | **自动尝试接管注入**，失败静默回落原后台路径 | **只关虚拟输入透传，绝不杀目标进程、不发 `WM_CLOSE`** |

主要特性与护栏：

- **通道覆盖**：`background_point_click`、`background_click`（按序号）、`background_type`、`background_key`、`background_scroll`、`background_drag` 优先走 sidecar 并返回 `"sidecar"`；未写入类失败自动回落原后台通道（文本已部分写入时不盲目重发）。
- **虚拟化状态**：虚拟光标（`GetCursorPos` / `GetMessagePos`）、虚拟修饰键（`GetKeyState` / `GetAsyncKeyState` / `GetKeyboardState`）、虚拟内部键盘焦点（`GetFocus` 与虚拟 `WM_SETFOCUS`/`WM_KILLFOCUS`），并拦截目标窗口的 `SetForegroundWindow`/`SetFocus` 抢焦与 `SetCapture`/`SetCursorPos` 劫持——用户真实前台与物理鼠标全程不被拽走。
- **长文本与自绘输入**：标准 `EDIT`/`RichEdit` 同线程读改写并做严格长度校验；非标准自绘输入框及 Win11 记事本 `RichEditD2DPT`（实测它对 `WM_SETTEXT` 会假成功并清空原文）改走 `VK_PACKET` 包裹的逐键序列，绕开输入法截流。
- **安全边界**：硬黑名单拒绝浏览器、系统关键进程与命令行外壳；拒绝注入本进程、提权或完整性不可读目标。DLL 保持驻留不强卸，关闭开关立即透传。重复接管同一进程时若共享内存属本进程旧会话或已退出宿主则复用映射并对齐指令计数（不补执行旧指令），若属于另一存活宿主则拒绝抢占。

屏外端到端测试命令（测试二进制目录较深时用 `PRISM_CU_SIDECAR_DLL` 指到 `prism_vinput.dll`）：

```bash
cargo build -p prism-vinput
# 设置 PRISM_CU_DESKTOP_TESTS=1、PRISM_CU_SIDECAR_TEST_EXE=<测试样本可执行文件路径>、PRISM_CU_SIDECAR_DLL=<prism_vinput.dll 路径>
cargo test -p prism-cu --features native --offline -- --test-threads=1 \
  --test sidecar_switch --test parallel_switch --test deep_sidecar --test parallel_soak
# 真实系统记事本双窗口并发验收：另设 PRISM_CU_REAL_NOTEPAD=1 运行 --test real_notepad_parallel
```

## 目录结构

- `crates/cu`：会话引擎、UIA 与原生截图/输入后端、零焦点路由、键盘守护、安全护栏与 18 个工具注册。
- `crates/vinput`：可选编译的 sidecar DLL（`prism_vinput.dll`），不链入主程序，由实验开关显式拉起加载。
- `crates/mcp`：精简 MCP JSON-RPC stdio 服务实现（并发处理、请求取消）。
- `crates/shared`：共享数据结构（动作、目标、快照、元素模型）。
- `crates/app`：`prism-cu.exe` 桌面程序（tao + wry WebView2 主窗口与穿透覆盖层、辉光与事件桥接、多实例辉光协调、自检）。
- `docs/assets`：README 使用的架构图、原理图与实机展示图。

## 许可

MIT（见 `LICENSE`）。
