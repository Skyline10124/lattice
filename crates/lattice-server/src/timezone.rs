// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 进程内提交的用户时区与本轮时间投影。宿主时区只代表后台环境。

use jiff::tz::TimeZone;
use lattice_session::store::Timestamp;
use serde::{Deserialize, Serialize};

/// 用户显式指定的 IANA 时区，序列化时只保存经核验的名称。
#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct UserTimeZone(TimeZone);

impl TryFrom<String> for UserTimeZone {
    type Error = &'static str;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        let zone = TimeZone::get(&name).map_err(|_| "时区名无效")?;
        zone.iana_name().ok_or("时区名无效")?;
        Ok(Self(zone))
    }
}

impl From<UserTimeZone> for String {
    fn from(zone: UserTimeZone) -> Self {
        zone.name().to_owned()
    }
}

impl UserTimeZone {
    pub fn name(&self) -> &str {
        self.0.iana_name().expect("时区已核验为 IANA 名称")
    }
}

pub(crate) fn runtime_tag(at: Timestamp, user: Option<UserTimeZone>) -> String {
    let (zone, source) = match user {
        Some(user) => (user.0, "user"),
        None => (TimeZone::system(), "host"),
    };
    // 无法确定 IANA 名称时，不能把默认的 UTC 当成已检测到的宿主时区。
    let (time, name, source) = match (
        zone.iana_name(),
        jiff::Timestamp::from_second(at.timestamp()),
    ) {
        (Some(name), Ok(instant)) => {
            let local = instant.to_zoned(zone.clone());
            (
                local.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string(),
                name,
                source,
            )
        }
        _ => (
            at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "UTC",
            "fallback",
        ),
    };
    format!(
        "<lattice-runtime turn_started_at=\"{time}\" timezone=\"{name}\" timezone_source=\"{source}\" />"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_uses_the_offset_at_acceptance_across_daylight_saving() {
        let zone = UserTimeZone::try_from("America/New_York".to_owned()).unwrap();
        for (instant, local) in [
            ("2026-03-08T06:59:59Z", "2026-03-08T01:59:59-05:00"),
            ("2026-03-08T07:00:00Z", "2026-03-08T03:00:00-04:00"),
        ] {
            assert_eq!(
                runtime_tag(instant.parse().unwrap(), Some(zone.clone())),
                format!(
                    "<lattice-runtime turn_started_at=\"{local}\" timezone=\"America/New_York\" timezone_source=\"user\" />"
                )
            );
        }
    }
}
