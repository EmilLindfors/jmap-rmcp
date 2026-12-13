//! Date, time and duration handling for JSCalendar (RFC 8984) and JSContact (RFC 9553) values.
//!
//! JSCalendar stores a start as a local date-time plus an IANA time zone (or none, for floating
//! times) and a duration. Tool inputs are friendlier: a date for all-day events, a local time
//! with a zone, or an RFC 3339 time with an offset.

use chrono::{
    DateTime, Datelike, Duration, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc,
};
use chrono_tz::Tz;

/// A point in time as given in a tool input.
#[derive(Debug, Clone, PartialEq)]
pub enum When {
    /// A calendar date (all-day).
    Date(NaiveDate),
    /// A wall-clock time without zone.
    Local(NaiveDateTime),
    /// An absolute time (RFC 3339 with offset or Z).
    Absolute(DateTime<FixedOffset>),
}

/// Parses YYYY-MM-DD, YYYY-MM-DDTHH:MM[:SS] (also with a space) and RFC 3339.
pub fn parse_when(s: &str) -> Option<When> {
    let s = s.trim();
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(When::Date(d));
    }
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(When::Absolute(t));
    }
    let norm = s.replacen(' ', "T", 1);
    for f in [
        "%Y-%m-%dT%H:%M:%S%:z",
        "%Y-%m-%dT%H:%M%:z",
        "%Y-%m-%dT%H:%M%z",
    ] {
        if let Ok(t) = DateTime::parse_from_str(&norm, f) {
            return Some(When::Absolute(t));
        }
    }
    for f in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"] {
        if let Ok(t) = NaiveDateTime::parse_from_str(&norm, f) {
            return Some(When::Local(t));
        }
    }
    None
}

/// Validates an IANA time zone name.
pub fn tz(name: &str) -> anyhow::Result<Tz> {
    name.trim().parse::<Tz>().map_err(|_| {
        anyhow::anyhow!("unknown time zone {name:?}: use an IANA name such as Europe/Oslo")
    })
}

/// A resolved JSCalendar start.
#[derive(Debug, Clone, PartialEq)]
pub struct Start {
    pub local: NaiveDateTime,
    pub time_zone: Option<String>,
    pub all_day: bool,
}

impl Start {
    /// The JSCalendar LocalDateTime string.
    pub fn local_string(&self) -> String {
        local_string(&self.local)
    }

    /// The absolute instant, unless the time is floating.
    pub fn utc(&self) -> Option<DateTime<Utc>> {
        to_utc(&self.local, self.time_zone.as_deref())
    }
}

/// Resolves a start input: a date is all-day and floating; a local time takes `zone`; an
/// absolute time is shown in `zone`, or kept in UTC without one.
pub fn resolve(when: &When, zone: Option<&str>) -> anyhow::Result<Start> {
    let zone = zone.map(str::trim).filter(|z| !z.is_empty());
    if let Some(z) = zone {
        tz(z)?;
    }
    Ok(match when {
        When::Date(d) => Start {
            local: d.and_time(NaiveTime::MIN),
            time_zone: None,
            all_day: true,
        },
        When::Local(t) => Start {
            local: *t,
            time_zone: zone.map(str::to_owned),
            all_day: false,
        },
        When::Absolute(t) => match zone {
            Some(z) => Start {
                local: t.with_timezone(&tz(z)?).naive_local(),
                time_zone: Some(z.to_owned()),
                all_day: false,
            },
            None => Start {
                local: t.naive_utc(),
                time_zone: Some("Etc/UTC".into()),
                all_day: false,
            },
        },
    })
}

/// The instant of a local time in a zone (the earlier one when ambiguous, the shifted one in a gap).
pub fn to_utc(local: &NaiveDateTime, zone: Option<&str>) -> Option<DateTime<Utc>> {
    let z: Tz = zone?.parse().ok()?;
    z.from_local_datetime(local)
        .earliest()
        .or_else(|| {
            z.from_local_datetime(&(*local + Duration::hours(1)))
                .earliest()
        })
        .map(|t| t.with_timezone(&Utc))
}

pub fn local_string(t: &NaiveDateTime) -> String {
    t.format("%Y-%m-%dT%H:%M:%S").to_string()
}

