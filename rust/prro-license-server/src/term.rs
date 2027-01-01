//! Terms: the month rule, the replay of the log, and where a register stands. Each question has
//! its one function here; the check, the pages and the export ask it.

use chrono::{DateTime, Duration, Months, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;

/// A trial's length.
pub const TRIAL_DAYS: i64 = 14;
/// After the last paid day the licence goes on for this many days.
pub const GRACE_DAYS: i64 = 3;

/// The day `t` belongs to in the configured zone.
pub fn local_day(t: DateTime<Utc>, tz: Tz) -> NaiveDate {
    t.with_timezone(&tz).date_naive()
}

/// The last moment of a term paid until `paid_until`: the end of that day in the zone and the
/// days of grace after it (the midnight that ends the last of them).
pub fn term_end(paid_until: NaiveDate, tz: Tz) -> DateTime<Utc> {
    let next = paid_until + Duration::days(GRACE_DAYS + 1);
    let midnight = next.and_hms_opt(0, 0, 0).expect("midnight");
    // A zone whose clock change skips midnight: that day begins an hour later.
    tz.from_local_datetime(&midnight)
        .earliest()
        .or_else(|| {
            tz.from_local_datetime(&(midnight + Duration::hours(1)))
                .earliest()
        })
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_else(|| midnight.and_utc())
}

/// The month rule: a renewal by `months` made on `day`. Made on or before `paid_until` it goes
/// on from that date (no day is lost), otherwise from the day of the renewal; the same day of
/// the month, or the month's last day where there is none. `None` — no such date.
pub fn renew(paid_until: Option<NaiveDate>, day: NaiveDate, months: u32) -> Option<NaiveDate> {
    let from = match paid_until {
        Some(paid) if paid >= day => paid,
        _ => day,
    };
    from.checked_add_months(Months::new(months))
}

/// One row of `terms`, as the replay reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TermRow {
    pub day: NaiveDate,
    pub from: Option<NaiveDate>,
    pub to: NaiveDate,
    pub months: Option<u32>,
}

/// `paid_until` from the log alone. `Err` — the log contradicts itself at the row of that index:
/// it does not begin where the previous row ended, or its months do not give its date.
pub fn replay(rows: &[TermRow]) -> Result<Option<NaiveDate>, usize> {
    let mut paid = None;
    for (i, r) in rows.iter().enumerate() {
        let to = match r.months {
            Some(m) => renew(paid, r.day, m),
            None => Some(r.to),
        };
        if r.from != paid || to != Some(r.to) {
            return Err(i);
        }
        paid = to;
    }
    Ok(paid)
}

/// Where a production register stands at a moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// A term in force (the days of grace included), and its last moment.
    Term {
        ends: DateTime<Utc>,
    },
    /// The trial, begun and not over.
    Trial {
        started: DateTime<Utc>,
        ends: DateTime<Utc>,
    },
    Nothing,
}

pub fn trial_end(started: DateTime<Utc>) -> DateTime<Utc> {
    started + Duration::days(TRIAL_DAYS)
}

