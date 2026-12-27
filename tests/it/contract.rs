//! What every keeper does, run on the stand-in and on PostgreSQL.

use crate::common::*;
use crate::pg::TestPg;
use cal::id::{AnyId, CalendarId};
use cal::noun::{Frequency, NewEvent, RecurrenceRule};
use caln::memory::Memory;
use caln::pg::Pg;
use caln::{
    Alarm, CalendarEvent, Change, Clock, Code, EventStatus, EventTimes, Moment, Reference, Trigger,
    When,
};
use serde_json::json;
use std::time::Duration;

macro_rules! on_both {
    ($($name:ident)*) => {
        mod memory {
            use super::*;
            $(#[test] fn $name() { super::$name(&mut Memory::default()) })*
        }
        mod postgres {
            use super::*;
            $(#[test] fn $name() {
                let server = TestPg::start();
                let mut clock = Pg::connect(&server.conninfo(), "caln").expect("connect");
                super::$name(&mut clock)
            })*
        }
    };
}

on_both!(
    due_at_its_time_and_zero_means_the_start
    lease_and_confirmation
    moving_an_event_moves_its_reminders
    a_change_keeps_lease_and_what_was_due
    every_occurrence_once
    a_series_goes_on_past_the_horizon_and_ends
    after_an_outage_oldest_first_in_pages
    the_past_of_a_series_is_not_brought_up
    nine_local_and_the_clock_changes
    owners_see_nothing_of_each_other
    repeated_writes_and_refusals
    forgetting_a_party
    the_roots_nouns
);

fn put(c: &mut dyn Clock, event: EventTimes, now: &str) {
    c.put_events(owner(1), &[event], at(now)).expect("put");
}
fn add(c: &mut dyn Clock, alarm: Alarm, now: &str) {
    c.add_reminders(owner(1), &[alarm], at(now)).expect("add");
}
fn next(c: &mut dyn Clock) -> Option<String> {
    c.next_wake().expect("next").map(|i| i.to_string())
}

fn due_at_its_time_and_zero_means_the_start(c: &mut dyn Clock) {
    assert_eq!(next(c), None);
    // 10:00 in Zurich in winter is 09:00 UTC
    put(
        c,
        meeting(1, 0, "2027-03-01T10:00:00"),
        "2027-02-01T00:00:00Z",
    );
    add(c, alarm(1, 1, before(15)), "2027-02-01T00:00:00Z");
    add(c, alarm(2, 1, before(0)), "2027-02-01T00:00:00Z");
    assert_eq!(next(c).unwrap(), "2027-03-01T08:45:00.000Z");
    assert!(drain(c, "2027-03-01T08:44:59Z").is_empty());
    assert_eq!(drain(c, "2027-03-01T08:45:00Z"), ["2027-03-01T08:45Z"]);
    assert_eq!(drain(c, "2027-03-01T09:00:00Z"), ["2027-03-01T09:00Z"]);
    assert_eq!(next(c), None);
}

fn lease_and_confirmation(c: &mut dyn Clock) {
    put(
        c,
        meeting(1, 0, "2027-03-01T10:00:00"),
        "2027-02-01T00:00:00Z",
    );
    add(c, alarm(1, 1, before(0)), "2027-02-01T00:00:00Z");
    let first = c.take(&ask("2027-03-01T09:00:00Z")).unwrap().due;
    assert_eq!(first.len(), 1);
    assert!(!first[0].missed);
    assert!(c.take(&ask("2027-03-01T09:00:59Z")).unwrap().due.is_empty());
    assert_eq!(next(c).unwrap(), "2027-03-01T09:01:00.000Z");
    // not confirmed: again, under the same key
    let again = c.take(&ask("2027-03-01T09:01:00Z")).unwrap().due;
    assert_eq!(again[0].key, first[0].key);
    let keys = [first[0].key.clone()];
    assert_eq!(c.confirm(&keys).unwrap(), 1);
    assert_eq!(c.confirm(&keys).unwrap(), 0);
    assert!(c.take(&ask("2027-04-01T00:00:00Z")).unwrap().due.is_empty());
    assert_eq!(next(c), None);
}

