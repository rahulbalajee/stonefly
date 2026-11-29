//! How many renditions of one ladder a session or a probe test reads.
//!
//! A ladder is input anyone can shape: an endpoint's URL, or any URL an operator tests, may
//! answer with a 5 MiB multivariant playlist (the fetcher's cap), which lists about 100,000
//! variants. Reading every one would turn one endpoint, or one click of the console's Test
//! button, into that many requests per round, each allowed a 5 MiB body: the agent becomes a
//! request amplifier and can run out of memory, blinding every stream it probes.
//!
//! Real ladders are far smaller. Apple's authoring guidance tops out near a dozen video
//! variants per codec; with two codecs, a few audio languages and a few subtitle tracks a
//! large live ladder lists about 30 playlists, and BLIVE's list 4 to 8. The default of 64 is
//! twice the largest seen and keeps a round of one session bounded; an operator with a larger
//! ladder raises it (`STONEFLY_AGENT_MAX_RENDITIONS`).
//!
//! Past the limit the session reads the first ones in ladder order (variants, then the
//! alternatives of `EXT-X-MEDIA`), and the ladder read it reports lists only those, with a
//! specification warning that says how many were left out. Not the whole list: the checks
//! never call an endpoint down while its ladder lists renditions nobody read (ADR 0012), so
//! the unread ones would hide a real outage; and a failed read for each would be up to
//! 100,000 observations a round. With the warning the endpoint reads degraded, never up, for
//! as long as its ladder is over the limit, and down when every rendition it reads fails.

use stonefly_domain::probe::SpecWarning;
use stonefly_infra_media::LadderView;

/// The default of `STONEFLY_AGENT_MAX_RENDITIONS`.
pub const DEFAULT_MAX_RENDITIONS: usize = 64;

/// The ladder as far as the agent reads it: its first `most` renditions, and a warning when it
/// listed more. A ladder within the limit comes back as it was.
pub(crate) fn within(mut view: LadderView, most: usize) -> LadderView {
    let most = most.max(1);
    let listed = view.renditions.len();
    if listed <= most {
        return view;
    }
    view.renditions.truncate(most);
    view.snapshot.renditions.truncate(most);
    view.snapshot.spec_warnings.push(SpecWarning {
        line: None,
        message: format!(
            "the ladder lists {listed} renditions, more than the {most} an agent reads: the \
             first {most} are probed and the other {} are not",
            listed - most
        ),
        code: Some(SpecWarning::LADDER_TRUNCATED.to_owned()),
    });
    metrics::counter!("stonefly_agent_ladders_over_limit_total").increment(1);
    view
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use stonefly_domain::probe::{LadderSnapshot, RenditionKey};
    use stonefly_infra_media::LadderEntry;

    use super::*;

    fn ladder(count: usize) -> LadderView {
        let renditions: Vec<LadderEntry> = (0..count)
            .map(|index| LadderEntry {
                key: RenditionKey::parse(&format!("v{index}.m3u8")).unwrap(),
                uri: format!("v{index}.m3u8"),
                variant: true,
                bandwidth: Some(1_000 * u64::try_from(index).unwrap()),
                resolution: None,
                codecs: None,
            })
            .collect();
        LadderView {
            snapshot: LadderSnapshot {
                renditions: renditions.iter().map(|entry| entry.key.clone()).collect(),
                spec_warnings: vec![SpecWarning {
                    line: Some(2),
                    message: "EXT-X-STREAM-INF has no BANDWIDTH".to_owned(),
                    code: Some("missing_attribute".to_owned()),
                }],
            },
            renditions,
            encryption: None,
        }
    }

    #[test]
    fn a_ladder_over_the_limit_keeps_its_first_renditions_and_says_so() {
        let capped = within(ladder(100), 64);
        assert_eq!(capped.renditions.len(), 64);
        assert_eq!(capped.renditions[63].uri, "v63.m3u8");
        // The two lists stay one: the checks count a listed key nobody reads as unprobed.
        let keys: Vec<&RenditionKey> = capped.renditions.iter().map(|entry| &entry.key).collect();
        assert_eq!(keys, capped.snapshot.renditions.iter().collect::<Vec<_>>());
        assert_eq!(capped.snapshot.spec_warnings.len(), 2);
        assert_eq!(
            capped.snapshot.spec_warnings[1].to_string(),
            "the ladder lists 100 renditions, more than the 64 an agent reads: the first 64 \
             are probed and the other 36 are not"
        );
        // Its code tells the server it is the agent's cap, which keeps the stream degraded,
        // not a breach of the specification.
        assert_eq!(
            capped.snapshot.spec_warnings[1].code.as_deref(),
            Some(SpecWarning::LADDER_TRUNCATED)
        );
        assert_eq!(SpecWarning::LADDER_TRUNCATED, "ladder_truncated");
    }

    #[test]
    fn a_ladder_within_the_limit_is_unchanged() {
        assert_eq!(within(ladder(64), 64), ladder(64));
        assert_eq!(within(ladder(3), 64), ladder(3));
        // A limit of zero (never configured so) still reads one.
        assert_eq!(within(ladder(3), 0).renditions.len(), 1);
    }
}
