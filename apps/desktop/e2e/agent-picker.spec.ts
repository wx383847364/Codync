import { test, expect } from '@playwright/test'
import { api, attach, steerBot } from './sandbox.ts'

type Hello = { backends: { id: string; name: string }[] }

test('going from agents back to models leaves no agent rows behind', async () => {
  const { browser, page } = await attach()
  const name = `Agent picker e2e ${Date.now()}`
  let botId: string | undefined
  try {
    // Clients key their agent lists by id, so the host lists each agent once.
    const { backends } = await api<Hello>(page, 'hello', {})
    const ids = backends.map((b) => b.id)
    expect(new Set(ids).size, ids.join(', ')).toBe(ids.length)
    expect(backends.filter((b) => b.name === 'Kiro CLI')).toHaveLength(1)
    // 目录和旧客户端使用的登录 API 都不再提供独立入口。
    expect(backends.filter((b) => b.id === 'codebuddy' || b.id === 'workbuddy')).toEqual([
      expect.objectContaining({ id: 'codebuddy', name: 'CodeBuddy (WorkBuddy)' }),
    ])
    await expect(api(page, 'agentAuth', { backend: 'workbuddy' })).resolves.toMatchObject({ methods: [], login: false })
    await expect(api(page, 'agentAuthenticate', { backend: 'workbuddy', method: 'legacy' })).rejects.toBeDefined()

    botId = (await steerBot(page, name, 1)).id
    await page.locator('.roster-row', { hasText: name }).click()
    await page.getByRole('button', { name: `${name}, view details` }).click()
    const picker = page.locator('.details-panel .agent-picker')
    await picker.locator('.agent-picker-summary').click()
    const items = picker.locator('.agent-picker-item')
    const search = picker.getByRole('textbox', { name: /^Search (agents|models)$/ })
    await expect(search).toHaveAttribute('aria-label', 'Search models')

    for (const agent of ['Kiro CLI (not installed)', 'Custom command', 'Kiro CLI (not installed)']) {
      await picker.locator('.agent-picker-choice').first().click()
      await expect(search).toHaveAttribute('aria-label', 'Search agents')
      // 选择器使用合并后的目录；无需调用真实模型或登录。
      await expect(items.filter({ hasText: /^CodeBuddy \(WorkBuddy\)(?: \(not installed\))?$/ })).toHaveCount(1)
      await expect(items.filter({ hasText: /^WorkBuddy(?: \(not installed\))?$/ })).toHaveCount(0)
      await items.filter({ hasText: agent }).first().click()
      await expect(search).toHaveAttribute('aria-label', 'Search models')
      await expect(items.filter({ hasText: /\(not installed\)|^Custom command$/ })).toHaveCount(0)
    }
  } finally {
    if (botId) await api(page, 'deleteBot', { botId }).catch(() => {})
    await browser.close()
  }
})

/** 验证现有 WorkBuddy 机器人保留所选后端，设置页只提供统一入口供切换。 */
test('saved WorkBuddy bots keep a readable Agent label', async () => {
  const { browser, page } = await attach()
  const name = `Existing WorkBuddy ${Date.now()}`
  let botId: string | undefined
  try {
    const { bot } = await api<{ bot: { id: string; backend: string } }>(page, 'createBot', {
      name, backend: 'workbuddy', connectors: [], skills: [], notify: false,
    })
    botId = bot.id
    expect(bot.backend).toBe('workbuddy')
    await page.locator('.roster-row', { hasText: name }).click()
    await page.getByRole('button', { name: `${name}, view details` }).click()
    const picker = page.locator('.details-panel .agent-picker')
    const summary = picker.locator('.agent-picker-summary')
    await expect(summary).toHaveAttribute('title', /^WorkBuddy · /)
    await summary.click()
    await picker.locator('.agent-picker-choice').first().click()
    const choices = picker.locator('.agent-picker-item')
    await expect(choices.filter({ hasText: /^WorkBuddy$/ })).toHaveCount(0)
    await expect(choices.filter({ hasText: 'CodeBuddy (WorkBuddy)' })).toHaveCount(1)
  } finally {
    if (botId) await api(page, 'deleteBot', { botId }).catch(() => {})
    await browser.close()
  }
})

/** 验证旧开启偏好无法在不支持快速模式的 CodeBuddy 模型上显示开关、摘要或聊天命令。 */
test('an unsupported CodeBuddy model hides the saved Fast mode preference', async () => {
  const { browser, page } = await attach()
  const name = `CodeBuddy Fast mode e2e ${Date.now()}`
  let botId: string | undefined
  try {
    // 手填未列出的模型也没有已确认的能力，回归测试无需安装或登录 CodeBuddy。
    const { bot } = await api<{ bot: { id: string; fastMode: boolean; fastModeAvailable?: boolean } }>(page, 'createBot', {
      name, backend: 'codebuddy', model: 'unconfirmed-codebuddy-model', fastMode: true, connectors: [], skills: [],
    })
    botId = bot.id
    expect(bot.fastMode).toBe(true)
    expect(bot.fastModeAvailable).toBeUndefined()
    await page.locator('.roster-row', { hasText: name }).click()

    const composer = page.locator('.composer textarea')
    await composer.fill('/fast')
    await expect(page.getByRole('option').filter({ hasText: 'Fast mode' })).toHaveCount(0)
    await composer.fill('')

    await page.getByRole('button', { name: `${name}, view details` }).click()
    const picker = page.locator('.details-panel .agent-picker')
    const summary = picker.locator('.agent-picker-summary')
    await expect(summary).toContainText('unconfirmed-codebuddy-model')
    await expect(summary).not.toHaveAttribute('title', / · Fast$/)
    await summary.click()
    await expect(summary).toHaveAttribute('aria-expanded', 'true')
    await expect(picker.getByText('Fast mode', { exact: true })).toHaveCount(0)
  } finally {
    if (botId) await api(page, 'deleteBot', { botId }).catch(() => {})
    await browser.close()
  }
})