/// A JSCalendar LocalDateTime, for display: minutes precision, date only for all-day events.
pub fn display_local(s: &str, all_day: bool) -> String {
    match NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
        Ok(t) if all_day => t.format("%Y-%m-%d").to_string(),
        Ok(t) if t.format("%S").to_string() == "00" => t.format("%Y-%m-%dT%H:%M").to_string(),
        _ => s.to_string(),
    }
}

/// A JSCalendar duration: whole days (nominal, they follow the calendar) and an exact remainder.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Dur {
    pub days: i64,
    pub seconds: i64,
}

/// Parses an ISO 8601 duration as JSCalendar uses them (P1D, PT1H30M, P1W, -PT15M).
pub fn parse_duration(s: &str) -> Option<Dur> {
    let s = s.trim();
    let (neg, s) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let s = s.strip_prefix('P').or_else(|| s.strip_prefix('p'))?;
    let (date, time) = match s.find(['T', 't']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let mut d = Dur::default();
    let mut any = false;
    let mut num = String::new();
    for c in date.chars() {
        match c {
            '0'..='9' => num.push(c),
            'W' | 'w' => {
                d.days += num.parse::<i64>().ok()? * 7;
                num.clear();
                any = true;
            }
            'D' | 'd' => {
                d.days += num.parse::<i64>().ok()?;
                num.clear();
                any = true;
            }
            _ => return None,
        }
    }
    if !num.is_empty() {
        return None;
    }
    if let Some(time) = time {
        if time.is_empty() {
            return None;
        }
        for c in time.chars() {
            match c {
                '0'..='9' => num.push(c),
                'H' | 'h' | 'M' | 'm' | 'S' | 's' => {
                    let n = num.parse::<i64>().ok()?;
                    num.clear();
                    d.seconds += n * match c.to_ascii_uppercase() {
                        'H' => 3600,
                        'M' => 60,
                        _ => 1,
                    };
                    any = true;
                }
                _ => return None,
            }
        }
        if !num.is_empty() {
            return None;
        }
    }
    if !any {
        return None;
    }
    if neg {
        d.days = -d.days;
        d.seconds = -d.seconds;
    }
    Some(d)
}

/// Formats a non-negative duration (P1D, PT1H30M, P1DT2H, PT0S).
pub fn format_duration(d: Dur) -> String {
    let mut out = String::from("P");
    if d.days != 0 {
        out.push_str(&format!("{}D", d.days));
    }
    let (h, m, s) = (d.seconds / 3600, d.seconds % 3600 / 60, d.seconds % 60);
    if d.seconds != 0 {
        out.push('T');
        if h != 0 {
            out.push_str(&format!("{h}H"));
        }
        if m != 0 {
            out.push_str(&format!("{m}M"));
        }
        if s != 0 {
            out.push_str(&format!("{s}S"));
        }
    }
    if out == "P" {
        out.push_str("T0S");
    }
    out
}

/// The duration between a start and an end in the same frame: whole days for all-day events,
/// exact time otherwise.
pub fn between(start: &Start, end: &Start) -> anyhow::Result<Dur> {
    if start.all_day {
        let days = (end.local.date() - start.local.date()).num_days();
        anyhow::ensure!(days >= 0, "the end is before the start");
        // An all-day end date is inclusive in everyday speech: 24th to 26th is three days.
        return Ok(Dur {
            days: days + 1,
            seconds: 0,
        });
    }
    let secs = match (start.utc(), end.utc()) {
        (Some(a), Some(b)) => (b - a).num_seconds(),
        _ => (end.local - start.local).num_seconds(),
    };
    anyhow::ensure!(secs >= 0, "the end is before the start");
    Ok(Dur {
        days: 0,
        seconds: secs,
    })
}

/// The local end of an event in `end_zone` (the start zone when none).
pub fn end_local(start: &Start, d: Dur, end_zone: Option<&str>) -> NaiveDateTime {
    let nominal = start.local + Duration::days(d.days);
    match (
        to_utc(&nominal, start.time_zone.as_deref()),
        end_zone.or(start.time_zone.as_deref()),
    ) {
        (Some(u), Some(z)) => match z.parse::<Tz>() {
            Ok(z) => (u + Duration::seconds(d.seconds))
                .with_timezone(&z)
                .naive_local(),
            Err(_) => nominal + Duration::seconds(d.seconds),
        },
        _ => nominal + Duration::seconds(d.seconds),
    }
}

/// A JSContact PartialDate from YYYY-MM-DD, --MM-DD or MM-DD.
pub fn parse_partial_date(s: &str) -> Option<serde_json::Value> {
    let s = s.trim();
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(
            serde_json::json!({"@type": "PartialDate", "year": d.year(), "month": d.month(), "day": d.day()}),
        );
    }
    let md = s.strip_prefix("--").unwrap_or(s);
    let (m, d) = md.split_once('-')?;
    let (m, d): (u32, u32) = (m.parse().ok()?, d.parse().ok()?);
    // Validate against a leap year so that 02-29 is accepted.
    NaiveDate::from_ymd_opt(2000, m, d)?;
    Some(serde_json::json!({"@type": "PartialDate", "month": m, "day": d}))
}

