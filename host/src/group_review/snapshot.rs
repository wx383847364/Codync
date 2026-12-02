//! 在登记、交付和验收时读取同一工作范围的指纹。

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, Metadata},
    io::{self, Read},
    path::{Component, Path, PathBuf},
    process::Command,
};

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Fingerprint {
    head: Option<String>,
    index: Option<String>,
    disk: Option<Disk>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
struct Disk {
    digest: String,
    text: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Snapshot {
    head: Option<String>,
    roots: BTreeMap<PathBuf, String>,
    files: BTreeMap<PathBuf, Fingerprint>,
}

impl Snapshot {
    /// 单独比较 HEAD、暂存区和磁盘，支持基线里的脏改动恢复为干净状态。
    pub(crate) fn changed(&self, next: &Self) -> Result<Vec<PathBuf>> {
        ensure!(self.roots == next.roots, "A configured directory was replaced since registration");
        let mut paths = self.files.keys().chain(next.files.keys()).collect::<Vec<_>>();
        paths.sort_unstable();
        paths.dedup();
        paths.retain(|path| self.files.get(*path) != next.files.get(*path));
        ensure!(
            self.head == next.head
                || paths.iter().any(|path| {
                    self.files.get(*path).and_then(|file| file.head.as_ref())
                        != next.files.get(*path).and_then(|file| file.head.as_ref())
                }),
            "HEAD moved without an attributable file change"
        );
        Ok(paths.into_iter().cloned().collect())
    }

    /// 只把登记文件中短文本的实际变更交给验收人，较大或二进制文件仍保留完整指纹。
    pub(crate) fn changes_for_review(
        &self,
        next: &Self,
        paths: &[PathBuf],
        label: impl Fn(&Path) -> String,
    ) -> Vec<serde_json::Value> {
        let mut remaining = 6_000;
        paths
            .iter()
            .map(|path| {
                let before = self.files.get(path).cloned().unwrap_or_default();
                let after = next.files.get(path).cloned().unwrap_or_default();
                let mut change = serde_json::json!({"path":label(path),"head":before.head!=after.head,
                "index":before.index!=after.index,"worktree":before.disk!=after.disk});
                let old = before.disk.as_ref().map_or(Some(""), |file| file.text.as_deref());
                let new = after.disk.as_ref().map_or(Some(""), |file| file.text.as_deref());
                if let (Some(old), Some(new)) = (old, new)
                    && old != new
                {
                    let (removed, added) = changed_lines(old, new);
                    let cost = removed.iter().chain(&added).map(|line| line.len().saturating_add(1)).sum::<usize>();
                    if cost <= remaining {
                        change["removed"] = serde_json::json!(removed);
                        change["added"] = serde_json::json!(added);
                        remaining -= cost;
                    }
                }
                if before.head != after.head {
                    change["headObjects"] =
                        serde_json::json!([blob(before.head.as_deref()), blob(after.head.as_deref())]);
                }
                if before.index != after.index {
                    change["indexObjects"] =
                        serde_json::json!([blob(before.index.as_deref()), blob(after.index.as_deref())]);
                }
                if before.disk != after.disk && change.get("added").is_none() {
                    change["diskPreviewOmitted"] = true.into();
                }
                change
            })
            .collect()
    }
}

/// Git 树和索引记录中都包含对象散列，供验收人按需查看暂存或提交的固定内容。
fn blob(record: Option<&str>) -> Option<&str> {
    record?
        .split_ascii_whitespace()
        .find(|part| matches!(part.len(), 40 | 64) && part.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// 去掉共用的首尾行，避免把大段稳定内容发送给模型。
fn changed_lines<'a>(before: &'a str, after: &'a str) -> (Vec<&'a str>, Vec<&'a str>) {
    let mut before = before.split_inclusive('\n').collect::<Vec<_>>();
    let mut after = after.split_inclusive('\n').collect::<Vec<_>>();
    let prefix = before.iter().zip(&after).take_while(|(a, b)| a == b).count();
    before.drain(..prefix);
    after.drain(..prefix);
    let suffix = before.iter().rev().zip(after.iter().rev()).take_while(|(a, b)| a == b).count();
    before.truncate(before.len() - suffix);
    after.truncate(after.len() - suffix);
    (before, after)
}

/// 配置持有真实目录路径，以便扫描时拒绝被重定向的根。
pub(crate) fn root(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "An absolute directory is required");
    let canonical = dunce::canonicalize(path).with_context(|| format!("Cannot resolve {}", path.display()))?;
    ensure!(canonical.is_dir(), "Expected a directory at {}", canonical.display());
    Ok(canonical)
}

/// 仅运行 Git 查询，清除继承的 Git 环境，禁用可写索引的可选锁和文件系统监控。
fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut command = Command::new("git");
    for (name, _) in std::env::vars_os().filter(|(name, _)| name.to_string_lossy().starts_with("GIT_")) {
        command.env_remove(name);
    }
    let output = command
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(["--no-pager", "-c", "core.fsmonitor=false", "-c", "core.untrackedCache=false"])
        .args(args)
        .output()
        .with_context(|| format!("Could not run Git in {}", root.display()))?;
    ensure!(
        output.status.success(),
        "Git query failed in {}: {}",
        root.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

/// Git 返回以 NUL 分隔的原始路径。首版对无法稳定传入工具和 JSON 的路径阻塞。
fn relative(path: &str) -> Result<&Path> {
    ensure!(!path.contains('\\'), "Unsupported Git path {path:?}");
    checked_relative(Path::new(path))
}

/// 使用本机路径组件校验白名单和监控文件，Windows 原生分隔符保持可用。
fn checked_relative(path: &Path) -> Result<&Path> {
    ensure!(
        !path.as_os_str().is_empty()
            && path
                .components()
                .all(|part| matches!(part, Component::Normal(name) if !name.eq_ignore_ascii_case(".git"))),
        "Unsupported path {}",
        path.display()
    );
    Ok(path)
}

/// 工作树必须精确指向 Git 的顶层目录，显式监控目录独立扫描。
pub(crate) fn validate_worktree(path: &Path) -> Result<PathBuf> {
    let path = root(path)?;
    let top =
        String::from_utf8(git(&path, &["rev-parse", "--show-toplevel"])?).context("Unsupported Git worktree path")?;
    ensure!(root(Path::new(top.trim_end_matches(['\n', '\r'])))? == path, "Configure the Git worktree root");
    Ok(path)
}

/// 白名单项须为具体路径，根目录、Git 内部文件和符号链接均不可登记。
pub(crate) fn allowed(worktree: &Path, monitored: &[PathBuf], candidate: &Path) -> Result<PathBuf> {
    ensure!(candidate.is_absolute() && candidate.to_str().is_some(), "Expected an absolute UTF-8 file path");
    let root = monitored
        .iter()
        .map(PathBuf::as_path)
        .chain(std::iter::once(worktree))
        .filter(|root| candidate.starts_with(root))
        .max_by_key(|root| root.components().count())
        .context("Path is outside configured roots")?;
    let tail = checked_relative(candidate.strip_prefix(root)?)?;
    let normalized = root.join(tail.components().collect::<PathBuf>());
    inspect_path(root, &normalized)?;
    Ok(normalized)
}

/// 每层路径使用 lstat 检查。缺失目录代表其后代也不存在。
fn inspect_path(root: &Path, path: &Path) -> Result<Option<Metadata>> {
    let mut current = root.to_path_buf();
    let mut parts = path.strip_prefix(root)?.components().peekable();
    while let Some(part) = parts.next() {
        current.push(part);
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("Cannot inspect {}", current.display())),
        };
        ensure!(!metadata.file_type().is_symlink(), "Symbolic link at {}", current.display());
        if parts.peek().is_none() {
            ensure!(metadata.is_file(), "Expected a regular file at {}", current.display());
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                ensure!(metadata.nlink() == 1, "Hard-linked file at {}", current.display());
            }
            return Ok(Some(metadata));
        }
        ensure!(metadata.is_dir(), "Expected a directory at {}", current.display());
    }
    bail!("Expected a file below {}", root.display())
}

