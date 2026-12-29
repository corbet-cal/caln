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
    assert!(clock.take(&ask(LATER)).expect("take").due.is_empty());
    let wake = clock.next_wake().expect("wake").expect("something to do");
    assert!(wake > at(LATER));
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

#[test]
fn pg_deserialized_event_times_body_has_no_title() {
    let server = TestPg::start();
    let mut clock = Pg::connect(&server.conninfo(), "caln").expect("connect");
    let raw = serde_json::json!({
        "id": eid(1),
        "sequence": 0,
        "time": {
            "Series": {
                "floating": ZURICH,
                "members": {
                    "start": "2027-03-01T10:00:00",
                    "timeZone": ZURICH,
                    "duration": "PT1H",
                    "title": "Secret Anna"
                }
            }
        }
    });
    let ev: caln::EventTimes = serde_json::from_value(raw).expect("deserialize");
    clock.put_events(owner(1), &[ev], at(NOW)).expect("put");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let body: String = rt.block_on(async {
        let (client, connection) = tokio_postgres::connect(&server.conninfo(), NoTls)
            .await
            .expect("connect");
        tokio::spawn(connection);
        client
            .query_one("SELECT body FROM caln.event LIMIT 1", &[])
            .await
            .expect("query")
            .get(0)
    });
    assert!(!body.contains("Secret") && !body.contains("Anna"), "{body}");
}

#[test]
fn pg_take_does_not_scan_leased_entries() {
    let server = TestPg::start();
    let mut clock = Pg::connect(&server.conninfo(), "caln").expect("connect");
    for chunk in (0..5_000u64).step_by(1_000) {
        let events: Vec<caln::EventTimes> = (chunk + 1..=chunk + 1_000)
            .map(|n| meeting(n, 0, "2027-02-01T10:00:00"))
            .collect();
        clock.put_events(owner(1), &events, at(NOW)).expect("put");
        let alarms: Vec<Alarm> = (chunk + 1..=chunk + 1_000)
            .map(|n| alarm(n, n, before(0)))
            .collect();
        clock
            .add_reminders(owner(1), &alarms, at(NOW))
            .expect("add");
    }
    let later = ask("2027-03-01T00:00:00Z");
    let mut leased = 0;
    for _ in 0..10 {
        leased += clock.take(&later).expect("take").due.len();
    }
    assert_eq!(leased, 5_000);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let plan = rt.block_on(async {
        let (client, connection) = tokio_postgres::connect(&server.conninfo(), NoTls)
            .await
            .expect("connect");
        tokio::spawn(connection);
        client
            .batch_execute("ANALYZE caln.entry")
            .await
            .expect("analyze");
        let now = later.now.unix_ms();
        let explain = |sql: &'static str| {
            let client = &client;
            async move {
                let rows = client.query(sql, &[&now]).await.expect("explain");
                rows.iter()
                    .map(|r| r.get::<_, String>(0))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        };
        let queue_plan = explain(
            "EXPLAIN (ANALYZE, FORMAT TEXT) \
             SELECT owner, reminder, occurrence, at FROM caln.entry \
             WHERE active AND NOT confirmed AND at <= $1 AND lease_until IS NULL \
             ORDER BY at, owner, reminder, occurrence LIMIT 500 FOR UPDATE SKIP LOCKED",
        )
        .await;
        let leased_plan = explain(
            "EXPLAIN (ANALYZE, FORMAT TEXT) \
             SELECT owner, reminder, occurrence, at FROM caln.entry \
             WHERE active AND NOT confirmed AND lease_until <= $1 AND at <= $1 \
             ORDER BY lease_until, at, owner, reminder, occurrence LIMIT 500 FOR UPDATE SKIP LOCKED",
        )
        .await;
        (queue_plan, leased_plan)
    });
    assert!(
        plan.0.contains("entry_queue") && !plan.0.contains("Rows Removed by Filter"),
        "{}",
        plan.0
    );
    assert!(
        plan.1.contains("entry_leased") && !plan.1.contains("Rows Removed by Filter"),
        "{}",
        plan.1
    );
}

#[test]
fn connect_and_use_inside_tokio_task() {
    let server = TestPg::start();
    for (multi, schema) in [(false, "caln_ct"), (true, "caln_mt")] {
        let rt = if multi {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
        } else {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
        }
        .expect("runtime");
        let conninfo = server.conninfo();
        rt.block_on(async move {
            tokio::spawn(async move {
                for clock in [
                    Box::new(caln::memory::Memory::default()) as Box<dyn Clock>,
                    Box::new(Pg::connect(&conninfo, schema).expect("connect")) as Box<dyn Clock>,
                ] {
                    let mut clock = clock;
                    clock
                        .put_events(owner(1), &[meeting(1, 0, "2027-03-01T10:00:00")], at(NOW))
                        .expect("put");
                    clock
                        .add_reminders(owner(1), &[alarm(1, 1, before(0))], at(NOW))
                        .expect("add");
                    let due = clock.take(&ask(LATER)).expect("take").due;
                    assert_eq!(due.len(), 1);
                    assert!(clock.still_due(&due[0], at(LATER)).expect("still_due"));
                    assert_eq!(clock.confirm(&[due[0].key.clone()]).expect("confirm"), 1);
                    assert!(clock.next_wake().expect("next").is_none());
                    drop(clock);
                }
            })
            .await
            .expect("task");
        });
    }
}

#[test]
fn an_owner_somebody_is_busy_with_does_not_hold_up_the_others() {
    let (server, mut clock) = seeded(1);
    let daily = serde_json::json!({
        "start": "2027-02-01T10:00:00", "timeZone": ZURICH, "duration": "PT1H",
        "recurrenceRule": {"frequency": "daily"},
    });
    let events = [event(1, 0, ZURICH, daily)];
    clock.put_events(owner(2), &events, at(NOW)).expect("put");
    let series = [alarm(9, 1, before(0))];
    clock
        .add_reminders(owner(2), &series, at(NOW))
        .expect("add");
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
    let lock = "BEGIN; SELECT 1 FROM caln.owner_lock WHERE owner IN \
                (SELECT owner FROM caln.reminder WHERE expanded_to < 9223372036854775807) FOR UPDATE";
    rt.block_on(holder.batch_execute(lock)).expect("hold");
    let mut take = ask(LATER);
    take.limit = 500;
    // a wait for the lock would end in the statement timeout
    let due = clock.take(&take).expect("take").due;
    assert!(due.iter().any(|d| d.key.owner == owner(1)));
    // once only what is held is left, it is asked for again soon, but not again and again without a pause
    assert!(clock.take(&take).expect("take").due.is_empty());
    let wake = clock.next_wake().expect("wake").expect("something to do");
    assert!(wake > at(LATER));
    rt.block_on(holder.batch_execute("ROLLBACK"))
        .expect("release");
    let more = clock.take(&take).expect("take").due;
    let report = more.iter().find(|d| d.key.owner == owner(2));
    let report = report.expect("the owner is no longer held");
    // nor does the question before sending wait for whoever is busy with the owner
    let lock = "BEGIN; SELECT 1 FROM caln.owner_lock FOR UPDATE";
    rt.block_on(holder.batch_execute(lock)).expect("hold");
    assert!(clock.still_due(report, at(LATER)).expect("ask"));
}
