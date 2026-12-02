import { backgroundSandbox, buildConfig, identity } from './environment'
import { registerAppearance } from './appearance'
import { execFileSync } from 'node:child_process'
import { hostname } from 'node:os'
import { join } from 'node:path'
import { app, autoUpdater, BrowserWindow, clipboard, dialog, ipcMain, Menu, nativeTheme, screen, session, shell, type IpcMainInvokeEvent, type OpenDialogOptions } from 'electron'
import type { HostSnapshot, WindowCommand } from '../shared/ipc'
import { devPort, HostController } from './host-controller'
import { registerFileSaves } from './file-saves'
import { registerFileLinks } from './file-links'
import { keepArtifactsInFrame, registerArtifacts, registerArtifactScheme } from './artifacts'
import { registerHostProxy } from './host-proxy'
import { DevServerPreviews } from './dev-server-previews'
import { readClipboardFiles, readFiles } from './files'
import { Tray } from './tray'
import { applyDockVisibility, setShowInDock, showInDock } from './dock'
import { AccountService } from './account'
import { chatWindowPosition } from './chat-window-drag'
import { Updates, yieldsToInstall } from './updates'
import { handleURL, registerAuthIPC, registerSchemes, urlFromArgv } from './auth'
import { registerSpeech } from './speech'
import { VoiceShortcutKeys } from './voice-shortcut'
import { registerScreenIPC, reopenScreenRecordingSettings } from './screen'
import { computerPermissionSettings } from '../shared/computer-access'
import { registerCloud } from './cloud'
import { registerSSH } from './ssh'
import { registerSSHConfig } from './ssh-config'
import { QuitLifecycle } from './quit-lifecycle'
import { Island } from './island'
import { registerErrorReports } from './error-reports'
import { registerRendererRecovery } from './renderer-recovery'
import { reportHostSetupFailure } from './analytics'
import { launchAtLogin, openedAtLogin, setLaunchAtLogin, updateLoginItem } from './login-item'

/** macOS's user-facing computer name, else the host name. */
function computerName() {
  if (process.platform === 'darwin') {
    try {
      return execFileSync('/usr/sbin/scutil', ['--get', 'ComputerName'], { encoding: 'utf8' }).trim()
    } catch {}
  }
  return hostname()
}

// UI checks drive the renderer over the DevTools protocol (development builds only).
if (!app.isPackaged && process.env.CODYNC_REMOTE_DEBUG) {
  app.commandLine.appendSwitch('remote-debugging-port', process.env.CODYNC_REMOTE_DEBUG)
  // As Playwright does for the Chromium it launches. Reloading the dev server's unbundled modules holds about 750 MB of
  // shared memory until a garbage collection; past a Linux VM's /dev/shm (half its memory) requests fail and the window stays blank.
  app.commandLine.appendSwitch('disable-dev-shm-usage')
}

const host = new HostController()
registerErrorReports(host)
registerRendererRecovery(host)
host.on('setupFailed', reportHostSetupFailure)
const account = new AccountService()
const updates = new Updates(host)
let chat: BrowserWindow | null = null
let pairing: BrowserWindow | null = null
const quitLifecycle = new QuitLifecycle(app, autoUpdater)
const isMac = process.platform === 'darwin'
// macOS 27.2 的自绘标题栏原生拖动可能失效，保留普通系统版本的拖动路径。
const [macMajor, macMinor] = isMac ? process.getSystemVersion().split('.').map(Number) : []
const manualWindowDrag = macMajor === 27 && (macMinor ?? 0) >= 2

/** 本机验收包直接进入会话，避免首次启动打开账号或权限引导。 */
function rendererURL(page: string) {
  const preview = buildConfig.localPreview || (!app.isPackaged && process.env.CODYNC_LOCAL_PREVIEW === '1')
  const query = `?window=${page}${preview ? '&localPreview=1' : ''}`
  return process.env.ELECTRON_RENDERER_URL
    ? `${process.env.ELECTRON_RENDERER_URL}/${query}`
    : `file://${join(__dirname, '../renderer/index.html')}${query}`
}