/// Formats a JSContact date (PartialDate or Timestamp) as YYYY-MM-DD or --MM-DD.
pub fn format_partial_date(v: &serde_json::Value) -> Option<String> {
    if let Some(utc) = v.get("utc").and_then(|u| u.as_str()) {
        return Some(utc.get(..10).unwrap_or(utc).to_string());
    }
    let m = v.get("month")?.as_u64()?;
    let d = v.get("day").and_then(|d| d.as_u64());
    Some(match (v.get("year").and_then(|y| y.as_u64()), d) {
        (Some(y), Some(d)) => format!("{y:04}-{m:02}-{d:02}"),
        (None, Some(d)) => format!("--{m:02}-{d:02}"),
        (Some(y), None) => format!("{y:04}-{m:02}"),
        (None, None) => format!("--{m:02}"),
    })
}

/// The next occurrence of a month and day on or after `today` (Feb 29 falls on Feb 28 otherwise).
pub fn next_anniversary(month: u32, day: u32, today: NaiveDate) -> Option<NaiveDate> {
    let on = |y: i32| {
        NaiveDate::from_ymd_opt(y, month, day)
            .or_else(|| NaiveDate::from_ymd_opt(y, month, day - 1))
    };
    let this = on(today.year())?;
    if this >= today {
        Some(this)
    } else {
        on(today.year() + 1)
    }
}

