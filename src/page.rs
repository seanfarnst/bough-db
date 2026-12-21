//! On-disk layout: 512-byte pages, two meta slots and B-tree nodes.
//!
//! Every page carries a 64-bit FNV-1a checksum, so a torn or corrupted page
//! is rejected on read instead of being interpreted as data.
//!
//! Page 0 and page 1 are meta slots. Pages from [`FIRST_DATA_PAGE`] onwards
//! hold B-tree nodes.

use crate::Error;

pub const PAGE_SIZE: usize = 512;
pub const META_MAGIC: [u8; 8] = *b"BOUGHDB1";
pub const FIRST_DATA_PAGE: u64 = 2;

pub type PageId = u64;
pub type Key = u64;
pub type Value = u64;

const HEADER_SIZE: usize = 24;
const HEADER_KIND: usize = 0;
const HEADER_COUNT: usize = 2;
const CHECKSUM_START: usize = 8;
const CHECKSUM_END: usize = 16;

const KIND_LEAF: u8 = 1;
const KIND_INTERNAL: u8 = 2;

/// Maximum entries in a leaf (30 for 512-byte pages).
pub const LEAF_CAPACITY: usize = (PAGE_SIZE - HEADER_SIZE) / 16;
/// Maximum separators in an internal node (30 for 512-byte pages).
pub const INTERNAL_CAPACITY: usize = (PAGE_SIZE - HEADER_SIZE - 8) / 16;
const CHILDREN_OFFSET: usize = HEADER_SIZE + INTERNAL_CAPACITY * 8;

const META_CHECKSUM_START: usize = 32;
const META_CHECKSUM_END: usize = 40;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn checksum(page: &[u8; PAGE_SIZE], skip_start: usize, skip_end: usize) -> u64 {
    let mut hash = FNV_OFFSET;
    for (i, &byte) in page.iter().enumerate() {
        if i >= skip_start && i < skip_end {
            continue;
        }
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn node_checksum(page: &[u8; PAGE_SIZE]) -> u64 {
    checksum(page, CHECKSUM_START, CHECKSUM_END)
}

fn meta_checksum(page: &[u8; PAGE_SIZE]) -> u64 {
    checksum(page, META_CHECKSUM_START, META_CHECKSUM_END)
}

fn read_u64(page: &[u8; PAGE_SIZE], offset: usize) -> u64 {
    u64::from_le_bytes(page[offset..offset + 8].try_into().unwrap())
}

/// Contents of a meta slot: the commit pointer that ties a generation to a
/// root page and a page high-water mark.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta {
    pub generation: u64,
    pub root: PageId,
    pub next_page: PageId,
}

impl Meta {
    pub fn encode(&self) -> [u8; PAGE_SIZE] {
        let mut page = [0u8; PAGE_SIZE];
        page[0..8].copy_from_slice(&META_MAGIC);
        page[8..16].copy_from_slice(&self.generation.to_le_bytes());
        page[16..24].copy_from_slice(&self.root.to_le_bytes());
        page[24..32].copy_from_slice(&self.next_page.to_le_bytes());
        let sum = meta_checksum(&page);
        page[META_CHECKSUM_START..META_CHECKSUM_END].copy_from_slice(&sum.to_le_bytes());
        page
    }

    /// Decode a meta page, rejecting bad magic or a checksum mismatch.
    pub fn decode(page: &[u8; PAGE_SIZE]) -> Result<Self, Error> {
        if page[0..8] != META_MAGIC[..] {
            return Err(Error::Corrupt("meta page: bad magic".into()));
        }
        let stored = read_u64(page, META_CHECKSUM_START);
        if stored != meta_checksum(page) {
            return Err(Error::Corrupt("meta page: checksum mismatch".into()));
        }
        Ok(Meta {
            generation: read_u64(page, 8),
            root: read_u64(page, 16),
            next_page: read_u64(page, 24),
        })
    }
}

/// A decoded B-tree node.
///
/// Internal separators are lower bounds of their right child: all keys in
/// `children[i]` are strictly below `keys[i]`, and all keys in
/// `children[i + 1]` are greater than or equal to `keys[i]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Leaf {
        entries: Vec<(Key, Value)>,
    },
    Internal {
        keys: Vec<Key>,
        children: Vec<PageId>,
    },
}

