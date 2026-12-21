//! Crash tests: replay every prefix of the device write log and check that
//! recovery lands on a state that was fully committed.

use std::collections::BTreeMap;
use std::fs;

use bough_db::{Db, Error, FileDevice, MemDevice, WriteOp};

type Snapshot = BTreeMap<u64, u64>;

fn dump(db: &mut Db<MemDevice>, keys: std::ops::Range<u64>) -> Snapshot {
    let mut out = Snapshot::new();
    for key in keys {
        if let Some(value) = db.get(key).unwrap() {
            out.insert(key, value);
        }
    }
    out
}

#[test]
fn crash_at_every_write_recovers_a_committed_state() {
    let mut db = Db::open(MemDevice::new()).unwrap();
    let probe = 0..120u64;

    let mut history: Vec<(u64, Snapshot)> = vec![(0, Snapshot::new())];
    let mut expected = Snapshot::new();

    // Generation 1: enough keys to split the root leaf into an internal root.
    for key in 0..40u64 {
        db.insert(key, key * 10).unwrap();
        expected.insert(key, key * 10);
    }
    history.push((db.commit().unwrap(), expected.clone()));

    // Generation 2: overwrite boundary keys and add more leaves.
    for key in 30..70u64 {
        db.insert(key, key * 10 + 1).unwrap();
        expected.insert(key, key * 10 + 1);
    }
    history.push((db.commit().unwrap(), expected.clone()));

    // Generation 3: scattered overwrites only.
    for key in (0..70u64).step_by(3) {
        db.insert(key, key * 3 + 9).unwrap();
        expected.insert(key, key * 3 + 9);
    }
    history.push((db.commit().unwrap(), expected.clone()));

    let device = db.into_device();
    let ops = device.log().to_vec();
    assert_eq!(
        ops.iter().filter(|op| matches!(op, WriteOp::Sync)).count(),
        6,
        "each commit must issue exactly two sync barriers"
    );

    for prefix_len in 0..=ops.len() {
        let crashed = MemDevice::replay(&ops[..prefix_len]);
        let mut recovered = Db::open(crashed).unwrap();
        let state = dump(&mut recovered, probe.clone());
        let generation = recovered.generation();
        let matched = history
            .iter()
            .any(|(gen, snapshot)| *gen == generation && *snapshot == state);
        assert!(
            matched,
            "crash after {prefix_len}/{} ops: generation {generation} does not match a committed snapshot",
            ops.len()
        );
    }
}

#[test]
fn corrupt_newest_meta_falls_back_to_previous_generation() {
    let mut db = Db::open(MemDevice::new()).unwrap();
    db.insert(1, 10).unwrap();
    let first = db.commit().unwrap();
    db.insert(2, 20).unwrap();
    let second = db.commit().unwrap();
    assert_eq!((first, second), (1, 2));
    let device = db.into_device();
    let ops = device.log().to_vec();

    // Meta slot 0 holds generation 1, slot 1 holds generation 2.
    let mut tampered = ops.clone();
    let mut flipped = false;
    for op in tampered.iter_mut().rev() {
        if let WriteOp::Write { id: 1, page } = op {
            page[40] ^= 0x5a;
            flipped = true;
            break;
        }
    }
    assert!(flipped);

    let crashed = MemDevice::replay(&tampered);
    let mut recovered = Db::open(crashed).unwrap();
    assert_eq!(recovered.generation(), 1);
    assert_eq!(recovered.get(1).unwrap(), Some(10));
    assert_eq!(recovered.get(2).unwrap(), None);

    // The corrupted slot is reused by the next commit.
    recovered.insert(3, 30).unwrap();
    assert_eq!(recovered.commit().unwrap(), 2);
    assert_eq!(recovered.get(3).unwrap(), Some(30));
}

