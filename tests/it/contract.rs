//! What every keeper does, run on the stand-in and on PostgreSQL.

use crate::common::*;
use crate::pg::TestPg;
use cal::convention::external::External;
use cal::id::{AnyId, CalendarId, MailboxId};
use cal::noun::{Frequency, NewEvent, RecurrenceRule};
use caln::memory::Memory;
use caln::pg::Pg;
use caln::{
    Actor, Alarm, CalendarEvent, Cause, Clock, Code, EventStatus, EventTimes, Moment, Owner,
    Reference, Trigger, When,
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
    confirm_twice_and_after_lease_went_to_another
    moving_an_event_moves_its_reminders
    event_moved_after_its_reminder_was_taken
    a_change_keeps_lease_and_what_was_due
    every_occurrence_once
    a_series_goes_on_past_the_horizon_and_ends
    after_an_outage_oldest_first_in_pages
    week_outage_on_daily_series_in_pages
    the_past_of_a_series_is_not_brought_up
    nine_local_and_the_clock_changes
    day_reminder_in_skipped_and_repeated_hour_of_series
    owners_see_nothing_of_each_other
    two_owners_with_the_same_event_id
    lower_sequence_update_is_ignored_including_while_leased
    repeated_writes_and_refusals
    forgetting_a_party
    the_roots_nouns
    remove_reminder_before_delayed_add
    cancel_at_same_sequence_survives_replay
    move_away_and_back_preserves_lease
    still_due_rechecks_cancel_and_forget
    single_event_becoming_recurring_keeps_occurrence
    retry_after_lease_expiry_keeps_envelope_id
    unplaced_override_keeps_subsequent_days
    on_day_after_finished_occurrence_is_not_reported
    daily_series_at_second_repeated_hour
    subsecond_recurring_event_not_truncated
    before_start_clamps_to_year_zero_midnight
    deserialized_event_times_strips_title_and_hides_debug
    two_owners_payloads_distinct_and_carry_missed
    lease_starts_after_extending_stale_series
    leased_overdue_entries_skipped_in_take
    a_series_that_cannot_be_placed_does_not_keep_the_clock_awake
    only_the_holder_of_the_lease_may_send
    an_occurrence_cancelled_at_the_same_sequence_stays_cancelled
    a_series_unplaceable_from_the_first_look_is_tried_again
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
    assert_eq!(next(c).unwrap(), "2027-03-01T09:00:00.000Z");
    assert!(drain(c, "2027-03-01T08:59:59Z").is_empty());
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
    let data = due[0].data().to_string();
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

fn confirm_twice_and_after_lease_went_to_another(c: &mut dyn Clock) {
    let now = "2027-02-01T00:00:00Z";
    put(c, meeting(1, 0, "2027-03-01T10:00:00"), now);
    add(c, alarm(1, 1, before(0)), now);
    let first = c.take(&ask("2027-03-01T09:00:00Z")).unwrap().due;
    assert_eq!(first.len(), 1);
    assert!(c.take(&ask("2027-03-01T09:00:59Z")).unwrap().due.is_empty());
    assert_eq!(next(c).unwrap(), "2027-03-01T09:01:00.000Z");
    // lease ends while worker 1 still works: worker 2 gets the same key
    let second = c.take(&ask("2027-03-01T09:01:00Z")).unwrap().due;
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].key, first[0].key);
    assert_eq!(next(c).unwrap(), "2027-03-01T09:02:00.000Z");
    assert!(c.take(&ask("2027-03-01T09:01:30Z")).unwrap().due.is_empty());
    let k = first[0].key.clone();
    assert_eq!(c.confirm(&[k.clone(), k]).unwrap(), 1);
    assert_eq!(next(c), None);
    assert_eq!(c.confirm(&[second[0].key.clone()]).unwrap(), 0);
    assert!(c.take(&ask("2027-03-01T09:05:00Z")).unwrap().due.is_empty());
    // lease expires with nobody else taking it; confirming late still settles it once
    put(c, meeting(2, 0, "2027-03-01T10:00:00"), now);
    add(c, alarm(2, 2, before(0)), now);
    let late = c.take(&ask("2027-03-01T09:00:00Z")).unwrap().due;
    assert_eq!(late.len(), 1);
    assert_eq!(next(c).unwrap(), "2027-03-01T09:01:00.000Z");
    assert_eq!(c.confirm(&[late[0].key.clone()]).unwrap(), 1);
    assert_eq!(c.confirm(&[late[0].key.clone()]).unwrap(), 0);
    assert_eq!(next(c), None);
    assert!(c.take(&ask("2027-03-01T09:05:00Z")).unwrap().due.is_empty());
}

