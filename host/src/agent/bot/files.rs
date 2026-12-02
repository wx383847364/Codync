//! File copies run outside the actor; publication still belongs to its original turn. Artifact cards post the same way.
use super::Actor;
use crate::chat::files::{self, Snapshot};
use crate::store::EntryKind;
use anyhow::{Result, anyhow, ensure};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{mpsc, oneshot};

type Reply = oneshot::Sender<Result<()>>;
pub(super) struct Completed {
    epoch: u64,
    cancelled: Arc<AtomicBool>,
    lane: crate::store::Lane,
    delivery_id: Option<String>,
    reply: Reply,
    result: Result<Snapshot>,
}

pub(super) struct FileShares {
    epoch: u64,
    pub summary: Option<String>,
    pending: Vec<Arc<AtomicBool>>,
    pub tx: mpsc::UnboundedSender<Completed>,
    pub rx: mpsc::UnboundedReceiver<Completed>,
}
impl Default for FileShares {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self { epoch: 0, summary: None, pending: Vec::new(), tx, rx }
    }
}
impl FileShares {
    pub fn cancel(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        for flag in self.pending.drain(..) {
            flag.store(true, Ordering::Release);
        }
    }
}
impl Drop for FileShares {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Actor {
    /// 复制前冻结聊天与投递身份，完成时不能把旧文件发布到下一任务。
    pub(super) fn begin_file(
        &mut self,
        source: String,
        name: Option<String>,
        cancelled: Arc<AtomicBool>,
        reply: Reply,
    ) {
        if let Err(error) = self.can_send_file() {
            self.file_share_event(&self.lane.chat, "failed", "state");
            let _ = reply.send(Err(error));
            return;
        }
        self.files.pending.retain(|flag| !flag.load(Ordering::Acquire));
        if self.files.pending.len() >= 4 {
            self.file_share_event(&self.lane.chat, "failed", "capacity");
            let _ = reply.send(Err(anyhow!("too many pending file shares")));
            return;
        }
        // 群内开始复制即进入工具工作，复制失败后也不能恢复旧进度。
        if let Some(active) = self.active_delivery.as_mut() {
            active.invalidate_reply_before_pass();
        }
        self.files.pending.push(cancelled.clone());
        let epoch = self.files.epoch;
        let lane = self.lane.clone();
        let delivery_id = self.active_delivery.as_ref().map(|active| active.delivery.id.clone());
        let root = files::root(&lane.chat);
        // 建目录与删除互斥；复制本身留在后台，迟到的任务不会重建该目录。
        if let Err(error) = self.hub.with_live_bot(&lane.chat, |_| Ok(std::fs::create_dir_all(&root)?)) {
            self.files.pending.retain(|flag| !Arc::ptr_eq(flag, &cancelled));
            self.file_share_event(&lane.chat, "failed", "storage");
            let _ = reply.send(Err(error));
            return;
        }
        let cwd = PathBuf::from(&self.cfg.cwd);
        let tx = self.files.tx.clone();
        tokio::spawn(async move {
            let flag = cancelled.clone();
            let result =
                tokio::task::spawn_blocking(move || files::snapshot(&root, &cwd, &source, name.as_deref(), &flag))
                    .await;
            let result = result.map_err(anyhow::Error::from).and_then(std::convert::identity);
            let _ = tx.send(Completed { epoch, cancelled, lane, delivery_id, reply, result });
        });
    }

    /// 仅允许当前正常用户回合或仍在执行的群投递，委托和定时任务保持禁用。
    fn can_send_file(&self) -> Result<i64> {
        ensure!(!self.stop_requested, "turn is stopping");
        ensure!(
            self.active_request.is_none() && self.active_routine.is_none(),
            "file sharing is unavailable in delegated or routine turns"
        );
        if let Some(active) = &self.active_delivery {
            ensure!(
                self.hub
                    .store
                    .delivery(&active.delivery.id)?
                    .is_some_and(|d| d.status == crate::store::deliveries::Status::Started
                        && d.room_id == self.lane.chat
                        && d.target_bot_id == self.cfg.id),
                "group delivery ended"
            );
        } else {
            ensure!(self.lane.chat == self.cfg.id, "not a bot chat turn");
        }
        self.turn.ok_or_else(|| anyhow!("no turn is running: between turns, tell the user with send_message"))
    }

    /// 官方 ACP 的非文本回复保持原始块，只有图片的正常回复也形成文件交付。
    pub(super) async fn record_deepseek_reply(&mut self, turn: i64, content: Value) {
        let mut data = json!({"text":"","final":true,"author":self.cfg.id});
        let Some(mut saved) =
            super::tool_entry::save_deepseek_output(&self.lane.chat, "DeepSeek reply content.json", content, &mut data)
                .await
        else {
            return;
        };
        let published = self.can_send_file().is_ok()
            && if let Some(active) = &self.active_delivery {
                self.hub
                    .publish_delivery_file(&active.delivery.id, &self.cfg.id, &self.lane, turn, &data)
                    .inspect_err(|error| tracing::debug!(%error, "DeepSeek reply kept as trace"))
                    .is_ok()
            } else {
                self.add(EntryKind::Agent, turn, data.clone()).is_some()
            };
        if published {
            self.files.summary = Some(saved.meta.name.clone());
            saved.commit();
        } else {
            // 受限或已停止的回合仅归档，不把迟到图片提升成新的结果。
            data["final"] = false.into();
            data["deepseekRawReply"] = true.into();
            if self.add(EntryKind::Agent, turn, data).is_some() {
                saved.commit();
            }
        }
    }

