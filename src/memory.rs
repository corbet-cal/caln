//! The clock in memory: the stand-in for tests, gone when dropped.

use crate::keep::{self, EventRow, ReminderRow, Rows, owner_text, party_text};
use crate::plan::DONE;
use crate::{
    Alarm, Batch, CalendarEventId, Clock, DueKey, EnvelopeId, EventTimes, Instant, Owner, Party,
};
use crate::{ReminderId, Result, Take};
use std::collections::{BTreeMap, BTreeSet};

type Key = (String, String);

#[derive(Clone, Copy)]
struct State {
    lease_until: Option<i64>,
    confirmed: bool,
    active: bool,
    envelope_id: EnvelopeId,
}

/// Rows and, beside them, one ordered set per question the store answers.
#[derive(Default)]
pub struct Memory {
    events: BTreeMap<Key, (u32, Option<EventTimes>)>,
    reminders: BTreeMap<Key, ReminderRow>,
    by_event: BTreeSet<(String, String, String)>,
    by_party: BTreeSet<(String, String, String)>,
    /// (expanded_to, owner, reminder) of series still to be written out
    stale: BTreeSet<(i64, String, String)>,
    /// (owner, reminder, occurrence, at)
    entries: BTreeMap<(String, String, String, i64), State>,
    /// (at, owner, reminder, occurrence) of active, unconfirmed, unleased entries
    queue: BTreeSet<(i64, String, String, String)>,
    /// (lease_until, at, owner, reminder, occurrence) of active, unconfirmed, leased entries
    leased: BTreeSet<(i64, i64, String, String, String)>,
}

fn key(a: &str, b: &str) -> Key {
    (a.to_owned(), b.to_owned())
}

impl Memory {
    fn unindex_entry(
        &mut self,
        owner: &str,
        reminder: &str,
        occurrence: &str,
        at: i64,
        state: State,
    ) {
        if let Some(until) = state.lease_until {
            self.leased.remove(&(
                until,
                at,
                owner.to_owned(),
                reminder.to_owned(),
                occurrence.to_owned(),
            ));
        } else {
            self.queue.remove(&(
                at,
                owner.to_owned(),
                reminder.to_owned(),
                occurrence.to_owned(),
            ));
        }
    }

    fn drop_entry(&mut self, owner: &str, reminder: &str, occurrence: &str, at: i64) {
        let k = (
            owner.to_owned(),
            reminder.to_owned(),
            occurrence.to_owned(),
            at,
        );
        if let Some(state) = self.entries.remove(&k) {
            self.unindex_entry(owner, reminder, occurrence, at, state);
        }
    }

    fn entries_of(&self, owner: &str, reminder: &str) -> Vec<(String, i64, State)> {
        let low = (
            owner.to_owned(),
            reminder.to_owned(),
            String::new(),
            i64::MIN,
        );
        self.entries
            .range(low..)
            .take_while(|((o, r, ..), _)| o == owner && r == reminder)
            .map(|((_, _, occurrence, at), state)| (occurrence.clone(), *at, *state))
            .collect()
    }

    fn under(set: &BTreeSet<(String, String, String)>, a: &str, b: &str) -> Vec<String> {
        set.range((a.to_owned(), b.to_owned(), String::new())..)
            .take_while(|(x, y, _)| x == a && y == b)
            .map(|(.., id)| id.clone())
            .collect()
    }
}

impl Rows for Memory {
    fn event(&mut self, owner: &str, id: &str) -> Result<Option<EventRow>> {
        Ok(self
            .events
            .get(&key(owner, id))
            .map(|(sequence, body)| EventRow {
                sequence: *sequence,
                body: body.clone(),
            }))
    }

    fn save_event(&mut self, owner: &str, id: &str, row: &EventRow) -> Result<()> {
        self.events
            .insert(key(owner, id), (row.sequence, row.body.clone()));
        Ok(())
    }

    fn reminder(&mut self, owner: &str, id: &str) -> Result<Option<ReminderRow>> {
        Ok(self.reminders.get(&key(owner, id)).cloned())
    }