fn event_moved_after_its_reminder_was_taken(c: &mut dyn Clock) {
    let now = "2027-02-01T00:00:00Z";
    put(c, meeting(1, 0, "2027-03-01T10:00:00"), now);
    add(c, alarm(1, 1, before(0)), now);
    let old = c.take(&ask("2027-03-01T09:00:00Z")).unwrap().due;
    assert_eq!(old.len(), 1);
    put(
        c,
        meeting(1, 1, "2027-03-01T11:00:00"),
        "2027-03-01T09:00:10Z",
    );
    assert_eq!(next(c).unwrap(), "2027-03-01T10:00:00.000Z");
    assert_eq!(c.confirm(&[old[0].key.clone()]).unwrap(), 0);
    assert!(c.take(&ask("2027-03-01T09:01:00Z")).unwrap().due.is_empty());
    let moved = c.take(&ask("2027-03-01T10:00:00Z")).unwrap().due;
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].key.at, at("2027-03-01T10:00:00.000Z"));
    assert_eq!(c.confirm(&[moved[0].key.clone()]).unwrap(), 1);
    assert_eq!(next(c), None);

    // same for one occurrence of a recurring series
    let series = json!({"start": "2027-03-01T10:00:00", "timeZone": ZURICH, "duration": "PT1H",
        "recurrenceRule": {"frequency": "daily", "count": 3}});
    put(c, event(2, 0, ZURICH, series), "2027-03-01T00:00:00Z");
    add(c, alarm(2, 2, before(0)), "2027-03-01T00:00:00Z");
    let old_occ = c.take(&ask("2027-03-01T09:00:00Z")).unwrap().due;
    assert_eq!(old_occ.len(), 1);
    assert_eq!(old_occ[0].key.occurrence, "2027-03-01T10:00:00");
    let moved_series = json!({"start": "2027-03-01T10:00:00", "timeZone": ZURICH,
        "duration": "PT1H",
        "recurrenceRule": {"frequency": "daily", "count": 3},
        "recurrenceOverrides": {"2027-03-01T10:00:00": {"start": "2027-03-01T12:00:00"}}});
    put(c, event(2, 1, ZURICH, moved_series), "2027-03-01T09:00:10Z");
    assert_eq!(c.confirm(&[old_occ[0].key.clone()]).unwrap(), 0);
    let moved_occ = c.take(&ask("2027-03-01T11:00:00Z")).unwrap().due;
    assert_eq!(moved_occ.len(), 1);
    assert_eq!(moved_occ[0].key.occurrence, "2027-03-01T10:00:00");
    assert_eq!(moved_occ[0].key.at, at("2027-03-01T11:00:00.000Z"));
    assert_eq!(c.confirm(&[moved_occ[0].key.clone()]).unwrap(), 1);
}

fn week_outage_on_daily_series_in_pages(c: &mut dyn Clock) {
    let json = json!({"start": "2027-03-01T10:00:00", "timeZone": ZURICH, "duration": "PT1H",
        "recurrenceRule": {"frequency": "daily"}});
    put(c, event(1, 0, ZURICH, json), "2027-03-01T00:00:00Z");
    add(c, alarm(1, 1, before(0)), "2027-03-01T00:00:00Z");
    assert_eq!(drain(c, "2027-03-01T09:00:00Z"), ["2027-03-01T09:00Z"]);
    // ten-day outage crosses the eight-day expansion horizon
    let mut take = ask("2027-03-11T12:00:00Z");
    take.limit = 3;
    take.missed_after = Duration::from_secs(3 * 86_400);
    let mut sizes = Vec::new();
    let mut seen = Vec::new();
    loop {
        let batch = c.take(&take).unwrap();
        assert!(batch.unplaced.is_empty());
        if batch.due.is_empty() {
            break;
        }
        sizes.push(batch.due.len());
        let keys: Vec<_> = batch.due.iter().map(|d| d.key.clone()).collect();
        assert_eq!(c.confirm(&keys).unwrap(), keys.len() as u64);
        seen.extend(
            batch
                .due
                .iter()
                .map(|d| (d.key.at.to_string().replace(":00.000Z", "Z"), d.missed)),
        );
    }
    assert_eq!(sizes, [3, 3, 3, 1]);
    let expected: Vec<_> = (2..=11)
        .map(|d| (format!("2027-03-{d:02}T09:00Z"), d <= 8))
        .collect();
    assert_eq!(seen, expected);
    assert_eq!(next(c).unwrap(), "2027-03-12T09:00:00.000Z");
}

fn day_reminder_in_skipped_and_repeated_hour_of_series(c: &mut dyn Clock) {
    let now = "2027-01-01T00:00:00Z";
    let daily_all_day = |n, start: &str, count: u64| {
        let json = json!({"start": format!("{start}T00:00:00"), "duration": "P1D",
            "showWithoutTime": true,
            "recurrenceRule": {"frequency": "daily", "count": count}});
        event(n, 0, ZURICH, json)
    };
    put(c, daily_all_day(1, "2027-03-27", 3), now);
    add(c, alarm(1, 1, on_day(0, 2, 30)), now);
    // 02:30 on 28 March is skipped in Zurich and fires at 03:30 CEST (01:30 UTC)
    assert_eq!(
        drain(c, "2027-04-01T00:00:00Z"),
        [
            "2027-03-27T01:30Z",
            "2027-03-28T01:30Z",
            "2027-03-29T00:30Z",
        ]
    );
    put(c, daily_all_day(2, "2027-10-30", 3), now);
    add(c, alarm(2, 2, on_day(0, 2, 30)), now);
    // 02:30 on 31 October occurs twice and fires only at the first (00:30 UTC)
    assert_eq!(
        drain(c, "2027-11-05T00:00:00Z"),
        [
            "2027-10-30T00:30Z",
            "2027-10-31T00:30Z",
            "2027-11-01T01:30Z",
        ]
    );
    // days_before: 1 landing on each clock-change day
    put(c, daily_all_day(3, "2027-03-29", 1), now);
    add(c, alarm(3, 3, on_day(1, 2, 30)), now);
    put(c, daily_all_day(4, "2027-11-01", 1), now);
    add(c, alarm(4, 4, on_day(1, 2, 30)), now);
    assert_eq!(
        drain(c, "2027-12-01T00:00:00Z"),
        ["2027-03-28T01:30Z", "2027-10-31T00:30Z"]
    );
    assert_eq!(next(c), None);
}

