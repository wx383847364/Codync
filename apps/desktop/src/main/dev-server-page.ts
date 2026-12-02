import { randomUUID } from 'node:crypto'
import { BrowserWindow, session, type WebContents } from 'electron'

const MAX_PNG_BYTES = 4 * 1024 * 1024
const PAGE_STATUS_ROLES = new Set(['StaticText', 'heading', 'status', 'alert'])
const CONTROL_ROLES = new Set(['button', 'link', 'textbox', 'searchbox', 'combobox', 'checkbox', 'radio', 'menuitem', 'option', 'tab', 'switch', 'canvas'])

type Viewport = { width: number; height: number }
type Point = { x: number; y: number }
type Region = Viewport & Point
type Control = { role: string; name: string; id: number }
type AXValue = { value?: unknown }
type AXNode = { ignored?: boolean; role?: AXValue; name?: AXValue; backendDOMNodeId?: number }
type Look = { screenshot?: boolean; region?: Region }
type Action = { action: 'click' | 'input' | 'scroll'; snapshotId?: string; x?: number; y?: number; deltaY?: number; role?: string; name?: string; text?: string }

/** 主进程只接受宿主所解析的数字环回地址，避免把任意 URL 用作页面目标。 */
function targetURL(address: string): URL {
  const url = new URL(address)
  if (url.protocol !== 'http:' || (!/^127(?:\.\d+){3}$/.test(url.hostname) && url.hostname !== '[::1]') ||
    url.username || url.password) throw new Error('The preview requires a local development server.')
  return url
}

/** 只允许选中源的请求；WebSocket 沿用同地址的 HMR，页面本身只能在同一 HTTP 源导航。 */
export function allowsPreviewRequest(target: URL, address: string, kind: string): boolean {
  try {
    const requested = new URL(address)
    if (requested.username || requested.password) return false
    if (requested.origin === target.origin && requested.protocol === 'http:') return true
    if (kind === 'mainFrame' || kind === 'subFrame') return false
    if (requested.protocol === 'ws:' && kind === 'webSocket') return requested.host === target.host
    // 本页面创建的对象只存在内存中，外部 URL 仍在请求过滤中被拒绝。
    return requested.protocol === 'blob:' && requested.origin === target.origin
  } catch {
    return false
  }
}

/** 限制每个预览的独立内存分区，正常应用的 Cookie、网络和权限不参与测试。 */
function restrictedSession(target: URL) {
  const isolated = session.fromPartition(`codync-preview-${randomUUID()}`, { cache: false })
  isolated.webRequest.onBeforeRequest((request, done) => {
    done({ cancel: !allowsPreviewRequest(target, request.url, request.resourceType) })
  })
  // 某些浏览器能力走不同传输层，再用 CSP 约束 fetch、WebTransport 和 WebSocket 的目的地。
  const ws = `ws://${target.host}`
  isolated.webRequest.onHeadersReceived((request, done) => {
    const headers = request.responseHeaders ?? {}
    if (request.resourceType === 'mainFrame' || request.resourceType === 'subFrame') {
      const key = Object.keys(headers).find(name => name.toLowerCase() === 'content-security-policy') ?? 'Content-Security-Policy'
      headers[key] = [...(headers[key] ?? []), `connect-src 'self' ${ws}; object-src 'none'; base-uri 'self'`]
    }
    done({ responseHeaders: headers })
  })
  isolated.setPermissionCheckHandler(() => false)
  isolated.setPermissionRequestHandler((_contents, _permission, done) => done(false))
  isolated.setDisplayMediaRequestHandler((_request, done) => done({}))
  isolated.on('will-download', (event) => event.preventDefault())
  return isolated
}

/** 将坐标限制在截图使用的 CSS 像素视口。 */
function within(point: Point, view: Viewport): boolean {
  return Number.isFinite(point.x) && Number.isFinite(point.y) &&
    point.x >= 0 && point.y >= 0 && point.x < view.width && point.y < view.height
}

/** 由桌面主进程持有的独立页面。公开方法只提供观察、有限输入和取帧。 */
export class DevServerPage {
  private readonly window: BrowserWindow
  private revision = 0
  private snapshot: { id: string; revision: number; viewport: Viewport; controls: Control[] } | null = null

