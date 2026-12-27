//! Workers at the same time, each with its own connection to PostgreSQL.

use crate::common::*;
use crate::pg::TestPg;
use caln::pg::Pg;
use caln::{Alarm, Clock};
use std::collections::BTreeSet;
use std::sync::{Arc, Barrier};
use std::thread;
use tokio_postgres::NoTls;

const NOW: &str = "2027-02-01T00:00:00Z";
const LATER: &str = "2027-03-01T09:00:00Z";

/// A server with `n` reminders of one event, all due at [`LATER`].
fn seeded(n: u64) -> (TestPg, Pg) {
    let server = TestPg::start();
    // a lock that is never given fails the test instead of hanging it
    let conninfo = format!("{} options='-c statement_timeout=20000'", server.conninfo());
    let mut clock = Pg::connect(&conninfo, "caln").expect("connect");
    let events = [meeting(1, 0, "2027-03-01T10:00:00")];
    clock.put_events(owner(1), &events, at(NOW)).expect("put");
    let alarms: Vec<Alarm> = (1..=n).map(|i| alarm(i, 1, before(0))).collect();
    clock
        .add_reminders(owner(1), &alarms, at(NOW))
        .expect("add");
    (server, clock)
}

#[test]
fn two_workers_never_get_the_same_one() {
    let (server, _clock) = seeded(400);
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let conninfo = server.conninfo();
            thread::spawn(move || {
                let mut clock = Pg::connect(&conninfo, "caln").expect("connect");
                let mut got = Vec::new();
                loop {
                    let mut take = ask(LATER);
                    take.limit = 7;
                    let due = clock.take(&take).expect("take").due;
                    if due.is_empty() {
                        return got;
                    }
                    let keys: Vec<_> = due.into_iter().map(|d| d.key).collect();
                    assert_eq!(clock.confirm(&keys).expect("confirm"), keys.len() as u64);
                    got.extend(keys.into_iter().map(|k| k.reminder));
                }
            })
        })
        .collect();
    let all: Vec<_> = workers
        .into_iter()
        .flat_map(|w| w.join().expect("worker"))
        .collect();
    assert_eq!(all.len(), 400);
    assert_eq!(all.into_iter().collect::<BTreeSet<_>>().len(), 400);
}

#[test]
fn an_entry_held_by_another_transaction_is_passed_over() {
    let (server, mut clock) = seeded(3);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    let holder = rt.block_on(async {
        let (client, connection) = tokio_postgres::connect(&server.conninfo(), NoTls)
            .await
            .expect("connect");
        tokio::spawn(connection);
        client
    });
    let lock = format!(
        "BEGIN; SELECT 1 FROM caln.entry WHERE reminder = '{}' FOR UPDATE",
        rid(1)
    );
    rt.block_on(holder.batch_execute(&lock)).expect("hold");
    let got: Vec<_> = clock.take(&ask(LATER)).expect("take").due;
    let got: Vec<_> = got.iter().map(|d| d.key.reminder).collect();
    assert_eq!(got, [rid(2), rid(3)]);
    rt.block_on(holder.batch_execute("ROLLBACK"))
        .expect("release");
    let rest = clock.take(&ask(LATER)).expect("take").due;
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].key.reminder, rid(1));
}

#[test]
fn the_same_reminder_added_twice_at_once_is_one() {
    let (server, mut clock) = seeded(0);
    let writers: Vec<_> = (0..2)
        .map(|_| {
            let conninfo = server.conninfo();
            thread::spawn(move || {
                let mut clock = Pg::connect(&conninfo, "caln").expect("connect");
                for i in 1..=50 {
                    let one = [alarm(i, 1, before(0))];
                    clock.add_reminders(owner(1), &one, at(NOW)).expect("add");
                }
            })
        })
        .collect();
    for w in writers {
        w.join().expect("writer");
    }
    assert_eq!(drain(&mut clock, LATER).len(), 50);
}

#[test]
fn two_workers_extend_a_series_past_the_horizon_at_once() {
    let server = TestPg::start();
    let conninfo = format!("{} options='-c statement_timeout=20000'", server.conninfo());
    let mut clock = Pg::connect(&conninfo, "caln").expect("connect");
    let series = serde_json::json!({
        "start": "2027-03-01T10:00:00",
        "timeZone": ZURICH,
        "duration": "PT1H",
        "recurrenceRule": {"frequency": "daily", "count": 20}
    });
    let start = "2027-03-01T00:00:00Z";
    clock
        .put_events(owner(1), &[event(1, 0, ZURICH, series)], at(start))
        .expect("put");
    clock
        .add_reminders(owner(1), &[alarm(1, 1, before(0))], at(start))
        .expect("add");
    let barrier = Arc::new(Barrier::new(2));
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let conninfo = conninfo.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let mut clock = Pg::connect(&conninfo, "caln").expect("connect");
                let mut got = Vec::new();
                barrier.wait();
                loop {
                    let mut take = ask("2027-03-25T00:00:00Z");
                    take.limit = 3;
                    let due = clock.take(&take).expect("take").due;
                    if due.is_empty() {
                        return got;
                    }
                    let keys: Vec<_> = due.into_iter().map(|d| d.key).collect();
                    assert_eq!(clock.confirm(&keys).expect("confirm"), keys.len() as u64);
                    got.extend(keys.into_iter().map(|k| (k.occurrence, k.at)));
                }
            })
        })
        .collect();
    let all: Vec<_> = workers
        .into_iter()
        .flat_map(|w| w.join().expect("worker"))
        .collect();
    assert_eq!(all.len(), 20);
    assert_eq!(all.into_iter().collect::<BTreeSet<_>>().len(), 20);
}