fn lower_sequence_update_is_ignored_including_while_leased(c: &mut dyn Clock) {
    let now = "2027-02-01T00:00:00Z";
    put(c, meeting(1, 2, "2027-03-02T10:00:00"), now);
    add(c, alarm(1, 1, before(0)), now);
    put(c, meeting(1, 1, "2027-03-01T10:00:00"), now);
    assert_eq!(next(c).unwrap(), "2027-03-02T09:00:00.000Z");
    let held = c.take(&ask("2027-03-02T09:00:00Z")).unwrap().due;
    assert_eq!(held.len(), 1);
    put(
        c,
        meeting(1, 0, "2027-03-05T10:00:00"),
        "2027-03-02T09:00:10Z",
    );
    assert!(c.take(&ask("2027-03-02T09:00:30Z")).unwrap().due.is_empty());
    assert_eq!(c.confirm(&[held[0].key.clone()]).unwrap(), 1);
    // out-of-order updates in one batch keep the higher sequence
    c.put_events(
        owner(1),
        &[
            meeting(2, 5, "2027-03-05T10:00:00"),
            meeting(2, 3, "2027-03-03T10:00:00"),
        ],
        at(now),
    )
    .unwrap();
    add(c, alarm(2, 2, before(0)), now);
    assert_eq!(next(c).unwrap(), "2027-03-05T09:00:00.000Z");
}

fn two_owners_with_the_same_event_id(c: &mut dyn Clock) {
    let now = "2027-02-01T00:00:00Z";
    let first = owner(1);
    let second = owner(2);
    let mailbox = Owner::Mailbox(MailboxId::from(AnyId::for_test(3)));
    for (who, start) in [
        (first, "2027-03-01T10:00:00"),
        (second, "2027-03-01T11:00:00"),
        (mailbox, "2027-03-01T12:00:00"),
    ] {
        c.put_events(who, &[meeting(1, 0, start)], at(now)).unwrap();
        c.add_reminders(who, &[alarm(1, 1, before(0))], at(now))
            .unwrap();
    }
    let due = c.take(&ask("2027-03-01T12:00:00Z")).unwrap().due;
    let got: Vec<_> = due
        .iter()
        .map(|d| (d.key.owner, d.key.at.to_string().replace(":00.000Z", "Z")))
        .collect();
    assert_eq!(
        got,
        [
            (first, "2027-03-01T09:00Z".to_owned()),
            (second, "2027-03-01T10:00Z".to_owned()),
            (mailbox, "2027-03-01T11:00Z".to_owned()),
        ]
    );
    assert_eq!(c.confirm(&[due[0].key.clone()]).unwrap(), 1);
    let still_open = c.take(&ask("2027-03-01T12:01:00Z")).unwrap().due;
    let open_owners: Vec<_> = still_open.iter().map(|d| d.key.owner).collect();
    assert_eq!(open_owners, [second, mailbox]);
    c.put_events(
        second,
        &[meeting(1, 1, "2027-03-01T14:00:00")],
        at("2027-03-01T12:01:10Z"),
    )
    .unwrap();
    c.remove_event(mailbox, eid(1)).unwrap();
    assert_eq!(c.forget(mailbox, &person(7)).unwrap(), 0);
    assert_eq!(drain(c, "2027-03-02T00:00:00Z"), ["2027-03-01T13:00Z"]);
    assert_eq!(next(c), None);
}

fn remove_reminder_before_delayed_add(c: &mut dyn Clock) {
    let now = "2027-02-01T00:00:00Z";
    put(c, meeting(1, 0, "2027-03-01T10:00:00"), now);
    c.remove_reminder(owner(1), rid(1)).unwrap();
    let res = c.add_reminders(owner(1), &[alarm(1, 1, before(0))], at(now));
    assert_eq!(res.unwrap_err().code, Code::Conflict);
    assert!(drain(c, "2027-04-01T00:00:00Z").is_empty());
    assert_eq!(next(c), None);
}

fn cancel_at_same_sequence_survives_replay(c: &mut dyn Clock) {
    let now = "2027-02-01T00:00:00Z";
    let cancelled = json!({
        "start": "2027-03-01T10:00:00",
        "timeZone": ZURICH,
        "duration": "PT1H",
        "status": "cancelled"
    });
    put(c, meeting(1, 0, "2027-03-01T10:00:00"), now);
    add(c, alarm(1, 1, before(0)), now);
    put(c, event(1, 0, ZURICH, cancelled.clone()), now);
    assert_eq!(next(c), None);
    // replay the active version at the same sequence: cancellation holds
    put(c, meeting(1, 0, "2027-03-01T10:00:00"), now);
    assert_eq!(next(c), None);
    assert!(drain(c, "2027-04-01T00:00:00Z").is_empty());
    // higher sequence uncancels
    put(c, meeting(1, 1, "2027-03-01T10:00:00"), now);
    assert_eq!(next(c).unwrap(), "2027-03-01T09:00:00.000Z");

    // out-of-order at same sequence: cancel first, active second
    put(c, event(2, 0, ZURICH, cancelled), now);
    add(c, alarm(2, 2, before(0)), now);
    put(c, meeting(2, 0, "2027-03-01T10:00:00"), now);
    assert_eq!(drain(c, "2027-04-01T00:00:00Z"), ["2027-03-01T09:00Z"]);
}

