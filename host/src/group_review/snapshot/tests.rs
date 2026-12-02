use super::*;

/// 独立临时工作树和产物目录，销毁时只清理本测试创建的内容。
struct Fixture(PathBuf);

impl Fixture {
    /// 建立已提交基线，并保留仓外监控目录。
    fn new() -> Self {
        let path = std::env::temp_dir().canonicalize().unwrap().join(format!("codync-review-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(path.join("repo")).unwrap();
        fs::create_dir_all(path.join("artifacts")).unwrap();
        let f = Self(path);
        git(&f.repo(), &["init", "-q"]).unwrap();
        fs::write(f.repo().join("tracked"), "clean\n").unwrap();
        fs::write(f.repo().join("second"), "second\n").unwrap();
        git(&f.repo(), &["add", "."]).unwrap();
        git(
            &f.repo(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.test",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "base",
            ],
        )
        .unwrap();
        f
    }

    /// 临时 Git 根，避开其他测试的仓库。
    fn repo(&self) -> PathBuf {
        self.0.join("repo")
    }

    /// 用相同配置捕获工作区与仓外证据。
    fn scan(&self) -> Result<Snapshot> {
        capture(Some(&self.repo()), &[self.0.join("artifacts")], &BTreeSet::from([self.repo().join("tracked")]))
    }
}

impl Drop for Fixture {
    /// 不把临时仓库作为运行时产物保留。
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// 已有脏文件保持不变不计入，覆盖与恢复到干净都会被检测。
#[test]
fn review_snapshot_tracks_dirty_content_without_recounting_it() {
    let f = Fixture::new();
    let file = f.repo().join("tracked");
    fs::write(&file, "dirty\n").unwrap();
    let baseline = f.scan().unwrap();
    assert_eq!(baseline.changed(&f.scan().unwrap()).unwrap(), [] as [PathBuf; 0]);
    fs::write(&file, "task\n").unwrap();
    let delivery = f.scan().unwrap();
    assert_eq!(baseline.changed(&delivery).unwrap(), std::slice::from_ref(&file));
    let diff = baseline.changes_for_review(&delivery, std::slice::from_ref(&file), |path| path.display().to_string());
    assert_eq!(diff[0]["removed"], serde_json::json!(["dirty\n"]));
    assert_eq!(diff[0]["added"], serde_json::json!(["task\n"]));
    fs::write(&file, "clean\n").unwrap();
    assert_eq!(baseline.changed(&f.scan().unwrap()).unwrap(), [file]);
}

/// 暂存区独有改动、删除、未跟踪文件和仓外产物分别进入差异。
#[test]
fn review_snapshot_tracks_index_deletions_and_external_outputs() {
    let f = Fixture::new();
    let baseline = f.scan().unwrap();
    fs::write(f.repo().join("tracked"), "staged\n").unwrap();
    git(&f.repo(), &["add", "tracked"]).unwrap();
    fs::write(f.repo().join("tracked"), "clean\n").unwrap();
    fs::remove_file(f.repo().join("second")).unwrap();
    fs::write(f.repo().join("new"), "new").unwrap();
    fs::write(f.0.join("artifacts/result"), "evidence").unwrap();
    assert_eq!(
        baseline.changed(&f.scan().unwrap()).unwrap(),
        [f.0.join("artifacts/result"), f.repo().join("new"), f.repo().join("second"), f.repo().join("tracked")]
    );
}

/// Git HEAD 文件变化可归因，根被移除或无归因 HEAD 变化使扫描或基线失效。
#[test]
fn review_snapshot_detects_head_changes_and_scan_failure() {
    let f = Fixture::new();
    let baseline = f.scan().unwrap();
    fs::write(f.repo().join("tracked"), "committed\n").unwrap();
    git(&f.repo(), &["add", "."]).unwrap();
    git(
        &f.repo(),
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "next",
        ],
    )
    .unwrap();
    assert_eq!(baseline.changed(&f.scan().unwrap()).unwrap(), [f.repo().join("tracked")]);
    fs::rename(f.0.join("artifacts"), f.0.join("missing")).unwrap();
    assert!(f.scan().is_err());
}

/// 显式和 Git 可见的链接阻塞；越界路径也无法登记。
#[cfg(unix)]
#[test]
fn review_snapshot_rejects_symlinks_and_outside_paths() {
    let f = Fixture::new();
    assert!(allowed(&f.repo(), &[], &f.0.join("outside")).is_err());
    std::os::unix::fs::symlink(f.0.join("outside"), f.repo().join("link")).unwrap();
    assert!(allowed(&f.repo(), &[], &f.repo().join("link")).is_err());
    assert!(f.scan().is_err());
}

/// 监控快照不得通过许可路径读取指向工作区之外的硬链接。
#[cfg(unix)]
#[test]
fn review_snapshot_rejects_hard_links() {
    let f = Fixture::new();
    let outside = f.0.join("external");
    fs::write(&outside, "must stay outside").unwrap();
    let inside = f.repo().join("linked");
    fs::hard_link(&outside, &inside).unwrap();
    assert!(allowed(&f.repo(), &[], &inside).is_err());
    assert!(f.scan().is_err());
}

/// 完成单个文件读取后再覆盖它，整轮扫描也要检测到迟来的写入。
#[test]
fn review_snapshot_rechecks_already_read_files() {
    let f = Fixture::new();
    let mut stamps = ScanStamps::default();
    let path = f.repo().join("tracked");
    disk(&f.repo(), &path, false, &mut stamps).unwrap();
    fs::write(&path, "rewritten during scan").unwrap();
    assert!(stamps.validate().is_err());
}
