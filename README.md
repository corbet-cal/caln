# caln: notices to people

<!-- ccid:security:begin (rendered by ccid render; do not edit by hand) -->
**Security and dependencies:** watched by Renovate (with OSV vulnerability alerts); an update is merged only when its tests pass. See the [security policy](SECURITY.md).
<!-- ccid:security:end -->

The clock that says when a reminder of a calendar event is due, and reports it
once. Reminders and the daily and weekly agenda are the work of `caln`; this
first version has the clock only.

It is a library without a clock, thread or network of its own: you pass the
time, ask what is due, send it, confirm it, and ask when to come back.

```rust
use caln::{Alarm, Clock, EventTimes, LocalTime, Moment, Owner, Party, Take, Zone};
use caln::{CalendarEventId, Instant, PersonId, ReminderId, memory::Memory};
use std::time::Duration;

let owner = Owner::Person(PersonId::mint()?);
let now = Instant::parse("2027-03-01T00:00:00Z")?;
let event = serde_json::json!({
    "start": "2027-03-02T10:00:00",
    "timeZone": "Europe/Zurich",
    "duration": "PT1H",
    "recurrenceRule": {"frequency": "weekly", "count": 3}
});
let id = CalendarEventId::mint()?;
let zone = Zone::parse("Europe/Zurich")?;
let times = EventTimes::from_jscalendar(id, 0, zone, event.as_object().unwrap())?;

let mut clock = Memory::default();
clock.put_events(owner, &[times], now)?;
clock.add_reminders(owner, &[Alarm {
    id: ReminderId::mint()?,
    event: id,
    moment: Moment::OnDay { days_before: 1, at: LocalTime::new(9, 0)? },
    to: Some(Party::Person(PersonId::mint()?)),
    rule: None,
    about: None,
}], now)?;

// 9:00 the day before, in the event's zone
let wake = clock.next_wake()?.unwrap();
assert_eq!(wake.to_string(), "2027-03-01T08:00:00.000Z");

let batch = clock.take(&Take {
    now: wake,
    lease: Duration::from_secs(60),
    missed_after: Duration::from_secs(3600),
    limit: 100,
})?;
for due in &batch.due {
    // send it here; then:
    clock.confirm(std::slice::from_ref(&due.key))?;
}
assert_eq!(batch.due.len(), 1);
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Operations

| Operation | What it does |
|---|---|
| `put_events` | adds or changes events; their reminders move with them |
| `remove_event` | removes an event and its reminders |
| `add_reminders` | adds reminders, for a party or for a rule with a reference |
| `remove_reminder` | removes one reminder |
| `forget` | removes the reminders to one party |
| `take` | what is due up to `now`, oldest planned time first, leased to the caller |
| `still_due` | asked right before sending: the lease still holds and nothing was cancelled, moved or forgotten |
| `confirm` | settles reports by their keys |
| `next_wake` | when `take` has something to do again |

`memory::Memory` keeps everything in memory; `pg::Pg` keeps it in PostgreSQL, in
a schema you name. Both behave the same and are tested by the same tests.

## Rules

- A report is delivered at least once. It stays until it is confirmed; while its
  lease runs nobody else gets it.
- Its key is the owner, the reminder, the occurrence and the planned time. An
  event that moves therefore gives a new report, and confirming the old one does
  nothing to it.
- A report overdue by more than your `missed_after` is marked `missed`.
- Single events and fixed instants are reported however late. Of a series,
  occurrences that were over when the reminder was added or the event changed
  are not reported.
- A day's reminder at a wall-clock time is read in the event's zone (the
  floating zone if it has none); a time that the zone skips fires as much later
  as was skipped (02:30 becomes 03:30), and a time that occurs twice fires the
  first time only.
- Every write names its owner and touches nothing of another. `take` and
  `next_wake` serve all owners; each report says whose it is.
- Writes are safe to repeat: events are known by id and `sequence`, reminders by
  id, and a removed id stays removed.
- Stored are ids, times and the recipient. Titles, places and descriptions are
  not taken in; errors, `Debug` output and events name nobody.

## Limits

| | |
|---|---|
| Reports per `take` | 1 to 500 |
| A reminder ahead of its event | at most 366 days |
| Series written out ahead | 8 days; `next_wake` asks for the next stretch |
| Rules and zones | what `calz` can expand; the rest is refused when written |
| Confirmed entries | kept until the reminder is removed |
| A connection to PostgreSQL | not encrypted |

## Tests

`cargo test` needs the PostgreSQL programs `initdb` and `pg_ctl` in `PATH` or in
the folder `CALN_PG_BIN`. `cargo test --release -- --ignored --nocapture` runs
200,000 reminders.

## Licence

LGPL-3.0-only WITH LGPL-3.0-linking-exception; see [LICENSE.md](LICENSE.md).
