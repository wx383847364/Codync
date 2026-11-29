import { test, expect } from '@playwright/test'
import { mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync } from 'node:fs'
import { homedir, tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { api, attach, sandbox, typeMessage } from './sandbox.ts'

type Entry = { kind: string; data: { text?: string; final?: boolean; status?: string; delegationId?: string } }

/** 从真实沙箱的聊天记录观察完成状态，避免把流式文本误认为完成交付。 */
async function history(page: Parameters<typeof api>[0], botId: string) {
  return (await api<{ entries: Entry[] }>(page, 'history', { botId })).entries
}

// 真实桌面验证正文交付，并由假执行器经过真实 MCP 一次检索或批量取回证据。
test('a bot receives a long reply and queries or batches its evidence', async () => {
  const { browser, page } = await attach()
  const folder = mkdtempSync(join(tmpdir(), 'codync-reply-desktop-'))
  const bots: string[] = []
  const name = `Reply e2e ${Date.now()}`
  const agent = resolve(__dirname, '../../../host/tests/fixtures/team_agent.py')
  try {
    for (const role of ['lead', 'reviewer']) {
      const cwd = join(folder, role)
      mkdirSync(cwd)
      const { bot } = await api<{ bot: { id: string } }>(page, 'createBot', {
        name: `${name} ${role}`, backend: 'custom', command: `python3 -X utf8 -u '${agent}'`,
        cwd, connectors: [], skills: [], notify: false,
      })
      bots.push(bot.id)
    }
    const [lead, reviewer] = bots
    await page.locator('.roster-row', { hasText: `${name} lead` }).click()
    await typeMessage(page, `DELEGATE ${reviewer} LONG_REPLY`)
    // 等待通知完成与主脑处理正文，验证撤回预览后关键证据无需再次读取。
    await expect.poll(async () => (await history(page, lead)).some((e) => e.data.status === 'completed' && e.data.delegationId !== undefined)).toBe(true)
    await expect(page.locator('.transcript')).toContainText('中间证据')
    await expect(page.locator('.transcript')).not.toContainText('middle omitted')
    const entries = await history(page, lead)
    const request = entries.find((e) => e.data.delegationId)?.data.delegationId
    expect(request).toBeTruthy()
    await typeMessage(page, `READ_REPLY ${JSON.stringify({ requestId: request, query: '中间证据' })}`)
    // 此文本必须来自模型可见的 MCP 返回，而非直接查询 SQLite。
    await expect.poll(async () => {
      const result = (await history(page, lead)).find((e) => e.data.final && e.data.text?.includes('"matches"'))
      return result?.data.text ? JSON.parse(result.data.text).matches[0].text : null
    }).toBe('中间证据\n')
    const offset = '结论：已完成\n'.length + 4401
    await typeMessage(page, `READ_REPLY ${JSON.stringify({ requestId: request, ranges: [{ offset: 0, limit: 2 }, { offset, limit: 4 }] })}`)
    // 批量读取仍从真实工具返回验证，多个范围共用一次调用。
    await expect.poll(async () => {
      const result = (await history(page, lead)).find((e) => e.data.final && e.data.text?.includes('"slices"'))
      return result?.data.text ? JSON.parse(result.data.text).slices.map((slice: { text: string }) => slice.text) : null
    }).toEqual(['结论', '中间证据'])
    await expect(page.locator('.transcript')).toContainText('中间证据')
  } finally {
    for (const botId of bots) {
      // 删除本测试创建的 bot 会停止其进程，不触碰共享沙箱或其他任务。
      await api(page, 'deleteBot', { botId })
    }
    rmSync(folder, { recursive: true, force: true })
    await browser.close()
  }
})

/** 从右键复制机器人，检查副本配置、空白工作区和首次实际 ACP 对话。 */
test('duplicate bot opens an independent chat with the original settings', async () => {
  const { browser, page } = await attach()
  const botIds: string[] = []
  const data = join(homedir(), `.codync-dev-${sandbox().name}`)
  const name = `Duplicate bot ${Date.now()}`
  const description = 'Review changes for the project.'
  const agent = resolve(__dirname, '../../../host/tests/fixtures/team_agent.py')
  const settings = {
    description, backend: 'custom', command: `python3 -X utf8 -u '${agent}'`,
    connectors: [], skills: [], notify: false, permission: 'auto',
    model: 'new', modelOptions: {}, avatarColor: 'green', avatarShape: 'hex', section: 'Copy checks',
  }
  try {
    const { bot: source } = await api<{ bot: { id: string; cwd: string } }>(page, 'createBot', { ...settings, name })
    botIds.push(source.id)
    const row = page.locator(`[data-roster-row$="/${source.id}"]`)
    await row.click()
    await typeMessage(page, 'Original context marker')
    await expect(page.locator('.transcript')).toContainText('reply: Original context marker')
    await row.click({ button: 'right' })
    await page.getByRole('menuitem', { name: 'Duplicate bot', exact: true }).click()
    const selected = page.locator('.roster-row[aria-current=true]')
    await expect(selected.getByText(`${name} (copy)`, { exact: true })).toBeVisible()
    const id = (await selected.getAttribute('data-roster-row'))!.split('/').at(-1)!
    // 配置以 Host 已保存的值为准，前端选中副本后再只读检查。
    botIds.push(id)
    const db = new DatabaseSync(join(data, 'codync.db'), { readOnly: true })
    let copy: { id: string; cwd: string }
    try {
      const saved = db.prepare('SELECT config, session_id FROM bots WHERE id = ?').get(id)!
      copy = JSON.parse(saved.config as string)
      expect(saved.session_id).toBeNull()
    } finally {
      db.close()
    }
    expect(copy).toMatchObject({ ...settings, id, sharedMemory: false })
    expect(id).not.toBe(source.id)
    expect(copy.cwd).toBe(join(data, 'bots', id, 'workspace'))
    expect(copy.cwd).not.toBe(source.cwd)
    expect(readdirSync(copy.cwd)).toEqual([])
    expect(await history(page, id)).toEqual([])
    await expect(page.getByText('Original context marker', { exact: true })).toHaveCount(0)

    await typeMessage(page, 'Fresh copy marker')
    await expect(page.locator('.transcript')).toContainText('reply: Fresh copy marker')
    const originalPrompt = JSON.parse(readFileSync(join(source.cwd, 'prompt-requests.jsonl'), 'utf8').trim())
    const copiedPrompt = JSON.parse(readFileSync(join(copy.cwd, 'prompt-requests.jsonl'), 'utf8').trim())
    expect(copiedPrompt.sessionId).not.toBe(originalPrompt.sessionId)
    expect(JSON.stringify(copiedPrompt)).not.toContain('Original context marker')
    const session = JSON.parse(readFileSync(join(copy.cwd, 'sessions.jsonl'), 'utf8').trim())
    expect(session.method).toBe('session/new')
    expect(JSON.stringify(session.params)).toContain(description)
    expect((await history(page, source.id)).some((e) => e.data.text === 'Original context marker')).toBe(true)
  } finally {
    for (const botId of botIds) {
      await api(page, 'deleteBot', { botId })
      // 用测试沙箱和新建 UUID 定位夹具目录，异常的工作目录也不会影响清理范围。
      if (/^[a-f0-9-]{36}$/.test(botId)) rmSync(join(data, 'bots', botId, 'workspace'), { recursive: true, force: true })
    }
    await browser.close()
  }
})