fn moving_an_event_moves_its_reminders(c: &mut dyn Clock) {
    let now = "2027-02-01T00:00:00Z";
    put(c, meeting(1, 1, "2027-03-01T10:00:00"), now);
    add(c, alarm(1, 1, before(0)), now);
    put(c, meeting(1, 2, "2027-03-02T10:00:00"), now);
    assert_eq!(next(c).unwrap(), "2027-03-02T09:00:00.000Z");
    // a late delivery of the older version changes nothing
    put(c, meeting(1, 1, "2027-03-01T10:00:00"), now);
    assert!(drain(c, "2027-03-01T12:00:00Z").is_empty());
    assert_eq!(drain(c, "2027-03-02T09:00:00Z"), ["2027-03-02T09:00Z"]);
    // the same again is nothing new; a move after the report reports again
    put(c, meeting(1, 2, "2027-03-02T10:00:00"), now);
    assert!(drain(c, "2027-03-02T10:00:00Z").is_empty());
    put(
        c,
        meeting(1, 3, "2027-03-03T10:00:00"),
        "2027-03-02T10:00:00Z",
    );
    assert_eq!(next(c).unwrap(), "2027-03-03T09:00:00.000Z");
    // cancelled, and taken back
    let cancelled =
        json!({"start": "2027-03-03T10:00:00", "timeZone": ZURICH, "status": "cancelled"});
    put(c, event(1, 4, ZURICH, cancelled), "2027-03-02T10:00:00Z");
    assert_eq!(next(c), None);
    put(
        c,
        meeting(1, 5, "2027-03-03T10:00:00"),
        "2027-03-02T10:00:00Z",
    );
    assert_eq!(next(c).unwrap(), "2027-03-03T09:00:00.000Z");
    c.remove_event(owner(1), eid(1)).unwrap();
    assert_eq!(next(c), None);
    // removed stays removed
    put(
        c,
        meeting(1, 9, "2027-03-04T10:00:00"),
        "2027-03-02T10:00:00Z",
    );
    assert!(drain(c, "2027-04-01T00:00:00Z").is_empty());
}

fn a_change_keeps_lease_and_what_was_due(c: &mut dyn Clock) {
    let series = |sequence, extra: &str| {
        let mut json = json!({"start": "2027-03-01T10:00:00", "timeZone": ZURICH,
            "recurrenceRule": {"frequency": "daily", "count": 30}});
        // an added occurrence far off: the event differs, the others do not
        json["recurrenceOverrides"] = json!({ extra: {} });
        event(1, sequence, ZURICH, json)
    };
    put(c, series(0, "2027-06-01T10:00:00"), "2027-03-01T00:00:00Z");
    add(c, alarm(1, 1, before(0)), "2027-03-01T00:00:00Z");
    let held = c.take(&ask("2027-03-01T09:00:00Z")).unwrap().due;
    assert_eq!(held.len(), 1);
    put(c, series(1, "2027-06-02T10:00:00"), "2027-03-01T09:00:10Z");
    // still leased to the first worker
    assert!(c.take(&ask("2027-03-01T09:00:30Z")).unwrap().due.is_empty());
    c.confirm(&[held[0].key.clone()]).unwrap();
    // nobody asks for twenty days, then the event changes: nothing is lost,
    // not even beyond what was written out
    put(c, series(2, "2027-06-03T10:00:00"), "2027-03-21T12:00:00Z");
    let late = drain(c, "2027-03-21T12:00:00Z");
    assert_eq!(late.len(), 20);
    assert_eq!(late[0], "2027-03-02T09:00Z");
    assert_eq!(late[19], "2027-03-21T09:00Z");
}

