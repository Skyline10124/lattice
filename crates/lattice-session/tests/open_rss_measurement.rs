// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! #441 可重复常驻内存测量：在独立子进程中打开 240 MiB 与 960 MiB 含图会话库，
//! 对比打开后 `VmRSS`（验收标准：两档差值不超过 64 MiB）以及全量 `with_blob` 后的常驻内存。

use std::{fs, path::Path, process::Command, time::Instant};

use chrono::Utc;
use lattice_conversation::{ImageRef, MAX_IMAGE_BYTES, SessionId};
use lattice_session::{
    AgentName, Channel, ProjectPath, RetryPolicy, StateLayout, TurnTimeout,
    store::{EffectiveProfile, FeedInput, SessionSettings, SessionStore, TurnInput, TurnInputPart},
};
use serde::{Deserialize, Serialize};

const STATE_ROOT_ENV: &str = "LATTICE_RSS_MEASURE_STATE_ROOT";
const RESULT_PREFIX: &str = "LATTICE_RSS_RESULT:";
const IMAGES_PER_FEED: usize = 2;

#[derive(Debug, Serialize, Deserialize)]
struct ChildMeasurement {
    before_open_kib: u64,
    after_open_kib: u64,
    open_delta_kib: u64,
    open_elapsed_ms: u64,
    after_all_blobs_kib: u64,
    all_blobs_elapsed_ms: u64,
    verified_blobs: usize,
}

fn read_vm_rss_kib() -> u64 {
    let status = fs::read_to_string("/proc/self/status").expect("读取 /proc/self/status 失败");
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kib = rest
                .split_whitespace()
                .next()
                .expect("VmRSS 缺少数值字段")
                .parse::<u64>()
                .expect("VmRSS 数值解析失败");
            return kib;
        }
    }
    panic!("/proc/self/status 中未找到 VmRSS 字段");
}

fn make_full_png(index: u64) -> Vec<u8> {
    let mut bytes = vec![0x5Au8; MAX_IMAGE_BYTES];
    bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    bytes[8..16].copy_from_slice(&index.to_le_bytes());
    bytes
}

fn encode_hex(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex(hex: &str) -> [u8; 32] {
    assert_eq!(hex.len(), 64, "图片摘要长度必须为 64 位十六进制");
    let mut out = [0u8; 32];
    for (slot, pair) in out.iter_mut().zip(hex.as_bytes().chunks_exact(2)) {
        let hi = (pair[0] as char).to_digit(16).expect("合法十六进制高四位");
        let lo = (pair[1] as char).to_digit(16).expect("合法十六进制低四位");
        *slot = ((hi << 4) | lo) as u8;
    }
    out
}

fn build_image_store(state_root: &Path, image_count: usize) -> u64 {
    assert_eq!(
        image_count % IMAGES_PER_FEED,
        0,
        "测试图片数量必须为每次投喂张数的整数倍"
    );
    let layout = StateLayout::in_state_root(state_root);
    let store = SessionStore::create(&layout).expect("创建待测会话库失败");
    let session_id =
        SessionId::parse("11111111111141118111111111111111").expect("构造固定测量会话身份");
    let lock = store
        .try_lock_session(session_id)
        .expect("取得测量会话执行锁失败");
    let project_path = ProjectPath::from_path(state_root).expect("构造规范测试项目路径");
    let settings = SessionSettings {
        node_names: vec![],
        profile: EffectiveProfile {
            agent_name: AgentName::parse("rss-bench").expect("合法测试代理名"),
            description: None,
            default_model: None,
            default_effort: None,
            timeout_secs: TurnTimeout::default(),
            retry: RetryPolicy::default(),
        },
        system_prompt: None,
        model: None,
        effort: None,
    };
    let now = Utc::now();
    store
        .create_session(&lock, project_path.clone(), settings, now)
        .expect("创建测量会话失败");

    let channel = Channel::parse("cli").expect("合法测试渠道");
    let mut digests = Vec::with_capacity(image_count);
    let mut index = 0_u64;
    for batch in 0..(image_count / IMAGES_PER_FEED) {
        let mut parts = Vec::with_capacity(IMAGES_PER_FEED);
        for _ in 0..IMAGES_PER_FEED {
            let raw = make_full_png(index);
            let image_ref = ImageRef::from_bytes(&raw).expect("构造满额 3.75 MiB 图片引用");
            digests.push(encode_hex(&image_ref.sha256));
            parts.push(TurnInputPart::Image { bytes: raw });
            index += 1;
        }
        store
            .feed_input(
                &lock,
                FeedInput {
                    session_id,
                    project_path: project_path.clone(),
                    channel: channel.clone(),
                    input: TurnInput::new(parts).expect("构造含图投喂输入失败"),
                    accepted_at: now + chrono::Duration::seconds(batch as i64 + 1),
                    timezone: lattice_session::InputTimeZone::utc_fallback(),
                    expected_position: None,
                },
            )
            .expect("写入含图节点失败");
    }
    drop(lock);
    drop(store);

    fs::write(state_root.join("digests.txt"), digests.join("\n") + "\n")
        .expect("写出待测图片摘要清单失败");
    fs::metadata(layout.lattice_root().join("lattice.redb"))
        .expect("读取待测库文件大小失败")
        .len()
}

fn measure_in_child(state_root: &Path) -> ChildMeasurement {
    let exe = std::env::current_exe().expect("获取当前测试可执行文件路径失败");
    let output = Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            "measure_open_rss_child",
            "--nocapture",
        ])
        .env(STATE_ROOT_ENV, state_root)
        .output()
        .expect("启动独立子进程测量 VmRSS 失败");
    assert!(
        output.status.success(),
        "子进程测量失败（退出码 {:?}）\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stdout = String::from_utf8(output.stdout).expect("子进程输出必须为 UTF-8");
    let line = stdout
        .lines()
        .find_map(|line| line.strip_prefix(RESULT_PREFIX))
        .unwrap_or_else(|| panic!("子进程输出缺少测量结果行：\n{stdout}"));
    serde_json::from_str(line).expect("解析子进程 VmRSS 测量结果失败")
}