    fn save_reminder(&mut self, owner: &str, id: &str, row: &ReminderRow) -> Result<()> {
        let old = self.reminders.insert(key(owner, id), row.clone());
        let of = |b: &str| (owner.to_owned(), b.to_owned(), id.to_owned());
        if let Some(old) = old {
            self.by_event.remove(&of(&old.event));
            if let Some(party) = old.alarm.and_then(|a| a.to) {
                self.by_party.remove(&of(&party_text(&party)));
            }
            self.stale
                .remove(&(old.expanded_to, owner.to_owned(), id.to_owned()));
        }
        if let Some(alarm) = &row.alarm {
            self.by_event.insert(of(&row.event));
            if let Some(party) = &alarm.to {
                self.by_party.insert(of(&party_text(party)));
            }
            if row.expanded_to != DONE {
                self.stale
                    .insert((row.expanded_to, owner.to_owned(), id.to_owned()));
            }
        }
        Ok(())
    }

    fn of_event(&mut self, owner: &str, event: &str) -> Result<Vec<String>> {
        Ok(Self::under(&self.by_event, owner, event))
    }

    fn of_party(&mut self, owner: &str, party: &str) -> Result<Vec<String>> {
        Ok(Self::under(&self.by_party, owner, party))
    }

    fn open(&mut self, owner: &str, reminder: &str) -> Result<Vec<(String, i64)>> {
        Ok(self
            .entries_of(owner, reminder)
            .into_iter()
            .filter(|(.., state)| state.active && !state.confirmed)
            .map(|(occurrence, at, _)| (occurrence, at))
            .collect())
    }

    fn insert(&mut self, owner: &str, reminder: &str, occurrence: &str, at: i64) -> Result<()> {
        let (o, r, c) = (owner.to_owned(), reminder.to_owned(), occurrence.to_owned());
        let k = (o.clone(), r.clone(), c.clone(), at);
        if let Some(state) = self.entries.get_mut(&k) {
            if !state.confirmed && !state.active {
                state.active = true;
                if let Some(until) = state.lease_until {
                    self.leased.insert((until, at, o, r, c));
                } else {
                    self.queue.insert((at, o, r, c));
                }
            }
            return Ok(());
        }
        let envelope_id = EnvelopeId::mint()?;
        self.queue.insert((at, o, r, c));
        self.entries.insert(
            k,
            State {
                lease_until: None,
                confirmed: false,
                active: true,
                envelope_id,
            },
        );
        Ok(())
    }

    fn delete(
        &mut self,
        owner: &str,
        reminder: &str,
        occurrence: &str,
        at: i64,
        now: i64,
    ) -> Result<()> {
        let k = (
            owner.to_owned(),
            reminder.to_owned(),
            occurrence.to_owned(),
            at,
        );
        let Some(state) = self.entries.get(&k).copied() else {
            return Ok(());
        };
        if state.confirmed {
            return Ok(());
        }
        if state.active {
            self.unindex_entry(owner, reminder, occurrence, at, state);
        }
        if state.lease_until.is_some_and(|u| u > now) {
            if let Some(s) = self.entries.get_mut(&k) {
                s.active = false;
            }
        } else {
            self.entries.remove(&k);
        }
        Ok(())
    }

    fn delete_all(&mut self, owner: &str, reminder: &str) -> Result<()> {
        for (occurrence, at, _) in self.entries_of(owner, reminder) {
            self.drop_entry(owner, reminder, &occurrence, at);
        }
        Ok(())
    }
}

impl Clock for Memory {
    fn put_events(&mut self, owner: Owner, events: &[EventTimes], now: Instant) -> Result<()> {
        keep::put_events(self, &owner_text(owner), events, now)
    }

    fn remove_event(&mut self, owner: Owner, event: CalendarEventId) -> Result<()> {
        keep::remove_event(self, &owner_text(owner), &event.to_string())
    }

    fn add_reminders(&mut self, owner: Owner, alarms: &[Alarm], now: Instant) -> Result<()> {
        keep::add_reminders(self, &owner_text(owner), alarms, now)
    }

    fn remove_reminder(&mut self, owner: Owner, reminder: ReminderId) -> Result<()> {
        keep::remove_reminder(self, &owner_text(owner), &reminder.to_string())
    }

    fn forget(&mut self, owner: Owner, party: &Party) -> Result<u64> {
        keep::forget(self, &owner_text(owner), party)
    }