/// 在读取期间检查长度、权限和修改时间，避免把中途写入当成稳定交付。
fn disk(root: &Path, path: &Path, preview: bool, stamps: &mut ScanStamps) -> Result<Option<Disk>> {
    let before = inspect_path(root, path)?;
    stamps.remember(root, path, before.clone())?;
    let Some(before) = before else { return Ok(None) };
    let mut file = crate::chat::files::open_regular(path).with_context(|| format!("Cannot read {}", path.display()))?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file() && same_file(&before, &metadata), "File changed while opening {}", path.display());
    let mut hash = Sha256::new();
    let mut preview = (preview && before.len() <= 16_384).then(Vec::new);
    let mut left = before.len();
    let mut buffer = [0u8; 16 * 1024];
    while left != 0 {
        let limit = usize::try_from(left.min(buffer.len() as u64))?;
        let block = &mut buffer[..limit];
        file.read_exact(block)?;
        hash.update(&*block);
        if let Some(preview) = &mut preview {
            preview.extend_from_slice(block);
        }
        left -= limit as u64;
    }
    let mut extra = [0];
    ensure!(file.read(&mut extra)? == 0, "File grew during scan: {}", path.display());
    let after = inspect_path(root, path)?.context("File disappeared during scan")?;
    ensure!(same_file(&before, &after), "File changed during scan: {}", path.display());
    let text = preview.filter(|data| !data.contains(&0)).and_then(|data| String::from_utf8(data).ok());
    let digest = format!("{}:{}", executable(&before), crate::chat::files::digest_hex(&hash.finalize()));
    Ok(Some(Disk { digest, text }))
}

