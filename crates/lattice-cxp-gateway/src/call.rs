// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use crate::{
    CxpMount, SubcallSettlement,
    connection::{Connection, ExchangeError},
    settle,
};
use lattice_conversation::SubcallOutcome;
use lattice_cxp::{CallId, MAX_OUTPUT_LIMIT, ReceiptLookup, RejectCode, Request, Response};
use serde_json::Value;
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::time::{Instant, sleep, timeout_at};

const CANCEL_POLL: Duration = Duration::from_millis(5);
const RETRY: Duration = Duration::from_millis(20);

impl CxpMount {
    pub async fn call(
        &self,
        call_id: CallId,
        handle: &str,
        method: &str,
        arguments: Value,
        turn_deadline: Instant,
        cancel: &AtomicBool,
    ) -> SubcallSettlement {
        let mut deadline = turn_deadline + self.settle_grace;
        let mut slot = self.connection.lock().await;
        let expired = || settle::not_executed("结算期限已过，未发出 execute".into());
        let now = Instant::now();
        if now >= deadline {
            return expired();
        }
        // 在途时独占连接。若调用任务被丢弃，半写的帧和迟到的回复都不能进入下一次调用。
        let mut conn = match slot.take().filter(Connection::alive) {
            Some(conn) => conn,
            None => match self
                .reconnect((now + self.settle_grace).min(deadline))
                .await
            {
                Ok(Some(conn)) => conn,
                Ok(None) => {
                    return settle::not_executed(format!(
                        "CXP 节点 `{}` 重连时 node_id 与开轮时不同",
                        self.name().as_str()
                    ));
                }
                Err(e) => return settle::not_executed(e.to_string()),
            },
        };
        let remaining = turn_deadline
            .saturating_duration_since(Instant::now())
            .as_millis();
        let request = Request::Execute {
            call_id: call_id.clone(),
            catalog_digest: self.description.catalog_digest().clone(),
            handle: handle.into(),
            method: method.into(),
            arguments,
            remaining_ms: u64::try_from(remaining).unwrap_or(u64::MAX),
            output_limit: MAX_OUTPUT_LIMIT,
        };
        let request = match conn.encode(request) {
            Ok(request) => request,
            Err(e) => {
                *slot = Some(conn);
                return settle::not_executed(e.to_string());
            }
        };
        // 编码也可能耗尽剩余时间。timeout_at 会先轮询写操作，须在首次写出前核对期限。
        if Instant::now() >= deadline {
            *slot = Some(conn);
            return expired();
        }
        let reply = match timeout_at(deadline, conn.send(request)).await {
            Ok(Ok(id)) => {
                self.wait(&mut conn, id, &call_id, &mut deadline, cancel)
                    .await
            }
            Ok(Err(e)) => Err(e),
            Err(_) => return settle::indeterminate(),
        };
        let mut active = Some(conn);
        let settlement = match reply {
            Ok(Response::ExecuteResult { outcome }) => settle::executed(&self.description, outcome),
            Ok(Response::Rejected {
                code: code @ (RejectCode::CatalogMismatch | RejectCode::InvalidRequest),
                message,
            }) => settle::rejected(code.as_str(), message),
            Ok(Response::Rejected {
                code: RejectCode::DuplicateInvocation,
                ..
            }) => self.reconcile(&mut active, &call_id, deadline).await,
            Err(ExchangeError::Io(_)) => {
                deadline = deadline.min(Instant::now() + self.settle_grace);
                active = None;
                self.reconcile(&mut active, &call_id, deadline).await
            }
            _ => settle::indeterminate(),
        };
        if !matches!(settlement.outcome, SubcallOutcome::Indeterminate) {
            *slot = active;
        }
        settlement
    }

    // 身份不同立即停止，只有未能建立连接时才可在对账期限内重试。
    async fn reconnect(
        &self,
        deadline: Instant,
    ) -> Result<Option<Connection>, crate::GatewayError> {
        let (conn, id, _) = self.endpoint.connect(deadline).await?;
        Ok((id == self.node_id).then_some(conn))
    }

    async fn wait(
        &self,
        conn: &mut Connection,
        id: u64,
        call_id: &CallId,
        deadline: &mut Instant,
        cancel: &AtomicBool,
    ) -> Result<Response, ExchangeError> {
        let mut sent = false;
        loop {
            tokio::select! {
                biased;
                reply = timeout_at(*deadline, conn.receive(id)) => {
                    return reply.map_err(|_| ExchangeError::Timeout)?;
                }
                _ = sleep(CANCEL_POLL), if !sent => {}
            }
            if cancel.load(Ordering::Relaxed) {
                *deadline = (*deadline).min(Instant::now() + self.settle_grace);
                let request = conn.encode(Request::Cancel {
                    call_id: call_id.clone(),
                })?;
                timeout_at(*deadline, conn.send(request))
                    .await
                    .map_err(|_| ExchangeError::Timeout)??;
                sent = true;
            }
        }
    }

    async fn reconcile(
        &self,
        active: &mut Option<Connection>,
        id: &CallId,
        mut deadline: Instant,
    ) -> SubcallSettlement {
        loop {
            if Instant::now() >= deadline {
                return settle::indeterminate();
            }
            let conn = match active {
                Some(conn) => conn,
                None => match self.reconnect(deadline).await {
                    Ok(Some(conn)) => active.insert(conn),
                    Ok(None) => return settle::indeterminate(),
                    Err(_) => {
                        retry(deadline).await;
                        continue;
                    }
                },
            };
            let query = conn.exchange(Request::Receipt {
                call_id: id.clone(),
            });
            let lookup = match timeout_at(deadline, query).await {
                Ok(Ok(Response::ReceiptResult { lookup })) => lookup,
                Ok(Err(ExchangeError::Io(_))) => {
                    deadline = deadline.min(Instant::now() + self.settle_grace);
                    *active = None;
                    retry(deadline).await;
                    continue;
                }
                _ => return settle::indeterminate(),
            };
            match lookup {
                ReceiptLookup::Pending => retry(deadline).await,
                ReceiptLookup::NeverExecuted => {
                    return settle::not_executed("CXP 节点确认未执行该调用".into());
                }
                ReceiptLookup::Expired { outcome } => return settle::expired(outcome),
                ReceiptLookup::Settled { receipt } => {
                    return settle::receipt(&self.description, id, receipt);
                }
            }
        }
    }
}

async fn retry(deadline: Instant) {
    tokio::time::sleep_until(deadline.min(Instant::now() + RETRY)).await;
}