#[test]
#[ignore = "由 open_rss_does_not_grow_with_blob_volume 拉起的独立子进程测量入口"]
fn measure_open_rss_child() {
    let Some(state_root) = std::env::var_os(STATE_ROOT_ENV) else {
        return;
    };
    let state_root = Path::new(&state_root);
    let layout = StateLayout::in_state_root(state_root);

    let before_open_kib = read_vm_rss_kib();
    let open_started = Instant::now();
    let store = SessionStore::open(&layout).expect("子进程打开待测会话库失败");
    let open_elapsed_ms = open_started.elapsed().as_millis() as u64;
    std::hint::black_box(&store);
    let after_open_kib = read_vm_rss_kib();

    let digest_text =
        fs::read_to_string(state_root.join("digests.txt")).expect("子进程读取摘要清单失败");
    let digests: Vec<[u8; 32]> = digest_text
        .lines()
        .filter(|line| !line.is_empty())
        .map(decode_hex)
        .collect();
    let read_started = Instant::now();
    let read = store.begin_read().expect("子进程开启读事务失败");
    for digest in &digests {
        let len = read
            .with_blob(digest, |bytes| {
                std::hint::black_box(bytes[0]);
                bytes.len()
            })
            .expect("子进程按需读取并核验图片失败");
        assert_eq!(len, MAX_IMAGE_BYTES);
    }
    drop(read);
    let all_blobs_elapsed_ms = read_started.elapsed().as_millis() as u64;
    std::hint::black_box(&store);
    let after_all_blobs_kib = read_vm_rss_kib();

    let result = ChildMeasurement {
        before_open_kib,
        after_open_kib,
        open_delta_kib: after_open_kib.saturating_sub(before_open_kib),
        open_elapsed_ms,
        after_all_blobs_kib,
        all_blobs_elapsed_ms,
        verified_blobs: digests.len(),
    };
    println!(
        "{RESULT_PREFIX}{}",
        serde_json::to_string(&result).expect("序列化子进程测量结果失败")
    );
    drop(store);
}

#[test]
#[ignore = "写入 240 MiB 与 960 MiB 临时库并在全新子进程测量打开后 VmRSS，按需手动运行"]
fn open_rss_does_not_grow_with_blob_volume() {
    let measure_tier = |image_count: usize| -> (u64, ChildMeasurement) {
        let dir = tempfile::tempdir().expect("创建临时测量目录失败");
        let db_bytes = build_image_store(dir.path(), image_count);
        let measured = measure_in_child(dir.path());
        assert_eq!(
            measured.verified_blobs, image_count,
            "子进程全量 with_blob 核验张数必须与写入张数一致"
        );
        (db_bytes, measured)
    };

    let (db_240_bytes, m240) = measure_tier(64);
    let (db_960_bytes, m960) = measure_tier(256);

    let after_diff_kib = m960.after_open_kib.saturating_sub(m240.after_open_kib);
    let delta_diff_kib = m960.open_delta_kib.saturating_sub(m240.open_delta_kib);
    let mib = |kib: u64| kib as f64 / 1024.0;
    println!(
        "\n=== #441 SessionStore::open VmRSS 测量结果 ===\n\
         240 MiB (64 × 3.75 MiB): 库文件 {:.1} MiB | open {} ms | VmRSS 打开前 {:.2} MiB → 打开后 {:.2} MiB (增量 {:.2} MiB) | 全量 with_blob ({} ms) 后 {:.2} MiB\n\
         960 MiB (256 × 3.75 MiB): 库文件 {:.1} MiB | open {} ms | VmRSS 打开前 {:.2} MiB → 打开后 {:.2} MiB (增量 {:.2} MiB) | 全量 with_blob ({} ms) 后 {:.2} MiB\n\
         960 MiB 与 240 MiB 打开后 VmRSS 差值：{:.2} MiB（打开增量差值：{:.2} MiB，验收上限：64.00 MiB）",
        db_240_bytes as f64 / (1024.0 * 1024.0),
        m240.open_elapsed_ms,
        mib(m240.before_open_kib),
        mib(m240.after_open_kib),
        mib(m240.open_delta_kib),
        m240.all_blobs_elapsed_ms,
        mib(m240.after_all_blobs_kib),
        db_960_bytes as f64 / (1024.0 * 1024.0),
        m960.open_elapsed_ms,
        mib(m960.before_open_kib),
        mib(m960.after_open_kib),
        mib(m960.open_delta_kib),
        m960.all_blobs_elapsed_ms,
        mib(m960.after_all_blobs_kib),
        mib(after_diff_kib),
        mib(delta_diff_kib),
    );

    assert!(
        after_diff_kib <= 64 * 1024,
        "960 MiB 与 240 MiB 打开后 VmRSS 差值超过 64 MiB：实际 {:.2} MiB",
        mib(after_diff_kib)
    );
    assert!(
        delta_diff_kib <= 64 * 1024,
        "960 MiB 与 240 MiB 打开增量 VmRSS 差值超过 64 MiB：实际 {:.2} MiB",
        mib(delta_diff_kib)
    );
}
