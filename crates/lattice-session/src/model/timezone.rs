// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! IANA 时区名称核验、调用方时区传递、宿主机时区回退与秒级 RFC 3339 当地时间投影。

use std::{
    fmt,
    hash::{Hash, Hasher},
    str::FromStr,
};

use chrono::{DateTime, SecondsFormat, Utc};
use jiff::tz::TimeZone;
use lattice_context::{ProjectedTimeZone, TimeZoneSource};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

/// IANA 时区名称的最大 UTF-8 字节数。
pub const MAX_TIMEZONE_BYTES: usize = 128;

/// IANA 时区名称不合法的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum IanaTimeZoneError {
    #[error("时区名不能为空")]
    Empty,
    #[error("时区名不能超过 {MAX_TIMEZONE_BYTES} 字节")]
    TooLong,
    #[error("时区名不能包含空白或控制字符")]
    InvalidCharacter,
    #[error("无法识别的规范 IANA 时区名")]
    Unknown,
}

/// 经捆绑 IANA 时区库核验的规范时区标识（如 `Asia/Shanghai`、`America/New_York`、`UTC`）。
#[derive(Clone)]
pub struct IanaTimeZone {
    name: String,
    zone: TimeZone,
}

impl IanaTimeZone {
    /// 校验规范 IANA 时区名称（拒绝空值、超长、空白/控制字符、固定偏移串及大小写非规范写法）。
    pub fn parse(value: &str) -> Result<Self, IanaTimeZoneError> {
        if value.is_empty() {
            return Err(IanaTimeZoneError::Empty);
        }
        if value.len() > MAX_TIMEZONE_BYTES {
            return Err(IanaTimeZoneError::TooLong);
        }
        if value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(IanaTimeZoneError::InvalidCharacter);
        }
        let zone = TimeZone::get(value).map_err(|_| IanaTimeZoneError::Unknown)?;
        let Some(canonical) = zone.iana_name() else {
            return Err(IanaTimeZoneError::Unknown);
        };
        if canonical != value {
            return Err(IanaTimeZoneError::Unknown);
        }
        Ok(Self {
            name: value.to_owned(),
            zone,
        })
    }

    /// 返回 `UTC` 规范时区。
    pub fn utc() -> Self {
        Self {
            name: "UTC".to_owned(),
            zone: TimeZone::UTC,
        }
    }

    /// 检测当前进程运行环境的系统 IANA 时区；无法确定有效 IANA 标识时返回 `None`。
    pub fn detect_system() -> Option<Self> {
        let sys = TimeZone::try_system().ok()?;
        let raw_name = sys.iana_name()?;
        let canonical = TimeZone::get(raw_name).ok()?;
        let name = canonical.iana_name()?.to_owned();
        if name.is_empty()
            || name.len() > MAX_TIMEZONE_BYTES
            || name.chars().any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return None;
        }
        Some(Self {
            name,
            zone: canonical,
        })
    }

    /// 返回规范 IANA 时区名切片。
    pub fn as_str(&self) -> &str {
        &self.name
    }

    pub(crate) fn jiff_zone(&self) -> &TimeZone {
        &self.zone
    }
}

impl fmt::Debug for IanaTimeZone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("IanaTimeZone").field(&self.name).finish()
    }
}

impl fmt::Display for IanaTimeZone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}