const background = () => (nativeTheme.shouldUseDarkColors ? '#0A0A0A' : '#FFFFFF')

function snapshot(): HostSnapshot {
  return { state: host.state, local: host.local, dev: devPort !== null, logPath: host.logPath }
}

/**
 * 显示聊天窗。后台验收所有显示路径都保留当前前台应用，普通用户入口仍可聚焦。
 */
function showChat(window: BrowserWindow, initial = false) {
  if (backgroundSandbox || (initial && process.env.CODYNC_SHOW_INACTIVE)) {
    window.showInactive()
    return
  }
  window.show()
  if (!initial) window.focus()
}

/** 创建或重新显示保留会话状态的聊天窗。 */
function openChat() {
  if (chat) {
    // Shown again after being hidden (closed to the background): the launch itself is `app_opened`.
    if (!chat.isVisible() && !chat.webContents.isLoading()) chat.webContents.send('app:command', { kind: 'windowOpened' } satisfies WindowCommand)
    showChat(chat)
    return chat
  }
  const window = new BrowserWindow({
    width: 1100,
    height: 760,
    minWidth: 760,
    minHeight: 500,
    title: app.getName(),
    show: false,
    backgroundColor: background(),
    titleBarStyle: isMac ? 'hidden' : 'default',
    // 保持页面绘制与 Playwright 截图能力，同时让真实指针和键盘留在用户应用。
    ...(backgroundSandbox ? { focusable: false, opacity: 0, skipTaskbar: true } : {}),
    webPreferences: {
      preload: join(__dirname, '../preload/index.js'), sandbox: true, contextIsolation: true,
      backgroundThrottling: !backgroundSandbox,
    },
  })
  chat = window
  if (backgroundSandbox) window.setIgnoreMouseEvents(true)
  // 首次绘制也与重新显示和第二实例共用同一套聚焦规则。
  window.once('ready-to-show', () => showChat(window, true))
  // Closing hides: the window keeps the stores (and the menu bar's data) alive.
  chat.on('close', (e) => quitLifecycle.closeToBackground(e, () => chat?.hide()))
  chat.on('closed', () => (chat = null))
  keepArtifactsInFrame(chat.webContents)
  void chat.loadURL(rendererURL('chat'))
  return chat
}

function openPairing() {
  if (pairing) {
    pairing.webContents.send('app:command', { kind: 'reviewApprovals' } satisfies WindowCommand)
    pairing.show()
    pairing.focus()
    return
  }
  pairing = new BrowserWindow({
    width: 340,
    height: 420,
    useContentSize: true,
    resizable: false,
    title: 'Pair iPhone',
    backgroundColor: background(),
    webPreferences: { preload: join(__dirname, '../preload/index.js'), sandbox: true, contextIsolation: true },
  })
  pairing.on('closed', () => (pairing = null))
  void pairing.loadURL(rendererURL('pairing'))
}

/** 转发窗口命令，后台验收时保留当前前台应用。 */
export function send(command: WindowCommand, show = true) {
  const window = show ? openChat() : chat
  if (show && isMac && !backgroundSandbox) app.focus({ steal: true })
  window?.webContents.send('app:command', command)
}

