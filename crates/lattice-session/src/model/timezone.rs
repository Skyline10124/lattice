// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! IANA 时区名称核验、调用方时区传递、宿主机时区回退与秒级 RFC 3339 当地时间投影。

use std::fmt;

use chrono::{DateTime, SecondsFormat, Utc};
use jiff::tz::TimeZone;
use lattice_context::TimeZoneSource;
use serde::{Deserialize, Serialize};

const MAX_TIMEZONE_BYTES: usize = 128;

/// 经捆绑 IANA 时区库核验的规范时区标识（如 `Asia/Shanghai`、`America/New_York`、`UTC`）。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct IanaTimeZone(String);

impl IanaTimeZone {
    /// 校验规范 IANA 时区名称（拒绝空值、超长、空白/控制字符、固定偏移串及大小写非规范写法）。
    pub fn parse(value: &str) -> Result<Self, &'static str> {
        if value.is_empty()
            || value.len() > MAX_TIMEZONE_BYTES
            || value
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err("时区名格式无效");
        }
        let zone = TimeZone::get(value).map_err(|_| "无法识别的规范 IANA 时区名")?;
        if zone.iana_name() != Some(value) {
            return Err("无法识别的规范 IANA 时区名");
        }
        Ok(Self(value.to_owned()))
    }

    pub fn utc() -> Self {
        Self("UTC".to_owned())
    }

    /// 检测当前进程运行环境的系统 IANA 时区；无法确定有效 IANA 标识时返回 `None`。
    pub fn detect_system() -> Option<Self> {
        let raw = TimeZone::try_system().ok()?.iana_name()?.to_owned();
        let canonical = TimeZone::get(&raw).ok()?;
        Self::parse(canonical.iana_name()?).ok()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for IanaTimeZone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for IanaTimeZone {
    type Error = &'static str;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse(&raw)
    }
}

impl From<IanaTimeZone> for String {
    fn from(zone: IanaTimeZone) -> Self {
        zone.0
    }
}

/// 调用方（前端或网关）随输入传递的时区来源；不能伪造后台宿主机或回退来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallerTimeZoneSource {
    User,
    Client,
}

/// 调用方随 `submit` 或 `feed` 传递的可选时区上下文。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallerTimeZone {
    pub timezone: IanaTimeZone,
    pub source: CallerTimeZoneSource,
}

impl CallerTimeZone {
    pub fn user(timezone: IanaTimeZone) -> Self {
        Self {
            timezone,
            source: CallerTimeZoneSource::User,
        }
    }

    pub fn client(timezone: IanaTimeZone) -> Self {
        Self {
            timezone,
            source: CallerTimeZoneSource::Client,
        }
    }

    pub fn detect_client() -> Option<Self> {
        IanaTimeZone::detect_system().map(Self::client)
    }
}

/// 随 `Node::Input` 持久冻结的输入时区与来源。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "InputTimeZoneWire")]
pub struct InputTimeZone {
    timezone: IanaTimeZone,
    source: TimeZoneSource,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InputTimeZoneWire {
    timezone: IanaTimeZone,
    source: TimeZoneSource,
}

impl TryFrom<InputTimeZoneWire> for InputTimeZone {
    type Error = &'static str;

    fn try_from(wire: InputTimeZoneWire) -> Result<Self, Self::Error> {
        Self::new(wire.timezone, wire.source)
    }
}

impl InputTimeZone {
    /// 校验组合不变量并构造 [`InputTimeZone`]（`Fallback` 来源只允许搭配 `UTC`）。
    pub fn new(timezone: IanaTimeZone, source: TimeZoneSource) -> Result<Self, &'static str> {
        if source == TimeZoneSource::Fallback && timezone.0 != "UTC" {
            return Err("fallback 时区来源的时区名必须为 UTC");
        }
        Ok(Self { timezone, source })
    }

    pub fn utc_fallback() -> Self {
        Self {
            timezone: IanaTimeZone::utc(),
            source: TimeZoneSource::Fallback,
        }
    }

    /// 按优先级（`user` / `client` -> 后台 `host` -> `UTC` `fallback`）解析本批输入的冻结时区。
    pub fn resolve(caller: Option<CallerTimeZone>) -> Self {
        match caller {
            Some(CallerTimeZone { timezone, source }) => Self {
                timezone,
                source: match source {
                    CallerTimeZoneSource::User => TimeZoneSource::User,
                    CallerTimeZoneSource::Client => TimeZoneSource::Client,
                },
            },
            None => match IanaTimeZone::detect_system() {
                Some(timezone) => Self {
                    timezone,
                    source: TimeZoneSource::Host,
                },
                None => Self::utc_fallback(),
            },
        }
    }
}

