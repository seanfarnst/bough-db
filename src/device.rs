//! Block device abstraction: real files and an in-memory device that records
//! every write and sync barrier for crash simulation.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::page::{PageId, PAGE_SIZE};

/// A page-addressed device. A page written with [`BlockDevice::write_page`]
/// only has to be durable once a later [`BlockDevice::sync`] returns.
pub trait BlockDevice {
    /// Read page `id`. Pages that were never written read back as zeros.
    fn read_page(&mut self, id: PageId) -> io::Result<[u8; PAGE_SIZE]>;
    fn write_page(&mut self, id: PageId, page: &[u8; PAGE_SIZE]) -> io::Result<()>;
    /// Flush data and file-size metadata to stable storage.
    fn sync(&mut self) -> io::Result<()>;
}

/// File-backed device used by real databases.
pub struct FileDevice {
    file: File,
}

impl FileDevice {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        Ok(Self { file })
    }

    fn offset(id: PageId) -> io::Result<u64> {
        id.checked_mul(PAGE_SIZE as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "page offset overflow"))
    }
}

impl BlockDevice for FileDevice {
    fn read_page(&mut self, id: PageId) -> io::Result<[u8; PAGE_SIZE]> {
        let mut page = [0u8; PAGE_SIZE];
        self.file.seek(SeekFrom::Start(Self::offset(id)?))?;
        let mut filled = 0;
        while filled < PAGE_SIZE {
            match self.file.read(&mut page[filled..])? {
                0 => break, // past end of file: unwritten page reads as zeros
                n => filled += n,
            }
        }
        Ok(page)
    }

    fn write_page(&mut self, id: PageId, page: &[u8; PAGE_SIZE]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(Self::offset(id)?))?;
        self.file.write_all(page)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.file.sync_all()
    }
}

/// One write or barrier issued to a [`MemDevice`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteOp {
    Write { id: PageId, page: [u8; PAGE_SIZE] },
    Sync,
}

/// In-memory device that logs every write and sync barrier.
///
/// Replaying a prefix of the log with [`MemDevice::replay`] simulates a crash
/// after exactly that many operations: writes in the prefix land, later ones
/// are lost.
#[derive(Clone, Debug, Default)]
pub struct MemDevice {
    pages: BTreeMap<PageId, [u8; PAGE_SIZE]>,
    log: Vec<WriteOp>,
}

impl MemDevice {
    pub fn new() -> Self {
        Self::default()
    }

    /// The full log of writes and syncs issued so far, in order.
    pub fn log(&self) -> &[WriteOp] {
        &self.log
    }

    pub fn take_log(&mut self) -> Vec<WriteOp> {
        std::mem::take(&mut self.log)
    }

    /// Build a fresh device containing only the writes from `ops`.
    pub fn replay(ops: &[WriteOp]) -> Self {
        let mut dev = Self::new();
        for op in ops {
            if let WriteOp::Write { id, page } = op {
                dev.pages.insert(*id, *page);
            }
        }
        dev
    }

    pub fn page(&self, id: PageId) -> Option<&[u8; PAGE_SIZE]> {
        self.pages.get(&id)
    }
}

impl BlockDevice for MemDevice {
    fn read_page(&mut self, id: PageId) -> io::Result<[u8; PAGE_SIZE]> {
        Ok(self.pages.get(&id).copied().unwrap_or([0u8; PAGE_SIZE]))
    }

    fn write_page(&mut self, id: PageId, page: &[u8; PAGE_SIZE]) -> io::Result<()> {
        let page = *page;
        self.pages.insert(id, page);
        self.log.push(WriteOp::Write { id, page });
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        self.log.push(WriteOp::Sync);
        Ok(())
    }
}
