//! Change events produced by change feeds and consumed by `Index::apply`.

use crate::entry::Entry;
use crate::ids::{EntryFlags, FileId};
use crate::util::Micros;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;

/// How a feed names an entry. Feeds use whichever form their OS gives them natively.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Locator {
    /// Absolute path under the index root (FSEvents, inotify, fanotify path events).
    Path(PathBuf),
    /// A file identity (USN: file reference numbers). With hard links the lowest-id live link
    /// is chosen; use `Child` to name a specific link.
    Id(FileId),
    /// A named child of another locator (USN create/rename give parent id + name).
    Child { parent: Box<Locator>, name: String },
}

impl Locator {
    pub fn path(p: impl Into<PathBuf>) -> Locator {
        Locator::Path(p.into())
    }
    pub fn id(id: FileId) -> Locator {
        Locator::Id(id)
    }
    pub fn child(parent: Locator, name: impl Into<String>) -> Locator {
        Locator::Child { parent: Box::new(parent), name: name.into() }
    }
}

/// Why a feed asks for a rescan.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RescanReason {
    /// Journal wrapped / journal id changed / event id history purged.
    JournalReset,
    /// Kernel queue or inotify queue overflowed; events were lost.
    Overflow,
    /// A watched directory vanished or could not be watched (watch limit).
    WatchLost,
    /// The feed could not resolve an event to anything; the subtree may be stale.
    Unresolvable,
    /// The user asked for it.
    Requested,
}

/// One change to the file system, in terms the index can apply. Feeds MUST emit changes in the
/// order the OS reported them; `Index::apply` is idempotent for Created (upsert) and tolerant of
/// Deleted/Renamed targets that are already gone (reports `Unresolved`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum FsChange {
    /// A file or directory appeared (or was moved in from outside the index root). `entry` is
    /// filled by the feed (stat the path; `entry.parent` is ignored and set from `parent`).
    /// If a child with the same name already exists under `parent` it is updated in place.
    Created { parent: Locator, name: String, entry: Entry },
    /// Entry removed (directories remove their whole subtree). Also used for "moved out of the
    /// index root".
    Deleted { target: Locator },
    /// Entry renamed and/or moved within the index root. A destination that already exists is
    /// replaced.
    Renamed { target: Locator, new_parent: Locator, new_name: String },
    /// Size or timestamp of an existing entry changed.
    Resized { target: Locator, logical: u64, allocated: u64, modified: Micros },
    /// Attributes changed. `flags` replaces the entry's flags except `DIR` and `DELETED`, which
    /// are preserved. `modified` of 0 leaves the timestamp alone.
    AttrsChanged { target: Locator, flags: EntryFlags, modified: Micros },
    /// Events were lost or cannot be trusted. `scope` limits the rescan to a directory subtree;
    /// `None` = whole index.
    RescanNeeded { scope: Option<Locator>, reason: RescanReason },
}

/// Opaque position of a change feed, persisted in `IndexMeta::cursor`. The bytes are owned by
/// the feed implementation (USN: journal id + next USN; FSEvents: event id; none: empty). Core
/// and the service must treat it as an uninterpreted blob.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChangeCursor(pub Vec<u8>);

impl ChangeCursor {
    pub const NONE: ChangeCursor = ChangeCursor(Vec::new());
    pub fn is_none(&self) -> bool {
        self.0.is_empty()
    }
    pub fn from_u64s(values: &[u64]) -> Self {
        let mut v = Vec::with_capacity(values.len() * 8);
        for x in values {
            v.extend_from_slice(&x.to_le_bytes());
        }
        ChangeCursor(v)
    }
    pub fn to_u64s(&self) -> Option<Vec<u64>> {
        if !self.0.len().is_multiple_of(8) {
            return None;
        }
        Some(self.0.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect())
    }
}

/// Which mechanism a feed uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FeedKind {
    /// No live updates; the index is refreshed by rescans.
    None,
    Usn,
    FsEvents,
    Fanotify,
    Inotify,
}

/// Result of opening a feed with a resume cursor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FeedStart {
    /// No cursor was supplied; the feed starts at "now". The caller must have (or will do) a
    /// full scan.
    Fresh,
    /// The cursor was accepted; changes since it will be delivered.
    Resumed,
    /// The cursor is unusable (journal wrapped/changed, history purged, other mount). The feed
    /// now starts at "now"; the caller MUST do a full rescan.
    Reset(RescanReason),
}

/// Changes returned by one `ChangeFeed::next_batch` call.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FeedBatch {
    pub changes: Vec<FsChange>,
    /// Feed position AFTER these changes. Store it in the index once they are applied.
    pub cursor: ChangeCursor,
    /// Optional write detail for the live write feed (process, bytes). Empty on
    /// feeds that cannot provide it. Independent of `changes` (not index-aligned).
    pub writes: Vec<WriteEvent>,
}

/// One observed write, for the live write feed (design: "Live write feed").
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WriteEvent {
    pub at: Micros,
    pub path: PathBuf,
    pub bytes: u64,
    pub pid: Option<u32>,
    pub process: Option<String>,
}

/// A running feed. Created by the per-OS crates through `open_feed` (see contracts.md).
pub trait ChangeFeed: Send {
    fn kind(&self) -> FeedKind;

    /// Current feed position ("now" as of the last `next_batch`, or the open time before the
    /// first call). Persist this with the index immediately after a full scan.
    fn current_cursor(&self) -> ChangeCursor;

    /// Called after the index is loaded or freshly scanned and before the first `next_batch`.
    /// Feeds that need the directory list (inotify watches) get it here; others ignore it.
    fn attach(&mut self, _index: &crate::index::Index) -> crate::Result<()> {
        Ok(())
    }

    /// Wait up to `timeout` for changes. Returns an empty batch on timeout (never an error).
    /// Errors are fatal for this feed; the caller falls back to rescan.
    fn next_batch(
        &mut self,
        timeout: Duration,
        cancel: &crate::util::CancelToken,
    ) -> crate::Result<FeedBatch>;
}

/// A feed together with how it started; returned by every `open_feed`.
pub struct OpenedFeed {
    pub feed: Box<dyn ChangeFeed>,
    pub start: FeedStart,
}
