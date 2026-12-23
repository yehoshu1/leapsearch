//! Index tables, name storage, mutation API and immutable snapshots.

pub mod arena;
pub mod columns;
pub mod fold;
pub mod lookup;
pub mod mutation;
pub mod postings;
pub mod prefix;
pub mod snapshot;
pub mod tables;
pub mod trigram;

pub use arena::{NameArena, NameError};
pub use columns::SortedColumn;
pub use lookup::LookupMaps;
pub use mutation::{IndexError, IndexWriter, MutationBatch, MutationOp};
pub use postings::PostingList;
pub use prefix::PrefixIndex;
pub use snapshot::{IndexSnapshot, ReconstructError, SnapshotParts};
pub use tables::{ObjectTable, PathTable};
pub use trigram::TrigramIndex;
