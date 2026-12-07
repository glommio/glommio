//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! The wheel itself.

use super::{
    mask::SlotMask,
    policy::{validate, CoarseQuery, Overflow, Policy, Rounding},
    slab::{Key, Slab, SlotIndex},
};
use crate::time::{Clock, MonotonicInstant};
use alloc::{boxed::Box, collections::BTreeMap, vec, vec::Vec};
use core::{cell::Cell, marker::PhantomData, mem, time::Duration};

/// The largest buffer an emptied slot keeps for its next entries.
///
/// Reusing a slot's buffer saves an allocation and a free each time the slot
/// fills and empties. Past this size a buffer is released instead, so that one
/// burst does not pin its peak in every slot it passed through for the life of
/// the wheel.
const RETAINED_SLOT_CAPACITY: usize = 256;

/// Where an entry currently sits, so that cancelling it goes straight there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Position<I> {
    Slot {
        level: usize,
        slot: usize,
        index: usize,
    },
    Expired {
        index: usize,
    },
    Overflow {
        key: I,
        index: usize,
    },
    /// Constructed but not yet given a place. Exists so "nowhere yet" is a
    /// value rather than an index that happens to be out of bounds.
    Unplaced,
}

#[derive(Debug)]
struct Entry<T, I> {
    expires_at: I,
    payload: T,
    at: Position<I>,
}

#[derive(Debug)]
struct Level<I: Copy> {
    slots: Box<[Vec<SlotIndex>]>,
    mask: SlotMask,
    /// `log2` of how many ticks one slot spans, so dividing by it is a shift.
    shift: u32,
    /// `slots - 1`, so taking a slot number is a mask.
    wrap: usize,
    /// Earliest deadline per slot, under `CoarseQuery::ExactMinimum` or for
    /// the finest level, which is read before every sleep. `None` means
    /// unknown rather than empty: an entry earlier than the one being recorded
    /// may already be present, and claiming otherwise hides it.
    earliest: Option<Box<[Cell<Option<I>>]>>,
}

/// A hierarchical timing wheel with stable handles.
///
/// Entries live in a slab and the slots hold indices into it, so cascading
/// moves four-byte indices rather than whole entries, and a handle stays valid
/// for an entry's entire life however many times it moves between slots.
#[derive(Debug)]
pub struct TimingWheel<T, P: Policy, I: MonotonicInstant> {
    current_tick: u64,
    start: I,
    /// The instant last handed to [`TimingWheel::advance_to`].
    ///
    /// `start + current_tick` is only accurate to a whole tick, and a bound
    /// can legitimately fall between that and the caller's real time. Sleeping
    /// on such an answer wakes immediately and asks the same question again, so
    /// the wheel keeps what it was actually told.
    advanced_to: I,
    slab: Slab<Entry<T, I>>,
    expired: Vec<SlotIndex>,
    /// Cached earliest deadline among entries sitting in `expired`.
    ///
    /// `None` means unknown (or empty), matching [`Level::earliest`]: removing
    /// the entry that supplied the cached minimum invalidates it so the next
    /// [`TimingWheel::next_expiry`] rescans and re-populates the cache lazily.
    earliest_expired: Cell<Option<I>>,
    levels: Vec<Level<I>>,
    overflow: BTreeMap<I, Vec<SlotIndex>>,
    /// Ticks in one full revolution of the coarsest level, which is everything
    /// the wheel can address.
    reach: u64,
    policy: PhantomData<P>,
}

#[cfg(feature = "std")]
impl<T, P: Policy> TimingWheel<T, P, std::time::Instant> {
    /// Builds a wheel whose time starts now using [`std::time::Instant::now`].
    pub fn new() -> Self {
        Self::starting_at(std::time::Instant::now())
    }
}

#[cfg(feature = "std")]
impl<T, P: Policy> Default for TimingWheel<T, P, std::time::Instant> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, P: Policy, I: MonotonicInstant> TimingWheel<T, P, I> {
    /// Builds a wheel whose time starts at `clock.now()`.
    pub fn new_with_clock<C: Clock<Instant = I>>(clock: &C) -> Self {
        Self::starting_at(clock.now())
    }

    /// Builds a wheel whose time starts at `start`.
    ///
    /// The wheel never reads the clock: `advance_to` is told what time it is.
    /// That is what makes it testable without waiting, and it means a caller
    /// with its own clock can drive it.
    pub fn starting_at(start: I) -> Self {
        validate::<P>();
        let levels: Vec<Level<I>> = P::SLOTS
            .iter()
            .zip(P::RESOLUTION)
            .enumerate()
            .map(|(level, (&slots, &resolution))| Level {
                slots: vec![Vec::new(); slots].into_boxed_slice(),
                mask: SlotMask::new(slots),
                shift: resolution.trailing_zeros(),
                wrap: slots - 1,
                earliest: (level == 0 || P::COARSE_QUERY == CoarseQuery::ExactMinimum)
                    .then(|| vec![Cell::new(None); slots].into_boxed_slice()),
            })
            .collect();

        let reach = P::RESOLUTION[P::RESOLUTION.len() - 1] * P::SLOTS[P::SLOTS.len() - 1] as u64;

        Self {
            current_tick: 0,
            start,
            advanced_to: start,
            slab: Slab::new(),
            expired: Vec::new(),
            earliest_expired: Cell::new(None),
            levels,
            overflow: BTreeMap::new(),
            reach,
            policy: PhantomData,
        }
    }

    /// How many entries the wheel is holding, expired or not.
    pub fn len(&self) -> usize {
        self.slab.len()
    }

