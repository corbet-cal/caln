//! What every store does the same way. A store gives the rows ([`Rows`]) and
//! makes each call here one transaction under the owner's lock.

use crate::plan::{self, DONE, HORIZON, SLACK, plan};
use crate::{
    Alarm, Due, DueKey, EnvelopeId, EventTimes, Instant, Owner, Party, ReminderId, Take, Time,
};
use crate::{Refusal, Result};
use cal::id::{MailboxId, PersonId};
use std::collections::{BTreeSet, HashMap};

pub(crate) struct EventRow {
    pub sequence: u32,
    /// `None` once removed.
    pub body: Option<EventTimes>,
}

#[derive(Clone)]
pub(crate) struct ReminderRow {
    pub event: String,
    /// `None` once removed.
    pub alarm: Option<Alarm>,
    /// Planned times before this are written out.
    pub expanded_to: i64,
}

/// The rows of a store. Ids are their text form; `owner` is [`owner_text`].
pub(crate) trait Rows {
    fn event(&mut self, owner: &str, id: &str) -> Result<Option<EventRow>>;
    fn save_event(&mut self, owner: &str, id: &str, row: &EventRow) -> Result<()>;
    fn reminder(&mut self, owner: &str, id: &str) -> Result<Option<ReminderRow>>;
    fn save_reminder(&mut self, owner: &str, id: &str, row: &ReminderRow) -> Result<()>;
    /// The reminders of an event that are not removed.
    fn of_event(&mut self, owner: &str, event: &str) -> Result<Vec<String>>;
    fn of_party(&mut self, owner: &str, party: &str) -> Result<Vec<String>>;
    /// The entries that are not confirmed.
    fn open(&mut self, owner: &str, reminder: &str) -> Result<Vec<(String, i64)>>;
    /// Nothing happens if the entry is there, confirmed or leased.
    fn insert(&mut self, owner: &str, reminder: &str, occurrence: &str, at: i64) -> Result<()>;
    /// Removes an entry that is not confirmed. Active leases are deactivated
    /// rather than deleted so a move back before expiry preserves them.
    fn delete(
        &mut self,
        owner: &str,
        reminder: &str,
        occurrence: &str,
        at: i64,
        now: i64,
    ) -> Result<()>;
    fn delete_all(&mut self, owner: &str, reminder: &str) -> Result<()>;
}

pub(crate) fn owner_text(owner: Owner) -> String {
    match owner {
        Owner::Person(id) => format!("p:{id}"),
        Owner::Mailbox(id) => format!("m:{id}"),
    }
}

pub(crate) fn owner_of(text: &str) -> Result<Owner> {
    match text.split_once(':') {
        Some(("p", id)) => Ok(Owner::Person(PersonId::parse(id)?)),
        Some(("m", id)) => Ok(Owner::Mailbox(MailboxId::parse(id)?)),
        _ => Err(damaged()),
    }
}

/// What a party is found by when it is forgotten.
pub(crate) fn party_text(party: &Party) -> String {
    match party {
        Party::Person(id) => format!("p:{id}"),
        Party::Unresolved { address, .. } => format!("a:{}", address.uri()),
    }
}

pub(crate) fn damaged() -> Refusal {
    Refusal::unavailable("a stored entry cannot be read")
}

pub(crate) fn check_take(take: &Take) -> Result<()> {
    cal::convention::page::check_limit(take.limit)?;
    if take.lease.as_millis() == 0 {
        return Err(Refusal::invalid("a lease lasts at least a millisecond"));
    }
    Ok(())
}

