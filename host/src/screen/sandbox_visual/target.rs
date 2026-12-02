//! 本机操作者登记源码工作树，工具只能使用登记 ID。
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tokio::process::Command as ChildCommand;

use crate::store::Store;

const KEY: &str = "visual_worktree/";

/// 键只允许任务目录名称，避免把 Bot 输入当作路径或配置前缀。
fn key(id: &str) -> Result<String> {
    ensure!(
        !id.is_empty()
            && id.len() <= 80
            && id
                .split('-')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())),
        "Invalid worktree ID."
    );
    Ok(format!("{KEY}{id}"))
}

/// Git 仅检查元数据，不执行工作树中定义的 Git 命令或钩子。
fn git(root: &Path, args: &[&str]) -> Result<String> {
    let result = Command::new("/usr/bin/git").arg("-C").arg(root).args(args).output()?;
    ensure!(result.status.success(), "The visual target is not a registered Git worktree.");
    Ok(String::from_utf8(result.stdout)?.trim().to_owned())
}

/// 同时核对托管目录、真实路径、Git 归属和分支名称。
fn managed(root: &Path) -> Result<String> {
    ensure!(root.is_absolute() && root.canonicalize()? == root, "The visual worktree path changed.");
    let task = root.parent().context("Missing task directory.")?;
    let id = task.file_name().and_then(|name| name.to_str()).context("Missing worktree ID.")?;
    key(id)?;
    let common =
        PathBuf::from(git(root, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?).canonicalize()?;
    let repo = common.parent().context("Missing main checkout.")?;
    let repo_name = repo.file_name().context("Missing main checkout name.")?.to_string_lossy();
    let expected = repo.with_file_name(format!("{repo_name}-tasks")).join(id).join("worktree");
    ensure!(
        root == expected
            && PathBuf::from(git(root, &["rev-parse", "--show-toplevel"])?) == root
            && git(root, &["symbolic-ref", "--short", "HEAD"])? == format!("codex/{id}")
            && root.join(".git").is_file(),
        "This is not a managed codex task worktree."
    );
    Ok(id.to_owned())
}

/// 本机 CLI 通过真实路径登记；运行时会再次核对关联，移动或换分支后需重新登记。
pub(crate) fn register(store: &Store, path: &Path) -> Result<String> {
    let root = path.canonicalize()?;
    let id = managed(&root)?;
    store.kv_set(&key(&id)?, root.to_str().context("The path must be valid UTF-8.")?)?;
    Ok(id)
}

/// 撤回登记时运行中的会话也会失效。
pub(crate) fn remove(store: &Store, id: &str) -> Result<()> {
    store.kv_set(&key(id)?, "")
}

/// 读取本机配置；无记录的目标保持不可用。
pub(super) fn registered(store: &Store, id: &str) -> Result<String> {
    store
        .kv_get(&key(id)?)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("Worktree {id} is not registered."))
}

/// 构造固定的源码沙箱启动命令，目标路径、启动参数和工作目录均由宿主决定。
pub(super) fn launcher(root: &Path, id: &str) -> Result<ChildCommand> {
    ensure!(managed(root)? == id, "The worktree registration no longer matches.");
    let desktop = root.join("apps/desktop");
    let entry = desktop.join("tools/dev.mjs");
    let driver = desktop.join("tools/visual-driver.mjs");
    for path in [&entry, &driver] {
        ensure!(
            path.is_file() && path.canonicalize()? == *path,
            "The checked-in visual launcher is missing or has moved."
        );
    }
    ensure!(
        desktop.join("build/native/codync-host").is_file(),
        "Build the worktree host with node tools/native-host.mjs dev before starting a visual test."
    );
    ensure!(
        desktop.join("node_modules/.bin/electron-vite").is_file()
            && desktop.join("node_modules/playwright/package.json").is_file()
            && desktop.join("node_modules/electron/path.txt").is_file(),
        "Install the worktree’s desktop development dependencies and Electron first."
    );
    let node = crate::agent::backends::which("node").context("Node.js is unavailable on this host.")?;
    // launchd 的 PATH 可能没有实际找到的 Node；Vite 的 shebang 也要使用同一个安装。
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path =
        std::env::join_paths(node.parent().into_iter().map(Path::to_path_buf).chain(std::env::split_paths(&path)))?;
    let mut command = ChildCommand::new(node);
    command
        .current_dir(desktop)
        .arg(entry)
        .args(["--background", "--visual-driver", "--name", "visual"])
        // 保留必要的本机环境。宿主的模型、连接器密钥和 Vite 调试开关不进入测试进程。
        .env_clear()
        .env("PATH", path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for name in ["HOME", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE", "CODYNC_CLERK_SECRET_KEY"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    Ok(command)
}
