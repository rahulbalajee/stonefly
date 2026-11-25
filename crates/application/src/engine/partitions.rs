//! Which partitions each time-partitioned table should have (ADR 0015): a partition per day
//! (per month for the hourly rollup), created a few days ahead, dropped whole once its newest
//! row is past retention.

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ToSpan};

use crate::ports::{PartitionActions, PartitionPlanner, PartitionSpec};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Granularity {
    Day,
    Month,
}

/// How one table is partitioned and kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TablePolicy {
    pub table: &'static str,
    pub granularity: Granularity,
    /// A partition is dropped once its whole range is older than this.
    pub keep: SignedDuration,
    /// Partitions exist this far into the future, so a row never arrives before its partition
    /// even if the engine is down for a while.
    pub ahead: SignedDuration,
    /// And this far into the past, for late rows and rollups recomputing recent buckets after
    /// a fresh start.
    pub behind: SignedDuration,
}

/// Every partitioned table's policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionPlan {
    pub tables: Vec<TablePolicy>,
}

impl Default for RetentionPlan {
    /// Raw observations 48 hours, minute rollups 90 days, hour rollups 24 months (plan 4.4);
    /// three days ahead, two days behind (the raw retention, which bounds what a rollup can
    /// recompute).
    fn default() -> Self {
        let ahead = SignedDuration::from_hours(72);
        let behind = SignedDuration::from_hours(48);
        let day = |table, keep| TablePolicy {
            table,
            granularity: Granularity::Day,
            keep,
            ahead,
            behind,
        };
        Self {
            tables: vec![
                day("probe_polls", SignedDuration::from_hours(48)),
                day("segment_samples", SignedDuration::from_hours(48)),
                day("endpoint_minute", SignedDuration::from_hours(90 * 24)),
                TablePolicy {
                    table: "endpoint_hour",
                    granularity: Granularity::Month,
                    keep: SignedDuration::from_hours(730 * 24),
                    ahead,
                    behind,
                },
            ],
        }
    }
}

impl RetentionPlan {
    /// The planner for maintenance at `now`.
    pub fn at(&self, now: Timestamp) -> RetentionAt<'_> {
        RetentionAt { plan: self, now }
    }
}

/// A [`RetentionPlan`] at one moment.
#[derive(Debug, Clone, Copy)]
pub struct RetentionAt<'a> {
    plan: &'a RetentionPlan,
    now: Timestamp,
}

impl PartitionPlanner for RetentionAt<'_> {
    fn tables(&self) -> Vec<&'static str> {
        self.plan.tables.iter().map(|policy| policy.table).collect()
    }

    fn actions(&self, table: &'static str, existing: &[String]) -> PartitionActions {
        let Some(policy) = self.plan.tables.iter().find(|policy| policy.table == table) else {
            return PartitionActions::default();
        };
        actions(policy, self.now, existing)
    }
}

fn actions(policy: &TablePolicy, now: Timestamp, existing: &[String]) -> PartitionActions {
    let cutoff = now.checked_sub(policy.keep).unwrap_or(now);
    let first = now.checked_sub(policy.behind).unwrap_or(now);
    let last = now.checked_add(policy.ahead).unwrap_or(now);
    let mut create = Vec::new();
    let mut start = floor(policy.granularity, first);
    while let Some(end) = next(policy.granularity, start) {
        let (Some(from), Some(to)) = (midnight(start), midnight(end)) else {
            break;
        };
        if from > last {
            break;
        }
        let name = name(policy, start);
        // Nothing to create for a range already past retention: it would be dropped at once.
        if to > cutoff && !existing.contains(&name) {
            create.push(PartitionSpec {
                table: policy.table,
                name,
                from,
                to,
            });
        }
        start = end;
    }
    let drop = existing
        .iter()
        .filter(|name| {
            parse(policy, name)
                .and_then(|start| next(policy.granularity, start))
                .and_then(midnight)
                .is_some_and(|end| end <= cutoff)
        })
        .cloned()
        .collect();
    PartitionActions { create, drop }
}

/// `probe_polls_p20261124` for a day, `endpoint_hour_p202611` for a month.
fn name(policy: &TablePolicy, start: Date) -> String {
    match policy.granularity {
        Granularity::Day => format!("{}_p{}", policy.table, start.strftime("%Y%m%d")),
        Granularity::Month => format!("{}_p{}", policy.table, start.strftime("%Y%m")),
    }
}

/// The start of the partition a name of this table stands for; `None` for any other name, so
/// maintenance never touches a table it did not create.
fn parse(policy: &TablePolicy, name: &str) -> Option<Date> {
    let suffix = name.strip_prefix(policy.table)?.strip_prefix("_p")?;
    if !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match policy.granularity {
        Granularity::Day if suffix.len() == 8 => Date::strptime("%Y%m%d", suffix).ok(),
        Granularity::Month if suffix.len() == 6 => {
            Date::strptime("%Y%m%d", format!("{suffix}01")).ok()
        }
        Granularity::Day | Granularity::Month => None,
    }
}