function menu() {
  const template: Electron.MenuItemConstructorOptions[] = [
    ...(isMac ? [{ role: 'appMenu' as const }] : []),
    { role: 'fileMenu' },
    { role: 'editMenu' },
    {
      label: 'View',
      submenu: [
        { label: 'Bigger', accelerator: 'CmdOrCtrl+=', click: () => send({ kind: 'stepTextSize', up: true }, false) },
        { label: 'Smaller', accelerator: 'CmdOrCtrl+-', click: () => send({ kind: 'stepTextSize', up: false }, false) },
        { label: 'Actual Size', accelerator: 'CmdOrCtrl+0', click: () => send({ kind: 'stepTextSize', up: null }, false) },
        { type: 'separator' },
        { label: 'New Bot', accelerator: 'CmdOrCtrl+N', click: () => send({ kind: 'newBot' }) },
        { label: 'Search Bots', accelerator: 'CmdOrCtrl+F', click: () => send({ kind: 'search' }) },
        { label: 'Toggle Sidebar', accelerator: 'Ctrl+CmdOrCtrl+S', click: () => send({ kind: 'toggleSidebar' }, false) },
        { label: 'Conversation Details', accelerator: 'Alt+CmdOrCtrl+I', click: () => send({ kind: 'toggleDetails' }, false) },
        { label: 'Refresh', accelerator: 'CmdOrCtrl+R', click: () => send({ kind: 'refresh' }, false) },
        { type: 'separator' },
        // The dev page reload sits on ⇧⌘R, leaving ⌘R to Refresh.
        ...(app.isPackaged ? [] : [{ role: 'toggleDevTools' as const }, { role: 'forceReload' as const }]),
        { role: 'togglefullscreen' },
      ],
    },
    { role: 'windowMenu' },
  ]
  Menu.setApplicationMenu(Menu.buildFromTemplate(template))
}

