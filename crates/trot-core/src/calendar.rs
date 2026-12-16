//! Reporting dates use the installation's stored IANA time zone.
use jiff::{
    tz::{AmbiguousOffset, TimeZone},
    Span, Timestamp, ZonedDateTime,
};
use std::sync::{OnceLock, RwLock};

fn current_zone() -> &'static RwLock<TimeZone> {
    static ZONE: OnceLock<RwLock<TimeZone>> = OnceLock::new();
    ZONE.get_or_init(|| {
        let name = crate::config::load_settings().reporting_timezone;
        RwLock::new(TimeZone::get(&name).unwrap_or(TimeZone::UTC))
    })
}

pub fn zone() -> TimeZone {
    current_zone()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub fn set_zone(name: &str) -> bool {
    let Ok(tz) = TimeZone::get(name) else {
        return false;
    };
    *current_zone().write().unwrap_or_else(|e| e.into_inner()) = tz;
    true
}

pub(crate) fn local_time(ts: f64) -> Option<ZonedDateTime> {
    Some(
        Timestamp::from_second(ts as i64)
            .ok()?
            .to_zoned_datetime(zone()),
    )
}

pub fn date(ts: f64) -> String {
    date_in(ts, zone())
}

pub fn date_in(ts: f64, tz: TimeZone) -> String {
    Timestamp::from_second(ts as i64)
        .map(|t| t.to_zoned_datetime(tz).date().to_string())
        .unwrap_or_default()
}

pub fn hour(ts: f64) -> usize {
    local_time(ts).map(|d| d.hour() as usize).unwrap_or(0)
}

pub fn cutoff(date: &str, sod: i64) -> Option<f64> {
    cutoff_in(date, sod, zone())
}

/// A repeated wall time uses its first occurrence. For a skipped time,
/// take the transition itself, the first valid instant after the gap.
pub fn cutoff_in(date: &str, sod: i64, tz: TimeZone) -> Option<f64> {
    if !(0..=86400).contains(&sod) {
        return None;
    }
    let day = crate::db::parse_local_date(date)?;
    let dt = day
        .at(0, 0, 0, 0)
        .checked_add(Span::new().seconds(sod))
        .ok()?;
    let ambiguous = tz.to_ambiguous_timestamp(dt);
    let gap = matches!(ambiguous.offset(), AmbiguousOffset::Gap { .. });
    let ts = ambiguous.earlier().ok()?;
    let ts = if gap {
        tz.following(ts).next()?.timestamp()
    } else {
        ts
    };
    Some(ts.as_second() as f64)
}

pub fn next_midnight(ts: f64) -> Option<f64> {
    let tz = zone();
    let next = Timestamp::from_second(ts as i64)
        .ok()?
        .to_zoned_datetime(tz.clone())
        .date()
        .tomorrow()
        .ok()?;
    cutoff_in(&next.to_string(), 0, tz)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn berlin_noon_is_noon_across_dst() {
        let tz = TimeZone::get("Europe/Berlin").unwrap();
        for day in ["2026-03-29", "2026-10-25"] {
            let ts = cutoff_in(day, 43200, tz.clone()).unwrap();
            assert_eq!(
                Timestamp::from_second(ts as i64)
                    .unwrap()
                    .to_zoned_datetime(tz.clone())
                    .hour(),
                12
            );
        }
    }

    #[test]
    fn short_long_days_and_missing_time() {
        let tz = TimeZone::get("Europe/Berlin").unwrap();
        let at = |day, sod| cutoff_in(day, sod, tz.clone()).unwrap();
        let spring = "2026-03-29";
        let autumn = "2026-10-25";
        assert_eq!(at(spring, 86400) - at(spring, 0), 23. * 3600.);
        assert_eq!(at(autumn, 86400) - at(autumn, 0), 25. * 3600.);
        assert_eq!(at(spring, 9000), at(spring, 10800));
        assert_eq!(at(autumn, 9000) - at(autumn, 0), 9000.);
        assert!(cutoff_in("9999-12-31", 86400, tz).is_none());
    }
}
