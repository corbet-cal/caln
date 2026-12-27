//! 200,000 reminders. Run with `cargo test --release -- --ignored --nocapture`.

use crate::common::*;
use crate::pg::TestPg;
use caln::memory::Memory;
use caln::pg::Pg;
use caln::{Alarm, Clock, EventTimes};
use std::time::Instant;

const N: u64 = 200_000;
const BATCH: u64 = 1_000;

fn run(clock: &mut dyn Clock, name: &str) {
    let now = at("2027-01-01T00:00:00Z");
    let start = Instant::now();
    for first in (0..N).step_by(BATCH as usize) {
        let range = first + 1..=first + BATCH;
        // a month of minutes, so that the planned times are spread
        let events: Vec<EventTimes> = range
            .clone()
            .map(|n| {
                let (day, minute) = (n % 28 + 1, n % 1440);
                let (h, m) = (minute / 60, minute % 60);
                meeting(n, 0, &format!("2027-02-{day:02}T{h:02}:{m:02}:00"))
            })
            .collect();
        clock.put_events(owner(1), &events, now).expect("put");
        let alarms: Vec<Alarm> = range.map(|n| alarm(n, n, before(10))).collect();
        clock.add_reminders(owner(1), &alarms, now).expect("add");
    }
    println!(
        "{name}: {N} events and reminders written in {:?}",
        start.elapsed()
    );
    let start = Instant::now();
    assert!(clock.next_wake().expect("next").is_some());
    println!("{name}: next_wake in {:?}", start.elapsed());
    let start = Instant::now();
    let seen = drain(clock, "2027-04-01T00:00:00Z");
    assert_eq!(seen.len() as u64, N);
    assert!(seen.windows(2).all(|w| w[0] <= w[1]));
    println!(
        "{name}: all taken and confirmed in pages of 500 in {:?}",
        start.elapsed()
    );
}

#[test]
#[ignore]
fn memory() {
    run(&mut Memory::default(), "memory");
}

#[test]
#[ignore]
fn postgres() {
    let server = TestPg::start();
    run(
        &mut Pg::connect(&server.conninfo(), "caln").expect("connect"),
        "postgres",
    );
}
