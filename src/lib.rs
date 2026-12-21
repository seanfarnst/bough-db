//! bough-db: a small copy-on-write B-tree storage engine.
//!
//! Committed pages are immutable. Every insert copies each node on the
//! root-to-leaf path into freshly allocated pages, and [`Db::commit`] writes
//! and syncs those pages before flipping one of two checksummed meta slots.
//! A crash at any point recovers either the previous commit or the new one,
//! never a mix of the two.
//!
//! ```
//! use bough_db::{Db, MemDevice};
//!
//! let mut db = Db::open(MemDevice::new()).unwrap();
//! db.insert(7, 70).unwrap();
//! db.commit().unwrap();
//! assert_eq!(db.get(7).unwrap(), Some(70));
//! ```

pub mod btree;
pub mod device;
pub mod page;
pub mod scan;

pub use btree::Db;
pub use device::{BlockDevice, FileDevice, MemDevice, WriteOp};
pub use page::{Key, Meta, Node, PageId, Value, FIRST_DATA_PAGE, PAGE_SIZE};
pub use scan::{Scan, VerifyReport};

use std::fmt;

/// Errors returned by the storage engine.
#[derive(Debug)]
pub enum Error {
    /// The underlying block device failed.
    Io(std::io::Error),
    /// A page or meta slot failed validation (bad magic, checksum or shape).
    Corrupt(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(err) => write!(f, "i/o error: {err}"),
            Error::Corrupt(msg) => write!(f, "corrupt database: {msg}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(err) => Some(err),
            Error::Corrupt(_) => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Error::Io(err)
    }
}