fn move_away_and_back_preserves_lease(c: &mut dyn Clock) {
    let now = "2027-02-01T00:00:00Z";
    put(c, meeting(1, 0, "2027-03-01T10:00:00"), now);
    add(c, alarm(1, 1, before(0)), now);
    let first = c.take(&ask("2027-03-01T09:00:00Z")).unwrap().due;
    assert_eq!(first.len(), 1);
    put(
        c,
        meeting(1, 1, "2027-03-01T11:00:00"),
        "2027-03-01T09:00:10Z",
    );
    put(
        c,
        meeting(1, 2, "2027-03-01T10:00:00"),
        "2027-03-01T09:00:20Z",
    );
    // Worker A's lease runs until 09:01:00Z
    assert!(c.take(&ask("2027-03-01T09:00:30Z")).unwrap().due.is_empty());
    let second = c.take(&ask("2027-03-01T09:01:00Z")).unwrap().due;
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].key, first[0].key);
    assert_eq!(second[0].envelope_id, first[0].envelope_id);
}

fn still_due_rechecks_cancel_and_forget(c: &mut dyn Clock) {
    const CHECK: &str = "2027-03-01T09:00:30Z";
    let now = "2027-02-01T00:00:00Z";
    put(c, meeting(1, 0, "2027-03-01T10:00:00"), now);
    add(c, alarm(1, 1, before(0)), now);
    put(c, meeting(2, 0, "2027-03-01T10:00:00"), now);
    let mut to_outsider = alarm(2, 2, before(0));
    to_outsider.to = Some(outsider("anna@example.org"));
    add(c, to_outsider, now);
    put(c, meeting(3, 0, "2027-03-01T10:00:00"), now);
    add(c, alarm(3, 3, before(0)), now);

    let due = c.take(&ask("2027-03-01T09:00:00Z")).unwrap().due;
    assert_eq!(due.len(), 3);
    for d in &due {
        assert!(c.still_due(d, at(CHECK)).unwrap());
    }
    let d1 = due.iter().find(|d| d.key.reminder == rid(1)).unwrap();
    let d2 = due.iter().find(|d| d.key.reminder == rid(2)).unwrap();
    let d3 = due.iter().find(|d| d.key.reminder == rid(3)).unwrap();

    let cancelled = json!({
        "start": "2027-03-01T10:00:00",
        "timeZone": ZURICH,
        "duration": "PT1H",
        "status": "cancelled"
    });
    put(c, event(1, 1, ZURICH, cancelled), "2027-03-01T09:00:10Z");
    assert!(!c.still_due(d1, at(CHECK)).unwrap());
    assert_eq!(c.confirm(std::slice::from_ref(&d1.key)).unwrap(), 0);

    assert_eq!(
        c.forget(owner(1), &outsider("anna@example.org")).unwrap(),
        1
    );
    assert!(!c.still_due(d2, at(CHECK)).unwrap());
    assert_eq!(c.confirm(std::slice::from_ref(&d2.key)).unwrap(), 0);

    assert!(c.still_due(d3, at(CHECK)).unwrap());
    put(
        c,
        meeting(3, 1, "2027-03-01T11:00:00"),
        "2027-03-01T09:00:20Z",
    );
    assert!(!c.still_due(d3, at(CHECK)).unwrap());
    assert_eq!(c.confirm(std::slice::from_ref(&d3.key)).unwrap(), 0);

    let moved = c.take(&ask("2027-03-01T10:00:00Z")).unwrap().due;
    assert_eq!(moved.len(), 1);
    assert!(c.still_due(&moved[0], at("2027-03-01T10:00:30Z")).unwrap());
    assert_eq!(c.confirm(&[moved[0].key.clone()]).unwrap(), 1);
    assert!(!c.still_due(&moved[0], at("2027-03-01T10:00:30Z")).unwrap());
}

