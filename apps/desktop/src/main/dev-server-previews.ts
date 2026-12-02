import { randomUUID } from 'node:crypto'
import { app, ipcMain, type BrowserWindow, type IpcMainInvokeEvent } from 'electron'
import { DevServerPage } from './dev-server-page'
import type { LocalHost } from '../shared/ipc'
import type { HostController } from './host-controller'

type Command = { id: string; previewId: string; command: { op: 'open'; address: string; chatId: string } |
  ({ op: 'look' } & Parameters<DevServerPage['look']>[0]) | ({ op: 'act' } & Parameters<DevServerPage['act']>[0]) }
type Poll = { connected: boolean; active: string[]; commands: Command[] }

/** 同机执行器由主进程持有，所有命令由现有的认证 Host 通道拉取。 */
export class DevServerPreviews {
  private readonly instance = randomUUID()
  private readonly pages = new Map<string, { chatId: string; page: DevServerPage }>()
  private timer: NodeJS.Timeout | undefined
  private stopped = false
  private capability: { host: LocalHost; supported: boolean } | null = null

  /** 聊天预览只允许来自可信应用窗口的主框架，测试页面没有这个桥。 */
  constructor(private readonly host: HostController, private readonly chatWindow: () => BrowserWindow | null) {}

  /** 注册只读取帧入口并启动带心跳的命令轮询。 */
  register() {
    // 渲染器仅提供原聊天与页面 ID，无法请求外部内容或跨窗口取图。
    ipcMain.handle('browserPreview:frame', (event: IpcMainInvokeEvent, chatId: string, previewId: string) => {
      if (event.sender !== this.chatWindow()?.webContents || event.senderFrame !== event.sender.mainFrame) return null
      const current = this.pages.get(previewId)
      return current?.chatId === chatId ? current.page.preview() : null
    })
    app.once('before-quit', () => {
      this.stopped = true
      clearTimeout(this.timer)
      this.closeExcept(new Set())
    })
    void this.poll()
  }

  /** 清理先移走本地索引，迟到的帧和操作不能继续使用已撤回页面。 */
  private closeExcept(active: Set<string>) {
    for (const [id, entry] of this.pages) {
      if (active.has(id)) continue
      this.pages.delete(id)
      void entry.page.close().catch((error: unknown) => console.warn('Browser preview cleanup failed', error))
    }
  }

  /** 有页面时及时响应停止，空闲时只维持低频心跳。 */
  private async poll() {
    if (this.stopped) return
    let active = false
    try {
      const local = this.host.local
      if (!local) {
        this.capability = null
        this.closeExcept(new Set())
        return
      }
      // 老 Host 缺少能力字段，只在连接改变时重新握手。
      if (this.capability?.host !== local) {
        const hello = await this.host.call<{ browserPreviews?: boolean }>('hello', {}, 5000)
        if (local !== this.host.local || this.stopped) return
        this.capability = { host: local, supported: hello.browserPreviews === true }
      }
      if (!this.capability.supported) return
      const poll = await this.host.call<Poll>('browserExecutorPoll', { instance: this.instance }, 2500)
      if (this.stopped) return
      this.closeExcept(new Set(poll.connected ? poll.active : []))
      if (!poll.connected) return
      active = poll.active.length > 0
      // 页面间互不等待。同一页面的输入由 Host 的会话锁串行。
      for (const command of poll.commands) void this.execute(command)
    } catch {
      // Host 不可达或旧版本没有此接口，所有当前页面立即失效。
      this.closeExcept(new Set())
    } finally {
      if (!this.stopped) this.timer = setTimeout(() => { void this.poll() }, active ? 220 : 1200)
    }
  }

  /** 在已初始化页面执行固定操作，并按命令 ID 回传一次结果。 */
  private async execute({ id, previewId, command }: Command) {
    let result: object
    try {
      // 消费命令前重新核对 Host 租约。取命令之后关闭的页面不会开始新的输入。
      await this.host.call('browserExecutorClaim', { instance: this.instance, id }, 2500)
      if (command.op === 'open') {
        const page = new DevServerPage(command.address)
        this.pages.set(previewId, { chatId: command.chatId, page })
        await page.open()
        result = { ready: true }
      } else {
        const { page } = this.pages.get(previewId) ?? {}
        if (!page) throw new Error('This browser preview is closed.')
        result = command.op === 'look' ? await page.look(command) : await page.act(command)
      }
    } catch (error) {
      result = { error: error instanceof Error ? error.message : String(error) }
    }
    try {
      await this.host.call('browserExecutorReply', { instance: this.instance, id, result }, 2500)
    } catch {
      // 停止或 Host 重启后不重发旧结果；轮询会关闭该页面。
    }
  }
}
