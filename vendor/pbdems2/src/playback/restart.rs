//! Verification for independent full-packet replays.

use super::{
    CheckpointAdapter, ParserState, PlaybackSegment, PlaybackSession, PreparedPlayback,
    segment_replay_end_tick,
};
use crate::demo::{CommandFrame, command};
use crate::entity::{Entity, EntityContainer, SlotTouch, StringTableContainer};
use crate::error::Error;
use std::collections::{BTreeMap, HashSet};

pub(super) type Metadata = (StringTableContainer, f32);
type Result<T, A> = std::result::Result<T, <A as super::DemoAdapter>::Error>;

#[derive(Default)]
pub(super) struct Trace {
    commands: Vec<usize>,
    reads: Vec<Read>,
}

pub(super) struct Read {
    position: (usize, usize),
    interval: u32,
    baselines: Vec<(i32, Option<Box<[u8]>>)>,
}

impl Trace {
    fn command(&mut self, offset: usize) {
        if self.commands.last() != Some(&offset) {
            self.commands.push(offset);
        }
    }

    fn merge(traces: impl IntoIterator<Item = Self>) -> Self {
        let mut all = Self::default();
        for trace in traces {
            all.commands.extend(trace.commands);
            all.reads.extend(trace.reads);
        }
        all.commands.sort_unstable();
        all.commands.dedup();
        // Workers can observe the same entity message on their overlapping tick.
        all.reads
            .sort_unstable_by_key(|r| std::cmp::Reverse(r.position));
        all
    }
}

#[derive(Default)]
pub(super) struct SlotReads {
    first: Vec<Option<SlotTouch>>,
    unframed: bool,
}

impl SlotReads {
    pub(super) fn observe(&mut self, slot: i32, touch: SlotTouch, framed: bool) {
        self.unframed |= !framed;
        if self.unframed {
            return;
        }
        let slot = slot as usize;
        if self.first.len() <= slot {
            self.first.resize(slot + 1, None);
        }
        if self.first[slot].is_none() {
            self.first[slot] = Some(touch);
        }
    }

    fn carries(&self, dormant: &mut HashSet<i32>) -> bool {
        let mut safe = true;
        dormant.retain(
            |&slot| match self.first.get(slot as usize).copied().flatten() {
                Some(SlotTouch::Read) => {
                    safe = false;
                    true
                }
                Some(SlotTouch::Replaced) => false,
                _ => true,
            },
        );
        safe
    }
}

pub(super) enum Observer {
    Seeds {
        offsets: HashSet<usize>,
        seeds: BTreeMap<usize, Metadata>,
    },
    Audit {
        classes: Vec<i32>,
        dirty: bool,
        trace: Trace,
    },
    Verify {
        reads: Vec<Read>,
        valid: bool,
    },
    Slots {
        after: i32,
        reads: SlotReads,
    },
}

pub(super) struct CommandObservation<'a> {
    mode: &'a mut Observer,
    offset: usize,
    tick: i32,
    ordinal: usize,
}

impl Observer {
    pub(super) fn command(
        &mut self,
        frame: &CommandFrame<'_>,
        state: &ParserState,
    ) -> CommandObservation<'_> {
        let offset = frame.offset();
        if let Self::Seeds { offsets, seeds } = self
            && frame.header().cmd == command::FULL_PACKET
            && offsets.contains(&offset)
        {
            seeds.insert(
                offset,
                (state.string_tables().clone(), state.tick_interval()),
            );
        }
        CommandObservation {
            mode: self,
            offset,
            tick: frame.header().tick,
            ordinal: 0,
        }
    }
}