    fn take(&mut self, take: &Take) -> Result<Batch> {
        keep::check_take(take)?;
        let now = take.now.unix_ms();
        let started = std::time::Instant::now();
        let mut extended = false;
        let mut visited: BTreeSet<(String, String)> = BTreeSet::new();
        let mut batch = Batch::default();
        // Series are written out first, so that the oldest really is first.
        while let Some((to, owner, id)) = self
            .stale
            .iter()
            .take_while(|(to, ..)| *to <= now)
            .find(|(_, o, r)| !visited.contains(&(o.clone(), r.clone())))
            .cloned()
        {
            let _ = to;
            visited.insert((owner.clone(), id.clone()));
            extended = true;
            if keep::extend(self, &owner, &id, now)? {
                let reminder = ReminderId::parse(&id)?;
                batch.unplaced.push((keep::owner_of(&owner)?, reminder));
            }
        }
        let shifted = if extended {
            now.saturating_add(keep::millis(started.elapsed()))
        } else {
            now
        };
        let until = shifted.saturating_add(keep::millis(take.lease));
        // Return expired leases to the unleased queue before taking.
        while let Some(first) = self.leased.first().cloned() {
            if first.0 > now {
                break;
            }
            self.leased.pop_first();
            let (_, at, owner, reminder, occurrence) = first;
            let k = (owner.clone(), reminder.clone(), occurrence.clone(), at);
            if let Some(state) = self.entries.get_mut(&k)
                && state.active
                && !state.confirmed
            {
                state.lease_until = None;
                self.queue.insert((at, owner, reminder, occurrence));
            }
        }
        let free: Vec<_> = self
            .queue
            .iter()
            .take_while(|(at, ..)| *at <= now)
            .take(take.limit as usize)
            .cloned()
            .collect();
        for item in free {
            self.queue.remove(&item);
            let (at, owner, reminder, occurrence) = item;
            let alarm = self
                .reminders
                .get(&key(&owner, &reminder))
                .and_then(|r| r.alarm.clone())
                .ok_or_else(keep::damaged)?;
            let k = (owner.clone(), reminder.clone(), occurrence.clone(), at);
            let state = self.entries.get_mut(&k).ok_or_else(keep::damaged)?;
            state.lease_until = Some(until);
            let envelope_id = state.envelope_id;
            self.leased
                .insert((until, at, owner.clone(), reminder, occurrence.clone()));
            batch
                .due
                .push(keep::due(take, &owner, occurrence, at, alarm, envelope_id)?);
        }
        Ok(batch)
    }

    fn still_due(&mut self, key: &DueKey) -> Result<bool> {
        let owner = owner_text(key.owner);
        let reminder = key.reminder.to_string();
        let entry = (
            owner.clone(),
            reminder.clone(),
            key.occurrence.clone(),
            key.at.unix_ms(),
        );
        let active_entry = self
            .entries
            .get(&entry)
            .is_some_and(|s| s.active && !s.confirmed);
        let active_reminder = self
            .reminders
            .get(&(owner, reminder))
            .is_some_and(|r| r.alarm.is_some());
        Ok(active_entry && active_reminder)
    }

    fn confirm(&mut self, keys: &[DueKey]) -> Result<u64> {
        let mut settled = 0;
        for k in keys {
            let owner = owner_text(k.owner);
            let reminder = k.reminder.to_string();
            let at = k.at.unix_ms();
            let entry = (owner.clone(), reminder.clone(), k.occurrence.clone(), at);
            if let Some(state) = self.entries.get_mut(&entry)
                && state.active
                && !state.confirmed
            {
                let old = *state;
                state.confirmed = true;
                self.unindex_entry(&owner, &reminder, &k.occurrence, at, old);
                settled += 1;
            }
        }
        Ok(settled)
    }

    fn next_wake(&mut self) -> Result<Option<Instant>> {
        let queued = self.queue.first().map(|e| e.0);
        let leased = self.leased.first().map(|e| e.0);
        let series = self.stale.first().map(|s| s.0);
        let next = queued.into_iter().chain(leased).chain(series).min();
        next.map(Instant::from_unix_ms).transpose()
    }
}
