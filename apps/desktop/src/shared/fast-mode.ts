// Fast mode in the chat (the composer's `/fast`) and bot settings; the host reports what the agent
// offers (`fastModeSupport`, `fastModeIssue`): docs/features/marketplace.md, "Fast mode".
import type { Bot } from './models'
import { runningAgent } from './fallbacks.ts'

export type FastModeState = 'on' | 'off' | 'refused'

/** 判断聊天是否提供快速模式。CodeBuddy 需要当前会话的能力确认，旧开关偏好不能作为依据。 */
export function fastModeShown(bot: Bot | null): boolean {
  if (!bot || bot.kind === 'group') return false
  if (runningAgent(bot) === 'codebuddy') return bot.fastModeAvailable === true
  return bot.fastMode || bot.fastModeSupport !== 'unsupported'
}

export function fastModeState(bot: Bot): FastModeState {
  if (!bot.fastMode) return 'off'
  return bot.fastModeSupport === 'refused' ? 'refused' : 'on'
}

/** 返回 Agent 拒绝开启快速模式的原因；缺少匹配的会话时不显示原因。 */
export function fastModeRefusal(bot: Bot | null): string | null {
  if (!bot || fastModeState(bot) !== 'refused') return null
  return `The agent turned it off: ${bot.fastModeIssue ?? 'not available'}. Switch it off and on to try again.`
}

/**
 * A group's `/fast`: its members that show Fast mode, on once all of them have it on. Picking it
 * sets each one's own Fast mode, so it follows them into their own chats.
 */
export function groupFastMode(members: Bot[]): { members: Bot[]; state: FastModeState; detail: string } | null {
  const shown = members.filter(fastModeShown)
  if (!shown.length) return null
  if (!shown.every((m) => m.fastMode)) return { members: shown, state: 'off', detail: 'Turn on for every bot here: faster replies and more usage' }
  const refused = shown.find((m) => fastModeState(m) === 'refused')
  if (refused) return { members: shown, state: 'refused', detail: `${refused.name}: ${fastModeRefusal(refused)}` }
  return { members: shown, state: 'on', detail: 'Turn off for every bot here and return to standard speed' }
}

/** What picking `/fast` in the composer's command list does, or why it isn't in effect. */
export function fastModeDetail(bot: Bot): string {
  switch (fastModeState(bot)) {
    case 'off':
      return 'Turn on for faster replies and more usage'
    case 'on':
      return 'Turn off and return to standard speed'
    case 'refused':
      return fastModeRefusal(bot) ?? ''
  }
}
