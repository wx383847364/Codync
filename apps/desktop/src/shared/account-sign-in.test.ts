import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import path from 'node:path'
import { test } from 'node:test'
import { AuthenticationEnded, BrowserAuthentication } from '../main/browser-authentication.ts'
import { loadMainModule } from './test-support/main-module.ts'

const opened: string[] = []
const revoked: string[] = []
const dropped: string[] = []
const retries: (() => void)[] = []
let savedToken: string | null = null
const platform = { open: async (url: string) => { opened.push(url) } }
const browser = new BrowserAuthentication((url) => platform.open(url))
const handleURL = (url: string) => browser.handleURL(url)
const { AccountService } = loadMainModule<typeof import('../main/account.ts')>('account', {
  'node:events': { EventEmitter },
  'node:fs': { promises: {
    // 在内存模拟本机凭据文件，便于检查临时登录是否覆盖旧会话。
    readFile: async () => {
      if (savedToken === null) throw new Error('No saved token')
      return Buffer.from(savedToken)
    },
    // 活跃会话建立后的凭据轮转应最终写入同一个文件。
    writeFile: async (_path: string, token: Buffer) => { savedToken = token.toString('utf8') },
    // 文件本就不存在时清理仍然成功。
    rm: async () => { savedToken = null },
    // 内存测试无需创建真实的账号目录。
    mkdir: async () => {},
  } },
  'node:path': path,
  electron: {
    // 固定版本和内存文件对应的虚拟路径。
    app: { getVersion: () => '2.33.1', getPath: () => '/test' }, ipcMain: {},
    // 测试验证文件何时写入，由系统 Keychain 负责的加密在此省略。
    safeStorage: { isEncryptionAvailable: () => false },
  },
  './auth': { authenticate: browser.authenticate.bind(browser), AuthenticationEnded },
  './cloud': {
    revokeThisDevice: async (_base: string, token: string, userId: string) => { revoked.push(`${userId} ${token}`) },
    dropDeviceKey: async (userId: string) => { dropped.push(userId) },
  },
  './environment': {
    identity: { appId: 'test.codync', scheme: 'codync', environment: 'dev' },
    buildConfig: { clerkPublishableKey: `pk_test_${Buffer.from('clerk.example.test$').toString('base64')}`, cloudURL: 'https://cloud.example.test' },
  },
}, {
  URL, URLSearchParams, Buffer, process: { env: {}, platform: 'win32' }, fetch: (...args: Parameters<typeof fetch>) => globalThis.fetch(...args),
  setTimeout: (retry: () => void) => { retries.push(retry) },
})
const until = async (check: () => boolean) => {
  for (let i = 0; i < 50 && !check(); i++) await new Promise<void>((done) => setImmediate(done))
  assert.ok(check())
}
const response = (value: unknown, status = 200) => new Response(JSON.stringify(value), { status })

test('closing the external browser leaves the app usable; retry and a stale nonce do not consume the current sign-in', async () => {
  opened.length = 0
  const account = new AccountService()
  const user = () => account.state.user
  let creates = 0
  const verified: string[] = []
  globalThis.fetch = async (input) => {
    const url = new URL(String(input))
    if (url.pathname.endsWith('/prepare_first_factor')) return response({ response: { id: `login-${creates}`, first_factor_verification: { external_verification_redirect_url: `https://browser.example.test/${creates}` } } })
    if (url.pathname.endsWith('/sign_ins')) return response({ response: { id: `login-${++creates}` } })
    if (url.pathname.includes('/sign_ins/')) {
      verified.push(url.pathname)
      if (url.searchParams.get('rotating_token_nonce') === 'incomplete') return response({ response: { id: `login-${creates}`, status: 'needs_identifier' }, client: { last_active_session_id: 'wrong-session', sessions: [{ id: 'wrong-session', status: 'active', user: { id: 'wrong-user' } }] } })
      if (url.searchParams.get('rotating_token_nonce') === 'stale') return response({ errors: [{ code: 'signed_out', message: 'Signed out' }] }, 401)
      return response({ response: { id: `login-${creates}`, status: 'complete' } })
    }
    return response({ response: { last_active_session_id: 'session', sessions: [{ id: 'session', status: 'active', user: { id: 'user' } }] } })
  }
  const first = account.signIn('apple')
  await until(() => opened.length === 1)
  assert.equal(account.state.busy, false)
  assert.equal(account.state.error, null)
  const second = account.signIn('google')
  await until(() => opened.length === 2)
  assert.equal(await first, 'cancelled')
  handleURL('test.codync://callback?rotating_token_nonce=stale')
  await until(() => verified.length === 1 && !account.state.busy)
  assert.equal(user(), null)
  assert.equal(account.state.error, null)
  handleURL('test.codync://callback?rotating_token_nonce=incomplete')
  await until(() => verified.length === 2 && !account.state.busy)
  assert.equal(user(), null)
  handleURL('test.codync://callback?rotating_token_nonce=current')
  assert.equal(await second, null)
  assert.equal(user()?.userId, 'user')
  assert.equal(account.state.busy, false)
  assert.deepEqual(verified, Array(3).fill('/v1/client/sign_ins/login-2'))
})

