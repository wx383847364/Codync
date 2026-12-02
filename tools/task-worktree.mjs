import { execFileSync } from 'node:child_process'
import { existsSync, lstatSync, mkdirSync, realpathSync, rmdirSync, unlinkSync, writeFileSync } from 'node:fs'
import { basename, join, relative, resolve, sep } from 'node:path'
import { fileURLToPath } from 'node:url'
import { parseArgs } from 'node:util'
import { repositoryPaths } from '../apps/desktop/tools/sandbox-paths.ts'

const source = fileURLToPath(new URL('..', import.meta.url))

const { positionals: [action, name, ...extra], values: flags } = parseArgs({
  allowPositionals: true,
  options: { repo: { type: 'string' }, tested: { type: 'boolean' }, push: { type: 'boolean' }, release: { type: 'boolean' }, 'merged-commit': { type: 'string' } },
})
const repo = flags.repo ? resolve(flags.repo) : source
const { main, tasks } = repositoryPaths(repo)

// 只放行可重建的常见构建目录；忽略规则还覆盖凭据、测试报告和本机文件。
const buildOutputs = [
  'build', 'host/target', 'apps/desktop/build', 'apps/desktop/node_modules', 'apps/desktop/out',
  'apps/desktop/dist', 'apps/desktop/src/renderer/public/symbols',
  'apps/desktop/native/speech-macos/.build', 'apps/ios/Kit/.build', 'apps/ios/Kit/.swiftpm',
  'apps/android/.gradle', 'apps/android/.kotlin', 'apps/android/app/build', 'apps/android/core/build',
  'apps/android/design/build', 'cloud/node_modules', 'private-relay/node_modules', 'relay/node_modules', 'web/node_modules',
]

// 逐个删除这两个生成文件，避免 git clean 扩大到整个被忽略的父目录。
const generatedFiles = ['apps/desktop/resources/account-config.json', 'apps/desktop/test-results/.last-run.json']

/** 在指定检出执行 Git；失败时保留命令的诊断。 */
function git(cwd, ...args) {
  return execFileSync('git', args, { cwd, encoding: 'utf8' })
}

/** 只信任此次从 origin 成功获取的合并目标，目标不存在或网络失败时中止。 */
function fetchTarget(branch) {
  const ref = `refs/remotes/origin/${branch}`
  git(main, 'fetch', '--no-tags', 'origin', `+refs/heads/${branch}:${ref}`)
  return git(main, 'rev-parse', '--verify', ref).trim()
}

/** 用 Git 的实际祖先关系核对提交，Git 本身的错误直接传给调用者。 */
function isAncestor(older, newer) {
  try {
    git(main, 'merge-base', '--is-ancestor', older, newer)
    return true
  } catch (error) {
    if (error.status === 1) return false
    throw error
  }
}

/** Squash 时核对远端提交及其整棵结果树，避免只凭提交标题认定已经合并。 */
function mergedInto(head, target, squash) {
  if (isAncestor(head, target)) return true
  if (!squash || !isAncestor(squash, target)) return false
  const [commit, parent, extraParent] = git(main, 'rev-list', '--parents', '-n', '1', squash).trim().split(' ')
  if (!parent || extraParent) return false
  const tree = git(main, 'merge-tree', '--write-tree', parent, head).trim()
  return tree === git(main, 'rev-parse', `${commit}^{tree}`).trim() &&
    tree !== git(main, 'rev-parse', `${parent}^{tree}`).trim()
}