impl Node {
    /// Serialize the node into a checksummed page.
    ///
    /// Panics if the node exceeds the page capacity; callers split before
    /// encoding.
    pub fn encode(&self) -> [u8; PAGE_SIZE] {
        let mut page = [0u8; PAGE_SIZE];
        match self {
            Node::Leaf { entries } => {
                assert!(
                    entries.len() <= LEAF_CAPACITY,
                    "leaf holds {} entries, capacity is {LEAF_CAPACITY}",
                    entries.len()
                );
                page[HEADER_KIND] = KIND_LEAF;
                page[HEADER_COUNT..HEADER_COUNT + 2]
                    .copy_from_slice(&(entries.len() as u16).to_le_bytes());
                for (i, (key, value)) in entries.iter().enumerate() {
                    let off = HEADER_SIZE + i * 16;
                    page[off..off + 8].copy_from_slice(&key.to_le_bytes());
                    page[off + 8..off + 16].copy_from_slice(&value.to_le_bytes());
                }
            }
            Node::Internal { keys, children } => {
                assert!(
                    keys.len() <= INTERNAL_CAPACITY,
                    "internal node holds {} keys, capacity is {INTERNAL_CAPACITY}",
                    keys.len()
                );
                assert_eq!(
                    children.len(),
                    keys.len() + 1,
                    "internal node needs exactly keys + 1 children"
                );
                page[HEADER_KIND] = KIND_INTERNAL;
                page[HEADER_COUNT..HEADER_COUNT + 2]
                    .copy_from_slice(&(keys.len() as u16).to_le_bytes());
                for (i, key) in keys.iter().enumerate() {
                    let off = HEADER_SIZE + i * 8;
                    page[off..off + 8].copy_from_slice(&key.to_le_bytes());
                }
                for (i, child) in children.iter().enumerate() {
                    let off = CHILDREN_OFFSET + i * 8;
                    page[off..off + 8].copy_from_slice(&child.to_le_bytes());
                }
            }
        }
        let sum = node_checksum(&page);
        page[CHECKSUM_START..CHECKSUM_END].copy_from_slice(&sum.to_le_bytes());
        page
    }

    /// Decode a node page, validating its checksum, kind, bounds and sorted
    /// keys.
    pub fn decode(page: &[u8; PAGE_SIZE]) -> Result<Self, Error> {
        let stored = read_u64(page, CHECKSUM_START);
        if stored != node_checksum(page) {
            return Err(Error::Corrupt("data page: checksum mismatch".into()));
        }
        let kind = page[HEADER_KIND];
        let count = u16::from_le_bytes([page[HEADER_COUNT], page[HEADER_COUNT + 1]]) as usize;
        match kind {
            KIND_LEAF => {
                if count > LEAF_CAPACITY {
                    return Err(Error::Corrupt(format!(
                        "leaf count {count} exceeds capacity {LEAF_CAPACITY}"
                    )));
                }
                let mut entries: Vec<(Key, Value)> = Vec::with_capacity(count);
                for i in 0..count {
                    let off = HEADER_SIZE + i * 16;
                    let key = read_u64(page, off);
                    let value = read_u64(page, off + 8);
                    if let Some((last, _)) = entries.last() {
                        if *last >= key {
                            return Err(Error::Corrupt(
                                "leaf keys are not strictly increasing".into(),
                            ));
                        }
                    }
                    entries.push((key, value));
                }
                Ok(Node::Leaf { entries })
            }
            KIND_INTERNAL => {
                if count > INTERNAL_CAPACITY {
                    return Err(Error::Corrupt(format!(
                        "internal key count {count} exceeds capacity {INTERNAL_CAPACITY}"
                    )));
                }
                let mut keys: Vec<Key> = Vec::with_capacity(count);
                for i in 0..count {
                    let off = HEADER_SIZE + i * 8;
                    let key = read_u64(page, off);
                    if let Some(last) = keys.last() {
                        if *last >= key {
                            return Err(Error::Corrupt(
                                "internal keys are not strictly increasing".into(),
                            ));
                        }
                    }
                    keys.push(key);
                }
                let mut children: Vec<PageId> = Vec::with_capacity(count + 1);
                for i in 0..=count {
                    let off = CHILDREN_OFFSET + i * 8;
                    children.push(read_u64(page, off));
                }
                Ok(Node::Internal { keys, children })
            }
            other => Err(Error::Corrupt(format!("unknown node kind {other}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_fits_page_size() {
        assert!(HEADER_SIZE + LEAF_CAPACITY * 16 <= PAGE_SIZE);
        assert_eq!(
            CHILDREN_OFFSET + (INTERNAL_CAPACITY + 1) * 8,
            PAGE_SIZE
        );
    }

    #[test]
    fn leaf_and_internal_roundtrip() {
        let leaf = Node::Leaf {
            entries: vec![(1, 10), (5, 50), (9, 90)],
        };
        assert_eq!(Node::decode(&leaf.encode()).unwrap(), leaf);

        let internal = Node::Internal {
            keys: vec![5, 9],
            children: vec![2, 3, 4],
        };
        assert_eq!(Node::decode(&internal.encode()).unwrap(), internal);
    }

    #[test]
    fn checksum_rejects_flipped_byte() {
        let mut page = Node::Leaf {
            entries: vec![(1, 10)],
        }
        .encode();
        page[100] ^= 0x01;
        assert!(matches!(Node::decode(&page), Err(Error::Corrupt(_))));
    }

    #[test]
    fn meta_roundtrip_and_corruption() {
        let meta = Meta {
            generation: 7,
            root: 12,
            next_page: 30,
        };
        let mut page = meta.encode();
        assert_eq!(Meta::decode(&page).unwrap(), meta);
        page[20] ^= 0x80;
        assert!(Meta::decode(&page).is_err());
        assert!(Meta::decode(&[0u8; PAGE_SIZE]).is_err());
    }
}
