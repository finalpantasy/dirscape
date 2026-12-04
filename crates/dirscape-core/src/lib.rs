//! Dirscape core: the platform-neutral engine contracts.
//!
//! Everything other crates build against lives here: ids and entry records, the `Index` and its
//! builder, change events and the `ChangeFeed` trait, the `Scanner` trait, persistence, and the
//! query/search signatures. See `docs/contracts.md`.

pub mod change;
pub(crate) mod ci;
pub(crate) mod col;
pub mod entry;
pub mod error;
pub mod ids;
pub mod private;
pub mod index;
pub mod query;
pub mod scan;
pub mod search;
pub mod store;
pub mod util;

pub use change::{
    ChangeCursor, ChangeFeed, FeedBatch, FeedKind, FeedStart, FsChange, Locator, OpenedFeed,
    RescanReason, WriteEvent,
};
pub use entry::{Entry, FsKind, IndexMeta, VolumeInfo};
pub use error::{Error, Result};
pub use ids::{EntryFlags, EntryId, FileId, VolumeId};
pub use index::{ApplyOutcome, ApplySummary, Index, IndexBuilder, MemoryUsage, Totals, stored_time};
pub use query::{
    Expr, KindFilter, MatchMode, NumRange, ParseError, Predicate, Query, TextMatch, TimeRange,
    TimeSpec, parse,
};
pub use scan::{
    NullProgress, Probe, ProgressSink, ScanContext, ScanIssue, ScanOptions, ScanPhase,
    ScanProgress, ScanReport, Scanner, ScannerKind, volume_key_from_path,
};
pub use search::{Hit, SearchOptions, SearchResults, SortKey, search};
pub use store::IndexStore;
pub use util::{CancelToken, Micros};
