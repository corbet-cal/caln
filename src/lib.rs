//! `caln`, notices to people: the clock that says when a reminder of a calendar
//! event is due, and reports it once.
//!
//! The library has no clock, thread or network of its own. The caller passes the
//! time, asks [`Clock::take`] what is due, does the sending, and then
//! [`Clock::confirm`]s. [`Clock::next_wake`] says when to ask again.
//!
//! Stored are ids, times and the recipient. Titles, places and descriptions of
//! events are never taken in, and no error or event carries data of a caller.

mod keep;
pub mod memory;
pub mod pg;
mod plan;

pub use cal::change::Change;
pub use cal::convention::party::Party;
pub use cal::convention::reference::Reference;
pub use cal::convention::time::{Instant, Zone};
pub use cal::id::{CalendarEventId, PersonId, ReminderId};
pub use cal::noun::{CalendarEvent, EventStatus, Owner, Reminder, Trigger};
pub use cal::time::{LocalTime, When};
pub use cal::{Code, Refusal, Result};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fmt;
use std::time::Duration;

/// The largest number of reminders one [`Clock::take`] returns.
pub const MAX_PAGE: u32 = cal::convention::page::MAX_PAGE;

/// The longest a reminder may be ahead of its event, in days.
pub const MAX_AHEAD_DAYS: u32 = 366;

/// The members of a JSCalendar event that say when it takes place. Everything
/// else is dropped before it is stored.
const TIME_MEMBERS: [&str; 11] = [
    "start",
    "timeZone",
    "duration",
    "showWithoutTime",
    "recurrenceRule",
    "recurrenceRules",
    "recurrenceOverrides",
    "excludedRecurrenceRule",
    "excludedRecurrenceRules",
    "status",
    calz::ZONE_CHECK,
];

/// The same for one changed occurrence.
const OVERRIDE_MEMBERS: [&str; 7] = [
    "start",
    "timeZone",
    "duration",
    "showWithoutTime",
    "status",
    "excluded",
    calz::ZONE_CHECK,
];

/// When an event takes place: all that the clock keeps of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventTimes {
    pub id: CalendarEventId,
    /// The event's iCalendar `SEQUENCE`. A lower one than stored is a late
    /// delivery and is ignored.
    pub sequence: u32,
    time: Time,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Time {
    /// One event at exact instants. Kept apart from a series so that a time in
    /// the repeated hour of a zone stays the one it is.
    Single {
        start: Instant,
        end: Instant,
        zone: Zone,
        cancelled: bool,
    },
    /// JSCalendar members, expanded by `calz`.
    Series {
        floating: Zone,
        members: Map<String, Value>,
    },
}

fn only(of: &Map<String, Value>, keep: &[&str]) -> Map<String, Value> {
    of.iter()
        .filter(|(k, _)| keep.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

impl EventTimes {
    /// From a JSCalendar event, which can say what the root's noun cannot:
    /// floating times, and moved, cancelled or added occurrences (all in
    /// `recurrenceOverrides`). `floating` is the zone in which times without a
    /// zone are read, usually the owner's.
    pub fn from_jscalendar(
        id: CalendarEventId,
        sequence: u32,
        floating: Zone,
        event: &Map<String, Value>,
    ) -> Result<Self> {
        // A reader that lost part of the series says so; a clock on the rest
        // would remind of the wrong times.
        if event.contains_key(calz::UNREADABLE) {
            return Err(plan::unplaceable());
        }
        let mut members = only(event, &TIME_MEMBERS);
        if let Some(Value::Object(all)) = members.get_mut("recurrenceOverrides") {
            for patch in all.values_mut() {
                if let Value::Object(p) = patch {
                    *p = only(p, &OVERRIDE_MEMBERS);
                }
            }
        }
        Ok(EventTimes {
            id,
            sequence,
            time: Time::Series { floating, members },
        })
    }

    /// From the root's noun.
    pub fn from_event(event: &CalendarEvent) -> Result<Self> {
        let cancelled = event.status == EventStatus::Cancelled;
        let series = !event.recurrence_rules.is_empty();
        let (id, sequence) = (event.id, event.sequence);
        let zone = event.when.zone().clone();
        let tz = calz::zone(zone.as_str()).ok_or_else(plan::unplaceable)?;
        let (start, duration, whole_days) = match &event.when {
            When::Timed { start, end, .. } if !series => {
                let time = Time::Single {
                    start: *start,
                    end: *end,
                    zone,
                    cancelled,
                };
                return Ok(EventTimes { id, sequence, time });
            }
            When::Timed { start, end, .. } => {
                let local = plan::local(*start, &tz)?;
                let seconds = (end.unix_ms() - start.unix_ms()) / 1000;
                (local, format!("PT{seconds}S"), false)
            }
            When::AllDay { first, days, .. } => {
                (format!("{first}T00:00:00"), format!("P{days}D"), true)
            }
        };
        let mut members = Map::new();
        members.insert("start".into(), start.into());
        members.insert("duration".into(), duration.into());
        members.insert("timeZone".into(), zone.as_str().into());
        members.insert("showWithoutTime".into(), whole_days.into());
        if series {
            let rules =
                serde_json::to_value(&event.recurrence_rules).map_err(|_| plan::unplaceable())?;
            members.insert("recurrenceRules".into(), rules);
        }
        if cancelled {
            members.insert("status".into(), "cancelled".into());
        }
        Self::from_jscalendar(id, sequence, zone, &members)
    }

    pub(crate) fn time(&self) -> &Time {
        &self.time
    }
}

/// When a reminder fires.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Moment {
    /// The root's trigger. Zero minutes before the start is the start itself.
    Trigger(Trigger),
    /// At a wall-clock time on a day counted back from the day an occurrence
    /// starts on, in the event's zone (the floating zone if it has none). A
    /// time that the zone skips fires as much later as was skipped (02:30
    /// becomes 03:30), and a time that occurs twice fires the first time only.
    OnDay { days_before: u32, at: LocalTime },
}

/// A reminder as the clock takes it: for a party, or for a rule of a family,
/// never both.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alarm {
    pub id: ReminderId,
    pub event: CalendarEventId,
    pub moment: Moment,
    pub to: Option<Party>,
    /// `<family>.<slot or noun>.<rule>`
    pub rule: Option<String>,
    /// Handed back unchanged.
    pub about: Option<Reference>,
}