fn every_occurrence_once(c: &mut dyn Clock) {
    let json = json!({"start": "2027-03-01T10:00:00", "timeZone": ZURICH, "duration": "PT1H",
        "title": "never stored",
        "recurrenceRule": {"frequency": "daily", "count": 5},
        "recurrenceOverrides": {
            "2027-03-02T10:00:00": {"start": "2027-03-02T15:00:00"},
            "2027-03-03T10:00:00": {"excluded": true},
            "2027-03-04T10:00:00": {"status": "cancelled"}}});
    put(c, event(1, 0, ZURICH, json), "2027-02-28T00:00:00Z");
    add(c, alarm(1, 1, before(60)), "2027-02-28T00:00:00Z");
    let first = c.take(&ask("2027-03-02T14:00:00Z")).unwrap().due;
    let got: Vec<_> = first
        .iter()
        .map(|d| (d.key.occurrence.as_str(), d.key.at.to_string()))
        .collect();
    assert_eq!(
        got,
        [
            ("2027-03-01T10:00:00", "2027-03-01T08:00:00.000Z".to_owned()),
            ("2027-03-02T10:00:00", "2027-03-02T13:00:00.000Z".to_owned()),
        ]
    );
    let keys: Vec<_> = first.iter().map(|d| d.key.clone()).collect();
    c.confirm(&keys).unwrap();
    assert_eq!(drain(c, "2027-04-01T00:00:00Z"), ["2027-03-05T08:00Z"]);
    assert_eq!(next(c), None);
}

fn a_series_goes_on_past_the_horizon_and_ends(c: &mut dyn Clock) {
    let json = json!({"start": "2027-03-01T10:00:00", "timeZone": ZURICH,
        "recurrenceRule": {"frequency": "weekly", "until": "2027-05-03T10:00:00"}});
    put(c, event(1, 0, ZURICH, json), "2027-03-01T00:00:00Z");
    add(c, alarm(1, 1, before(0)), "2027-03-01T00:00:00Z");
    // ask only when told to
    let mut seen = Vec::new();
    for _ in 0..100 {
        let Some(wake) = next(c) else { break };
        seen.extend(drain(c, &wake));
    }
    assert_eq!(seen.len(), 10);
    assert_eq!(seen[0], "2027-03-01T09:00Z");
    // 10:00 local is 08:00 UTC once summer time holds
    assert_eq!(seen[9], "2027-05-03T08:00Z");
    assert_eq!(next(c), None);
}

fn after_an_outage_oldest_first_in_pages(c: &mut dyn Clock) {
    let now = "2027-02-01T00:00:00Z";
    for n in 1..=5 {
        put(
            c,
            meeting(n, 0, &format!("2027-03-0{}T10:00:00", 6 - n)),
            now,
        );
        add(c, alarm(n, n, before(0)), now);
    }
    let mut take = ask("2027-03-05T10:00:00Z");
    take.limit = 2;
    take.missed_after = Duration::from_secs(2 * 86_400);
    let mut seen = Vec::new();
    loop {
        let page = c.take(&take).unwrap().due;
        if page.is_empty() {
            break;
        }
        assert!(page.len() <= 2);
        seen.extend(
            page.iter()
                .map(|d| (d.key.at.to_string()[..10].to_owned(), d.missed)),
        );
    }
    let day = |d: u32, missed| (format!("2027-03-0{d}"), missed);
    assert_eq!(
        seen,
        [
            day(1, true),
            day(2, true),
            day(3, true),
            day(4, false),
            day(5, false)
        ]
    );
}

fn the_past_of_a_series_is_not_brought_up(c: &mut dyn Clock) {
    let json = json!({"start": "2027-03-01T10:00:00", "timeZone": ZURICH, "duration": "PT1H",
        "recurrenceRule": {"frequency": "daily"}});
    let now = "2027-03-05T09:30:00Z";
    put(c, event(1, 0, ZURICH, json), now);
    add(c, alarm(1, 1, before(0)), now);
    // the one under way, and nothing before it
    assert_eq!(drain(c, now), ["2027-03-05T09:00Z"]);
    // a single event is reported however late
    put(c, meeting(2, 0, "2027-01-01T10:00:00"), now);
    add(c, alarm(2, 2, before(0)), now);
    let late = c.take(&ask(now)).unwrap().due;
    assert_eq!(late.len(), 1);
    assert!(late[0].missed);
}