/** 检查 Git 登记的工作树归属，并保留包含任意未提交文件或未知忽略文件的工作树。 */
function checkWorktree(worktree, branch, head) {
  const records = git(main, 'worktree', 'list', '--porcelain', '-z').split('\0\0')
  // 同一任务分支可能在另一处工作树使用，必须在删除分支前识别出来。
  const record = records.find((record) => record.split('\0').includes(`branch ${branch}`))
  if (!record) {
    if (existsSync(worktree)) throw new Error(`Worktree path exists without its task branch: ${worktree}`)
    return false
  }
  if (realpathSync(worktree) !== worktree) throw new Error(`Expected the original worktree directory: ${worktree}`)
  const fields = record.split('\0')
  if (resolve(fields[0].slice('worktree '.length)) !== worktree || fields[1] !== `HEAD ${head}` || fields.some((field) => field.startsWith('locked'))) {
    throw new Error(`Worktree registration or HEAD changed: ${worktree}`)
  }
  if (git(worktree, 'status', '--porcelain=v1', '--untracked-files=all', '--ignore-submodules=none')) {
    throw new Error(`Worktree has uncommitted files: ${worktree}`)
  }
  // 逐文件检查未知的忽略项，测试报告和本机凭据继续保留。
  const excluded = [...buildOutputs, ...generatedFiles].map((output) => `:(exclude,literal)${output}`)
  const retained = git(worktree, 'ls-files', '--others', '--ignored', '--exclude-standard', '-z', '--', '.', ...excluded)
    .split('\0').filter((path) => path && !(
      basename(path) === '.DS_Store' && lstatSync(join(worktree, path), { throwIfNoEntry: false })?.isFile()
    ))
  if (retained.length) throw new Error(`Worktree has local files outside known build outputs:\n${retained.join('\n')}`)
  return true
}

/** 委托现有 Dev 启动器停止或定向清理沙盒，沿用测试账号与模拟器的归属规则。 */
function dev(...args) {
  execFileSync(process.execPath, [join(source, 'apps/desktop/tools/dev.mjs'), '--task-repo', main, ...args], { cwd: main, stdio: 'inherit' })
}

/** 创建任务分支和集中管理的工作树，基点是刚同步的 origin/dev。 */
function start(directory, worktree, branch) {
  const base = fetchTarget('dev')
  mkdirSync(directory)
  try {
    git(main, 'worktree', 'add', '-b', branch, worktree, base)
  } catch (error) {
    // 只删除空目录，Git 创建后留下的文件和元数据保留供排查。
    try { rmdirSync(directory) } catch {}
    throw error
  }
  console.log(`${worktree}\n${git(worktree, 'branch', '--show-current').trim()}`)
}

/** 可在本机完成合并后推送 dev；确认推送端点和待推送分支都符合当前任务。 */
function pushDev(head, squash) {
  const local = git(main, 'rev-parse', '--verify', 'refs/heads/dev').trim()
  if (!mergedInto(head, local, squash)) throw new Error('Merge the tested task into local dev before using --push.')
  const urls = git(main, 'remote', 'get-url', '--push', '--all', 'origin').trim().split('\n')
  if (urls.length !== 1 || !/^(https:\/\/github\.com\/|git@github\.com:|ssh:\/\/git@github\.com\/)wx383847364\/Codync(\.git)?$/i.test(urls[0])) {
    throw new Error('The origin push URL must point to wx383847364/Codync.')
  }
  // 绑定已核对的提交，避免同时更新的本地 dev 夹带未经本次检查的提交。
  git(main, 'push', '--no-follow-tags', 'origin', `${local}:refs/heads/dev`)
}

