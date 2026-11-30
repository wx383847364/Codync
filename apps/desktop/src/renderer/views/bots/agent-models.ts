import { useEffect, useState } from 'react'
import { useStore } from '../../store/context'
import type { AgentMode } from '@shared/approvals'
import { errorText } from './drafts'
import { trNow } from '../../lib/l10n.ts'

/** A model's own setting (effort, fast…) and the values the agent accepts. */
export interface ModelOption {
  id: string
  name: string
  values: { id: string; name: string }[]
  default?: string | null
  kind?: string
}

/** Model identifiers and display names advertised by the selected computer's ACP agent. */
export interface AgentModels {
  models: { id: string; name: string; description?: string | null; options?: ModelOption[]; optionsError?: string; fastMode?: boolean }[]
  currentModelId?: string | null
  /** The agent offers Fast mode (absent on older hosts). */
  fastMode?: boolean
  defaultModelOptions?: boolean
  /** The agent's modes, its Auto mode first and listed as `auto` (absent on older hosts). */
  modes?: AgentMode[]
}

/** What the agent behind `backend` offers, loaded from the selected computer. */
export interface AgentModelsState {
  catalog: AgentModels | null
  loading: boolean
  failure: string | null
  reload: () => void
}

/** 加载当前电脑上所选 Agent 的目录，切换电脑或 Agent 后立即停止使用上一份能力数据。 */
export function useAgentModels(backend: string): AgentModelsState {
  const store = useStore()
  const online = store.connection.kind === 'online'
  const scope = `${store.computer.id}/${backend}`
  const [loaded, setLoaded] = useState<{ scope: string; catalog: AgentModels } | null>(null)
  const [loading, setLoading] = useState(false)
  const [failure, setFailure] = useState<string | null>(null)
  const [retry, setRetry] = useState(0)
  const custom = backend === 'custom'

  useEffect(() => {
    setFailure(null)
    setLoading(false)
    if (custom) return
    const client = store.client
    if (!online || !client) {
      setFailure(trNow('Connect to this computer to load its models. You can still enter a model ID.'))
      return
    }
    let cancelled = false
    setLoading(true)
    client
      .call<AgentModels>('agentModels', { backend }, 300_000)
      // 将作用域和响应一起保存，迟到的请求不能覆盖当前目录。
      .then((catalog) => !cancelled && setLoaded({ scope, catalog }))
      .catch((e: unknown) => !cancelled && setFailure(`Couldn't load models: ${errorText(e)}`))
      .finally(() => !cancelled && setLoading(false))
    return () => {
      cancelled = true
    }
  }, [scope, store.client, backend, online, retry, custom])

  return { catalog: loaded?.scope === scope ? loaded.catalog : null, loading, failure, reload: () => setRetry((r) => r + 1) }
}
