// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 已知凭据值的单遍重叠区间并集替换。

use std::collections::VecDeque;

use crate::{KnownSecretPolicy, REDACTED};

#[derive(Clone, Default)]
struct Node {
    edges: Vec<(u8, u32)>,
    fail: u32,
    /// 当前状态及其失败链后缀上可匹配的已知凭据最大字节长度。
    /// 同一结束偏移处若同时命中多条凭据，较短区间必被最长区间包含，
    /// 因此每节点只需维护单个 `max_len` 即可精确求得重叠区间并集。
    max_len: usize,
}

#[derive(Clone)]
pub(crate) struct KnownMatcher {
    nodes: Vec<Node>,
    known_count: usize,
}

impl KnownMatcher {
    pub(crate) fn new(
        known_secrets: impl IntoIterator<Item = impl AsRef<str>>,
        policy: KnownSecretPolicy,
    ) -> Self {
        let mut patterns: Vec<String> = Vec::new();
        for secret in known_secrets {
            let value = secret.as_ref();
            if !accepts_secret(value, policy) {
                continue;
            }
            patterns.push(value.to_owned());
        }
        patterns.sort_unstable();
        patterns.dedup();
        let known_count = patterns.len();
        if patterns.is_empty() {
            return Self {
                nodes: Vec::new(),
                known_count: 0,
            };
        }

        let mut nodes = vec![Node::default()];
        for pattern in &patterns {
            let mut state = 0usize;
            for &byte in pattern.as_bytes() {
                state = match nodes[state]
                    .edges
                    .binary_search_by_key(&byte, |&(edge_byte, _)| edge_byte)
                {
                    Ok(pos) => nodes[state].edges[pos].1 as usize,
                    Err(pos) => {
                        let next =
                            u32::try_from(nodes.len()).expect("已知凭据自动机状态数超出上限");
                        nodes[state].edges.insert(pos, (byte, next));
                        nodes.push(Node::default());
                        next as usize
                    }
                };
            }
            nodes[state].max_len = nodes[state].max_len.max(pattern.len());
        }

        // BFS 构造失败指针，并将失败链上的最大匹配长度向子节点传播。
        let mut queue: VecDeque<u32> = nodes[0].edges.iter().map(|&(_, child)| child).collect();
        while let Some(u) = queue.pop_front() {
            let u_idx = u as usize;
            let u_fail = nodes[u_idx].fail;
            let edge_count = nodes[u_idx].edges.len();
            for edge_idx in 0..edge_count {
                let (byte, child) = nodes[u_idx].edges[edge_idx];
                let mut fallback = u_fail as usize;
                let fail_target = loop {
                    if let Ok(pos) = nodes[fallback]
                        .edges
                        .binary_search_by_key(&byte, |&(edge_byte, _)| edge_byte)
                    {
                        break nodes[fallback].edges[pos].1;
                    }
                    if fallback == 0 {
                        break 0;
                    }
                    fallback = nodes[fallback].fail as usize;
                };
                let child_idx = child as usize;
                nodes[child_idx].fail = fail_target;
                let inherited = nodes[fail_target as usize].max_len;
                if inherited > nodes[child_idx].max_len {
                    nodes[child_idx].max_len = inherited;
                }
                queue.push_back(child);
            }
        }

        Self { nodes, known_count }
    }

    pub(crate) fn known_count(&self) -> usize {
        self.known_count
    }

    pub(crate) fn replace_all(&self, input: &str) -> String {
        if self.nodes.is_empty() || input.is_empty() {
            return input.to_owned();
        }

        // 扫描按结束偏移递增产出匹配区间；后结束的外层长匹配可能比栈顶更早开始
        // （例如 "bc" 先于 "abcd"），因此用单调栈向前回溯合并所有严格重叠（prev_end > start）的区间；
        // 相邻不重叠（prev_end == start，如连续两段独立秘密）保持各自独立替换。
        let mut spans: Vec<(usize, usize)> = Vec::new();
        let mut state = 0usize;
        for (idx, &byte) in input.as_bytes().iter().enumerate() {
            state = loop {
                if let Ok(pos) = self.nodes[state]
                    .edges
                    .binary_search_by_key(&byte, |&(edge_byte, _)| edge_byte)
                {
                    break self.nodes[state].edges[pos].1 as usize;
                }
                if state == 0 {
                    break 0;
                }
                state = self.nodes[state].fail as usize;
            };
            let len = self.nodes[state].max_len;
            if len > 0 {
                let end = idx + 1;
                let mut start = end - len;
                while let Some(&(prev_start, prev_end)) = spans.last() {
                    if prev_end > start {
                        start = start.min(prev_start);
                        spans.pop();
                    } else {
                        break;
                    }
                }
                spans.push((start, end));
            }
        }

        if spans.is_empty() {
            return input.to_owned();
        }
        let mut out = String::with_capacity(input.len());
        let mut cursor = 0;
        for (start, end) in spans {
            out.push_str(&input[cursor..start]);
            out.push_str(REDACTED);
            cursor = end;
        }
        out.push_str(&input[cursor..]);
        out
    }
}

fn accepts_secret(value: &str, policy: KnownSecretPolicy) -> bool {
    if value.is_empty() {
        return false;
    }
    match policy {
        KnownSecretPolicy::AnyNonEmpty => true,
        KnownSecretPolicy::MinChars(min) => value.chars().count() >= min,
    }
}
