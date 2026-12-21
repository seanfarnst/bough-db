//! Ordered scans over the working tree.
//!
//! [`Db::scan`] and [`Db::range`] return a lazy iterator over `(key, value)`
//! pairs in ascending key order. The iterator walks the copy-on-write tree
//! page by page using a small stack of frames, so it observes uncommitted
//! inserts in the working tree and never loads the whole keyspace at once.

use std::ops::Bound;

use crate::btree::Db;
use crate::device::BlockDevice;
use crate::page::{Key, Node, PageId, Value};
use crate::Error;

pub mod verify;

pub use verify::VerifyReport;

impl<D: BlockDevice> Db<D> {
    /// Iterate over every entry in ascending key order.
    pub fn scan(&mut self) -> Result<Scan<'_, D>, Error> {
        Scan::new(self, Bound::Unbounded, Bound::Unbounded)
    }

    /// Iterate over entries whose keys fall inside the given bounds.
    pub fn range(
        &mut self,
        lower: Bound<Key>,
        upper: Bound<Key>,
    ) -> Result<Scan<'_, D>, Error> {
        Scan::new(self, lower, upper)
    }

    /// Collect every entry in ascending key order.
    pub fn collect(&mut self) -> Result<Vec<(Key, Value)>, Error> {
        self.scan()?.collect()
    }
}

struct Frame {
    node: Node,
    idx: usize,
}

enum Step {
    Descend(PageId),
    Yield((Key, Value)),
    Pop,
    Stop,
}

/// Lazy ordered iterator over a [`Db`]'s working tree.
pub struct Scan<'a, D: BlockDevice> {
    db: &'a mut Db<D>,
    stack: Vec<Frame>,
    lower: Bound<Key>,
    upper: Bound<Key>,
    done: bool,
}

impl<'a, D: BlockDevice> Scan<'a, D> {
    fn new(db: &'a mut Db<D>, lower: Bound<Key>, upper: Bound<Key>) -> Result<Self, Error> {
        let mut scan = Scan {
            db,
            stack: Vec::new(),
            lower,
            upper,
            done: false,
        };
        let root = scan.db.root_page();
        if root == 0 {
            scan.done = true;
        } else {
            scan.descend_to_first_leaf(root)?;
        }
        Ok(scan)
    }

    /// Descend to the leaf that can hold the first key within `lower`.
    fn descend_to_first_leaf(&mut self, root: PageId) -> Result<(), Error> {
        let mut id = root;
        loop {
            let node = self.db.load_node(id)?;
            let (child, resume_idx) = match &node {
                Node::Internal { keys, children } => {
                    let idx = match &self.lower {
                        Bound::Unbounded => 0,
                        Bound::Included(key) | Bound::Excluded(key) => {
                            keys.partition_point(|&separator| separator <= *key)
                        }
                    };
                    // Resume at the child after the one we descend into.
                    (Some(children[idx]), idx + 1)
                }
                Node::Leaf { .. } => (None, 0),
            };
            self.stack.push(Frame {
                node,
                idx: resume_idx,
            });
            match child {
                Some(next) => id = next,
                None => return Ok(()),
            }
        }
    }
}

impl<'a, D: BlockDevice> Iterator for Scan<'a, D> {
    type Item = Result<(Key, Value), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        loop {
            let step = {
                let Some(frame) = self.stack.last_mut() else {
                    self.done = true;
                    return None;
                };
                match &frame.node {
                    Node::Internal { children, .. } => {
                        if frame.idx < children.len() {
                            let child_id = children[frame.idx];
                            frame.idx += 1;
                            Step::Descend(child_id)
                        } else {
                            Step::Pop
                        }
                    }
                    Node::Leaf { entries } => {
                        let mut step = Step::Pop;
                        while frame.idx < entries.len() {
                            let (key, value) = entries[frame.idx];
                            frame.idx += 1;
                            let within_lower = match &self.lower {
                                Bound::Unbounded => true,
                                Bound::Included(low) => key >= *low,
                                Bound::Excluded(low) => key > *low,
                            };
                            if !within_lower {
                                continue;
                            }
                            let past_upper = match &self.upper {
                                Bound::Unbounded => false,
                                Bound::Included(high) => key > *high,
                                Bound::Excluded(high) => key >= *high,
                            };
                            if past_upper {
                                step = Step::Stop;
                                break;
                            }
                            step = Step::Yield((key, value));
                            break;
                        }
                        step
                    }
                }
            };
            match step {
                Step::Descend(child_id) => match self.db.load_node(child_id) {
                    Ok(node) => self.stack.push(Frame { node, idx: 0 }),
                    Err(err) => {
                        self.done = true;
                        return Some(Err(err));
                    }
                },
                Step::Yield(entry) => return Some(Ok(entry)),
                Step::Pop => {
                    self.stack.pop();
                }
                Step::Stop => {
                    self.done = true;
                    return None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemDevice;

    fn seeded() -> Db<MemDevice> {
        let mut db = Db::open(MemDevice::new()).unwrap();
        for k in 0..=80u64 {
            db.insert(k * 2, k * 100).unwrap();
        }
        db.commit().unwrap();
        db.insert(7, 999).unwrap(); // uncommitted odd key
        db
    }

    #[test]
    fn scan_returns_sorted_entries_including_uncommitted() {
        let mut db = seeded();
        let entries = db.collect().unwrap();
        let mut expected: Vec<(u64, u64)> = (0..=80u64).map(|k| (k * 2, k * 100)).collect();
        expected.push((7, 999));
        expected.sort();
        assert_eq!(entries, expected);
    }

    #[test]
    fn range_honours_inclusive_and_exclusive_bounds() {
        let mut db = seeded();
        let got: Vec<(u64, u64)> = db
            .range(Bound::Included(10), Bound::Excluded(20))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            got,
            vec![(10, 500), (12, 600), (14, 700), (16, 800), (18, 900)]
        );

        let got: Vec<(u64, u64)> = db
            .range(Bound::Excluded(10), Bound::Included(16))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(got, vec![(12, 600), (14, 700), (16, 800)]);

        let empty: Vec<(u64, u64)> = db
            .range(Bound::Included(11), Bound::Excluded(12))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(empty.is_empty());

        let above: Vec<(u64, u64)> = db
            .range(Bound::Included(160), Bound::Unbounded)
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(above, vec![(160, 8000)]);
    }

    #[test]
    fn scan_on_empty_tree_yields_nothing() {
        let mut db = Db::open(MemDevice::new()).unwrap();
        assert!(db.collect().unwrap().is_empty());
        let none: Vec<(u64, u64)> = db
            .range(Bound::Included(0), Bound::Unbounded)
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(none.is_empty());
    }
}
