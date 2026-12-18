// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::*;
use lattice_cxp::SkillEntry;

#[test]
fn defaults_are_read_fresh_and_sorted() {
    let f = Fixture::new();
    let path = f.home.join(".lattice/nodes.toml");
    assert!(f.gateway.default_node_names().unwrap().is_empty());
    fs::write(&path, "# 省略默认名单").unwrap();
    assert!(f.gateway.default_node_names().unwrap().is_empty());
    fs::write(&path, r#"default = ["z","a"]"#).unwrap();
    assert_eq!(
        f.gateway.default_node_names().unwrap(),
        [name("a"), name("z")]
    );
}

#[test]
fn defaults_reject_insecure_and_oversized_files() {
    let f = Fixture::new();
    let path = f.home.join(".lattice/nodes.toml");
    fs::write(&path, " ".repeat(65537)).unwrap();
    for (mode, reason) in [(0o664, "可写"), (0o644, "65536")] {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        let message = f.gateway.default_node_names().unwrap_err().to_string();
        assert!(
            message.contains(reason) && message.contains(path.to_str().unwrap()),
            "{message}"
        );
    }
}

#[test]
fn invalid_defaults_report_key_and_line_without_source() {
    let f = Fixture::new();
    let path = f.home.join(".lattice/nodes.toml");
    for (content, key, line) in [
        ("\ndefault = [! # 隐私", "default", 2),
        ("\n\nother = [] # 隐私", "other", 3),
        ("# 备注\n\ndefault = [\n 'Bad'] # 隐私", "default", 3),
    ] {
        fs::write(&path, content).unwrap();
        let message = f.gateway.default_node_names().unwrap_err().to_string();
        assert!(
            message.contains(path.to_str().unwrap())
                && message.contains(key)
                && message.contains(&format!("第 {line} 行"))
                && !message.contains("隐私"),
            "{message}"
        );
    }
}

#[tokio::test]
async fn only_empty_open_can_skip_home() {
    for home in [None, Some("相对路径".into())] {
        let gateway = CxpGateway::new(home, StateLayout::in_state_root(Path::new("/缺失")), 0);
        assert!(gateway.open(&[], deadline()).await.unwrap().is_empty());
        assert!(gateway.default_node_names().is_err());
        assert!(gateway.open(&[name("a")], deadline()).await.is_err());
    }
}

#[tokio::test]
async fn mounts_follow_caller_order_and_allow_writable_socket() {
    let f = Fixture::new();
    let names = [name("z"), name("a")];
    let z = f.listen("z");
    let a = f.listen("a");
    fs::set_permissions(
        node_socket_path(&f.home, &names[0]),
        fs::Permissions::from_mode(0o777),
    )
    .unwrap();
    let first = description(Some(Path::new("/x")), vec![]);
    let second = description(None, vec![]);
    let (mounts, _, _) = tokio::join!(
        f.gateway.open(&names, deadline()),
        Peer::open(&z, NODE, 100, first.clone()),
        Peer::open(&a, OTHER, 100, second.clone())
    );
    let mounts = mounts.unwrap();
    assert_eq!(mounts.len(), 2);
    for (i, (id, desc)) in [(NODE, first), (OTHER, second)].iter().enumerate() {
        assert_eq!(mounts[i].name(), &names[i]);
        assert_eq!(mounts[i].node_id(), *id);
        assert_eq!(mounts[i].description(), desc);
    }
}

#[tokio::test]
async fn rejects_missing_socket_and_unprotected_nodes_directory() {
    for (mode, uid_delta, symlink, reason) in [
        (0o700, 0, false, "demo.sock"),
        (0o770, 0, false, "可写"),
        (0o700, 1, false, "属主"),
        (0o700, 0, true, "符号链接"),
    ] {
        let mut f = Fixture::new();
        let dir = f.home.join(".lattice/nodes");
        let _listener = symlink.then(|| {
            let target = f.root.join("real.sock");
            let listener = UnixListener::bind(&target).unwrap();
            std::os::unix::fs::symlink(target, dir.join("demo.sock")).unwrap();
            listener
        });
        fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
        f.gateway.expected_uid += uid_delta;
        let message = f
            .gateway
            .open(&[name("demo")], deadline())
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(
            message.contains("demo")
                && message.contains(dir.to_str().unwrap())
                && message.contains(reason),
            "{message}"
        );
    }
}

#[tokio::test]
async fn missing_lattice_root_is_reported_before_contacting_nodes() {
    let f = Fixture::new();
    let root = f.gateway.layout.lattice_root();
    fs::remove_dir(root).unwrap();
    let message = f
        .gateway
        .open(&[name("demo")], deadline())
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(
        message.starts_with(&format!(
            "无法解析 LATTICE 目录 {} 的真实路径",
            root.display()
        )),
        "{message}"
    );
    assert!(!message.contains("CXP 节点 `demo`"), "{message}");
}

#[tokio::test]
async fn handshake_reports_disconnect_or_both_versions() {
    let unsupported = Response::HelloUnsupported {
        supported_versions: vec![17.into()],
    };
    for reply in [None, Some(unsupported)] {
        let f = Fixture::new();
        let listener = f.listen("demo");
        let names = [name("demo")];
        let (result, ()) = tokio::join!(f.gateway.open(&names, deadline()), async {
            let mut peer = Peer::accept_hello(&listener).await;
            if let Some(message) = &reply {
                peer.send(1, message).await;
            }
        });
        let message = result.err().unwrap().to_string();
        assert!(message.contains("demo"), "{message}");
        if reply.is_some() {
            assert!(
                message.contains(&format!("本端版本 {CXP_VERSION}")) && message.contains("17"),
                "{message}"
            );
        } else {
            assert!(message.contains("握手时关闭了连接"), "{message}");
        }
    }
}

#[tokio::test]
async fn oversized_skill_index_identifies_node() {
    let f = Fixture::new();
    let listener = f.listen("demo");
    let names = [name("demo")];
    let (result, ()) = tokio::join!(f.gateway.open(&names, deadline()), async {
        let mut peer = Peer::hello(&listener, NODE, 100).await;
        assert_eq!(peer.request(2).await, Request::Describe);
        let skills = (0..6)
            .map(|i| SkillEntry {
                name: format!("s{i}"),
                description: "文".repeat(1024),
                handle: "fs".into(),
                path: format!("s{i}/SKILL.md"),
            })
            .collect();
        let reply = DescribeOk::new(catalog(None, vec![], vec![]), skills);
        peer.send(2, Response::DescribeOk(reply)).await;
    });
    let message = result.err().unwrap().to_string();
    assert!(
        message.contains("demo") && message.contains("技能索引"),
        "{message}"
    );
}

#[tokio::test]
async fn shared_deadline_closes_all_connections() {
    let f = Fixture::new();
    let a = f.listen("a");
    let b = f.listen("b");
    let names = [name("a"), name("b")];
    let script = async {
        let mut first = Peer::open(&a, NODE, 100, description(None, vec![])).await;
        let mut second = Peer::accept_hello(&b).await;
        first.closed().await;
        second.closed().await;
    };
    let (result, ()) = tokio::join!(
        f.gateway
            .open(&names, Instant::now() + Duration::from_millis(500)),
        script
    );
    let message = result.err().unwrap().to_string();
    assert!(
        message.contains("`b`") && message.contains("握手") && message.contains("期限"),
        "{message}"
    );
}

#[tokio::test]
async fn compares_components_and_resolves_lattice_roots() {
    let mut f = Fixture::new();
    let alias = f.root.join("alias");
    std::os::unix::fs::symlink(&f.home, &alias).unwrap();
    f.gateway.home = Some(alias);
    let a = f.listen("a");
    let b = f.listen("b");
    let names = [name("a"), name("b")];
    for (path, other, private, allowed) in [
        (PathBuf::from("/x/a"), "/x/a/b", "/p", false),
        ("/x/a".into(), "/y", "/x", false),
        (f.home.join(".lattice"), "/y", "/p", false),
        (f.home.clone(), "/y", "/p", false),
        (f.root.join("lattice/private"), "/y", "/p", false),
        ("/x/a".into(), "/x/ab", "/p", true),
        (f.root.join("other"), "/y", "/p", true),
    ] {
        let (result, _, _) = tokio::join!(
            f.gateway.open(&names, deadline()),
            Peer::open(&a, NODE, 100, description(Some(&path), vec![])),
            Peer::open(
                &b,
                OTHER,
                100,
                description(Some(Path::new(other)), vec![private.into()])
            )
        );
        if allowed {
            result.unwrap();
        } else {
            let message = result.err().unwrap().to_string();
            if other == "/x/a/b" {
                assert_eq!(
                    message,
                    "CXP 节点 `a` 的路径 /x/a 与 CXP 节点 `b` 的路径 /x/a/b 重叠"
                );
            }
            assert!(
                message.contains("重叠") && message.contains(path.to_str().unwrap()),
                "{message}"
            );
        }
    }
}
