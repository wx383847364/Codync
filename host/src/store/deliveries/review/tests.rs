#![allow(clippy::unwrap_used)]

use super::*;

/// 给验收存储验证提供真实群、负责人、制作人与独立验收人。
fn setup() -> (Store, Config) {
    let store = Store::open(std::path::Path::new(":memory:")).unwrap();
    for id in ["lead", "producer", "reviewer"] {
        let cfg = serde_json::from_value(json!({"id":id,"name":id,"cwd":std::env::temp_dir()})).unwrap();
        store.save_bot(&cfg).unwrap();
    }
    let cfg = serde_json::from_value(
        json!({"id":"g","name":"Review","kind":"group","members":["lead","producer","reviewer"]}),
    )
    .unwrap();
    store.save_bot(&cfg).unwrap();
    let cfg = Config {
        leader: "lead".into(),
        producers: BTreeSet::from(["producer".into()]),
        reviewer: "reviewer".into(),
        worktree: None,
        monitored: vec![],
    };
    store.set_review_config("g", Some(&cfg)).unwrap();
    (store, cfg)
}

/// 模拟真正的先领取、再提交开始边界，并取得代次。
fn start(store: &Store, delivery: &Delivery) -> Delivery {
    let bot = &delivery.target_bot_id;
    assert!(store.claim_delivery(&delivery.id, bot).unwrap().0.is_some());
    assert!(store.start_delivery(&delivery.id, bot).unwrap().0);
    store.delivery(&delivery.id).unwrap().unwrap()
}

/// 使用现有调度入口结算一个模型回合。
fn finish(store: &Store, delivery: &Delivery) {
    store.complete_delivery(&delivery.id, Status::NoReply, None, None, 1, &[]).unwrap();
}

/// 通过授权语句和基线事务派出实际制作投递。
fn registered_producer(store: &Store) -> Delivery {
    store.authorize_review("g", "nonce", "Deliver the registered work", false).unwrap();
    let lead = start(store, &store.queued_deliveries("g").unwrap()[0]);
    let (version, cfg, epoch) = store.review_registration(&lead, "producer").unwrap();
    let task = Task { producer: "producer".into(), checks: vec!["Check the output".into()], files: BTreeSet::new() };
    store.register_review(&lead, &version, &cfg, &task, epoch, Snapshot::default()).unwrap();
    assert!(store.queued_deliveries("g").unwrap().is_empty(), "派工必须等负责人的登记回合退出");
    finish(store, &lead);
    start(store, &store.queued_deliveries("g").unwrap()[0])
}

/// 验证封闭入口，普通群发言以及错误制作人均无登记能力。
#[test]
fn group_review_requires_explicit_user_authorization_and_distinct_roles() {
    let (store, mut cfg) = setup();
    cfg.producers = BTreeSet::from(["reviewer".into()]);
    assert!(store.set_review_config("g", Some(&cfg)).is_err());
    store.post_group("g", &json!({"text":"ordinary task"}), &["lead".into()]).unwrap();
    let lead = start(&store, &store.queued_deliveries("g").unwrap()[0]);
    assert!(store.review_registration(&lead, "producer").is_err());
    finish(&store, &lead);
    store.authorize_review("g", "nonce", "explicit task", false).unwrap();
    let lead = start(&store, &store.queued_deliveries("g").unwrap()[0]);
    assert!(store.review_registration(&lead, "reviewer").is_err());
}

/// 扫描失败、基线失效及越界都有正式阻塞结果，但验收人不会入队。
#[test]
fn group_review_never_enqueues_verification_for_a_failed_scan() {
    for category in ["scan_failed", "invalid_baseline", "out_of_scope"] {
        let (store, _) = setup();
        let producer = registered_producer(&store);
        let input = Submission { summary: "@reviewer finished".into(), evidence: vec![] };
        let result = store.submit_review(&producer, input.clone(), Err((category, "context".into()))).unwrap().0;
        let duplicate = store.submit_review(&producer, input, Ok((Snapshot::default(), vec![]))).unwrap();
        assert_eq!(result, duplicate.0);
        assert!(duplicate.1.is_empty());
        assert_eq!(result["status"], "blocked");
        finish(&store, &producer);
        let items = store.queued_deliveries("g").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].target_bot_id, "lead");
    }
}