/// A term beats a trial unless the trial lasts longer.
pub fn standing(
    paid_until: Option<NaiveDate>,
    trial_started_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    tz: Tz,
) -> Standing {
    let term = paid_until
        .map(|d| term_end(d, tz))
        .filter(|ends| now <= *ends);
    let trial = trial_started_at
        .map(|s| (s, trial_end(s)))
        .filter(|(_, ends)| now <= *ends);
    match (term, trial) {
        (Some(term), Some((started, ends))) if ends > term => Standing::Trial { started, ends },
        (Some(ends), _) => Standing::Term { ends },
        (None, Some((started, ends))) => Standing::Trial { started, ends },
        (None, None) => Standing::Nothing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KYIV: Tz = chrono_tz::Europe::Kyiv;

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    fn t(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    /// L3, the rule's table.
    #[test]
    fn the_month_rule() {
        for (paid, day, months, want) in [
            // Before the end and on the last paid day: from the paid date.
            (Some("2027-03-20"), "2027-03-10", 1, "2027-04-20"),
            (Some("2027-03-20"), "2027-03-20", 1, "2027-04-20"),
            // A day late: from the day of the renewal.
            (Some("2027-03-20"), "2027-03-21", 1, "2027-04-21"),
            (None, "2027-03-10", 1, "2027-04-10"),
            (None, "2027-03-10", 12, "2028-03-10"),
            // The month's last day where there is no such day.
            (None, "2027-01-31", 1, "2027-02-28"),
            (None, "2028-01-31", 1, "2028-02-29"),
            (None, "2027-08-31", 1, "2027-09-30"),
            (None, "2027-12-31", 2, "2028-02-29"),
            // Two months at once are counted once, not month by month.
            (None, "2027-01-31", 2, "2027-03-31"),
        ] {
            assert_eq!(
                renew(paid.map(d), d(day), months),
                Some(d(want)),
                "{paid:?} renewed on {day} by {months}"
            );
        }
        assert_eq!(renew(None, NaiveDate::MAX, 1), None);
    }

    /// The grace: three whole days after the last paid one, by the zone's own midnights (winter,
    /// summer, and over the spring clock change).
    #[test]
    fn a_term_ends_three_days_after_its_last_day() {
        for (paid, want) in [
            ("2027-01-10", "2027-01-13T22:00:00Z"),
            ("2027-07-10", "2027-07-13T21:00:00Z"),
            ("2027-03-26", "2027-03-29T21:00:00Z"),
        ] {
            assert_eq!(term_end(d(paid), KYIV), t(want), "{paid}");
        }
    }

    #[test]
    fn a_log_replays_or_says_where_it_does_not() {
        let row = |day: &str, from: Option<&str>, to: &str, months| TermRow {
            day: d(day),
            from: from.map(d),
            to: d(to),
            months,
        };
        let good = vec![
            row("2027-01-31", None, "2027-02-28", Some(1)),
            row("2027-02-10", Some("2027-02-28"), "2027-03-28", Some(1)),
            row("2027-03-01", Some("2027-03-28"), "2027-03-05", None),
            row("2027-03-20", Some("2027-03-05"), "2027-04-20", Some(1)),
        ];
        assert_eq!(replay(&[]), Ok(None));
        assert_eq!(replay(&good), Ok(Some(d("2027-04-20"))));
        let mut gap = good.clone();
        gap.remove(1);
        assert_eq!(replay(&gap), Err(1), "a row is missing");
        let mut wrong = good;
        wrong[3].to = d("2027-04-28");
        assert_eq!(replay(&wrong), Err(3), "the months do not give the date");
    }

    #[test]
    fn a_term_beats_a_trial_unless_the_trial_lasts_longer() {
        let started = t("2027-03-01T10:00:00Z");
        let trial = Standing::Trial {
            started,
            ends: t("2027-03-15T10:00:00Z"),
        };
        let at = |paid: Option<&str>, now: &str| standing(paid.map(d), Some(started), t(now), KYIV);
        assert_eq!(at(None, "2027-03-15T10:00:00Z"), trial, "its last moment");
        assert_eq!(at(None, "2027-03-15T10:00:01Z"), Standing::Nothing);
        assert_eq!(at(Some("2027-03-05"), "2027-03-05T00:00:00Z"), trial);
        assert_eq!(
            at(Some("2027-04-05"), "2027-03-05T00:00:00Z"),
            Standing::Term {
                ends: term_end(d("2027-04-05"), KYIV)
            }
        );
        // The days of grace belong to the term.
        let ends = term_end(d("2027-04-05"), KYIV);
        let paid = Some(d("2027-04-05"));
        assert_eq!(standing(paid, None, ends, KYIV), Standing::Term { ends });
        assert_eq!(
            standing(paid, None, ends + Duration::seconds(1), KYIV),
            Standing::Nothing
        );
    }
}