    /// 在当前 actor 内复查回合，沿现有消息与附件格式分别发布结论和截图。
    pub(super) fn publish_visual_test(
        &mut self,
        group: Option<&str>,
        generation: u64,
        text: String,
        mut screenshots: Vec<Snapshot>,
    ) -> Result<()> {
        let scope = crate::mcp::receipts::current_scope(&self.hub, &self.cfg.id, group)?;
        ensure!(scope.generation == generation, "the originating visual test turn has ended");
        let turn = self.can_send_file()?;
        self.publish_file_message(turn, text.clone(), &mut [])?;
        if !screenshots.is_empty() {
            // 现有客户端用文件卡片替代附件条目的正文，必须单独保留用户可见的结论。
            let label = screenshots
                .iter()
                .map(|shot| format!("{} ({} bytes)", shot.meta.name, shot.meta.size))
                .collect::<Vec<_>>()
                .join("\n");
            self.publish_file_message(turn, label, &mut screenshots)?;
            self.files.summary = Some(text);
        }
        Ok(())
    }

    /// 普通文件和视觉测试复用同一条回合发布路径；调用方先完成来源校验。
    fn publish_file_message(&mut self, turn: i64, text: String, snapshots: &mut [Snapshot]) -> Result<()> {
        self.close_seg_for_work();
        let files: Vec<_> = snapshots.iter().map(|snapshot| &snapshot.meta).collect();
        let data = json!({"text":text,"final":true,"files":files,"author":self.cfg.id});
        if let Some(active) = &self.active_delivery {
            self.hub.publish_delivery_file(&active.delivery.id, &self.cfg.id, &self.lane, turn, &data)?;
        } else {
            self.add(EntryKind::Agent, turn, data).ok_or_else(|| anyhow!("couldn't save the file message"))?;
        }
        for snapshot in snapshots {
            snapshot.commit();
        }
        self.files.summary = Some(text);
        self.set_activity("Working…");
        Ok(())
    }

    /// Artifact 卡片继续仅限自己的聊天，不随群文件分享扩大权限。
    pub(super) fn post_artifact(&mut self, data: Value) -> Result<String> {
        ensure!(self.active_delivery.is_none(), "artifact cards are only available in the bot's own chat");
        let turn = self.can_send_file()?;
        let text = data["text"].as_str().unwrap_or_default().to_owned();
        self.close_seg();
        let entry = self.add(EntryKind::Agent, turn, data).ok_or_else(|| anyhow!("couldn't save the artifact card"))?;
        self.files.summary = Some(text);
        self.set_activity("Working…");
        Ok(entry.id)
    }

    /// 仅记录文件分享的聊天种类、结果和固定失败类别，不上传文件或投递标识。
    fn file_share_event(&self, chat: &str, outcome: &str, failure: &str) {
        crate::analytics::capture(&self.hub, crate::analytics::Event::FileShared,
            json!({"chat": if chat == self.cfg.id { "direct" } else { "group" }, "outcome": outcome, "failure": failure})
                .as_object().cloned().unwrap_or_default());
    }

    /// 复制完成后重新核对轮次，在与 Stop 共用的发布锁内核验群投递并入库。
    pub(super) fn finish_file(&mut self, completed: Completed) {
        self.files.pending.retain(|flag| !Arc::ptr_eq(flag, &completed.cancelled));
        let result = (|| {
            ensure!(
                completed.epoch == self.files.epoch
                    && completed.lane == self.lane
                    && completed.delivery_id == self.active_delivery.as_ref().map(|active| active.delivery.id.clone())
                    && !completed.cancelled.load(Ordering::Acquire)
                    && !completed.reply.is_closed(),
                "file sharing cancelled"
            );
            let turn = self.can_send_file()?;
            ensure!(self.hub.store.bot(&self.cfg.id)?.is_some_and(|bot| !bot.deleted), "bot was deleted");
            let mut snapshot = completed.result?;
            let text = format!("{} ({} bytes)", snapshot.meta.name, snapshot.meta.size);
            self.publish_file_message(turn, text, std::slice::from_mut(&mut snapshot))
        })();
        self.file_share_event(
            &completed.lane.chat,
            if result.is_ok() { "published" } else { "failed" },
            if result.is_ok() { "none" } else { "publication" },
        );
        let _ = completed.reply.send(result);
    }
}
