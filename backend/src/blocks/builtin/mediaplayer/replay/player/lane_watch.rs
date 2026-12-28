//! Tests only: every lane made by the player named, held weakly, so that a
//! test can tell which of them something still holds (#1939).

use super::Lane;
use std::any::Any;
use std::sync::{Arc, Mutex, Weak};

/// The lanes of one player.
pub type Lanes = Arc<Mutex<Vec<Weak<dyn Any + Send + Sync>>>>;

static WATCHED: Mutex<Vec<(&'static str, Lanes)>> = Mutex::new(Vec::new());

/// Watch the lanes the player of block `block_id` makes from now on. The id is
/// the test's own: it holds for the rest of the process.
pub fn watch(block_id: &'static str) -> Lanes {
    let lanes = Lanes::default();
    let mut watched = WATCHED.lock().unwrap_or_else(|p| p.into_inner());
    watched.push((block_id, Arc::clone(&lanes)));
    lanes
}

/// Note `lane`, when `block_id` is one asked for.
pub(super) fn note(block_id: &str, lane: &Arc<Lane>) {
    let watched = WATCHED.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, lanes)) = watched.iter().find(|(id, _)| *id == block_id) {
        let lane: Arc<dyn Any + Send + Sync> = lane.clone();
        let mut lanes = lanes.lock().unwrap_or_else(|p| p.into_inner());
        lanes.push(Arc::downgrade(&lane));
    }
}
