// `npm run dev`. The main checkout runs the default Codync Dev (its background host on 19223,
// ~/.codync-dev). A linked worktree runs a sandbox beside it instead: host data in
// codync-tasks, a port kept in its sandbox.json, its own app data, and a host
// this run builds, starts and stops. Flags (`npm run dev -- --list`): --shared takes the default
// Codync Dev from a worktree, --sandbox runs a sandbox from the main checkout, --name <name> runs
// the sandbox of that name, --cloud lets the sandbox host use the dev cloud, --cdp opens the
// DevTools protocol on the sandbox port + 10000, --onboarding shows the welcome flow (a sandbox
// starts past it), --background runs an isolated macOS test window with CDP, --list shows every sandbox, --prune deletes the ones whose worktree is gone
// (and their Clerk test accounts and iPhone simulators).
import { spawn, spawnSync } from 'node:child_process'
import { closeSync, existsSync, linkSync, lstatSync, mkdirSync, openSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { randomUUID } from 'node:crypto'
import { createServer } from 'node:net'
import { basename, dirname, join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { fileURLToPath } from 'node:url'
import { parseArgs } from 'node:util'
import { deleteTestAccount, mintTicket, secretKey } from './dev-account.mjs'
import { sandboxPorts, sandboxSimulator } from '../src/shared/dev-sandbox.ts'
import { listSandboxes, managedTask, repositoryPaths, sandboxLocation } from './sandbox-paths.ts'

const desktop = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const root = resolve(desktop, '../..')
const windows = process.platform === 'win32'
const visualLaunchId = process.env.CODYNC_VISUAL_LAUNCH_ID
const { values: flags } = parseArgs({
  options: {
    shared: { type: 'boolean' }, sandbox: { type: 'boolean' }, name: { type: 'string' },
    cloud: { type: 'boolean' }, onboarding: { type: 'boolean' }, cdp: { type: 'boolean' }, list: { type: 'boolean' }, prune: { type: 'boolean' },
    background: { type: 'boolean' }, 'visual-driver': { type: 'boolean' }, worktree: { type: 'string' }, 'stop-worktree': { type: 'string' }, 'task-repo': { type: 'string' },
  },
})
// 驱动模式用标准输出回复 Host，启动器和子进程日志单独留在标准错误。
if (flags['visual-driver']) console.log = console.error
const taskRepo = flags['task-repo'] ? resolve(flags['task-repo']) : root
const { tasks } = repositoryPaths(taskRepo)

/** The environment for the host and the app: the Clerk secret key stays in this script, since the host hands its environment to every agent it runs. */
function childEnv() {
  const { CODYNC_CLERK_SECRET_KEY: _key, ...env } = process.env
  return env
}

/** 启动失败时给 Host 返回可显示的原因，并保留本地日志。 */
function fail(message) {
  console.error(message)
  if (flags['visual-driver']) writeFileSync(1, `${JSON.stringify({ error: message.slice(0, 500) })}\n`)
  process.exit(1)
}

function run(cmd, args, env = process.env) {
  const stdio = flags['visual-driver'] ? ['ignore', 2, 2] : 'inherit'
  if (spawnSync(cmd, args, { stdio, env }).status !== 0) fail(`${basename(cmd)} ${args.join(' ')} failed.`)
}

const answers = (port) => fetch(`http://127.0.0.1:${port}/health`, { signal: AbortSignal.timeout(1000) }).then((r) => r.ok, () => false)

/** 监听全部 IPv4 地址；可在端口仍被此进程占用时同步登记归属。 */
function bindable(port, claim = () => true) {
  return new Promise((done, reject) => {
    const server = createServer().once('error', () => done(false))
    // 关闭监听后才通知调用者，下一步才能启动真实 Host。
    server.listen(port, '0.0.0.0', () => {
      try {
        const claimed = claim()
        server.close(() => done(claimed))
      } catch (error) {
        server.close(() => reject(error))
      }
    })
  })
}

const isFree = async (port) => (await bindable(port)) && !(await answers(port))

/** 完整写入后独占发布记录，让并行启动器看不到写了一半的 JSON。 */
function publishRecord(path, record) {
  const draft = `${path}.${randomUUID()}`
  try {
    writeFileSync(draft, `${JSON.stringify(record, null, 2)}\n`, { flag: 'wx' })
    linkSync(draft, path)
  } finally {
    rmSync(draft, { force: true })
  }
}

/** 先占住候选端口，再复查并登记，避免两个启动器持久化同一个端口。 */
async function registerPort(recordFile) {
  for (const port of sandboxPorts(listSandboxes(tasks).map((s) => s.port))) {
    if (await answers(port)) continue
    // 其他进程可能已在本轮枚举后完成登记，持有端口时必须再核对。
    if (await bindable(port, () => {
      if (listSandboxes(tasks).some((s) => s.port === port)) return false
      publishRecord(recordFile, { worktree: root, port })
      return true
    })) return port
  }
  return fail('Every sandbox port (19300-19399) is taken. Delete old sandboxes: npm run dev -- --prune')
}

/** The host this worktree's code builds (or `CODYNC_HOST_BIN`), compiled for Codync Dev. */
function buildHost() {
  if (flags['visual-driver']) {
    const path = join(desktop, 'build/native/codync-host')
    if (!existsSync(path)) fail('Build this worktree’s host with node tools/native-host.mjs dev first.')
    return path
  }
  if (process.env.CODYNC_HOST_BIN) return process.env.CODYNC_HOST_BIN
  if (process.platform === 'linux') {
    run('cargo', ['build', '--manifest-path', join(root, 'host/Cargo.toml')], { ...process.env, CODYNC_ENV: 'dev' })
    return join(process.env.CARGO_TARGET_DIR ?? join(root, 'host/target'), 'debug/codync-host')
  }
  run(process.execPath, [join(desktop, 'tools/native-host.mjs'), 'dev'])
  return join(desktop, 'build/native', windows ? 'codync-host.exe' : 'codync-host')
}

/** 仅向这次启动的 Electron 进程组发送信号。 */
function signalAppGroup(pid, signal) {
  try {
    process.kill(-pid, signal)
  } catch (error) {
    // macOS 进程组已退出，或只剩已退出、尚未被父进程回收的子进程。
    if (error.code !== 'ESRCH' && error.code !== 'EPERM') throw error
  }
}

/** 启动独立进程组，Vite 先退出时仍可回收自己的 Electron。 */
function startApp(env = process.env) {
  const stdio = flags['visual-driver'] ? ['ignore', 2, 2] : 'inherit'
  const vite = flags['visual-driver'] ? join(desktop, 'node_modules/.bin/electron-vite') : 'electron-vite'
  const child = spawn(vite, ['dev'], { env, stdio, shell: windows, detached: !windows && !flags['visual-driver'] })
  // 普通 Dev 启动器持有 Vite 的进程组，自动验收则由 Host 持有整个启动树。
  const stop = () => {
    const pid = child.pid
    if (!pid) return
    if (windows) return void spawnSync('taskkill', ['/pid', String(pid), '/t', '/f'])
    signalAppGroup(pid, 'SIGTERM')
  }
  return { child, stop }
}

function simctl(...args) {
  const r = spawnSync('xcrun', ['simctl', ...args], { encoding: 'utf8' })
  if (r.status !== 0) throw new Error(`xcrun simctl ${args[0]}: ${r.error?.message ?? (r.stderr || r.stdout).trim()}`)
  return r.stdout
}

/** The sandbox's iPhone simulators: none off macOS or without Xcode (the Command Line Tools have no simctl). */
function sandboxSimulators(name) {
  if (process.platform !== 'darwin' || spawnSync('xcrun', ['--find', 'simctl']).status !== 0) return []
  return Object.values(JSON.parse(simctl('list', 'devices', '--json')).devices).flat().filter((d) => d.name === sandboxSimulator(name))
}

/** Deletes the sandbox's iPhone simulators; true when there were any. Async, so a failure reaches the prune step's `.catch`. */
async function deleteSimulators(name) {
  const mine = sandboxSimulators(name)
  for (const { udid, state } of mine) {
    if (state !== 'Shutdown') simctl('shutdown', udid)
    simctl('delete', udid)
  }
  return mine.length > 0
}

/** The sandbox's simulator once it exists (its udid is what `phone-account --ios` takes), else the command that creates it, to run once: simctl allows two of a name. */
function simulatorHint(name) {
  try {
    const [existing] = sandboxSimulators(name)
    if (existing) return `"${existing.name}" ${existing.udid}`
  } catch (e) {
    console.error(`Simulator lookup skipped: ${e.message}`)
  }
  return `xcrun simctl create "${sandboxSimulator(name)}" "iPhone 17"`
}

/** For a prune step's `.catch`: the error, saying what stays. */
const notDeleted = (what) => (e) => {
  throw new Error(`${what} wasn't deleted (${e.message})`)
}

// 运行记录覆盖构建和退出，避免清理时误判空闲端口。
const runFile = (home) => join(home, 'launcher.json')
// 停止请求按沙盒写入，只对同一次启动生效。
const stopFile = (home) => join(home, 'stop-request')

/** 读取启动器记录；异常记录保留供人工核对，避免清理活跃沙盒。 */
function launcher(home) {
  try {
    if (!lstatSync(runFile(home)).isFile()) throw new Error(`Expected a real launcher record: ${runFile(home)}`)
    const run = JSON.parse(readFileSync(runFile(home), 'utf8'))
    if (!Number.isSafeInteger(run.pid) || run.pid <= 0 || typeof run.id !== 'string') throw new Error('invalid launcher record')
    try {
      process.kill(run.pid, 0)
    } catch (error) {
      if (error.code === 'ESRCH') return null
      throw error
    }
    return run
  } catch (error) {
    // 启动器正常退出时会删除记录，允许竞争中的读取返回空。
    if (error.code === 'ENOENT') return null
    throw error
  }
}

/** 同时检查 Host 和 DevTools；Host 暂停或请求超时也不能被当成已经退出。 */
async function sandboxRunning(s) {
  return Boolean(launcher(s.home)) || !(await isFree(s.port)) || !(await isFree(s.port + 10000))
}

/** 仅向指定工作树的启动器发送本次运行的停止请求；旧版独立进程交由其所有者停止。 */
async function stopWorktree(worktree) {
  for (const s of listSandboxes(tasks)) {
    if (resolve(s.worktree) !== worktree) continue
    const run = launcher(s.home)
    if (run) {
      // 独占创建，拒绝沿符号链接写入；已登记的同一次停止请求可直接重试。
      const request = stopFile(s.home)
      try {
        writeFileSync(request, run.id, { flag: 'wx' })
      } catch (error) {
        if (error.code !== 'EEXIST' || !lstatSync(request, { throwIfNoEntry: false })?.isFile() || readFileSync(request, 'utf8') !== run.id) throw error
      }
      const deadline = Date.now() + 20_000
      while ((await sandboxRunning(s)) && Date.now() < deadline) await delay(250)
    }
    if (await sandboxRunning(s)) throw new Error(`Sandbox ${s.name} is still running. Stop it and retry.`)
  }
}

/** 删除沙盒时容忍 Finder 写入元数据；若只删了一部分，则恢复归属供下次重试。 */
function removeSandbox(s) {
  try {
    rmSync(s.home, { recursive: true, maxRetries: 5, retryDelay: 120 })
  } catch (error) {
    const record = join(s.home, 'sandbox.json')
    if (lstatSync(s.home, { throwIfNoEntry: false })?.isDirectory() && !existsSync(record)) {
      publishRecord(record, { worktree: s.worktree, port: s.port })
    }
    throw error
  }
}

/** 列出新旧沙盒，或只清理已退出且没有工作树的沙盒；定向收尾失败时返回非零状态。 */
async function listAndPrune() {
  const worktree = flags.worktree && resolve(flags.worktree)
  for (const s of listSandboxes(tasks)) {
    if (worktree && resolve(s.worktree) !== worktree) continue
    const running = await sandboxRunning(s)
    const gone = !existsSync(s.worktree)
    if (flags.list) {
      console.log(`${s.name.padEnd(28)} ${String(s.port).padEnd(6)} ${(running ? 'running' : 'stopped').padEnd(8)} ${s.worktree}${gone ? ' (gone)' : ''}`)
    }
    if (!flags.prune || (running || !gone)) {
      if (flags.prune && worktree) throw new Error(`Kept sandbox ${s.name}: the sandbox is running or its worktree still exists.`)
      continue
    }
    try {
      const account = await deleteTestAccount(s.name, taskRepo).catch(notDeleted('its Clerk test account'))
      const simulator = await deleteSimulators(s.name).catch(notDeleted('its simulator'))
      removeSandbox(s)
      const extras = [account && 'its Clerk test account', simulator && `its simulator "${sandboxSimulator(s.name)}"`].filter(Boolean)
      console.log(`Deleted the sandbox ${s.name} (${s.home})${extras.map((e) => ` and ${e}`).join('')}`)
      if (!account && !secretKey(taskRepo)) console.log(`  Without CODYNC_CLERK_SECRET_KEY its Clerk test account could not be checked.`)
    } catch (e) {
      // 记录保留给下次重试；定向收尾据此保留任务分支。
      if (worktree) throw e
      console.error(`Kept the sandbox ${s.name}: ${e.message}. Fix that, then run --prune again.`)
      process.exitCode = 1
    }
  }
}

/** 准备 Electron 启动所需的开发配置和平台二进制。 */
function prepareApp() {
  run(process.execPath, [join(desktop, 'tools/account-config.mjs'), 'dev'])
  // 新工作树 npm ci 后可能还缺 Electron 的平台二进制。
  if (!existsSync(join(desktop, 'node_modules/electron/path.txt'))) {
    if (flags['visual-driver']) fail('Install the worktree’s desktop and Electron development dependencies first.')
    run(process.execPath, [join(desktop, 'node_modules/electron/install.js')])
  }
}

/** 登记沙盒归属和启动器，任务收尾期间拒绝重新启动。 */
async function sandbox() {
  const { name, home, record, recordFile } = sandboxLocation(root, flags.name, tasks)
  const task = managedTask(tasks, root)
  const finishing = task && join(tasks, task, '.finishing')
  if (finishing && existsSync(finishing)) fail(`Task ${task} is being cleaned up.`)
  if (flags['visual-driver'] && (!task || home !== join(tasks, task, 'sandbox', name))) {
    fail('A managed visual sandbox needs its own task data directory.')
  }
  if (record && resolve(record.worktree) !== root) fail(`The sandbox ${name} belongs to ${record.worktree}. Pick another one: npm run dev -- --name <name>`)
  if (listSandboxes(tasks).some((s) => s.name === name && s.home !== home)) fail(`Sandbox name ${name} is already registered elsewhere.`)
  mkdirSync(home, { recursive: true })
  const port = record?.port ?? (await registerPort(recordFile))
  if (!(await isFree(port))) {
    fail(`Port ${port} of the sandbox ${name} is in use: stop the other run or choose another --name.`)
  }
  if (finishing && existsSync(finishing)) fail(`Task ${task} is being cleaned up.`)
  const cdp = flags.cdp || flags.background ? port + 10000 : null
  if (cdp && !(await isFree(cdp))) fail(`DevTools port ${cdp} of sandbox ${name} is in use.`)
  const id = flags['visual-driver'] ? visualLaunchId : randomUUID()
  try {
    publishRecord(runFile(home), { id, pid: process.pid })
  } catch (error) {
    if (error.code !== 'EEXIST') throw error
    fail(`Sandbox ${name} has a launcher record at ${runFile(home)}. If its process has exited, remove that record and retry.`)
  }
  // 只有本次启动释放自己的登记记录。
  const clearRun = () => {
    rmSync(stopFile(home), { force: true })
    rmSync(runFile(home), { force: true })
  }
  process.on('exit', clearRun)
  if (finishing && existsSync(finishing)) fail(`Task ${task} is being cleaned up.`)
  prepareApp()
  const visual = flags['visual-driver'] ? await import('./visual-driver.mjs') : null
  const host = buildHost()
  const log = join(home, 'host.log')
  // CODYNC_VAULT: the credential key goes with the sandbox folder, so Keychain neither keeps it nor asks about it.
  const hostEnv = { ...childEnv(), CODYNC_HOME: home, CODYNC_VAULT: 'folder', ...(flags.cloud ? {} : { CODYNC_CLOUD: 'off' }) }
  if (visual) {
    // 被验收的 Host 只从本次专用配置目录读取代理登录和项目设置。
    const agentHome = join(home, 'agent-home')
    mkdirSync(agentHome, { mode: 0o700, recursive: true })
    Object.assign(hostEnv, { HOME: agentHome, XDG_CONFIG_HOME: join(agentHome, '.config'), CODYNC_AGENT_CHECKS: 'off' })
  }
  const out = openSync(log, 'a')
  const bind = flags.background ? ['--bind', '127.0.0.1'] : []
  const hostProcess = spawn(host, ['serve', '--port', String(port), ...bind], { env: hostEnv, stdio: ['ignore', out, out] })
  closeSync(out)
  hostProcess.on('error', (e) => fail(`Couldn't start ${host}: ${e.message}`))
  let app = null
  let stopping = false
  // 停止请求可来自信号、应用退出或任务收尾，统一回收本次启动的 Host 和 Electron。
  const stop = (code) => {
    if (stopping) return
    stopping = true
    clearInterval(stopRequests)
    process.exitCode = code
    if (!visual) {
      hostProcess.kill()
      app?.stop()
      return
    }
    // Host 通道断开时启动器仍持有同一个进程组。允许正常退出，然后清理剩余进程。
    process.stdin.destroy()
    signalAppGroup(process.pid, 'SIGTERM')
    // 启动器也在自己的组里，先撤回登记，再终止仍未退出的进程。
    setTimeout(() => {
      clearRun()
      signalAppGroup(process.pid, 'SIGKILL')
    }, 1200)
  }
  // 请求绑定本次启动的随机标识，旧请求或复用的 PID 不会停止其他进程。
  const stopRequests = setInterval(() => {
    try {
      if (readFileSync(stopFile(home), 'utf8') === id) stop(0)
    } catch (error) {
      if (error.code !== 'ENOENT') console.error(`Cannot read stop request: ${error.message}`)
    }
  }, 250)
  hostProcess.on('exit', (code) => {
    if (stopping) return
    console.error(`The sandbox host stopped (exit ${code}). See ${log}`)
    stop(1)
  })
  for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) process.on(signal, () => stop(130))
  if (flags['visual-driver']) {
    // Host 重启或退出导致管道关闭时，即使应用还在启动也要回收本次子进程。
    process.stdin.once('end', () => stop(0))
    // 父进程可能在最后一条回复之前退出；断管也要走同一清理。
    process.stdout.on('error', () => stop(1))
    process.stdin.resume()
  }
  for (let tries = 0; !(await answers(port)); tries++) {
    if (stopping) return
    if (tries === 60) {
      console.error(`The sandbox host didn't answer within 30 seconds. See ${log}`)
      return stop(1)
    }
    await delay(500)
  }

  const command = `CODYNC_HOME="${home}" "${host}"`
  console.log(`\nCodync Dev (${name}): a sandbox on port ${port}, data in ${home}${flags.cloud ? '' : ', dev cloud off'}`)
  console.log(`  pair a phone or simulator  ${command} pair --port ${port}`)
  if (process.platform === 'darwin') console.log(`  its iPhone simulator       ${simulatorHint(name)}`)
  console.log(`  terminal UI                ${command} tui --port ${port}`)
  if (cdp) console.log(`  DevTools protocol          127.0.0.1:${cdp}`)
  console.log('')
  const appEnv = {
    ...childEnv(), CODYNC_HOME: home, CODYNC_PORT: String(port),
    ...(cdp ? { CODYNC_REMOTE_DEBUG: String(cdp) } : {}),
    CODYNC_SANDBOX_BACKGROUND: flags.background ? '1' : '',
    CODYNC_DEV_ONBOARDING: flags.onboarding ? 'reset' : 'skip',
  }
  // The app trades the token only while it has no active session, so a signed-out or expired sandbox signs in again.
  const account = await mintTicket(name).catch((e) => console.error(`Test account skipped: ${e.message}`))
  if (stopping) return
  if (account) {
    appEnv.CODYNC_DEV_SIGN_IN_TICKET = account.token
    console.log(`  test account               ${account.email}`)
    // 主检出需要显式名称，其他工作树的默认沙盒可直接被手机登录工具定位。
    const phoneName = flags.name ?? (statSync(join(root, '.git')).isDirectory() ? name : undefined)
    console.log(`  sign a phone into it       npm run phone-account -- --ios <simulator udid> | --android <adb serial>${phoneName ? ` --name "${phoneName}"` : ''}\n`)
  }
  app = startApp(appEnv)
  app.child.on('exit', (code) => stop(code ?? 0))
  app.child.on('error', (e) => {
    console.error(`Couldn't start electron-vite: ${e.message}`)
    stop(1)
  })
  if (visual) {
    // 驱动握手或运行异常时关闭所属沙箱。
    await visual.serveVisual(cdp).then(() => stop(0), (error) => {
      console.error(error.message)
      stop(1)
    })
  }
}

if (flags['stop-worktree']) {
  await stopWorktree(resolve(flags['stop-worktree']))
} else if (flags.list || flags.prune) {
  await listAndPrune()
} else {
  if (flags.shared && (flags.sandbox || flags.name)) fail('--shared runs the default Codync Dev: leave out --sandbox and --name.')
  const mainCheckout = statSync(join(root, '.git')).isDirectory()
  const isolated = flags.sandbox || flags.name || (!mainCheckout && !flags.shared)
  if (flags['visual-driver'] && (!flags.background || !managedTask(tasks, root) ||
    !/^[0-9a-f-]{36}$/.test(visualLaunchId ?? ''))) {
    fail('--visual-driver requires a managed worktree and --background.')
  }
  // 后台模式只在验证过的 macOS 源码沙箱使用，云通知和共享数据不参与验收。
  if (flags.background && (!isolated || flags.cloud || process.platform !== 'darwin')) {
    fail('--background requires an isolated macOS sandbox without --cloud.')
  }
  if (isolated) {
    await sandbox()
  } else {
    prepareApp()
    const { child, stop } = startApp()
    for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) process.on(signal, stop)
    child.on('error', (e) => fail(`Couldn't start electron-vite: ${e.message}`))
    child.on('exit', (code) => {
      stop()
      process.exitCode = code ?? 1
    })
  }
}
