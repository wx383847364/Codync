import { test, expect } from '@playwright/test'
import { execFileSync } from 'node:child_process'
import { mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { api, attach, sandbox } from './sandbox.ts'

type Bot = { id: string }
type Entry = { id: string; data: { review?: { outcome?: string }; deliveryRows?: { resultId?: string; status: string }[] } }

for (const strictFiles of [false, true]) {
  // 对同样的额外文件，验证普通派工提示并可验收，严格派工阻塞。
  test(`formal review ${strictFiles ? 'blocks' : 'warns about'} unexpected files`, async () => {
    test.setTimeout(60_000)
    const { browser, page } = await attach()
    const root = realpathSync(mkdtempSync(join(tmpdir(), 'codync-review-ui-')))
    const agents: string[] = []
    let room: string | undefined
    try {
      const names = ['Review Lead', 'Review Maker', 'Review Verifier']
      const command = `python3 -X utf8 -u "${join(__dirname, '../../../host/tests/fixtures/team_agent.py')}"`
      for (const [index, name] of names.entries()) {
        const cwd = join(root, String(index))
        mkdirSync(cwd)
        const { bot } = await api<{ bot: Bot }>(page, 'createBot', {
          name, backend: 'custom', command, cwd, permission: 'auto', connectors: [], skills: [], notify: false,
        })
        agents.push(bot.id)
      }
      const [leader, producer, reviewer] = agents
      const project = join(root, 'project')
      mkdirSync(project)
      execFileSync('git', ['init', '-q', project])
      writeFileSync(join(project, 'expected.txt'), 'baseline')
      execFileSync('git', ['-C', project, 'add', 'expected.txt'])
      execFileSync('git', ['-C', project, '-c', 'user.name=Review Test', '-c', 'user.email=test@example.test',
        '-c', 'commit.gpgSign=false', 'commit', '-qm', 'baseline'])
      const steps = [
        { tool: 'start_review_task', payload: { producer, checks: ['Check the report'], files: [join(project, 'expected.txt')] } },
        { tool: 'submit_review_delivery', payload: { summary: 'Report ready', evidence: [] }, write: { path: join(project, 'extra.txt'), text: 'extra' }, retransmit: true },
        { tool: 'submit_review_verdict', payload: { outcome: 'passed', summary: '@Review Maker desktop verification', evidence: [], unverified: [] } },
      ]
      for (const [index, step] of steps.entries()) {
        writeFileSync(join(root, String(index), 'review-script.json'), JSON.stringify(step))
      }
      const { bot } = await api<{ bot: Bot }>(page, 'createBot', { kind: 'group', name: 'Formal review UI', members: agents })
      room = bot.id
      await api(page, 'setGroupReview', { roomId: room, config: { leader, producers: [producer], reviewer, worktree: project } })
      await page.locator(`[data-roster-row$="/${room}"]`).click()
      const { home, port } = sandbox()
      // 使用沙盒实际运行的二进制，兼容不同平台的构建目录。
      const health = await fetch(`http://127.0.0.1:${port}/health`)
      expect(health.ok).toBe(true)
      const { binaryPath: binary } = await health.json() as { binaryPath: string }
      expect(binary).toBeTruthy()
      execFileSync(binary, ['send', '--bot', room, '--review', '--port', String(port),
        ...(strictFiles ? ['--strict-files'] : []), 'Check the report'], { env: { ...process.env, CODYNC_HOME: home } })
      await expect(page.getByText(/清单外变化.*extra.txt/).first()).toBeVisible()
      if (strictFiles) {
        await expect(page.getByText(/交付检查已阻塞/).first()).toBeVisible()
        const { entries } = await api<{ entries: Entry[] }>(page, 'history', { botId: room })
        expect(entries.some(entry => entry.data.review?.outcome === 'passed')).toBe(false)
        return
      }
      const verdict = page.getByText('独立验收通过', { exact: false }).first()
      await expect(verdict).toBeVisible()
      const resultCard = page.locator('.delivery-notice').last()
      await resultCard.getByRole('button').first().click()
      await resultCard.getByRole('button', { name: 'View result' }).click()
      await expect(page.getByText('@Review Maker desktop verification', { exact: false }).last()).toBeVisible()
      const { entries } = await api<{ entries: Entry[] }>(page, 'history', { botId: room })
      const result = entries.find(entry => entry.data.review?.outcome === 'passed')
      expect(result).toBeDefined()
      // 结论和回合结算各自发布，等待同一张卡的最终状态。
      await expect.poll(async () => {
        const { entries } = await api<{ entries: Entry[] }>(page, 'history', { botId: room })
        return entries.filter(entry => entry.data.deliveryRows?.some(row => row.resultId === result?.id && row.status === 'completed')).length
      }).toBe(1)
    } finally {
      if (room) await api(page, 'purgeGroup', { botId: room }).catch(() => {})
      for (const id of agents) await api(page, 'deleteBot', { botId: id }).catch(() => {})
      rmSync(root, { recursive: true, force: true })
      await browser.close()
    }
  })
}