/** 注册主进程消息，其中聊天窗移动只允许当前聊天窗发起。 */
function registerIPC(tray: Tray | null) {
  registerHostProxy()
  // 只有当前聊天窗口的主框架能请求兼容移动，实际位置始终按系统指针计算。
  ipcMain.on('app:manualWindowDrag', (event) => (event.returnValue = manualWindowDrag))
  // 外部文件预览、配对窗口和全屏窗口不参与标题栏兼容移动。
  ipcMain.on('app:moveChatWindow', (event, offsetX: unknown, offsetY: unknown) => {
    if (!manualWindowDrag || !chat || event.sender !== chat.webContents ||
      event.senderFrame !== chat.webContents.mainFrame || chat.isFullScreen() || chat.isMaximized()) return
    if (typeof offsetX !== 'number' || typeof offsetY !== 'number' ||
      !Number.isFinite(offsetX) || !Number.isFinite(offsetY) ||
      offsetX < 0 || offsetX > chat.getBounds().width || offsetY < 0 || offsetY > 64) return
    const { x, y } = chatWindowPosition(screen.getCursorScreenPoint(), offsetX, offsetY)
    chat.setPosition(x, y)
  })
  ipcMain.on('app:hostPort', (e) => (e.returnValue = identity.port))
  ipcMain.on('app:name', (e) => (e.returnValue = app.getName()))
  ipcMain.on('app:scheme', (e) => (e.returnValue = identity.scheme))
  // 文件面板、系统剪贴板和外部程序关联属于前台应用。
  registerFileSaves(() => backgroundSandbox ? null : chat)
  // 聊天文件操作只接收本机 host 的会话。
  registerFileLinks(() => backgroundSandbox ? null : chat, () => host.local?.computerId)
  registerArtifacts()
  ipcMain.on('app:version', (e) => (e.returnValue = app.getVersion()))
  // 显示打包时写入的提交号，避免读取正在运行机器上的仓库。
  ipcMain.on('app:buildCommit', (e) => (e.returnValue = buildConfig.buildCommit ?? null))
  ipcMain.on('app:computerName', (e) => (e.returnValue = computerName()))
  ipcMain.on('app:openedAtLogin', (e) => (e.returnValue = openedAtLogin()))
  // `reset` is answered once per start, so a reload or another window doesn't bring the welcome flow back mid-session.
  let onboardingReset = false
  ipcMain.on('app:devOnboarding', (e) => {
    const mode = process.env.CODYNC_DEV_ONBOARDING
    const dev = !app.isPackaged && identity.environment === 'dev'
    e.returnValue = dev && mode === 'skip' ? 'skip' : dev && mode === 'reset' && !onboardingReset ? ((onboardingReset = true), 'reset') : null
  })
  ipcMain.on('app:debugOpen', (e) => (e.returnValue = app.isPackaged ? null : (process.env.CODYNC_DEBUG_OPEN ?? null)))
  ipcMain.handle('host:snapshot', () => snapshot())
  ipcMain.on('host:install', () => void host.install())
  ipcMain.on('host:restart', () => host.restart())
  ipcMain.on('app:openExternal', (_e, url: string) => {
    // 原生浏览器和系统设置会离开后台验收窗口。
    if (!backgroundSandbox && /^(https?|mailto|x-apple\.systempreferences):/.test(url)) void shell.openExternal(url)
  })
  // 仅允许重新加载录屏权限页，其他设置链接沿用普通导航。
  ipcMain.on('app:openSettings', (_e, url: string, reload?: boolean) => {
    if (backgroundSandbox || typeof url !== 'string' || !url.startsWith('x-apple.systempreferences:')) return
    const opening = isMac && reload === true && url === computerPermissionSettings.capture
      ? reopenScreenRecordingSettings()
      : shell.openExternal(url)
    // 系统拒绝打开链接时保留错误，避免未处理的 IPC 异常。
    void opening.catch((error) => console.warn('Could not open System Settings', error))
  })
  // 保留用户其它应用中的系统剪贴板。
  ipcMain.on('app:copy', (_e, text: string) => {
    if (!backgroundSandbox) clipboard.writeText(text)
  })
  ipcMain.handle('app:pickFiles', async (e) => {
    const result = await openDialog(e, { properties: ['openFile', 'multiSelections'] })
    return result.canceled ? [] : readFiles(result.filePaths)
  })
  ipcMain.handle('app:pickExport', async (e) => {
    const result = await openDialog(e, { defaultPath: app.getPath('downloads'), properties: ['openFile'], filters: [{ name: 'Bot export', extensions: ['zip'] }] })
    return result.canceled ? null : (result.filePaths[0] ?? null)
  })
  ipcMain.handle('app:clipboardFiles', () => backgroundSandbox ? [] : readClipboardFiles())
  // 沙箱仍汇总会话状态，但后台验收不创建系统托盘及其操作入口。
  ipcMain.on('app:traySummary', (_e, summary) => tray?.update(summary))
  // 账号提示和会话剪贴板等入口都遵守后台模式的聚焦规则。
  ipcMain.on('app:showWindow', () => {
    openChat()
    if (isMac && !backgroundSandbox) app.focus({ steal: true })
  })
  ipcMain.handle('app:showInDock', () => showInDock())
  // 后台沙箱没有托盘，更新普通实例时才刷新菜单。
  ipcMain.handle('app:setShowInDock', (_e, on: boolean) => {
    const visible = setShowInDock(on)
    tray?.hostChanged()
    return visible
  })
  ipcMain.handle('app:launchAtLogin', () => launchAtLogin())
  ipcMain.handle('app:setLaunchAtLogin', (_e, on: boolean) => setLaunchAtLogin(on))
  ipcMain.handle('app:resetAllData', async () => {
    // Tell paired devices first: connected ones see "No access" at once, and the account drops
    // this computer instead of keeping an unreachable older copy of it.
    await host.call('unclaim', {}, 30_000).catch(() => {})
    const devices = await host.call<{ devices: { key: string }[] }>('devices').catch(() => ({ devices: [] }))
    for (const device of devices.devices) await host.call('revokeDevice', { key: device.key }).catch(() => {})
    await account.signOutAll()
    if (!(await host.uninstall())) throw new Error('The host could not be safely uninstalled. Data was preserved.')
    const { rm } = await import('node:fs/promises')
    const { dataDir } = await import('./host-controller')
    await rm(dataDir, { recursive: true, force: true })
    await rm(app.getPath('userData'), { recursive: true, force: true })
    app.relaunch()
    quitLifecycle.beginQuit()
    app.exit(0)
  })
}