fn single_event_becoming_recurring_keeps_occurrence(c: &mut dyn Clock) {
    let now = "2027-02-01T00:00:00Z";
    // via from_jscalendar
    put(c, meeting(1, 0, "2027-03-01T10:00:00"), now);
    add(c, alarm(1, 1, before(60)), now);
    add(
        c,
        alarm(
            2,
            1,
            Moment::Trigger(Trigger::At(at("2027-03-01T08:30:00Z"))),
        ),
        now,
    );
    assert_eq!(
        drain(c, "2027-03-01T09:00:00Z"),
        ["2027-03-01T08:00Z", "2027-03-01T08:30Z"]
    );
    let recurring = json!({
        "start": "2027-03-01T10:00:00",
        "timeZone": ZURICH,
        "duration": "PT1H",
        "recurrenceRule": {"frequency": "daily", "count": 2}
    });
    put(c, event(1, 1, ZURICH, recurring), "2027-03-01T09:00:00Z");
    assert_eq!(drain(c, "2027-03-05T00:00:00Z"), ["2027-03-02T08:00Z"]);

    // via from_event
    let mut noun = CalendarEvent {
        id: eid(2),
        calendar: CalendarId::from(AnyId::for_test(3)),
        uid: "single-to-series@example.org".to_owned(),
        sequence: 0,
        title: "Standup".to_owned(),
        when: When::timed(
            at("2027-03-01T09:00:00Z"),
            at("2027-03-01T10:00:00Z"),
            zone(ZURICH),
        )
        .unwrap(),
        location: None,
        description: None,
        status: EventStatus::Confirmed,
        free_busy_status: cal::noun::FreeBusyStatus::Busy,
        organizer: None,
        participants: Vec::new(),
        recurrence_rules: Vec::new(),
    };
    put(c, EventTimes::from_event(&noun).unwrap(), now);
    add(c, alarm(3, 2, before(60)), now);
    assert_eq!(drain(c, "2027-03-01T09:00:00Z"), ["2027-03-01T08:00Z"]);
    noun.sequence = 1;
    noun.recurrence_rules = vec![RecurrenceRule {
        frequency: Frequency::Daily,
        interval: None,
        by_day: Vec::new(),
        by_month_day: Vec::new(),
        by_month: Vec::new(),
        count: Some(2),
        until: None,
    }];
    put(
        c,
        EventTimes::from_event(&noun).unwrap(),
        "2027-03-01T09:00:00Z",
    );
    assert_eq!(drain(c, "2027-03-05T00:00:00Z"), ["2027-03-02T08:00Z"]);
}

fn retry_after_lease_expiry_keeps_envelope_id(c: &mut dyn Clock) {
    let now = "2027-02-01T00:00:00Z";
    put(c, meeting(1, 0, "2027-03-01T10:00:00"), now);
    add(c, alarm(1, 1, before(0)), now);
    let cause = Cause::Outside(External::new("caln", "tick", "1").unwrap());
    let first = c.take(&ask("2027-03-01T09:00:00Z")).unwrap().due;
    assert_eq!(first.len(), 1);
    let env1 = first[0]
        .envelope_with(
            Actor::rule("cal.n.remind"),
            cause.clone(),
            None,
            at("2027-03-01T09:00:00Z"),
            None,
        )
        .unwrap();

    let second = c.take(&ask("2027-03-01T09:01:00Z")).unwrap().due;
    assert_eq!(second.len(), 1);
    let env2 = second[0]
        .envelope_with(
            Actor::rule("cal.n.remind"),
            cause,
            None,
            at("2027-03-01T09:01:00Z"),
            None,
        )
        .unwrap();
    assert_eq!(first[0].envelope_id, second[0].envelope_id);
    assert_eq!(env1.id, env2.id);

    put(
        c,
        meeting(1, 1, "2027-03-01T11:00:00"),
        "2027-03-01T09:01:10Z",
    );
    let moved = c.take(&ask("2027-03-01T10:00:00Z")).unwrap().due;
    assert_eq!(moved.len(), 1);
    assert_ne!(moved[0].envelope_id, first[0].envelope_id);
}

fn unplaced_override_keeps_subsequent_days(c: &mut dyn Clock) {
    let start = "2027-01-01T00:00:00Z";
    let series = json!({
        "start": "2027-01-01T10:00:00",
        "timeZone": ZURICH,
        "duration": "PT1H",
        "recurrenceRule": {"frequency": "daily"},
        "recurrenceOverrides": {
            "2029-01-01T10:00:00": {"timeZone": "Nowhere/Here"}
        }
    });
    put(c, event(1, 0, ZURICH, series), start);
    add(c, alarm(1, 1, before(0)), start);
    let resume = "2029-01-10T12:00:00Z";
    let mut saw_unplaced = false;
    let mut seen = Vec::new();
    for _ in 0..20 {
        let batch = c.take(&ask(resume)).unwrap();
        if batch.unplaced.contains(&(owner(1), rid(1))) {
            saw_unplaced = true;
        }
        if batch.due.is_empty() {
            break;
        }
        let keys: Vec<_> = batch.due.iter().map(|d| d.key.clone()).collect();
        assert_eq!(c.confirm(&keys).unwrap(), keys.len() as u64);
        seen.extend(
            keys.iter()
                .map(|k| k.at.to_string().replace(":00.000Z", "Z")),
        );
    }
    assert!(saw_unplaced);
    assert!(seen.contains(&"2028-12-31T09:00Z".to_owned()));
    assert!(!seen.contains(&"2029-01-01T09:00Z".to_owned()));
    for day in 2..=10 {
        assert!(
            seen.contains(&format!("2029-01-{day:02}T09:00Z")),
            "missing 2029-01-{day:02}"
        );
    }
    assert_eq!(next(c).unwrap(), "2029-01-11T09:00:00.000Z");
}

fn on_day_after_finished_occurrence_is_not_reported(c: &mut dyn Clock) {
    let series = json!({
        "start": "2027-03-01T09:00:00",
        "timeZone": "UTC",
        "duration": "PT1H",
        "recurrenceRule": {"frequency": "daily", "count": 3}
    });
    let now = "2027-03-01T11:00:00Z";
    put(c, event(1, 0, "UTC", series), now);
    add(c, alarm(1, 1, on_day(0, 12, 0)), now);
    assert!(drain(c, "2027-03-01T23:59:00Z").is_empty());
    assert_eq!(
        drain(c, "2027-03-05T00:00:00Z"),
        ["2027-03-02T12:00Z", "2027-03-03T12:00Z"]
    );
}