  /** 创建不可聚焦的离屏窗口，向 Chromium 安装固定的请求和权限边界。 */
  constructor(private readonly address: string) {
    const target = targetURL(address)
    this.window = new BrowserWindow({
      width: 1100,
      height: 760,
      useContentSize: true,
      show: false,
      focusable: false,
      skipTaskbar: true,
      webPreferences: {
        session: restrictedSession(target),
        sandbox: true,
        contextIsolation: true,
        nodeIntegration: false,
        webviewTag: false,
        disableDialogs: true,
        backgroundThrottling: false,
        offscreen: true,
        devTools: false,
      },
    })
    const contents = this.contents
    contents.setAudioMuted(true)
    contents.setWebRTCIPHandlingPolicy('disable_non_proxied_udp')
    contents.setWindowOpenHandler(() => ({ action: 'deny' }))
    // 同源 URL 在当前窗口继续执行。外部页面、窗口和嵌套文档不进入预览。
    contents.on('will-frame-navigate', (details) => {
      if (!allowsPreviewRequest(target, details.url, details.isMainFrame ? 'mainFrame' : 'subFrame')) details.preventDefault()
    })
    contents.on('will-redirect', (details) => {
      if (!allowsPreviewRequest(target, details.url, 'mainFrame')) details.preventDefault()
    })
    // 快照属于当前导航版本，即使跳转后回到同一 URL 也要重新查看。
    contents.on('did-start-navigation', () => { this.revision += 1 })
    contents.on('did-navigate-in-page', () => { this.revision += 1 })
    this.window.on('resize', () => { this.revision += 1 })
  }

  /** 按绑定地址加载页面，命令调试接口留在主进程内部。 */
  async open() {
    const contents = this.contents
    await contents.session.setProxy({ mode: 'direct' })
    // Chromium 先创建空文档的渲染器，才能为后续导航安装固定的限制。
    await contents.loadURL('about:blank')
    contents.debugger.attach('1.3')
    // 文件控件保留在测试页中，永远不弹出系统文件选择器。
    await contents.debugger.sendCommand('Page.setInterceptFileChooserDialog', { enabled: true })
    // 禁止绕开 HTTP 过滤的 WebRTC 和可直接弹出系统窗口的打印、文件选择方法。
    await contents.debugger.sendCommand('Page.addScriptToEvaluateOnNewDocument', {
      source: `for (const name of ['RTCPeerConnection','webkitRTCPeerConnection','showOpenFilePicker',
          'showSaveFilePicker','showDirectoryPicker','print']) {
        Object.defineProperty(globalThis, name, { value: undefined, writable: false, configurable: false })
      }`,
    })
    await contents.loadURL(this.address)
  }

  /** 访问当前渲染器；取消或执行器退出后禁止新输入。 */
  private get contents(): WebContents {
    if (this.window.isDestroyed()) throw new Error('The browser preview is closed.')
    return this.window.webContents
  }

  /** 返回当前视口，不向外部调用者暴露执行脚本能力。 */
  private async viewport(): Promise<Viewport> {
    const { result } = await this.contents.debugger.sendCommand('Runtime.evaluate', {
      expression: '({ width: window.innerWidth, height: window.innerHeight })', returnByValue: true,
    })
    return result.value as Viewport
  }

  /** 读可访问树以及路径状态。普通观察不截图。 */
  async look(options: Look) {
    const revision = this.revision
    const viewport = await this.viewport()
    const response = await this.contents.debugger.sendCommand('Accessibility.getFullAXTree')
    const nodes = response.nodes as AXNode[]
    const controls = nodes.flatMap((node) => {
      if (node.ignored || typeof node.role?.value !== 'string' || !CONTROL_ROLES.has(node.role.value) ||
        typeof node.backendDOMNodeId !== 'number') return []
      const name = typeof node.name?.value === 'string' ? node.name.value.trim().slice(0, 240) : ''
      return [{ role: node.role.value, name, id: node.backendDOMNodeId }]
    }).slice(0, 180)
    let image: string | undefined
    if (options.screenshot) image = await this.capture('png', options.region, viewport)
    if (revision !== this.revision) throw new Error('The page changed during inspection.')
    const id = randomUUID()
    this.snapshot = { id, revision, viewport, controls }
    return {
      snapshotId: id,
      viewport,
      state: {
        title: this.contents.getTitle().slice(0, 240),
        path: new URL(this.contents.getURL()).pathname,
        text: nodes.filter(node => !node.ignored && typeof node.role?.value === 'string' && PAGE_STATUS_ROLES.has(node.role.value))
          .map(node => typeof node.name?.value === 'string' ? node.name.value.trim().slice(0, 240) : '').filter(Boolean).slice(0, 60),
      },
      controls: controls.map(({ role, name }) => ({ role, name })),
      image,
    }
  }

  /** 只为用户打开的实时卡片抓取 JPEG，画面不进入聊天记录。 */
  async preview() {
    const data = await this.capture('jpeg')
    return `data:image/jpeg;base64,${data}`
  }

  /** 截图和预览统一从同一个页面读像素，模型需要的截图保留 PNG。 */
  private async capture(format: 'png' | 'jpeg', region?: Region, view?: Viewport): Promise<string> {
    if (region && (!view || !within(region, view) || !Number.isInteger(region.width) || !Number.isInteger(region.height) ||
      region.width <= 0 || region.height <= 0 || region.x + region.width > view.width || region.y + region.height > view.height)) {
      throw new Error('The screenshot region is outside the browser viewport.')
    }
    const debug = this.contents.debugger
    let clip: (Region & { scale: number }) | undefined
    if (region) {
      // 截图裁剪接收文档坐标，工具请求的区域相对于当前视口。
      const { cssVisualViewport } = await debug.sendCommand('Page.getLayoutMetrics')
      clip = { ...region, x: region.x + cssVisualViewport.pageX, y: region.y + cssVisualViewport.pageY, scale: 1 }
    }
    const { data } = await debug.sendCommand('Page.captureScreenshot', {
      format, captureBeyondViewport: false, ...(format === 'jpeg' ? { quality: 68 } : {}),
      ...(clip ? { clip } : {}),
    })
    if (typeof data !== 'string' || Buffer.byteLength(data, 'base64') > MAX_PNG_BYTES) {
      throw new Error('The rendered image is unavailable or too large.')
    }
    return data
  }

