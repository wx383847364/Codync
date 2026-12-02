import { app } from 'electron'
import { backgroundSandbox } from './environment'
import { prefs } from './host-controller'

/** 后台沙箱始终隐藏程序坞入口，普通实例遵循已保存的偏好。 */
export const showInDock = () => !backgroundSandbox && prefs.get('showInDock') !== false

export function setShowInDock(on: boolean) {
  prefs.set('showInDock', on)
  applyDockVisibility()
  return showInDock()
}

export function applyDockVisibility() {
  if (process.platform !== 'darwin') return
  if (showInDock()) void app.dock?.show()
  else app.dock?.hide()
}
