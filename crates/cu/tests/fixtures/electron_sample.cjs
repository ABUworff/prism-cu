/**
 * CU 原生写操作测试样本（Electron 自绘窗口）。
 *
 * 由 crates/cu/tests/native_desktop.rs 启动，用 PRISM_CU_TARGET_PID 钉住本进程；
 * 窗口里放：测试输入框、可点击按钮、可滚动的长列表、24 个带 aria-label 的按钮。
 * 所有状态通过 aria-label 暴露给 UIA，便于测试「动作后重新读取状态」。
 */
const { app, BrowserWindow } = require('electron')
const { writeFileSync } = require('node:fs')

const readyFile = process.env.PRISM_CU_SAMPLE_READY

const buttons = Array.from(
  { length: 24 },
  (_, index) =>
    `<button data-sample="${index + 1}" aria-label="样本按钮 ${index + 1}" style="margin:4px;padding:8px 12px">样本 ${index + 1}</button>`
).join('')

const html = `<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><title>Prism CU 样本</title></head>
<body style="font-family:'Segoe UI',sans-serif;padding:16px">
  <h1>Prism CU 样本窗口</h1>
  <input id="q" aria-label="测试输入框" placeholder="在这里输入" style="width:440px;padding:8px;font-size:16px">
  <div style="margin-top:12px">
    <button id="b" aria-label="测试按钮" style="padding:10px 18px;font-size:16px">点我</button>
    <button id="status" aria-label="状态 初始" style="padding:10px 18px;font-size:16px">状态 初始</button>
    <button id="echo" aria-label="输入值 空" style="padding:10px 18px;font-size:16px">输入值 空</button>
    <button id="scrollEcho" aria-label="滚动计数 0" style="padding:10px 18px;font-size:16px">滚动计数 0</button>
    <button id="lastClick" aria-label="最后点击 无" style="padding:10px 18px;font-size:16px">最后点击 无</button>
  </div>
  <div style="margin-top:12px">${buttons}</div>
  <div id="scroller" role="region" aria-label="滚动区 0" style="height:180px;overflow:auto;border:1px solid #ccc;margin-top:12px">
    <div style="height:2400px;padding:8px">可滚动内容</div>
  </div>
  <script>
    const status = document.getElementById('status')
    const echo = document.getElementById('echo')
    const scrollEcho = document.getElementById('scrollEcho')
    const scroller = document.getElementById('scroller')
    const input = document.getElementById('q')
    let clicks = 0
    let scrolls = 0
    document.getElementById('b').addEventListener('click', () => {
      clicks += 1
      const text = '状态 点击 ' + clicks
      status.textContent = text
      status.setAttribute('aria-label', text)
    })
    input.addEventListener('input', () => {
      const text = '输入值 ' + (input.value || '空')
      echo.textContent = text
      echo.setAttribute('aria-label', text)
    })
    scroller.addEventListener('wheel', () => {
      scrolls += 1
      scroller.setAttribute('aria-label', '滚动区 ' + scrolls)
      scrollEcho.textContent = '滚动计数 ' + scrolls
      scrollEcho.setAttribute('aria-label', '滚动计数 ' + scrolls)
    }, { passive: true })
    const lastClick = document.getElementById('lastClick')
    document.querySelectorAll('button[data-sample]').forEach((button) => {
      button.addEventListener('click', () => {
        const text = '最后点击 ' + button.getAttribute('aria-label')
        lastClick.textContent = text
        lastClick.setAttribute('aria-label', text)
      })
    })
  </script>
</body></html>`

app.whenReady().then(async () => {
  const win = new BrowserWindow({
    width: 820,
    height: 640,
    title: 'Prism CU 样本',
    show: true,
    webPreferences: { sandbox: true, contextIsolation: true, nodeIntegration: false }
  })
  await win.loadURL('data:text/html;charset=utf-8,' + encodeURIComponent(html))
  // 让样本保持前台且置顶：Chromium 只对前台/可见窗口展开完整辅助功能树，
  // 被 Prism 窗口或覆盖层挡住时 UIA 只剩窗口外壳。
  win.setAlwaysOnTop(true, 'screen-saver')
  win.show()
  win.focus()
  // 只在被别的窗口抢走焦点时夺回；不要定时抢焦点，否则会打断真实点击的 down/up。
  win.on('blur', () => {
    if (win.isDestroyed()) return
    setTimeout(() => {
      if (!win.isDestroyed()) win.focus()
    }, 120)
  })
  if (readyFile) {
    try {
      writeFileSync(readyFile, String(process.pid), 'utf8')
    } catch {
      // 写就绪文件失败不影响测试（Rust 侧靠快照轮询）
    }
  }
})

app.on('window-all-closed', () => app.quit())