    /// Whether the wheel holds nothing at all.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The wheel's own idea of the current time, to the tick.
    ///
    /// Quantised, so it is at or before [`TimingWheel::last_advanced`]. The
    /// wheel never reads a clock; both of these come from what
    /// [`TimingWheel::advance_to`] was told. If the instant type cannot
    /// represent the whole-millisecond offset from `start` (for example, a
    /// coarse hardware counter that returns `None` from `checked_add` for
    /// non-multiple offsets), this falls back to [`TimingWheel::last_advanced`].
    pub fn current_time(&self) -> I {
        self.start
            .checked_add(Duration::from_millis(self.current_tick))
            .unwrap_or(self.advanced_to)
    }

    /// The instant last handed to [`TimingWheel::advance_to`].
    pub fn last_advanced(&self) -> I {
        self.advanced_to
    }

    /// Whether a handle still names a live entry.
    pub fn contains(&self, key: Key) -> bool {
        self.slab.get(key).is_some()
    }

    /// The payload behind a handle, without withdrawing it.
    pub fn get(&self, key: Key) -> Option<&T> {
        self.slab.get(key).map(|entry| &entry.payload)
    }

    /// The payload behind a handle, mutably.
    ///
    /// The deadline is deliberately not reachable this way: the wheel filed
    /// the entry by it, so changing it would leave the entry in the wrong
    /// slot. Withdraw and re-register to move a deadline.
    pub fn get_mut(&mut self, key: Key) -> Option<&mut T> {
        self.slab.get_mut(key).map(|entry| &mut entry.payload)
    }

    /// When an entry is due, if it is still held.
    pub fn deadline(&self, key: Key) -> Option<I> {
        self.slab.get(key).map(|entry| entry.expires_at)
    }

    /// Registers an entry, returning a handle valid until it expires or is
    /// withdrawn.
    ///
    /// # Panics
    ///
    /// Only under [`Overflow::Reject`], and only for a deadline past the
    /// wheel's reach. The default policy parks such a deadline instead and
    /// this cannot fail, which is why it does not return an `Option`: a caller
    /// who has not opted into refusal should not have to unwrap one forever.
    /// Use [`TimingWheel::try_insert`] where refusal is possible.
    pub fn insert(&mut self, expires_at: I, payload: T) -> Key {
        self.try_insert(expires_at, payload).expect(
            "a deadline beyond the wheel's reach was refused; \
             Overflow::Reject is in force, so use try_insert",
        )
    }

    /// Registers an entry, or refuses it.
    ///
    /// `None` only when the deadline is beyond the wheel's reach and the
    /// policy is [`Overflow::Reject`].
    pub fn try_insert(&mut self, expires_at: I, payload: T) -> Option<Key> {
        let deadline = self.tick_for(expires_at);
        if P::OVERFLOW == Overflow::Reject
            && deadline.is_some_and(|tick| tick.saturating_sub(self.current_tick) >= self.reach)
        {
            return None;
        }
        let key = self.slab.insert(Entry {
            expires_at,
            payload,
            at: Position::Unplaced,
        });
        self.place_at(key, deadline);
        Some(key)
    }

    /// Withdraws an entry, handing back its payload.
    ///
    /// Forgets the slot's or pending-expired list's cached minimum only when
    /// this entry supplied it.
    pub fn remove(&mut self, key: Key) -> Option<T> {
        let entry = self.slab.get(key)?;
        let at = entry.at;
        let expires_at = entry.expires_at;
        match at {
            Position::Slot { level, slot, .. } => {
                if let Some(cell) = self.earliest_cell(level, slot) {
                    if cell.get() == Some(expires_at) {
                        cell.set(None);
                    }
                }
            }
            Position::Expired { .. } => {
                if self.earliest_expired.get() == Some(expires_at) {
                    self.earliest_expired.set(None);
                }
            }
            Position::Overflow { .. } | Position::Unplaced => {}
        }
        self.unlink(at, key.slot());
        self.slab.remove(key).map(|entry| entry.payload)
    }

    fn earliest_cell(&self, level: usize, slot: usize) -> Option<&Cell<Option<I>>> {
        self.levels[level].earliest.as_ref().map(|e| &e[slot])
    }

    /// The tick a deadline is stored at, under the configured rounding.
    ///
    /// A wheel's resolution is one tick, so a deadline of 1.7 ticks has to be
    /// kept at a whole one. Which way it goes decides whether an entry can
    /// expire before the caller asked for it, which is why it is a policy and
    /// not a detail.
    fn tick_for(&self, expires_at: I) -> Option<u64> {
        let elapsed = expires_at.checked_duration_since(self.start)?;
        let nanos = elapsed.as_nanos();
        const PER_TICK: u128 = 1_000_000;
        let ticks = match P::ROUNDING {
            Rounding::Up => nanos.div_ceil(PER_TICK),
            Rounding::Down => nanos / PER_TICK,
            Rounding::Nearest => (nanos + PER_TICK / 2) / PER_TICK,
        };
        Some(ticks.min(u64::MAX as u128) as u64)
    }

    /// Puts an already-stored entry wherever its deadline says it belongs, and
    /// records where that was.
    fn place(&mut self, key: Key) {
        let expires_at = self
            .slab
            .get(key)
            .expect("caller just stored this entry")
            .expires_at;
        let deadline = self.tick_for(expires_at);
        self.place_at(key, deadline);
    }

