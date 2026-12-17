// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 真实后台与脚本进程通过 CXP v2 完成开轮、分发、结算与断连对账，崩溃后只读已提交的记录。

mod node;
#[path = "../support/mod.rs"]
mod support;

use lattice_system_harness::{ScenarioSpec, ScenarioWorld, SseScript};
use node::{Behavior, Node};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use support::{Watcher, configure_request, ipc, submit_request, turn_lookup};

const SESSION: &str = "11111111111141118111111111111111";
const TURN: &str = "11111111-1111-4111-8111-111111111111";
const ONE: &str = "return notes.work.write()";
const TWO: &str = "a = notes.work.write()\nprint(a)\nreturn a + notes.work.write()";

struct Scene {
    world: ScenarioWorld,
    spec: ScenarioSpec,
    node: Node,
}

impl Scene {
    fn timeout(&self) -> Duration {
        self.world
            .budget(&self.spec)
            .cap_timeout(self.spec.step_timeout())
    }

    fn wait_execute(&self) -> Value {
        let deadline = Instant::now() + self.timeout();
        loop {
            let msg = self
                .node
                .requests
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("等待节点收到 execute");
            if msg["type"] == "execute" {
                return msg;
            }
        }
    }

    fn closed(&self) -> Value {
        let mut watcher = Watcher::open(&self.world, self.timeout(), SESSION);
        let view = watcher.until(
            Instant::now() + self.timeout(),
            "act 所在轮次关闭",
            |view| support::turn_closed(view, TURN),
        );
        view.entries
            .values()
            .find(|e| e.step().is_some())
            .unwrap()
            .raw
            .clone()
    }
}

fn scenario(name: &str, behavior: Behavior, script: &str, check: impl FnOnce(&Scene, &Value)) {
    let profile = if matches!(behavior, Behavior::Deadline) {
        "[llm]\ntimeout_secs=2\n"
    } else {
        ""
    };
    let (world, spec) = support::direct_world(name, "cxp", profile);
    world.budget(&spec);
    let node = Node::start(world.home(), behavior);
    let scene = Scene { world, spec, node };
    let world = &scene.world;
    let mut evidence = support::evidence(world, &scene.spec);
    world.start_daemon().unwrap();
    let server = support::wire_fake_llm(
        world,
        "cxp",
        support::sequence(vec![
            support::tool_call("act-1", "act", &json!({"script":script}).to_string()),
            SseScript::plain("完成"),
        ]),
    );
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let workspace = world.project_dir().canonicalize().unwrap();
        let request = |mut message: Value| {
            message["request"]["workspace"] = json!(support::path_bytes(&workspace));
            ipc(world, scene.timeout(), message)
        };
        let configured = request(configure_request(
            world,
            json!({"new":SESSION}),
            Some("cxp"),
            None,
            None,
        ));
        assert_eq!(configured["response"], "configure", "{configured}");
        let reply = request(submit_request(world, TURN, SESSION, "调用工具"));
        evidence.record_json("submit", &reply).unwrap();
        check(&scene, &reply);
    }));
    evidence.record_captures(server.captured_requests());
    support::finish_recorded(evidence, result);
}

#[test]
fn rejected_before_acceptance() {
    for (behavior, reason) in [
        (Behavior::Version, "版本"),
        (Behavior::Overlap, "重叠"),
        (Behavior::Skills, "技能索引超过"),
        (Behavior::Silent, "期限"),
    ] {
        scenario(
            &format!("cxp-reject-{behavior:?}"),
            behavior,
            ONE,
            |scene, reply| {
                assert_eq!(reply["value"]["kind"], "bad_request", "{reply}");
                let message = reply["value"]["message"].as_str().unwrap();
                assert!(
                    message.contains("notes") && message.contains(reason),
                    "{message}"
                );
                let lookup = turn_lookup(&scene.world, scene.timeout(), TURN);
                assert_eq!(lookup["value"]["kind"], "not_found", "{lookup}");
            },
        );
    }
}

#[test]
fn frozen_identity_and_settled_effects() {
    scenario("cxp-success", Behavior::Success, TWO, |scene, reply| {
        assert_eq!(reply["response"], "acceptance", "{reply}");
        let step = scene.closed();
        let slot = &step["step"]["slots"][0];
        assert_eq!(slot["outcome"], "succeeded", "{step}");
        assert_eq!(
            step["reply"]["results"][0]["payload"]["payload"]["value"],
            json!({"value":6,"printed":"3\n"})
        );
        let identity: Value =
            serde_json::from_str(slot["binding"]["tool_identity"].as_str().unwrap()).unwrap();
        assert_eq!(
            identity,
            json!({"cxp_version":2,"mounts":[{"name":"notes","node_id":node::ID,"catalog_digest":node::DIGEST}]})
        );
        let calls = slot["subcalls"].as_array().unwrap();
        assert_eq!(calls.len(), 2);
        for call in calls {
            assert_eq!(call["stage"]["stage"], "settled");
            assert_eq!(
                call["stage"]["effects"]["entries"][0]["changes"][0]["target"],
                "note.txt"
            );
        }
    });
}