impl CommandObservation<'_> {
    pub(super) fn metadata_changed(&mut self) {
        if let Observer::Audit { dirty, trace, .. } = self.mode {
            *dirty = true;
            trace.command(self.offset);
        }
    }

    pub(super) fn skip_entities(&mut self, state: &ParserState) -> bool {
        match self.mode {
            Observer::Seeds { .. } => true,
            Observer::Verify { reads, valid } => {
                while reads
                    .last()
                    .is_some_and(|r| r.position == (self.offset, self.ordinal))
                {
                    let read = reads.pop().unwrap();
                    *valid &= read.interval == state.tick_interval().to_bits()
                        && read.baselines.iter().all(|(id, bytes)| {
                            state.string_tables().instance_baseline(*id) == bytes.as_deref()
                        });
                }
                self.ordinal += 1;
                true
            }
            _ => false,
        }
    }

    pub(super) fn entity_read(&mut self, state: &ParserState) -> Option<&mut SlotReads> {
        match self.mode {
            Observer::Audit {
                classes,
                dirty,
                trace,
            } => {
                if std::mem::take(dirty) {
                    trace.command(self.offset);
                    trace.reads.push(Read {
                        position: (self.offset, self.ordinal),
                        interval: state.tick_interval().to_bits(),
                        baselines: classes
                            .iter()
                            .map(|&id| {
                                (
                                    id,
                                    state.string_tables().instance_baseline(id).map(Box::from),
                                )
                            })
                            .collect(),
                    });
                }
                self.ordinal += 1;
                None
            }
            Observer::Slots { after, reads } if self.tick > *after => Some(reads),
            _ => None,
        }
    }
}

struct Boundary {
    tick: i32,
    entities: EntityContainer,
}

#[derive(Default)]
struct RestartChain {
    dormant: HashSet<i32>,
    // Skipped slots also select the serializer used for an unframed update.
    // Once a restart omits any slot, that map may differ from continuous replay.
    has_omissions: bool,
}

impl Boundary {
    fn at(state: &ParserState) -> Self {
        Self {
            tick: state.tick(),
            entities: state.entities().clone(),
        }
    }

    /// Compare every retained field bit, slot generation and visibility flag.
    /// Carry a missing dormant slot until a later create/delete proves its
    /// value dead; a delta before that replacement invalidates the restart.
    fn joins(&self, cold: &Self, reads: &SlotReads, chain: &mut RestartChain) -> bool {
        if self.tick != cold.tick {
            return false;
        }
        if !chain.has_omissions && self.entities.same_replay_entities(&cold.entities) {
            return true;
        }
        chain.has_omissions = true;
        if reads.unframed {
            return false;
        }
        // Equality of skipped-class maps is unnecessary for framed deltas. Compare
        // the retained entities directly, without cloning two additional containers.
        let mut matched = 0;
        for (slot, entity) in self.entities.iter() {
            match cold.entities.get(slot) {
                Some(other) if entity.same_replay_state(other) => matched += 1,
                None if !entity.active => {
                    chain.dormant.insert(slot);
                }
                _ => return false,
            }
        }
        matched == cold.entities.len() && reads.carries(&mut chain.dormant)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Proof {
    MetadataOnly,
    Exact,
    Active,
}

struct Part<T> {
    rows: T,
    first: Option<Boundary>,
    last: Option<Boundary>,
    observer: Option<Observer>,
}

/// Join independent jobs in input order to preserve serial row ordering.
fn map_ordered<I: Send, T: Send>(
    inputs: impl IntoIterator<Item = I>,
    work: impl Fn(I) -> T + Sync,
) -> Vec<T> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = inputs
            .into_iter()
            .map(|i| scope.spawn(|| work(i)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("segment worker panicked"))
            .collect()
    })
}

impl<A: CheckpointAdapter> PreparedPlayback<A> {
    /// Map a function over the keyframe plan and return results in stream order.
    /// A single segment runs on the calling thread.
    pub fn map_segments<T: Send>(
        &self,
        workers: usize,
        f: impl Fn(PlaybackSegment) -> T + Sync,
    ) -> Vec<T> {
        let plan = self.segment_plan(workers);
        if plan.len() == 1 {
            return vec![f(plan[0])];
        }
        map_ordered(plan, f)
    }
}