  /** 控件只按快照中的精确角色和名称匹配，像素输入必须使用同一视口的快照。 */
  async act(action: Action) {
    const snapshot = this.snapshot
    const viewport = await this.viewport()
    if (!snapshot || snapshot.revision !== this.revision ||
      viewport.width !== snapshot.viewport.width || viewport.height !== snapshot.viewport.height) {
      throw new Error('The preview snapshot is stale. Look again before acting.')
    }
    // 每项操作后都刷新控件。过期坐标和已经执行过的点击不能重放。
    this.snapshot = null
    if (action.x !== undefined || action.y !== undefined || action.action === 'scroll') {
      if (action.snapshotId !== snapshot.id || action.x === undefined || action.y === undefined ||
        !within({ x: action.x, y: action.y }, viewport)) throw new Error('The point needs a fresh preview snapshot.')
      await this.coordinate(action, { x: action.x, y: action.y })
    } else {
      const controls = snapshot.controls.filter(({ role, name }) => role === action.role && name === action.name)
      if (controls.length !== 1) throw new Error('Choose one exact control from the preview snapshot.')
      await this.control(action, controls[0])
    }
    return { acted: true }
  }

  /** 输入发送给当前 WebContents 的 Chromium，系统鼠标和键盘保持原归属。 */
  private async coordinate(action: Action, point: Point) {
    const debug = this.contents.debugger
    if (action.action === 'scroll' && typeof action.deltaY === 'number' && Math.abs(action.deltaY) <= 5000) {
      await debug.sendCommand('Input.dispatchMouseEvent', { type: 'mouseWheel', ...point, deltaX: 0, deltaY: action.deltaY })
    } else if (action.action === 'click') {
      await debug.sendCommand('Input.dispatchMouseEvent', { type: 'mousePressed', ...point, button: 'left', clickCount: 1 })
      await debug.sendCommand('Input.dispatchMouseEvent', { type: 'mouseReleased', ...point, button: 'left', clickCount: 1 })
    } else {
      throw new Error('Unsupported coordinate action.')
    }
  }

  /** 从 Chromium 元素 ID 找控件。输入只可送到当前页面实际可编辑的目标。 */
  private async control(action: Action, control: Control) {
    const debug = this.contents.debugger
    const target = { backendNodeId: control.id }
    if (action.action === 'input' && ['textbox', 'searchbox', 'combobox'].includes(control.role) &&
      typeof action.text === 'string' && action.text.length <= 4000) {
      await debug.sendCommand('DOM.focus', target)
      const { object } = await debug.sendCommand('DOM.resolveNode', target)
      await debug.sendCommand('Runtime.callFunctionOn', {
        objectId: object.objectId,
        functionDeclaration: 'function () { if (typeof this.select === "function") this.select(); }',
      })
      await debug.sendCommand('Input.insertText', { text: action.text })
      return
    }
    if (action.action !== 'click') throw new Error('Unsupported control action.')
    await debug.sendCommand('DOM.scrollIntoViewIfNeeded', target)
    const { model } = await debug.sendCommand('DOM.getBoxModel', target)
    const [left, top, , , right, bottom] = model.content as number[]
    const point = { x: (left + right) / 2, y: (top + bottom) / 2 }
    if (!within(point, await this.viewport())) throw new Error('The chosen control is outside the viewport.')
    const { object } = await debug.sendCommand('DOM.resolveNode', target)
    // 半透明覆盖层或浮窗挡住控件时，拒绝将点击送到意外元素。
    try {
      const { result } = await debug.sendCommand('Runtime.callFunctionOn', {
        objectId: object.objectId,
        functionDeclaration: 'function (x, y) { const hit = this.getRootNode().elementFromPoint(x, y); return hit === this || this.contains(hit); }',
        arguments: [{ value: point.x }, { value: point.y }],
        returnByValue: true,
      })
      if (result.value !== true) throw new Error('The chosen control is covered or not clickable.')
    } finally {
      await debug.sendCommand('Runtime.releaseObject', { objectId: object.objectId }).catch(() => {})
    }
    await this.coordinate(action, point)
  }

  /** 先销毁页面隔离输入，再清理该页自己的临时分区。 */
  async close() {
    if (this.window.isDestroyed()) return
    const isolated = this.contents.session
    this.snapshot = null
    this.window.destroy()
    await isolated.closeAllConnections()
    await isolated.clearStorageData()
  }
}
