//! Files as content-addressed chunks. A file is cut where its content says so, which means that an update of a program
//! shares most of its chunks with the version before it.

mod manifest;
mod store;

pub use lift::Hash;
pub use manifest::{Entry, Index, Kind, Manifest, Piece, Permissions, Release, restore, scan};
pub use store::{Cut, Store, open_chunk};