    /// Places an entry whose tick the caller has already worked out, in the
    /// finest level whose reach still covers it.
    ///
    /// A slot's cached minimum is only ever tightened here. An unknown one
    /// stays unknown, since an earlier entry may already be in the slot,
    /// unless the slot is empty, when the new entry is its minimum.
    fn place_at(&mut self, key: Key, deadline: Option<u64>) {
        let expires_at = self
            .slab
            .get(key)
            .expect("caller just stored this entry")
            .expires_at;

        let Some(deadline) = deadline else {
            return self.push_expired(key, expires_at);
        };
        if deadline <= self.current_tick {
            return self.push_expired(key, expires_at);
        }

        let remaining = deadline - self.current_tick;
        let slot_index = key.slot();

        if remaining >= self.reach {
            let bucket = self.overflow.entry(expires_at).or_default();
            bucket.push(slot_index);
            let at = Position::Overflow {
                key: expires_at,
                index: bucket.len() - 1,
            };
            return self.record(key, at);
        }

        let level = self
            .levels
            .iter()
            .position(|l| remaining < (1u64 << l.shift) * (l.wrap as u64 + 1))
            .unwrap_or(self.levels.len() - 1);
        let slot = ((deadline >> self.levels[level].shift) as usize) & self.levels[level].wrap;

        let was_empty = self.levels[level].slots[slot].is_empty();
        if let Some(cell) = self.earliest_cell(level, slot) {
            match cell.get() {
                Some(current) => cell.set(Some(current.min(expires_at))),
                None if was_empty => cell.set(Some(expires_at)),
                None => {}
            }
        }

        let bucket = &mut self.levels[level].slots[slot];
        bucket.push(slot_index);
        let index = bucket.len() - 1;
        self.levels[level].mask.set(slot);
        self.record(key, Position::Slot { level, slot, index });
    }

    /// Records an entry in `self.expired`, tightening `earliest_expired` when
    /// known (or initialising it when `self.expired` was empty). An unknown
    /// cache on a non-empty list stays unknown so a later entry cannot mask an
    /// earlier pending one.
    fn push_expired(&mut self, key: Key, expires_at: I) {
        let was_empty = self.expired.is_empty();
        match self.earliest_expired.get() {
            Some(current) => self.earliest_expired.set(Some(current.min(expires_at))),
            None if was_empty => self.earliest_expired.set(Some(expires_at)),
            None => {}
        }
        self.expired.push(key.slot());
        let at = Position::Expired {
            index: self.expired.len() - 1,
        };
        self.record(key, at);
    }

    fn record(&mut self, key: Key, at: Position<I>) {
        if let Some(entry) = self.slab.get_mut(key) {
            entry.at = at;
        }
    }

    /// Detaches an entry from wherever it sits, correcting the recorded
    /// position of whatever `swap_remove` moves into the hole it leaves.
    ///
    /// A slot left empty also forgets its cached minimum, so the next
    /// insertion does not tighten against a deadline that is no longer there.
    ///
    /// `expect` is the entry being detached. Nothing verifies a recorded
    /// position as it is written, and a wrong one does not merely miss: the
    /// slab mints a removal handle from whatever index it finds, so a stale
    /// position detaches whichever entry occupies that place now. So every
    /// branch checks it, in release builds as well: a cancel pays one
    /// comparison, and the alternative is cancelling another caller's timer.
    fn unlink(&mut self, at: Position<I>, expect: SlotIndex) {
        let (moved, corrected) = match at {
            Position::Unplaced => return,
            Position::Slot { level, slot, index } => {
                let bucket = &mut self.levels[level].slots[slot];
                if index >= bucket.len() {
                    return;
                }
                assert_eq!(bucket.get(index).copied(), Some(expect));
                bucket.swap_remove(index);
                let moved = bucket.get(index).copied();
                if bucket.is_empty() {
                    self.levels[level].mask.clear(slot);
                    if let Some(cell) = self.earliest_cell(level, slot) {
                        cell.set(None);
                    }
                }
                (moved, Position::Slot { level, slot, index })
            }
            Position::Expired { index } => {
                if index >= self.expired.len() {
                    return;
                }
                assert_eq!(self.expired.get(index).copied(), Some(expect));
                self.expired.swap_remove(index);
                if self.expired.is_empty() {
                    self.earliest_expired.set(None);
                }
                (
                    self.expired.get(index).copied(),
                    Position::Expired { index },
                )
            }
            Position::Overflow { key, index } => {
                let Some(bucket) = self.overflow.get_mut(&key) else {
                    return;
                };
                if index >= bucket.len() {
                    return;
                }
                assert_eq!(bucket.get(index).copied(), Some(expect));
                bucket.swap_remove(index);
                let moved = bucket.get(index).copied();
                if bucket.is_empty() {
                    self.overflow.remove(&key);
                }
                (moved, Position::Overflow { key, index })
            }
        };

        if let Some(moved) = moved {
            if let Some(key) = self.slab.id_at(moved) {
                self.record(key, corrected);
            }
        }
    }

    /// The earliest deadline held, if any.
    ///
    /// Never later than the earliest deadline as it was asked for, which under
    /// [`Rounding::Down`] or [`Rounding::Nearest`] can be up to a tick after
    /// the entry is due. A caller that sleeps on this answer must be able to
    /// trust that bound in one direction only: waking early costs one wasted
    /// poll, waking late is a missed deadline. Under
    /// [`CoarseQuery::BucketBound`] the answer for a coarse level is the
    /// earliest time anything in it *could* be due, which is deliberately
    /// early rather than exact.
    pub fn next_expiry(&self) -> Option<I> {
        if !self.expired.is_empty() {
            let earliest_expired = self.earliest_expired.get().or_else(|| {
                let computed = self
                    .expired
                    .iter()
                    .filter_map(|index| self.slab.id_at(*index))
                    .filter_map(|key| self.slab.get(key))
                    .map(|entry| entry.expires_at)
                    .min();
                self.earliest_expired.set(computed);
                computed
            });
            return Some(match earliest_expired {
                Some(earliest) => earliest.min(self.current_time()),
                None => self.current_time(),
            });
        }

        let from_levels = (0..self.levels.len())
            .filter_map(|level| self.next_in_level(level))
            .min();
        let from_overflow = self.overflow.keys().next().copied();

        [from_levels, from_overflow].into_iter().flatten().min()
    }

