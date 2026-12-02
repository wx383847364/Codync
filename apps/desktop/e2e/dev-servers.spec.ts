import { test, expect, type Page } from '@playwright/test'
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { api, attach, sandbox, typeMessage } from './sandbox.ts'

/** A port nothing listens on yet, below the range the system picks from. */
const freePort = () => 20_000 + Math.floor(Math.random() * 10_000)

/** A bot of its own, its chat open, whose agent never runs: the servers come through the host's API. */
async function openBot(page: Page, name: string) {
  await page.reload()
  const { bot } = await api<{ bot: { id: string } }>(page, 'createBot', { name, backend: 'custom', command: 'unused', connectors: [], permission: 'auto' })
  await page.locator('.roster-row', { hasText: name }).click()
  return bot.id
}

const start = (page: Page, botId: string, command: string, name: string) =>
  api<{ id: string }>(page, 'chatCall', { botId, name: 'start_dev_server', arguments: { command, name } })

async function pick(page: Page, row: ReturnType<Page['locator']>, title: string) {
  await row.hover()
  await row.locator('.dev-server-more').click()
  await page.locator('.menu-row', { hasText: title }).click()
}

test('a dev server shows its port in the title, and the details open, log, stop, start and remove it', async () => {
  const { browser, page } = await attach()
  const name = `Dev server e2e ${Date.now()}`
  const port = freePort()
  let botId: string | undefined
  try {
    botId = await openBot(page, name)
    const pill = page.locator('.title-pill')
    await expect(pill).toContainText(name)
    await expect(pill).not.toContainText(`:${port}`)

    await start(page, botId, `python3 -m http.server ${port} --bind 127.0.0.1`, 'web')
    await expect(pill).toContainText(`:${port}`)

    await pill.click()
    const row = page.locator('.dev-server-row', { hasText: 'web' })
    await expect(row).toContainText(`:${port}`)

    await row.hover()
    await row.locator('.dev-server-more').click()
    await expect(page.getByText('Copy address')).toBeVisible()
    await page.locator('.menu-row', { hasText: 'Logs' }).click()
    await expect(page.locator('.modal-content')).toContainText('python3 -m http.server')
    await page.keyboard.press('Escape')
    await expect(page.locator('.modal-content')).toBeHidden()

    await pick(page, row, 'Stop')
    await expect(row).toContainText('Stopped')
    await expect(pill).not.toContainText(`:${port}`)

    await pick(page, row, 'Start')
    await expect(row).toContainText(`:${port}`)
    await expect(pill).toContainText(`:${port}`)

    await pick(page, row, 'Stop')
    await expect(row).toContainText('Stopped')
    await pick(page, row, 'Remove')
    await expect(page.locator('.dev-server-row')).toHaveCount(0)
    await expect(page.getByText('Dev servers')).toBeHidden()
  } finally {
    if (botId) await api(page, 'deleteBot', { botId }).catch(() => {})
    await browser.close()
  }
})

test('a failing command shows Failed to start, and its row opens the log with how it ended', async () => {
  const { browser, page } = await attach()
  let botId: string | undefined
  try {
    botId = await openBot(page, `Dev server failure e2e ${Date.now()}`)
    await start(page, botId, 'echo no such script; exit 3', 'docs')
    const pill = page.locator('.title-pill')
    await expect(pill).toContainText('Failed to start')

    await pill.click()
    const row = page.locator('.dev-server-row', { hasText: 'docs' })
    await expect(row).toContainText('Failed to start')
    await row.locator('.dev-server-open').click()
    const logs = page.locator('.modal-content')
    await expect(logs).toContainText('Exit code 3')
    await expect(logs).toContainText('no such script')
  } finally {
    if (botId) await api(page, 'deleteBot', { botId }).catch(() => {})
    await browser.close()
  }
})

test("a log that can't be read says why, and a missing one reads as no output", async () => {
  const { browser, page } = await attach()
  let botId: string | undefined
  try {
    botId = await openBot(page, `Dev server log e2e ${Date.now()}`)
    const { id } = await start(page, botId, 'echo finished', 'docs')
    await page.locator('.title-pill').click()
    const row = page.locator('.dev-server-row', { hasText: 'docs' })
    await expect(row).toContainText('Stopped')

    // A folder in its place: reading it fails on every system, unlike file permissions.
    const log = join(sandbox().home, 'dev-servers', `${id}.log`)
    rmSync(log)
    mkdirSync(log)
    await pick(page, row, 'Logs')
    const logs = page.locator('.modal-content')
    await expect(logs).toContainText('reading')
    await expect(logs).not.toContainText('No output yet')

    rmSync(log, { recursive: true })
    await logs.getByRole('button', { name: 'Try again' }).click()
    await expect(logs).toContainText('No output yet')
  } finally {
    if (botId) await api(page, 'deleteBot', { botId }).catch(() => {})
    await browser.close()
  }
})

