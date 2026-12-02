//! What waits to be sent: each endpoint's observations in the order they arrived, the endpoints
//! in the order of the oldest each has waiting, the newest held as they are and the rest
//! compressed.
//!
//! A batch takes each endpoint's from the front of its queue, the endpoints with the oldest
//! first, without scanning what it leaves; the age limit and the caps drop the oldest of all,
//! the front of the first endpoint.
//!
//! An observation that has waited [`seal_after`] has missed its batch (the control plane is
//! down, or ingestion has fallen behind), so it will wait longer still: it is sealed, its JSON
//! compressed with the others of its age into a block of about [`block_observations`]. What
//! batching, ageing, fencing and the caps read of it stays beside the block as it was ([`Meta`]:
//! when it arrived and in which order, its endpoint, generation and clock offset, its size in
//! observations and in bytes of JSON), so none of them opens a block, and the oldest are still
//! dropped first and a batch still cut as before. Taking a batch opens each block it takes from
//! once. A block's memory goes when the last of its observations leaves, delivered or dropped;
//! until then the caps count all of it. While the control plane takes everything as it comes,
//! nothing waits that long and nothing is compressed.
//!
//! Blocks are LZ4 (`lz4_flex`, pure Rust, built with its safe code only): measured on the
//! worst-case load with the codecs available in pure Rust and with zstd (C), it compresses this
//! JSON about 6 times at about 1.3 GB/s and opens it at about 6 GB/s, the fastest of them; held
//! so, 5 minutes of the worst case add 83 to 94 MiB of resident memory on glibc with the
//! sessions on 4 to 16 threads (ADR 0015, "The agent's upload buffer").
//!
//! [`seal_after`]: super::UploaderSettings::seal_after
//! [`block_observations`]: super::UploaderSettings::block_observations

use std::collections::hash_map::Entry as Slot;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::time::Duration;

use jiff::SignedDuration;
use stonefly_protocol::{Poll, Sample};
use tokio::time::Instant;
use uuid::Uuid;

use super::Entry;
use crate::sink::{Item, Observed};

/// What batching, ageing, fencing and the caps read of a held observation. Never compressed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Meta {
    pub(super) at: Instant,
    /// Arrival order: the parts of one observation (a round cut or halved) share it.
    pub(super) seq: u64,
    pub(super) count: usize,
    /// Its JSON, as batches are cut by it.
    pub(super) bytes: usize,
    pub(super) endpoint_id: Uuid,
    pub(super) generation: i64,
    pub(super) clock_offset: Option<SignedDuration>,
}

impl Meta {
    fn of(entry: &Entry) -> Self {
        Self {
            at: entry.at,
            seq: entry.seq,
            count: entry.count,
            bytes: entry.bytes,
            endpoint_id: entry.observed.endpoint_id,
            generation: entry.observed.generation,
            clock_offset: entry.observed.clock_offset,
        }
    }

    fn entry(self, item: Item) -> Entry {
        Entry {
            at: self.at,
            seq: self.seq,
            count: self.count,
            bytes: self.bytes,
            observed: Observed {
                endpoint_id: self.endpoint_id,
                generation: self.generation,
                item,
                clock_offset: self.clock_offset,
            },
        }
    }
}

/// One observation as the buffer holds it.
#[derive(Debug)]
struct Held {
    meta: Meta,
    payload: Payload,
    /// Put back at the front after a refusal (see [`Buffer::push_front`]): never sealed.
    put_back: bool,
}

impl Held {
    fn is_plain(&self) -> bool {
        matches!(self.payload, Payload::Plain(_))
    }

    /// Whether sealing takes it: plain, and never put back.
    fn sealable(&self) -> bool {
        self.is_plain() && !self.put_back
    }
}

#[derive(Debug)]
enum Payload {
    /// Boxed, so a sealed observation does not keep a plain one's room.
    Plain(Box<Item>),
    Sealed(Place),
}

