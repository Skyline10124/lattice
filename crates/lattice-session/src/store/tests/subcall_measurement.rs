// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 逐次测量同一槽位的 256 次子调用。计时只覆盖写事务，读回计量放在计时之外。

use super::*;
use chrono::Utc;
use lattice_conversation::{
    SubcallChange, SubcallDispatch, SubcallEffect, SubcallEffects, SubcallOutcome,
};
use std::time::Instant;

fn write_bytes() -> u64 {
    fs::read_to_string("/proc/self/io")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("write_bytes: "))
        .unwrap()
        .parse()
        .unwrap()
}

#[derive(Default)]
struct Samples {
    micros: Vec<u64>,
    encoded: Vec<u64>,
    written: Vec<u64>,
}

impl Samples {
    fn measure<T>(
        &mut self,
        db: &SessionStore,
        node: NodeRef,
        write: impl FnOnce() -> Result<T>,
    ) -> T {
        let before = write_bytes();
        let start = Instant::now();
        let value = write().unwrap();
        self.micros.push(start.elapsed().as_micros() as u64);
        self.written.push(write_bytes() - before);
        let step = db.begin_read().unwrap().node(node).unwrap();
        self.encoded.push(encode(&step).unwrap().len() as u64);
        value
    }

    fn report(self) {
        for (name, mut values) in [
            ("耗时（微秒）", self.micros),
            ("步骤编码（不含子调用，字节）", self.encoded),
            ("进程写入（字节）", self.written),
        ] {
            values.sort_unstable();
            let percentile = |p: usize| values[(values.len() * p).div_ceil(100) - 1];
            println!(
                "{name} p50={} p95={} 最大={} 累计={}",
                percentile(50),
                percentile(95),
                values.last().unwrap(),
                values.iter().sum::<u64>()
            );
        }
    }
}

#[test]
#[ignore = "手动测量分发和结算的耗时和字节数"]
fn measure_subcall_commits() {
    for (label, preview, target) in [("典型档", 600, 50), ("上限档", 1024, 16250)] {
        let (_dir, layout, db) = store();
        let (lock, calls) = running(&db, sid(1), tid(1), 1, 1);
        let binding = &calls.bindings[0];
        db.start_invocation(&lock, binding, Utc::now()).unwrap();
        let id = binding.invocation_id;
        let node = db.begin_read().unwrap().turn_node(tid(1)).unwrap().unwrap();
        let args = json!({"text":"x".repeat(preview)});
        let mut samples = Samples::default();
        for _ in 0..256 {
            let input = SubcallDispatch::new("local".into(), "fs".into(), "write".into(), &args);
            let ordinal = samples.measure(&db, node, || {
                db.dispatch_subcall(&lock, id, input, Utc::now())
            });
            let outcome = SubcallOutcome::Succeeded {
                content_bytes: Some(10),
            };
            let effects = SubcallEffects::Complete {
                entries: vec![SubcallEffect {
                    handle: "fs".into(),
                    kind: "file".into(),
                    changes: vec![SubcallChange {
                        target: "a".repeat(target),
                        action: "write".into(),
                        residue: "present".into(),
                    }],
                }],
            };
            samples.measure(&db, node, || {
                db.settle_subcall(&lock, id, ordinal, outcome, effects, Utc::now())
            });
        }
        drop((lock, db));
        let reopened = SessionStore::open(&layout).unwrap();
        let turn = detail(&reopened);
        let records = &turn.steps[0].slots[0].subcalls;
        assert_eq!(records.len(), 256);
        for record in records {
            let lattice_conversation::SubcallStage::Settled {
                effects: SubcallEffects::Complete { entries },
                ..
            } = &record.stage
            else {
                panic!("重开后应保留完整的结算效果");
            };
            assert_eq!(entries[0].changes[0].target.len(), target);
        }
        println!("{label}，512 次提交");
        samples.report();
    }
}
