//! Randomized model-based test: drive the engine with a long sequence of
//! random put/delete/get/flush/compact/reopen operations on a small key
//! space (so collisions, overwrites, and deletes of already-deleted keys
//! are frequent) and check every observable result against a plain
//! `HashMap` reference model that is updated with the exact same
//! operations.
//!
//! Seeds are fixed (not OS-random) so a failure is always reproducible and
//! CI never flakes — but the sequences themselves are still genuinely
//! randomized exploration of the state space, and running several
//! independent seeds with thousands of ops each is what actually catches
//! subtle merge/recency/tombstone bugs that hand-written cases miss.

use minilsm::LsmEngine;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use std::collections::HashMap;
use tempfile::tempdir;

const KEY_SPACE: usize = 64;
const OPS_PER_SEED: usize = 4000;

fn run_seed(seed: u64) {
    let dir = tempdir().unwrap();
    let mut db = LsmEngine::open(dir.path()).unwrap();
    // A small threshold forces frequent flushes (and therefore frequent
    // multi-SSTable reads) over the course of the run, which is exactly
    // the scenario most likely to expose a recency/merge bug.
    db.set_flush_threshold(256);

    let mut model: HashMap<String, Vec<u8>> = HashMap::new();
    let mut rng = ChaCha8Rng::seed_from_u64(seed);

    for step in 0..OPS_PER_SEED {
        let key = format!("key-{}", rng.gen_range(0..KEY_SPACE));

        match rng.gen_range(0..10) {
            // ~50% puts
            0..=4 => {
                let val_len = rng.gen_range(1..32);
                let value: Vec<u8> = (0..val_len).map(|_| rng.gen::<u8>()).collect();
                db.put(key.as_bytes(), &value).unwrap();
                model.insert(key.clone(), value);
            }
            // ~20% deletes
            5..=6 => {
                db.delete(key.as_bytes()).unwrap();
                model.remove(&key);
            }
            // ~20% gets, checked against the model immediately
            7..=8 => {
                let expected = model.get(&key).cloned();
                let actual = db.get(key.as_bytes()).unwrap();
                assert_eq!(
                    actual, expected,
                    "mismatch on get({key}) at step {step} (seed {seed})"
                );
            }
            // ~10% compact
            _ => {
                db.compact().unwrap();
            }
        }
    }

    // Final full sweep over the whole key space.
    for i in 0..KEY_SPACE {
        let key = format!("key-{i}");
        let expected = model.get(&key).cloned();
        let actual = db.get(key.as_bytes()).unwrap();
        assert_eq!(actual, expected, "final mismatch on {key} (seed {seed})");
    }

    // Drop and reopen (simulated restart) partway through, then verify
    // the whole model still matches: this exercises manifest reload + WAL
    // replay together under realistic, randomly-shaped data.
    drop(db);
    let db = LsmEngine::open(dir.path()).unwrap();
    for i in 0..KEY_SPACE {
        let key = format!("key-{i}");
        let expected = model.get(&key).cloned();
        let actual = db.get(key.as_bytes()).unwrap();
        assert_eq!(
            actual, expected,
            "post-restart mismatch on {key} (seed {seed})"
        );
    }
}

#[test]
fn random_put_delete_get_matches_hashmap_reference() {
    for seed in [1u64, 2, 3, 42, 1337, 2024, 999_999] {
        run_seed(seed);
    }
}

/// Same model-based check, but also interleaving restarts *during* the
/// operation sequence (not just at the end), to catch bugs where a flush
/// or compaction that happens right before a restart leaves the engine in
/// a state inconsistent with the model.
#[test]
fn random_ops_with_interleaved_restarts() {
    let dir = tempdir().unwrap();
    let mut db = LsmEngine::open(dir.path()).unwrap();
    db.set_flush_threshold(128);

    let mut model: HashMap<String, Vec<u8>> = HashMap::new();
    let mut rng = StdRng::seed_from_u64(7);

    for step in 0..3000 {
        let key = format!("key-{}", rng.gen_range(0..32));
        match rng.gen_range(0..12) {
            0..=4 => {
                let value = vec![rng.gen::<u8>(); rng.gen_range(1..16)];
                db.put(key.as_bytes(), &value).unwrap();
                model.insert(key.clone(), value);
            }
            5..=6 => {
                db.delete(key.as_bytes()).unwrap();
                model.remove(&key);
            }
            7..=9 => {
                assert_eq!(
                    db.get(key.as_bytes()).unwrap(),
                    model.get(&key).cloned(),
                    "mismatch at step {step}"
                );
            }
            10 => {
                db.compact().unwrap();
            }
            _ => {
                // Simulated restart.
                drop(db);
                db = LsmEngine::open(dir.path()).unwrap();
            }
        }
    }

    for i in 0..32 {
        let key = format!("key-{i}");
        assert_eq!(db.get(key.as_bytes()).unwrap(), model.get(&key).cloned());
    }
}