/// Where a sealed observation's JSON is: its block, and its bytes in the block once opened.
#[derive(Debug, Clone, Copy)]
struct Place {
    block: u64,
    start: usize,
    len: usize,
    kind: Kind,
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    Poll,
    Sample,
}

#[derive(Debug)]
struct Block {
    /// The JSON of its observations one after another, compressed.
    sealed: Vec<u8>,
    /// The length of that JSON.
    json_len: usize,
    /// How many observations held still point into it.
    live: usize,
}

/// What the buffer holds.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Totals {
    pub(super) count: usize,
    /// The JSON of everything held, plain or sealed.
    pub(super) json: usize,
    /// The JSON of what is held plain.
    pub(super) plain: usize,
    /// The blocks holding the rest.
    pub(super) compressed: usize,
}

/// An observation that could not be read back from its block. The buffer wrote the block
/// itself, so this is a bug, never an expected outcome; the observation is dropped, counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Unreadable {
    pub(super) count: usize,
}

/// The blocks opened while one batch is taken, so each is opened once however many of its
/// observations the batch takes.
#[derive(Debug, Default)]
pub(super) struct Opened(HashMap<u64, Vec<u8>>);

#[derive(Debug, Default)]
pub(super) struct Buffer {
    queues: HashMap<Uuid, VecDeque<Held>>,
    /// Every endpoint with observations waiting, keyed by the arrival of its oldest.
    order: BTreeSet<(u64, Uuid)>,
    blocks: HashMap<u64, Block>,
    next_block: u64,
    /// Observations that arrived and are not sealed yet, oldest first: those that have left
    /// or been put back by the time they are reached are passed over.
    unsealed: VecDeque<(u64, Uuid)>,
    /// Old enough to be sealed, waiting for a block's worth.
    staged: Vec<(u64, Uuid)>,
    staged_count: usize,
    /// Where a block is written and compressed, kept from one block to the next: a block
    /// keeps only its compressed bytes, in an allocation of their size, and the allocator is
    /// not asked for and handed back a megabyte or two for every block.
    json: Vec<u8>,
    compressing: Vec<u8>,
    totals: Totals,
}

impl Buffer {
    pub(super) fn totals(&self) -> Totals {
        self.totals
    }

    /// Holds an observation that just arrived, after everything waiting.
    pub(super) fn push_back(&mut self, entry: Entry) {
        let held = self.hold(entry);
        let endpoint = held.meta.endpoint_id;
        self.unsealed.push_back((held.meta.seq, endpoint));
        let queue = self.queues.entry(endpoint).or_default();
        if queue.is_empty() {
            self.order.insert((held.meta.seq, endpoint));
        }
        queue.push_back(held);
    }

    /// Puts an entry taken from the front back there: older than all its endpoint holds. It
    /// stays plain until it leaves, sealed before it was taken or not: it is what a refused
    /// batch did not send first, and goes again soon in a new batch under a new id, so sealing
    /// it would compress what is read back moments later. What is put back is never more than
    /// one batch, which the bytes cap counts as plain.
    pub(super) fn push_front(&mut self, entry: Entry) {
        let held = Held {
            put_back: true,
            ..self.hold(entry)
        };
        let endpoint = held.meta.endpoint_id;
        let queue = self.queues.entry(endpoint).or_default();
        if let Some(front) = queue.front() {
            self.order.remove(&(front.meta.seq, endpoint));
        }
        self.order.insert((held.meta.seq, endpoint));
        queue.push_front(held);
    }

    pub(super) fn front(&self, endpoint: Uuid) -> Option<&Meta> {
        self.queues
            .get(&endpoint)
            .and_then(VecDeque::front)
            .map(|held| &held.meta)
    }

    /// The observation that arrived first of all those waiting.
    pub(super) fn oldest(&self) -> Option<&Meta> {
        let (_, endpoint) = self.order.first()?;
        self.front(*endpoint)
    }