fn daily_series_at_second_repeated_hour(c: &mut dyn Clock) {
    let now = "2027-10-30T00:00:00Z";
    let noun = CalendarEvent {
        id: eid(1),
        calendar: CalendarId::from(AnyId::for_test(3)),
        uid: "dst-second@example.org".to_owned(),
        sequence: 0,
        title: "Night watch".to_owned(),
        when: When::timed(
            at("2027-10-31T01:30:00Z"),
            at("2027-10-31T02:00:00Z"),
            zone(ZURICH),
        )
        .unwrap(),
        location: None,
        description: None,
        status: EventStatus::Confirmed,
        free_busy_status: cal::noun::FreeBusyStatus::Busy,
        organizer: None,
        participants: Vec::new(),
        recurrence_rules: vec![RecurrenceRule {
            frequency: Frequency::Daily,
            interval: None,
            by_day: Vec::new(),
            by_month_day: Vec::new(),
            by_month: Vec::new(),
            count: Some(2),
            until: None,
        }],
    };
    put(c, EventTimes::from_event(&noun).unwrap(), now);
    add(c, alarm(1, 1, before(0)), now);
    assert_eq!(next(c).unwrap(), "2027-10-31T01:30:00.000Z");
    assert_eq!(
        drain(c, "2027-11-05T00:00:00Z"),
        ["2027-10-31T01:30Z", "2027-11-01T01:30Z"]
    );
}

fn subsecond_recurring_event_not_truncated(c: &mut dyn Clock) {
    let now = "2027-03-01T09:00:00.500Z";
    let noun = CalendarEvent {
        id: eid(1),
        calendar: CalendarId::from(AnyId::for_test(3)),
        uid: "subsecond@example.org".to_owned(),
        sequence: 0,
        title: "Pulse".to_owned(),
        when: When::timed(
            at("2027-03-01T09:00:00.900Z"),
            at("2027-03-01T09:00:01.100Z"),
            caln::Zone::utc(),
        )
        .unwrap(),
        location: None,
        description: None,
        status: EventStatus::Confirmed,
        free_busy_status: cal::noun::FreeBusyStatus::Busy,
        organizer: None,
        participants: Vec::new(),
        recurrence_rules: vec![RecurrenceRule {
            frequency: Frequency::Daily,
            interval: None,
            by_day: Vec::new(),
            by_month_day: Vec::new(),
            by_month: Vec::new(),
            count: Some(2),
            until: None,
        }],
    };
    put(c, EventTimes::from_event(&noun).unwrap(), now);
    add(c, alarm(1, 1, before(0)), now);
    assert_eq!(next(c).unwrap(), "2027-03-01T09:00:00.900Z");
    assert_eq!(
        drain(c, "2027-03-03T00:00:00Z"),
        ["2027-03-01T09:00:00.900Z", "2027-03-02T09:00:00.900Z"]
    );
}

fn before_start_clamps_to_year_zero_midnight(c: &mut dyn Clock) {
    let now = "0000-01-01T00:00:00Z";
    let noun = CalendarEvent {
        id: eid(1),
        calendar: CalendarId::from(AnyId::for_test(3)),
        uid: "year-zero@example.org".to_owned(),
        sequence: 0,
        title: "Epoch".to_owned(),
        when: When::timed(
            at("0000-01-01T00:10:00Z"),
            at("0000-01-01T00:20:00Z"),
            caln::Zone::utc(),
        )
        .unwrap(),
        location: None,
        description: None,
        status: EventStatus::Confirmed,
        free_busy_status: cal::noun::FreeBusyStatus::Busy,
        organizer: None,
        participants: Vec::new(),
        recurrence_rules: Vec::new(),
    };
    put(c, EventTimes::from_event(&noun).unwrap(), now);
    add(c, alarm(1, 1, before(15)), now);
    let js = json!({
        "start": "0000-01-01T00:10:00",
        "timeZone": "UTC",
        "duration": "PT10M"
    });
    put(c, event(2, 0, "UTC", js), now);
    add(c, alarm(2, 2, before(15)), now);
    assert_eq!(next(c).unwrap(), "0000-01-01T00:00:00.000Z");
    assert_eq!(
        drain(c, "0000-01-01T00:00:00Z"),
        ["0000-01-01T00:00Z", "0000-01-01T00:00Z"]
    );
}

fn deserialized_event_times_strips_title_and_hides_debug(c: &mut dyn Clock) {
    let raw = json!({
        "id": eid(1),
        "sequence": 0,
        "time": {
            "Series": {
                "floating": ZURICH,
                "members": {
                    "start": "2027-03-01T10:00:00",
                    "timeZone": ZURICH,
                    "duration": "PT1H",
                    "title": "Secret Anna",
                    "description": "Private notes",
                    "recurrenceOverrides": {
                        "2027-03-02T10:00:00": {
                            "start": "2027-03-02T11:00:00",
                            "title": "Secret Override"
                        }
                    }
                }
            }
        }
    });
    let ev: EventTimes = serde_json::from_value(raw).expect("deserialize");
    let dbg = format!("{ev:?}");
    let ser = serde_json::to_string(&ev).unwrap();
    for text in [dbg, ser] {
        assert!(
            !text.contains("Secret") && !text.contains("Anna") && !text.contains("Private"),
            "{text}"
        );
    }
    let now = "2027-02-01T00:00:00Z";
    put(c, ev, now);
    let mut to_outsider = alarm(1, 1, before(0));
    to_outsider.to = Some(outsider("anna@example.org"));
    add(c, to_outsider, now);
    assert_eq!(
        c.forget(owner(1), &outsider("anna@example.org")).unwrap(),
        1
    );
}

