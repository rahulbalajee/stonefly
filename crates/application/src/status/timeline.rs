//! Pure steps of the status reads: which endpoint explains a channel, and the reason behind
//! each cell of a timeline.

use jiff::Timestamp;
use stonefly_domain::probe::Status;

use crate::ports::{ChangeRow, EndpointStatusRow};

/// Rank for "worst of", as the channel's status takes it: down, then degraded, then up, then
/// unknown (which says nothing about the stream).
fn rank(status: Status) -> u8 {
    match status {
        Status::Down => 3,
        Status::Degraded => 2,
        Status::Up => 1,
        Status::Unknown => 0,
    }
}

fn slot(status: Status) -> usize {
    match status {
        Status::Up => 0,
        Status::Degraded => 1,
        Status::Down => 2,
        Status::Unknown => 3,
    }
}

/// The endpoint whose status the channel takes: the worst one, the first of equals in the
/// order given. `None` for a channel without endpoints.
pub fn worst_endpoint(endpoints: &[EndpointStatusRow]) -> Option<&EndpointStatusRow> {
    endpoints.iter().fold(
        None,
        |worst: Option<&EndpointStatusRow>, endpoint| match worst {
            Some(current) if rank(current.status) >= rank(endpoint.status) => Some(current),
            Some(_) | None => Some(endpoint),
        },
    )
}

/// The reason behind each cell of a timeline: the reason of the latest change into the cell's
/// status recorded before the cell ends, so a red minute says why the stream went red.
///
/// `cells` are `(end, status)` in time order; `changes` are oldest first. `seed` holds, per
/// status, the reason of the latest change into it before the first of `changes`; `None` when
/// the changes are not complete back to the start of the range (more than a read returns),
/// and then a cell whose status was entered before the oldest change listed has no reason
/// rather than a wrong one.
pub fn assign_reasons(
    cells: &[(Timestamp, Option<Status>)],
    changes: &[ChangeRow],
    seed: Option<&[(Status, String)]>,
) -> Vec<Option<String>> {
    let mut latest: [Option<&str>; 4] = [None; 4];
    for (status, reason) in seed.unwrap_or_default() {
        latest[slot(*status)] = Some(reason.as_str());
    }
    let mut next = 0;
    cells
        .iter()
        .map(|(end, status)| {
            while let Some(change) = changes.get(next).filter(|change| change.at < *end) {
                latest[slot(change.to)] = Some(change.reason.as_str());
                next += 1;
            }
            status.and_then(|status| latest[slot(status)].map(str::to_owned))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use jiff::SignedDuration;
    use stonefly_domain::monitoring::{ChannelId, EndpointId};
    use uuid::Uuid;

    use super::*;
    use crate::ports::ChangeSource;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::constant(1_800_000_000, 0) + SignedDuration::from_secs(seconds)
    }

    fn change(seconds: i64, from: Status, to: Status, reason: &str) -> ChangeRow {
        ChangeRow {
            id: Uuid::from_u128(u128::try_from(seconds).unwrap()),
            endpoint_id: EndpointId::from_uuid(Uuid::from_u128(1)),
            channel_id: ChannelId::from_uuid(Uuid::from_u128(2)),
            from,
            to,
            at: at(seconds),
            reason: reason.to_owned(),
            source: ChangeSource::Ingest,
            recorded_at: at(seconds),
        }
    }

    fn endpoint(n: u128, status: Status) -> EndpointStatusRow {
        EndpointStatusRow {
            id: EndpointId::from_uuid(Uuid::from_u128(n)),
            channel_id: ChannelId::from_uuid(Uuid::from_u128(2)),
            name: format!("cdn {n}"),
            enabled: true,
            status,
            since: None,
            reason: format!("reason {n}"),
            version: 1,
            last_observation_at: None,
            agent: None,
            unassigned_reason: None,
        }
    }

    #[test]
    fn the_worst_endpoint_explains_the_channel_and_the_first_wins_a_tie() {
        use Status::{Degraded, Down, Unknown, Up};
        assert_eq!(worst_endpoint(&[]), None);
        let list = [
            endpoint(1, Up),
            endpoint(2, Degraded),
            endpoint(3, Degraded),
        ];
        assert_eq!(worst_endpoint(&list).unwrap().name, "cdn 2");
        let list = [endpoint(1, Unknown), endpoint(2, Up)];
        assert_eq!(worst_endpoint(&list).unwrap().name, "cdn 2");
        let list = [endpoint(1, Unknown), endpoint(2, Unknown)];
        assert_eq!(worst_endpoint(&list).unwrap().name, "cdn 1");
        let list = [endpoint(1, Up), endpoint(2, Down)];
        assert_eq!(worst_endpoint(&list).unwrap().name, "cdn 2");
    }

    #[test]
    fn each_cell_takes_the_latest_reason_into_its_status_before_it_ends() {
        use Status::{Down, Unknown, Up};
        let changes = [
            change(10, Up, Down, "stalled"),
            change(70, Down, Up, "all checks pass"),
            change(130, Up, Down, "unreachable"),
        ];
        let seed = [(Up, "first read".to_owned())];
        let cells = [
            (at(0), Some(Up)),
            (at(60), Some(Down)),
            (at(120), Some(Down)),
            (at(180), Some(Down)),
            (at(240), None),
            (at(300), Some(Unknown)),
        ];
        let reasons = assign_reasons(&cells, &changes, Some(&seed));
        assert_eq!(
            reasons,
            [
                Some("first read".to_owned()),
                Some("stalled".to_owned()),
                // The minute [60, 120) was down for a while and then up: its worst is down,
                // entered for a stall.
                Some("stalled".to_owned()),
                Some("unreachable".to_owned()),
                None,
                // Never entered within what is known.
                None,
            ]
        );
    }

    #[test]
    fn without_a_seed_a_status_entered_before_the_oldest_change_has_no_reason() {
        use Status::{Down, Up};
        let changes = [change(100, Down, Up, "recovered")];
        let cells = [
            (at(60), Some(Down)),
            (at(120), Some(Up)),
            (at(180), Some(Down)),
        ];
        assert_eq!(
            assign_reasons(&cells, &changes, None),
            [None, Some("recovered".to_owned()), None]
        );
    }
}