    /// The endpoints with observations waiting, the one whose oldest arrived first first.
    pub(super) fn endpoints(&self) -> Vec<Uuid> {
        self.order.iter().map(|(_, endpoint)| *endpoint).collect()
    }

    /// Takes the front of `endpoint`'s queue, read back from its block when it was sealed.
    pub(super) fn take_front(
        &mut self,
        endpoint: Uuid,
        opened: &mut Opened,
    ) -> Option<Result<Entry, Unreadable>> {
        let Held { meta, payload, .. } = self.pop_front(endpoint)?;
        Some(match payload {
            Payload::Plain(item) => Ok(meta.entry(*item)),
            Payload::Sealed(place) => {
                let item = self.read(place, opened);
                self.let_go(place.block);
                item.map(|item| meta.entry(item))
                    .ok_or(Unreadable { count: meta.count })
            }
        })
    }

    /// Drops the oldest observation held; how many observations it was.
    pub(super) fn drop_oldest(&mut self) -> Option<usize> {
        let (_, endpoint) = *self.order.first()?;
        let held = self.pop_front(endpoint)?;
        Some(self.discard(&held))
    }

    /// Drops everything of `endpoint` of a generation up to `refused`; how many observations.
    pub(super) fn remove(&mut self, endpoint: Uuid, refused: i64) -> usize {
        let Some(queue) = self.queues.remove(&endpoint) else {
            return 0;
        };
        if let Some(front) = queue.front() {
            self.order.remove(&(front.meta.seq, endpoint));
        }
        let (gone, kept): (VecDeque<Held>, VecDeque<Held>) = queue
            .into_iter()
            .partition(|held| held.meta.generation <= refused);
        if let Some(front) = kept.front() {
            self.order.insert((front.meta.seq, endpoint));
            self.queues.insert(endpoint, kept);
        }
        gone.into_iter()
            .map(|held| {
                self.untally(&held);
                self.discard(&held)
            })
            .sum()
    }

    /// Seals what has waited `seal_after`, oldest first, a block of `block_observations` at a
    /// time; fewer wait for more to come of age.
    pub(super) fn seal_due(
        &mut self,
        now: Instant,
        seal_after: Duration,
        block_observations: usize,
    ) {
        while let Some(&(seq, endpoint)) = self.unsealed.front() {
            let found = find(&mut self.queues, endpoint, seq)
                .map(|held| (held.meta.at, held.meta.count, held.sealable()));
            if let Some((at, count, sealable)) = found {
                if now.saturating_duration_since(at) < seal_after {
                    return;
                }
                if sealable {
                    self.staged.push((seq, endpoint));
                    self.staged_count += count;
                }
            }
            self.unsealed.pop_front();
            if self.staged_count >= block_observations.max(1) {
                self.seal_staged();
            }
        }
    }

    /// Compresses what is staged into one block. An observation that has left or been put back
    /// meanwhile is passed over.
    fn seal_staged(&mut self) {
        let staged = std::mem::take(&mut self.staged);
        self.staged_count = 0;
        let block = self.next_block;
        self.json.clear();
        let mut places = Vec::with_capacity(staged.len());
        for (seq, endpoint) in staged {
            let Some(held) = find(&mut self.queues, endpoint, seq).filter(|held| held.sealable())
            else {
                continue;
            };
            let Payload::Plain(item) = &held.payload else {
                continue;
            };
            let start = self.json.len();
            // Writing to memory cannot fail, and the protocol's types always serialise; an
            // observation that did not would simply stay plain.
            let (written, kind) = match item.as_ref() {
                Item::Poll(poll) => (serde_json::to_writer(&mut self.json, poll), Kind::Poll),
                Item::Sample(sample) => {
                    (serde_json::to_writer(&mut self.json, sample), Kind::Sample)
                }
            };
            if written.is_err() {
                self.json.truncate(start);
                continue;
            }
            let len = self.json.len() - start;
            places.push((
                seq,
                endpoint,
                Place {
                    block,
                    start,
                    len,
                    kind,
                },
            ));
        }
        if places.is_empty() {
            return;
        }
        self.compressing
            .resize(lz4_flex::block::get_maximum_output_size(self.json.len()), 0);
        // The output has room for the worst case, so this cannot fail; if it did, everything
        // would stay plain.
        let Ok(written) = lz4_flex::block::compress_into(&self.json, &mut self.compressing) else {
            return;
        };
        let Some(sealed) = self.compressing.get(..written).map(<[u8]>::to_vec) else {
            return;
        };
        let mut live = 0;
        for (seq, endpoint, place) in places {
            if let Some(held) = find(&mut self.queues, endpoint, seq) {
                self.totals.plain = self.totals.plain.saturating_sub(held.meta.bytes);
                held.payload = Payload::Sealed(place);
                live += 1;
            }
        }
        self.totals.compressed = self.totals.compressed.saturating_add(sealed.len());
        self.blocks.insert(
            block,
            Block {
                sealed,
                json_len: self.json.len(),
                live,
            },
        );
        self.next_block += 1;
    }