/// Unix 下同时识别 inode 替换和 chmod；其他平台保留通用元信息比较。
fn same_file(before: &Metadata, after: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if (before.dev(), before.ino(), before.ctime(), before.ctime_nsec())
            != (after.dev(), after.ino(), after.ctime(), after.ctime_nsec())
        {
            return false;
        }
    }
    before.len() == after.len()
        && before.modified().ok() == after.modified().ok()
        && executable(before) == executable(after)
}

/// Git 工作树中的 Unix 可执行位也是可见的修改。
fn executable(metadata: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}

/// 读取 HEAD 的树与索引元数据，并拒绝无法独立保证内容一致的子模块、链接或冲突索引。
fn git_files(worktree: &Path, head: Option<&str>) -> Result<BTreeMap<PathBuf, Fingerprint>> {
    let mut files = BTreeMap::<PathBuf, Fingerprint>::new();
    let tree = head.map(|head| git(worktree, &["ls-tree", "-r", "-z", head])).transpose()?.unwrap_or_default();
    let index = git(worktree, &["ls-files", "--stage", "-z"])?;
    for (is_head, data) in [(true, tree), (false, index)] {
        for line in String::from_utf8(data)?.split_terminator('\0') {
            let (record, path) = line.split_once('\t').context("Invalid Git tree or index record")?;
            let path = worktree.join(relative(path)?);
            let mode = record.split(' ').next().unwrap_or_default();
            ensure!(
                matches!(mode, "100644" | "100755") && (is_head || record.ends_with(" 0")),
                "Unsupported Git file or unmerged index entry at {}",
                path.display()
            );
            let file = files.entry(path).or_default();
            let slot = if is_head { &mut file.head } else { &mut file.index };
            ensure!(slot.replace(record.to_owned()).is_none(), "Duplicate Git path");
        }
    }
    let others = git(worktree, &["ls-files", "-z", "--others", "--exclude-standard"])?;
    for path in String::from_utf8(others)?.split_terminator('\0') {
        files.entry(worktree.join(relative(path)?)).or_default();
    }
    Ok(files)
}

/// 用固定查询判断未创建首个提交的分支，其他 Git 失败一律中止扫描。
fn head(worktree: &Path) -> Result<Option<String>> {
    match git(worktree, &["rev-parse", "--verify", "HEAD"]) {
        Ok(raw) => {
            let id = String::from_utf8(raw)?.trim().to_owned();
            ensure!(matches!(id.len(), 40 | 64) && id.bytes().all(|byte| byte.is_ascii_hexdigit()), "Invalid HEAD");
            Ok(Some(id))
        }
        Err(error) => {
            let branch = String::from_utf8(git(worktree, &["symbolic-ref", "HEAD"])?)?;
            let refs = git(worktree, &["for-each-ref", "--format=%(refname)", branch.trim()])?;
            ensure!(refs.is_empty(), "{error:#}");
            Ok(None)
        }
    }
}

#[derive(Default)]
struct ScanStamps {
    files: BTreeMap<PathBuf, (PathBuf, Option<Metadata>)>,
    directories: BTreeMap<PathBuf, Metadata>,
}

impl ScanStamps {
    /// 重叠监控范围里的同一文件也必须保持一致。
    fn remember(&mut self, root: &Path, path: &Path, current: Option<Metadata>) -> Result<()> {
        if let Some((_, earlier)) = self.files.get(path) {
            ensure!(same_stamp(earlier.as_ref(), current.as_ref()), "File changed during scan: {}", path.display());
        }
        self.files.insert(path.to_path_buf(), (root.to_path_buf(), current));
        Ok(())
    }