/** 验收后核对远端合并，再停止任务进程、移除工作树、清理沙盒并删除本地分支。 */
function finish(directory, worktree, branch) {
  if (!flags.tested) throw new Error('Finish requires --tested after the applicable tests pass.')
  for (const path of [process.cwd(), source]) {
    const fromWorktree = relative(worktree, realpathSync(path))
    if (!fromWorktree || (!fromWorktree.startsWith(`..${sep}`) && fromWorktree !== '..')) {
      throw new Error('Run finish and load its tool from outside the worktree being removed.')
    }
  }
  const lock = join(directory, '.finishing')
  try {
    mkdirSync(lock)
  } catch (error) {
    if (error.code !== 'EEXIST') throw error
    throw new Error(`Cleanup is locked at ${lock}. If an earlier cleanup was interrupted, check its owner PID before removing the lock.`)
  }
  const owner = join(lock, 'pid')
  try {
    writeFileSync(owner, `${process.pid}\n`, { flag: 'wx' })
    const head = git(main, 'rev-parse', '--verify', branch).trim()
    const registered = checkWorktree(worktree, branch, head)
    // 先获取合并对象，调用者即使刚从 GitHub 复制 squash SHA 也能直接核对。
    let devTarget = fetchTarget('dev')
    const mainTarget = flags.release ? fetchTarget('main') : null
    const squash = flags['merged-commit'] && git(main, 'rev-parse', '--verify', '--end-of-options', `${flags['merged-commit']}^{commit}`).trim()
    if (flags.push) {
      pushDev(head, squash)
      devTarget = fetchTarget('dev')
    }
    if (!mergedInto(head, devTarget, squash)) throw new Error('Task HEAD is not confirmed in origin/dev.')
    if (mainTarget && !mergedInto(head, mainTarget, squash)) throw new Error('Task HEAD is not confirmed in origin/main.')
    dev('--stop-worktree', worktree)
    if (registered) {
      // 停止后的最后一次检查覆盖进程退出时可能写入的文件。Git 最终使用非强制移除。
      if (!checkWorktree(worktree, branch, head)) throw new Error('Worktree disappeared during cleanup.')
      git(worktree, 'clean', '-fdX', '--', ...buildOutputs)
      // 清理运行状态文件时保留同目录的验收证据，随后再次检查再移除工作树。
      for (const file of generatedFiles) {
        const candidate = join(worktree, file)
        if (!lstatSync(candidate, { throwIfNoEntry: false })?.isFile()) continue
        if (git(worktree, 'ls-files', '--others', '--ignored', '--exclude-standard', '--', file).trim() === file) unlinkSync(candidate)
      }
      if (!checkWorktree(worktree, branch, head)) throw new Error('Worktree disappeared during cleanup.')
      git(main, 'worktree', 'remove', worktree)
    }
    // 沙盒清理失败时分支仍在，重新运行同一命令即可完成剩余步骤。
    dev('--prune', '--worktree', worktree)
    if (checkWorktree(worktree, branch, head)) throw new Error('The task branch was checked out again; kept the branch.')
    git(main, 'update-ref', '-d', branch, head)
    const sandbox = join(directory, 'sandbox')
    if (existsSync(sandbox) && lstatSync(sandbox).isDirectory()) removeIfEmpty(sandbox)
    console.log(`Cleaned ${branch.slice('refs/heads/'.length)}.`)
  } finally {
    if (existsSync(owner)) unlinkSync(owner)
    rmdirSync(lock)
  }
  removeIfEmpty(directory)
}

/** 只回收空任务目录，用户放在其中的验收材料原样保留。 */
function removeIfEmpty(directory) {
  // Finder 可能在浏览过程中写入此文件；只丢弃系统元数据，其他内容交给 rmdir 判定。
  const finder = join(directory, '.DS_Store')
  if (lstatSync(finder, { throwIfNoEntry: false })?.isFile()) unlinkSync(finder)
  try {
    rmdirSync(directory)
  } catch (error) {
    if (error.code !== 'ENOTEMPTY' && error.code !== 'EEXIST') throw error
    console.log(`Kept non-empty directory: ${directory}`)
  }
}

try {
  if (extra.length || !['start', 'finish'].includes(action) || !name || !/^[a-z0-9]+(?:-[a-z0-9]+)*$/.test(name)) {
    throw new Error('Usage: node tools/task-worktree.mjs start <task> | finish <task> --tested [--push] [--release] [--merged-commit <commit>]')
  }
  mkdirSync(tasks, { recursive: true })
  if (!lstatSync(tasks).isDirectory()) throw new Error(`Expected a real task directory: ${tasks}`)
  const directory = join(tasks, name)
  const worktree = join(directory, 'worktree')
  const branch = `refs/heads/codex/${name}`
  if (action === 'start') {
    start(directory, worktree, `codex/${name}`)
  } else {
    if (!lstatSync(directory).isDirectory()) throw new Error(`Expected a real task directory: ${directory}`)
    finish(directory, worktree, branch)
  }
} catch (error) {
  console.error(error.message)
  process.exitCode = 1
}
