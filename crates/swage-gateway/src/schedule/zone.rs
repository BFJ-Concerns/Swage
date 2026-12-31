//! What the clock on the wall shows in a named time zone, and when it shows
//! it. A clock put forward passes over some times, and one put back shows
//! some of them twice, so a time of day is not always one moment.

use chrono::{DateTime, Datelike, Duration, NaiveDateTime, Timelike, Utc};
use cron::{Schedule as CronSchedule, TimeUnitSpec};
use jiff::tz::{AmbiguousOffset, Offset, TimeZone};
use swage_core::GatewayError;

/// A time zone by its IANA name, whose rules say when its clocks change.
#[derive(Debug, Clone)]
pub(crate) struct Zone {
    zone: TimeZone,
    name: String,
}

/// The moment, or moments, at which a zone's clock shows a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    Once(DateTime<Utc>),
    Twice(DateTime<Utc>, DateTime<Utc>),
    /// Never, the clock having been put forward past it at this moment.
    PassedOver(DateTime<Utc>),
}

impl Zone {
    pub(crate) fn utc() -> Self {
        Self {
            zone: TimeZone::UTC,
            name: "UTC".into(),
        }
    }

    pub(crate) fn named(name: &str) -> Result<Self, GatewayError> {
        let unknown = || {
            GatewayError::ValidationError(format!(
                "There is no time zone “{name}”. Use a name such as Europe/London or \
                 America/New_York."
            ))
        };
        let zone = TimeZone::get(name.trim()).map_err(|_| unknown())?;
        // As the zone itself is spelt, however it was typed.
        let name = zone.iana_name().ok_or_else(unknown)?.to_owned();
        Ok(Self { zone, name })
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// What the clock shows at `moment`.
    pub(crate) fn clock_at(&self, moment: DateTime<Utc>) -> NaiveDateTime {
        let offset = jiff::Timestamp::from_second(moment.timestamp())
            .map_or(Offset::UTC, |at| self.zone.to_offset(at));
        moment.naive_utc() + seconds(offset)
    }

    /// The moment a person means by a time of day: the first of two, and
    /// where the clocks go forward past it, as soon as they have.
    pub(crate) fn moment_of(&self, time: NaiveDateTime) -> Option<DateTime<Utc>> {
        self.shown(time).map(|shown| match shown {
            Shown::Once(at) | Shown::Twice(at, _) | Shown::PassedOver(at) => at,
        })
    }

    /// When the clock shows `time`. `None` for a time beyond any calendar the
    /// zone's rules reach.
    fn shown(&self, time: NaiveDateTime) -> Option<Shown> {
        let civil = jiff::civil::DateTime::new(
            i16::try_from(time.year()).ok()?,
            time.month() as i8,
            time.day() as i8,
            time.hour() as i8,
            time.minute() as i8,
            time.second() as i8,
            0,
        )
        .ok()?;
        let under = |offset: Offset| (time - seconds(offset)).and_utc();
        Some(match self.zone.to_ambiguous_timestamp(civil).offset() {
            AmbiguousOffset::Unambiguous { offset } => Shown::Once(under(offset)),
            AmbiguousOffset::Fold { before, after } => Shown::Twice(under(before), under(after)),
            AmbiguousOffset::Gap { after, .. } => {
                // Read by the clock as it will be, the time falls before the
                // clocks change, so the next change is the one that skips it.
                let earlier = jiff::Timestamp::from_second(under(after).timestamp()).ok()?;
                let change = self.zone.following(earlier).next()?.timestamp();
                Shown::PassedOver(DateTime::from_timestamp(change.as_second(), 0)?)
            }
        })
    }

    /// The next moment after `now` that `cron` names on this zone's clock.
    ///
    /// Each time it names comes about once, as [`Zone::moment_of`] has it. An
    /// expression that covers every hour of the day asks for a run each hour
    /// or oftener and not for a time of day, so it runs through both showings
    /// of an hour that comes twice, and has nothing to make up for one passed
    /// over.
    pub(crate) fn next_named_by(
        &self,
        cron: &CronSchedule,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        let every_hour = cron.hours().is_all();
        let clock = self.clock_at(now);
        // While an hour shows for the first time, times the clock has already
        // shown are still to come again.
        let from = match self.shown(clock)? {
            Shown::Twice(first, second) => clock - (second - first),
            Shown::Once(_) | Shown::PassedOver(_) => clock,
        };
        let mut soonest: Option<DateTime<Utc>> = None;
        // The expression is worked through on a clock that never changes, so
        // that no time it names goes missing before this zone is asked.
        for time in cron.after(&from.and_utc()) {
            let (first, again) = match self.shown(time.naive_utc())? {
                Shown::Once(at) => (at, None),
                Shown::Twice(first, second) => (first, every_hour.then_some(second)),
                Shown::PassedOver(_) if every_hour => continue,
                Shown::PassedOver(at) => (at, None),
            };
            soonest = [Some(first), again, soonest]
                .into_iter()
                .flatten()
                .filter(|at| *at > now)
                .min();
            if first > now {
                break;
            }
        }
        soonest
    }
}

fn seconds(offset: Offset) -> Duration {
    Duration::seconds(offset.seconds().into())
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    /// The next `count` runs of `cron` in `zone` after `from`.
    fn runs(zone: &str, cron: &str, from: &str, count: usize) -> Vec<DateTime<Utc>> {
        let zone = Zone::named(zone).unwrap();
        let cron = CronSchedule::from_str(cron).unwrap();
        std::iter::successors(zone.next_named_by(&cron, at(from)), |last| {
            zone.next_named_by(&cron, *last)
        })
        .take(count)
        .collect()
    }

    #[test]
    fn nine_in_the_morning_stays_nine_when_the_clocks_change() {
        // London puts its clocks forward on 28 March 2027 and back on 31 October.
        assert_eq!(
            runs("Europe/London", "0 0 9 * * *", "2027-03-27T00:00:00Z", 3),
            [
                at("2027-03-27T09:00:00Z"),
                at("2027-03-28T08:00:00Z"),
                at("2027-03-29T08:00:00Z"),
            ]
        );
        assert_eq!(
            runs("Europe/London", "0 0 9 * * *", "2027-10-30T00:00:00Z", 3),
            [
                at("2027-10-30T08:00:00Z"),
                at("2027-10-31T09:00:00Z"),
                at("2027-11-01T09:00:00Z"),
            ]
        );
        // The day of the week is the zone's too: Monday begins in Tokyo while
        // it is still Sunday in UTC.
        assert_eq!(
            runs("Asia/Tokyo", "0 0 8 * * Mon", "2027-01-01T00:00:00Z", 1),
            [at("2027-01-03T23:00:00Z")]
        );
    }

    #[test]
    fn a_time_the_clocks_pass_over_runs_as_they_go_forward() {
        // There is no half past one in London on 28 March: 00:59 GMT is
        // followed by 02:00 BST, which is 01:00 UTC.
        assert_eq!(
            runs("Europe/London", "0 30 1 * * *", "2027-03-27T12:00:00Z", 2),
            [at("2027-03-28T01:00:00Z"), at("2027-03-29T00:30:00Z")]
        );
        // Several lost together make up one run between them.
        assert_eq!(
            runs(
                "Europe/London",
                "0 0,20,40 1 * * *",
                "2027-03-27T12:00:00Z",
                2
            ),
            [at("2027-03-28T01:00:00Z"), at("2027-03-29T00:00:00Z")]
        );
    }

    #[test]
    fn a_time_that_comes_twice_runs_the_first_time() {
        // Half past one shows in London at 00:30 and again at 01:30 UTC.
        assert_eq!(
            runs("Europe/London", "0 30 1 * * *", "2027-10-30T12:00:00Z", 2),
            [at("2027-10-31T00:30:00Z"), at("2027-11-01T01:30:00Z")]
        );
        // Looked at between the two, it has had its run.
        assert_eq!(
            runs("Europe/London", "0 30 1 * * *", "2027-10-31T01:10:00Z", 1),
            [at("2027-11-01T01:30:00Z")]
        );
    }

    #[test]
    fn work_done_every_hour_goes_on_every_hour_as_the_clocks_change() {
        assert_eq!(
            runs("Europe/London", "0 30 * * * *", "2027-03-28T00:00:00Z", 3),
            [
                at("2027-03-28T00:30:00Z"),
                at("2027-03-28T01:30:00Z"),
                at("2027-03-28T02:30:00Z"),
            ]
        );
        assert_eq!(
            runs("Europe/London", "0 */30 * * * *", "2027-10-31T00:00:00Z", 5),
            [
                at("2027-10-31T00:30:00Z"),
                at("2027-10-31T01:00:00Z"),
                at("2027-10-31T01:30:00Z"),
                at("2027-10-31T02:00:00Z"),
                at("2027-10-31T02:30:00Z"),
            ]
        );
    }

    #[test]
    fn a_zone_is_known_by_its_name_alone() {
        assert_eq!(
            Zone::named("europe/london").unwrap().name(),
            "Europe/London"
        );
        assert_eq!(Zone::named("UTC").unwrap().name(), "UTC");
        for unknown in ["", "Mars/Olympus", "+01:00"] {
            assert!(Zone::named(unknown).is_err(), "{unknown}");
        }
    }
}