fn nine_local_and_the_clock_changes(c: &mut dyn Clock) {
    let now = "2027-01-01T00:00:00Z";
    let whole_day = |n, date: &str, zone: Option<&str>| {
        let mut json = json!({"start": format!("{date}T00:00:00"), "duration": "P1D",
            "showWithoutTime": true});
        if let Some(zone) = zone {
            json["timeZone"] = zone.into();
        }
        event(n, 0, ZURICH, json)
    };
    // floating: read in the zone given; zoned: in its own
    put(c, whole_day(1, "2027-03-28", None), now);
    add(c, alarm(1, 1, on_day(0, 9, 0)), now);
    put(c, whole_day(2, "2027-03-28", Some("America/New_York")), now);
    add(c, alarm(2, 2, on_day(1, 9, 0)), now);
    // 02:30 does not exist on 28 March in Zurich: 03:30, which is 01:30 UTC
    put(c, whole_day(3, "2027-03-28", None), now);
    add(c, alarm(3, 3, on_day(0, 2, 30)), now);
    // 02:30 is there twice on 31 October: the first, still summer time
    put(c, whole_day(4, "2027-10-31", None), now);
    add(c, alarm(4, 4, on_day(0, 2, 30)), now);
    assert_eq!(
        drain(c, "2027-12-01T00:00:00Z"),
        [
            "2027-03-27T13:00Z",
            "2027-03-28T01:30Z",
            "2027-03-28T07:00Z",
            "2027-10-31T00:30Z",
        ]
    );
}

fn owners_see_nothing_of_each_other(c: &mut dyn Clock) {
    let now = "2027-02-01T00:00:00Z";
    put(c, meeting(1, 0, "2027-03-01T10:00:00"), now);
    add(c, alarm(1, 1, before(0)), now);
    let other = owner(2);
    // another owner cannot hang a reminder on it, move it or remove anything
    let refused = c.add_reminders(other, &[alarm(2, 1, before(0))], at(now));
    assert_eq!(refused.unwrap_err().code, Code::NotFound);
    c.remove_reminder(other, rid(1)).unwrap();
    assert_eq!(c.forget(other, &person(7)).unwrap(), 0);
    c.put_events(other, &[meeting(1, 5, "2027-04-01T10:00:00")], at(now))
        .unwrap();
    c.remove_event(other, eid(1)).unwrap();
    let due = c.take(&ask("2027-03-01T09:00:00Z")).unwrap().due;
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].key.owner, owner(1));
    let mut forged = due[0].key.clone();
    forged.owner = other;
    assert_eq!(c.confirm(&[forged]).unwrap(), 0);
    assert_eq!(c.confirm(&[due[0].key.clone()]).unwrap(), 1);
}

fn repeated_writes_and_refusals(c: &mut dyn Clock) {
    let now = "2027-02-01T00:00:00Z";
    put(c, meeting(1, 0, "2027-03-01T10:00:00"), now);
    add(c, alarm(1, 1, before(0)), now);
    add(c, alarm(1, 1, before(0)), now);
    let mut code = |a: &[Alarm]| c.add_reminders(owner(1), a, at(now)).unwrap_err().code;
    assert_eq!(code(&[alarm(1, 1, before(5))]), Code::Conflict);
    // all or nothing: the good one of a bad batch is not added
    assert_eq!(
        code(&[alarm(2, 1, before(5)), alarm(3, 9, before(5))]),
        Code::NotFound
    );
    let mut both = alarm(4, 1, before(0));
    both.rule = Some("cst.ticket.chase".to_owned());
    assert_eq!(code(&[both]), Code::Invalid);
    assert_eq!(code(&[alarm(5, 1, before(367 * 1440))]), Code::Invalid);
    let lost = event(
        2,
        0,
        ZURICH,
        json!({"start": "2027-03-01T10:00:00", "timeZone": "Nowhere/Here"}),
    );
    let error = c.put_events(owner(1), &[lost], at(now)).unwrap_err();
    assert_eq!(error.code, Code::Invalid);
    assert!(!format!("{error:?}").contains("Nowhere"));
    c.remove_reminder(owner(1), rid(1)).unwrap();
    c.remove_reminder(owner(1), rid(1)).unwrap();
    let replay = c.add_reminders(owner(1), &[alarm(1, 1, before(0))], at(now));
    assert_eq!(replay.unwrap_err().code, Code::Conflict);
    assert_eq!(next(c), None);
    let mut none = ask(now);
    none.limit = 0;
    assert_eq!(c.take(&none).unwrap_err().code, Code::Invalid);
}

