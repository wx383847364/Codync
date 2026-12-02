import type { BrowserPreview } from '@shared/dev-servers'
import type { HostClient } from '../client/host-client'

type DevServerMethod = 'devServerStop' | 'devServerRestart' | 'devServerRemove'

/** What this app can ask of a computer's dev servers: it names one, and never sends a command. */
export class DevServerCommands {
  private perform: (op: (c: HostClient) => Promise<unknown>) => Promise<boolean>
  private withLink: <T>(op: (c: HostClient) => Promise<T>) => Promise<T>
  constructor(perform: DevServerCommands['perform'], withLink: DevServerCommands['withLink']) {
    this.perform = perform
    this.withLink = withLink
  }

  act(method: DevServerMethod, botId: string, id: string) {
    return this.perform((c) => c.call(method, { botId, id }))
  }

  /** 打开选定服务器在应用内的只读预览。 */
  openPreview(botId: string, serverId: string) {
    return this.perform((c) => c.call('browserPreviewOpen', { botId, serverId }))
  }

  /** 只查询当前聊天的预览元数据。 */
  async previews(chatId: string): Promise<BrowserPreview[]> {
    const { previews } = await this.withLink((c) => c.call<{ previews: BrowserPreview[] }>('browserPreviewList', { chatId }))
    return previews
  }

  /** 订阅当前聊天的页面状态；切换聊天时撤回查询。 */
  watchPreviews(chatId: string, update: (previews: BrowserPreview[]) => void) {
    // 活跃页面更快刷新，空闲时只轻量查询状态。
    return this.pollPreview(() => this.previews(chatId).catch(() => []), update, pages => pages.length ? 350 : 1000)
  }

  /** 仅在当前卡片展开时连续拉取最新帧。 */
  watchPreviewFrame(preview: BrowserPreview, update: (frame: string) => void) {
    return this.pollPreview(
      () => window.codync.browserPreview.frame(preview.chatId, preview.id).catch(() => null),
      // 加载中的空帧保留当前画面。
      frame => { if (frame) update(frame) },
      () => 160,
    )
  }

  /** 串行刷新，取消后丢弃迟到应答，不积压轮询请求。 */
  private pollPreview<T>(fetch: () => Promise<T>, update: (value: T) => void, delay: (value: T) => number) {
    let active = true
    let timer: ReturnType<typeof setTimeout> | undefined
    // 先等本次查询返回再调度下一次。
    const refresh = async () => {
      const value = await fetch()
      if (!active) return
      update(value)
      timer = setTimeout(() => { void refresh() }, delay(value))
    }
    void refresh()
    return () => {
      active = false
      clearTimeout(timer)
    }
  }

  /** 结束这一个预览的宿主授权。 */
  stopPreview(chatId: string, previewId: string) {
    return this.perform((c) => c.call('browserPreviewStop', { chatId, previewId }))
  }

  async logs(botId: string, id: string): Promise<string> {
    const { text } = await this.withLink((c) => c.call<{ text: string }>('devServerLogs', { botId, id }))
    return text
  }
}