#[test]
fn output_and_subcall_limits() {
    for (script, code, count, reason) in [
        ("return 'x' * 65537", "output_limit_exceeded", 0, "65536"),
        (
            "for i in range(257):\n    notes.work.write()",
            "script_error",
            256,
            "256",
        ),
    ] {
        scenario(
            &format!("cxp-limit-{count}"),
            Behavior::Success,
            script,
            |scene, reply| {
                assert_eq!(reply["response"], "acceptance", "{reply}");
                let step = scene.closed();
                let slot = &step["step"]["slots"][0];
                assert_eq!(slot["outcome"], "failed");
                let error = &step["reply"]["results"][0]["payload"]["payload"];
                assert_eq!(error["code"], code, "{error}");
                assert!(
                    error["message"].as_str().unwrap().contains(reason),
                    "{error}"
                );
                assert_eq!(slot["subcalls"].as_array().unwrap().len(), count);
                assert_eq!(
                    scene
                        .node
                        .requests
                        .try_iter()
                        .filter(|m| m["type"] == "execute")
                        .count(),
                    count
                );
            },
        );
    }
}

#[test]
fn cancel_settles_in_flight_call() {
    scenario("cxp-cancel", Behavior::AwaitCancel, ONE, |scene, reply| {
        assert_eq!(reply["response"], "acceptance", "{reply}");
        let call = scene.wait_execute();
        ipc(
            &scene.world,
            scene.timeout(),
            json!({"operation":"cancel","turn_id":TURN}),
        );
        let cancel = scene.node.requests.recv_timeout(scene.timeout()).unwrap();
        assert_eq!(cancel["type"], "cancel");
        assert_eq!(cancel["call_id"], call["call_id"]);
        let slot = &scene.closed()["step"]["slots"][0];
        assert_eq!(slot["outcome"], "cancelled", "{slot}");
        assert_eq!(slot["subcalls"][0]["stage"]["stage"], "settled");
    });
}

#[test]
fn deadline_during_call() {
    scenario("cxp-deadline", Behavior::Deadline, ONE, |scene, reply| {
        assert_eq!(reply["response"], "acceptance", "{reply}");
        scene.wait_execute();
        let slot = &scene.closed()["step"]["slots"][0];
        assert_eq!(slot["outcome"], "deadline", "{slot}");
    });
}

#[test]
fn reconnect_queries_until_settled_without_replay() {
    scenario(
        "cxp-reconnect",
        Behavior::Disconnect,
        "return notes.work.write() + 1",
        |scene, reply| {
            assert_eq!(reply["response"], "acceptance", "{reply}");
            let step = scene.closed();
            assert_eq!(step["step"]["slots"][0]["outcome"], "succeeded", "{step}");
            assert_eq!(
                step["reply"]["results"][0]["payload"]["payload"]["value"]["value"],
                4
            );
            let requests: Vec<_> = scene
                .node
                .requests
                .try_iter()
                .map(|msg| msg["type"].clone())
                .collect();
            assert_eq!(
                requests,
                [
                    "hello", "describe", "execute", "hello", "receipt", "receipt"
                ]
            );
        },
    );
}

#[test]
fn expired_success_cannot_continue_script() {
    scenario("cxp-expired", Behavior::Expired, ONE, |scene, reply| {
        assert_eq!(reply["response"], "acceptance", "{reply}");
        let step = scene.closed();
        assert_eq!(step["step"]["slots"][0]["outcome"], "failed");
        assert_eq!(
            step["reply"]["results"][0]["payload"]["payload"]["code"],
            "result_unavailable"
        );
    });
}

#[test]
fn crash_leaves_second_call_dispatched() {
    scenario("cxp-crash", Behavior::HoldSecond, TWO, |scene, reply| {
        assert_eq!(reply["response"], "acceptance", "{reply}");
        scene.wait_execute();
        assert_eq!(scene.wait_execute()["call_id"]["ordinal"], 1);
        support::assert_forced_kill(&scene.world.kill_daemon().unwrap());
        scene.world.start_daemon().unwrap();
        let lookup = turn_lookup(&scene.world, scene.timeout(), TURN);
        let slot = &lookup["value"]["turn"]["steps"][0]["slots"][0];
        assert_eq!(slot["outcome"], "indeterminate", "{lookup}");
        assert_eq!(slot["subcalls"][0]["stage"]["stage"], "settled");
        assert_eq!(slot["subcalls"][1]["stage"]["stage"], "dispatched");
    });
}