impl<A: CheckpointAdapter> PlaybackSession<'_, '_, A> {
    /// Capture string tables and the tick interval immediately before each requested
    /// full packet. Offsets are absolute positions in this recording. The scan
    /// skips entity payloads and stops at the last requested keyframe tick.
    pub fn keyframe_metadata(
        mut self,
        offsets: HashSet<usize>,
    ) -> Result<BTreeMap<usize, Metadata>, A> {
        if offsets.is_empty() {
            return Ok(BTreeMap::new());
        }
        let cuts = self.prepared.index().full_packets();
        let end = cuts
            .iter()
            .filter(|p| offsets.contains(&p.offset()))
            .map(|p| p.tick())
            .max();
        let count = offsets.len();
        let mut observer = Observer::Seeds {
            offsets,
            seeds: BTreeMap::new(),
        };
        if let Some(start) = self.prepared.index().stream_start() {
            // A rewind makes a tick unsuitable as a stopping point.
            let end = end.filter(|_| !self.prepared.index().tick_regression);
            self.parser.replay_cursor(
                &mut self.adapter,
                &mut self.state,
                start,
                end,
                None,
                Some(&mut observer),
                |_, _| Ok(()),
            )?;
        }
        let Observer::Seeds { seeds, .. } = observer else {
            unreachable!()
        };
        if seeds.len() != count {
            return Err(Error::Parse {
                context: "missing metadata for requested full packet".into(),
            }
            .into());
        }
        Ok(seeds)
    }

    /// Restore metadata for an absolute full-packet offset from this recording.
    /// Cache snapshots on the prepared playback so other projected sessions can reuse
    /// them. On a cache miss, capture the requested offset and the supplied prefetch
    /// offsets together using the prepared adapter's signon configuration.
    pub fn restore_cached_keyframe(
        &mut self,
        offset: usize,
        prefetch: impl IntoIterator<Item = usize>,
    ) -> Result<(), A> {
        let prepared = self.prepared;
        let mut cache = prepared
            .keyframes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !cache.contains_key(&offset) {
            let offsets = prefetch
                .into_iter()
                .chain([offset])
                .filter(|o| !cache.contains_key(o))
                .collect();
            cache.extend(prepared.session(self.parser)?.keyframe_metadata(offsets)?);
        }
        let (tables, interval) = cache[&offset].clone();
        drop(cache);
        self.restore_keyframe_metadata(tables, interval)?;
        Ok(())
    }

    fn verify_trace(&mut self, trace: Trace) -> Result<bool, A> {
        let mut observer = Observer::Verify {
            reads: trace.reads,
            valid: true,
        };
        self.inspect_with_observer(&trace.commands, Some(&mut observer))?;
        Ok(matches!(observer, Observer::Verify { reads, valid: true } if reads.is_empty()))
    }
}

