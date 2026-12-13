// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use lattice_local::*;
use lattice_server::serve_for_test;
use lattice_session::{TurnTimeout, store::*};
use std::time::Duration;

fn session_id() -> SessionId {
    SessionId::parse("5e550000000000000000000000000001").unwrap()
}
fn turn_id() -> TurnId {
    TurnId::parse("00000000-0000-4000-8000-000000000001").unwrap()
}
fn seed(layout: &StateLayout, root: &std::path::Path) {
    let store = SessionStore::create(layout).unwrap();
    seed_session(&store, root, session_id(), turn_id());
}
fn seed_session(store: &SessionStore, root: &std::path::Path, sid: SessionId, tid: TurnId) {
    let guard = store.try_lock_session(sid).unwrap();
    let project_path = lattice_server::LocalWorkspaceRoot::from_path(root)
        .unwrap()
        .project_path();
    let config = FrozenTurnConfig {
        effort: None,
        agent_name: AgentName::parse("alpha").unwrap(),
        model: ModelId::parse("test").unwrap(),
        provider: ProviderId::parse("openai-compatible").unwrap(),
        system_prompt: None,
        catalog: ToolCatalogSnapshot::new(vec![]).unwrap(),
        limits: TurnExecutionLimits {
            timeout_secs: TurnTimeout::default(),
            max_model_steps: 32,
            max_model_attempts: 2,
        },
    };
    let settings = SessionSettings::for_test(&config);
    let settings_version = settings.version().unwrap();
    store
        .create_session(&guard, project_path.clone(), settings, chrono::Utc::now())
        .unwrap();
    let channel = Channel::parse("ipc").expect("解析默认提交通道");
    store
        .accept_turn(
            &guard,
            AcceptTurn {
                session_id: sid,
                turn_id: tid,
                project_path,
                trigger_channel: channel.clone(),
                inputs: vec![(
                    channel,
                    TurnInput::text("原始输入".into()).expect("构造测试输入"),
                )],
                accepted_at: chrono::Utc::now(),
                timezone: lattice_session::InputTimeZone::utc_fallback(),
                config,
                settings_version,
                expected_position: None,
            },
        )
        .unwrap();
}