/// 按输入接受时刻与可选冻结时区计算模型上下文投影使用的秒级 RFC 3339 时间与时区元数据。
pub fn project_input_time(
    accepted_at: DateTime<Utc>,
    timezone: Option<&InputTimeZone>,
) -> (String, Option<(String, TimeZoneSource)>) {
    let utc_secs = || accepted_at.to_rfc3339_opts(SecondsFormat::Secs, true);
    let Some(tz) = timezone else {
        return (utc_secs(), None);
    };
    let projected = Some((tz.timezone.0.clone(), tz.source));
    if tz.timezone.0 == "UTC" {
        return (utc_secs(), projected);
    }
    match (
        TimeZone::get(&tz.timezone.0),
        jiff::Timestamp::from_second(accepted_at.timestamp()),
    ) {
        (Ok(zone), Ok(instant)) => (
            instant
                .to_zoned(zone)
                .strftime("%Y-%m-%dT%H:%M:%S%:z")
                .to_string(),
            projected,
        ),
        _ => (
            utc_secs(),
            Some(("UTC".to_owned(), TimeZoneSource::Fallback)),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iana_timezone_validates_canonical_names_and_rejects_invalid_inputs() {
        for valid in [
            "UTC",
            "Etc/UTC",
            "Asia/Shanghai",
            "Asia/Kathmandu",
            "America/New_York",
            "America/Argentina/Buenos_Aires",
            "Europe/London",
        ] {
            let parsed = IanaTimeZone::parse(valid).unwrap();
            assert_eq!(parsed.as_str(), valid);
            let wire = serde_json::to_value(&parsed).unwrap();
            assert_eq!(wire, serde_json::json!(valid));
            assert_eq!(
                serde_json::from_value::<IanaTimeZone>(wire).unwrap(),
                parsed
            );
        }

        for invalid in [
            "",
            &"a".repeat(MAX_TIMEZONE_BYTES + 1),
            " Asia/Shanghai",
            "Asia/Shanghai\n",
            "Asia/Shang hai",
            "Asia/Shanghai\0",
            "+08:00",
            "UTC+8",
            "Invalid/NoSuchZone",
            "asia/shanghai",
        ] {
            assert!(IanaTimeZone::parse(invalid).is_err(), "{invalid:?}");
            assert!(
                serde_json::from_value::<IanaTimeZone>(serde_json::json!(invalid)).is_err(),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn input_timezone_enforces_fallback_utc_invariant_and_formats_dst_offsets() {
        let ny = IanaTimeZone::parse("America/New_York").unwrap();
        assert!(InputTimeZone::new(ny.clone(), TimeZoneSource::Fallback).is_err());
        assert!(
            serde_json::from_value::<InputTimeZone>(serde_json::json!({
                "timezone": "America/New_York",
                "source": "fallback",
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<InputTimeZone>(serde_json::json!({
                "timezone": "UTC",
                "source": "fallback",
                "extra": 1,
            }))
            .is_err()
        );

        let user_ny = InputTimeZone::new(ny, TimeZoneSource::User).unwrap();
        for (raw_utc, expected_local) in [
            ("2026-03-08T06:59:59.987Z", "2026-03-08T01:59:59-05:00"),
            ("2026-03-08T07:00:00.123Z", "2026-03-08T03:00:00-04:00"),
        ] {
            let (formatted, projected) =
                project_input_time(raw_utc.parse().unwrap(), Some(&user_ny));
            assert_eq!(formatted, expected_local);
            assert_eq!(
                projected,
                Some(("America/New_York".into(), TimeZoneSource::User))
            );
        }

        let kathmandu = InputTimeZone::new(
            IanaTimeZone::parse("Asia/Kathmandu").unwrap(),
            TimeZoneSource::Client,
        )
        .unwrap();
        assert_eq!(
            project_input_time("2026-12-12T09:15:00Z".parse().unwrap(), Some(&kathmandu)),
            (
                "2026-12-12T15:00:00+05:45".into(),
                Some(("Asia/Kathmandu".into(), TimeZoneSource::Client))
            )
        );
        assert_eq!(
            project_input_time(
                "2026-12-12T09:15:00.456Z".parse().unwrap(),
                Some(&InputTimeZone::utc_fallback())
            ),
            (
                "2026-12-12T09:15:00Z".into(),
                Some(("UTC".into(), TimeZoneSource::Fallback))
            )
        );
        assert_eq!(
            project_input_time("2026-12-11T23:59:59.999Z".parse().unwrap(), None),
            ("2026-12-11T23:59:59Z".into(), None)
        );
    }
}