    /// A sealed observation as it was, from its block opened once for the batch.
    fn read(&self, place: Place, opened: &mut Opened) -> Option<Item> {
        let json = match opened.0.entry(place.block) {
            Slot::Occupied(open) => open.into_mut(),
            Slot::Vacant(vacant) => {
                let block = self.blocks.get(&place.block)?;
                vacant.insert(lz4_flex::block::decompress(&block.sealed, block.json_len).ok()?)
            }
        };
        let json = json.get(place.start..place.start.checked_add(place.len)?)?;
        match place.kind {
            Kind::Poll => serde_json::from_slice::<Poll>(json).ok().map(Item::Poll),
            Kind::Sample => serde_json::from_slice::<Sample>(json)
                .ok()
                .map(Item::Sample),
        }
    }

    fn hold(&mut self, entry: Entry) -> Held {
        let held = Held {
            meta: Meta::of(&entry),
            payload: Payload::Plain(Box::new(entry.observed.item)),
            put_back: false,
        };
        self.totals.count = self.totals.count.saturating_add(held.meta.count);
        self.totals.json = self.totals.json.saturating_add(held.meta.bytes);
        self.totals.plain = self.totals.plain.saturating_add(held.meta.bytes);
        held
    }

    /// What leaves the queues no longer counts, but a sealed one's block until it is let go.
    fn untally(&mut self, held: &Held) {
        self.totals.count = self.totals.count.saturating_sub(held.meta.count);
        self.totals.json = self.totals.json.saturating_sub(held.meta.bytes);
        if held.is_plain() {
            self.totals.plain = self.totals.plain.saturating_sub(held.meta.bytes);
        }
    }

    /// Lets an observation that left go; how many observations it was.
    fn discard(&mut self, held: &Held) -> usize {
        if let Payload::Sealed(place) = held.payload {
            self.let_go(place.block);
        }
        held.meta.count
    }

    /// One observation fewer points into `block`: freed with the last.
    fn let_go(&mut self, block: u64) {
        let Slot::Occupied(mut entry) = self.blocks.entry(block) else {
            return;
        };
        entry.get_mut().live = entry.get().live.saturating_sub(1);
        if entry.get().live == 0 {
            let freed = entry.remove();
            self.totals.compressed = self.totals.compressed.saturating_sub(freed.sealed.len());
        }
    }

    /// Overwrites every block, so that none can be read back: what a bug in sealing would do.
    #[cfg(test)]
    pub(super) fn spoil_blocks(&mut self) {
        for block in self.blocks.values_mut() {
            block.sealed.fill(0xff);
        }
    }

