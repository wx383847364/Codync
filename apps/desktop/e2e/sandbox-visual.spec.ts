import { test, expect, chromium, type Page } from '@playwright/test'
import { execFileSync, spawn } from 'node:child_process'
import { once } from 'node:events'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { createInterface } from 'node:readline'
import { api, attach, sandbox, typeMessage } from './sandbox.ts'

const root = resolve(__dirname, '../../..')
const host = join(root, 'apps/desktop/build/native/codync-host')
const agent = join(root, 'host/tests/fixtures/steer_agent.py')

type Reply = { acted?: boolean; status?: string; sessionId?: string; controls?: string; snapshotId?: string; posted?: boolean; framesToModel?: number; screenshot?: { deliveredToModel: boolean } }
type Result = { content: { type: string; text: string }[]; isError?: boolean }

/** 通过实际 stdio MCP 入口发送一个工具调用，绝不输出管道使用的 Host 令牌。 */
async function call(bot: string, name: string, args: Record<string, unknown>): Promise<Result> {
  const { home, port } = sandbox()
  const child = spawn(host, ['mcp', 'computer', '--bot', bot, '--port', String(port)], {
    env: { ...process.env, CODYNC_HOME: home }, stdio: ['pipe', 'pipe', 'inherit'],
  })
  const lines = createInterface({ input: child.stdout })
  try {
    const output = Promise.race([
      once(lines, 'line').then(([line]) => line as string),
      once(child, 'exit').then(() => { throw new Error('The Computer MCP bridge exited before replying') }),
    ])
    child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'tools/call', params: { name, arguments: args } }) + '\n')
    return JSON.parse(await output).result as Result
  } finally {
    child.stdin.end()
    lines.close()
  }
}

/** 发起一个正常聊天回合，由测试 Agent 等待，不消耗真实账户额度。 */
async function workingBot(page: Page, folder: string, name: string) {
  const { bot } = await api<{ bot: { id: string } }>(page, 'createBot', {
    name, backend: 'custom', cwd: folder, computer: true, command: `python3 -X utf8 -u '${agent}' steer 115`,
    connectors: [], skills: [], notify: false,
  })
  await page.locator('.roster-row', { hasText: name }).click()
  await typeMessage(page, 'Inspect this registered worktree.')
  await expect(page.locator('.composer').getByRole('button', { name: 'Stop', exact: true })).toBeVisible()
  return bot.id
}

/** 校验工具回复和模型侧内容类型，零帧必须从真实回复验证。 */
function read(result: Result, types = ['text']): Reply {
  expect(result.isError, result.content?.[0]?.text).toBeUndefined()
  expect(result.content.map((item) => item.type)).toEqual(types)
  return JSON.parse(result.content[0].text) as Reply
}

