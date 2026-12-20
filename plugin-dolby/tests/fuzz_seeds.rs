//! Every checked-in seed of the `push_packet` fuzz target
//! (`bridge-testkit/fuzz`), replayed through the Dolby plugin's bridge the
//! way the target drives it, under an ordinary `cargo test`: a crash the
//! weekly fuzz run found and that was kept as a seed then fails the test
//! suite of every change, not only the next fuzz run.
//!
//! The only test in this binary: the replay installs a process-wide panic
//! hook (`bridge_testkit::fuzz::replay_seeds`).

#[test]
fn every_push_packet_seed_replays_without_a_panic() {
    bridge_testkit::fuzz::replay_seeds(
        &bridge_testkit::fuzz::seeds_dir(env!("CARGO_MANIFEST_DIR")),
        harletty_dolby_bridge::new_bridge,
        harletty_dolby_bridge::set_log_sink,
    );
}
