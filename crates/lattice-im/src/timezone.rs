// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Telegram 私聊的时区偏好独立于会话绑定，随网关实例一起打开和停止发布。

use std::{collections::BTreeMap, ffi::OsStr};

use chrono::{DateTime, Utc};
use jiff::{Timestamp, tz::TimeZone};
use lattice_store::StateLayout;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::{
    gateway::ImGatewayError,
    identity::ChatKey,
    ledger::{
        LedgerError, LedgerPublicationLatch, deserialize_unique_btreemap, open_im_state_dir,
        replace_im_state_guarded,
    },
    telegram::TELEGRAM_REDELIVERY_WINDOW,
};

const FILE_NAME: &str = "timezones";
const MAX_BYTES: usize = 1024 * 1024;
const USAGE: &str = "请发送 /timezone 加上 IANA 时区名，例如 /timezone Asia/Shanghai";

#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub(super) struct Zone(TimeZone);

impl TryFrom<String> for Zone {
    type Error = &'static str;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        let zone = TimeZone::get(&name).map_err(|_| "时区名无效")?;
        zone.iana_name().ok_or("时区名无效")?;
        Ok(Self(zone))
    }
}

impl From<Zone> for String {
    fn from(zone: Zone) -> Self {
        zone.name().to_owned()
    }
}

impl Zone {
    fn name(&self) -> &str {
        self.0.iana_name().expect("时区已核验为 IANA 名称")
    }

    fn context(&self, at: Timestamp) -> String {
        let local = at.to_zoned(self.0.clone());
        format!(
            "Telegram 私聊时区：{}\n提交时当地时间：{}",
            self.name(),
            local.strftime("%Y-%m-%dT%H:%M:%S%:z")
        )
    }
}

pub(super) enum TimezoneCommand {
    Query,
    Change(Option<Zone>),
    Invalid,
}

