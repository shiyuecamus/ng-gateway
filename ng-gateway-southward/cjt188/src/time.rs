//! Explicit meter-local calendar projection; no default UTC source time.

use chrono::{FixedOffset, NaiveDate, TimeZone};
use ng_gateway_sdk::error::{DriverError, DriverResult};
use ng_proto_cjt188::value::Calendar;

/// Interpret original local calendar only under an explicitly configured fixed UTC offset.
pub(crate) fn project(
    calendar: Calendar,
    minutes: Option<i16>,
) -> DriverResult<chrono::DateTime<chrono::Utc>> {
    let minutes = minutes
        .ok_or_else(|| invalid("sourceUtcOffsetMinutes is required for calendar projection"))?;
    let offset = FixedOffset::east_opt(i32::from(minutes) * 60)
        .ok_or_else(|| invalid("invalid explicit source UTC offset"))?;
    let local = NaiveDate::from_ymd_opt(
        i32::from(calendar.year),
        u32::from(calendar.month),
        u32::from(calendar.day),
    )
    .and_then(|day| {
        day.and_hms_opt(
            u32::from(calendar.hour),
            u32::from(calendar.minute),
            u32::from(calendar.second),
        )
    })
    .ok_or_else(|| invalid("invalid original local calendar"))?;
    offset
        .from_local_datetime(&local)
        .single()
        .map(|date| date.with_timezone(&chrono::Utc))
        .ok_or_else(|| invalid("ambiguous original local calendar"))
}
fn invalid(reason: &str) -> DriverError {
    DriverError::ValidationError(format!("CJ/T188 source time: {reason}"))
}
