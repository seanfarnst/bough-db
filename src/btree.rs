//! Copy-on-write B-tree over a [`BlockDevice`].
//!
//! # Invariants
//!
//! * Committed pages are never modified in place: an insert copies every
//!   node on the root-to-leaf path into freshly allocated pages.
//! * Internal separators are lower bounds of their right child: all keys in
//!   `children[i]` are below `keys[i]`, and all keys in `children[i + 1]`
//!   are greater than or equal to `keys[i]`.
//! * Leaves and internal nodes always hold keys in strictly increasing order.
//! * A commit writes all new data pages in ascending page-id order, syncs
//!   the device, writes the new meta page to the inactive meta slot, then
//!   syncs again. The meta page never points at pages that are not durable.
//! * The active meta page is the valid slot with the highest generation.

use std::collections::BTreeMap;

use crate::device::BlockDevice;
use crate::page::{
    Key, Meta, Node, PageId, Value, FIRST_DATA_PAGE, INTERNAL_CAPACITY, LEAF_CAPACITY, PAGE_SIZE,
};
use crate::Error;

/// A single-writer handle to a copy-on-write B-tree.
pub struct Db<D: BlockDevice> {
    pub(crate) dev: D,
    pub(crate) committed: Meta,
    pub(crate) meta_slot: u64,
    pub(crate) root: PageId,
    pub(crate) next_page: PageId,
    pub(crate) dirty: BTreeMap<PageId, [u8; PAGE_SIZE]>,
    pub(crate) dirty_tx: bool,
}

enum Insertion {
    Rewritten {
        node: Node,
        old: Option<Value>,
    },
    Split {
        left: Node,
        separator: Key,
        right: Node,
        old: Option<Value>,
    },
}

impl<D: BlockDevice> Db<D> {
    /// Open a database, selecting the newest valid meta slot.
    ///
    /// A missing, torn or corrupted meta slot is ignored; if both slots are
    /// invalid the database starts empty at generation 0.
    pub fn open(mut dev: D) -> Result<Self, Error> {
        let slot0 = Self::read_meta(&mut dev, 0)?;
        let slot1 = Self::read_meta(&mut dev, 1)?;
        let (committed, meta_slot) = match (slot0, slot1) {
            (Some(a), Some(b)) if b.generation > a.generation => (b, 1),
            (Some(a), Some(_)) => (a, 0),
            (Some(a), None) => (a, 0),
            (None, Some(b)) => (b, 1),
            // Fresh database: meta_slot 1 makes the first commit write slot 0.
            (None, None) => (
                Meta {
                    generation: 0,
                    root: 0,
                    next_page: FIRST_DATA_PAGE,
                },
                1,
            ),
        };
        Ok(Self {
            dev,
            committed,
            meta_slot,
            root: committed.root,
            next_page: committed.next_page,
            dirty: BTreeMap::new(),
            dirty_tx: false,
        })
    }

    fn read_meta(dev: &mut D, slot: u64) -> Result<Option<Meta>, Error> {
        let page = dev.read_page(slot)?;
        let meta = match Meta::decode(&page) {
            Ok(meta) => meta,
            Err(_) => return Ok(None),
        };
        let sane = meta.next_page >= FIRST_DATA_PAGE
            && (meta.root == 0
                || (meta.root >= FIRST_DATA_PAGE && meta.root < meta.next_page));
        Ok(if sane { Some(meta) } else { None })
    }

    /// Generation of the last committed transaction.
    pub fn generation(&self) -> u64 {
        self.committed.generation
    }

    /// Page id of the working root (`0` for an empty tree).
    pub fn root_page(&self) -> PageId {
        self.root
    }

    /// Consume the handle and return the underlying device.
    pub fn into_device(self) -> D {
        self.dev
    }

    /// Load a node from the uncommitted page set or from the device.
    pub(crate) fn load_node(&mut self, id: PageId) -> Result<Node, Error> {
        if id == 0 {
            return Err(Error::Corrupt("page id 0 does not hold a node".into()));
        }
        if let Some(page) = self.dirty.get(&id) {
            return Node::decode(page);
        }
        let page = self.dev.read_page(id)?;
        Node::decode(&page)
    }

    fn alloc_node(&mut self, node: &Node) -> Result<PageId, Error> {
        let id = self.next_page;
        self.next_page += 1;
        self.dirty.insert(id, node.encode());
        Ok(id)
    }

    /// Look up `key` in the working tree, including uncommitted inserts.
    pub fn get(&mut self, key: Key) -> Result<Option<Value>, Error> {
        let mut id = self.root;
        while id != 0 {
            match self.load_node(id)? {
                Node::Leaf { entries } => {
                    return Ok(entries
                        .binary_search_by_key(&key, |&(k, _)| k)
                        .ok()
                        .map(|i| entries[i].1));
                }
                Node::Internal { keys, children } => {
                    let idx = keys.partition_point(|&separator| separator <= key);
                    id = children[idx];
                }
            }
        }
        Ok(None)
    }

    /// Insert or overwrite `key` in the working tree.
    ///
    /// Returns the previous value when `key` already existed. The change is
    /// only durable after [`Db::commit`].
    pub fn insert(&mut self, key: Key, value: Value) -> Result<Option<Value>, Error> {
        let saved_root = self.root;
        let saved_next = self.next_page;
        match self.insert_inner(key, value) {
            Ok(old) => {
                self.dirty_tx = true;
                Ok(old)
            }
            Err(err) => {
                // Pages allocated by this call are unreachable; undo them so
                // the invariant "next_page exceeds every allocated page" holds.
                self.root = saved_root;
                self.next_page = saved_next;
                self.dirty.retain(|&id, _| id < saved_next);
                Err(err)
            }
        }
    }

