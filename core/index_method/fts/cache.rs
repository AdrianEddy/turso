//! The FTS cache of one database.
//!
//! A statement keeps every segment it reads in memory while it runs, however
//! large the index is, because Tantivy reads through synchronous calls that
//! cannot wait for storage I/O. Between statements, the database keeps two
//! kinds of entries for reuse. Every connection and every FTS index of the
//! database share them:
//!
//! - the bytes of a segment (its files and document identities), by segment
//!   id. The bytes of a segment never change and do not depend on the index
//!   schema, so every attachment of the index can use them. A segment counts
//!   for its index, which the incarnation in the control row of the index
//!   identifies for every attachment: the planner's cost estimate counts the
//!   cached segments of the index, and `DROP INDEX` removes them. A
//!   transaction can cache the segments that it wrote before it commits:
//!   other snapshots cannot find their random ids, which only the registry
//!   rows of the transaction contain, and a rollback removes them;
//! - searchers: the Tantivy view that one attachment assembled over one
//!   visible segment set, by attachment and segment set. The searchers of an
//!   attachment go when the attachment is dropped, because no other
//!   attachment can use them: `ALTER TABLE ... RENAME COLUMN` and a schema
//!   reparse make a new attachment of the index.
//!
//! A searcher reads the bytes of its segments, so a cached searcher keeps them
//! in memory. The cache keeps a searcher only together with all of its
//! segments, and counts the bytes of a segment once, however many searchers
//! read it. The bytes of the cached segments never exceed the limit that
//! `PRAGMA fts_cache_size` sets, and a limit of 0 keeps nothing. The limit
//! counts only the bytes of segments. Apart from them, a cached searcher keeps
//! Tantivy's readers, the alive bitset of each of its segments that has
//! deletes (one bit for each document of the segment), and its `SearcherKey`,
//! which holds the deleted document numbers of each segment (a
//! `BTreeSet<u32>`, about 6 bytes for each deleted document). An attachment
//! keeps at most `FTS_MAX_CACHED_SEARCHERS` searchers. To make room, the cache
//! removes the entry that was used least recently: a segment that no cached
//! searcher reads, or a searcher. A removed searcher no longer keeps its
//! segments.

use super::format::{LoadedSegment, SegmentData};
use super::SearcherKey;
use crate::sync::Arc;
use crate::{turso_assert_eq, turso_debug_assert};
use parking_lot::{Mutex, MutexGuard};
use std::collections::VecDeque;
use tantivy::{fastfield::Column, index::SegmentId, Index, IndexReader};

/// The most searchers that one attachment keeps in the cache. A searcher is
/// keyed by its visible segment set, with the tombstone state of each segment,
/// so every snapshot that sees the same set uses the same entry.
const FTS_MAX_CACHED_SEARCHERS: usize = 4;

/// The Tantivy view that an attachment assembled over one visible segment set.
#[derive(Clone)]
pub(super) struct SearcherView {
    pub index: Index,
    pub reader: IndexReader,
    pub parser: Arc<tantivy::query::QueryParser>,
    pub rowid_readers: Arc<[Column<i64>]>,
}

/// The segments and searchers that one database keeps between statements,
/// within the limit of `PRAGMA fts_cache_size`.
pub(crate) struct FtsCache {
    state: Mutex<CacheState>,
}

struct CacheState {
    /// The most bytes of segments that the cache keeps.
    limit: usize,
    /// The bytes of the cached segments.
    bytes: usize,
    /// Counts the uses of entries, so that the cache can find the least
    /// recently used entry in both lists.
    clock: u64,
    /// Least recently used first.
    segments: VecDeque<CachedSegment>,
    /// Least recently used first.
    searchers: VecDeque<CachedSearcher>,
    /// The entries that the current call removed, which `FtsCache::update`
    /// frees after it releases the lock.
    removed: RemovedEntries,
}

struct CachedSegment {
    id: SegmentId,
    data: Arc<SegmentData>,
    /// The incarnation of the index that the segment belongs to.
    index: u64,
    /// The number of cached searchers that read the segment.
    readers: usize,
    last_used: u64,
}

struct CachedSearcher {
    /// The attachment that assembled the searcher.
    attachment: u64,
    key: SearcherKey,
    view: SearcherView,
    last_used: u64,
}

/// Entries that the cache removed and has not freed yet.
#[derive(Default)]
struct RemovedEntries {
    segments: Vec<Arc<SegmentData>>,
    searchers: Vec<CachedSearcher>,
}

