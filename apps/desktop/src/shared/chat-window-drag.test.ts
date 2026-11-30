import assert from 'node:assert/strict'
import { test } from 'node:test'
import { chatWindowPosition } from '../main/chat-window-drag.ts'

// 复现标题栏按下点与屏幕指针相差半像素以内时的负零；严格比较会区分 +0 和 -0。
test('drag coordinates rounded from a negative fraction use positive zero', () => {
  assert.deepEqual(chatWindowPosition({ x: 100, y: 20 }, 10, 20.25), { x: 90, y: 0 })
  assert.deepEqual(chatWindowPosition({ x: 20, y: 100 }, 20.5, 10), { x: 0, y: 90 })
})

// 窗口跨到主屏上方或左侧的显示器时仍可以使用负坐标。
test('drag coordinates preserve negative positions on other displays', () => {
  assert.deepEqual(chatWindowPosition({ x: -300, y: -20 }, 10.25, 20.75), { x: -310, y: -41 })
})
