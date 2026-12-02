//! 隔离沙箱执行器的管道协议与受宿主拥有的进程树。
use super::target;
use crate::agent::process::{Process, own_tree};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use uuid::Uuid;

pub(super) struct Driver {
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    process: Process,
    // 进程树先于登记释放，下一次运行才能取得这份沙箱。
    _record: LaunchRecord,
}

struct LaunchRecord {
    home: PathBuf,
    id: String,
}

impl Drop for LaunchRecord {
    /// 执行器被强行终止时，Host 只移除仍带本次随机 ID 的启动器记录。
    fn drop(&mut self) {
        let run = self.home.join("launcher.json");
        let matches = std::fs::symlink_metadata(&run).is_ok_and(|meta| meta.is_file() && meta.len() < 4096)
            && std::fs::read(&run)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .is_some_and(|record| record["id"].as_str() == Some(self.id.as_str()));
        if !matches {
            return;
        }
        let stop = self.home.join("stop-request");
        if std::fs::read_to_string(&stop).is_ok_and(|request| request == self.id)
            && let Err(error) = std::fs::remove_file(stop)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "could not clear visual sandbox stop request");
        }
        if let Err(error) = std::fs::remove_file(run)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "could not release visual sandbox launcher record");
        }
    }
}

impl Driver {
    /// 拥有整个启动树。即使执行器先被终止，也能关闭该次沙箱的 Host、Vite 和 Electron。
    pub(super) fn spawn(root: &Path, id: &str) -> Result<Self> {
        let home = root.parent().context("Missing task directory.")?.join("sandbox").join(format!("{id}--visual"));
        let record = LaunchRecord { home, id: Uuid::new_v4().to_string() };
        let mut command = target::launcher(root, id)?;
        command.env("CODYNC_VISUAL_LAUNCH_ID", &record.id);
        own_tree(&mut command);
        let mut child = command.spawn().context("Could not start the background sandbox.")?;
        let input = child.stdin.take().context("Missing sandbox command pipe.")?;
        let output = BufReader::new(child.stdout.take().context("Missing sandbox response pipe.")?);
        Ok(Self { input: Some(input), output, process: Process::new(child)?, _record: record })
    }

    /// 读取执行器的一行回复，异常大小和 EOF 都会中止当前会话。
    pub(super) async fn receive(&mut self) -> Result<Value> {
        let mut data = Vec::new();
        let mut bounded = tokio::io::AsyncReadExt::take(&mut self.output, 6 * 1024 * 1024);
        let read = bounded.read_until(b'\n', &mut data).await?;
        ensure!(read > 0 && data.ends_with(b"\n"), "The sandbox executor disconnected or sent an invalid response.");
        Ok(serde_json::from_slice(&data)?)
    }

    /// 将经过 Host 校验的命令交给当前沙箱。
    pub(super) async fn send(&mut self, command: &Value) -> Result<Value> {
        let mut data = serde_json::to_vec(command)?;
        data.push(b'\n');
        self.input.as_mut().context("The sandbox executor has stopped.")?.write_all(&data).await?;
        self.receive().await
    }

    /// EOF 和 TERM 允许启动器先停；超时或执行器已死时仍回收该次进程组。
    pub(super) async fn stop(mut self) {
        drop(self.input.take());
        self.process.stop_gracefully(Duration::from_secs(4)).await;
    }

    /// 检查执行器是否退出，保留组所有权直到全部子进程回收。
    pub(super) fn exited(&mut self) -> bool {
        !matches!(self.process.exited(), Ok(false))
    }
}
