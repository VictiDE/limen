//! The fuzz runs: fixed seeds by default (quick, the same every run), or
//! for `LIMEN_FUZZ_SECONDS`.

use std::time::{Duration, Instant};

use crate::{generator::Mix, session::Session};

fn env<T: std::str::FromStr>(name: &str) -> Option<T> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

/// Runs episodes on one compositor: `count` of them from `first_seed`, or
/// as many as fit in `LIMEN_FUZZ_SECONDS`. Prints the coverage table.
fn run(name: &str, first_seed: u64, count: u64, steps: usize, mix: Mix) {
    run_with(name, first_seed, count, steps, mix, false);
}

fn run_with(name: &str, first_seed: u64, count: u64, steps: usize, mix: Mix, locked: bool) {
    let _one = crate::session::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let seconds: Option<u64> = env("LIMEN_FUZZ_SECONDS");
    let first_seed = env("LIMEN_FUZZ_SEED").unwrap_or(first_seed);
    let steps = env("LIMEN_FUZZ_STEPS").unwrap_or(steps);
    let mut session = Session::start(name);
    if locked {
        session.lock_for_good();
    }
    let started = Instant::now();
    let mut seed = first_seed;
    loop {
        match seconds {
            Some(s) if started.elapsed() >= Duration::from_secs(s) => break,
            None if seed >= first_seed + count => break,
            _ => {}
        }
        // Every other client is a well-meaning one with bugs: absurd
        // values, but nothing sure to end it.
        let mix = if seed.is_multiple_of(2) {
            mix
        } else {
            Mix {
                absurd: mix.absurd,
                fatal: 0.0,
            }
        };
        session.episode(seed, steps, mix);
        seed += 1;
    }
    let table = session.totals.table();
    eprintln!("{name}: {table}");
    let path = crate::harness::artifacts_dir().join(format!("{name}-coverage.md"));
    let _ = std::fs::create_dir_all(crate::harness::artifacts_dir());
    let _ = std::fs::write(&path, &table);
    let wrong: Vec<String> = session
        .totals
        .wrong_errors
        .iter()
        .map(|(e, trace)| format!("{e:?}\n{trace}"))
        .collect();
    assert!(
        wrong.is_empty(),
        "errors the protocols do not define:\n{}",
        wrong.join("\n")
    );
}

#[test]
fn fuzz_clients() {
    run("fuzz-clients", 1000, 40, 400, Mix::default());
}

#[test]
fn fuzz_clients_hostile() {
    run(
        "fuzz-clients-hostile",
        5000,
        30,
        300,
        Mix {
            absurd: 0.4,
            fatal: 0.03,
        },
    );
}

/// While a lock holds the session, clients fuzz: nothing on screen
/// changes (the lock's picture, every frame), no key reaches them.
#[test]
fn fuzz_clients_while_locked() {
    run_with("fuzz-locked", 9000, 16, 300, Mix::default(), true);
}