    /// The earliest time anything in a level could be due.
    ///
    /// The search starts one past the cursor: the cursor's own slot was emptied
    /// at its boundary, so anything left in it wrapped a whole revolution and
    /// holds the level's latest deadlines, not its earliest.
    ///
    /// Without a cached minimum the answer is the tick the slot's bucket
    /// begins at, less the rounding slack of [`TimingWheel::tick_instant`]. In
    /// the last tick before the slot breaks down that bound is at or before
    /// now, which would have a caller sleep for zero and wake into the same
    /// answer, so the slot is scanned instead.
    fn next_in_level(&self, level: usize) -> Option<I> {
        let l = &self.levels[level];
        if l.mask.is_empty() {
            return None;
        }
        let cursor = (self.current_tick >> l.shift) as usize;
        let from = (cursor + 1) & l.wrap;
        let offset = l.mask.distance_to_next(from)?;
        let slot = (from + offset) & l.wrap;

        let exact = level == 0 || P::COARSE_QUERY == CoarseQuery::ExactMinimum;
        if exact {
            return self.earliest_in_slot(level, slot);
        }

        let quotient = ((self.current_tick >> l.shift) + 1 + offset as u64) << l.shift;
        if let Some(bound) = self.tick_instant(quotient) {
            if bound > self.advanced_to {
                return Some(bound);
            }
        }
        self.earliest_in_slot(level, slot)
    }

    /// The earliest real time an entry recorded at `tick` could be due, or
    /// `None` if that bucket bound lies past the maximum representable instant.
    ///
    /// Placement moves a deadline to a whole tick, so the recorded tick is not
    /// the deadline: how far below it the truth can lie is exactly what the
    /// rounding policy decided. A bound that forgets that is a bound that can
    /// name a time later than a live deadline, which is the one direction a
    /// caller sleeping on this answer cannot survive.
    ///
    /// Rounded up, the truth lies anywhere in the tick below. Rounded to the
    /// nearer tick, it can have come up from half a tick below. Rounded down,
    /// it is at or after the recorded tick.
    fn tick_instant(&self, tick: u64) -> Option<I> {
        let slack_nanos: u128 = match P::ROUNDING {
            Rounding::Up => 1_000_000,
            Rounding::Nearest => 500_000,
            Rounding::Down => 0,
        };
        let adjusted = u128::from(tick)
            .saturating_mul(1_000_000)
            .saturating_sub(slack_nanos);
        let secs = (adjusted / 1_000_000_000).min(u64::MAX as u128) as u64;
        let subsec_nanos = (adjusted % 1_000_000_000) as u32;
        self.start.checked_add(Duration::new(secs, subsec_nanos))
    }

    /// The earliest deadline in one slot, from the cached minimum when the
    /// level keeps one.
    fn earliest_in_slot(&self, level: usize, slot: usize) -> Option<I> {
        if let Some(cell) = self.earliest_cell(level, slot) {
            if let Some(known) = cell.get() {
                return Some(known);
            }
            let computed = self.scan_slot(level, slot);
            cell.set(computed);
            return computed;
        }
        self.scan_slot(level, slot)
    }

    fn scan_slot(&self, level: usize, slot: usize) -> Option<I> {
        self.levels[level].slots[slot]
            .iter()
            .filter_map(|index| self.slab.id_at(*index))
            .filter_map(|key| self.slab.get(key))
            .map(|entry| entry.expires_at)
            .min()
    }

    /// Moves time forward, expiring whatever has come due.
    ///
    /// Cost is the work crossed, not the interval: an idle wheel skips to the
    /// next tick that has something to do rather than stepping through every
    /// tick between.
    ///
    /// The overflow map is reclaimed before the final sweep for entries whose
    /// tick has not arrived. An entry coming back from it can already be due,
    /// and a sweep that ran first would leave it in a level with a past
    /// deadline, which `next_expiry` would then report. Wheels with a short
    /// reach send almost everything through the overflow map, so for them this
    /// is the common path.
    pub fn advance_to(&mut self, now: I) {
        if now <= self.start {
            return;
        }
        self.advanced_to = now.max(self.advanced_to);
        let target = now
            .saturating_duration_since(self.start)
            .as_millis()
            .min(u64::MAX as u128) as u64;

        if self.is_empty() {
            if target > self.current_tick {
                self.current_tick = target;
            }
            return;
        }

        while self.current_tick < target {
            match self.next_work_tick(target) {
                Some(tick) => {
                    self.current_tick = tick - 1;
                    self.tick();
                }
                None => {
                    self.current_tick = target;
                    break;
                }
            }
        }

        self.check_overflow();
        self.expire_due(now);
    }

    /// The next tick at or before `limit` at which the wheel has work: the
    /// finest level's next occupied slot, or the boundary where a coarser
    /// level's next occupied slot breaks down.
    ///
    /// The search at a coarse level starts one past the cursor, as in
    /// `next_in_level`: the cursor's own slot holds entries a revolution
    /// ahead, which break down when the cursor comes round to it again.
    /// The search is skipped when even the next boundary lies past `limit`,
    /// which is every call that does not cross one.
    fn next_work_tick(&self, limit: u64) -> Option<u64> {
        let finest = &self.levels[0];
        let from = ((self.current_tick + 1) & finest.wrap as u64) as usize;
        let level_0 = finest
            .mask
            .distance_to_next(from)
            .map(|offset| self.current_tick + 1 + offset as u64);

        let cascade = (1..self.levels.len())
            .filter_map(|level| {
                let l = &self.levels[level];
                if l.mask.is_empty() {
                    return None;
                }
                let cursor = self.current_tick >> l.shift;
                let boundary = (cursor + 1) << l.shift;
                if boundary > limit {
                    return Some(boundary);
                }
                let from = ((cursor + 1) as usize) & l.wrap;
                l.mask
                    .distance_to_next(from)
                    .map(|offset| (cursor + 1 + offset as u64) << l.shift)
            })
            .min();

        [level_0, cascade]
            .into_iter()
            .flatten()
            .min()
            .filter(|tick| *tick <= limit)
    }

