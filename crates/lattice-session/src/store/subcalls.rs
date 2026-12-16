// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 子调用按所属调用和大端序号相邻存放。写事务只取末条，完整读取按同一快照组装槽位。

use super::{codec::*, *};
use lattice_conversation::{InvocationId, SubcallRecord};
use redb::ReadableTable;

pub(super) fn key(id: InvocationId, ordinal: u32) -> Vec<u8> {
    let mut key = id.as_str().into_bytes();
    key.extend(ordinal.to_be_bytes());
    key
}

fn record(id: InvocationId, raw_key: &[u8], value: &[u8]) -> Result<SubcallRecord> {
    let record: SubcallRecord = decode("subcalls", &id.as_str(), value)?;
    if raw_key != key(id, record.ordinal) {
        return Err(corrupt("subcalls", &id.as_str(), "子调用键与记录序号不符"));
    }
    Ok(record)
}

pub(super) fn last(
    table: &impl ReadableTable<&'static [u8], &'static [u8]>,
    id: InvocationId,
) -> Result<Option<SubcallRecord>> {
    let mut rows = table.range(key(id, 0).as_slice()..=key(id, u32::MAX).as_slice())?;
    rows.next_back()
        .transpose()?
        .map(|(k, v)| record(id, k.value(), v.value()))
        .transpose()
}

pub(super) fn load(
    table: &impl ReadableTable<&'static [u8], &'static [u8]>,
    node: &mut Node,
) -> Result<u64> {
    let Node::Step { slots, .. } = node else {
        return Ok(0);
    };
    let mut count = 0;
    for slot in slots {
        let id = slot.binding.invocation_id;
        for row in table.range(key(id, 0).as_slice()..=key(id, u32::MAX).as_slice())? {
            let (k, v) = row?;
            slot.subcalls.push(record(id, k.value(), v.value())?);
            count += 1;
        }
        validate::subcalls(slot).map_err(|detail| corrupt("subcalls", &id.as_str(), detail))?;
    }
    Ok(count)
}