    fn insert_inner(&mut self, key: Key, value: Value) -> Result<Option<Value>, Error> {
        let root = self.root;
        let (new_root, old) = if root == 0 {
            (
                Node::Leaf {
                    entries: vec![(key, value)],
                },
                None,
            )
        } else {
            let node = self.load_node(root)?;
            match self.insert_rec(node, key, value)? {
                Insertion::Rewritten { node, old } => (node, old),
                Insertion::Split {
                    left,
                    separator,
                    right,
                    old,
                } => {
                    let left_id = self.alloc_node(&left)?;
                    let right_id = self.alloc_node(&right)?;
                    (
                        Node::Internal {
                            keys: vec![separator],
                            children: vec![left_id, right_id],
                        },
                        old,
                    )
                }
            }
        };
        let new_root_id = self.alloc_node(&new_root)?;
        self.root = new_root_id;
        Ok(old)
    }

    fn insert_rec(&mut self, node: Node, key: Key, value: Value) -> Result<Insertion, Error> {
        match node {
            Node::Leaf { mut entries } => match entries.binary_search_by_key(&key, |&(k, _)| k) {
                Ok(i) => {
                    let old = entries[i].1;
                    entries[i].1 = value;
                    Ok(Insertion::Rewritten {
                        node: Node::Leaf { entries },
                        old: Some(old),
                    })
                }
                Err(i) => {
                    entries.insert(i, (key, value));
                    if entries.len() <= LEAF_CAPACITY {
                        Ok(Insertion::Rewritten {
                            node: Node::Leaf { entries },
                            old: None,
                        })
                    } else {
                        // Split at the midpoint; the smallest key of the
                        // right leaf becomes the parent separator.
                        let mid = entries.len() / 2;
                        let right_entries = entries.split_off(mid);
                        let separator = right_entries[0].0;
                        Ok(Insertion::Split {
                            left: Node::Leaf { entries },
                            separator,
                            right: Node::Leaf {
                                entries: right_entries,
                            },
                            old: None,
                        })
                    }
                }
            },
            Node::Internal {
                mut keys,
                mut children,
            } => {
                let idx = keys.partition_point(|&separator| separator <= key);
                let child = self.load_node(children[idx])?;
                match self.insert_rec(child, key, value)? {
                    Insertion::Rewritten { node, old } => {
                        let child_id = self.alloc_node(&node)?;
                        children[idx] = child_id;
                        Ok(Insertion::Rewritten {
                            node: Node::Internal { keys, children },
                            old,
                        })
                    }
                    Insertion::Split {
                        left,
                        separator,
                        right,
                        old,
                    } => {
                        let left_id = self.alloc_node(&left)?;
                        let right_id = self.alloc_node(&right)?;
                        children[idx] = left_id;
                        children.insert(idx + 1, right_id);
                        keys.insert(idx, separator);
                        if keys.len() <= INTERNAL_CAPACITY {
                            Ok(Insertion::Rewritten {
                                node: Node::Internal { keys, children },
                                old,
                            })
                        } else {
                            // Internal split: the middle separator moves up,
                            // keeping keys - 1 == children - 1 on both halves.
                            let mid = keys.len() / 2;
                            let up = keys.remove(mid);
                            let right_keys = keys.split_off(mid);
                            let right_children = children.split_off(mid + 1);
                            Ok(Insertion::Split {
                                left: Node::Internal { keys, children },
                                separator: up,
                                right: Node::Internal {
                                    keys: right_keys,
                                    children: right_children,
                                },
                                old,
                            })
                        }
                    }
                }
            }
        }
    }

    /// Discard uncommitted inserts and restore the committed root.
    pub fn abort(&mut self) {
        self.root = self.committed.root;
        self.next_page = self.committed.next_page;
        self.dirty.clear();
        self.dirty_tx = false;
    }

    /// Flush the working tree and advance the committed generation.
    ///
    /// Crash protocol: data pages are written and synced before the inactive
    /// meta slot is updated, so a crash leaves either the old or the new meta
    /// page valid, never a meta page pointing at unwritten pages. Returns the
    /// new generation, or the current one when nothing changed.
    pub fn commit(&mut self) -> Result<u64, Error> {
        if !self.dirty_tx {
            return Ok(self.committed.generation);
        }
        // BTreeMap iteration walks page ids in ascending order.
        for (id, page) in &self.dirty {
            self.dev.write_page(*id, page)?;
        }
        // Barrier 1: every page referenced by the new root is durable.
        self.dev.sync()?;
        let next = Meta {
            generation: self.committed.generation + 1,
            root: self.root,
            next_page: self.next_page,
        };
        let slot = 1 - self.meta_slot;
        self.dev.write_page(slot, &next.encode())?;
        // Barrier 2: the single atomic switch from the old generation to the
        // new one; the previous slot stays valid until overwritten two
        // commits later.
        self.dev.sync()?;
        self.meta_slot = slot;
        self.committed = next;
        self.dirty.clear();
        self.dirty_tx = false;
        Ok(next.generation)
    }
}