pub(crate) fn millis(d: std::time::Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

pub(crate) fn due(
    take: &Take,
    owner: &str,
    occurrence: String,
    at: i64,
    alarm: Alarm,
    envelope_id: EnvelopeId,
    lease_until: i64,
) -> Result<Due> {
    Ok(Due {
        missed: take.now.unix_ms().saturating_sub(at) > millis(take.missed_after),
        key: DueKey {
            owner: owner_of(owner)?,
            reminder: alarm.id,
            occurrence,
            at: Instant::from_unix_ms(at)?,
        },
        event: alarm.event,
        envelope_id,
        lease_until: Instant::from_unix_ms(lease_until)?,
        to: alarm.to,
        rule: alarm.rule,
        about: alarm.about,
    })
}

/// When a series that could not be placed is tried again.
const RETRY: i64 = 60 * 60 * 1000;

fn is_cancelled(event: &EventTimes) -> bool {
    match event.time() {
        Time::Single { cancelled, .. } => *cancelled,
        Time::Series { members, .. } => {
            members.get("status").and_then(serde_json::Value::as_str) == Some("cancelled")
        }
    }
}

/// Up to where a series is written out now. One that could not be placed to the end is tried again after a
/// while and not at once: marked as due in the past, it would keep the clock awake and hold up the others.
fn next_expanded_to(found: &plan::Plan, current: i64, to: i64, now: i64) -> i64 {
    if found.stopped_early {
        let written = found.items.iter().map(|(i, _)| i.at.saturating_add(1));
        // a new reminder comes in as written out to the end
        let current = if current == DONE { i64::MIN } else { current };
        written
            .fold(current, i64::max)
            .max(now.saturating_add(RETRY))
    } else if found.done {
        DONE
    } else {
        to
    }
}

/// Whether the clock can work with an event at all, so that it is refused when
/// written and not silently left out later.
fn placeable(event: &EventTimes) -> Result<()> {
    let start = match event.time() {
        Time::Single { start, .. } => start.unix_ms(),
        Time::Series { members, .. } => members
            .get("start")
            .and_then(|s| Instant::parse(&format!("{}Z", s.as_str()?)).ok())
            .ok_or_else(plan::unplaceable)?
            .unix_ms(),
    };
    let moment = crate::Moment::Trigger(crate::Trigger::BeforeStart(0));
    let found = plan(
        event,
        &moment,
        start - SLACK,
        start + 400 * plan::DAY,
        i64::MAX,
    );
    if found.unplaced {
        return Err(plan::unplaceable());
    }
    Ok(())
}

/// Writes out the next stretch of a series that is used up at `now`. Says
/// whether part of it could not be placed.
pub(crate) fn extend(rows: &mut impl Rows, owner: &str, id: &str, now: i64) -> Result<bool> {
    let Some(mut row) = rows.reminder(owner, id)? else {
        return Ok(false);
    };
    let Some(alarm) = &row.alarm else {
        return Ok(false);
    };
    // another worker may have been here first
    if row.expanded_to > now {
        return Ok(false);
    }
    let event = rows.event(owner, &row.event)?.and_then(|e| e.body);
    let event = event.ok_or_else(damaged)?;
    let to = now.saturating_add(HORIZON);
    let found = plan(&event, &alarm.moment, row.expanded_to, to, i64::MAX);
    for (item, _) in &found.items {
        rows.insert(owner, id, &item.occurrence, item.at)?;
    }
    row.expanded_to = next_expanded_to(&found, row.expanded_to, to, now);
    rows.save_reminder(owner, id, &row)?;
    Ok(found.unplaced)
}

/// Brings the entries of a reminder in line with its event as it is now. An
/// entry whose occurrence and time stay keeps its lease and its confirmation.
fn replan(
    rows: &mut impl Rows,
    owner: &str,
    id: &str,
    mut row: ReminderRow,
    event: &EventTimes,
    now: i64,
) -> Result<()> {
    let Some(alarm) = &row.alarm else {
        return Ok(());
    };
    let open = rows.open(owner, id)?;
    let (_, far) = plan::ahead(&alarm.moment);
    let oldest = open.iter().map(|(_, at)| *at).min().unwrap_or(i64::MAX);
    let newest = open.iter().map(|(_, at)| *at).max().unwrap_or(i64::MIN);
    let from = oldest.min(now.saturating_sub(far + SLACK));
    let mut to = now.saturating_add(HORIZON).max(newest.saturating_add(1));
    if row.expanded_to != DONE {
        to = to.max(row.expanded_to);
    }
    let found = plan(event, &alarm.moment, from, to, now);
    let holds: BTreeSet<(&str, i64)> = found
        .items
        .iter()
        .map(|(i, _)| (i.occurrence.as_str(), i.at))
        .collect();
    for (occurrence, at) in &open {
        if !holds.contains(&(occurrence.as_str(), *at)) {
            rows.delete(owner, id, occurrence, *at, now)?;
        }
    }
    for (item, end) in &found.items {
        // Of a series, what is over is not brought up again; a single event is
        // reported however late.
        if !found.recurring || *end >= now {
            rows.insert(owner, id, &item.occurrence, item.at)?;
        }
    }
    row.expanded_to = next_expanded_to(&found, row.expanded_to, to, now);
    rows.save_reminder(owner, id, &row)
}

pub(crate) fn put_events(
    rows: &mut impl Rows,
    owner: &str,
    events: &[EventTimes],
    now: Instant,
) -> Result<()> {
    // all checks before the first write: the batch is all or nothing
    for event in events {
        placeable(event)?;
    }
    for event in events {
        let mut event = event.clone();
        let id = event.id.to_string();
        if let Some(old) = rows.event(owner, &id)? {
            let Some(body) = old.body else {
                continue;
            };
            if event.sequence == old.sequence {
                event.keep_cancelled(&body);
            }
            if event.sequence < old.sequence
                || event == body
                || (event.sequence == old.sequence && is_cancelled(&body))
            {
                continue;
            }
        }
        let reminders = rows.of_event(owner, &id)?;
        // what was due under the old times and not yet written out
        for reminder in &reminders {
            extend(rows, owner, reminder, now.unix_ms())?;
        }
        let row = EventRow {
            sequence: event.sequence,
            body: Some(event.clone()),
        };
        rows.save_event(owner, &id, &row)?;
        for reminder in &reminders {
            let row = rows.reminder(owner, reminder)?.ok_or_else(damaged)?;
            replan(rows, owner, reminder, row, &event, now.unix_ms())?;
        }
    }
    Ok(())
}

pub(crate) fn add_reminders(
    rows: &mut impl Rows,
    owner: &str,
    alarms: &[Alarm],
    now: Instant,
) -> Result<()> {
    let taken = || Refusal::conflict("this reminder id is in use or was removed");
    let mut new: HashMap<ReminderId, &Alarm> = HashMap::new();
    let mut order = Vec::new();
    for alarm in alarms {
        alarm.check()?;
        if let Some(first) = new.get(&alarm.id) {
            if *first != alarm {
                return Err(taken());
            }
            continue;
        }
        if let Some(row) = rows.reminder(owner, &alarm.id.to_string())? {
            if row.alarm.as_ref() != Some(alarm) {
                return Err(taken());
            }
            continue;
        }
        let event = rows.event(owner, &alarm.event.to_string())?;
        let event = event.and_then(|e| e.body);
        let event = event.ok_or_else(|| Refusal::not_found("no such event"))?;
        new.insert(alarm.id, alarm);
        order.push((alarm, event));
    }
    for (alarm, event) in order {
        let id = alarm.id.to_string();
        let row = ReminderRow {
            event: alarm.event.to_string(),
            alarm: Some(alarm.clone()),
            expanded_to: DONE,
        };
        rows.save_reminder(owner, &id, &row)?;
        replan(rows, owner, &id, row, &event, now.unix_ms())?;
    }
    Ok(())
}

pub(crate) fn remove_reminder(rows: &mut impl Rows, owner: &str, id: &str) -> Result<()> {
    let mut row = rows.reminder(owner, id)?.unwrap_or(ReminderRow {
        event: String::new(),
        alarm: None,
        expanded_to: DONE,
    });
    row.alarm = None;
    row.expanded_to = DONE;
    rows.save_reminder(owner, id, &row)?;
    rows.delete_all(owner, id)?;
    Ok(())
}

/// A removal of an event not seen yet is remembered too: a late `put` of it
/// must not bring it to life.
pub(crate) fn remove_event(rows: &mut impl Rows, owner: &str, id: &str) -> Result<()> {
    for reminder in rows.of_event(owner, id)? {
        remove_reminder(rows, owner, &reminder)?;
    }
    let row = EventRow {
        sequence: 0,
        body: None,
    };
    rows.save_event(owner, id, &row)
}

pub(crate) fn forget(rows: &mut impl Rows, owner: &str, party: &Party) -> Result<u64> {
    let found = rows.of_party(owner, &party_text(party))?;
    for id in &found {
        remove_reminder(rows, owner, id)?;
    }
    Ok(found.len() as u64)
}
