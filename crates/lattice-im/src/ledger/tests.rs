// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};

use chrono::{TimeZone, Utc};
use lattice_ipc::{
    SessionId, StoreFormatStatus, StoreNoMigrationReason, StoreUpgradeFailureStage,
    StoreUpgradeResult, TurnId,
};

use super::{
    migrations::{self, VersionStep, VersionTransition},
    upgrade::{
        UpgradeFaultPoint, query_ledger_format, query_ledger_format_with_registry, upgrade_ledger,
        upgrade_ledger_with_registry, with_test_upgrade_faults,
    },
    *,
};
use crate::{
    identity::{new_session_id, new_turn_id},
    telegram::TELEGRAM_REDELIVERY_WINDOW,
};

#[tokio::test]
async fn ledger_roundtrips_phases_and_prunes_only_expired_delivered_entries() {
    let dir = tempfile::tempdir().expect("创建临时状态根应成功");
    let layout = StateLayout::in_state_root(dir.path());
    let base_time = Utc.with_ymd_and_hms(2026, 11, 14, 12, 0, 0).unwrap();

    let ledger = Ledger::open_and_prune(layout.clone(), base_time, TELEGRAM_REDELIVERY_WINDOW)
        .await
        .expect("首次打开缺失台账应视为空台账");

    let chat_a = ChatKey::from_platform_id("tg", "1001");
    let chat_b = ChatKey::from_platform_id("tg", "1002");
    let s_a = new_session_id();
    let s_b = new_session_id();

    let id_old_turn = InboundId::from_platform_id("tg", "1");
    let id_old_reset = InboundId::from_platform_id("tg", "2");
    let id_recent_turn = InboundId::from_platform_id("tg", "3");
    let id_registered = InboundId::from_platform_id("tg", "4");
    let id_accepted = InboundId::from_platform_id("tg", "5");

    let t_old = new_turn_id();
    let t_recent = new_turn_id();
    let t_reg = new_turn_id();
    let t_acc = new_turn_id();

    // 写入并推进到各自相位
    ledger
        .register_turn(
            id_old_turn.clone(),
            Vec::new(),
            chat_a.clone(),
            s_a,
            t_old,
            true,
            base_time,
        )
        .await
        .unwrap();
    ledger
        .mark_delivered(&id_old_turn, base_time - chrono::Duration::hours(25))
        .await
        .unwrap();

    ledger
        .record_reset(
            id_old_reset.clone(),
            chat_a.clone(),
            base_time - chrono::Duration::hours(24) - chrono::Duration::minutes(6),
        )
        .await
        .unwrap();
    assert_eq!(
        ledger.bound_session(&chat_a).await,
        None,
        "/new 应在同一次写入中清除 chat_a 绑定"
    );

    // 重新绑定 chat_a 与 chat_b
    ledger
        .register_turn(
            id_recent_turn.clone(),
            Vec::new(),
            chat_a.clone(),
            s_a,
            t_recent,
            true,
            base_time,
        )
        .await
        .unwrap();
    ledger
        .mark_delivered(&id_recent_turn, base_time - chrono::Duration::hours(24))
        .await
        .unwrap();

    ledger
        .register_turn(
            id_registered.clone(),
            Vec::new(),
            chat_a.clone(),
            s_a,
            t_reg,
            false,
            base_time,
        )
        .await
        .unwrap();
    ledger
        .register_turn(
            id_accepted.clone(),
            Vec::new(),
            chat_b.clone(),
            s_b,
            t_acc,
            true,
            base_time,
        )
        .await
        .unwrap();
    ledger.mark_accepted(&id_accepted).await.unwrap();

    // 核验磁盘文件权限为 0600，目录权限为 0700
    let im_dir_path = layout.lattice_root().join("im");
    let ledger_path = im_dir_path.join("ledger");
    assert_eq!(
        fs::metadata(&im_dir_path).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&ledger_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // 重新打开并触发滑动窗口清理（24h + 5m）
    let reopened = Ledger::open_and_prune(layout.clone(), base_time, TELEGRAM_REDELIVERY_WINDOW)
        .await
        .expect("重开台账并清理过期条目应成功");

    assert_eq!(
        reopened.inbound_record(&id_old_turn).await,
        None,
        "超过 24h+5m 的 DeliveredTurn 应被清理"
    );
    assert_eq!(
        reopened.inbound_record(&id_old_reset).await,
        None,
        "超过 24h+5m 的 DeliveredReset 应被清理"
    );
    assert!(
        matches!(
            reopened.inbound_record(&id_recent_turn).await,
            Some(InboundRecord::DeliveredTurn { .. })
        ),
        "24h+5m 窗口内的 Delivered 条目必须保留"
    );
    assert!(
        matches!(
            reopened.inbound_record(&id_registered).await,
            Some(InboundRecord::Registered { .. })
        ),
        "Registered 条目绝不能被窗口清理删除"
    );
    assert!(
        matches!(
            reopened.inbound_record(&id_accepted).await,
            Some(InboundRecord::Accepted { .. })
        ),
        "Accepted 条目绝不能被窗口清理删除"
    );
    assert_eq!(reopened.bound_session(&chat_a).await, Some(s_a));
    assert_eq!(reopened.bound_session(&chat_b).await, Some(s_b));
}

#[tokio::test]
async fn corrupt_or_unsupported_version_ledger_errors_without_overwriting_file() {
    let dir = tempfile::tempdir().expect("创建临时目录应成功");
    let layout = StateLayout::in_state_root(dir.path());
    let now = Utc::now();

    let im_dir = open_im_state_dir(&layout).expect("创建私有目录应成功");
    let sid = new_session_id();
    let tid = new_turn_id();

    let ledger_path = layout.lattice_root().join("im/ledger");

    // 合法 v1 台账与携带未知字段的高版本 v3 台账必须返回独立的 UnsupportedVersion，且绝不覆盖原文件
    let version_payloads = [
        (
            "空 v1 台账",
            1u32,
            r#"{"version":1,"bindings":{},"inbound":{}}"#.to_owned(),
            "im/ledger：台账格式过旧，请执行 `lattice im reload --upgrade-ledger` 或 `lattice daemon restart`",
        ),
        (
            "含条目合法 v1 台账",
            1u32,
            format!(
                r#"{{"version":1,"bindings":{{"tg:1":"{sid}"}},"inbound":{{"tg:1":{{"phase":"delivered","chat":"tg:1","session":"{sid}","turn":"{tid}","delivered_at":"2026-11-14T00:00:00Z"}}}}}}"#
            ),
            "im/ledger：台账格式过旧，请执行 `lattice im reload --upgrade-ledger` 或 `lattice daemon restart`",
        ),
        (
            "含新增顶层字段的高版本 v4 台账",
            4u32,
            r#"{"version":4,"bindings":{},"timezones":{},"inbound":{},"future_field":{"nested":true}}"#.to_owned(),
            "im/ledger：台账来自较新版本的 LATTICE，请安装最新版本的 LATTICE",
        ),
    ];
    for (label, found, raw, expected_display) in version_payloads {
        im_dir
            .replace(OsStr::new("ledger"), raw.as_bytes())
            .expect("写入版本测试载荷应成功");
        let err = Ledger::open_and_prune(layout.clone(), now, TELEGRAM_REDELIVERY_WINDOW)
            .await
            .err()
            .unwrap_or_else(|| panic!("{label} 必须返回 UnsupportedVersion 错误"));
        assert_eq!(
            err,
            LedgerError::UnsupportedVersion {
                found,
                supported: LEDGER_VERSION
            },
            "{label} 错误种类必须精确匹配 UnsupportedVersion"
        );
        assert_eq!(
            err.to_string(),
            expected_display,
            "{label} 面向用户的版本提示文案必须匹配规范"
        );
        let on_disk = fs::read_to_string(&ledger_path).unwrap();
        assert_eq!(on_disk, raw, "{label} 报错后不得覆盖磁盘原有台账内容");
    }

    let invalid_payloads = [
        ("语法损坏", "{broken".to_owned()),
        (
            "缺少 version 字段",
            r#"{"bindings":{},"inbound":{}}"#.to_owned(),
        ),
        (
            "负数 version",
            r#"{"version":-1,"bindings":{},"inbound":{}}"#.to_owned(),
        ),
        (
            "顶层重复键",
            r#"{"version":3,"version":3,"bindings":{},"timezones":{},"inbound":{}}"#.to_owned(),
        ),
        (
            "未知顶层字段",
            r#"{"version":3,"bindings":{},"timezones":{},"inbound":{},"extra":1}"#.to_owned(),
        ),
        (
            "缺少 timezones 字段",
            r#"{"version":3,"bindings":{},"inbound":{}}"#.to_owned(),
        ),
        (
            "末尾多余尾随字节",
            r#"{"version":3,"bindings":{},"timezones":{},"inbound":{}} trailing"#.to_owned(),
        ),
        (
            "重复绑定键",
            format!(
                r#"{{"version":3,"bindings":{{"tg:1":"{sid}","tg:1":"{sid}"}},"timezones":{{}},"inbound":{{}}}}"#
            ),
        ),
        (
            "重复时区键",
            r#"{"version":3,"bindings":{},"timezones":{"tg:1":"UTC","tg:1":"Asia/Shanghai"},"inbound":{}}"#.to_owned(),
        ),
        (
            "非法 IANA 时区名",
            r#"{"version":3,"bindings":{},"timezones":{"tg:1":"Mars/Olympus"},"inbound":{}}"#.to_owned(),
        ),
        (
            "registered 缺 turn",
            format!(
                r#"{{"version":3,"bindings":{{}},"timezones":{{}},"inbound":{{"tg:1":{{"phase":"registered","chat":"tg:1","session":"{sid}"}}}}}}"#
            ),
        ),
        (
            "accepted 含 delivered_at",
            format!(
                r#"{{"version":3,"bindings":{{}},"timezones":{{}},"inbound":{{"tg:1":{{"phase":"accepted","chat":"tg:1","session":"{sid}","turn":"{tid}","delivered_at":"2026-11-14T00:00:00Z"}}}}}}"#
            ),
        ),
        (
            "delivered 只有 session 无 turn",
            format!(
                r#"{{"version":3,"bindings":{{}},"timezones":{{}},"inbound":{{"tg:1":{{"phase":"delivered","chat":"tg:1","session":"{sid}","delivered_at":"2026-11-14T00:00:00Z"}}}}}}"#
            ),
        ),
        (
            "merged 缺 session",
            format!(
                r#"{{"version":3,"bindings":{{}},"timezones":{{}},"inbound":{{"tg:1":{{"phase":"merged","chat":"tg:1","turn":"{tid}","delivered_at":"2026-11-14T00:00:00Z"}}}}}}"#
            ),
        ),
        (
            "merged 缺 turn",
            format!(
                r#"{{"version":3,"bindings":{{}},"timezones":{{}},"inbound":{{"tg:1":{{"phase":"merged","chat":"tg:1","session":"{sid}","delivered_at":"2026-11-14T00:00:00Z"}}}}}}"#
            ),
        ),
        (
            "merged 缺 delivered_at",
            format!(
                r#"{{"version":3,"bindings":{{}},"timezones":{{}},"inbound":{{"tg:1":{{"phase":"merged","chat":"tg:1","session":"{sid}","turn":"{tid}"}}}}}}"#
            ),
        ),
        (
            "merged 含未知字段",
            format!(
                r#"{{"version":3,"bindings":{{}},"timezones":{{}},"inbound":{{"tg:1":{{"phase":"merged","chat":"tg:1","session":"{sid}","turn":"{tid}","delivered_at":"2026-11-14T00:00:00Z","extra":true}}}}}}"#
            ),
        ),
    ];

    for (label, raw) in invalid_payloads {
        im_dir
            .replace(OsStr::new("ledger"), raw.as_bytes())
            .expect("写入测试载荷应成功");
        let err = Ledger::open_and_prune(layout.clone(), now, TELEGRAM_REDELIVERY_WINDOW)
            .await
            .err()
            .unwrap_or_else(|| panic!("{label} 必须返回损坏错误"));
        assert!(
            matches!(err, LedgerError::Corrupt(_)),
            "{label} 应归类为 Corrupt，实际: {err:?}"
        );
        let on_disk = fs::read_to_string(&ledger_path).unwrap();
        assert_eq!(on_disk, raw, "{label} 报错后不得覆盖磁盘原有台账内容");
    }
}

#[tokio::test]
async fn mutate_prunes_expired_delivered_near_cap_and_never_publishes_unreadable_ledger() {
    let dir = tempfile::tempdir().expect("创建临时目录应成功");
    let layout = StateLayout::in_state_root(dir.path());
    let cap_bytes = 900;

    let ledger = Ledger::open_and_prune_with_limit(
        layout.clone(),
        Utc::now(),
        TELEGRAM_REDELIVERY_WINDOW,
        cap_bytes,
    )
    .await
    .expect("初始化受限台账应成功");

    let chat = ChatKey::from_platform_id("tg", "77");
    let sid = new_session_id();
    let expired_time = Utc::now() - chrono::Duration::hours(30);

    for idx in 1..=3 {
        let id = InboundId::from_platform_id("tg", &format!("old-{idx}"));
        ledger
            .register_turn(
                id.clone(),
                Vec::new(),
                chat.clone(),
                sid,
                new_turn_id(),
                idx == 1,
                expired_time,
            )
            .await
            .unwrap();
        ledger.mark_delivered(&id, expired_time).await.unwrap();
    }

    let fresh_id = InboundId::from_platform_id("tg", "fresh-1");
    ledger
        .register_turn(
            fresh_id.clone(),
            Vec::new(),
            chat.clone(),
            sid,
            new_turn_id(),
            false,
            Utc::now(),
        )
        .await
        .expect("清理过期 Delivered 后新写入应成功落盘");
    assert_eq!(
        ledger
            .inbound_record(&InboundId::from_platform_id("tg", "old-1"))
            .await,
        None,
        "触发大小上限时应自动清理过期 Delivered 条目"
    );

    let mut hit_cap = false;
    for idx in 2..=20 {
        let id = InboundId::from_platform_id("tg", &format!("active-{idx}"));
        match ledger
            .register_turn(
                id,
                Vec::new(),
                chat.clone(),
                sid,
                new_turn_id(),
                false,
                Utc::now(),
            )
            .await
        {
            Ok(()) => {}
            Err(LedgerError::InvalidFile(_)) => {
                hit_cap = true;
                break;
            }
            Err(other) => panic!("超限应返回 InvalidFile，实际: {other:?}"),
        }
    }
    assert!(hit_cap, "未决记录持续累积超过上限时必须拒绝发布");

    let reopened = Ledger::open_and_prune_with_limit(
        layout,
        Utc::now(),
        TELEGRAM_REDELIVERY_WINDOW,
        cap_bytes,
    )
    .await
    .expect("拒绝超限写入后磁盘上的台账文件必须仍能被同上限正常读取");
    assert!(
        matches!(
            reopened.inbound_record(&fresh_id).await,
            Some(InboundRecord::Registered { .. })
        ),
        "超限写入失败前的已提交记录必须完好保留"
    );
}

#[tokio::test]
async fn register_turn_roundtrips_album_group_skips_merged_in_pending_and_enforces_phase_rules() {
    let dir = tempfile::tempdir().expect("创建临时状态根应成功");
    let layout = StateLayout::in_state_root(dir.path());
    let base_time = Utc.with_ymd_and_hms(2026, 11, 14, 15, 0, 0).unwrap();

    let ledger = Ledger::open_and_prune(layout.clone(), base_time, TELEGRAM_REDELIVERY_WINDOW)
        .await
        .expect("初始化空台账应成功");

    let chat_album = ChatKey::from_platform_id("tg", "2001");
    let chat_single = ChatKey::from_platform_id("tg", "2002");
    let s_album = new_session_id();
    let s_single = new_session_id();
    let t_album = new_turn_id();
    let t_single = new_turn_id();

    let p_album = InboundId::from_platform_id("tg", "101");
    let m_album_1 = InboundId::from_platform_id("tg", "102");
    let m_album_2 = InboundId::from_platform_id("tg", "103");
    let id_single = InboundId::from_platform_id("tg", "104");
    let id_reset = InboundId::from_platform_id("tg", "105");

    let dup_with_primary = ledger
        .register_turn(
            p_album.clone(),
            vec![m_album_1.clone(), p_album.clone()],
            chat_album.clone(),
            s_album,
            t_album,
            true,
            base_time,
        )
        .await
        .expect_err("merged 含首条相同标识时必须拒绝");
    assert!(matches!(dup_with_primary, LedgerError::Corrupt(_)));
    assert_eq!(ledger.bound_session(&chat_album).await, None);
    assert_eq!(ledger.inbound_record(&p_album).await, None);
    assert_eq!(ledger.inbound_record(&m_album_1).await, None);

    let dup_in_merged = ledger
        .register_turn(
            p_album.clone(),
            vec![m_album_1.clone(), m_album_1.clone()],
            chat_album.clone(),
            s_album,
            t_album,
            true,
            base_time,
        )
        .await
        .expect_err("merged 内部包含重复标识时必须拒绝");
    assert!(matches!(dup_in_merged, LedgerError::Corrupt(_)));
    assert_eq!(ledger.bound_session(&chat_album).await, None);

    ledger
        .register_turn(
            p_album.clone(),
            vec![m_album_1.clone(), m_album_2.clone()],
            chat_album.clone(),
            s_album,
            t_album,
            true,
            base_time,
        )
        .await
        .expect("相册整组原子登记应成功");

    ledger
        .register_turn(
            id_single.clone(),
            Vec::new(),
            chat_single.clone(),
            s_single,
            t_single,
            true,
            base_time,
        )
        .await
        .expect("单条消息登记应成功");
    ledger
        .mark_delivered(&id_single, base_time)
        .await
        .expect("推进单条消息至 DeliveredTurn 应成功");
    ledger
        .record_reset(
            id_reset.clone(),
            ChatKey::from_platform_id("tg", "2003"),
            base_time,
        )
        .await
        .expect("登记重置条目应成功");

    let raw_json = fs::read_to_string(layout.lattice_root().join("im/ledger")).unwrap();
    assert!(
        raw_json.contains("\"version\": 3"),
        "落盘版本号必须为 3: {raw_json}"
    );
    assert!(
        raw_json.contains("\"phase\": \"merged\""),
        "落盘条目必须使用 merged 相位标签: {raw_json}"
    );

    let reopened = Ledger::open_and_prune(layout.clone(), base_time, TELEGRAM_REDELIVERY_WINDOW)
        .await
        .expect("重开 v2 台账应成功");

    assert_eq!(reopened.bound_session(&chat_album).await, Some(s_album));
    assert_eq!(reopened.bound_session(&chat_single).await, Some(s_single));
    assert_eq!(
        reopened.inbound_record(&p_album).await,
        Some(InboundRecord::Registered {
            chat: chat_album.clone(),
            session: s_album,
            turn: t_album,
        })
    );
    for mid in [&m_album_1, &m_album_2] {
        assert_eq!(
            reopened.inbound_record(mid).await,
            Some(InboundRecord::Merged {
                chat: chat_album.clone(),
                session: s_album,
                turn: t_album,
                delivered_at: base_time,
            })
        );
    }

    let pending = reopened.pending_records().await;
    assert_eq!(
        pending,
        vec![(
            p_album.clone(),
            InboundRecord::Registered {
                chat: chat_album.clone(),
                session: s_album,
                turn: t_album,
            }
        )],
        "pending_records 只能返回首条 Registered（跳过 Merged、DeliveredTurn、DeliveredReset）"
    );

    let accept_err = reopened
        .mark_accepted(&m_album_1)
        .await
        .expect_err("Merged 条目不得推进为 Accepted");
    assert_eq!(
        accept_err,
        LedgerError::Corrupt("已合并条目无法推进为 Accepted")
    );
    reopened
        .mark_delivered(&m_album_1, base_time + chrono::Duration::minutes(10))
        .await
        .expect("Merged 条目调用 mark_delivered 应按终态幂等成功");
    assert_eq!(
        reopened.inbound_record(&m_album_1).await,
        Some(InboundRecord::Merged {
            chat: chat_album,
            session: s_album,
            turn: t_album,
            delivered_at: base_time,
        }),
        "mark_delivered 幂等返回后应保持原 Merged 记录不变"
    );
}

#[tokio::test]
async fn register_turn_rejects_overwriting_existing_inbound_entries_preserving_snapshot_and_disk() {
    let dir = tempfile::tempdir().expect("创建临时状态根应成功");
    let layout = StateLayout::in_state_root(dir.path());
    let base_time = Utc.with_ymd_and_hms(2026, 11, 14, 15, 30, 0).unwrap();

    let ledger = Ledger::open_and_prune(layout.clone(), base_time, TELEGRAM_REDELIVERY_WINDOW)
        .await
        .expect("初始化空台账应成功");

    let chat_orig = ChatKey::from_platform_id("tg", "2101");
    let chat_other = ChatKey::from_platform_id("tg", "2102");
    let sid_orig = new_session_id();
    let sid_intruder = new_session_id();

    let id_reg = InboundId::from_platform_id("tg", "r-1");
    let id_merged = InboundId::from_platform_id("tg", "r-2");
    let id_acc = InboundId::from_platform_id("tg", "r-3");
    let id_del = InboundId::from_platform_id("tg", "r-4");

    let t_reg = new_turn_id();
    let t_acc = new_turn_id();
    let t_del = new_turn_id();

    ledger
        .register_turn(
            id_reg.clone(),
            vec![id_merged.clone()],
            chat_orig.clone(),
            sid_orig,
            t_reg,
            true,
            base_time,
        )
        .await
        .unwrap();
    ledger
        .register_turn(
            id_acc.clone(),
            Vec::new(),
            chat_orig.clone(),
            sid_orig,
            t_acc,
            false,
            base_time,
        )
        .await
        .unwrap();
    ledger.mark_accepted(&id_acc).await.unwrap();
    ledger
        .register_turn(
            id_del.clone(),
            Vec::new(),
            chat_orig.clone(),
            sid_orig,
            t_del,
            false,
            base_time,
        )
        .await
        .unwrap();
    ledger.mark_delivered(&id_del, base_time).await.unwrap();

    let ledger_path = layout.lattice_root().join("im/ledger");
    let disk_before = fs::read(&ledger_path).expect("读取初始台账字节应成功");

    for (phase_label, existing_id) in [
        ("Registered", &id_reg),
        ("Accepted", &id_acc),
        ("Merged", &id_merged),
        ("DeliveredTurn", &id_del),
    ] {
        let expected_record = ledger
            .inbound_record(existing_id)
            .await
            .expect("既有条目应存在");
        let fresh_companion = InboundId::from_platform_id("tg", &format!("fresh-{phase_label}"));

        let err_as_primary = ledger
            .register_turn(
                existing_id.clone(),
                vec![fresh_companion.clone()],
                chat_orig.clone(),
                sid_intruder,
                new_turn_id(),
                true,
                base_time + chrono::Duration::minutes(5),
            )
            .await
            .expect_err("已存在入站条目作为 primary 时必须拒绝覆盖");
        assert_eq!(
            err_as_primary,
            LedgerError::Corrupt("整组登记包含台账中已存在的入站事件标识"),
            "{phase_label} 作为 primary 冲突时错误信息必须匹配"
        );

        let err_in_merged = ledger
            .register_turn(
                fresh_companion.clone(),
                vec![existing_id.clone()],
                chat_other.clone(),
                sid_intruder,
                new_turn_id(),
                true,
                base_time + chrono::Duration::minutes(5),
            )
            .await
            .expect_err("已存在入站条目出现在 merged 中时必须拒绝覆盖");
        assert_eq!(
            err_in_merged,
            LedgerError::Corrupt("整组登记包含台账中已存在的入站事件标识"),
            "{phase_label} 出现在 merged 冲突时错误信息必须匹配"
        );

        assert_eq!(
            ledger.bound_session(&chat_orig).await,
            Some(sid_orig),
            "{phase_label} 拒绝覆盖后原有会话绑定必须保持不变"
        );
        assert_eq!(
            ledger.bound_session(&chat_other).await,
            None,
            "{phase_label} 拒绝覆盖后不得写入新对话绑定"
        );
        assert_eq!(
            ledger.inbound_record(existing_id).await,
            Some(expected_record),
            "{phase_label} 拒绝覆盖后原有入站记录必须保持原样"
        );
        assert_eq!(
            ledger.inbound_record(&fresh_companion).await,
            None,
            "{phase_label} 拒绝覆盖后同批新 ID 不得残留于内存中"
        );
        assert_eq!(
            fs::read(&ledger_path).unwrap(),
            disk_before,
            "{phase_label} 拒绝覆盖后磁盘台账文件必须保持原样"
        );
    }
}

#[tokio::test]
async fn album_register_turn_rolls_back_atomically_on_transient_fault_closed_latch_or_cap_overflow()
{
    let dir = tempfile::tempdir().expect("创建临时状态根应成功");
    let layout = StateLayout::in_state_root(dir.path());
    let now = Utc.with_ymd_and_hms(2026, 11, 14, 16, 0, 0).unwrap();

    let ledger = Ledger::open_and_prune(layout.clone(), now, TELEGRAM_REDELIVERY_WINDOW)
        .await
        .expect("初始化默认上限台账应成功");

    let chat = ChatKey::from_platform_id("tg", "3001");
    let sid = new_session_id();
    let tid = new_turn_id();
    let p_id = InboundId::from_platform_id("tg", "201");
    let m_id_1 = InboundId::from_platform_id("tg", "202");
    let m_id_2 = InboundId::from_platform_id("tg", "203");

    let hit_rx =
        arm_transient_write_error_for_test(layout.lattice_root().to_path_buf(), m_id_2.clone());
    let io_err = ledger
        .register_turn(
            p_id.clone(),
            vec![m_id_1.clone(), m_id_2.clone()],
            chat.clone(),
            sid,
            tid,
            true,
            now,
        )
        .await
        .expect_err("注入临时写入故障时整组登记必须返回错误");
    hit_rx.await.expect("故障注入通道应被触发");
    assert!(matches!(io_err, LedgerError::Io(_)));
    assert_eq!(
        ledger.bound_session(&chat).await,
        None,
        "写故障后内存中不得残留半绑定"
    );
    for id in [&p_id, &m_id_1, &m_id_2] {
        assert_eq!(
            ledger.inbound_record(id).await,
            None,
            "写故障后内存中不得残留半组条目: {id}"
        );
    }

    let ledger_capped =
        Ledger::open_and_prune_with_limit(layout.clone(), now, TELEGRAM_REDELIVERY_WINDOW, 450)
            .await
            .expect("初始化受限上限台账应成功");
    let cap_err = ledger_capped
        .register_turn(
            p_id.clone(),
            vec![m_id_1.clone(), m_id_2.clone()],
            chat.clone(),
            sid,
            tid,
            true,
            now,
        )
        .await
        .expect_err("整组序列化超出大小上限时必须拒绝落盘");
    assert!(matches!(cap_err, LedgerError::InvalidFile(_)));
    assert_eq!(ledger_capped.bound_session(&chat).await, None);
    for id in [&p_id, &m_id_1, &m_id_2] {
        assert_eq!(ledger_capped.inbound_record(id).await, None);
    }

    let latch2 = LedgerPublicationLatch::new();
    let ledger2 = Ledger::open_and_prune_with_latch(
        layout.clone(),
        now,
        TELEGRAM_REDELIVERY_WINDOW,
        latch2.clone(),
    )
    .await
    .expect("重开默认上限台账应成功");
    latch2.close();
    let closed_err = ledger2
        .register_turn(
            p_id.clone(),
            vec![m_id_1.clone()],
            chat.clone(),
            sid,
            tid,
            true,
            now,
        )
        .await
        .expect_err("门闩关闭后整组登记必须返回 PublicationClosed");
    assert_eq!(closed_err, LedgerError::PublicationClosed);
    assert_eq!(ledger2.bound_session(&chat).await, None);
    assert_eq!(ledger2.inbound_record(&p_id).await, None);
    assert_eq!(ledger2.inbound_record(&m_id_1).await, None);

    let reopened = Ledger::open_and_prune(layout, now, TELEGRAM_REDELIVERY_WINDOW)
        .await
        .expect("重开磁盘台账应成功");
    assert_eq!(reopened.bound_session(&chat).await, None);
    for id in [&p_id, &m_id_1, &m_id_2] {
        assert_eq!(reopened.inbound_record(id).await, None);
    }
}

#[tokio::test]
async fn concurrent_writes_preserve_all_records_and_reads_never_block_on_replace_gate() {
    let dir = tempfile::tempdir().expect("创建临时状态根应成功");
    let layout = StateLayout::in_state_root(dir.path());
    let now = Utc.with_ymd_and_hms(2026, 11, 14, 17, 0, 0).unwrap();

    let ledger = Ledger::open_and_prune(layout.clone(), now, TELEGRAM_REDELIVERY_WINDOW)
        .await
        .expect("初始化台账应成功");

    let chat_seed = ChatKey::from_platform_id("tg", "4000");
    let sid_seed = new_session_id();
    let id_seed = InboundId::from_platform_id("tg", "seed-0");
    ledger
        .register_turn(
            id_seed.clone(),
            Vec::new(),
            chat_seed.clone(),
            sid_seed,
            new_turn_id(),
            true,
            now,
        )
        .await
        .expect("写入初始已提交记录应成功");

    let (entered_rx, release_tx, _finished_rx) =
        arm_replace_gate_for_test(layout.lattice_root().to_path_buf());

    let chat_w1 = ChatKey::from_platform_id("tg", "4001");
    let sid_w1 = new_session_id();
    let tid_w1 = new_turn_id();
    let id_w1_p = InboundId::from_platform_id("tg", "w1-p");
    let id_w1_m = InboundId::from_platform_id("tg", "w1-m");

    let ledger_w1 = ledger.clone();
    let chat_w1_clone = chat_w1.clone();
    let id_w1_p_clone = id_w1_p.clone();
    let id_w1_m_clone = id_w1_m.clone();
    let w1_handle = tokio::spawn(async move {
        ledger_w1
            .register_turn(
                id_w1_p_clone,
                vec![id_w1_m_clone],
                chat_w1_clone,
                sid_w1,
                tid_w1,
                true,
                now,
            )
            .await
    });

    entered_rx
        .await
        .expect("第 1 个写任务应进入 TEST_REPLACE_GATES 阻塞点");

    let mut concurrent_handles = Vec::new();
    let mut expected_ids = Vec::new();
    for idx in 2..=6 {
        let l = ledger.clone();
        let c = ChatKey::from_platform_id("tg", &format!("400{idx}"));
        let s = new_session_id();
        let t = new_turn_id();
        let p = InboundId::from_platform_id("tg", &format!("w{idx}-p"));
        let m = InboundId::from_platform_id("tg", &format!("w{idx}-m"));
        expected_ids.push((c.clone(), s, p.clone(), m.clone()));
        concurrent_handles.push(tokio::spawn(async move {
            l.register_turn(p, vec![m], c, s, t, true, now).await
        }));
    }
    tokio::task::yield_now().await;

    let read_timeout = std::time::Duration::from_millis(200);
    let seed_rec = tokio::time::timeout(read_timeout, ledger.inbound_record(&id_seed))
        .await
        .expect("写盘阻塞期间读取已提交条目不得超时");
    assert!(matches!(seed_rec, Some(InboundRecord::Registered { .. })));

    let uncommitted_p = tokio::time::timeout(read_timeout, ledger.inbound_record(&id_w1_p))
        .await
        .expect("写盘阻塞期间查询在途未提交首条不得超时");
    assert_eq!(
        uncommitted_p, None,
        "磁盘原子替换完成前，在途首条记录不得提前暴露于快照中"
    );

    let uncommitted_m = tokio::time::timeout(read_timeout, ledger.inbound_record(&id_w1_m))
        .await
        .expect("写盘阻塞期间查询在途未提交合并条目不得超时");
    assert_eq!(uncommitted_m, None);

    let seed_bound = tokio::time::timeout(read_timeout, ledger.bound_session(&chat_seed))
        .await
        .expect("写盘阻塞期间读取已提交绑定不得超时");
    assert_eq!(seed_bound, Some(sid_seed));

    let uncommitted_bound = tokio::time::timeout(read_timeout, ledger.bound_session(&chat_w1))
        .await
        .expect("写盘阻塞期间读取未提交绑定不得超时");
    assert_eq!(uncommitted_bound, None);

    let pending_during_gate = tokio::time::timeout(read_timeout, ledger.pending_records())
        .await
        .expect("写盘阻塞期间读取 pending_records 不得超时");
    assert_eq!(pending_during_gate.len(), 1);

    release_tx.send(()).expect("放行替换闸门应成功");
    w1_handle
        .await
        .expect("第 1 个写任务不应 panic")
        .expect("第 1 个写任务落盘应成功");

    assert!(matches!(
        ledger.inbound_record(&id_w1_p).await,
        Some(InboundRecord::Registered { .. })
    ));
    assert!(matches!(
        ledger.inbound_record(&id_w1_m).await,
        Some(InboundRecord::Merged { .. })
    ));
    assert_eq!(ledger.bound_session(&chat_w1).await, Some(sid_w1));

    for handle in concurrent_handles {
        handle
            .await
            .expect("并发写任务不应 panic")
            .expect("并发写任务落盘应成功");
    }

    let reopened = Ledger::open_and_prune(layout, now, TELEGRAM_REDELIVERY_WINDOW)
        .await
        .expect("并发写入完成后重开台账应成功");
    assert_eq!(reopened.bound_session(&chat_seed).await, Some(sid_seed));
    assert_eq!(reopened.bound_session(&chat_w1).await, Some(sid_w1));
    assert!(reopened.inbound_record(&id_seed).await.is_some());
    assert!(reopened.inbound_record(&id_w1_p).await.is_some());
    assert!(reopened.inbound_record(&id_w1_m).await.is_some());
    for (chat, sid, p, m) in expected_ids {
        assert_eq!(
            ledger.bound_session(&chat).await,
            Some(sid),
            "内存快照不得丢失并发绑定 {chat}"
        );
        assert_eq!(
            reopened.bound_session(&chat).await,
            Some(sid),
            "磁盘重开不得丢失并发绑定 {chat}"
        );
        assert!(
            matches!(
                reopened.inbound_record(&p).await,
                Some(InboundRecord::Registered { .. })
            ),
            "磁盘重开不得丢失并发首条记录 {p}"
        );
        assert!(
            matches!(
                reopened.inbound_record(&m).await,
                Some(InboundRecord::Merged { .. })
            ),
            "磁盘重开不得丢失并发合并记录 {m}"
        );
    }
}

#[tokio::test]
async fn merged_entries_obey_exact_window_and_active_turn_retention_on_startup_and_near_cap_prune()
{
    let dir = tempfile::tempdir().expect("创建临时状态根应成功");
    let layout = StateLayout::in_state_root(dir.path());
    let base_time = Utc.with_ymd_and_hms(2026, 11, 15, 12, 0, 0).unwrap();
    let exact_boundary = base_time - TELEGRAM_REDELIVERY_WINDOW;
    let expired_by_1s = exact_boundary - chrono::Duration::seconds(1);

    let ledger = Ledger::open_and_prune(
        layout.clone(),
        base_time - chrono::Duration::hours(30),
        TELEGRAM_REDELIVERY_WINDOW,
    )
    .await
    .expect("初始化台账应成功");

    let chat = ChatKey::from_platform_id("tg", "5001");
    let sid = new_session_id();

    let t_exact = new_turn_id();
    let p_exact = InboundId::from_platform_id("tg", "501");
    let m_exact = InboundId::from_platform_id("tg", "502");
    ledger
        .register_turn(
            p_exact.clone(),
            vec![m_exact.clone()],
            chat.clone(),
            sid,
            t_exact,
            true,
            exact_boundary,
        )
        .await
        .unwrap();
    ledger
        .mark_delivered(&p_exact, expired_by_1s)
        .await
        .unwrap();

    let t_reg = new_turn_id();
    let p_reg = InboundId::from_platform_id("tg", "503");
    let m_reg = InboundId::from_platform_id("tg", "504");
    ledger
        .register_turn(
            p_reg.clone(),
            vec![m_reg.clone()],
            chat.clone(),
            sid,
            t_reg,
            false,
            expired_by_1s,
        )
        .await
        .unwrap();

    let t_acc = new_turn_id();
    let p_acc = InboundId::from_platform_id("tg", "505");
    let m_acc = InboundId::from_platform_id("tg", "506");
    ledger
        .register_turn(
            p_acc.clone(),
            vec![m_acc.clone()],
            chat.clone(),
            sid,
            t_acc,
            false,
            expired_by_1s,
        )
        .await
        .unwrap();
    ledger.mark_accepted(&p_acc).await.unwrap();

    let t_done = new_turn_id();
    let p_done = InboundId::from_platform_id("tg", "507");
    let m_done = InboundId::from_platform_id("tg", "508");
    ledger
        .register_turn(
            p_done.clone(),
            vec![m_done.clone()],
            chat.clone(),
            sid,
            t_done,
            false,
            expired_by_1s,
        )
        .await
        .unwrap();
    ledger
        .mark_delivered(&p_done, base_time - chrono::Duration::minutes(1))
        .await
        .unwrap();

    let reopened = Ledger::open_and_prune(layout.clone(), base_time, TELEGRAM_REDELIVERY_WINDOW)
        .await
        .expect("重开并执行启动期窗口清理应成功");

    assert_eq!(reopened.inbound_record(&p_exact).await, None);
    assert!(matches!(
        reopened.inbound_record(&m_exact).await,
        Some(InboundRecord::Merged { .. })
    ));
    assert!(matches!(
        reopened.inbound_record(&m_reg).await,
        Some(InboundRecord::Merged { .. })
    ));
    assert!(matches!(
        reopened.inbound_record(&m_acc).await,
        Some(InboundRecord::Merged { .. })
    ));
    assert!(matches!(
        reopened.inbound_record(&p_done).await,
        Some(InboundRecord::DeliveredTurn { .. })
    ));
    assert_eq!(reopened.inbound_record(&m_done).await, None);

    let dir_cap = tempfile::tempdir().expect("创建受限台账临时目录应成功");
    let layout_cap = StateLayout::in_state_root(dir_cap.path());
    let cap_bytes = 1250;
    let ledger_cap = Ledger::open_and_prune_with_limit(
        layout_cap,
        Utc::now(),
        TELEGRAM_REDELIVERY_WINDOW,
        cap_bytes,
    )
    .await
    .expect("初始化受限台账应成功");

    let old_wall = Utc::now() - chrono::Duration::hours(30);
    let p_cap_done = InboundId::from_platform_id("tg", "601");
    let m_cap_done = InboundId::from_platform_id("tg", "602");
    ledger_cap
        .register_turn(
            p_cap_done.clone(),
            vec![m_cap_done.clone()],
            chat.clone(),
            sid,
            new_turn_id(),
            true,
            old_wall,
        )
        .await
        .unwrap();
    ledger_cap
        .mark_delivered(&p_cap_done, old_wall)
        .await
        .unwrap();

    let p_cap_active = InboundId::from_platform_id("tg", "603");
    let m_cap_active = InboundId::from_platform_id("tg", "604");
    ledger_cap
        .register_turn(
            p_cap_active.clone(),
            vec![m_cap_active.clone()],
            chat.clone(),
            sid,
            new_turn_id(),
            false,
            old_wall,
        )
        .await
        .unwrap();
    ledger_cap.mark_accepted(&p_cap_active).await.unwrap();

    let p_cap_fresh = InboundId::from_platform_id("tg", "605");
    let m_cap_fresh = InboundId::from_platform_id("tg", "606");
    ledger_cap
        .register_turn(
            p_cap_fresh.clone(),
            vec![m_cap_fresh.clone()],
            chat,
            sid,
            new_turn_id(),
            false,
            Utc::now(),
        )
        .await
        .expect("逼近上限写前清理过期 DeliveredTurn 与关联 Merged 后应写入成功");

    assert_eq!(ledger_cap.inbound_record(&p_cap_done).await, None);
    assert_eq!(ledger_cap.inbound_record(&m_cap_done).await, None);
    assert!(matches!(
        ledger_cap.inbound_record(&m_cap_active).await,
        Some(InboundRecord::Merged { .. })
    ));
    assert!(matches!(
        ledger_cap.inbound_record(&m_cap_fresh).await,
        Some(InboundRecord::Merged { .. })
    ));
}

#[tokio::test]
async fn mark_delivered_failure_preserves_accepted_in_memory_and_on_disk_until_write_succeeds() {
    let dir = tempfile::tempdir().expect("创建临时状态根应成功");
    let layout = StateLayout::in_state_root(dir.path());
    let now = Utc.with_ymd_and_hms(2026, 11, 14, 18, 0, 0).unwrap();

    let ledger = Ledger::open_and_prune(layout.clone(), now, TELEGRAM_REDELIVERY_WINDOW)
        .await
        .expect("初始化台账应成功");
    let chat = ChatKey::from_platform_id("tg", "5001");
    let sid = new_session_id();
    let tid = new_turn_id();
    let inbound_id = InboundId::from_platform_id("tg", "701");

    ledger
        .register_turn(
            inbound_id.clone(),
            Vec::new(),
            chat.clone(),
            sid,
            tid,
            true,
            now,
        )
        .await
        .expect("登记 Registered 应成功");
    ledger
        .mark_accepted(&inbound_id)
        .await
        .expect("推进 Accepted 应成功");

    let im_dir_path = layout.lattice_root().join("im");
    fs::set_permissions(&im_dir_path, fs::Permissions::from_mode(0o755))
        .expect("放宽 im 目录权限以制造真实落盘拒写应成功");

    let delivered_at = now + chrono::Duration::seconds(10);
    let err = ledger
        .mark_delivered(&inbound_id, delivered_at)
        .await
        .expect_err("im 目录权限不合规时 mark_delivered 必须返回错误");
    assert!(matches!(err, LedgerError::InvalidFile(_)));
    assert_eq!(
        ledger.inbound_record(&inbound_id).await,
        Some(InboundRecord::Accepted {
            chat: chat.clone(),
            session: sid,
            turn: tid,
        })
    );

    fs::set_permissions(&im_dir_path, fs::Permissions::from_mode(0o700))
        .expect("恢复 im 目录 0700 权限应成功");
    let reopened_before_retry =
        Ledger::open_and_prune(layout.clone(), now, TELEGRAM_REDELIVERY_WINDOW)
            .await
            .expect("恢复目录权限后重开台账应成功");
    assert_eq!(
        reopened_before_retry.inbound_record(&inbound_id).await,
        Some(InboundRecord::Accepted {
            chat: chat.clone(),
            session: sid,
            turn: tid,
        })
    );

    ledger
        .mark_delivered(&inbound_id, delivered_at)
        .await
        .expect("恢复 0700 权限后重试 mark_delivered 应落盘成功");
    assert_eq!(
        ledger.inbound_record(&inbound_id).await,
        Some(InboundRecord::DeliveredTurn {
            chat: chat.clone(),
            session: sid,
            turn: tid,
            delivered_at,
        })
    );
    let reopened_after_retry = Ledger::open_and_prune(layout, now, TELEGRAM_REDELIVERY_WINDOW)
        .await
        .expect("重开落盘后的台账应成功");
    assert_eq!(
        reopened_after_retry.inbound_record(&inbound_id).await,
        Some(InboundRecord::DeliveredTurn {
            chat,
            session: sid,
            turn: tid,
            delivered_at,
        })
    );
}

fn write_ledger_bytes(layout: &StateLayout, bytes: &[u8]) {
    let im_dir = open_im_state_dir(layout).expect("准备私有 im 状态目录应成功");
    im_dir
        .replace(OsStr::new(LEDGER_FILE_NAME), bytes)
        .expect("写入测试台账文件应成功");
}

fn fixture_path(version: u32) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/ledger/fixtures")
        .join(format!("v{version}.json"))
}