    fn tick(&mut self) {
        self.current_tick += 1;

        let slot = (self.current_tick & self.levels[0].wrap as u64) as usize;
        self.expire_slot(slot);

        for level in 1..self.levels.len() {
            let span = 1u64 << self.levels[level].shift;
            if self.current_tick.is_multiple_of(span) {
                let slot = ((self.current_tick >> self.levels[level].shift) as usize)
                    & self.levels[level].wrap;
                self.cascade(level, slot);
            }
        }

        self.check_overflow();
    }

    /// Everything in a slot of the finest level is due.
    fn expire_slot(&mut self, slot: usize) {
        let mut due = mem::take(&mut self.levels[0].slots[slot]);
        self.levels[0].mask.clear(slot);
        if let Some(cell) = self.earliest_cell(0, slot) {
            cell.set(None);
        }
        for &index in &due {
            if let Some(key) = self.slab.id_at(index) {
                if let Some(expires_at) = self.slab.get(key).map(|e| e.expires_at) {
                    self.push_expired(key, expires_at);
                }
            }
        }
        self.return_buffer(0, slot, &mut due);
    }

    /// Breaks a coarser level's slot down into finer ones.
    ///
    /// Everything in the slot is due within its own span, so it all lands in
    /// finer levels and nothing is placed back into the slot being emptied.
    fn cascade(&mut self, level: usize, slot: usize) {
        let mut moving = mem::take(&mut self.levels[level].slots[slot]);
        self.levels[level].mask.clear(slot);
        if let Some(cell) = self.earliest_cell(level, slot) {
            cell.set(None);
        }
        for &index in &moving {
            if let Some(key) = self.slab.id_at(index) {
                self.place(key);
            }
        }
        self.return_buffer(level, slot, &mut moving);
    }

    /// Hands an emptied slot its buffer back, so the next entries placed there
    /// do not allocate, unless it grew past [`RETAINED_SLOT_CAPACITY`].
    fn return_buffer(&mut self, level: usize, slot: usize, buffer: &mut Vec<SlotIndex>) {
        debug_assert!(
            self.levels[level].slots[slot].is_empty(),
            "nothing is placed into a slot while it is being emptied"
        );
        if buffer.capacity() <= RETAINED_SLOT_CAPACITY {
            buffer.clear();
            mem::swap(&mut self.levels[level].slots[slot], buffer);
        }
    }

    /// Expires entries whose real deadline has passed but whose tick has not
    /// arrived, at every level.
    ///
    /// Deadlines are stored at whole ticks, so under [`Rounding::Up`] an entry
    /// due at 1.7 ticks sits at tick 2 and the tick sweep alone would not
    /// reach it until 2.0. Without this the wheel's resolution becomes a floor
    /// under every wait. Only the slot `now` rounds into can hold such an
    /// entry.
    fn expire_due(&mut self, now: I) {
        let Some(rounded) = self.tick_for(now) else {
            return;
        };
        for level in 0..self.levels.len() {
            if !self.may_hold_due(level, rounded) {
                continue;
            }
            let slot = ((rounded >> self.levels[level].shift) as usize) & self.levels[level].wrap;
            self.expire_due_in(level, slot, now);
        }
    }

    /// Whether the slot `rounded` falls into at `level` can hold an entry that
    /// is already due.
    ///
    /// At a coarse level only when `rounded` is the tick that slot begins at.
    /// Otherwise the slot began at or before the current tick and was broken
    /// down then, so all it can hold is entries a whole revolution away, and
    /// checking them would walk them on every poll.
    fn may_hold_due(&self, level: usize, rounded: u64) -> bool {
        level == 0 || rounded.is_multiple_of(1u64 << self.levels[level].shift)
    }

    /// Expires everything in one slot whose real deadline has passed.
    ///
    /// The cached minimum is never later than the truth, so one later than
    /// `now` proves nothing here is due and the walk is skipped.
    ///
    /// Survivors are compacted in place, in their original order, so the slot
    /// keeps its buffer and only an entry that actually moved has its position
    /// rewritten. A walk that expires nothing therefore writes nothing.
    fn expire_due_in(&mut self, level: usize, slot: usize, now: I) {
        if self
            .earliest_cell(level, slot)
            .map(|cell| cell.get().is_some_and(|earliest| earliest > now))
            .unwrap_or(false)
        {
            return;
        }

        let mut held = mem::take(&mut self.levels[level].slots[slot]);
        if held.is_empty() {
            self.levels[level].slots[slot] = held;
            return;
        }
        let mut survivor_min: Option<I> = None;
        let mut kept = 0;
        for read in 0..held.len() {
            let index = held[read];
            let Some(key) = self.slab.id_at(index) else {
                continue;
            };
            let Some(expires_at) = self.slab.get(key).map(|e| e.expires_at) else {
                continue;
            };
            if expires_at <= now {
                self.push_expired(key, expires_at);
                continue;
            }
            survivor_min = Some(survivor_min.map_or(expires_at, |m| m.min(expires_at)));
            if kept != read {
                held[kept] = index;
                self.record(
                    key,
                    Position::Slot {
                        level,
                        slot,
                        index: kept,
                    },
                );
            }
            kept += 1;
        }
        held.truncate(kept);
        if held.is_empty() {
            self.levels[level].mask.clear(slot);
            self.return_buffer(level, slot, &mut held);
        } else {
            self.levels[level].slots[slot] = held;
        }
        if let Some(cell) = self.earliest_cell(level, slot) {
            cell.set(survivor_min);
        }
    }

