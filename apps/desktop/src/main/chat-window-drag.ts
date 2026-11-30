/** 将屏幕指针位置和窗口内的按下偏移转换为 Electron 可接受的窗口左上角坐标。 */
export function chatWindowPosition(cursor: { x: number; y: number }, offsetX: number, offsetY: number) {
  // [-0.5, 0) 取整会得到 Electron 拒绝的 -0。加 0 将其转为 +0，保留真正的负坐标。
  return {
    x: Math.round(cursor.x - offsetX) + 0,
    y: Math.round(cursor.y - offsetY) + 0,
  }
}
