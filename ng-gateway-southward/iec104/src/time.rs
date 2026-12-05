//! Explicit adapter conversion; protocol time values never read the gateway clock.

use crate::types::TimeInterpretation;
use anyhow::Result as AnyhowResult;
use chrono::{DateTime, Datelike, FixedOffset, TimeZone, Timelike, Utc};
use ng_proto_iec104::time::{Error, Fields, Full, Source};

/// Convert an explicitly provided UTC value to the complete CP56 field layout.
/// The caller establishes UTC applicability; out-of-century values cannot wrap.
pub struct EncodeTime {
    pub instant: DateTime<Utc>,
    pub interpretation: TimeInterpretation,
}

impl EncodeTime {
    pub fn encode(self) -> AnyhowResult<Full, Error> {
        let input = self;
        input
            .interpretation
            .validate()
            .map_err(|_| Error::Field("interpretation"))?;
        let (century, offset) = match input.interpretation {
            TimeInterpretation::Unknown {} => return Err(Error::Required("time interpretation")),
            TimeInterpretation::Utc { century } => (century, 0),
            TimeInterpretation::Fixed {
                century,
                standard_offset_minutes,
                ..
            } => (century, standard_offset_minutes),
        };
        let zone = FixedOffset::east_opt(i32::from(offset) * 60).ok_or(Error::Field("offset"))?;
        let time = input.instant.with_timezone(&zone);
        let year = u8::try_from(time.year() - century).map_err(|_| Error::Field("year"))?;
        Full::try_from(Fields {
            milliseconds: (time.nanosecond() / 1_000_000) as u16 + time.second() as u16 * 1000,
            minute: time.minute() as u8,
            hour: time.hour() as u8,
            day: time.day() as u8,
            weekday: time.weekday().number_from_monday() as u8,
            month: time.month() as u8,
            year,
            invalid: false,
            substituted: false,
            summer_time: false,
        })
    }
}

/// Produce an absolute source instant only from valid full fields and explicit interpretation.
pub fn source_instant(
    value: Source,
    interpretation: Option<TimeInterpretation>,
) -> Option<DateTime<Utc>> {
    let Source::Full(value) = value else {
        return None;
    };
    let interpretation = interpretation?;
    if interpretation.validate().is_err() || !value.fields_valid() {
        return None;
    }
    let fields = value.fields();
    let (century, offset) = match interpretation {
        TimeInterpretation::Unknown {} => return None,
        TimeInterpretation::Utc { century } => (century, 0),
        TimeInterpretation::Fixed {
            century,
            standard_offset_minutes,
            summer_offset_minutes,
        } => (
            century,
            if fields.summer_time {
                summer_offset_minutes?
            } else {
                standard_offset_minutes
            },
        ),
    };
    let zone = FixedOffset::east_opt(i32::from(offset) * 60)?;
    let calendar = zone
        .with_ymd_and_hms(
            century + i32::from(fields.year),
            u32::from(fields.month),
            u32::from(fields.day),
            u32::from(fields.hour),
            u32::from(fields.minute),
            u32::from(fields.milliseconds / 1000),
        )
        .single()?;
    if fields.weekday != 0 && u32::from(fields.weekday) != calendar.weekday().number_from_monday() {
        return None;
    }
    calendar
        .with_nanosecond(u32::from(fields.milliseconds % 1000) * 1_000_000)
        .map(|time| time.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::{source_instant, EncodeTime};
    use crate::types::TimeInterpretation;
    use anyhow::Result as AnyhowResult;
    use chrono::{Duration, TimeZone, Utc};
    use ng_proto_iec104::time::{Error, Full, Source};

    /// Raw calendars do not become absolute time until century and seasonal offset are explicit.
    #[test]
    fn explicit_interpretation_preserves_unknown_and_round_trips_exact_source_time(
    ) -> AnyhowResult<()> {
        let raw = Full::try_from(&[0xd2, 0x04, 18, 3, 5, 6, 26][..])?;
        let expected = Utc
            .with_ymd_and_hms(2026, 6, 5, 3, 18, 1)
            .single()
            .ok_or_else(|| anyhow::anyhow!("fixture date"))?
            + Duration::milliseconds(234);
        assert_eq!(source_instant(Source::Full(raw), None), None);
        assert_eq!(
            source_instant(
                Source::Full(raw),
                Some(TimeInterpretation::Utc { century: 2000 })
            ),
            Some(expected)
        );
        let encoded = EncodeTime {
            instant: expected,
            interpretation: TimeInterpretation::Utc { century: 2000 },
        }
        .encode()?;
        assert_eq!(encoded.fields().milliseconds, 1234);
        assert!(matches!(
            EncodeTime {
                instant: expected,
                interpretation: TimeInterpretation::Unknown {}
            }
            .encode(),
            Err(Error::Required(_))
        ));
        let summer = Full::try_from(&[0xd2, 0x04, 18, 0x83, 5, 6, 26][..])?;
        assert_eq!(
            source_instant(
                Source::Full(summer),
                Some(TimeInterpretation::Fixed {
                    century: 2000,
                    standard_offset_minutes: 60,
                    summer_offset_minutes: None
                })
            ),
            None
        );
        assert_eq!(
            source_instant(
                Source::Full(summer),
                Some(TimeInterpretation::Fixed {
                    century: 2000,
                    standard_offset_minutes: 60,
                    summer_offset_minutes: Some(120)
                })
            ),
            Some(expected - Duration::hours(2))
        );
        let impossible = Full::try_from(&[0, 0, 0, 0, 31, 2, 26][..])?;
        assert_eq!(
            source_instant(
                Source::Full(impossible),
                Some(TimeInterpretation::Utc { century: 2000 })
            ),
            None
        );
        let weekday_conflict = Full::try_from(&[0, 0, 18, 3, 0x25, 6, 26][..])?;
        assert_eq!(
            source_instant(
                Source::Full(weekday_conflict),
                Some(TimeInterpretation::Utc { century: 2000 })
            ),
            None
        );
        Ok(())
    }
}
