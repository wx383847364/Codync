import assert from 'node:assert/strict'
import { test } from 'node:test'
import { showsWelcome } from './welcome-gate.ts'

// 已完成引导的用户在旧会话后台恢复时仍可留在工作区。
test('with accounts, the welcome covers the window whenever no one is signed in', () => {
  const signedOut = { onboarded: true, configured: true, ready: true, recovering: false, signedIn: false, withoutAccount: false }
  assert.equal(showsWelcome(signedOut), true, 'signing out comes back to it')
  assert.equal(showsWelcome({ ...signedOut, signedIn: true }), false)
  assert.equal(showsWelcome({ ...signedOut, ready: false }), false, 'a saved session still restoring keeps the app')
  assert.equal(showsWelcome({ ...signedOut, recovering: true }), false, 'a transient failure keeps the workspace open')
  assert.equal(showsWelcome({ ...signedOut, recovering: true, onboarded: false }), true, 'first run offers choices after a transient failure')
  assert.equal(showsWelcome({ ...signedOut, signedIn: true, onboarded: false }), true, 'the first run still chooses')
  assert.equal(showsWelcome({ ...signedOut, withoutAccount: true }), false, 'going on without an account')
})

// 无账号配置时，欢迎页只用于首次引导。
test('without accounts, the first choice is the only welcome', () => {
  const local = { onboarded: false, configured: false, ready: true, recovering: false, signedIn: false, withoutAccount: false }
  assert.equal(showsWelcome(local), true)
  assert.equal(showsWelcome({ ...local, onboarded: true }), false)
})
