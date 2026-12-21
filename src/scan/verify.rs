//! Structural verification of the working B-tree.
//!
//! [`Db::verify`] walks the reachable tree from the working root and checks
//! the ordering, balance and shape invariants that `encode` relies on. It is
//! intended for crash tests and debugging, not for the hot path.

use std::collections::BTreeSet;

use crate::btree::Db;
use crate::device::BlockDevice;
use crate::page::{Key, Node, PageId};
use crate::Error;

/// Summary returned by a successful [`Db::verify`] pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyReport {
    /// Reachable pages (leaves and internal nodes).
    pub pages: usize,
    /// Total leaf entries.
    pub entries: usize,
    /// Number of edges from the root to any leaf.
    pub leaf_depth: usize,
    pub min_key: Option<Key>,
    pub max_key: Option<Key>,
}

impl<D: BlockDevice> Db<D> {
    /// Check ordering, shape and balance invariants across the reachable
    /// working tree. Returns a [`VerifyReport`] on success.
    pub fn verify(&mut self) -> Result<VerifyReport, Error> {
        let root = self.root_page();
        let mut report = VerifyReport {
            pages: 0,
            entries: 0,
            leaf_depth: 0,
            min_key: None,
            max_key: None,
        };
        if root == 0 {
            return Ok(report);
        }
        let mut visited = BTreeSet::new();
        let (min_key, max_key, leaf_depth) = verify_subtree(self, root, &mut visited, &mut report, 0)?;
        report.min_key = min_key;
        report.max_key = max_key;
        report.leaf_depth = leaf_depth;
        Ok(report)
    }
}

fn verify_subtree<D: BlockDevice>(
    db: &mut Db<D>,
    id: PageId,
    visited: &mut BTreeSet<PageId>,
    report: &mut VerifyReport,
    depth: usize,
) -> Result<(Option<Key>, Option<Key>, usize), Error> {
    if !visited.insert(id) {
        return Err(Error::Corrupt(format!(
            "page {id} is reachable more than once (cycle or shared subtree)"
        )));
    }
    let node = db.load_node(id)?;
    report.pages += 1;
    match node {
        Node::Leaf { entries } => {
            for pair in entries.windows(2) {
                if pair[0].0 >= pair[1].0 {
                    return Err(Error::Corrupt(format!(
                        "leaf page {id}: keys {} and {} are out of order",
                        pair[0].0, pair[1].0
                    )));
                }
            }
            report.entries += entries.len();
            let min = entries.first().map(|&(key, _)| key);
            let max = entries.last().map(|&(key, _)| key);
            Ok((min, max, depth))
        }
        Node::Internal { keys, children } => {
            if children.len() != keys.len() + 1 {
                return Err(Error::Corrupt(format!(
                    "internal page {id}: {} keys but {} children",
                    keys.len(),
                    children.len()
                )));
            }
            for pair in keys.windows(2) {
                if pair[0] >= pair[1] {
                    return Err(Error::Corrupt(format!(
                        "internal page {id}: separators {} and {} are out of order",
                        pair[0], pair[1]
                    )));
                }
            }
            let mut subtree_min: Option<Key> = None;
            let mut subtree_max: Option<Key> = None;
            let mut leaf_depth: Option<usize> = None;
            for (i, &child_id) in children.iter().enumerate() {
                let (child_min, child_max, child_depth) =
                    verify_subtree(db, child_id, visited, report, depth + 1)?;
                match leaf_depth {
                    None => leaf_depth = Some(child_depth),
                    Some(expected) if expected != child_depth => {
                        return Err(Error::Corrupt(format!(
                            "internal page {id}: child {child_id} has leaf depth {child_depth}, expected {expected}"
                        )));
                    }
                    Some(_) => {}
                }
                let (Some(cmin), Some(cmax)) = (child_min, child_max) else {
                    return Err(Error::Corrupt(format!(
                        "internal page {id}: child {child_id} is empty"
                    )));
                };
                if i > 0 && cmin < keys[i - 1] {
                    return Err(Error::Corrupt(format!(
                        "internal page {id}: child {child_id} has key {cmin} below separator {}",
                        keys[i - 1]
                    )));
                }
                if i < keys.len() && cmax >= keys[i] {
                    return Err(Error::Corrupt(format!(
                        "internal page {id}: child {child_id} has key {cmax} at or above separator {}",
                        keys[i]
                    )));
                }
                subtree_min = Some(subtree_min.map_or(cmin, |m| m.min(cmin)));
                subtree_max = Some(subtree_max.map_or(cmax, |m| m.max(cmax)));
            }
            Ok((subtree_min, subtree_max, leaf_depth.unwrap_or(depth)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MemDevice, WriteOp};

    #[test]
    fn verify_accepts_deep_tree_before_and_after_reopen() {
        let mut db = Db::open(MemDevice::new()).unwrap();
        assert_eq!(
            db.verify().unwrap(),
            VerifyReport {
                pages: 0,
                entries: 0,
                leaf_depth: 0,
                min_key: None,
                max_key: None,
            }
        );

        for key in 0..1000u64 {
            db.insert(key, key * 7).unwrap();
        }
        let report = db.verify().unwrap();
        assert_eq!(report.entries, 1000);
        assert!(report.leaf_depth >= 2, "1000 keys must build a multi-level tree");
        assert_eq!(report.min_key, Some(0));
        assert_eq!(report.max_key, Some(999));
        assert!(report.pages > 30);

        assert_eq!(db.commit().unwrap(), 1);
        let device = db.into_device();
        let mut reopened = Db::open(MemDevice::replay(device.log())).unwrap();
        assert_eq!(reopened.verify().unwrap(), report);

        for key in (0..1000u64).step_by(5) {
            reopened.insert(key, key + 1).unwrap();
        }
        let second = reopened.verify().unwrap();
        assert_eq!(second.entries, 1000);
        assert_eq!(second.min_key, Some(0));
        assert_eq!(second.max_key, Some(999));
    }

    #[test]
    fn verify_detects_corrupt_reachable_page() {
        let mut db = Db::open(MemDevice::new()).unwrap();
        for key in 0..50u64 {
            db.insert(key, key).unwrap();
        }
        db.commit().unwrap();
        let device = db.into_device();
        let ops = device.log().to_vec();
        let root = Db::open(MemDevice::replay(&ops)).unwrap().root_page();

        let mut tampered = ops.clone();
        let mut hit = false;
        for op in tampered.iter_mut().rev() {
            if let WriteOp::Write { id, page } = op {
                if *id == root {
                    page[48] ^= 0xff;
                    hit = true;
                    break;
                }
            }
        }
        assert!(hit);

        let mut reopened = Db::open(MemDevice::replay(&tampered)).unwrap();
        let err = reopened.verify().unwrap_err();
        assert!(matches!(err, Error::Corrupt(_)));
    }
}