impl<A: CheckpointAdapter> PlaybackSession<'_, '_, A>
where
    A::Checkpoint: Sync,
    A::Error: Send,
{
    /// Try cold segments and verify the projected decoder's baseline and clock reads.
    /// Both workers visit the boundary tick. The caller verifies entity and consumer
    /// continuity and decides whether to accept the speculative accumulators.
    pub fn try_audited_segments<T: Send>(
        self,
        workers: usize,
        classes: &HashSet<&str>,
        new: impl Fn() -> T + Sync,
        visit: impl Fn(&mut T, &ParserState, PlaybackSegment) + Sync,
    ) -> Result<Option<Vec<T>>, A> {
        let plan = self.prepared.segment_plan(workers);
        if plan.len() == 1 {
            let mut rows = new();
            self.run_to_end_filtered(classes, |s| visit(&mut rows, s, plan[0]))?;
            return Ok(Some(vec![rows]));
        }
        self.try_parts(&plan, classes, Proof::MetadataOnly, &new, &visit)
    }

    /// Collect tick snapshots of projected entities, auditing metadata and requiring
    /// exact entity state at every cut. Read the entity values at the completed tick.
    /// Transient entity change lists on the shared tick may differ across workers.
    /// Its additional cross-segment history must be validated by `continuous`.
    /// Callbacks can run speculatively and must keep their output in the accumulator.
    /// The adapter must apply entity and metadata messages independently of its own
    /// gameplay history. Sparse verification replays only commands that touched
    /// decoder metadata or consumed it.
    pub fn collect_entity_snapshots<T: Send>(
        self,
        workers: usize,
        classes: &HashSet<&str>,
        new: impl Fn() -> T + Sync,
        visit: impl Fn(&mut T, i32, &EntityContainer) + Sync,
        continuous: impl Fn(&[T]) -> bool,
    ) -> Result<Vec<T>, A> {
        self.collect_parts(
            workers,
            classes,
            Proof::Exact,
            new,
            |part, state| visit(part, state.tick(), state.entities()),
            continuous,
        )
    }

    /// Collect stateless rows of active entities in tick and slot order. Workers
    /// start with exact metadata. A missing dormant entity is safe only while
    /// no subsequent delta reads its old state. Failed speculation retries from signon.
    /// Both callbacks may run again and should only write to the supplied accumulator.
    pub fn collect_active_snapshots<T: Default + Send>(
        self,
        workers: usize,
        classes: &HashSet<&str>,
        selected: impl Fn(i32) -> bool + Sync,
        collect: impl Fn(&mut T, i32, &Entity) + Sync,
    ) -> Result<Vec<T>, A> {
        self.collect_parts(
            workers,
            classes,
            Proof::Active,
            T::default,
            |part, s| {
                if selected(s.tick()) {
                    for (_, e) in s.entities().iter() {
                        if e.active && classes.contains(e.class_name.as_ref()) {
                            collect(part, s.tick(), e);
                        }
                    }
                }
            },
            |_| true,
        )
    }

    fn collect_parts<T: Send>(
        self,
        workers: usize,
        classes: &HashSet<&str>,
        proof: Proof,
        new: impl Fn() -> T + Sync,
        visit: impl Fn(&mut T, &ParserState) + Sync,
        continuous: impl Fn(&[T]) -> bool,
    ) -> Result<Vec<T>, A> {
        let plan = self.prepared.segment_plan(workers);
        if plan.len() > 1
            && let Ok(Some(parts)) =
                self.try_parts(&plan, classes, proof, &new, &|r, s, _| visit(r, s))
            && continuous(&parts)
        {
            return Ok(parts);
        }
        let mut rows = new();
        self.run_to_end_filtered(classes, |s| visit(&mut rows, s))?;
        Ok(vec![rows])
    }

    fn try_parts<T: Send>(
        &self,
        plan: &[PlaybackSegment],
        classes: &HashSet<&str>,
        proof: Proof,
        new: &(impl Fn() -> T + Sync),
        visit: &(impl Fn(&mut T, &ParserState, PlaybackSegment) + Sync),
    ) -> Result<Option<Vec<T>>, A> {
        if self.prepared.index().has_schema_changes()
            || plan
                .windows(2)
                .any(|p| p[0].end_tick() >= p[1].end_tick() || p[0].end_tick() >= i32::MAX - 1)
        {
            return Ok(None);
        }
        let checkpoint = self.adapter.checkpoint();
        let (parser, prepared, state) = (self.parser, self.prepared, &self.state);
        let fresh = || PlaybackSession {
            parser,
            prepared,
            state: state.clone(),
            adapter: A::from_checkpoint(&checkpoint),
        };
        let mut seeds = if proof == Proof::Active {
            fresh().keyframe_metadata(plan.iter().filter_map(|s| s.start_offset()).collect())?
        } else {
            BTreeMap::new()
        };
        let ids: Vec<_> = classes
            .iter()
            .filter_map(|name| state.class_info().id_of(name))
            .collect();
        let inputs = plan.iter().enumerate().map(|(i, &s)| {
            let seed = s.start_offset().and_then(|o| seeds.remove(&o));
            (s, seed, i.checked_sub(1).map(|j| plan[j].end_tick()))
        });
        let parts = map_ordered(inputs, |(segment, seed, cut)| -> Result<_, A> {
            let mut session = fresh();
            if let Some((tables, interval)) = seed {
                session.restore_keyframe_metadata(tables, interval)?;
            }
            let mut observer = if proof == Proof::Active {
                cut.map(|after| Observer::Slots {
                    after,
                    reads: SlotReads::default(),
                })
            } else {
                Some(Observer::Audit {
                    classes: ids.clone(),
                    dirty: true,
                    trace: Trace::default(),
                })
            };
            let (mut first, mut last) = (None, None);
            let mut rows = new();
            let end = segment.end_tick();
            if let Some(start) = segment.start_offset().or(prepared.index().stream_start()) {
                parser.replay_cursor(
                    &mut session.adapter,
                    &mut session.state,
                    start,
                    segment_replay_end_tick(end.saturating_add(1)),
                    Some(classes),
                    observer.as_mut(),
                    |state, _| {
                        let overlap = end != i32::MAX && state.tick() == end;
                        if proof != Proof::MetadataOnly {
                            if overlap {
                                last = Some(Boundary::at(state));
                            } else if cut.is_some() && first.is_none() {
                                first = Some(Boundary::at(state));
                            }
                        }
                        if !overlap || proof == Proof::MetadataOnly {
                            visit(&mut rows, state, segment);
                        }
                        Ok(())
                    },
                )?;
            }
            Ok(Part {
                rows,
                first,
                last,
                observer,
            })
        })
        .into_iter()
        .collect::<Result<Vec<_>, A>>()?;
        let mut chain = RestartChain::default();
        if proof != Proof::MetadataOnly {
            for pair in parts.windows(2) {
                let (Some(warm), Some(cold)) = (&pair[0].last, &pair[1].first) else {
                    return Ok(None);
                };
                let valid = match &pair[1].observer {
                    Some(Observer::Slots { reads, .. }) => warm.joins(cold, reads, &mut chain),
                    _ => {
                        warm.tick == cold.tick && warm.entities.same_replay_entities(&cold.entities)
                    }
                };
                if !valid {
                    return Ok(None);
                }
            }
        }
        let mut traces = Vec::new();
        let rows = parts
            .into_iter()
            .map(|p| {
                if let Some(Observer::Audit { trace, .. }) = p.observer {
                    traces.push(trace);
                }
                p.rows
            })
            .collect();
        if !traces.is_empty() && !fresh().verify_trace(Trace::merge(traces))? {
            return Ok(None);
        }
        Ok(Some(rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::FieldValue;

    fn boundary(entity: Option<(bool, f32)>) -> Boundary {
        let mut entities = EntityContainer::new();
        if let Some((active, health)) = entity {
            let mut entity =
                Entity::from_fields(0, 3, 1, "CTest", active, Default::default()).unwrap();
            entity.fields.insert(1, FieldValue::F32(health));
            entities.insert(entity).unwrap();
        }
        Boundary { tick: 4, entities }
    }

    #[test]
    fn differing_active_field_bits_reject_the_restart() {
        assert!(!boundary(Some((true, 0.0))).joins(
            &boundary(Some((true, -0.0))),
            &SlotReads::default(),
            &mut RestartChain::default()
        ));
    }

    #[test]
    fn a_missing_active_slot_rejects_the_restart() {
        assert!(!boundary(Some((true, 1.0))).joins(
            &boundary(None),
            &SlotReads::default(),
            &mut RestartChain::default()
        ));
    }

    #[test]
    fn a_later_delta_can_read_a_slot_omitted_several_keyframes_ago() {
        let empty = boundary(None);
        let mut chain = RestartChain::default();
        assert!(boundary(Some((false, 1.0))).joins(&empty, &SlotReads::default(), &mut chain));
        let mut reads = SlotReads::default();
        reads.observe(0, SlotTouch::Read, true);
        reads.observe(0, SlotTouch::Replaced, true);
        assert!(!empty.joins(&empty, &reads, &mut chain));
    }

    #[test]
    fn replacing_a_dormant_slot_before_its_first_read_is_safe() {
        let mut reads = SlotReads::default();
        reads.observe(0, SlotTouch::Replaced, true);
        reads.observe(0, SlotTouch::Read, true);
        let mut chain = RestartChain::default();
        assert!(boundary(Some((false, 1.0))).joins(&boundary(None), &reads, &mut chain));
        assert!(chain.dormant.is_empty());
    }

    #[test]
    fn unframed_updates_require_complete_slot_history() {
        let mut reads = SlotReads::default();
        reads.observe(0, SlotTouch::Read, false);
        assert!(reads.unframed);
        let empty = boundary(None);
        let mut chain = RestartChain::default();
        assert!(empty.joins(&empty, &reads, &mut chain));
        assert!(boundary(Some((false, 1.0))).joins(&empty, &SlotReads::default(), &mut chain));
        assert!(!empty.joins(&empty, &reads, &mut chain));
    }
}