test('a visual sandbox publishes evidence and revokes the originating chat on Stop', async ({}, testInfo) => {
  test.skip(process.platform !== 'darwin' || process.env.CODYNC_VISUAL_E2E !== '1', 'requires a managed, built macOS worktree and sandbox')
  test.setTimeout(140_000)
  const { browser, page } = await attach()
  const folder = mkdtempSync(join(tmpdir(), 'codync-visual-mcp-'))
  const ids: string[] = []
  let target: string | undefined
  try {
    // 登记和撤销只影响本测试所连的沙箱 Host。
    target = execFileSync(host, ['visual-target', 'register', root], {
      env: { ...process.env, CODYNC_HOME: sandbox().home }, encoding: 'utf8',
    }).trim()
    const source = `Visual MCP source ${Date.now()}`
    const bot = await workingBot(page, folder, source)
    ids.push(bot)
    const other = await workingBot(page, folder, `Visual MCP other ${Date.now()}`)
    ids.push(other)
    const goal = 'Verify the Codync chat controls'
    const start = { worktreeId: target, goal, steps: [{ label: 'The Codync window shows readable controls' }] }
    const active = read(await call(bot, 'start_visual_test', start))
    expect(active.status).toBe('active')
    const { sessionId } = active
    expect((await call(bot, 'start_visual_test', start)).isError).toBe(true)
    expect((await call(other, 'look_visual_test', { sessionId })).isError).toBe(true)
    expect((await call(bot, 'look_visual_test', { sessionId, screenshot: 'false' })).isError).toBe(true)
    const look = read(await call(bot, 'look_visual_test', { sessionId, step: 1 }))
    expect(look.controls).toMatch(/button|link|heading/)
    const point = { sessionId, action: 'click', x: 20, y: 26 }
    expect(read(await call(bot, 'act_visual_test', { ...point, snapshotId: look.snapshotId }))).toMatchObject({ acted: true })
    // 使用确实已返回的快照，改变实际视口之后必须重新观察。
    const beforeResize = read(await call(bot, 'look_visual_test', { sessionId, step: 1 }))
    const record = JSON.parse(readFileSync(join(dirname(sandbox().home), `${target}--visual`, 'sandbox.json'), 'utf8'))
    const targetBrowser = await chromium.connectOverCDP(`http://127.0.0.1:${record.port + 10000}`)
    try {
      const targetPage = targetBrowser.contexts()[0].pages()[0]
      const width = await targetPage.evaluate(() => innerWidth)
      await targetPage.setViewportSize({ width: width - 60, height: 640 })
      expect(await targetPage.evaluate(() => innerWidth)).toBe(width - 60)
      expect((await call(bot, 'act_visual_test', { ...point, snapshotId: beforeResize.snapshotId })).isError).toBe(true)
    } finally {
      await targetBrowser.close()
    }
    const results = [{ step: 1, status: 'passed', observation: 'The Electron chat control tree was returned.' }]
    expect(read(await call(bot, 'end_visual_test', { sessionId, results }))).toMatchObject({ status: 'passed', posted: true, framesToModel: 0 })
    await page.locator('.roster-row', { hasText: source }).click()
    await expect(page.getByText(goal, { exact: true })).toBeVisible()

    const screenshotTest = read(await call(bot, 'start_visual_test', {
      ...start, steps: [
        { label: 'Review the Codync window', imageRequired: true },
        { label: 'Review the second screenshot region', imageRequired: true },
      ],
    }))
    expect(screenshotTest.status).toBe('active')
    const square = { x: 0, y: 0, width: 300, height: 250 }
    const withImage = read(await call(bot, 'look_visual_test', { sessionId: screenshotTest.sessionId, step: 1, screenshot: true, region: square }))
    expect(withImage.screenshot).toMatchObject({ deliveredToModel: false })
    const secondRegion = { x: 45, y: 30, width: 260, height: 210 }
    const secondImage = read(await call(bot, 'look_visual_test', { sessionId: screenshotTest.sessionId, step: 2, screenshot: true, region: secondRegion }))
    expect(secondImage.screenshot).toMatchObject({ deliveredToModel: false })
    const checked = [...results, { step: 2, status: 'needs_confirmation', observation: 'The second crop is also attached for review.' }]
    expect(read(await call(bot, 'end_visual_test', { sessionId: screenshotTest.sessionId, results: checked }))).toMatchObject({
      status: 'needs_confirmation', posted: true, framesToModel: 0,
    })
    // 图片名也用于文件菜单。应定位两张实际缩略图并核对各自的裁剪尺寸。
    for (const [step, region] of [square, secondRegion].entries()) {
      const evidence = page.getByLabel(`Codync Dev visual evidence - step ${step + 1}.png`, { exact: true }).locator('img')
      await expect(evidence).toBeVisible()
      await expect.poll(() => evidence.evaluate((image: HTMLImageElement) => [image.naturalWidth, image.naturalHeight])).toEqual([region.width, region.height])
    }
    await page.screenshot({ path: testInfo.outputPath('sandbox-visual-chat.png') })

    const stopped = read(await call(bot, 'start_visual_test', start))
    expect(stopped.status).toBe('active')
    await page.locator('.composer').getByRole('button', { name: 'Stop', exact: true }).click()
    await expect.poll(async () => (await call(bot, 'look_visual_test', { sessionId: stopped.sessionId })).isError).toBe(true)
  } finally {
    for (const botId of ids) await api(page, 'deleteBot', { botId }).catch(() => {})
    if (target) execFileSync(host, ['visual-target', 'remove', target], { env: { ...process.env, CODYNC_HOME: sandbox().home } })
    rmSync(folder, { force: true, recursive: true })
    await browser.close()
  }
})