impl TimezoneCommand {
    pub(super) fn parse(text: &str) -> Self {
        let mut args = text.split_whitespace().skip(1);
        match (args.next(), args.next()) {
            (None, _) => Self::Query,
            (Some("clear"), None) => Self::Change(None),
            (Some(name), None) => match Zone::try_from(name.to_owned()) {
                Ok(zone) => Self::Change(Some(zone)),
                Err(_) => Self::Invalid,
            },
            _ => Self::Invalid,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Preference {
    zone: Option<Zone>,
    update_id: i64,
    updated_at: DateTime<Utc>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Preferences {
    #[serde(deserialize_with = "deserialize_unique_btreemap")]
    chats: BTreeMap<ChatKey, Preference>,
}

pub(super) struct Timezones {
    layout: StateLayout,
    latch: LedgerPublicationLatch,
    preferences: Mutex<Preferences>,
}

impl Timezones {
    pub(super) async fn open(
        layout: StateLayout,
        latch: LedgerPublicationLatch,
    ) -> Result<Self, ImGatewayError> {
        let root = layout.clone();
        let preferences = tokio::task::spawn_blocking(move || {
            lattice_server::with_component_panic_scope(|| {
                let dir = open_im_state_dir(&root)?;
                let bytes = dir
                    .read(OsStr::new(FILE_NAME), Some(MAX_BYTES))
                    .map_err(|_| ImGatewayError::Ledger("im/timezones：无法读取时区设置".into()))?;
                match bytes {
                    None => Ok(Preferences::default()),
                    Some(bytes) => serde_json::from_slice(&bytes)
                        .map_err(|_| ImGatewayError::Ledger("im/timezones：时区设置无效".into())),
                }
            })
        })
        .await
        .map_err(|_| ImGatewayError::Ledger("im/timezones：读取时区设置的任务中断".into()))??;
        Ok(Self {
            layout,
            latch,
            preferences: Mutex::new(preferences),
        })
    }

    pub(super) async fn context(&self, chat: &ChatKey) -> Option<String> {
        let prefs = self.preferences.lock().await;
        let zone = prefs.chats.get(chat)?.zone.as_ref()?;
        Some(zone.context(Timestamp::now()))
    }

    /// 返回空值表示重投，确认更新但不重复回复。清除后仍保留窗口内的序号，避免旧设置重新生效。
    pub(super) async fn execute(
        &self,
        chat: &ChatKey,
        update_id: i64,
        command: &TimezoneCommand,
    ) -> Result<Option<String>, LedgerError> {
        let mut prefs = self.preferences.lock().await;
        let current = prefs.chats.get(chat);
        let zone = match command {
            TimezoneCommand::Query => {
                return Ok(Some(match current.and_then(|p| p.zone.as_ref()) {
                    Some(zone) => format!(
                        "当前时区：{}\n若要清除时区，请发送 /timezone clear",
                        zone.name()
                    ),
                    None => format!("未设置时区\n{USAGE}"),
                }));
            }
            TimezoneCommand::Invalid => {
                return Ok(Some(format!(
                    "错误：无法识别时区，时区设置保持原样\n{USAGE}"
                )));
            }
            TimezoneCommand::Change(zone) => zone,
        };
        let now = Utc::now();
        let cutoff = now - TELEGRAM_REDELIVERY_WINDOW;
        // Telegram 长期无更新后可能重新随机分配 update_id，只在重投窗口内比较序号。
        if current.is_some_and(|p| p.updated_at >= cutoff && update_id <= p.update_id) {
            return Ok(None);
        }
        let mut next = prefs.clone();
        next.chats
            .retain(|_, p| p.zone.is_some() || p.updated_at >= cutoff);
        next.chats.insert(
            chat.clone(),
            Preference {
                zone: zone.clone(),
                update_id,
                updated_at: now,
            },
        );
        let layout = self.layout.clone();
        let latch = self.latch.clone();
        let saved = tokio::task::spawn_blocking(move || {
            lattice_server::with_component_panic_scope(|| {
                let bytes = serde_json::to_vec(&next)
                    .map_err(|_| LedgerError::Io("无法编码时区设置".into()))?;
                if bytes.len() > MAX_BYTES {
                    return Err(LedgerError::InvalidFile("时区设置超过大小上限"));
                }
                let dir = open_im_state_dir(&layout)?;
                replace_im_state_guarded(&dir, FILE_NAME, &bytes, &latch)?;
                Ok(next)
            })
        })
        .await
        .map_err(|_| LedgerError::Io("写入时区设置的任务中断".into()))?;
        match saved {
            Ok(next) => *prefs = next,
            Err(LedgerError::InvalidFile(_)) => {
                return Ok(Some(
                    "错误：无法保存时区设置，时区设置保持原样\n请在运行 LATTICE 的电脑上检查 im/timezones 文件的权限和大小".into(),
                ));
            }
            Err(err) => return Err(err),
        }
        Ok(Some(match zone {
            Some(zone) => format!("已设置时区：{}", zone.name()),
            None => "已清除时区设置".into(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use super::*;
    use crate::telegram::chat_key_from_id;

    #[tokio::test]
    async fn invalid_preferences_are_never_published_or_overwritten() {
        let root = tempfile::tempdir().unwrap();
        let layout = StateLayout::in_state_root(root.path());
        let path = layout.lattice_root().join("im/timezones");
        let zones = Timezones::open(layout.clone(), LedgerPublicationLatch::new())
            .await
            .unwrap();
        let chat = chat_key_from_id(42);
        let set = TimezoneCommand::parse("/timezone UTC");
        zones.execute(&chat, 20, &set).await.unwrap();
        let saved = fs::read(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let clear = TimezoneCommand::parse("/timezone clear");
        assert_eq!(
            zones.execute(&chat, 21, &clear).await.unwrap().unwrap(),
            "错误：无法保存时区设置，时区设置保持原样\n请在运行 LATTICE 的电脑上检查 im/timezones 文件的权限和大小"
        );
        assert!(
            zones
                .context(&chat)
                .await
                .unwrap()
                .starts_with("Telegram 私聊时区：UTC\n")
        );
        assert_eq!(fs::read(&path).unwrap(), saved);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let invalid = br#"{"chats":{"tg:42":{"zone":"Bad/City","update_id":20,"updated_at":"2026-01-01T00:00:00Z"}}}"#;
        fs::write(&path, invalid).unwrap();
        assert!(
            Timezones::open(layout, LedgerPublicationLatch::new())
                .await
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), invalid);
    }

    #[test]
    fn local_context_tracks_daylight_saving_and_rejects_unknown_zones() {
        let zone = Zone::try_from("America/New_York".to_owned()).unwrap();
        for (instant, local) in [
            ("2026-03-08T06:59:59Z", "2026-03-08T01:59:59-05:00"),
            ("2026-03-08T07:00:00Z", "2026-03-08T03:00:00-04:00"),
        ] {
            assert_eq!(
                zone.context(instant.parse().unwrap()),
                format!("Telegram 私聊时区：America/New_York\n提交时当地时间：{local}")
            );
        }
        for name in ["Etc/Unknown", "Invalid/City", "+08:00"] {
            assert!(matches!(
                TimezoneCommand::parse(&format!("/timezone {name}")),
                TimezoneCommand::Invalid
            ));
        }
    }
}