    fn pop_front(&mut self, endpoint: Uuid) -> Option<Held> {
        let queue = self.queues.get_mut(&endpoint)?;
        let held = queue.pop_front()?;
        self.order.remove(&(held.meta.seq, endpoint));
        match queue.front() {
            Some(next) => {
                self.order.insert((next.meta.seq, endpoint));
            }
            None => {
                self.queues.remove(&endpoint);
            }
        }
        self.untally(&held);
        Some(held)
    }
}

/// The observation of `endpoint` that arrived `seq`-th, if it is still held. Each queue is in
/// arrival order.
fn find(queues: &mut HashMap<Uuid, VecDeque<Held>>, endpoint: Uuid, seq: u64) -> Option<&mut Held> {
    let queue = queues.get_mut(&endpoint)?;
    let index = queue
        .binary_search_by_key(&seq, |held| held.meta.seq)
        .ok()?;
    queue.get_mut(index)
}

#[cfg(test)]
pub(super) mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

    use serde_json::json;

    use super::*;

    const SEAL_AFTER: Duration = Duration::from_secs(10);

    /// A round of every shape a session reports, built from JSON so it follows the protocol's
    /// fields as they grow: a ladder read with a request record (headers, a redirect, an IPv6
    /// edge), a good read with gaps, timeline breaks and spec warnings, a failed one.
    fn round(n: u64) -> Item {
        Item::Poll(
            serde_json::from_value(json!({
                "ladder": {
                    "started_at": "2027-01-15T08:00:00.123456789Z",
                    "outcome": { "ok": {
                        "renditions": ["720p/index.m3u8", "audio/index.m3u8"],
                        "spec_warnings": [{ "line": 3, "message": "no CODECS" }]
                    } },
                    "request": {
                        "url": format!("https://cdn.example.com/live/{n}/master.m3u8?t=REDACTED"),
                        "status": 200, "server_ip": "2001:db8::17",
                        "time_to_first_byte": "PT0.023S", "elapsed": "PT0.031S", "bytes": 1100,
                        "headers": [{ "name": "age", "value": "1" },
                                    { "name": "x-cache", "value": "Hit from cloudfront" }],
                        "redirects": [{ "status": 302,
                                        "to": "https://edge.example.com/live/master.m3u8" }]
                    }
                },
                "renditions": [
                    {
                        "rendition": "720p/index.m3u8",
                        "started_at": "2027-01-15T08:00:00.2Z",
                        "elapsed": "PT0.0405S",
                        "outcome": { "ok": {
                            "target_duration": "PT2S", "newest_sequence": 1_000 + n,
                            "segment_count": 10, "newest_segment_duration": "PT2.002S",
                            "newest_segment_start": "2027-01-15T07:59:58Z",
                            "mean_segment_duration": "PT1.9995S", "cadence_spread": "PT0.004S",
                            "ended": false,
                            "gaps": { "newest_sequence": 990 + n, "count": 2 },
                            "timeline_breaks": [{ "sequence": 995 + n,
                                                  "timestamp_jump": "PT0.5S" },
                                                { "sequence": 996 + n }],
                            "timeline_breaks_known_from": 991 + n,
                            "spec_warnings": [{ "message": "EXTINF over the target" }]
                        } }
                    },
                    {
                        "rendition": "audio/index.m3u8",
                        "started_at": "2027-01-15T08:00:00.2Z",
                        "elapsed": "PT10S",
                        "outcome": { "failed": {
                            "kind": "http_status", "status": 503, "detail": "busy" } },
                        "request": { "url": "https://cdn.example.com/a.m3u8", "status": 503,
                                     "server_ip": "192.0.2.7", "elapsed": "PT10S" }
                    }
                ]
            }))
            .unwrap(),
        )
    }

    pub(in crate::uploader) fn sample(n: u64) -> Item {
        Item::Sample(
            serde_json::from_value(json!({
                "rendition": "720p/index.m3u8", "sequence": n,
                "started_at": "2027-01-15T08:00:01Z", "segment_duration": "PT2.002S",
                "outcome": if n.is_multiple_of(2) {
                    json!({ "downloaded": {
                        "time_to_first_byte": "PT0.04S", "total": "PT0.3S", "bytes": 500_000 } })
                } else {
                    json!({ "failed": { "kind": "timeout", "detail": "" } })
                }
            }))
            .unwrap(),
        )
    }

    fn entry(endpoint: u128, generation: i64, item: Item, at: Instant, seq: u64) -> Entry {
        Entry::new(
            Observed {
                endpoint_id: Uuid::from_u128(endpoint),
                generation,
                item,
                clock_offset: endpoint
                    .is_multiple_of(2)
                    .then(|| SignedDuration::from_millis(i64::try_from(seq).unwrap() - 7)),
            },
            at,
            seq,
        )
    }

    /// What an entry says, to compare one taken with the one put in.
    fn said(entry: &Entry) -> (Instant, u64, usize, usize, Observed) {
        (
            entry.at,
            entry.seq,
            entry.count,
            entry.bytes,
            entry.observed.clone(),
        )
    }

    fn take_all(buffer: &mut Buffer) -> Vec<Entry> {
        let mut opened = Opened::default();
        let mut taken = Vec::new();
        while let Some(oldest) = buffer.oldest().copied() {
            taken.push(
                buffer
                    .take_front(oldest.endpoint_id, &mut opened)
                    .unwrap()
                    .unwrap(),
            );
        }
        taken
    }

    #[tokio::test(start_paused = true)]
    async fn sealed_observations_read_back_as_they_were() {
        let start = Instant::now();
        let mut buffer = Buffer::default();
        let mut made = Vec::new();
        for seq in 0..12 {
            let item = if seq % 3 == 0 {
                sample(seq)
            } else {
                round(seq)
            };
            let entry = entry(
                u128::from(seq % 4),
                1 + i64::from(seq % 2 == 0),
                item,
                start,
                seq,
            );
            made.push(said(&entry));
            buffer.push_back(entry);
        }
        let json: usize = made.iter().map(|said| said.3).sum();
        assert_eq!(
            buffer.totals(),
            Totals {
                count: made.iter().map(|said| said.2).sum(),
                json,
                plain: json,
                compressed: 0
            }
        );
        buffer.seal_due(start + SEAL_AFTER, SEAL_AFTER, 4);
        let totals = buffer.totals();
        assert_eq!((totals.json, totals.plain), (json, 0), "all of it sealed");
        assert!(
            totals.compressed > 0 && totals.compressed < json / 2,
            "{totals:?}"
        );
        assert!(buffer.blocks.len() >= 2, "a block of about 4 at a time");
        let taken: Vec<_> = take_all(&mut buffer).iter().map(said).collect();
        made.sort_by_key(|said| said.1);
        assert_eq!(taken, made);
        assert_eq!(buffer.totals(), Totals::default());
        assert!(buffer.blocks.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn only_what_has_waited_long_enough_is_sealed_a_block_at_a_time() {
        let start = Instant::now();
        let mut buffer = Buffer::default();
        let mut sizes = Vec::new();
        for seq in 0..10 {
            let entry = entry(1, 1, sample(seq), start + Duration::from_secs(seq), seq);
            sizes.push(entry.bytes);
            buffer.push_back(entry);
        }
        let plain_from = |first: usize| sizes[first..].iter().sum::<usize>();
        // Six have waited 10 s at 15 s: two blocks of three.
        buffer.seal_due(start + Duration::from_secs(15), SEAL_AFTER, 3);
        assert_eq!(buffer.blocks.len(), 2);
        assert_eq!(buffer.totals().plain, plain_from(6));
        // A seventh comes of age: it waits for a block's worth.
        buffer.seal_due(start + Duration::from_secs(16), SEAL_AFTER, 3);
        assert_eq!(buffer.blocks.len(), 2);
        assert_eq!(buffer.totals().plain, plain_from(6));
        buffer.seal_due(start + Duration::from_secs(18), SEAL_AFTER, 3);
        assert_eq!(buffer.blocks.len(), 3);
        assert_eq!(buffer.totals().plain, plain_from(9));
        // Still in arrival order.
        let sequences: Vec<u64> = take_all(&mut buffer).iter().map(|e| e.seq).collect();
        assert_eq!(sequences, (0..10).collect::<Vec<_>>());
    }

    #[tokio::test(start_paused = true)]
    async fn a_block_is_freed_with_the_last_observation_that_leaves_it() {
        let start = Instant::now();
        let mut buffer = Buffer::default();
        for (seq, endpoint) in [(0, 1), (1, 2), (2, 3)] {
            buffer.push_back(entry(endpoint, 1, round(seq), start, seq));
        }
        // Three rounds of three observations: one block of nine.
        buffer.seal_due(start + SEAL_AFTER, SEAL_AFTER, 9);
        let sealed = buffer.totals().compressed;
        assert_eq!(buffer.blocks.len(), 1);
        assert!(sealed > 0);
        // Taken for a batch, dropped as the oldest, fenced: the block goes with the last.
        let mut opened = Opened::default();
        let taken = buffer.take_front(Uuid::from_u128(1), &mut opened).unwrap();
        assert_eq!(taken.unwrap().seq, 0);
        assert_eq!(buffer.totals().compressed, sealed);
        assert_eq!(buffer.drop_oldest(), Some(3));
        assert_eq!(buffer.totals().compressed, sealed);
        assert_eq!(buffer.remove(Uuid::from_u128(3), 1), 3);
        assert_eq!(buffer.totals(), Totals::default());
        assert!(buffer.blocks.is_empty());
        assert_eq!(opened.0.len(), 1, "opened once");
    }

    /// The arrival order of what is held plain and of what is held sealed.
    fn forms(buffer: &Buffer) -> (Vec<u64>, Vec<u64>) {
        let (mut plain, mut sealed) = (Vec::new(), Vec::new());
        for held in buffer.queues.values().flatten() {
            if held.is_plain() {
                plain.push(held.meta.seq);
            } else {
                sealed.push(held.meta.seq);
            }
        }
        plain.sort_unstable();
        sealed.sort_unstable();
        (plain, sealed)
    }

    #[tokio::test(start_paused = true)]
    async fn what_left_before_its_block_was_sealed_is_passed_over() {
        let start = Instant::now();
        let mut buffer = Buffer::default();
        let mut sizes = Vec::new();
        for seq in 0..5 {
            let at = start + Duration::from_secs(if seq < 3 { 0 } else { 5 });
            let entry = entry(u128::from(seq), 1, sample(seq), at, seq);
            sizes.push(entry.bytes);
            buffer.push_back(entry);
        }
        let mut opened = Opened::default();
        // Delivered before it was old enough to be sealed.
        let taken = buffer.take_front(Uuid::from_u128(0), &mut opened).unwrap();
        assert_eq!(taken.unwrap().seq, 0);
        buffer.seal_due(start + SEAL_AFTER, SEAL_AFTER, 3);
        assert!(buffer.blocks.is_empty(), "two wait for a third");
        // Dropped as the oldest (one observation) while it waited for its block.
        assert_eq!(buffer.drop_oldest(), Some(1));
        buffer.seal_due(start + Duration::from_secs(15), SEAL_AFTER, 3);
        assert_eq!(buffer.blocks.len(), 1);
        assert_eq!(buffer.blocks.values().next().unwrap().live, 2);
        assert_eq!(forms(&buffer), (vec![4], vec![2, 3]));
        assert_eq!(buffer.totals().plain, sizes[4]);
        let sequences: Vec<u64> = take_all(&mut buffer).iter().map(|e| e.seq).collect();
        assert_eq!(sequences, [2, 3, 4]);
        assert_eq!(buffer.totals(), Totals::default());
        assert!(buffer.blocks.is_empty(), "freed with the last it holds");
    }

    /// What a refused batch puts back goes in the next batch: it stays plain until it leaves,
    /// whether its turn to be sealed had come, was waiting for a block's worth, or was over.
    #[tokio::test(start_paused = true)]
    async fn what_is_put_back_after_a_refusal_stays_plain() {
        let start = Instant::now();
        let mut buffer = Buffer::default();
        let mut sizes = Vec::new();
        for seq in 0..5 {
            let at = start + Duration::from_secs(if seq < 4 { 0 } else { 5 });
            // A round of three observations, so a block of two would differ if it took it.
            let item = if seq == 1 { round(seq) } else { sample(seq) };
            let entry = entry(u128::from(seq), 1, item, at, seq);
            sizes.push(entry.bytes);
            buffer.push_back(entry);
        }
        let mut opened = Opened::default();
        let mut put_back = |buffer: &mut Buffer, endpoint: u128| {
            let taken = buffer.take_front(Uuid::from_u128(endpoint), &mut opened);
            buffer.push_front(taken.unwrap().unwrap());
        };
        // Before its turn to be sealed.
        put_back(&mut buffer, 1);
        buffer.seal_due(start + SEAL_AFTER, SEAL_AFTER, 2);
        assert_eq!(forms(&buffer), (vec![1, 3, 4], vec![0, 2]));
        // While it waited for a block's worth.
        put_back(&mut buffer, 3);
        buffer.seal_due(start + Duration::from_secs(15), SEAL_AFTER, 2);
        // After it was sealed: read back, and held plain.
        put_back(&mut buffer, 0);
        assert_eq!(forms(&buffer), (vec![0, 1, 3], vec![2, 4]));
        assert_eq!(buffer.totals().plain, sizes[0] + sizes[1] + sizes[3]);
        assert_eq!(buffer.blocks.len(), 2);
        assert!(buffer.blocks.values().all(|block| block.live == 1));
        let sequences: Vec<u64> = take_all(&mut buffer).iter().map(|e| e.seq).collect();
        assert_eq!(sequences, [0, 1, 2, 3, 4]);
        assert_eq!(buffer.totals(), Totals::default());
        assert!(buffer.blocks.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn fencing_drops_only_the_generations_refused() {
        let start = Instant::now();
        let mut buffer = Buffer::default();
        for (seq, generation) in [(0, 1), (1, 1), (2, 2), (3, 3)] {
            buffer.push_back(entry(1, generation, sample(seq), start, seq));
        }
        buffer.push_back(entry(2, 1, sample(4), start, 4));
        buffer.seal_due(start + SEAL_AFTER, SEAL_AFTER, 2);
        assert_eq!(buffer.remove(Uuid::from_u128(1), 2), 3);
        assert_eq!(buffer.totals().count, 2);
        let left: Vec<(u64, i64)> = take_all(&mut buffer)
            .iter()
            .map(|e| (e.seq, e.observed.generation))
            .collect();
        assert_eq!(left, [(3, 3), (4, 1)]);
        assert!(buffer.blocks.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_block_that_cannot_be_read_back_loses_only_its_observations_counted() {
        let start = Instant::now();
        let mut buffer = Buffer::default();
        buffer.push_back(entry(1, 1, round(0), start, 0));
        buffer.seal_due(start + SEAL_AFTER, SEAL_AFTER, 1);
        buffer.push_back(entry(1, 1, sample(1), start + SEAL_AFTER, 1));
        buffer.spoil_blocks();
        let mut opened = Opened::default();
        let lost = buffer.take_front(Uuid::from_u128(1), &mut opened).unwrap();
        assert_eq!(lost.unwrap_err(), Unreadable { count: 3 });
        assert!(buffer.blocks.is_empty());
        let next = buffer.take_front(Uuid::from_u128(1), &mut opened).unwrap();
        assert_eq!(next.unwrap().seq, 1);
        assert_eq!(buffer.totals(), Totals::default());
    }
}
