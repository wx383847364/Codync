import { randomUUID } from 'node:crypto'
import { createInterface } from 'node:readline'
import { setTimeout as delay } from 'node:timers/promises'
import { chromium } from 'playwright'

const supportedRoles = new Set(['button', 'link', 'textbox', 'searchbox', 'combobox', 'checkbox', 'radio', 'menuitem', 'option', 'tab', 'switch'])
const inputRoles = new Set(['textbox', 'searchbox', 'combobox'])

/** 把 CDP 固定到启动器分配的端口，并等待可操作的聊天窗口。 */
async function connect(port) {
  const address = `http://127.0.0.1:${port}`
  const deadline = Date.now() + 20_000
  while (Date.now() < deadline) {
    const browser = await chromium.connectOverCDP(address, { timeout: 1500 }).catch(() => null)
    if (browser) {
      // DevTools 有时先公布空页；只绑定工作树本地开发服上的聊天渲染器。
      const page = browser.contexts().flatMap((context) => context.pages()).find((candidate) => {
        const url = new URL(candidate.url())
        return url.protocol === 'http:' && ['localhost', '127.0.0.1', '[::1]'].includes(url.hostname) &&
          url.searchParams.get('window') === 'chat'
      })
      if (page && await page.locator('#root > *').first().waitFor({ state: 'attached', timeout: 1500 }).then(() => true, () => false)) {
        return { browser, page }
      }
      await browser.close()
    }
    await delay(150)
  }
  throw new Error('The sandbox did not expose its chat window.')
}

/** 页面和尺寸变化均增加版本，即使同一个页面恢复原尺寸，旧坐标也不会重新有效。 */
async function viewport(page) {
  return page.evaluate(() => {
    const key = Symbol.for('codync.visualViewport')
    if (!window[key]) {
      const revision = { document: crypto.randomUUID(), resize: 0 }
      // 只监听当前文档内的变化，不挂接任何系统输入。
      window.addEventListener('resize', () => { revision.resize += 1 })
      window[key] = revision
    }
    const { document, resize } = window[key]
    return { document, resize, url: location.href, width: innerWidth, height: innerHeight }
  })
}

/** 验证坐标处于最近一次观察的视口，页面导航或尺寸变化后必须重新观察。 */
async function checkPoint(page, snapshot, args) {
  if (!snapshot || args.snapshotId !== snapshot.id ||
    JSON.stringify(snapshot.view) !== JSON.stringify(await viewport(page))) {
    throw new Error('The snapshot is stale. Look again before using coordinates.')
  }
  const { x, y } = args
  if (!Number.isFinite(x) || !Number.isFinite(y) || x < 0 || y < 0 ||
    x >= snapshot.view.width || y >= snapshot.view.height) throw new Error('The point is outside the sandbox viewport.')
}

/** 坐标只发送给 Electron 内容页，控件操作只允许可访问角色和精确名称。 */
async function act(page, snapshot, args) {
  const timeout = 3500
  if (args.action === 'scroll') {
    await checkPoint(page, snapshot, args)
    if (!Number.isFinite(args.deltaY) || Math.abs(args.deltaY) > 5000) throw new Error('Invalid scroll distance.')
    await page.mouse.move(args.x, args.y)
    await page.mouse.wheel(0, args.deltaY)
    return
  }
  if (args.action === 'click' && 'x' in args) {
    await checkPoint(page, snapshot, args)
    await page.mouse.click(args.x, args.y)
    return
  }
  const { role, name } = args
  if (!supportedRoles.has(role) || typeof name !== 'string' || name.length > 512) {
    throw new Error('Choose a supported accessible role and the exact control name from the snapshot.')
  }
  const item = page.getByRole(role, { name, exact: true })
  if (args.action === 'click') {
    await item.click({ timeout })
  } else if (args.action === 'input' && inputRoles.has(role) && typeof args.text === 'string' && args.text.length <= 4000) {
    await item.fill(args.text, { timeout })
  } else {
    throw new Error('Unsupported action on this control.')
  }
}

/** 读取页面状态；仅在显式请求时生成视口截图或指定区域截图。 */
async function look(page, args) {
  const view = await viewport(page)
  const report = await page.locator('body').ariaSnapshot({ timeout: 3500 })
  let image
  if (args.screenshot) {
    const clip = args.region
    if (clip && (!['x', 'y', 'width', 'height'].every((key) => Number.isSafeInteger(clip[key])) ||
      clip.x < 0 || clip.y < 0 || clip.width < 1 || clip.height < 1 ||
      clip.x + clip.width > view.width || clip.y + clip.height > view.height)) {
      throw new Error('The screenshot region is outside the viewport.')
    }
    const png = await page.screenshot({ type: 'png', scale: 'css', timeout: 4500, ...(clip ? { clip } : {}) })
    if (png.length > 4 * 1024 * 1024) throw new Error('The screenshot exceeds the evidence limit.')
    image = png.toString('base64')
  }
  if (JSON.stringify(view) !== JSON.stringify(await viewport(page))) throw new Error('The page changed during inspection.')
  return { snapshot: { id: randomUUID(), view }, report: report.slice(0, 16_000), image }
}

/** 标准输出只传一行 JSON；用户输入或证据不会写入普通启动日志。 */
function reply(value) {
  process.stdout.write(`${JSON.stringify(value)}\n`)
}

/** 同一会话串行执行命令，退出后关掉 Playwright 连接，子进程由启动器回收。 */
export async function serveVisual(port) {
  const { browser, page } = await connect(port)
  const input = createInterface({ input: process.stdin })
  const origin = new URL(page.url()).origin
  let snapshot
  // 页面跳转立即使坐标失效，包括导航后返回同一 URL 的情况。
  page.on('framenavigated', () => { snapshot = undefined })
  // 渲染进程或执行器断开时结束协议，Host 将其作为阻塞处理。
  browser.once('disconnected', () => input.close())
  page.once('close', () => input.close())
  reply({ ready: true })
  try {
    for await (const line of input) {
      try {
        const args = JSON.parse(line)
        if (new URL(page.url()).origin !== origin) throw new Error('The chat renderer left its local origin.')
        if (args.op === 'look') {
          const result = await look(page, args)
          snapshot = result.snapshot
          const { id, view: { width, height } } = snapshot
          reply({ snapshotId: id, viewport: { width, height }, controls: result.report, image: result.image })
        } else if (args.op === 'act') {
          await act(page, snapshot, args)
          // 操作之后重新观察，避免下一步使用动作前的位置和状态。
          snapshot = undefined
          reply({ acted: true })
        } else {
          throw new Error('Unknown visual driver operation.')
        }
      } catch (error) {
        reply({ error: String(error.message).slice(0, 500) })
      }
    }
  } finally {
    await browser.close()
  }
}