impl FtsCache {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            state: Mutex::new(CacheState {
                limit,
                bytes: 0,
                clock: 0,
                segments: VecDeque::new(),
                searchers: VecDeque::new(),
                removed: RemovedEntries::default(),
            }),
        }
    }

    pub(crate) fn limit(&self) -> usize {
        self.state.lock().limit
    }

    /// Sets the limit, and removes entries until the cached segments fit in
    /// it. A limit of 0 removes every entry.
    pub(crate) fn set_limit(&self, limit: usize) {
        self.update(|state| {
            state.limit = limit;
            if limit == 0 {
                state.remove_all();
            } else {
                state.shrink_to_limit();
            }
        });
    }

    /// Removes every entry. The limit does not change.
    pub(crate) fn clear(&self) {
        self.update(CacheState::remove_all);
    }

    /// Removes every entry if `unused` returns true. `unused` runs under the
    /// lock that every use of the cache takes, so for each use that came
    /// before, it sees what the user did before that use, and each use that
    /// comes after finds what `unused` decided. The limit does not change.
    pub(crate) fn clear_if(&self, unused: impl FnOnce() -> bool) {
        self.update(|state| {
            if unused() {
                state.remove_all();
            }
        });
    }

    /// The bytes of all cached segments.
    #[cfg(any(test, feature = "test_helper"))]
    pub(super) fn retained_bytes(&self) -> usize {
        self.state.lock().bytes
    }

    /// The bytes of the cached segments of the index whose incarnation is
    /// `index`.
    pub(super) fn index_bytes(&self, index: u64) -> usize {
        self.state
            .lock()
            .segments
            .iter()
            .filter(|segment| segment.index == index)
            .map(|segment| segment.data.total_bytes)
            .sum()
    }

    /// The number of cached searchers of `attachment`.
    #[cfg(any(test, feature = "test_helper"))]
    pub(super) fn searcher_count(&self, attachment: u64) -> usize {
        self.state
            .lock()
            .searchers
            .iter()
            .filter(|searcher| searcher.attachment == attachment)
            .count()
    }

    /// The cached bytes of segment `id`.
    #[cfg(test)]
    pub(super) fn segment(&self, id: &SegmentId) -> Option<Arc<SegmentData>> {
        self.segment_lookup().segment(id)
    }

    /// Takes the lock for a series of segment lookups, such as the segments
    /// of the snapshot that a cursor opens.
    pub(super) fn segment_lookup(&self) -> SegmentLookup<'_> {
        SegmentLookup {
            state: self.state.lock(),
        }
    }

    /// Caches the bytes of segment `id` of the index whose incarnation is
    /// `index`. Returns false if the segment alone is larger than the limit,
    /// or the limit is 0, so the cache does not keep it.
    pub(super) fn insert_segment(
        &self,
        index: u64,
        id: SegmentId,
        data: &Arc<SegmentData>,
    ) -> bool {
        self.update(|state| {
            if let Some(position) = state.segment_position(&id) {
                state.touch_segment(position);
                return true;
            }
            if !state.admits(data.total_bytes) {
                return false;
            }
            state.push_segment(index, id, data);
            state.shrink_to_limit();
            true
        })
    }

    /// Removes the segments, and every cached searcher that reads one of
    /// them.
    pub(super) fn remove_segments(&self, ids: &[SegmentId]) {
        if ids.is_empty() {
            return;
        }
        self.update(|state| state.remove_segments(ids));
    }

    /// Removes the segments of the index whose incarnation is `index`, and
    /// every cached searcher that reads one of them, whichever attachment of
    /// the index assembled it.
    pub(super) fn remove_index(&self, index: u64) {
        self.update(|state| {
            let ids: Vec<SegmentId> = state
                .segments
                .iter()
                .filter(|segment| segment.index == index)
                .map(|segment| segment.id)
                .collect();
            state.remove_segments(&ids);
        });
    }

    /// Removes the searchers of `attachment`. The segments that they read
    /// stay for the other attachments of the index, and go like any other
    /// entry once no cached searcher reads them.
    pub(super) fn remove_searchers(&self, attachment: u64) {
        self.update(|state| {
            state.remove_searchers_where(|searcher| searcher.attachment == attachment)
        });
    }

    /// The cached searcher of `attachment` over the segment set `key`.
    pub(super) fn searcher(&self, attachment: u64, key: &SearcherKey) -> Option<SearcherView> {
        let mut state = self.state.lock();
        let position = state.searcher_position(attachment, key)?;
        let mut searcher = state
            .searchers
            .remove(position)
            .expect("searcher_position returned a position in the cache");
        searcher.last_used = state.tick();
        let view = searcher.view.clone();
        state.searchers.push_back(searcher);
        Some(view)
    }

    /// Caches the searcher that `attachment` assembled over `segments` of the
    /// index whose incarnation is `index`, whose segment set is `key`,
    /// together with the bytes of those segments. Returns false if the
    /// segments are larger than the limit, if the limit is 0, or if one of
    /// them is cached as other bytes that a cached searcher reads, so the
    /// cache does not keep the searcher.
    pub(super) fn insert_searcher(
        &self,
        index: u64,
        attachment: u64,
        key: SearcherKey,
        view: SearcherView,
        segments: &[LoadedSegment],
    ) -> bool {
        // The cache counts the readers of a segment by the keys of its
        // searchers, so the key must list exactly `segments`.
        turso_debug_assert!(
            key == super::searcher_key(segments),
            "FTS searcher key does not match its segments"
        );
        let bytes = segments.iter().fold(0usize, |bytes, segment| {
            bytes.saturating_add(segment.data.total_bytes)
        });
        self.update(|state| {
            if !state.admits(bytes) {
                return false;
            }
            // The view reads the bytes that `segments` hold. If another load
            // of a segment is cached, the cache must count the bytes of the
            // view instead. That is possible only when no cached searcher
            // reads the cached bytes.
            let other_bytes_are_read = segments.iter().any(|segment| {
                state
                    .segment_position(&segment.id())
                    .is_some_and(|position| {
                        let cached = &state.segments[position];
                        !Arc::ptr_eq(&cached.data, &segment.data) && cached.readers > 0
                    })
            });
            if other_bytes_are_read {
                return false;
            }
            if let Some(position) = state.searcher_position(attachment, &key) {
                state.remove_searcher(position);
            }
            for segment in segments {
                let position = match state.segment_position(&segment.id()) {
                    Some(position) => {
                        let cached = &mut state.segments[position];
                        if !Arc::ptr_eq(&cached.data, &segment.data) {
                            let replaced =
                                std::mem::replace(&mut cached.data, Arc::clone(&segment.data));
                            state.bytes =
                                state.bytes - replaced.total_bytes + segment.data.total_bytes;
                            state.removed.segments.push(replaced);
                        }
                        position
                    }
                    None => {
                        state.push_segment(index, segment.id(), &segment.data);
                        state.segments.len() - 1
                    }
                };
                state.touch_segment(position).readers += 1;
            }
            let last_used = state.tick();
            state.searchers.push_back(CachedSearcher {
                attachment,
                key,
                view,
                last_used,
            });
            let attachment_searchers = state
                .searchers
                .iter()
                .filter(|searcher| searcher.attachment == attachment)
                .count();
            if attachment_searchers > FTS_MAX_CACHED_SEARCHERS {
                let oldest = state
                    .searchers
                    .iter()
                    .position(|searcher| searcher.attachment == attachment)
                    .expect("the attachment has cached searchers");
                state.remove_searcher(oldest);
            }
            state.shrink_to_limit();
            true
        })
    }

    /// Runs `change` under the lock, then frees the entries that it removed
    /// after the lock is released: they can hold the bytes of a whole index
    /// or of the whole cache, and every FTS cursor of the database waits for
    /// the lock.
    fn update<R>(&self, change: impl FnOnce(&mut CacheState) -> R) -> R {
        let mut state = self.state.lock();
        let result = change(&mut state);
        state.check_accounting();
        let removed = std::mem::take(&mut state.removed);
        drop(state);
        drop(removed);
        result
    }
}