#[test]
fn torn_newest_meta_write_keeps_previous_generation() {
    let mut db = Db::open(MemDevice::new()).unwrap();
    db.insert(1, 10).unwrap();
    db.commit().unwrap();
    db.insert(2, 20).unwrap();
    db.commit().unwrap();
    let device = db.into_device();
    let ops = device.log().to_vec();

    let meta_write = ops
        .iter()
        .rposition(|op| matches!(op, WriteOp::Write { id: 1, .. }))
        .expect("newest meta slot was written");
    let mut torn_ops = ops[..=meta_write].to_vec();
    if let Some(WriteOp::Write { page, .. }) = torn_ops.last_mut() {
        // Only the first 24 bytes reached the disk before the crash; the
        // next_page field and checksum were never written.
        for byte in &mut page[24..] {
            *byte = 0;
        }
    }

    let crashed = MemDevice::replay(&torn_ops);
    let mut recovered = Db::open(crashed).unwrap();
    assert_eq!(recovered.generation(), 1);
    assert_eq!(recovered.get(1).unwrap(), Some(10));
    assert_eq!(recovered.get(2).unwrap(), None);
}

#[test]
fn corrupt_reachable_page_is_detected() {
    let mut db = Db::open(MemDevice::new()).unwrap();
    for key in 0..100u64 {
        db.insert(key, key).unwrap();
    }
    db.commit().unwrap();
    let device = db.into_device();
    let ops = device.log().to_vec();
    let root = Db::open(MemDevice::replay(&ops)).unwrap().root_page();

    let mut tampered = ops.clone();
    let mut flipped = false;
    for op in tampered.iter_mut().rev() {
        if let WriteOp::Write { id, page } = op {
            if *id == root {
                page[100] ^= 0x01;
                flipped = true;
                break;
            }
        }
    }
    assert!(flipped);

    let mut recovered = Db::open(MemDevice::replay(&tampered)).unwrap();
    assert!(matches!(recovered.get(0), Err(Error::Corrupt(_))));
}

#[test]
fn deep_tree_splits_internal_nodes_and_persists() {
    let mut db = Db::open(MemDevice::new()).unwrap();
    const N: u64 = 1000;
    for key in 0..N {
        db.insert(key, key + 1).unwrap();
    }
    assert_eq!(db.commit().unwrap(), 1);
    let device = db.into_device();

    let mut db = Db::open(MemDevice::replay(device.log())).unwrap();
    for key in 0..N {
        assert_eq!(db.get(key).unwrap(), Some(key + 1));
    }
    assert_eq!(db.get(N).unwrap(), None);

    for key in (0..N).step_by(2) {
        assert_eq!(db.insert(key, key + 100).unwrap(), Some(key + 1));
    }
    assert_eq!(db.commit().unwrap(), 2);
    let device = db.into_device();

    let mut db = Db::open(MemDevice::replay(device.log())).unwrap();
    assert_eq!(db.generation(), 2);
    for key in 0..N {
        let want = if key % 2 == 0 { key + 100 } else { key + 1 };
        assert_eq!(db.get(key).unwrap(), Some(want));
    }
}

#[test]
fn file_backed_database_survives_reopen() {
    let path = std::env::temp_dir().join(format!(
        "bough-db-test-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_file(&path);

    {
        let mut db = Db::open(FileDevice::open(&path).unwrap()).unwrap();
        assert_eq!(db.get(5).unwrap(), None);
        assert_eq!(db.commit().unwrap(), 0, "no-op commit keeps generation 0");
        for key in 0..25u64 {
            db.insert(key, key * 2).unwrap();
        }
        assert_eq!(db.commit().unwrap(), 1);

        db.insert(100, 1000).unwrap();
        db.abort();
        assert_eq!(db.get(100).unwrap(), None);

        assert_eq!(db.insert(5, 55).unwrap(), Some(10));
        assert_eq!(db.insert(5, 56).unwrap(), Some(55));
        assert_eq!(db.commit().unwrap(), 2);
    }

    {
        let mut db = Db::open(FileDevice::open(&path).unwrap()).unwrap();
        assert_eq!(db.generation(), 2);
        for key in 0..25u64 {
            let want = if key == 5 { 56 } else { key * 2 };
            assert_eq!(db.get(key).unwrap(), Some(want));
        }
        assert_eq!(db.get(100).unwrap(), None);
        assert_eq!(db.get(999).unwrap(), None);
    }

    let _ = fs::remove_file(&path);
}