    /// Pulls overflow entries that have come within the wheel's reach.
    ///
    /// Only those whose rounded tick placement would keep, judged by the same
    /// rounding placement applies. An entry that rounds up onto the reach
    /// would be handed straight back, on every call for as long as the cursor
    /// sits on its tick.
    fn check_overflow(&mut self) {
        if self.overflow.is_empty() {
            return;
        }
        let limit = self.current_tick.saturating_add(self.reach);
        let due: Vec<I> = self
            .overflow
            .keys()
            .take_while(|key| self.tick_for(**key).is_none_or(|tick| tick < limit))
            .copied()
            .collect();
        for key in due {
            if let Some(bucket) = self.overflow.remove(&key) {
                for index in bucket {
                    if let Some(k) = self.slab.id_at(index) {
                        self.place(k);
                    }
                }
            }
        }
    }

    /// Takes everything that has come due, appending it to `out`.
    ///
    /// Neither buffer gives up its allocation: `out` belongs to the caller and
    /// is reused across polls, and the pending list is cleared rather than
    /// taken. A caller draining on every poll should prefer this to
    /// [`TimingWheel::drain_expired`], which allocates a vector per call to
    /// hand back an iterator.
    ///
    /// Nothing on this path may register an entry: the pending list is cleared
    /// at the end, so anything appended while draining would be lost.
    pub fn drain_expired_into(&mut self, out: &mut Vec<(Key, T)>) {
        let due = self.expired.len();
        for i in 0..due {
            let index = self.expired[i];
            if let Some(key) = self.slab.id_at(index) {
                if let Some(entry) = self.slab.remove(key) {
                    out.push((key, entry.payload));
                }
            }
        }
        debug_assert_eq!(
            self.expired.len(),
            due,
            "the pending list grew while draining"
        );
        self.expired.clear();
        self.earliest_expired.set(None);
    }