/// The lock of the cache, held for a series of segment lookups.
pub(super) struct SegmentLookup<'a> {
    state: MutexGuard<'a, CacheState>,
}

impl SegmentLookup<'_> {
    /// The cached bytes of segment `id`.
    pub(super) fn segment(&mut self, id: &SegmentId) -> Option<Arc<SegmentData>> {
        let position = self.state.segment_position(id)?;
        Some(Arc::clone(&self.state.touch_segment(position).data))
    }
}

impl CacheState {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    /// Whether the cache may keep entries whose segments have `bytes` in all.
    /// A limit of 0 keeps nothing, not even a searcher over no segment.
    fn admits(&self, bytes: usize) -> bool {
        self.limit > 0 && bytes <= self.limit
    }

    /// Removes every entry.
    fn remove_all(&mut self) {
        self.bytes = 0;
        self.removed.searchers.extend(self.searchers.drain(..));
        self.removed
            .segments
            .extend(self.segments.drain(..).map(|segment| segment.data));
    }

    /// Checks in debug builds that `bytes` and the `readers` counts match the
    /// cached entries, and that the cached segments fit in the limit.
    fn check_accounting(&self) {
        turso_debug_assert!(
            self.bytes
                == self
                    .segments
                    .iter()
                    .map(|segment| segment.data.total_bytes)
                    .sum::<usize>(),
            "FTS cache bytes differ from the bytes of its segments"
        );
        turso_debug_assert!(
            self.bytes <= self.limit,
            "FTS cache keeps more bytes than its limit"
        );
        turso_debug_assert!(
            self.segments.iter().all(|segment| {
                let readers = self
                    .searchers
                    .iter()
                    .filter(|searcher| searcher.key.iter().any(|(id, _, _)| *id == segment.id));
                segment.readers == readers.count()
            }),
            "FTS cache readers of a segment differ from its searchers"
        );
        turso_debug_assert!(
            self.searchers.iter().all(|searcher| {
                searcher
                    .key
                    .iter()
                    .all(|(id, _, _)| self.segment_position(id).is_some())
            }),
            "FTS cache keeps a searcher without one of its segments"
        );
    }

