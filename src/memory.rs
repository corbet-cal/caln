//! The clock in memory: the stand-in for tests, gone when dropped.

use crate::keep::{self, EventRow, ReminderRow, Rows, owner_text, party_text};
use crate::plan::DONE;
use crate::{Alarm, Batch, CalendarEventId, Clock, DueKey, EventTimes, Instant, Owner, Party};
use crate::{ReminderId, Result, Take};
use std::collections::{BTreeMap, BTreeSet};

type Key = (String, String);

#[derive(Clone, Copy)]
struct State {
    lease_until: i64,
    confirmed: bool,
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
    /// (at, owner, reminder, occurrence) of unconfirmed entries
    queue: BTreeSet<(i64, String, String, String)>,
    /// (the later of at and lease, then the entry) of unconfirmed entries
    wake: BTreeSet<(i64, String, String, String, i64)>,
}

fn key(a: &str, b: &str) -> Key {
    (a.to_owned(), b.to_owned())
}

impl Memory {
    fn drop_entry(&mut self, owner: &str, reminder: &str, occurrence: &str, at: i64) {
        let k = (
            owner.to_owned(),
            reminder.to_owned(),
            occurrence.to_owned(),
            at,
        );
        if let Some(state) = self.entries.remove(&k) {
            let (owner, reminder, occurrence, at) = k;
            self.queue
                .remove(&(at, owner.clone(), reminder.clone(), occurrence.clone()));
            let woken = at.max(state.lease_until);
            self.wake.remove(&(woken, owner, reminder, occurrence, at));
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
            .filter(|(.., state)| !state.confirmed)
            .map(|(occurrence, at, _)| (occurrence, at))
            .collect())
    }

    fn insert(&mut self, owner: &str, reminder: &str, occurrence: &str, at: i64) -> Result<()> {
        let (o, r, c) = (owner.to_owned(), reminder.to_owned(), occurrence.to_owned());
        self.entries
            .entry((o.clone(), r.clone(), c.clone(), at))
            .or_insert_with(|| {
                self.queue.insert((at, o.clone(), r.clone(), c.clone()));
                self.wake.insert((at, o, r, c, at));
                State {
                    lease_until: i64::MIN,
                    confirmed: false,
                }
            });
        Ok(())
    }

    fn delete(&mut self, owner: &str, reminder: &str, occurrence: &str, at: i64) -> Result<()> {
        self.drop_entry(owner, reminder, occurrence, at);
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
        let mut batch = Batch::default();
        // Series are written out first, so that the oldest really is first.
        while let Some((to, owner, id)) = self.stale.first().cloned() {
            if to > now {
                break;
            }
            if keep::extend(self, &owner, &id, now)? {
                let reminder = ReminderId::parse(&id)?;
                batch.unplaced.push((keep::owner_of(&owner)?, reminder));
            }
        }
        let free: Vec<_> = self
            .queue
            .iter()
            .take_while(|(at, ..)| *at <= now)
            .filter(|(at, o, r, c)| {
                let k = (o.clone(), r.clone(), c.clone(), *at);
                self.entries.get(&k).is_some_and(|s| s.lease_until <= now)
            })
            .take(take.limit as usize)
            .cloned()
            .collect();
        let until = now.saturating_add(keep::millis(take.lease));
        for (at, owner, reminder, occurrence) in free {
            let alarm = self
                .reminders
                .get(&key(&owner, &reminder))
                .and_then(|r| r.alarm.clone())
                .ok_or_else(keep::damaged)?;
            let k = (owner.clone(), reminder.clone(), occurrence.clone(), at);
            let state = self.entries.get_mut(&k).ok_or_else(keep::damaged)?;
            let before = at.max(state.lease_until);
            state.lease_until = until;
            let (o, r, c) = (owner.clone(), reminder, occurrence.clone());
            self.wake
                .remove(&(before, o.clone(), r.clone(), c.clone(), at));
            self.wake.insert((at.max(until), o, r, c, at));
            batch
                .due
                .push(keep::due(take, &owner, occurrence, at, alarm)?);
        }
        Ok(batch)
    }

    fn confirm(&mut self, keys: &[DueKey]) -> Result<u64> {
        let mut settled = 0;
        for k in keys {
            let owner = owner_text(k.owner);
            let reminder = k.reminder.to_string();
            let at = k.at.unix_ms();
            let entry = (owner.clone(), reminder.clone(), k.occurrence.clone(), at);
            if let Some(state) = self.entries.get_mut(&entry)
                && !state.confirmed
            {
                state.confirmed = true;
                let woken = at.max(state.lease_until);
                self.queue
                    .remove(&(at, owner.clone(), reminder.clone(), k.occurrence.clone()));
                self.wake
                    .remove(&(woken, owner, reminder, k.occurrence.clone(), at));
                settled += 1;
            }
        }
        Ok(settled)
    }

    fn next_wake(&mut self) -> Result<Option<Instant>> {
        let entry = self.wake.first().map(|w| w.0);
        let series = self.stale.first().map(|s| s.0);
        let next = entry.into_iter().chain(series).min();
        next.map(Instant::from_unix_ms).transpose()
    }
}