    /// 所有文件读完后重新核对元信息，捕捉扫描晚段对较早文件的写入及目录成员变化。
    fn validate(&self) -> Result<()> {
        for (path, (root, before)) in &self.files {
            let after = inspect_path(root, path)?;
            ensure!(same_stamp(before.as_ref(), after.as_ref()), "File changed during scan: {}", path.display());
        }
        for (path, before) in &self.directories {
            let after = fs::symlink_metadata(path)?;
            ensure!(after.is_dir() && same_file(before, &after), "Directory changed during scan: {}", path.display());
        }
        Ok(())
    }
}

/// 区分稳定的缺失文件与扫描期间出现或删除的文件。
fn same_stamp(before: Option<&Metadata>, after: Option<&Metadata>) -> bool {
    match (before, after) {
        (Some(before), Some(after)) => same_file(before, after),
        (None, None) => true,
        _ => false,
    }
}

/// 显式监控目录包含 Git 忽略项。遇到链接、嵌套 Git 或非普通文件直接阻塞。
fn monitor(
    root: &Path,
    directory: &Path,
    files: &mut BTreeMap<PathBuf, Fingerprint>,
    preview: &BTreeSet<PathBuf>,
    stamps: &mut ScanStamps,
) -> Result<()> {
    let metadata = fs::symlink_metadata(directory)?;
    ensure!(metadata.is_dir(), "Expected a monitored directory at {}", directory.display());
    stamps.directories.insert(directory.to_path_buf(), metadata);
    for item in fs::read_dir(directory).with_context(|| format!("Cannot scan {}", directory.display()))? {
        let item = item?;
        let path = item.path();
        ensure!(path.to_str().is_some(), "Unsupported monitored path");
        checked_relative(path.strip_prefix(root)?)?;
        let kind = item.file_type()?;
        if kind.is_dir() {
            monitor(root, &path, files, preview, stamps)?;
        } else {
            files.entry(path.clone()).or_default().disk =
                Some(disk(root, &path, preview.contains(&path), stamps)?.context("Monitored file disappeared")?);
        }
    }
    Ok(())
}

/// 两次 Git 枚举检测扫描期间的 HEAD、索引和可见路径变化。
pub(crate) fn capture(worktree: Option<&Path>, monitored: &[PathBuf], preview: &BTreeSet<PathBuf>) -> Result<Snapshot> {
    let mut snapshot = Snapshot::default();
    let mut stamps = ScanStamps::default();
    let initial_git = if let Some(worktree) = worktree {
        ensure!(validate_worktree(worktree)? == worktree, "Git worktree was replaced");
        snapshot.roots.insert(worktree.to_path_buf(), root_identity(worktree)?);
        snapshot.head = head(worktree)?;
        let git = git_files(worktree, snapshot.head.as_deref())?;
        snapshot.files.clone_from(&git);
        for (path, file) in &mut snapshot.files {
            file.disk = disk(worktree, path, preview.contains(path), &mut stamps)?;
            ensure!(file.head.is_some() || file.index.is_some() || file.disk.is_some(), "Git-visible file disappeared");
        }
        Some((worktree, git))
    } else {
        None
    };
    for path in monitored {
        ensure!(root(path)? == *path, "Monitored root was replaced: {}", path.display());
        snapshot.roots.insert(path.clone(), root_identity(path)?);
        monitor(path, path, &mut snapshot.files, preview, &mut stamps)?;
    }
    // 显式登记的文件即使被 Git 忽略，也可以作为本轮验收材料。
    for path in preview {
        if !stamps.files.contains_key(path)
            && let Some(root) = worktree.filter(|root| path.starts_with(root))
            && let Some(file) = disk(root, path, true, &mut stamps)?
        {
            snapshot.files.entry(path.clone()).or_default().disk = Some(file);
        }
    }
    for (path, identity) in &snapshot.roots {
        ensure!(root_identity(path)? == *identity, "Directory changed during scan: {}", path.display());
    }
    if let Some((worktree, initial_git)) = initial_git {
        ensure!(
            head(worktree)? == snapshot.head && git_files(worktree, snapshot.head.as_deref())? == initial_git,
            "Git state changed during the scan"
        );
    }
    stamps.validate()?;
    Ok(snapshot)
}

/// Unix 记录目录身份，识别同路径重建或换盘。其他平台仍校验规范路径和文件指纹。
fn root_identity(path: &Path) -> Result<String> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(metadata.is_dir(), "Expected a directory at {}", path.display());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Ok(format!("{}:{}", metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        Ok(format!("{:?}", metadata.created()?))
    }
}

#[cfg(test)]
mod tests;