impl PartialEq for IanaTimeZone {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl Eq for IanaTimeZone {}

impl PartialOrd for IanaTimeZone {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for IanaTimeZone {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.name.cmp(&other.name)
    }
}

impl Hash for IanaTimeZone {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

impl PartialEq<str> for IanaTimeZone {
    fn eq(&self, other: &str) -> bool {
        self.name == other
    }
}

impl PartialEq<&str> for IanaTimeZone {
    fn eq(&self, other: &&str) -> bool {
        self.name == *other
    }
}

impl AsRef<str> for IanaTimeZone {
    fn as_ref(&self) -> &str {
        &self.name
    }
}

impl FromStr for IanaTimeZone {
    type Err = IanaTimeZoneError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl Serialize for IanaTimeZone {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.name.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for IanaTimeZone {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// 调用方（前端或网关）随输入传递的时区来源；不能伪造后台宿主机或回退来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallerTimeZoneSource {
    /// 用户显式设置的时区偏好（如 Telegram `/timezone`）。
    User,
    /// 客户端进程检测到的系统时区（如 CLI / TUI）。
    Client,
}

/// 调用方随 `submit` 或 `feed` 传递的可选时区上下文。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallerTimeZone {
    pub timezone: IanaTimeZone,
    pub source: CallerTimeZoneSource,
}

impl CallerTimeZone {
    /// 构造用户显式设置的时区上下文。
    pub fn user(timezone: IanaTimeZone) -> Self {
        Self {
            timezone,
            source: CallerTimeZoneSource::User,
        }
    }

    /// 构造客户端环境检测到的时区上下文。
    pub fn client(timezone: IanaTimeZone) -> Self {
        Self {
            timezone,
            source: CallerTimeZoneSource::Client,
        }
    }

    /// 检测当前客户端进程的系统 IANA 时区并标记为 `client`；无法检测时返回 `None`。
    pub fn detect_client() -> Option<Self> {
        IanaTimeZone::detect_system().map(Self::client)
    }
}

/// [`InputTimeZone`] 违反组合不变量的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum InputTimeZoneError {
    #[error("fallback 时区来源的时区名必须为 UTC")]
    FallbackMustBeUtc,
}

/// 随 `Node::Input` 持久冻结的输入时区与来源。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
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

impl InputTimeZone {
    /// 校验组合不变量并构造 [`InputTimeZone`]（`Fallback` 来源只允许搭配 `UTC`）。
    pub fn new(timezone: IanaTimeZone, source: TimeZoneSource) -> Result<Self, InputTimeZoneError> {
        if source == TimeZoneSource::Fallback && timezone.as_str() != "UTC" {
            return Err(InputTimeZoneError::FallbackMustBeUtc);
        }
        Ok(Self { timezone, source })
    }

    /// 构造宿主机与客户端均不可用时的 `UTC` 回退时区。
    pub fn utc_fallback() -> Self {
        Self {
            timezone: IanaTimeZone::utc(),
            source: TimeZoneSource::Fallback,
        }
    }