/** 用同源测试登录和 Canvas 确认用户预览与模型操作的是同一个页面。 */
test('the live browser preview follows the same local page and stops without stopping the server', async ({}, testInfo) => {
  test.skip(process.env.CODYNC_BACKGROUND_E2E === '1', 'the chat being tested in a source visual sandbox does not run an executor')
  test.setTimeout(75_000)
  const { browser, page } = await attach()
  const folder = mkdtempSync(join(tmpdir(), 'codync-browser-preview-'))
  const name = `Browser preview e2e ${Date.now()}`
  const port = freePort()
  let botId: string | undefined
  try {
    writeFileSync(join(folder, 'index.html'), `<!doctype html><title>Preview login</title>
      <form><label>Local test name <input name="user"></label><button>Sign in</button></form>
      <canvas width="400" height="200" aria-label="Play area" style="position:absolute;left:20px;top:140px"></canvas>
      <output role="status">Signed out</output>
      <button id="dialog">Try a native dialog</button>
      <button id="choose">Try a file chooser</button><input type="file" hidden>
      <div style="position:absolute;left:20px;top:360px">
        <button>Covered action</button><div style="position:absolute;inset:0" onclick="document.title='Clicked the overlay'"></div>
      </div>
      <div style="position:absolute;left:20px;top:810px;width:400px;height:440px;background:blue"></div>
      <script>
      const canvas = document.querySelector('canvas');
      const context = canvas.getContext('2d');
      const status = document.querySelector('output');
      function paint(color) { context.fillStyle = color; context.fillRect(0, 0, 400, 200); }
      paint('red');
      document.querySelector('#dialog').onclick = () => { alert('Not shown'); status.textContent = 'Dialog returned'; };
      document.querySelector('#choose').onclick = () => {
        document.querySelector('input[type=file]').click(); status.textContent = 'File chooser returned';
      };
      document.querySelector('form').onsubmit = (event) => {
        event.preventDefault();
        status.textContent = event.currentTarget.user.value === 'local-test' ? 'Signed in' : 'Bad test name';
        history.pushState({}, '', '/?local-test');
        document.title = status.textContent;
      };
      canvas.onclick = () => { if (status.textContent === 'Signed in') paint('green'); };
      </script>`)
    const fixture = resolve(__dirname, '../../../host/tests/fixtures/steer_agent.py')
    const { bot } = await api<{ bot: { id: string } }>(page, 'createBot', {
      name, backend: 'custom', command: `python3 -X utf8 -u '${fixture}' steer 100`, cwd: folder,
      computer: true, connectors: [], skills: [], notify: false, permission: 'auto',
    })
    botId = bot.id
    await page.locator('.roster-row', { hasText: name }).click()
    const { id } = await start(page, bot.id, `python3 -m http.server ${port} --bind 127.0.0.1`, 'Test game')
    await expect(page.locator('.title-pill')).toContainText(`:${port}`)
    await page.locator('.title-pill').click()
    await pick(page, page.locator('.dev-server-row', { hasText: 'Test game' }), 'Preview in Codync')
    await page.getByRole('button', { name: 'Watch browser preview' }).click()
    const frame = page.getByRole('img', { name: 'Live browser preview' })
    await expect(frame).toBeVisible()
    const first = await frame.getAttribute('src')

    await typeMessage(page, 'Test the local development server with the browser preview.')
    await expect(page.locator('.composer').getByRole('button', { name: 'Stop', exact: true })).toBeVisible()
    // 检查原会话工具回应，只记录必要文本字段，实时帧不会经 MCP 返回。
    const tool = async (name: string, args: Record<string, unknown>) => {
      const result = await api<{ content: { type: string; text: string }[] }>(page, 'computerCall', {
        botId: bot.id, name, arguments: args,
      })
      expect(result.content.map(item => item.type)).toEqual(['text'])
      return JSON.parse(result.content[0].text)
    }
    const proposed = {
      devServerId: id, goal: 'Check the browser test game',
      steps: [{ label: 'Click the signed-in Canvas', imageRequired: true }],
    }
    const { sessionId, status } = await tool('start_visual_test', proposed)
    expect(status).toBe('active')
    await expect(page.getByRole('button', { name: 'Stop preview' })).toHaveCount(1)
    const initial = await tool('look_visual_test', { sessionId })
    expect(initial.controls).toContainEqual({ role: 'textbox', name: 'Local test name' })
    await expect(tool('act_visual_test', {
      sessionId, action: 'click', role: 'button', name: 'Covered action',
    })).rejects.toBeDefined()
    expect((await tool('look_visual_test', { sessionId })).state.title).toBe('Preview login')
    await tool('act_visual_test', { sessionId, action: 'click', role: 'button', name: 'Try a native dialog' })
    expect((await tool('look_visual_test', { sessionId })).state.text).toContain('Dialog returned')
    await tool('act_visual_test', { sessionId, action: 'click', role: 'button', name: 'Try a file chooser' })
    expect((await tool('look_visual_test', { sessionId })).state.text).toContain('File chooser returned')
    await tool('act_visual_test', { sessionId, action: 'input', role: 'textbox', name: 'Local test name', text: 'local-test' })
    const beforeNavigation = await tool('look_visual_test', { sessionId })
    await tool('act_visual_test', { sessionId, action: 'click', role: 'button', name: 'Sign in' })
    await expect(tool('act_visual_test', {
      sessionId, action: 'click', snapshotId: beforeNavigation.snapshotId, x: 150, y: 220,
    })).rejects.toBeDefined()
    const signedIn = await tool('look_visual_test', { sessionId })
    expect(signedIn.state.title).toBe('Signed in')
    await tool('act_visual_test', { sessionId, action: 'click', snapshotId: signedIn.snapshotId, x: 150, y: 220 })
    await expect.poll(() => frame.getAttribute('src')).not.toBe(first)
    await page.getByRole('button', { name: 'Hide browser preview' }).click()
    await expect(frame).toBeHidden()
    await page.getByRole('button', { name: 'Watch browser preview' }).click()
    await expect(frame).toBeVisible()
    await expect.poll(() => frame.getAttribute('src')).not.toBe(first)
    await page.screenshot({ path: testInfo.outputPath('browser-live-card.png') })

    const beforeScroll = await tool('look_visual_test', { sessionId })
    await tool('act_visual_test', { sessionId, action: 'scroll', snapshotId: beforeScroll.snapshotId, x: 500, y: 490, deltaY: 450 })
    const view = await tool('look_visual_test', {
      sessionId, screenshot: true, step: 1, region: { x: 22, y: 500, width: 15, height: 15 },
    })
    expect(view.screenshot.deliveredToModel).toBe(false)
    const done = await tool('end_visual_test', {
      sessionId, results: [{ step: 1, status: 'needs_confirmation', observation: 'The final Canvas is attached.' }],
    })
    expect(done).toMatchObject({ status: 'needs_confirmation', posted: true, framesToModel: 0 })
    await expect(page.getByLabel('Browser preview visual evidence.png', { exact: true })).toBeVisible()
    // 读回原聊天的真实附件，校验视口坐标截图截到滚动后露出的蓝色区域。
    const history = await api<{ entries: { id: string; data: { files?: { id: string; name: string }[] } }[] }>(page, 'history', { botId })
    const evidence = history.entries.find(entry => entry.data.files?.[0]?.name === 'Browser preview visual evidence.png')!
    const { data } = await api<{ data: string }>(page, 'readFile', { entryId: evidence.id, fileId: evidence.data.files![0].id, offset: 0 })
    const pixel = await page.evaluate(async data => {
      const image = new Image()
      image.src = 'data:image/png;base64,' + data
      await image.decode()
      const canvas = document.createElement('canvas')
      const context = canvas.getContext('2d')!
      context.drawImage(image, 0, 0)
      return Array.from(context.getImageData(5, 5, 1, 1).data)
    }, data)
    expect(pixel).toEqual([0, 0, 255, 255])
    await expect(frame).toBeVisible()

    const pure = await tool('start_visual_test', {
      ...proposed, steps: [{ label: 'The existing page stays signed in' }],
    })
    expect(pure.status).toBe('active')
    await expect(tool('act_visual_test', {
      sessionId: pure.sessionId, action: 'click', snapshotId: view.snapshotId, x: 30, y: 180,
    })).rejects.toBeDefined()
    expect((await tool('look_visual_test', { sessionId: pure.sessionId, step: 1 })).state.title).toBe('Signed in')
    expect(await tool('end_visual_test', {
      sessionId: pure.sessionId, results: [{ step: 1, status: 'passed', observation: 'The shared browser retained its signed-in state.' }],
    })).toMatchObject({ status: 'passed', posted: true, framesToModel: 0 })

    const second = await tool('start_visual_test', proposed)
    expect(second.status).toBe('active')
    const saved = await tool('look_visual_test', { sessionId: second.sessionId, screenshot: true, step: 1 })
    expect(saved.screenshot.deliveredToModel).toBe(false)
    const list = await api<{ previews: { id: string }[] }>(page, 'browserPreviewList', { chatId: bot.id })
    await expect(api(page, 'browserPreviewStop', { chatId: 'another-chat', previewId: list.previews[0].id })).rejects.toBeDefined()
    await page.getByRole('button', { name: 'Stop preview' }).click()
    await expect(page.locator('.transcript').getByText('Browser preview · cancelled', { exact: false })).toBeVisible()
    await expect(page.getByLabel('Browser preview visual evidence.png', { exact: true })).toHaveCount(2)
    await expect(page.getByRole('button', { name: 'Stop preview' })).toBeHidden()
    const stale = await tool('look_visual_test', { sessionId: second.sessionId }).catch(() => ({ status: 'blocked' }))
    expect(stale.status).toBe('blocked')
    expect((await fetch(`http://127.0.0.1:${port}/`)).ok).toBe(true)
  } finally {
    if (botId) await api(page, 'deleteBot', { botId }).catch(() => {})
    rmSync(folder, { recursive: true, force: true })
    await browser.close()
  }
})