fn floor(granularity: Granularity, at: Timestamp) -> Date {
    let date = at.to_zoned_datetime(TimeZone::UTC).date();
    match granularity {
        Granularity::Day => date,
        Granularity::Month => date.first_of_month(),
    }
}

fn next(granularity: Granularity, start: Date) -> Option<Date> {
    match granularity {
        Granularity::Day => start.checked_add(1.day()).ok(),
        Granularity::Month => start.checked_add(1.month()).ok(),
    }
}

fn midnight(date: Date) -> Option<Timestamp> {
    date.to_zoned_datetime(TimeZone::UTC)
        .ok()
        .map(|zoned| zoned.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(raw: &str) -> Timestamp {
        raw.parse().unwrap()
    }

    fn names(actions: &PartitionActions) -> Vec<&str> {
        actions
            .create
            .iter()
            .map(|spec| spec.name.as_str())
            .collect()
    }

    fn policy(table: &'static str) -> TablePolicy {
        RetentionPlan::default()
            .tables
            .into_iter()
            .find(|policy| policy.table == table)
            .unwrap()
    }

    #[test]
    fn days_are_created_from_two_behind_to_three_ahead() {
        let actions = actions(&policy("probe_polls"), at("2026-11-24T10:00:00Z"), &[]);
        assert_eq!(
            names(&actions),
            [
                "probe_polls_p20261122",
                "probe_polls_p20261123",
                "probe_polls_p20261124",
                "probe_polls_p20261125",
                "probe_polls_p20261126",
                "probe_polls_p20261127",
            ]
        );
        let first = &actions.create[0];
        assert_eq!(first.from, at("2026-11-22T00:00:00Z"));
        assert_eq!(first.to, at("2026-11-23T00:00:00Z"));
        assert!(actions.drop.is_empty());
    }

    #[test]
    fn existing_partitions_are_kept_and_expired_ones_dropped() {
        let existing = [
            "probe_polls_p20261120".to_owned(),
            "probe_polls_p20261121".to_owned(),
            "probe_polls_p20261122".to_owned(),
            "probe_polls_p20261123".to_owned(),
            "probe_polls_old_manual".to_owned(),
            "probe_polls_p2026112".to_owned(),
        ];
        // Retention is 48 hours. At 10:00 on the 24th the 22nd ended 34 hours ago, inside it;
        // the 21st ended 58 hours ago and the 20th 82, past it. Names that are not this table's
        // partitions are left alone.
        let actions = actions(
            &policy("probe_polls"),
            at("2026-11-24T10:00:00Z"),
            &existing,
        );
        assert_eq!(
            actions.drop,
            ["probe_polls_p20261120", "probe_polls_p20261121"]
        );
        assert_eq!(
            names(&actions),
            [
                "probe_polls_p20261124",
                "probe_polls_p20261125",
                "probe_polls_p20261126",
                "probe_polls_p20261127",
            ]
        );
    }

    #[test]
    fn a_day_is_dropped_exactly_when_its_end_is_past_retention() {
        let existing = ["probe_polls_p20261121".to_owned()];
        let keep = |now| {
            actions(&policy("probe_polls"), at(now), &existing)
                .drop
                .is_empty()
        };
        assert!(keep("2026-11-23T23:59:59Z"));
        assert!(!keep("2026-11-24T00:00:00Z"));
    }

    #[test]
    fn months_cover_the_hourly_rollup_and_roll_over_ahead_of_time() {
        let mid = actions(&policy("endpoint_hour"), at("2026-11-15T00:00:00Z"), &[]);
        assert_eq!(names(&mid), ["endpoint_hour_p202611"]);
        let end = actions(&policy("endpoint_hour"), at("2026-11-29T12:00:00Z"), &[]);
        assert_eq!(
            names(&end),
            ["endpoint_hour_p202611", "endpoint_hour_p202612"]
        );
        assert_eq!(end.create[1].from, at("2026-12-01T00:00:00Z"));
        assert_eq!(end.create[1].to, at("2027-01-01T00:00:00Z"));
        let old = [
            "endpoint_hour_p202411".to_owned(),
            "endpoint_hour_p202410".to_owned(),
        ];
        let later = actions(&policy("endpoint_hour"), at("2026-11-15T00:00:00Z"), &old);
        assert_eq!(later.drop, ["endpoint_hour_p202410"]);
    }

    #[test]
    fn the_planner_answers_per_table_and_ignores_unknown_ones() {
        let plan = RetentionPlan::default();
        let planner = plan.at(at("2026-11-24T10:00:00Z"));
        assert_eq!(
            planner.tables(),
            [
                "probe_polls",
                "segment_samples",
                "endpoint_minute",
                "endpoint_hour"
            ]
        );
        assert_eq!(planner.actions("endpoint_minute", &[]).create.len(), 6);
        assert_eq!(planner.actions("nope", &[]), PartitionActions::default());
    }
}