    /// 按优先级（`user` / `client` -> 后台 `host` -> `UTC` `fallback`）解析本批输入的冻结时区。
    pub fn resolve(caller: Option<CallerTimeZone>) -> Self {
        match caller {
            Some(CallerTimeZone {
                timezone,
                source: CallerTimeZoneSource::User,
            }) => Self {
                timezone,
                source: TimeZoneSource::User,
            },
            Some(CallerTimeZone {
                timezone,
                source: CallerTimeZoneSource::Client,
            }) => Self {
                timezone,
                source: TimeZoneSource::Client,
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

    /// 返回冻结的规范 IANA 时区标识。
    pub fn timezone(&self) -> &IanaTimeZone {
        &self.timezone
    }

    /// 返回该时区的来源分类。
    pub fn source(&self) -> TimeZoneSource {
        self.source
    }

    /// 转换为模型上下文领域投影所需的纯数据描述。
    pub fn to_projected(&self) -> ProjectedTimeZone {
        ProjectedTimeZone {
            name: self.timezone.as_str().to_owned(),
            source: self.source,
        }
    }
}

impl<'de> Deserialize<'de> for InputTimeZone {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = InputTimeZoneWire::deserialize(deserializer)?;
        Self::new(wire.timezone, wire.source).map_err(serde::de::Error::custom)
    }
}

/// 按输入接受时刻与可选冻结时区计算模型上下文投影使用的秒级 RFC 3339 时间与时区元数据。
///
/// - 旧版迁移记录（`timezone == None`）保持 UTC `Z` 时间且不输出时区属性；
/// - 冻结时区为 `UTC` 时使用 `Z` 后缀，其他 IANA 时区按接受时刻的实际规则（含夏令时）输出偏移量。
pub fn project_input_time(
    accepted_at: DateTime<Utc>,
    timezone: Option<&InputTimeZone>,
) -> (String, Option<ProjectedTimeZone>) {
    let utc_secs = || accepted_at.to_rfc3339_opts(SecondsFormat::Secs, true);
    let Some(tz) = timezone else {
        return (utc_secs(), None);
    };
    let projected = Some(tz.to_projected());
    if tz.timezone().as_str() == "UTC" {
        return (utc_secs(), projected);
    }
    match jiff::Timestamp::from_second(accepted_at.timestamp()) {
        Ok(instant) => {
            let local = instant.to_zoned(tz.timezone().jiff_zone().clone());
            (
                local.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string(),
                projected,
            )
        }
        Err(_) => (
            utc_secs(),
            Some(ProjectedTimeZone {
                name: "UTC".to_owned(),
                source: TimeZoneSource::Fallback,
            }),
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

        for (invalid, expected) in [
            ("", IanaTimeZoneError::Empty),
            (
                &"a".repeat(MAX_TIMEZONE_BYTES + 1),
                IanaTimeZoneError::TooLong,
            ),
            (" Asia/Shanghai", IanaTimeZoneError::InvalidCharacter),
            ("Asia/Shanghai\n", IanaTimeZoneError::InvalidCharacter),
            ("Asia/Shang hai", IanaTimeZoneError::InvalidCharacter),
            ("Asia/Shanghai\0", IanaTimeZoneError::InvalidCharacter),
            ("+08:00", IanaTimeZoneError::Unknown),
            ("UTC+8", IanaTimeZoneError::Unknown),
            ("Invalid/NoSuchZone", IanaTimeZoneError::Unknown),
            ("asia/shanghai", IanaTimeZoneError::Unknown),
        ] {
            assert_eq!(IanaTimeZone::parse(invalid), Err(expected), "{invalid:?}");
            assert!(
                serde_json::from_value::<IanaTimeZone>(serde_json::json!(invalid)).is_err(),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn input_timezone_enforces_fallback_utc_invariant_and_formats_dst_offsets() {
        let ny = IanaTimeZone::parse("America/New_York").unwrap();
        assert_eq!(
            InputTimeZone::new(ny.clone(), TimeZoneSource::Fallback),
            Err(InputTimeZoneError::FallbackMustBeUtc)
        );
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
            let at: DateTime<Utc> = raw_utc.parse().unwrap();
            let (formatted, projected) = project_input_time(at, Some(&user_ny));
            assert_eq!(formatted, expected_local);
            assert_eq!(
                projected,
                Some(ProjectedTimeZone {
                    name: "America/New_York".into(),
                    source: TimeZoneSource::User,
                })
            );
        }

        let kathmandu = InputTimeZone::new(
            IanaTimeZone::parse("Asia/Kathmandu").unwrap(),
            TimeZoneSource::Client,
        )
        .unwrap();
        let (ktm_time, ktm_proj) =
            project_input_time("2026-12-12T09:15:00Z".parse().unwrap(), Some(&kathmandu));
        assert_eq!(ktm_time, "2026-12-12T15:00:00+05:45");
        assert_eq!(
            ktm_proj,
            Some(ProjectedTimeZone {
                name: "Asia/Kathmandu".into(),
                source: TimeZoneSource::Client,
            })
        );

        let fallback = InputTimeZone::utc_fallback();
        let (fb_time, fb_proj) =
            project_input_time("2026-12-12T09:15:00.456Z".parse().unwrap(), Some(&fallback));
        assert_eq!(fb_time, "2026-12-12T09:15:00Z");
        assert_eq!(
            fb_proj,
            Some(ProjectedTimeZone {
                name: "UTC".into(),
                source: TimeZoneSource::Fallback,
            })
        );

        let (legacy_time, legacy_proj) =
            project_input_time("2026-12-11T23:59:59.999Z".parse().unwrap(), None);
        assert_eq!(legacy_time, "2026-12-11T23:59:59Z");
        assert_eq!(legacy_proj, None);
    }
}