/// Stop、退群和配置变更必须拦截旧执行，即使它仍持有扫描成功的结果。
#[test]
fn group_review_rejects_late_deliveries_after_stop_removal_or_config_change() {
    for reason in ["stop", "membership", "config"] {
        let (store, _) = setup();
        let producer = registered_producer(&store);
        match reason {
            "stop" => {
                store.cancel_deliveries("g", None, "stop").unwrap();
            }
            "membership" => {
                let mut room = store.bot("g").unwrap().unwrap().config;
                room.members.retain(|id| id != "reviewer");
                store.update_bot(&room).unwrap();
            }
            _ => {
                store.set_review_config("g", None).unwrap();
            }
        }
        let input = Submission { summary: "late".into(), evidence: vec![] };
        assert!(store.submit_review(&producer, input, Ok((Snapshot::default(), vec![]))).is_err());
        assert!(store.queued_deliveries("g").unwrap().is_empty());
    }
}

/// 清单策略属于用户的原始授权，回执重试不能升级为严格模式。
#[test]
fn group_review_nonce_cannot_switch_file_policy() {
    let (store, _) = setup();
    let first = store.authorize_review("g", "nonce", "Review this", false).unwrap();
    let retry = store.authorize_review("g", "nonce", "Review this", false).unwrap();
    assert_eq!(first.0.id, retry.0.id);
    assert!(store.authorize_review("g", "nonce", "Review this", true).is_err());
}

/// 同群成员可以查交付摘要，详细内容只注入指定验收人的回合。
#[test]
fn group_review_limits_material_to_its_reviewer() {
    let (store, _) = setup();
    let producer = registered_producer(&store);
    let input = Submission { summary: "Public summary".into(), evidence: vec![] };
    let result = store.submit_review(&producer, input, Ok((Snapshot::default(), vec![]))).unwrap().0;
    let id = result["deliveryId"].as_str().unwrap();
    let (public, _) = store.group_material(&producer.id, "producer", None, Some(id)).unwrap();
    assert!(public.contains("Public summary") && !public.contains("Check the output"));
    assert!(store.group_context(id, "producer").is_err());
    let reviewer = store.group_context(id, "reviewer").unwrap();
    assert!(reviewer.private_review.unwrap().contains("Check the output"));
}

/// 已进入验收队列的投递不在重启时重建，原身份和证据必须保留。
#[test]
fn group_review_recovery_keeps_the_same_queued_verification() {
    let (store, _) = setup();
    let producer = registered_producer(&store);
    let input = Submission { summary: "delivery".into(), evidence: vec![] };
    let reply = store.submit_review(&producer, input, Ok((Snapshot::default(), vec![]))).unwrap().0;
    assert!(store.queued_deliveries("g").unwrap().is_empty());
    store.recover_deliveries().unwrap();
    let queued = store.queued_deliveries("g").unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(reply["deliveryId"], queued[0].id);
}

/// 暂停恢复会更换实际回合代次，旧扫描结果无法抢先写入。
#[test]
fn group_review_ignores_a_scan_from_the_previous_pause_generation() {
    let (store, _) = setup();
    let producer = registered_producer(&store);
    let at = producer.started_at.unwrap();
    store.set_delivery_paused("g", &producer.id, at, true).unwrap().unwrap();
    let submit = || Submission { summary: "recovered delivery".into(), evidence: vec![] };
    assert!(store.submit_review(&producer, submit(), Ok((Snapshot::default(), vec![]))).is_err());
    store.set_delivery_paused("g", &producer.id, at, false).unwrap().unwrap();
    let resumed = start(&store, &producer);
    assert!(store.submit_review(&producer, submit(), Ok((Snapshot::default(), vec![]))).is_err());
    assert!(store.submit_review(&resumed, submit(), Ok((Snapshot::default(), vec![]))).is_ok());
}

/// 已提交的回执可以失联后取回，删除群会清理验收正文和状态。
#[test]
fn group_review_replays_receipts_and_clears_deleted_room_records() {
    let (store, _) = setup();
    let producer = registered_producer(&store);
    let input = Submission { summary: "delivery".into(), evidence: vec![] };
    let receipt = store.submit_review(&producer, input.clone(), Ok((Snapshot::default(), vec![]))).unwrap().0;
    finish(&store, &producer);
    let payload = serde_json::to_value(&input).unwrap();
    assert_eq!(
        store.review_receipt(&producer.id, "producer", None, crate::group_review::SUBMIT, payload.clone()).unwrap(),
        Some(receipt)
    );
    assert!(
        store.review_receipt(&producer.id, "reviewer", None, crate::group_review::SUBMIT, payload).unwrap().is_none()
    );
    let reviewer = store.queued_deliveries("g").unwrap().pop().unwrap();
    store.delete_bot("g").unwrap();
    assert!(store.authorize_review("g", "new", "task", false).is_err());
    assert!(store.delivery(&reviewer.id).unwrap().unwrap().body.is_none());
    assert!(store.review_for_delivery(&reviewer, true).is_err());
}
