// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! LATTICE 本地后台内置 IM 网关（当前支持 Telegram 私聊文本与图片接入）。
//!
//! 根模块公开宿主组装所需的只读构造入口 [`prepare_im_gateway`]、构造判定 [`ImBuildOutcome`]、
//! 待初始化网关实例 [`PreparedImGateway`]、已初始化网关实例 [`InitializedImGateway`]、
//! 台账启动错误 [`ImGatewayError`]，以及台账格式查询 [`query_ledger_format`] 与显式升级 [`upgrade_ledger`]。

mod album;
mod command;
mod config;
mod gateway;
mod identity;
mod ledger;
mod markdown;
mod media;
mod redact;
mod reply;
mod telegram;
mod telegram_http;
mod timezone;
mod usage;

#[cfg(test)]
mod gateway_tests;

pub use config::{ImBuildOutcome, prepare_im_gateway};
pub use gateway::{ImGatewayError, InitializedImGateway, PreparedImGateway};
pub use ledger::{query_ledger_format, upgrade_ledger};