fn forgetting_a_party(c: &mut dyn Clock) {
    let now = "2027-02-01T00:00:00Z";
    put(c, meeting(1, 0, "2027-03-01T10:00:00"), now);
    let mut to_outsider = alarm(1, 1, before(0));
    to_outsider.to = Some(outsider("anna@example.org"));
    let mut to_rule = alarm(2, 1, before(0));
    to_rule.to = None;
    to_rule.rule = Some("cst.ticket.chase".to_owned());
    to_rule.about = Some(Reference::new("cst", "ticket", AnyId::for_test(42)).unwrap());
    add(c, to_outsider.clone(), now);
    add(c, to_rule.clone(), now);
    let due = c.take(&ask("2027-03-01T09:00:00Z")).unwrap().due;
    assert_eq!(due.len(), 2);
    assert_eq!(due[0].to, to_outsider.to);
    assert_eq!(due[1].about, to_rule.about);
    assert_eq!(due[1].rule, to_rule.rule);
    // neither debug text nor the event names the person
    let seen = format!("{due:?} {to_outsider:?}");
    let Change::ReminderDue { .. } = due[0].change() else {
        panic!("not a reminder");
    };
    let data = due[0].change().data().to_string();
    for text in [seen, data] {
        assert!(!text.contains("anna") && !text.contains("Anna"), "{text}");
    }
    let by_address = outsider("anna@example.org");
    assert_eq!(c.forget(owner(1), &by_address).unwrap(), 1);
    assert_eq!(c.forget(owner(1), &by_address).unwrap(), 0);
    let left = c.take(&ask("2027-03-01T10:00:00Z")).unwrap().due;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].key.reminder, rid(2));
}

fn the_roots_nouns(c: &mut dyn Clock) {
    let now = "2027-02-01T00:00:00Z";
    let mut new = NewEvent::simple(
        "Never stored",
        When::timed(
            at("2027-10-31T01:30:00Z"),
            at("2027-10-31T02:00:00Z"),
            zone(ZURICH),
        )
        .unwrap(),
    );
    let mut noun = CalendarEvent {
        id: eid(1),
        calendar: CalendarId::from(AnyId::for_test(3)),
        uid: "made-up@example.org".to_owned(),
        sequence: 0,
        title: new.title.clone(),
        when: new.when.clone(),
        location: None,
        description: None,
        status: EventStatus::Confirmed,
        free_busy_status: new.free_busy_status,
        organizer: None,
        participants: Vec::new(),
        recurrence_rules: Vec::new(),
    };
    // the second 02:30 of that night stays the second
    put(c, EventTimes::from_event(&noun).unwrap(), now);
    add(
        c,
        alarm(1, 1, Moment::Trigger(Trigger::BeforeStart(0))),
        now,
    );
    assert_eq!(next(c).unwrap(), "2027-10-31T01:30:00.000Z");
    // a series of the noun runs at the same wall-clock time
    new.recurrence_rules = vec![RecurrenceRule {
        frequency: Frequency::Daily,
        interval: None,
        by_day: Vec::new(),
        by_month_day: Vec::new(),
        by_month: Vec::new(),
        count: Some(2),
        until: None,
    }];
    noun.id = eid(2);
    noun.when = When::timed(
        at("2027-03-27T09:00:00Z"),
        at("2027-03-27T10:00:00Z"),
        zone(ZURICH),
    )
    .unwrap();
    noun.recurrence_rules = new.recurrence_rules;
    put(c, EventTimes::from_event(&noun).unwrap(), now);
    add(c, alarm(2, 2, before(0)), now);
    assert_eq!(
        drain(c, "2027-04-01T00:00:00Z"),
        ["2027-03-27T09:00Z", "2027-03-28T08:00Z"]
    );
}