#[tokio::test]
async fn usage_identity_resolution_skips_conversation_and_configuration() {
    tokio::time::timeout(Duration::from_secs(10), async {
        for (unrelated, node, field) in [
            (false, NodeId(1), "input"),
            (false, NodeId(2), "reply"),
            (false, NodeId(2), "config_digest"),
            (true, NodeId(1), "input"),
        ] {
            let state = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let layout = StateLayout::in_state_root(state.path());
            let store = std::sync::Arc::new(SessionStore::create(&layout).unwrap());
            let other = SessionId::parse("ffff0000000000000000000000000001").unwrap();
            seed_session(&store, project.path(), session_id(), turn_id());
            seed_session(
                &store,
                project.path(),
                other,
                TurnId::parse("00000000-0000-4000-8000-000000000002").unwrap(),
            );
            let api = lattice_server::SessionApi::from_store(store.clone());
            let id = session_id().to_string();
            let expected = api.usage(id.clone()).await.unwrap();
            store
                .edit_test_node(
                    NodeRef {
                        session_id: if unrelated { other } else { session_id() },
                        node,
                    },
                    |wire| {
                        if field == "config_digest" {
                            wire["turn_start"]["config_digest"] =
                                serde_json::json!("0".repeat(64));
                        } else {
                            wire[field] = serde_json::json!(false);
                        }
                    },
                )
                .unwrap();
            for input in [&id, &id[..8]] {
                assert_eq!(
                    api.usage(input.to_owned()).await.unwrap_or_else(|error| {
                        panic!(
                            "unrelated={unrelated} node={node:?} field={field} input={input}: {error}"
                        )
                    }),
                    expected,
                    "unrelated={unrelated} node={node:?} field={field} input={input}"
                );
            }
        }
    })
    .await
    .expect("usage identity resolution timed out");
}
#[tokio::test]
async fn session_prefix_resolution_reads_only_matching_identities() {
    use lattice_server::ApiError;
    let state = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let layout = StateLayout::in_state_root(state.path());
    let store = std::sync::Arc::new(SessionStore::create(&layout).unwrap());
    let sibling = SessionId::parse("5e550000000000000000000000000002").unwrap();
    let other = SessionId::parse("ffff0000000000000000000000000001").unwrap();
    for (n, sid) in [session_id(), sibling, other].into_iter().enumerate() {
        let tid = TurnId::parse(&format!("00000000-0000-4000-8000-00000000000{}", n + 1)).unwrap();
        seed_session(&store, project.path(), sid, tid);
    }
    let api = lattice_server::SessionApi::from_store(store);
    let resolve = |input: &str| {
        let api = api.clone();
        let input = input.to_owned();
        async move {
            api.resolve_session(input)
                .await
                .map(|record| record.session_id)
        }
    };
    let full = sibling.to_string();
    assert_eq!(resolve(&format!(" {full} ")).await.unwrap(), sibling);
    assert_eq!(resolve("ffff").await.unwrap(), other);
    match resolve("5e55").await {
        Err(ApiError::BadRequest(message)) => {
            assert!(message.contains(&session_id().to_string()), "{message}");
            assert!(message.contains(&full), "{message}");
            assert!(!message.contains(&other.to_string()), "{message}");
        }
        result => panic!("expected ambiguity, got {result:?}"),
    }
    assert!(matches!(resolve("5e56").await, Err(ApiError::NotFound(_))));
    assert!(matches!(resolve("0000").await, Err(ApiError::NotFound(_))));
    assert!(matches!(resolve("5e5").await, Err(ApiError::BadRequest(_))));
    assert!(matches!(resolve("  ").await, Err(ApiError::BadRequest(_))));
    assert_eq!(
        api.usage("ffff".into()).await.unwrap(),
        api.usage(other.to_string()).await.unwrap()
    );
}
async fn ready(client: &LocalClient) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while client.status().await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
#[tokio::test]
async fn lookup_and_watch_an_orphan_without_changing_its_facts() {
    let state = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let layout = StateLayout::in_state_root(state.path());
    seed(&layout, project.path());
    let (_stop_tx, stop_rx) = tokio::sync::mpsc::channel(1);
    let serving_layout = layout.clone();
    let serving_home = Some(state.path().into());
    let serving = tokio::spawn(async move {
        let exit = serve_for_test(
            serving_layout,
            serving_home,
            Duration::from_secs(60),
            stop_rx,
        )
        .await?;
        drop(exit.instance);
        exit.failure.map_or(Ok(()), Err)
    });
    let client = LocalClient::new(layout);
    ready(&client).await;
    let lookup = client.turn(turn_id()).await;
    assert!(
        matches!(lookup, Ok(TurnLookup::Accepted { ref turn }) if turn.turn_id == turn_id() && !turn.summary.progress.is_closed()),
        "已持久接受且没有 Owner 的 Turn 仍必须能按身份查询：{lookup:?}"
    );
    let mut view = client.watch(session_id()).await.unwrap();
    let head = view.next().await.unwrap().unwrap();
    assert!(matches!(
        head,
        ViewUpdate::Head(SessionHead {
            position: NodeId(2),
            owner: false,
            path_replaced: false,
            ..
        })
    ));
    assert!(
        matches!(view.next().await.unwrap().unwrap(), ViewUpdate::Entry { entry } if matches!(*entry, ConversationEntry::Input { node: NodeId(1), .. }))
    );
    assert!(
        matches!(view.next().await.unwrap().unwrap(), ViewUpdate::Entry { entry } if matches!(*entry, ConversationEntry::Step { node: NodeId(2), ref step, summary: Some(_), .. } if step.key.ordinal == 0))
    );
    assert!(
        client
            .history(session_id(), NodeId(1), 10)
            .await
            .unwrap()
            .entries
            .is_empty()
    );
    assert_eq!(
        client
            .history(session_id(), NodeId(2), 10)
            .await
            .unwrap_err()
            .kind,
        LocalErrorKind::BadRequest
    );
    assert_eq!(
        client
            .history(session_id(), NodeId(1), 0)
            .await
            .unwrap_err()
            .kind,
        LocalErrorKind::BadRequest
    );
    assert!(
        client
            .history(session_id(), NodeId(1), 100)
            .await
            .unwrap()
            .entries
            .is_empty()
    );
    for turns in [101, u32::MAX] {
        assert_eq!(
            client
                .history(session_id(), NodeId(1), turns)
                .await
                .unwrap_err()
                .kind,
            LocalErrorKind::BadRequest
        );
    }
    assert!(!client.list_sessions().await.unwrap()[0].owner);
    assert_eq!(client.turn(turn_id()).await.unwrap(), lookup.unwrap());
    drop(view);
    client.stop().await.unwrap();
    serving.await.unwrap().unwrap();
}
