import { execFileSync } from 'node:child_process'
import { existsSync, lstatSync, readdirSync, readFileSync } from 'node:fs'
import { homedir } from 'node:os'
import { basename, dirname, join, resolve } from 'node:path'
import { SANDBOX_PREFIX, sandboxName } from '../src/shared/dev-sandbox.ts'

type Sandbox = { name: string; home: string; worktree: string; port: number }

/** 通过 Git 公共目录定位主检出，供链接工作树使用相同的仓库配置。 */
export function repositoryPaths(worktree: string) {
  const common = execFileSync('git', ['rev-parse', '--path-format=absolute', '--git-common-dir'], { cwd: worktree, encoding: 'utf8' }).trim()
  const main = dirname(resolve(common))
  return { main, tasks: join(dirname(main), 'codync-tasks') }
}

/** 集中管理的工作树固定在任务目录的 worktree 子目录，任务名用于区分沙盒和测试账号。 */
export function managedTask(tasks: string, worktree: string) {
  return basename(worktree) === 'worktree' && dirname(dirname(worktree)) === tasks ? basename(dirname(worktree)) : undefined
}

/** 选择运行路径；仍有关联的旧沙盒继续使用原数据。 */
export function sandboxLocation(worktree: string, label?: string, tasks = repositoryPaths(worktree).tasks) {
  const task = managedTask(tasks, worktree)
  const name = sandboxName(task && label ? `${task}--${label}` : label ?? task ?? basename(worktree))
  if (!name || name === '.' || name === '..') throw new Error('Choose a sandbox name other than "." or "..".')
  const legacy = join(homedir(), SANDBOX_PREFIX + name)
  const store = task ? join(tasks, task, 'sandbox') : join(tasks, '.sandboxes')
  const newHome = join(store, name)
  const oldRecord = readSandboxRecord(legacy)
  const home = oldRecord && resolve(oldRecord.worktree) === worktree ? legacy : newHome
  for (const folder of home === legacy ? [legacy] : [tasks, ...(task ? [dirname(store)] : []), store, home]) {
    if (!realDirectory(folder)) throw new Error(`Expected a real sandbox directory: ${folder}`)
  }
  return { name, home, record: home === legacy ? oldRecord : readSandboxRecord(home), recordFile: join(home, 'sandbox.json') }
}

// lstat 不跟随符号链接。缺少目录时，启动器仍可按正常路径创建它。
const realDirectory = (path: string) => lstatSync(path, { throwIfNoEntry: false })?.isDirectory() ?? true

/** 只读取真实目录和文件；路径归属由元数据验证，删除操作不沿符号链接查找。 */
function readSandboxRecord(home: string) {
  if (!realDirectory(home)) return null
  const record = join(home, 'sandbox.json')
  const info = lstatSync(record, { throwIfNoEntry: false })
  if (!info) return null
  if (!info.isFile()) throw new Error(`Expected a real sandbox record: ${record}`)
  const { worktree, port } = JSON.parse(readFileSync(record, 'utf8')) as Omit<Sandbox, 'name' | 'home'>
  if (typeof worktree !== 'string' || !Number.isInteger(port) || port < 19300 || port > 19399) {
    throw new Error(`Invalid sandbox record: ${record}`)
  }
  return { worktree, port }
}

/** 枚举真实目录，父目录是链接时也跳过。 */
function folders(parent: string) {
  if (!realDirectory(parent) || !existsSync(parent)) return []
  return readdirSync(parent, { withFileTypes: true })
    // 父目录和子目录均须为真实目录。
    .filter((entry) => entry.isDirectory()).map((entry) => entry.name)
}

/** 枚举新旧沙盒，保留旧目录的发现能力和端口占用记录。 */
export function listSandboxes(tasks: string): Sandbox[] {
  const legacy = folders(homedir()).filter((folder) => folder.startsWith(SANDBOX_PREFIX)).map((folder) => ({
    name: folder.slice(SANDBOX_PREFIX.length), home: join(homedir(), folder),
  }))
  const stores = realDirectory(tasks)
    ? [join(tasks, '.sandboxes'), ...folders(tasks).filter((folder) => !folder.startsWith('.')).map((task) => join(tasks, task, 'sandbox'))]
    : []
  return [...legacy, ...stores.flatMap((store) => folders(store).map((name) => ({ name, home: join(store, name) })))]
    .flatMap(({ name, home }) => {
      // 缺少记录的目录没有可核对的工作树归属，不能由清理命令接管。
      const record = readSandboxRecord(home)
      return record ? [{ name, home, ...record }] : []
    })
}