fn two_owners_payloads_distinct_and_carry_missed(c: &mut dyn Clock) {
    let now = "2027-02-01T00:00:00Z";
    for who in [owner(1), owner(2)] {
        c.put_events(who, &[meeting(1, 0, "2027-03-01T10:00:00")], at(now))
            .unwrap();
        c.add_reminders(who, &[alarm(1, 1, before(0))], at(now))
            .unwrap();
    }
    let mut take = ask("2027-03-02T00:00:00Z");
    take.missed_after = Duration::from_secs(3600);
    let due = c.take(&take).unwrap().due;
    assert_eq!(due.len(), 2);
    assert!(due[0].missed && due[1].missed);
    assert_ne!(due[0].envelope_id, due[1].envelope_id);
    assert_ne!(due[0].data(), due[1].data());
    assert_ne!(due[0].data()["owner"], due[1].data()["owner"]);
    assert_eq!(due[0].data()["missed"], json!(true));
    assert_eq!(due[1].data()["missed"], json!(true));
    let cause = Cause::Outside(External::new("caln", "tick", "1").unwrap());
    let env0 = due[0]
        .envelope_with(
            Actor::rule("cal.n.remind"),
            cause.clone(),
            None,
            at("2027-03-02T00:00:00Z"),
            None,
        )
        .unwrap();
    let env1 = due[1]
        .envelope_with(
            Actor::rule("cal.n.remind"),
            cause,
            None,
            at("2027-03-02T00:00:00Z"),
            None,
        )
        .unwrap();
    assert_eq!(env0.id, due[0].envelope_id);
    assert_eq!(env1.id, due[1].envelope_id);
    assert_eq!(env0.data, due[0].data());
    assert_eq!(env1.data, due[1].data());
    let keys: Vec<_> = due.iter().map(|d| d.key.clone()).collect();
    assert_eq!(c.confirm(&keys).unwrap(), 2);

    c.put_events(owner(3), &[meeting(1, 0, "2027-03-02T10:00:00")], at(now))
        .unwrap();
    c.add_reminders(owner(3), &[alarm(1, 1, before(0))], at(now))
        .unwrap();
    let on_time = c.take(&ask("2027-03-02T09:00:00Z")).unwrap().due;
    assert_eq!(on_time.len(), 1);
    assert_eq!(on_time[0].data()["missed"], json!(false));
}

fn lease_starts_after_extending_stale_series(c: &mut dyn Clock) {
    let start = "2027-01-01T00:00:00Z";
    put(c, meeting(999, 0, "2026-12-01T10:00:00"), start);
    add(c, alarm(999, 999, before(0)), start);
    for i in 1..=80 {
        let series = json!({
            "start": "2027-01-01T10:00:00",
            "timeZone": ZURICH,
            "duration": "PT1H",
            "recurrenceRule": {"frequency": "daily"}
        });
        put(c, event(i, 0, ZURICH, series), start);
        add(c, alarm(i, i, before(0)), start);
    }
    let ask_at = at("2027-04-01T09:00:00Z");
    let lease = Duration::from_millis(20);
    let mut take = ask("2027-04-01T09:00:00Z");
    take.lease = lease;
    take.limit = 1;
    let t0 = std::time::Instant::now();
    let first = c.take(&take).unwrap().due;
    let elapsed = t0.elapsed();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].key.reminder, rid(999));
    assert!(
        elapsed > lease,
        "expected extension to exceed lease: {elapsed:?}"
    );

    let elapsed_ms = i64::try_from(elapsed.as_millis()).unwrap();
    let mut b_take = take;
    b_take.now = ask_at.plus_ms(elapsed_ms).unwrap();
    let b = c.take(&b_take).unwrap().due;
    assert_ne!(b[0].key, first[0].key, "B took A's lease immediately");

    b_take.now = ask_at.plus_ms(elapsed_ms + 70).unwrap();
    // drain any other older ones? No, just confirm 999 can be retaken once expired:
    let mut expired_check = b_take;
    expired_check.limit = 100;
    let expired = c.take(&expired_check).unwrap().due;
    assert!(
        expired.iter().any(|d| d.key == first[0].key),
        "A's reminder should be retakeable after shifted lease expires"
    );
}

