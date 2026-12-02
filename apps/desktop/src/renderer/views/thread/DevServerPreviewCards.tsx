import { useEffect, useState } from 'react'
import type { BrowserPreview } from '@shared/dev-servers'
import { Button, Disclosure, Spinner } from '../../components/Controls'
import { HStack, VStack } from '../../components/Stack'
import { Text } from '../../components/Text'
import { useTr } from '../../lib/use-language'
import { useApp, useStore } from '../../store/context'
import type { DevServerCommands } from '../../store/dev-servers'
import './dev-servers.css'

/** 只查询当前同机聊天的活跃页面，远程聊天沿用结论和附件。 */
export function DevServerPreviewCards({ chatId }: { chatId: string }) {
  const store = useStore()
  const app = useApp()
  const local = store === app.local && store.hello?.browserPreviews === true && !store.mismatch
  const previews = usePreviews(chatId, local ? store.devServers : null)
  if (!local || previews.length === 0) return null
  return (
    <VStack gap={6} className="browser-preview-cards">
      {previews.map(preview => <PreviewCard key={preview.id} preview={preview} commands={store.devServers} />)}
    </VStack>
  )
}

/** 元数据与画面分开。退回其他会话时撤销刷新并丢弃迟到结果。 */
function usePreviews(chatId: string, commands: DevServerCommands | null) {
  const [result, setResult] = useState<{ chatId: string; previews: BrowserPreview[] }>()
  useEffect(() => {
    // 缓存绑定来源，切换期间也不会短暂绘制上一聊天的页面。
    return commands?.watchPreviews(chatId, previews => setResult({ chatId, previews }))
  }, [chatId, commands])
  return result?.chatId === chatId ? result.previews : []
}

/** 展开后才逐帧取图，收起立即停止发送取帧请求。 */
function usePreviewFrame(preview: BrowserPreview, commands: DevServerCommands, open: boolean) {
  const [frame, setFrame] = useState<string | null>(null)
  useEffect(() => {
    setFrame(null)
    if (open) return commands.watchPreviewFrame(preview, setFrame)
  }, [open, preview.chatId, preview.id, commands])
  return frame
}

/** 展示同一页面的只读实时画面，宿主撤回租约时卡片消失。 */
function PreviewCard({ preview, commands }: { preview: BrowserPreview; commands: DevServerCommands }) {
  const tr = useTr()
  const [open, setOpen] = useState(false)
  const frame = usePreviewFrame(preview, commands, open && preview.ready)
  // 停止只关闭本聊天这个预览，不停止服务器或其他沙箱。
  const stop = () => void commands.stopPreview(preview.chatId, preview.id)
  return (
    <VStack className="browser-preview-card">
      <HStack gap={8} align="center">
        <Text grow truncate size="subheadline" weight="semibold">{preview.label}</Text>
        <Button kind="secondary" onClick={stop}>{tr('Stop preview')}</Button>
      </HStack>
      <Disclosure expanded={open} onToggle={() => setOpen(value => !value)} label={tr(open ? 'Hide browser preview' : 'Watch browser preview')}>
        <div className="browser-preview-frame">
          {frame ? <img alt={tr('Live browser preview')} src={frame} /> : <Spinner />}
        </div>
      </Disclosure>
    </VStack>
  )
}