/// A UTCDateTime for JMAP query filters.
pub fn utc_string(t: &DateTime<Utc>) -> String {
    t.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// A query bound: a date means its midnight in `zone` (UTC without one).
pub fn bound(s: &str, zone: Option<&str>) -> anyhow::Result<DateTime<Utc>> {
    let w = parse_when(s)
        .ok_or_else(|| anyhow::anyhow!("invalid date {s:?}: use YYYY-MM-DD or YYYY-MM-DDTHH:MM"))?;
    let local = match w {
        When::Absolute(t) => return Ok(t.with_timezone(&Utc)),
        When::Date(d) => d.and_time(NaiveTime::MIN),
        When::Local(t) => t,
    };
    Ok(to_utc(&local, zone).unwrap_or_else(|| Utc.from_utc_datetime(&local)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whens() {
        assert_eq!(
            parse_when("2026-12-20"),
            Some(When::Date(NaiveDate::from_ymd_opt(2026, 12, 20).unwrap()))
        );
        assert!(matches!(
            parse_when("2026-12-20T08:15"),
            Some(When::Local(_))
        ));
        assert!(matches!(
            parse_when("2026-12-20 08:15:30"),
            Some(When::Local(_))
        ));
        assert!(matches!(
            parse_when("2026-12-20T08:15:00+01:00"),
            Some(When::Absolute(_))
        ));
        assert!(matches!(
            parse_when("2026-12-20T07:15:00Z"),
            Some(When::Absolute(_))
        ));
        assert!(matches!(
            parse_when("2026-12-20T08:15+0100"),
            Some(When::Absolute(_))
        ));
        assert_eq!(parse_when("tomorrow"), None);
    }

    #[test]
    fn resolving() {
        let s = resolve(
            &parse_when("2026-12-20T08:15").unwrap(),
            Some("Europe/Oslo"),
        )
        .unwrap();
        assert_eq!(s.local_string(), "2026-12-20T08:15:00");
        assert_eq!(utc_string(&s.utc().unwrap()), "2026-12-20T07:15:00Z");
        let s = resolve(
            &parse_when("2026-12-20T07:15:00Z").unwrap(),
            Some("Europe/Oslo"),
        )
        .unwrap();
        assert_eq!(s.local_string(), "2026-12-20T08:15:00");
        let s = resolve(&parse_when("2026-12-20T08:15:00+01:00").unwrap(), None).unwrap();
        assert_eq!(
            (s.local_string().as_str(), s.time_zone.as_deref()),
            ("2026-12-20T07:15:00", Some("Etc/UTC"))
        );
        let s = resolve(&parse_when("2026-12-24").unwrap(), Some("Europe/Oslo")).unwrap();
        assert!(s.all_day && s.time_zone.is_none());
        assert!(resolve(&parse_when("2026-12-20T08:15").unwrap(), Some("Mars/Base")).is_err());
    }

    #[test]
    fn durations() {
        assert_eq!(
            parse_duration("PT1H30M"),
            Some(Dur {
                days: 0,
                seconds: 5400
            })
        );
        assert_eq!(
            parse_duration("P1W"),
            Some(Dur {
                days: 7,
                seconds: 0
            })
        );
        assert_eq!(
            parse_duration("P1DT2H"),
            Some(Dur {
                days: 1,
                seconds: 7200
            })
        );
        assert_eq!(
            parse_duration("-PT15M"),
            Some(Dur {
                days: 0,
                seconds: -900
            })
        );
        for bad in ["P", "PT", "1H", "PT1X", "P1H"] {
            assert_eq!(parse_duration(bad), None, "{bad}");
        }
        assert_eq!(
            format_duration(Dur {
                days: 0,
                seconds: 5400
            }),
            "PT1H30M"
        );
        assert_eq!(
            format_duration(Dur {
                days: 1,
                seconds: 0
            }),
            "P1D"
        );
        assert_eq!(format_duration(Dur::default()), "PT0S");
    }

    #[test]
    fn flight_across_zones() {
        // Oslo 10:15 to London 11:55 local is 2 h 40 min.
        let start = resolve(
            &parse_when("2026-12-22T10:15").unwrap(),
            Some("Europe/Oslo"),
        )
        .unwrap();
        let end = resolve(
            &parse_when("2026-12-22T11:55").unwrap(),
            Some("Europe/London"),
        )
        .unwrap();
        let d = between(&start, &end).unwrap();
        assert_eq!(format_duration(d), "PT2H40M");
        assert_eq!(
            local_string(&end_local(&start, d, Some("Europe/London"))),
            "2026-12-22T11:55:00"
        );
        assert_eq!(
            local_string(&end_local(&start, d, None)),
            "2026-12-22T12:55:00"
        );
    }

    #[test]
    fn all_day_ranges() {
        let s = resolve(
            &When::Date(NaiveDate::from_ymd_opt(2026, 12, 24).unwrap()),
            None,
        )
        .unwrap();
        let e = resolve(
            &When::Date(NaiveDate::from_ymd_opt(2026, 12, 26).unwrap()),
            None,
        )
        .unwrap();
        assert_eq!(
            between(&s, &e).unwrap(),
            Dur {
                days: 3,
                seconds: 0
            }
        );
        assert!(between(&e, &s).is_err());
    }

    #[test]
    fn partial_dates() {
        let v = parse_partial_date("1990-05-03").unwrap();
        assert_eq!(format_partial_date(&v).unwrap(), "1990-05-03");
        let v = parse_partial_date("--02-29").unwrap();
        assert_eq!(format_partial_date(&v).unwrap(), "--02-29");
        assert_eq!(
            format_partial_date(&parse_partial_date("12-01").unwrap()).unwrap(),
            "--12-01"
        );
        assert!(parse_partial_date("13-01").is_none());
        assert!(parse_partial_date("1990-02-30").is_none());
        let today = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
        assert_eq!(
            next_anniversary(5, 3, today),
            NaiveDate::from_ymd_opt(2027, 5, 3)
        );
        assert_eq!(next_anniversary(12, 13, today), Some(today));
        assert_eq!(
            next_anniversary(2, 29, today),
            NaiveDate::from_ymd_opt(2027, 2, 28)
        );
    }

    #[test]
    fn bounds() {
        assert_eq!(
            utc_string(&bound("2026-12-20", Some("Europe/Oslo")).unwrap()),
            "2026-12-19T23:00:00Z"
        );
        assert_eq!(
            utc_string(&bound("2026-12-20", None).unwrap()),
            "2026-12-20T00:00:00Z"
        );
        assert!(bound("soon", None).is_err());
    }
}