fn leased_overdue_entries_skipped_in_take(c: &mut dyn Clock) {
    let now = "2027-01-01T00:00:00Z";
    for chunk in (0..5_000u64).step_by(1_000) {
        let events: Vec<EventTimes> = (chunk + 1..=chunk + 1_000)
            .map(|n| meeting(n, 0, "2027-02-01T10:00:00"))
            .collect();
        c.put_events(owner(1), &events, at(now)).unwrap();
        let alarms: Vec<Alarm> = (chunk + 1..=chunk + 1_000)
            .map(|n| alarm(n, n, before(0)))
            .collect();
        c.add_reminders(owner(1), &alarms, at(now)).unwrap();
    }
    let later = ask("2027-03-01T00:00:00Z");
    let mut leased = 0;
    for _ in 0..10 {
        let batch = c.take(&later).unwrap();
        leased += batch.due.len();
    }
    assert_eq!(leased, 5_000);
    // 50 empty takes should stay fast without scanning the 5,000 leased entries
    let t0 = std::time::Instant::now();
    for _ in 0..50 {
        assert!(c.take(&later).unwrap().due.is_empty());
    }
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(250),
        "50 empty takes took {elapsed:?}"
    );
    // one new unleased overdue entry is returned immediately
    put(c, meeting(9_999, 0, "2027-02-01T10:00:00"), now);
    add(c, alarm(9_999, 9_999, before(0)), now);
    let got = c.take(&later).unwrap().due;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].key.reminder, rid(9_999));
}

/// The definition the file gives for its zone differs from the zone from 2029 on, so the series cannot be placed
/// from there. It is said, tried again later, and does not wake the clock again and again.
fn a_series_that_cannot_be_placed_does_not_keep_the_clock_awake(c: &mut dyn Clock) {
    let start = "2027-01-01T00:00:00Z";
    let mut series = json!({
        "start": "2027-01-01T10:00:00",
        "timeZone": "Etc/UTC",
        "duration": "PT1H",
        "recurrenceRule": {"frequency": "daily"},
    });
    series[calz::ZONE_CHECK] = json!([{"name": "Etc/UTC", "zone": "Etc/UTC", "observances": json!([
        {"start": "1970-01-01T00:00:00", "from": 0, "to": 0},
        {"start": "2029-01-01T00:00:00", "from": 0, "to": 3600},
    ]).to_string()}]);
    put(c, event(1, 0, "Etc/UTC", series), start);
    add(c, alarm(1, 1, before(0)), start);
    let resume = "2029-06-10T12:00:00Z";
    let batch = c.take(&ask(resume)).unwrap();
    assert!(batch.unplaced.contains(&(owner(1), rid(1))));
    let keys: Vec<_> = batch.due.iter().map(|d| d.key.clone()).collect();
    c.confirm(&keys).unwrap();
    for _ in 0..200 {
        let more = c.take(&ask(resume)).unwrap();
        if more.due.is_empty() {
            break;
        }
        let keys: Vec<_> = more.due.iter().map(|d| d.key.clone()).collect();
        c.confirm(&keys).unwrap();
    }
    let wake = next(c).expect("it is tried again");
    assert!(
        wake.as_str() > "2029-06-10T12:00:00.000Z",
        "awake again at {wake}"
    );
}

fn only_the_holder_of_the_lease_may_send(c: &mut dyn Clock) {
    let now = "2027-02-01T00:00:00Z";
    put(c, meeting(1, 0, "2027-03-01T10:00:00"), now);
    add(c, alarm(1, 1, before(0)), now);
    let first = c.take(&ask("2027-03-01T09:00:00Z")).unwrap().due.remove(0);
    assert!(c.still_due(&first, at("2027-03-01T09:00:59Z")).unwrap());
    // its lease is over: it must ask again, also while nobody else has it
    assert!(!c.still_due(&first, at("2027-03-01T09:01:01Z")).unwrap());
    let second = c.take(&ask("2027-03-01T09:01:01Z")).unwrap().due.remove(0);
    assert_eq!(second.envelope_id, first.envelope_id);
    assert!(!c.still_due(&first, at("2027-03-01T09:00:59Z")).unwrap());
    assert!(c.still_due(&second, at("2027-03-01T09:01:30Z")).unwrap());
}

fn an_occurrence_cancelled_at_the_same_sequence_stays_cancelled(c: &mut dyn Clock) {
    let now = "2027-02-28T00:00:00Z";
    let series = |overrides: serde_json::Value| {
        json!({
            "start": "2027-03-01T10:00:00", "timeZone": ZURICH, "duration": "PT1H",
            "recurrenceRule": {"frequency": "daily", "count": 3},
            "recurrenceOverrides": overrides,
        })
    };
    let cancelled = series(json!({"2027-03-02T10:00:00": {"excluded": true}}));
    put(c, event(1, 0, ZURICH, series(json!(null))), now);
    add(c, alarm(1, 1, before(0)), now);
    put(c, event(1, 0, ZURICH, cancelled), now);
    put(c, event(1, 0, ZURICH, series(json!(null))), now);
    assert_eq!(
        drain(c, "2027-04-01T00:00:00Z"),
        ["2027-03-01T09:00Z", "2027-03-03T09:00Z"]
    );
}

fn a_series_unplaceable_from_the_first_look_is_tried_again(c: &mut dyn Clock) {
    let mut series = json!({
        "start": "2027-01-01T10:00:00", "timeZone": "Etc/UTC", "duration": "PT1H",
        "recurrenceRule": {"frequency": "daily"},
    });
    series[calz::ZONE_CHECK] = json!([{"name": "Etc/UTC", "zone": "Etc/UTC", "observances": json!([
        {"start": "1970-01-01T00:00:00", "from": 0, "to": 0},
        {"start": "2029-01-01T00:00:00", "from": 0, "to": 3600},
    ]).to_string()}]);
    let late = "2029-06-10T12:00:00Z";
    put(c, event(1, 0, "Etc/UTC", series), late);
    add(c, alarm(1, 1, before(0)), late);
    assert!(next(c).is_some());
}