impl From<Reminder> for Alarm {
    fn from(r: Reminder) -> Self {
        Alarm {
            id: r.id,
            event: r.event,
            moment: Moment::Trigger(r.trigger),
            to: r.to,
            rule: r.rule,
            about: r.about,
        }
    }
}

/// Never shows the recipient: an address or a name must not reach a log.
impl fmt::Debug for Alarm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Alarm")
            .field("id", &self.id)
            .field("event", &self.event)
            .field("moment", &self.moment)
            .finish_non_exhaustive()
    }
}

impl Alarm {
    pub(crate) fn check(&self) -> Result<()> {
        // The root's own rule for who a reminder goes to.
        cal::slots::n::NewReminder {
            event: self.event,
            trigger: Trigger::BeforeStart(0),
            to: self.to.clone(),
            rule: self.rule.clone(),
            about: self.about.clone(),
        }
        .check()?;
        let fits = match self.moment {
            Moment::Trigger(Trigger::BeforeStart(m)) => m <= MAX_AHEAD_DAYS * 1440,
            Moment::Trigger(Trigger::At(_)) => true,
            Moment::OnDay { days_before, .. } => days_before <= MAX_AHEAD_DAYS,
        };
        if fits {
            Ok(())
        } else {
            Err(Refusal::invalid("a reminder is at most 366 days ahead"))
        }
    }
}

/// The key of one report: a reminder, an occurrence and the planned time. An
/// event that moves gives a new key, so a late confirmation of the old time
/// does not silence the new one.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DueKey {
    pub owner: Owner,
    pub reminder: ReminderId,
    /// The occurrence's original local start; empty for a single event and for
    /// a fixed instant.
    pub occurrence: String,
    /// The planned time, for the receiver to judge what is too late.
    pub at: Instant,
}

/// One reminder to be sent.
#[derive(Clone, PartialEq, Eq)]
pub struct Due {
    pub key: DueKey,
    pub event: CalendarEventId,
    pub to: Option<Party>,
    pub rule: Option<String>,
    pub about: Option<Reference>,
    /// Overdue by more than the caller's `missed_after`.
    pub missed: bool,
}

/// Never shows the recipient.
impl fmt::Debug for Due {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Due")
            .field("key", &self.key)
            .field("event", &self.event)
            .field("missed", &self.missed)
            .finish_non_exhaustive()
    }
}

impl Due {
    /// The root's `cal.reminder.due`: ids only.
    pub fn change(&self) -> Change {
        Change::ReminderDue {
            reminder: self.key.reminder,
            event: self.event,
            at: self.key.at,
            rule: self.rule.clone(),
            about: self.about.clone(),
        }
    }
}

/// One question to the clock. There is no default for any member.
#[derive(Clone, Copy, Debug)]
pub struct Take {
    pub now: Instant,
    /// How long the returned reminders are kept from other workers. Not
    /// confirmed by then, they are returned again.
    pub lease: Duration,
    /// Overdue by more than this is reported as missed.
    pub missed_after: Duration,
    /// 1 to [`MAX_PAGE`].
    pub limit: u32,
}

/// The answer to [`Clock::take`].
#[derive(Debug, Default)]
pub struct Batch {
    /// Oldest planned time first.
    pub due: Vec<Due>,
    /// Reminders of series of which a part could not be placed this time; the
    /// occurrences that could be are kept.
    pub unplaced: Vec<(Owner, ReminderId)>,
}

/// The clock. Every write names the owner and touches nothing of another one;
/// [`take`](Clock::take) and [`next_wake`](Clock::next_wake) serve all owners,
/// and each report says whose it is.
///
/// Writes are safe to repeat: events are known by id and sequence, reminders by
/// id, and a removed id stays removed.
pub trait Clock {
    /// Adds or changes events and moves their reminders. All or nothing.
    fn put_events(&mut self, owner: Owner, events: &[EventTimes], now: Instant) -> Result<()>;

    /// Removes an event and its reminders.
    fn remove_event(&mut self, owner: Owner, event: CalendarEventId) -> Result<()>;

    /// Adds reminders of known events. All or nothing. The same id again with
    /// the same content changes nothing; with other content it is a conflict.
    fn add_reminders(&mut self, owner: Owner, alarms: &[Alarm], now: Instant) -> Result<()>;

    fn remove_reminder(&mut self, owner: Owner, reminder: ReminderId) -> Result<()>;

    /// Removes the reminders to a party (the person id, or the address of an
    /// unresolved one) and says how many.
    fn forget(&mut self, owner: Owner, party: &Party) -> Result<u64>;

    /// What is due up to `now` and not leased to somebody, at most `limit`.
    fn take(&mut self, take: &Take) -> Result<Batch>;

    /// Settles reports. Confirming again, or confirming a time that no longer
    /// holds, changes nothing. Returns how many were settled by this call.
    fn confirm(&mut self, keys: &[DueKey]) -> Result<u64>;

    /// The instant at which `take` has something to do again: at once if it is
    /// not later than now; `None` if nothing is to be expected.
    fn next_wake(&mut self) -> Result<Option<Instant>>;
}

/// The example of the README is a test.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