#[tokio::test]
async fn migrations_registry_and_historical_fixtures_gate() {
    // 1. 格式版本常量必须与转换登记表最高版本严格一致，且保留起点到当前版本连续无缺口。
    let highest_registered = migrations::REGISTRY
        .iter()
        .map(|step| step.to)
        .max()
        .unwrap_or(migrations::MIN_UPGRADE_VERSION);
    assert_eq!(
        LEDGER_VERSION, highest_registered,
        "LEDGER_VERSION 必须等于转换登记表最高版本"
    );
    for from in migrations::MIN_UPGRADE_VERSION..LEDGER_VERSION {
        let count = migrations::REGISTRY
            .iter()
            .filter(|step| step.from == from && step.to == from + 1)
            .count();
        assert_eq!(
            count,
            1,
            "从版本 {from} 到 {} 必须恰好登记一条转换或硬切规则",
            from + 1
        );
    }

    // 2. 每一版都必须保留历史夹具文件，且夹具升级结果满足保留预期。
    for version in migrations::MIN_UPGRADE_VERSION..=LEDGER_VERSION {
        let path = fixture_path(version);
        assert!(
            path.is_file(),
            "缺少版本 {version} 的历史台账夹具：{}",
            path.display()
        );
    }

    // v1 夹具：升级后 100% 保留 bindings 与 4 种 v1 入站记录（含早于 24h 的时间戳，证明升级本身不按墙钟清理）。
    let v1_bytes = fs::read(fixture_path(1)).expect("读取 v1 夹具应成功");
    let v1_dir = tempfile::tempdir().unwrap();
    let v1_layout = StateLayout::in_state_root(v1_dir.path());
    write_ledger_bytes(&v1_layout, &v1_bytes);

    let queried = query_ledger_format(&v1_layout).expect("查询 v1 夹具格式应成功");
    let expected_backup = v1_layout.lattice_root().join("im/ledger.v1.bak");
    assert_eq!(
        queried,
        StoreFormatStatus::UpgradeAvailable {
            plan: lattice_ipc::StoreUpgradePlan {
                from_version: 1,
                to_version: 3,
                backup_path: expected_backup.clone(),
                old_backups: vec![],
            }
        }
    );

    let upgraded = upgrade_ledger(&v1_layout).expect("升级 v1 夹具应成功");
    match upgraded {
        StoreUpgradeResult::Upgraded { report } => {
            assert_eq!(report.from_version, 1);
            assert_eq!(report.to_version, 3);
            assert_eq!(report.backup_path, expected_backup);
            assert!(report.removed_old_backups.is_empty());
            assert!(report.cleanup_warnings.is_empty());
        }
        other => panic!("v1 夹具升级应返回 Upgraded，实际：{other:?}"),
    }

    // 核对副本逐字节相等且权限为 0600
    assert_eq!(fs::read(&expected_backup).unwrap(), v1_bytes);
    assert_eq!(
        fs::symlink_metadata(&expected_backup)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // 核对升级后文件可被当前版本打开，且所有记录与预期一致（用超大窗口验证升级本身未丢弃旧 Delivered 记录）
    let opened = Ledger::open_and_prune(
        v1_layout.clone(),
        Utc::now(),
        chrono::Duration::days(365_000),
    )
    .await
    .expect("升级后的 v2 台账必须通过完整严格打开校验");

    let s1 = SessionId::parse("01960000000070008000000000000001").unwrap();
    let s2 = SessionId::parse("01960000000070008000000000000002").unwrap();
    let t10 = TurnId::parse("01960000-0000-4000-8000-000000000010").unwrap();
    let t11 = TurnId::parse("01960000-0000-4000-8000-000000000011").unwrap();
    let t12 = TurnId::parse("01960000-0000-4000-8000-000000000012").unwrap();
    let expected_v1 = LedgerData {
        bindings: BTreeMap::from([
            (ChatKey::from_platform_id("tg", "1001"), s1),
            (ChatKey::from_platform_id("tg", "1002"), s2),
        ]),
        timezones: BTreeMap::new(),
        inbound: BTreeMap::from([
            (
                InboundId::from_platform_id("tg", "10"),
                InboundRecord::Registered {
                    chat: ChatKey::from_platform_id("tg", "1001"),
                    session: s1,
                    turn: t10,
                },
            ),
            (
                InboundId::from_platform_id("tg", "11"),
                InboundRecord::Accepted {
                    chat: ChatKey::from_platform_id("tg", "1002"),
                    session: s2,
                    turn: t11,
                },
            ),
            (
                InboundId::from_platform_id("tg", "12"),
                InboundRecord::DeliveredTurn {
                    chat: ChatKey::from_platform_id("tg", "1001"),
                    session: s1,
                    turn: t12,
                    delivered_at: Utc.with_ymd_and_hms(2026, 10, 1, 8, 0, 0).unwrap(),
                },
            ),
            (
                InboundId::from_platform_id("tg", "13"),
                InboundRecord::DeliveredReset {
                    chat: ChatKey::from_platform_id("tg", "1003"),
                    delivered_at: Utc.with_ymd_and_hms(2026, 10, 1, 9, 0, 0).unwrap(),
                },
            ),
        ]),
    };
    assert_eq!(opened.snapshot_data(), expected_v1);

    // 重复执行升级：返回 AlreadyCurrent 且不改写副本
    assert_eq!(
        upgrade_ledger(&v1_layout).unwrap(),
        StoreUpgradeResult::AlreadyCurrent { version: 3 }
    );

    // v2 夹具：无损升级至 v3 并保留 Merged 条目与绑定，写 ledger.v2.bak
    let v2_bytes = fs::read(fixture_path(2)).expect("读取 v2 夹具应成功");
    let v2_dir = tempfile::tempdir().unwrap();
    let v2_layout = StateLayout::in_state_root(v2_dir.path());
    write_ledger_bytes(&v2_layout, &v2_bytes);
    let expected_v2_bak = v2_layout.lattice_root().join("im/ledger.v2.bak");
    assert_eq!(
        query_ledger_format(&v2_layout).unwrap(),
        StoreFormatStatus::UpgradeAvailable {
            plan: lattice_ipc::StoreUpgradePlan {
                from_version: 2,
                to_version: 3,
                backup_path: expected_v2_bak.clone(),
                old_backups: vec![],
            }
        }
    );
    match upgrade_ledger(&v2_layout).unwrap() {
        StoreUpgradeResult::Upgraded { report } => {
            assert_eq!((report.from_version, report.to_version), (2, 3));
            assert_eq!(report.backup_path, expected_v2_bak);
        }
        other => panic!("v2 夹具升级应返回 Upgraded，实际：{other:?}"),
    }
    assert_eq!(fs::read(&expected_v2_bak).unwrap(), v2_bytes);
    let opened_v2 = Ledger::open_and_prune(
        v2_layout.clone(),
        Utc::now(),
        chrono::Duration::days(365_000),
    )
    .await
    .expect("升级后的 v2 夹具必须通过严格打开");
    assert!(opened_v2.snapshot_data().timezones.is_empty());
    assert_eq!(opened_v2.snapshot_data().inbound.len(), 3);

    // v3 夹具：直接 Current / AlreadyCurrent，不写出任何副本，且完整解析 timezones
    let v3_bytes = fs::read(fixture_path(3)).expect("读取 v3 夹具应成功");
    let v3_dir = tempfile::tempdir().unwrap();
    let v3_layout = StateLayout::in_state_root(v3_dir.path());
    write_ledger_bytes(&v3_layout, &v3_bytes);
    assert_eq!(
        query_ledger_format(&v3_layout).unwrap(),
        StoreFormatStatus::Current { version: 3 }
    );
    assert_eq!(
        upgrade_ledger(&v3_layout).unwrap(),
        StoreUpgradeResult::AlreadyCurrent { version: 3 }
    );
    assert!(
        !v3_layout.lattice_root().join("im/ledger.v3.bak").exists(),
        "已是当前版本时绝不写出副本"
    );
    let opened_v3 = Ledger::open_and_prune(
        v3_layout.clone(),
        Utc::now(),
        chrono::Duration::days(365_000),
    )
    .await
    .expect("v3 夹具必须通过严格打开");
    assert_eq!(
        opened_v3
            .chat_timezone(&ChatKey::from_platform_id("tg", "3001"))
            .await
            .unwrap()
            .as_str(),
        "Asia/Shanghai"
    );
}

#[test]
fn query_ledger_format_is_read_only_and_handles_missing_paths_and_backup_collisions() {
    // 1. 缺失状态目录时纯只读返回 NotInitialized，绝不创建 lattice/ 或 im/ 目录
    let empty_dir = tempfile::tempdir().unwrap();
    let empty_layout = StateLayout::in_state_root(empty_dir.path());
    assert_eq!(
        query_ledger_format(&empty_layout).unwrap(),
        StoreFormatStatus::NotInitialized
    );
    assert!(
        !empty_layout.lattice_root().exists(),
        "只读查询台账格式不得创建缺失的 lattice 状态目录"
    );

    // 2. 同名副本路径已存在（普通文件、目录、悬空符号链接）时查询报 BackupExists，升级拒绝且不覆盖
    let v1_bytes = fs::read(fixture_path(1)).unwrap();
    for kind in ["file", "dir", "dangling_symlink"] {
        let dir = tempfile::tempdir().unwrap();
        let layout = StateLayout::in_state_root(dir.path());
        write_ledger_bytes(&layout, &v1_bytes);
        let backup = layout.lattice_root().join("im/ledger.v1.bak");
        match kind {
            "file" => fs::write(&backup, b"existing-backup").unwrap(),
            "dir" => fs::create_dir(&backup).unwrap(),
            "dangling_symlink" => symlink("/nonexistent/target", &backup).unwrap(),
            _ => unreachable!(),
        }

        let status = query_ledger_format(&layout).unwrap();
        assert!(
            matches!(status, StoreFormatStatus::BackupExists { ref plan } if plan.backup_path == backup),
            "同名对象（{kind}）已存在时查询必须返回 BackupExists，实际：{status:?}"
        );

        let result = upgrade_ledger(&layout).unwrap();
        match result {
            StoreUpgradeResult::BeforeCommitFailed {
                stage: StoreUpgradeFailureStage::Backup,
                backup_path: None,
                reason,
                ..
            } => {
                assert!(reason.contains("已存在同名文件"), "{reason}");
            }
            other => panic!("同名对象（{kind}）升级必须于 Backup 阶段拒绝，实际：{other:?}"),
        }

        // 原台账与既有同名对象必须完好保留
        assert_eq!(
            fs::read(layout.lattice_root().join("im/ledger")).unwrap(),
            v1_bytes
        );
        if kind == "file" {
            assert_eq!(fs::read(&backup).unwrap(), b"existing-backup");
        }
    }
}

#[test]
fn upgrade_ledger_rejects_v1_with_merged_phase_and_oversized_output_without_touching_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let layout = StateLayout::in_state_root(dir.path());
    let sid = new_session_id();
    let tid = new_turn_id();

    // v1 混入 merged 相位 -> Transform 阶段失败，原台账保持原样，但副本已写出并汇报
    let bad_v1 = format!(
        r#"{{"version":1,"bindings":{{}},"inbound":{{"tg:1":{{"phase":"merged","chat":"tg:1","session":"{sid}","turn":"{tid}","delivered_at":"2026-11-14T00:00:00Z"}}}}}}"#
    );
    write_ledger_bytes(&layout, bad_v1.as_bytes());
    let res = upgrade_ledger(&layout).unwrap();
    match res {
        StoreUpgradeResult::BeforeCommitFailed {
            from_version: 1,
            to_version: 3,
            failed_version: 2,
            stage: StoreUpgradeFailureStage::Transform,
            backup_path: Some(bak),
            reason,
            ..
        } => {
            assert!(reason.contains("merged"), "{reason}");
            assert_eq!(fs::read(&bak).unwrap(), bad_v1.as_bytes());
        }
        other => panic!("v1 含 merged 应在 Transform 阶段失败，实际：{other:?}"),
    }
    assert_eq!(
        fs::read_to_string(layout.lattice_root().join("im/ledger")).unwrap(),
        bad_v1
    );

    // v2 预置未知 timezones 字段 -> Transform(3) 阶段失败，原台账保持原样
    let dir_v2 = tempfile::tempdir().unwrap();
    let layout_v2 = StateLayout::in_state_root(dir_v2.path());
    let bad_v2 = r#"{"version":2,"bindings":{},"timezones":{"tg:1":"UTC"},"inbound":{}}"#;
    write_ledger_bytes(&layout_v2, bad_v2.as_bytes());
    match upgrade_ledger(&layout_v2).unwrap() {
        StoreUpgradeResult::BeforeCommitFailed {
            from_version: 2,
            to_version: 3,
            failed_version: 3,
            stage: StoreUpgradeFailureStage::Transform,
            backup_path: Some(bak),
            ..
        } => {
            assert_eq!(fs::read(&bak).unwrap(), bad_v2.as_bytes());
        }
        other => panic!("v2 含未知 timezones 应在 Transform(3) 阶段失败，实际：{other:?}"),
    }
    assert_eq!(
        fs::read_to_string(layout_v2.lattice_root().join("im/ledger")).unwrap(),
        bad_v2
    );

    // 转换后序列化体积超出 max_bytes -> Validate 阶段失败，原台账保持原样
    let dir2 = tempfile::tempdir().unwrap();
    let layout2 = StateLayout::in_state_root(dir2.path());
    let compact_v1 = format!(r#"{{"version":1,"bindings":{{"tg:1":"{sid}"}},"inbound":{{}}}}"#);
    write_ledger_bytes(&layout2, compact_v1.as_bytes());
    // 紧凑版约 73 字节，pretty 格式化后超过 80 字节
    let cap = compact_v1.len() + 2;
    let res2 = upgrade_ledger_with_registry(
        &layout2,
        migrations::MIN_UPGRADE_VERSION,
        migrations::REGISTRY,
        cap,
    )
    .unwrap();
    assert!(
        matches!(
            res2,
            StoreUpgradeResult::BeforeCommitFailed {
                stage: StoreUpgradeFailureStage::Validate,
                backup_path: Some(_),
                ..
            }
        ),
        "转换后超限应在 Validate 阶段失败，实际：{res2:?}"
    );
    assert_eq!(
        fs::read_to_string(layout2.lattice_root().join("im/ledger")).unwrap(),
        compact_v1
    );
}

#[test]
fn upgrade_ledger_covers_hard_cut_no_migration_path_old_backup_cleanup_and_sync_verification() {
    let v1_bytes = fs::read(fixture_path(1)).unwrap();

    // 1. 硬切：原文件逐字节不变，不写副本
    let hc_dir = tempfile::tempdir().unwrap();
    let hc_layout = StateLayout::in_state_root(hc_dir.path());
    write_ledger_bytes(&hc_layout, &v1_bytes);
    const HARD_CUT_REG: &[VersionStep] = &[VersionStep {
        from: 1,
        to: 2,
        transition: VersionTransition::HardCut {
            reason: "测试硬切原因",
        },
    }];
    assert!(matches!(
        query_ledger_format_with_registry(&hc_layout, 1, HARD_CUT_REG, MAX_LEDGER_BYTES).unwrap(),
        StoreFormatStatus::HardCut { ref info } if info.cut_version == 2 && info.reason == "测试硬切原因"
    ));
    assert!(matches!(
        upgrade_ledger_with_registry(&hc_layout, 1, HARD_CUT_REG, MAX_LEDGER_BYTES).unwrap(),
        StoreUpgradeResult::HardCut { ref info } if info.cut_version == 2
    ));
    assert!(!hc_layout.lattice_root().join("im/ledger.v1.bak").exists());
    assert_eq!(
        fs::read(hc_layout.lattice_root().join("im/ledger")).unwrap(),
        v1_bytes
    );

    // 2. 低于保留起点与高于当前版本：均不写副本、不动原文件
    let floor_dir = tempfile::tempdir().unwrap();
    let floor_layout = StateLayout::in_state_root(floor_dir.path());
    write_ledger_bytes(&floor_layout, &v1_bytes);
    assert!(matches!(
        query_ledger_format_with_registry(&floor_layout, 2, &[], MAX_LEDGER_BYTES).unwrap(),
        StoreFormatStatus::NoMigrationPath { ref info }
            if info.found_version == 1
                && info.supported_version == 3
                && info.reason == StoreNoMigrationReason::BelowRetentionFloor { min_version: 2 }
    ));
    assert!(matches!(
        upgrade_ledger_with_registry(&floor_layout, 2, &[], MAX_LEDGER_BYTES).unwrap(),
        StoreUpgradeResult::NoMigrationPath { .. }
    ));
    assert!(
        !floor_layout
            .lattice_root()
            .join("im/ledger.v1.bak")
            .exists()
    );

    let newer_dir = tempfile::tempdir().unwrap();
    let newer_layout = StateLayout::in_state_root(newer_dir.path());
    let newer_raw = br#"{"version":99,"bindings":{},"inbound":{},"future":true}"#;
    write_ledger_bytes(&newer_layout, newer_raw);
    assert!(matches!(
        query_ledger_format(&newer_layout).unwrap(),
        StoreFormatStatus::NoMigrationPath { ref info }
            if info.found_version == 99
                && info.supported_version == 3
                && info.reason == StoreNoMigrationReason::NewerThanSupported
    ));
    assert!(matches!(
        upgrade_ledger(&newer_layout).unwrap(),
        StoreUpgradeResult::NoMigrationPath { .. }
    ));
    assert_eq!(
        fs::read(newer_layout.lattice_root().join("im/ledger")).unwrap(),
        newer_raw
    );

    // 3. 清理旧副本（成功与非致命告警）
    let clean_dir = tempfile::tempdir().unwrap();
    let clean_layout = StateLayout::in_state_root(clean_dir.path());
    write_ledger_bytes(&clean_layout, &v1_bytes);
    let old_bak_0 = clean_layout.lattice_root().join("im/ledger.v0.bak");
    let non_bak = clean_layout.lattice_root().join("im/ledger.v01.bak");
    fs::write(&old_bak_0, b"old0").unwrap();
    fs::write(&non_bak, b"keep-non-canonical").unwrap();

    let status_with_old = query_ledger_format(&clean_layout).unwrap();
    match status_with_old {
        StoreFormatStatus::UpgradeAvailable { plan } => {
            assert_eq!(plan.old_backups, vec![old_bak_0.clone()]);
        }
        other => panic!("应列出合法旧副本，实际：{other:?}"),
    }
    match upgrade_ledger(&clean_layout).unwrap() {
        StoreUpgradeResult::Upgraded { report } => {
            assert_eq!(report.removed_old_backups, vec![old_bak_0.clone()]);
            assert!(report.cleanup_warnings.is_empty());
        }
        other => panic!("预期 Upgraded，实际：{other:?}"),
    }
    assert!(!old_bak_0.exists(), "合法旧副本应在升级成功后删除");
    assert!(non_bak.exists(), "含前导零的非标准文件名不得误删");

    // 删除旧副本失败仅作告警，仍返回 Upgraded
    let warn_dir = tempfile::tempdir().unwrap();
    let warn_layout = StateLayout::in_state_root(warn_dir.path());
    write_ledger_bytes(&warn_layout, &v1_bytes);
    let old_bak_warn = warn_layout.lattice_root().join("im/ledger.v0.bak");
    fs::write(&old_bak_warn, b"old0").unwrap();
    let warn_res = with_test_upgrade_faults(&[UpgradeFaultPoint::OldBackupRemove], || {
        upgrade_ledger(&warn_layout).unwrap()
    });
    match warn_res {
        StoreUpgradeResult::Upgraded { report } => {
            assert!(report.removed_old_backups.is_empty());
            assert_eq!(report.cleanup_warnings.len(), 1);
            assert_eq!(report.cleanup_warnings[0].path, old_bak_warn);
        }
        other => panic!("删除旧副本失败仍应返回 Upgraded + warning，实际：{other:?}"),
    }

    // 4. DirectorySyncAfterReplace 核实：重同步成功 -> CommitVerifiedUpgraded 且保留旧副本；重同步失败 -> CommitOutcomeUnknown 且保留全部副本
    let verify_dir = tempfile::tempdir().unwrap();
    let verify_layout = StateLayout::in_state_root(verify_dir.path());
    write_ledger_bytes(&verify_layout, &v1_bytes);
    let verify_old_bak = verify_layout.lattice_root().join("im/ledger.v0.bak");
    fs::write(&verify_old_bak, b"old0").unwrap();
    let verified =
        with_test_upgrade_faults(&[UpgradeFaultPoint::DirectorySyncAfterReplace], || {
            upgrade_ledger(&verify_layout).unwrap()
        });
    assert!(matches!(
        verified,
        StoreUpgradeResult::CommitVerifiedUpgraded {
            from_version: 1,
            to_version: 3,
            ..
        }
    ));
    assert!(
        verify_old_bak.exists(),
        "CommitVerifiedUpgraded 必须保留全部副本"
    );

    let unknown_dir = tempfile::tempdir().unwrap();
    let unknown_layout = StateLayout::in_state_root(unknown_dir.path());
    write_ledger_bytes(&unknown_layout, &v1_bytes);
    let unknown_old_bak = unknown_layout.lattice_root().join("im/ledger.v0.bak");
    fs::write(&unknown_old_bak, b"old0").unwrap();
    let unknown = with_test_upgrade_faults(
        &[
            UpgradeFaultPoint::DirectorySyncAfterReplace,
            UpgradeFaultPoint::DirectorySyncRetry,
        ],
        || upgrade_ledger(&unknown_layout).unwrap(),
    );
    assert!(matches!(
        unknown,
        StoreUpgradeResult::CommitOutcomeUnknown {
            from_version: 1,
            to_version: 3,
            ..
        }
    ));
    assert!(
        unknown_old_bak.exists(),
        "CommitOutcomeUnknown 必须保留全部副本"
    );

    // 5. 临时副本写入故障 -> BeforeCommitFailed 且不残留临时文件
    let bak_fail_dir = tempfile::tempdir().unwrap();
    let bak_fail_layout = StateLayout::in_state_root(bak_fail_dir.path());
    write_ledger_bytes(&bak_fail_layout, &v1_bytes);
    let bak_fail = with_test_upgrade_faults(&[UpgradeFaultPoint::BackupWrite], || {
        upgrade_ledger(&bak_fail_layout).unwrap()
    });
    assert!(matches!(
        bak_fail,
        StoreUpgradeResult::BeforeCommitFailed {
            stage: StoreUpgradeFailureStage::Backup,
            backup_path: None,
            ..
        }
    ));
    let entries: Vec<_> = fs::read_dir(bak_fail_layout.lattice_root().join("im"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries, vec![OsStr::new("ledger")]);
}