    fn segment_position(&self, id: &SegmentId) -> Option<usize> {
        self.segments.iter().position(|segment| segment.id == *id)
    }

    fn searcher_position(&self, attachment: u64, key: &SearcherKey) -> Option<usize> {
        self.searchers
            .iter()
            .position(|searcher| searcher.attachment == attachment && searcher.key == *key)
    }

    /// Adds a segment of the index `index` that no cached searcher reads yet,
    /// as the most recently used one.
    fn push_segment(&mut self, index: u64, id: SegmentId, data: &Arc<SegmentData>) {
        let last_used = self.tick();
        self.bytes += data.total_bytes;
        self.segments.push_back(CachedSegment {
            id,
            data: Arc::clone(data),
            index,
            readers: 0,
            last_used,
        });
    }

    /// Marks the segment at `position` as used now, and moves it to the end
    /// of the list.
    fn touch_segment(&mut self, position: usize) -> &mut CachedSegment {
        let mut segment = self
            .segments
            .remove(position)
            .expect("the position of a cached segment");
        segment.last_used = self.tick();
        self.segments.push_back(segment);
        self.segments.back_mut().expect("a segment was just added")
    }

    fn remove_segment(&mut self, position: usize) {
        let segment = self
            .segments
            .remove(position)
            .expect("the position of a cached segment");
        turso_assert_eq!(
            segment.readers,
            0,
            "FTS cache removed a segment that a cached searcher reads"
        );
        self.bytes -= segment.data.total_bytes;
        self.removed.segments.push(segment.data);
    }

    fn remove_searcher(&mut self, position: usize) {
        let searcher = self
            .searchers
            .remove(position)
            .expect("the position of a cached searcher");
        for (id, _, _) in &searcher.key {
            let position = self
                .segment_position(id)
                .expect("the cache keeps every segment of a cached searcher");
            self.segments[position].readers -= 1;
        }
        self.removed.searchers.push(searcher);
    }

    fn remove_searchers_where(&mut self, remove: impl Fn(&CachedSearcher) -> bool) {
        let mut position = 0;
        while position < self.searchers.len() {
            if remove(&self.searchers[position]) {
                self.remove_searcher(position);
            } else {
                position += 1;
            }
        }
    }

    /// Removes the segments, and every cached searcher that reads one of
    /// them.
    fn remove_segments(&mut self, ids: &[SegmentId]) {
        self.remove_searchers_where(|searcher| {
            searcher
                .key
                .iter()
                .any(|(segment_id, _, _)| ids.contains(segment_id))
        });
        for id in ids {
            if let Some(position) = self.segment_position(id) {
                self.remove_segment(position);
            }
        }
    }

    /// Removes least recently used entries until the cached segments fit in
    /// the limit. A segment that a cached searcher reads stays until that
    /// searcher is removed.
    fn shrink_to_limit(&mut self) {
        while self.bytes > self.limit {
            let unread = self
                .segments
                .iter()
                .position(|segment| segment.readers == 0);
            let oldest_searcher = self.searchers.front().map(|searcher| searcher.last_used);
            match (unread, oldest_searcher) {
                (Some(position), Some(searcher_used))
                    if searcher_used < self.segments[position].last_used =>
                {
                    self.remove_searcher(0)
                }
                (Some(position), _) => self.remove_segment(position),
                (None, Some(_)) => self.remove_searcher(0),
                (None, None) => {
                    unreachable!("the cached bytes belong to cached segments")
                }
            }
        }
    }
}