/**
 * 让请求窗口拥有系统文件面板。后台沙箱将原生文件选取视为取消。
 */
function openDialog(e: IpcMainInvokeEvent, options: OpenDialogOptions) {
  if (backgroundSandbox) return Promise.resolve({ canceled: true, filePaths: [] })
  const window = BrowserWindow.fromWebContents(e.sender)
  return window ? dialog.showOpenDialog(window, options) : dialog.showOpenDialog(options)
}

if (yieldsToInstall()) {
  app.exit(0)
} else if (!app.requestSingleInstanceLock()) {
  if (!app.isPackaged) console.error(`${app.getName()} is already running. Quit it first, or run another copy beside it: npm run dev -- --name <name>`)
  app.quit()
} else {
  // 隔离运行不注册系统回调，保留正在使用的 Dev 应用的回调归属。
  if (!backgroundSandbox && !buildConfig.localPreview) registerSchemes()
  registerArtifactScheme()
  // 后台窗口允许重复启动后重新显示，系统 URL 只交给普通实例。
  app.on('second-instance', (_e, argv) => {
    const url = backgroundSandbox ? undefined : urlFromArgv(argv)
    if (url) handleURL(url)
    else openChat()
  })
  app.on('activate', () => openChat())
  app.on('window-all-closed', () => {
    // A menu bar app: it keeps running with no window.
  })
  // 初始化窗口和它使用的桥接；后台模式跳过系统级交互入口。
  void app.whenReady().then(() => {
    registerAppearance()
    // Packaged builds take the icon from the bundle (resources/AppIcon.icon); a development run
    // would otherwise show Electron's.
    if (isMac && !app.isPackaged) app.dock?.setIcon(join(__dirname, '../../resources/icon.png'))
    if (!backgroundSandbox) {
      applyDockVisibility()
      updateLoginItem()
    }
    const island = new Island({
      url: rendererURL('island'), preload: join(__dirname, '../preload/index.js'), send, openApp: openChat,
      // 岛状态变化仅在当前实例实际拥有菜单栏图标时刷新菜单。
      changed: () => tray?.hostChanged(),
    })
    const tray = backgroundSandbox ? null : new Tray({ openChat, openPairing, send, host, updates, island })
    updates.on('change', () => tray?.hostChanged())
    updates.on('upToDate', () => send({ kind: 'upToDate' }))
    registerIPC(tray)
    // 本机桌面执行器和用于验收自己的源码沙箱分开，后者只提供受限测试界面。
    if (!backgroundSandbox) new DevServerPreviews(host, () => chat).register()
    island.register()
    // Voice input goes to the island while it's on, else to the chat window's composer.
    new VoiceShortcutKeys((key) => (island.enabled ? island.voiceKey(key) : send({ kind: 'voiceKey', key }, key === 'double'))).register()
    registerAuthIPC()
    registerSpeech()
    registerScreenIPC()
    registerCloud(account)
    registerSSH(() => BrowserWindow.getAllWindows())
    registerSSHConfig()
    // 声音和系统剪贴板属于前台应用；普通实例仍允许通话和复制内容。
    session.defaultSession.setPermissionRequestHandler((_wc, permission, done) => {
      done(!backgroundSandbox && (permission === 'media' || permission === 'clipboard-sanitized-write'))
    })
    if (backgroundSandbox) session.defaultSession.setPermissionCheckHandler(() => false)
    account.register(() => BrowserWindow.getAllWindows())
    updates.register(() => BrowserWindow.getAllWindows())
    menu()
    host.on('change', () => {
      const s = snapshot()
      for (const w of BrowserWindow.getAllWindows()) w.webContents.send('host:change', s)
      tray?.hostChanged()
    })
    nativeTheme.on('updated', () => {
      // Only the opaque windows: a color on the transparent notch island paints its whole panel.
      for (const w of [chat, pairing]) w?.setBackgroundColor(background())
    })
    host.start()
    openChat()
  })
}
