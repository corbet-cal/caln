//! Made-up data and short names.

use cal::convention::address::Address;
use cal::id::{AnyId, PersonId};
use caln::{
    Alarm, CalendarEventId, Clock, EventTimes, Instant, LocalTime, Moment, Owner, Party,
    ReminderId, Take, Trigger, Zone,
};
use serde_json::Value;
use std::time::Duration;

pub const ZURICH: &str = "Europe/Zurich";

pub fn at(text: &str) -> Instant {
    Instant::parse(text).expect("instant")
}
pub fn zone(name: &str) -> Zone {
    Zone::parse(name).expect("zone")
}
pub fn owner(n: u64) -> Owner {
    Owner::Person(PersonId::from(AnyId::for_test(n)))
}
pub fn eid(n: u64) -> CalendarEventId {
    CalendarEventId::from(AnyId::for_test(n))
}
pub fn rid(n: u64) -> ReminderId {
    ReminderId::from(AnyId::for_test(n))
}

pub fn event(n: u64, sequence: u32, floating: &str, json: Value) -> EventTimes {
    let members = json.as_object().expect("object");
    EventTimes::from_jscalendar(eid(n), sequence, zone(floating), members).expect("event")
}

/// One hour in Zurich from a local time.
pub fn meeting(n: u64, sequence: u32, start: &str) -> EventTimes {
    let json = serde_json::json!({"start": start, "timeZone": ZURICH, "duration": "PT1H"});
    event(n, sequence, ZURICH, json)
}

pub fn person(n: u64) -> Party {
    Party::Person(PersonId::from(AnyId::for_test(n)))
}
pub fn outsider(address: &str) -> Party {
    Party::Unresolved {
        address: Address::parse(address).expect("address"),
        name: Some("Anna Example".to_owned()),
    }
}

pub fn alarm(n: u64, event: u64, moment: Moment) -> Alarm {
    Alarm {
        id: rid(n),
        event: eid(event),
        moment,
        to: Some(person(7)),
        rule: None,
        about: None,
    }
}
pub fn before(minutes: u32) -> Moment {
    Moment::Trigger(Trigger::BeforeStart(minutes))
}
pub fn on_day(days_before: u32, hour: u8, minute: u8) -> Moment {
    Moment::OnDay {
        days_before,
        at: LocalTime::new(hour, minute).expect("time"),
    }
}

/// A lease of a minute, missed after a day.
pub fn ask(now: &str) -> Take {
    Take {
        now: at(now),
        lease: Duration::from_secs(60),
        missed_after: Duration::from_secs(86_400),
        limit: 500,
    }
}

/// Takes and confirms everything due, and gives the planned times.
pub fn drain(clock: &mut dyn Clock, now: &str) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        let batch = clock.take(&ask(now)).expect("take");
        assert!(batch.unplaced.is_empty());
        if batch.due.is_empty() {
            return out;
        }
        let keys: Vec<_> = batch.due.iter().map(|d| d.key.clone()).collect();
        assert_eq!(clock.confirm(&keys).expect("confirm"), keys.len() as u64);
        out.extend(
            keys.iter()
                .map(|k| k.at.to_string().replace(":00.000Z", "Z")),
        );
    }
}