test('browser launch and callback network failures reset loading and allow a retry', async () => {
  const account = new AccountService()
  globalThis.fetch = async (input) => {
    const url = new URL(String(input))
    if (url.pathname.endsWith('/sign_ins')) return response({ response: { id: 'login' } })
    if (url.pathname.endsWith('/prepare_first_factor')) return response({ response: { id: 'login', first_factor_verification: { external_verification_redirect_url: 'https://browser.example.test' } } })
    throw new Error('Network unavailable')
  }
  platform.open = async () => { throw new Error('No browser') }
  assert.equal(await account.signIn('google'), 'error')
  assert.equal(account.state.busy, false)
  platform.open = async (url) => { opened.push(url) }
  opened.length = 0
  const retry = account.signIn('apple')
  await until(() => opened.length === 1)
  handleURL('test.codync://callback?rotating_token_nonce=current')
  assert.equal(await retry, 'error')
  assert.equal(account.state.busy, false)
  assert.match(account.state.error ?? '', /Couldn't sign in/)
})

test('deleting the account removes the user in Clerk; a failure changes nothing', async () => {
  const account = new AccountService()
  let deleted = false
  let reachable = false
  globalThis.fetch = async (input, init) => {
    const url = new URL(String(input))
    if (url.pathname === '/v1/me' && init?.method === 'DELETE') {
      if (!reachable) throw new Error('Network unavailable')
      deleted = true
      return response({ response: { deleted: true }, client: { sessions: [] } })
    }
    return response({ response: deleted ? { sessions: [] } : { last_active_session_id: 'session', sessions: [{ id: 'session', status: 'active', user: { id: 'user' } }] } })
  }
  await (account as unknown as { refreshClient(): Promise<void> }).refreshClient()
  assert.equal(account.state.user?.userId, 'user')
  assert.equal(await account.deleteAccount(), false)
  assert.equal(account.state.user?.userId, 'user', 'still signed in')
  assert.equal(account.state.busy, false)
  assert.deepEqual(dropped, [])
  reachable = true
  assert.equal(await account.deleteAccount(), true)
  assert.equal(account.state.user, null)
  assert.equal(account.state.busy, false)
  assert.deepEqual(dropped, ['user'], "this install's key for the account goes")
  assert.deepEqual(revoked, [], "Clerk's user.deleted revokes it in the cloud")
})

type AccountRestoreHarness = { deviceToken: string | null; restore(): Promise<void>; state: InstanceType<typeof AccountService>['state'] }

const activeUser = { last_active_session_id: 'session', sessions: [{ id: 'session', status: 'active', user: { id: 'user' } }] }

test('signing out hands the key back only once Clerk signed out, on the token taken before', async () => {
  revoked.length = 0
  dropped.length = 0
  const account = new AccountService()
  let signedIn = true
  let reachable = false
  globalThis.fetch = async (input) => {
    const url = new URL(String(input))
    if (url.pathname === '/v1/client/sessions/session/tokens') return signedIn ? response({ jwt: 'jwt' }) : response({}, 404)
    if (url.pathname === '/v1/client/sessions/session/remove') {
      if (!reachable) throw new Error('Network unavailable')
      signedIn = false
      return response({ response: {}, client: { sessions: [] } })
    }
    return response({ response: signedIn ? activeUser : { sessions: [] } })
  }
  await (account as unknown as { refreshClient(): Promise<void> }).refreshClient()
  await account.signOut()
  assert.equal(account.state.user?.userId, 'user', 'still signed in')
  assert.match(account.state.error ?? '', /Couldn't sign out/)
  assert.deepEqual([revoked, dropped], [[], []], 'a sign-out that failed keeps the key')
  reachable = true
  await account.signOut()
  assert.equal(account.state.user, null)
  assert.equal(account.state.busy, false)
  assert.deepEqual(revoked, ['user jwt'])
  assert.deepEqual(dropped, ['user'])
})

// 验证暂时无法联网时结束界面等待，并继续后台尝试恢复旧会话。
test('saved-session restoration unlocks the app after the first failure and can still recover', async () => {
  const answers: (() => Response)[] = [
    () => response({ errors: [{ message: 'busy' }] }, 503),
    () => response({ error: 'gateway denied' }, 403),
    () => new Response('<html>Hotel Wi-Fi</html>', { status: 200 }),
    () => { throw new Error('Network unavailable') },
    () => response({ response: activeUser }),
  ]
  // 按顺序模拟服务不可用、门户页面、断网和服务恢复。
  globalThis.fetch = async () => answers.shift()!()
  const restoring = new AccountService() as unknown as AccountRestoreHarness
  savedToken = 'saved'
  const restored = restoring.restore()
  assert.equal(restoring.state.ready, false)
  for (let tries = 1; tries <= 4; tries++) {
    await until(() => retries.length === 1)
    assert.equal(restoring.state.ready, true, 'the account UI can be used while the service is unavailable')
    assert.equal(restoring.state.recovering, true)
    assert.equal(restoring.deviceToken, 'saved', 'temporary failures keep the saved credential')
    retries.shift()!()
  }
  await restored
  assert.equal(restoring.state.ready, true)
  assert.equal(restoring.state.user?.userId, 'user')
  assert.equal(restoring.state.recovering, false)

  // Clerk 明确拒绝旧凭据时不再用它进行后续登录。
  globalThis.fetch = async () => response({ errors: [{ code: 'signed_out', message: 'Signed out' }] }, 401)
  const declined = new AccountService() as unknown as AccountRestoreHarness
  savedToken = 'saved'
  await declined.restore()
  assert.deepEqual([declined.state.ready, declined.state.user, declined.deviceToken], [true, null, null])
})

// 模拟用户登录时收到旧会话的迟到响应，确认它无法覆盖新登录的凭据或界面状态。
test('manual sign-in starts afresh and ignores a late saved-session response', async () => {
  opened.length = 0
  const account = new AccountService()
  const restoring = account as unknown as AccountRestoreHarness
  savedToken = 'saved'
  let finishRestore: ((value: Response) => void) | undefined
  // 给首次恢复请求保留手动完成的机会，后续请求走新的浏览器登录。
  globalThis.fetch = async (input, init) => {
    const url = new URL(String(input))
    if (url.pathname === '/v1/client' && !finishRestore) {
      assert.equal(new Headers(init?.headers).get('Authorization'), 'saved')
      // 保持旧请求挂起，直到用户已经发起新的授权。
      return new Promise((resolve) => { finishRestore = resolve })
    }
    if (url.pathname.endsWith('/sign_ins')) {
      assert.equal(new Headers(init?.headers).get('Authorization'), null)
      return new Response(JSON.stringify({ response: { id: 'new-login' } }), { headers: { Authorization: 'new-client' } })
    }
    if (url.pathname.endsWith('/prepare_first_factor')) {
      assert.equal(new Headers(init?.headers).get('Authorization'), 'new-client')
      return response({ response: { first_factor_verification: { external_verification_redirect_url: 'https://browser.example.test' } } })
    }
    if (url.pathname.endsWith('/new-login')) return response({ response: { id: 'new-login', status: 'complete' } })
    return response({ response: activeUser })
  }
  const restore = restoring.restore()
  await until(() => !!finishRestore)
  const signIn = account.signIn('google')
  await until(() => opened.length === 1)
  finishRestore!(new Response(JSON.stringify({ response: activeUser, client: activeUser }), { headers: { Authorization: 'old-client' } }))
  await restore
  assert.deepEqual([account.state.ready, account.state.user, restoring.deviceToken, savedToken], [true, null, 'new-client', 'saved'])
  handleURL('test.codync://callback?rotating_token_nonce=current')
  assert.equal(await signIn, null)
  assert.equal(account.state.user?.userId, 'user')
})

// 浏览器未打开时验证旧凭据仍在磁盘，并且后台恢复能继续使用它。
test('a failed fresh sign-in still restores the saved session', async () => {
  const account = new AccountService()
  const restoring = account as unknown as AccountRestoreHarness
  savedToken = 'saved'
  let oldRequests = 0
  const originalOpen = platform.open
  // 模拟系统没有可打开授权链接的浏览器。
  platform.open = async () => { throw new Error('No browser') }
  // 首次后台请求遇到临时错误，随后恢复请求必须仍携带旧凭据。
  globalThis.fetch = async (input, init) => {
    const url = new URL(String(input))
    if (url.pathname === '/v1/client') {
      assert.equal(new Headers(init?.headers).get('Authorization'), 'saved')
      return ++oldRequests === 1 ? response({ error: 'unavailable' }, 503) : response({ response: activeUser })
    }
    if (url.pathname.endsWith('/sign_ins')) {
      return new Response(JSON.stringify({ response: { id: 'temporary-client' } }), { headers: { Authorization: 'temporary' } })
    }
    return response({ response: { first_factor_verification: { external_verification_redirect_url: 'https://browser.example.test' } } })
  }
  try {
    const restore = restoring.restore()
    // 已完成首个检查，后台定时重试仍在等待，用户可以立即发起 OAuth。
    await until(() => retries.length === 1)
    assert.equal(await account.signIn('apple'), 'error')
    retries.shift()!()
    await restore
    // 等待手动登录失败后启动的恢复完成。
    await until(() => account.state.user?.userId === 'user' && !account.state.recovering)
    assert.equal(savedToken, 'saved')
  } finally {
    platform.open = originalOpen
  }
})