    /// Takes everything that has come due.
    ///
    /// Allocates a vector per call. [`TimingWheel::drain_expired_into`] does
    /// not.
    pub fn drain_expired(&mut self) -> impl Iterator<Item = (Key, T)> + '_ {
        let mut out = Vec::new();
        self.drain_expired_into(&mut out);
        out.into_iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        time::{MonotonicInstant, NanosInstant},
        timer::wheel::policy::Millis,
    };

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn add(t: NanosInstant, d: Duration) -> NanosInstant {
        t.checked_add(d).unwrap()
    }

    fn sub(t: NanosInstant, d: Duration) -> NanosInstant {
        t.checked_sub(d).unwrap()
    }

    fn slot_of<T, P: Policy, I: MonotonicInstant>(
        wheel: &TimingWheel<T, P, I>,
        key: Key,
    ) -> (usize, usize) {
        match wheel.slab.get(key).unwrap().at {
            Position::Slot { level, slot, .. } => (level, slot),
            other => panic!("expected a slot, found {other:?}"),
        }
    }

    struct Closest;
    impl Policy for Closest {
        const SLOTS: &'static [usize] = Millis::SLOTS;
        const RESOLUTION: &'static [u64] = Millis::RESOLUTION;
        const ROUNDING: Rounding = Rounding::Nearest;
    }

    fn overflow_stays_put_until_its_tick_is_in_reach<P: Policy>(short_of_reach: Duration) {
        let start = NanosInstant::from_nanos(1_000_000_000);
        let mut wheel: TimingWheel<(), P, NanosInstant> = TimingWheel::starting_at(start);
        let expires_at = sub(add(start, ms(wheel.reach)), short_of_reach);
        let key = wheel.insert(expires_at, ());
        assert!(matches!(
            wheel.slab.get(key).unwrap().at,
            Position::Overflow { .. }
        ));
        let bucket = wheel.overflow[&expires_at].as_ptr();

        for step in 1..=10 {
            wheel.advance_to(add(start, Duration::from_micros(step * 50)));
            assert_eq!(wheel.overflow[&expires_at].as_ptr(), bucket);
        }

        wheel.advance_to(add(start, ms(1)));
        assert!(matches!(
            wheel.slab.get(key).unwrap().at,
            Position::Slot { .. }
        ));
        assert!(wheel.overflow.is_empty());
    }

    #[test]
    fn an_entry_rounding_up_onto_the_reach_waits_in_overflow() {
        overflow_stays_put_until_its_tick_is_in_reach::<Millis>(Duration::from_nanos(1));
    }

    #[test]
    fn an_entry_rounding_to_the_reach_waits_in_overflow() {
        overflow_stays_put_until_its_tick_is_in_reach::<Closest>(Duration::from_micros(250));
    }

    #[test]
    fn idling_skips_to_the_occupied_coarse_slot() {
        let start = NanosInstant::ZERO;
        let mut wheel: TimingWheel<(), Millis, NanosInstant> = TimingWheel::starting_at(start);
        wheel.insert(add(start, ms(10 * 3_600_000)), ());
        assert_eq!(wheel.next_work_tick(u64::MAX), Some(34 << 20));

        let mut wheel: TimingWheel<(), Millis, NanosInstant> = TimingWheel::starting_at(start);
        wheel.insert(add(start, ms(10_000)), ());
        assert_eq!(wheel.next_work_tick(u64::MAX), Some(39 << 8));
    }

    #[test]
    fn a_coarse_slot_a_revolution_ahead_breaks_down_when_the_cursor_returns() {
        let start = NanosInstant::ZERO;
        let mut wheel: TimingWheel<(), Millis, NanosInstant> = TimingWheel::starting_at(start);
        wheel.advance_to(add(start, ms(100)));
        let key = wheel.insert(add(start, ms(16_400)), ());
        assert_eq!(slot_of(&wheel, key), (1, 0));
        assert_eq!(wheel.next_work_tick(u64::MAX), Some(64 << 8));

        wheel.advance_to(add(start, ms(16_400)));
        let fired: Vec<Key> = wheel.drain_expired().map(|(key, ())| key).collect();
        assert_eq!(fired, vec![key]);
    }

    #[test]
    fn the_first_entry_in_a_slot_is_its_known_minimum() {
        let start = NanosInstant::ZERO;
        let mut wheel: TimingWheel<(), Millis, NanosInstant> = TimingWheel::starting_at(start);
        let expires_at = add(start, ms(5) + Duration::from_micros(300));
        let key = wheel.insert(expires_at, ());
        let (level, slot) = slot_of(&wheel, key);
        assert_eq!(
            wheel.earliest_cell(level, slot).unwrap().get(),
            Some(expires_at)
        );
    }

    #[test]
    fn emptied_slots_keep_their_buffers_unless_they_grew_large() {
        let start = NanosInstant::ZERO;
        let mut wheel: TimingWheel<(), Millis, NanosInstant> = TimingWheel::starting_at(start);
        let small = wheel.insert(add(start, ms(5)), ());
        let (_, small_slot) = slot_of(&wheel, small);
        for i in 0..=RETAINED_SLOT_CAPACITY as u64 {
            wheel.insert(add(start, ms(7) + Duration::from_nanos(i + 1)), ());
        }
        let cascading = wheel.insert(add(start, ms(1_000)), ());
        let (cascading_level, cascading_slot) = slot_of(&wheel, cascading);
        assert_eq!(cascading_level, 1);

        wheel.advance_to(add(start, ms(5)));
        assert!(wheel.levels[0].slots[small_slot].capacity() > 0);
        wheel.advance_to(add(start, ms(8)));
        assert_eq!(wheel.levels[0].slots[8].capacity(), 0);
        wheel.advance_to(add(start, ms(800)));
        assert!(wheel.levels[cascading_level].slots[cascading_slot].capacity() > 0);
        wheel.advance_to(add(start, ms(1_000)));
        assert_eq!(wheel.drain_expired().count(), RETAINED_SLOT_CAPACITY + 3);
    }

    /// A slot emptied by expiring its entries before its tick, rather than
    /// at it, gives up a buffer that grew large like any other emptied slot.
    #[test]
    fn a_slot_expired_before_its_tick_gives_up_a_large_buffer() {
        let start = NanosInstant::ZERO;
        let mut wheel: TimingWheel<(), Millis, NanosInstant> = TimingWheel::starting_at(start);
        let first = wheel.insert(add(start, Duration::from_micros(1_500)), ());
        for i in 1..=RETAINED_SLOT_CAPACITY as u64 {
            wheel.insert(
                add(
                    start,
                    Duration::from_micros(1_500) + Duration::from_nanos(i),
                ),
                (),
            );
        }
        let (level, slot) = slot_of(&wheel, first);

        wheel.advance_to(add(start, Duration::from_micros(1_900)));

        assert_eq!(wheel.drain_expired().count(), RETAINED_SLOT_CAPACITY + 1);
        assert_eq!(wheel.levels[level].slots[slot].capacity(), 0);
    }

    #[test]
    fn only_a_coarse_slot_starting_now_can_hold_a_due_entry() {
        let wheel: TimingWheel<(), Millis, NanosInstant> =
            TimingWheel::starting_at(NanosInstant::ZERO);
        assert!(wheel.may_hold_due(0, 257));
        assert!(wheel.may_hold_due(1, 256));
        assert!(!wheel.may_hold_due(1, 257));
        assert!(!wheel.may_hold_due(1, 511));
        assert!(wheel.may_hold_due(2, 16_384));
        assert!(!wheel.may_hold_due(2, 16_640));
        assert!(wheel.may_hold_due(3, 0));
        assert!(!wheel.may_hold_due(3, 16_384));
    }

    #[test]
    fn idle_polls_leave_a_slot_of_wrapped_entries_alone() {
        let start = NanosInstant::ZERO;
        let mut wheel: TimingWheel<(), Millis, NanosInstant> = TimingWheel::starting_at(start);
        wheel.advance_to(add(start, ms(100)));
        let key = wheel.insert(add(start, ms(16_400)), ());
        let (level, slot) = slot_of(&wheel, key);
        assert_eq!(
            (level, slot),
            (1, 0),
            "a revolution ahead, in the cursor's slot"
        );
        let buffer = wheel.levels[level].slots[slot].as_ptr();

        for step in 1..=10 {
            wheel.advance_to(add(start, ms(100) + Duration::from_micros(step * 50)));
            assert_eq!(wheel.levels[level].slots[slot].as_ptr(), buffer);
        }
        assert!(wheel.remove(key).is_some());
    }

    #[test]
    fn expiring_part_of_a_slot_keeps_its_buffer_and_order() {
        let start = NanosInstant::ZERO;
        let mut wheel: TimingWheel<(), Millis, NanosInstant> = TimingWheel::starting_at(start);
        wheel.advance_to(add(start, ms(10)));
        let at = |micros: u64| add(start, ms(10) + Duration::from_micros(micros));
        let early = wheel.insert(at(300), ());
        let late = wheel.insert(at(900), ());
        let due = wheel.insert(at(200), ());
        let later = wheel.insert(at(800), ());
        let (level, slot) = slot_of(&wheel, early);
        let buffer = wheel.levels[level].slots[slot].as_ptr();

        wheel.advance_to(at(500));

        assert_eq!(wheel.levels[level].slots[slot].as_ptr(), buffer);
        let expired: Vec<Key> = wheel.drain_expired().map(|(key, ())| key).collect();
        assert_eq!(expired.len(), 2);
        assert!(expired.contains(&early) && expired.contains(&due));
        let order: Vec<SlotIndex> = wheel.levels[level].slots[slot].clone();
        assert_eq!(order, vec![late.slot(), later.slot()]);
        assert!(wheel.remove(later).is_some());
        assert!(wheel.remove(late).is_some());
        assert!(wheel.is_empty());
    }

    /// Guards against a coarse bucket bound overflowing `I`'s maximum
    /// representable instant when `start` is close to the top of `NanosInstant`.
    #[test]
    fn next_expiry_near_instant_max_does_not_overflow() {
        let start = NanosInstant::from_nanos(u64::MAX - 500_000_000);
        let deadline = NanosInstant::from_nanos(u64::MAX);
        let mut wheel: TimingWheel<(), Millis, NanosInstant> = TimingWheel::starting_at(start);
        wheel.insert(deadline, ());
        let next = wheel.next_expiry().expect("entry must be reported");
        assert!(next <= deadline);
    }

    /// Regression test: a coarse `MonotonicInstant` (for example, a 1.5 ms
    /// hardware tick counter) whose `checked_add` returns `None` for
    /// unrepresentable whole-millisecond offsets must not panic in
    /// `current_time` or `next_expiry`.
    #[test]
    fn coarse_instant_unrepresentable_millisecond_offset_does_not_panic() {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        struct CoarseTick(u64);

        const TICK_MICROS: u128 = 1_500;

        impl MonotonicInstant for CoarseTick {
            fn checked_add(self, duration: Duration) -> Option<Self> {
                let nanos = duration.as_nanos();
                let step_nanos = TICK_MICROS * 1_000;
                if !nanos.is_multiple_of(step_nanos) {
                    return None;
                }
                let ticks = u64::try_from(nanos / step_nanos).ok()?;
                self.0.checked_add(ticks).map(Self)
            }

            fn checked_sub(self, duration: Duration) -> Option<Self> {
                let nanos = duration.as_nanos();
                let step_nanos = TICK_MICROS * 1_000;
                if !nanos.is_multiple_of(step_nanos) {
                    return None;
                }
                let ticks = u64::try_from(nanos / step_nanos).ok()?;
                self.0.checked_sub(ticks).map(Self)
            }

            fn checked_duration_since(self, earlier: Self) -> Option<Duration> {
                let diff = self.0.checked_sub(earlier.0)?;
                Some(Duration::from_micros(diff.checked_mul(TICK_MICROS as u64)?))
            }
        }

        let start = CoarseTick(0);
        let mut wheel: TimingWheel<u8, Millis, CoarseTick> = TimingWheel::starting_at(start);
        wheel.insert(CoarseTick(1), 1);
        wheel.insert(CoarseTick(100), 2);
        wheel.advance_to(CoarseTick(1));

        assert_eq!(wheel.current_time(), CoarseTick(1));
        assert_eq!(wheel.next_expiry(), Some(CoarseTick(1)));
        let expired: Vec<u8> = wheel.drain_expired().map(|(_, v)| v).collect();
        assert_eq!(expired, vec![1]);
        assert_eq!(wheel.next_expiry(), Some(CoarseTick(100)));
    }

    /// Verifies that `earliest_expired` stays exact across out-of-order
    /// expiration, non-minimum and minimum removals, pushes while invalidated,
    /// lazy recomputation in `next_expiry`, and `drain_expired`.
    #[test]
    fn earliest_expired_cache_tracks_pushes_removals_and_drain() {
        let start = NanosInstant::from_nanos(10_000_000);
        let mut wheel: TimingWheel<u8, Millis, NanosInstant> = TimingWheel::starting_at(start);
        assert_eq!(wheel.earliest_expired.get(), None);

        let t_mid = sub(start, ms(5));
        let t_early = sub(start, ms(8));
        let t_late = sub(start, ms(2));
        let t_later = sub(start, ms(1));

        let k_mid = wheel.insert(t_mid, 1);
        assert_eq!(wheel.earliest_expired.get(), Some(t_mid));

        let k_early = wheel.insert(t_early, 2);
        assert_eq!(wheel.earliest_expired.get(), Some(t_early));

        let k_late = wheel.insert(t_late, 3);
        assert_eq!(wheel.earliest_expired.get(), Some(t_early));
        assert_eq!(wheel.next_expiry(), Some(t_early));

        assert_eq!(wheel.remove(k_late), Some(3));
        assert_eq!(wheel.earliest_expired.get(), Some(t_early));

        assert_eq!(wheel.remove(k_early), Some(2));
        assert_eq!(wheel.earliest_expired.get(), None);

        let k_later = wheel.insert(t_later, 4);
        assert_eq!(
            wheel.earliest_expired.get(),
            None,
            "pushing while invalidated must not mask an earlier pending entry"
        );
        assert_eq!(wheel.next_expiry(), Some(t_mid));
        assert_eq!(wheel.earliest_expired.get(), Some(t_mid));

        assert_eq!(wheel.remove(k_mid), Some(1));
        assert_eq!(wheel.remove(k_later), Some(4));
        assert_eq!(wheel.earliest_expired.get(), None);
        assert_eq!(wheel.next_expiry(), None);

        let t_slot = add(start, ms(2));
        let t_sub = add(start, ms(2) + Duration::from_micros(400));
        wheel.insert(t_slot, 5);
        wheel.insert(t_sub, 6);
        wheel.advance_to(add(start, ms(2) + Duration::from_micros(500)));
        assert_eq!(wheel.earliest_expired.get(), Some(t_slot));
        assert_eq!(wheel.next_expiry(), Some(t_slot));

        let drained: Vec<u8> = wheel.drain_expired().map(|(_, v)| v).collect();
        assert_eq!(drained, vec![5, 6]);
        assert_eq!(wheel.earliest_expired.get(), None);
        assert_eq!(wheel.next_expiry(), None);
    }
}
