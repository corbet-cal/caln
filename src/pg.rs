//! The clock in PostgreSQL, its tables in a schema the caller names.
//!
//! A writing call is one transaction that first takes the owner's lock. Taking
//! due entries serves all owners and locks only the entries it takes, skipping
//! those another worker holds.

use crate::keep::{self, EventRow, ReminderRow, Rows, owner_text, party_text};
use crate::{
    Alarm, Batch, CalendarEventId, Clock, Due, DueKey, EnvelopeId, EventTimes, Instant, Owner,
    Party,
};
use crate::{Refusal, ReminderId, Result, Take};
use std::collections::BTreeMap;
use std::sync::mpsc;
use std::thread::JoinHandle;
use tokio::runtime::Runtime;
use tokio_postgres::config::SslMode;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, NoTls, Statement, Transaction};

/// `{s}` is the schema. Text is compared byte by byte, as the stand-in does.
const TABLES: &str = r#"
CREATE TABLE IF NOT EXISTS {s}.owner_lock (owner text COLLATE "C" PRIMARY KEY);
CREATE TABLE IF NOT EXISTS {s}.event (
    owner text COLLATE "C", id text COLLATE "C",
    sequence bigint NOT NULL, body text,
    PRIMARY KEY (owner, id));
CREATE TABLE IF NOT EXISTS {s}.reminder (
    owner text COLLATE "C", id text COLLATE "C",
    event text COLLATE "C" NOT NULL, party text COLLATE "C", body text,
    expanded_to bigint NOT NULL,
    PRIMARY KEY (owner, id));
CREATE INDEX IF NOT EXISTS reminder_event ON {s}.reminder (owner, event) WHERE body IS NOT NULL;
CREATE INDEX IF NOT EXISTS reminder_party ON {s}.reminder (owner, party) WHERE party IS NOT NULL;
CREATE INDEX IF NOT EXISTS reminder_stale ON {s}.reminder (expanded_to)
    WHERE expanded_to < 9223372036854775807;
CREATE TABLE IF NOT EXISTS {s}.entry (
    owner text COLLATE "C", reminder text COLLATE "C", occurrence text COLLATE "C", at bigint,
    lease_until bigint, confirmed boolean NOT NULL, active boolean NOT NULL,
    envelope_id text COLLATE "C" NOT NULL,
    PRIMARY KEY (owner, reminder, occurrence, at));
CREATE INDEX IF NOT EXISTS entry_queue ON {s}.entry (at, owner, reminder, occurrence)
    WHERE active AND NOT confirmed AND lease_until IS NULL;
CREATE INDEX IF NOT EXISTS entry_leased ON {s}.entry (lease_until, at, owner, reminder, occurrence)
    WHERE active AND NOT confirmed AND lease_until IS NOT NULL;
"#;

/// Every statement, prepared once. In the order of [`SQL`].
#[derive(Clone, Copy)]
enum Q {
    Lock,
    TryLock,
    Event,
    SaveEvent,
    Reminder,
    SaveReminder,
    OfEvent,
    OfParty,
    Open,
    Insert,
    Delete,
    Deactivate,
    DeleteAll,
    Stale,
    Release,
    Claim,
    StillDue,
    Confirm,
    Wake,
}

const SQL: [&str; 19] = [
    "INSERT INTO {s}.owner_lock VALUES ($1) \
     ON CONFLICT (owner) DO UPDATE SET owner = EXCLUDED.owner",
    "SELECT 1 FROM {s}.owner_lock WHERE owner = $1 FOR UPDATE SKIP LOCKED",
    "SELECT sequence, body FROM {s}.event WHERE owner = $1 AND id = $2",
    "INSERT INTO {s}.event VALUES ($1, $2, $3, $4) \
     ON CONFLICT (owner, id) DO UPDATE SET sequence = $3, body = $4",
    "SELECT event, body, expanded_to FROM {s}.reminder WHERE owner = $1 AND id = $2",
    "INSERT INTO {s}.reminder VALUES ($1, $2, $3, $4, $5, $6) \
     ON CONFLICT (owner, id) DO UPDATE SET event = $3, party = $4, body = $5, expanded_to = $6",
    "SELECT id FROM {s}.reminder \
     WHERE owner = $1 AND event = $2 AND body IS NOT NULL ORDER BY id",
    "SELECT id FROM {s}.reminder WHERE owner = $1 AND party = $2 ORDER BY id",
    "SELECT occurrence, at FROM {s}.entry \
     WHERE owner = $1 AND reminder = $2 AND active AND NOT confirmed",
    "INSERT INTO {s}.entry VALUES ($1, $2, $3, $4, NULL, false, true, $5) \
     ON CONFLICT (owner, reminder, occurrence, at) DO UPDATE SET active = true \
     WHERE NOT {s}.entry.confirmed",
    "DELETE FROM {s}.entry \
     WHERE owner = $1 AND reminder = $2 AND occurrence = $3 AND at = $4 \
       AND NOT confirmed AND (lease_until IS NULL OR lease_until <= $5)",
    "UPDATE {s}.entry SET active = false \
     WHERE owner = $1 AND reminder = $2 AND occurrence = $3 AND at = $4 \
       AND active AND NOT confirmed",
    "DELETE FROM {s}.entry WHERE owner = $1 AND reminder = $2",
    "SELECT owner, id FROM {s}.reminder \
     WHERE expanded_to <= $1 AND expanded_to < 9223372036854775807 \
       AND owner <> ALL ($2::text[]) \
     ORDER BY expanded_to LIMIT 500",
    "UPDATE {s}.entry e SET lease_until = NULL FROM ( \
         SELECT owner, reminder, occurrence, at FROM {s}.entry \
         WHERE active AND NOT confirmed AND lease_until <= $1 FOR UPDATE SKIP LOCKED) f \
     WHERE e.owner = f.owner AND e.reminder = f.reminder \
       AND e.occurrence = f.occurrence AND e.at = f.at",
    "WITH free AS MATERIALIZED ( \
         SELECT owner, reminder, occurrence, at FROM {s}.entry \
         WHERE active AND NOT confirmed AND at <= $1 AND lease_until IS NULL \
         ORDER BY at, owner, reminder, occurrence LIMIT $2 FOR UPDATE SKIP LOCKED), \
     mine AS ( \
         UPDATE {s}.entry e SET lease_until = $3 FROM free f \
         WHERE e.owner = f.owner AND e.reminder = f.reminder \
           AND e.occurrence = f.occurrence AND e.at = f.at \
         RETURNING e.owner, e.reminder, e.occurrence, e.at, e.envelope_id) \
     SELECT m.owner, m.occurrence, m.at, r.body, m.envelope_id FROM mine m \
     JOIN {s}.reminder r ON r.owner = m.owner AND r.id = m.reminder \
     ORDER BY m.at, m.owner, m.reminder, m.occurrence",
    "SELECT 1 FROM {s}.entry e \
     JOIN {s}.reminder r ON r.owner = e.owner AND r.id = e.reminder \
     WHERE e.owner = $1 AND e.reminder = $2 AND e.occurrence = $3 AND e.at = $4 \
       AND e.active AND NOT e.confirmed AND r.body IS NOT NULL \
       AND e.lease_until = $5 AND e.lease_until > $6",
    "UPDATE {s}.entry e SET confirmed = true \
     FROM unnest($2::text[], $3::text[], $4::bigint[]) AS k (reminder, occurrence, at) \
     WHERE e.owner = $1 AND e.reminder = k.reminder AND e.occurrence = k.occurrence \
       AND e.at = k.at AND e.active AND NOT e.confirmed",
    "SELECT LEAST( \
         (SELECT min(at) FROM {s}.entry \
          WHERE active AND NOT confirmed AND lease_until IS NULL AND at > $1), \
         (SELECT min(lease_until) FROM {s}.entry \
          WHERE active AND NOT confirmed AND lease_until > $1), \
         (SELECT min(expanded_to) FROM {s}.reminder \
          WHERE expanded_to > $1 AND expanded_to < 9223372036854775807))",
];

/// The message of the database can quote data, so it is not passed on.
fn failed(_: tokio_postgres::Error) -> Refusal {
    Refusal::unavailable("database operation failed")
}

fn disconnected() -> Refusal {
    Refusal::unavailable("database worker stopped")
}

enum Cmd {
    PutEvents(Owner, Vec<EventTimes>, Instant, mpsc::Sender<Result<()>>),
    RemoveEvent(Owner, CalendarEventId, mpsc::Sender<Result<()>>),
    AddReminders(Owner, Vec<Alarm>, Instant, mpsc::Sender<Result<()>>),
    RemoveReminder(Owner, ReminderId, mpsc::Sender<Result<()>>),
    Forget(Owner, Party, mpsc::Sender<Result<u64>>),
    Take(Take, mpsc::Sender<Result<Batch>>),
    /// The key, the end of the lease, now.
    StillDue(DueKey, i64, i64, mpsc::Sender<Result<bool>>),
    Confirm(Vec<DueKey>, mpsc::Sender<Result<u64>>),
    NextWake(mpsc::Sender<Result<Option<Instant>>>),
}

/// A clock on one connection. Several may work on the same schema at once.
/// Runs its Tokio runtime on a dedicated thread so callers inside an existing
/// Tokio runtime never panic.
pub struct Pg {
    tx: Option<mpsc::Sender<Cmd>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Pg {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct PgInner {
    client: Client,
    statements: Vec<Statement>,
    /// The time of the last `take`, if it found nothing to give out and nothing was written here since.
    nothing_at: Option<i64>,
    // last, so that the connection's task outlives the client
    rt: Runtime,
}

/// One transaction, seen as rows.
struct Tx<'a> {
    rt: &'a Runtime,
    tx: Transaction<'a>,
    statements: &'a [Statement],
}

impl Tx<'_> {
    fn run(&self, q: Q, params: &[&(dyn ToSql + Sync)]) -> Result<u64> {
        self.rt
            .block_on(self.tx.execute(&self.statements[q as usize], params))
            .map_err(failed)
    }

    fn rows(&self, q: Q, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<tokio_postgres::Row>> {
        self.rt
            .block_on(self.tx.query(&self.statements[q as usize], params))
            .map_err(failed)
    }

    fn commit(self) -> Result<()> {
        self.rt.block_on(self.tx.commit()).map_err(failed)
    }
}

fn read<T: serde::de::DeserializeOwned>(body: Option<String>) -> Result<Option<T>> {
    body.map(|b| serde_json::from_str(&b).map_err(|_| keep::damaged()))
        .transpose()
}

fn write<T: serde::Serialize>(value: Option<&T>) -> Result<Option<String>> {
    value
        .map(|v| serde_json::to_string(v).map_err(|_| keep::damaged()))
        .transpose()
}

impl Rows for Tx<'_> {
    fn event(&mut self, owner: &str, id: &str) -> Result<Option<EventRow>> {
        let Some(row) = self.rows(Q::Event, &[&owner, &id])?.pop() else {
            return Ok(None);
        };
        Ok(Some(EventRow {
            sequence: u32::try_from(row.get::<_, i64>(0)).map_err(|_| keep::damaged())?,
            body: read(row.get(1))?,
        }))
    }

    fn save_event(&mut self, owner: &str, id: &str, row: &EventRow) -> Result<()> {
        let body = write(row.body.as_ref())?;
        let sequence = i64::from(row.sequence);
        self.run(Q::SaveEvent, &[&owner, &id, &sequence, &body])?;
        Ok(())
    }

    fn reminder(&mut self, owner: &str, id: &str) -> Result<Option<ReminderRow>> {
        let Some(row) = self.rows(Q::Reminder, &[&owner, &id])?.pop() else {
            return Ok(None);
        };
        Ok(Some(ReminderRow {
            event: row.get(0),
            alarm: read(row.get(1))?,
            expanded_to: row.get(2),
        }))
    }

    fn save_reminder(&mut self, owner: &str, id: &str, row: &ReminderRow) -> Result<()> {
        let body = write(row.alarm.as_ref())?;
        let party = row
            .alarm
            .as_ref()
            .and_then(|a| a.to.as_ref())
            .map(party_text);
        self.run(
            Q::SaveReminder,
            &[&owner, &id, &row.event, &party, &body, &row.expanded_to],
        )?;
        Ok(())
    }

    fn of_event(&mut self, owner: &str, event: &str) -> Result<Vec<String>> {
        let rows = self.rows(Q::OfEvent, &[&owner, &event])?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }

    fn of_party(&mut self, owner: &str, party: &str) -> Result<Vec<String>> {
        let rows = self.rows(Q::OfParty, &[&owner, &party])?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }

    fn open(&mut self, owner: &str, reminder: &str) -> Result<Vec<(String, i64)>> {
        let rows = self.rows(Q::Open, &[&owner, &reminder])?;
        Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
    }

    fn insert(&mut self, owner: &str, reminder: &str, occurrence: &str, at: i64) -> Result<()> {
        let envelope_id = EnvelopeId::mint()?.to_string();
        self.run(
            Q::Insert,
            &[&owner, &reminder, &occurrence, &at, &envelope_id],
        )?;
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
        let deleted = self.run(Q::Delete, &[&owner, &reminder, &occurrence, &at, &now])?;
        if deleted == 0 {
            self.run(Q::Deactivate, &[&owner, &reminder, &occurrence, &at])?;
        }
        Ok(())
    }

    fn delete_all(&mut self, owner: &str, reminder: &str) -> Result<()> {
        self.run(Q::DeleteAll, &[&owner, &reminder])?;
        Ok(())
    }
}

impl PgInner {
    fn connect(config: tokio_postgres::Config, schema: String) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .map_err(|_| Refusal::unavailable("failed to start database runtime"))?;
        let (client, statements) = rt.block_on(async {
            let (mut client, connection) = config.connect(NoTls).await.map_err(failed)?;
            tokio::spawn(async move {
                let _ = connection.await;
            });
            let tx = client.transaction().await.map_err(failed)?;
            // two processes starting at once must not both create
            tx.execute("SELECT pg_advisory_xact_lock(hashtext($1))", &[&schema])
                .await
                .map_err(failed)?;
            // Only when missing: creating an index locks its table even when it
            // is there, which would stall the writers of a running clock.
            let last = format!("{schema}.entry_leased");
            let made: bool = tx
                .query_one("SELECT to_regclass($1::text) IS NOT NULL", &[&last])
                .await
                .map_err(failed)?
                .get(0);
            if !made {
                let tables = format!("CREATE SCHEMA IF NOT EXISTS {{s}};{TABLES}");
                tx.batch_execute(&tables.replace("{s}", &schema))
                    .await
                    .map_err(failed)?;
            }
            tx.commit().await.map_err(failed)?;
            let mut statements = Vec::with_capacity(SQL.len());
            for sql in SQL {
                let sql = sql.replace("{s}", &schema);
                statements.push(client.prepare(&sql).await.map_err(failed)?);
            }
            Ok::<_, Refusal>((client, statements))
        })?;
        Ok(PgInner {
            client,
            statements,
            nothing_at: None,
            rt,
        })
    }

    fn begin(&mut self) -> Result<Tx<'_>> {
        let tx = self
            .rt
            .block_on(self.client.transaction())
            .map_err(failed)?;
        Ok(Tx {
            rt: &self.rt,
            tx,
            statements: &self.statements,
        })
    }

    /// One transaction under the owner's lock; dropped on an error, which
    /// takes back what it wrote. What it writes may be due at once.
    fn locked<T>(&mut self, owner: &str, work: impl FnOnce(&mut Tx<'_>) -> Result<T>) -> Result<T> {
        self.nothing_at = None;
        let mut tx = self.begin()?;
        tx.run(Q::Lock, &[&owner])?;
        let out = work(&mut tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Writes out every series that is used up, a transaction per owner. An owner another worker is busy with is
    /// left to it, so that one owner never holds up the others. Returns whether any series was written out.
    fn extend_all(&mut self, now: i64, batch: &mut Batch) -> Result<bool> {
        let mut extended = false;
        let mut busy: Vec<String> = Vec::new();
        loop {
            let tx = self.begin()?;
            let found = tx.rows(Q::Stale, &[&now, &busy])?;
            tx.commit()?;
            if found.is_empty() {
                return Ok(extended);
            }
            let mut by_owner: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for row in found {
                by_owner.entry(row.get(0)).or_default().push(row.get(1));
            }
            for (owner, ids) in by_owner {
                let mut tx = self.begin()?;
                if tx.rows(Q::TryLock, &[&owner])?.is_empty() {
                    busy.push(owner);
                    continue;
                }
                let who = keep::owner_of(&owner)?;
                for id in &ids {
                    if keep::extend(&mut tx, &owner, id, now)? {
                        batch.unplaced.push((who, ReminderId::parse(id)?));
                    }
                }
                tx.commit()?;
                extended = true;
            }
        }
    }

    fn take(&mut self, take: &Take) -> Result<Batch> {
        keep::check_take(take)?;
        let now = take.now.unix_ms();
        let started = std::time::Instant::now();
        let mut batch = Batch::default();
        let extended = self.extend_all(now, &mut batch)?;
        let shifted = if extended {
            now.saturating_add(keep::millis(started.elapsed()))
        } else {
            now
        };
        let until = shifted.saturating_add(keep::millis(take.lease));
        let tx = self.begin()?;
        let limit = i64::from(take.limit);
        tx.run(Q::Release, &[&now])?;
        for row in tx.rows(Q::Claim, &[&now, &limit, &until])? {
            let alarm: Alarm = read(row.get(3))?.ok_or_else(keep::damaged)?;
            let owner: String = row.get(0);
            let envelope_id = EnvelopeId::parse(row.get::<_, &str>(4))?;
            batch.due.push(keep::due(
                take,
                &owner,
                row.get(1),
                row.get(2),
                alarm,
                envelope_id,
                until,
            )?);
        }
        tx.commit()?;
        self.nothing_at = batch.due.is_empty().then_some(now);
        Ok(batch)
    }

    /// Asks what is committed and waits for nobody: a change that is still being written has not happened yet.
    /// Waiting for it would hold up the reports of all others, and the lease could run out meanwhile.
    fn still_due(&mut self, key: &DueKey, lease: i64, now: i64) -> Result<bool> {
        let owner = owner_text(key.owner);
        let reminder = key.reminder.to_string();
        let at = key.at.unix_ms();
        let tx = self.begin()?;
        let found = tx.rows(
            Q::StillDue,
            &[&owner, &reminder, &key.occurrence, &at, &lease, &now],
        )?;
        tx.commit()?;
        Ok(!found.is_empty())
    }

    fn confirm(&mut self, keys: &[DueKey]) -> Result<u64> {
        type Columns = (Vec<String>, Vec<String>, Vec<i64>);
        let mut by_owner: BTreeMap<String, Columns> = BTreeMap::new();
        for k in keys {
            let columns = by_owner.entry(owner_text(k.owner)).or_default();
            columns.0.push(k.reminder.to_string());
            columns.1.push(k.occurrence.clone());
            columns.2.push(k.at.unix_ms());
        }
        let mut settled = 0;
        for (owner, (reminders, occurrences, times)) in by_owner {
            settled += self.locked(&owner, |tx| {
                tx.run(Q::Confirm, &[&owner, &reminders, &occurrences, &times])
            })?;
        }
        Ok(settled)
    }

    /// What is overdue although the last `take` found nothing is held by another worker. It is asked for again a
    /// second later, not at once: asking without a pause until that worker is done would only keep a processor busy.
    fn next_wake(&mut self) -> Result<Option<Instant>> {
        let nothing_at = self.nothing_at;
        let tx = self.begin()?;
        let after = |time: i64| -> Result<Option<i64>> {
            let rows = tx.rows(Q::Wake, &[&time])?;
            Ok(rows.first().and_then(|r| r.get::<_, Option<i64>>(0)))
        };
        let mut next = after(i64::MIN)?;
        if let (Some(first), Some(asked)) = (next, nothing_at)
            && first <= asked
        {
            let again = asked.saturating_add(1000);
            next = Some(after(asked)?.map_or(again, |t| t.min(again)));
        }
        tx.commit()?;
        next.map(Instant::from_unix_ms).transpose()
    }
}

impl Pg {
    /// Connects and makes the tables in `schema` if they are missing. The
    /// connection is not encrypted; a string that demands TLS is refused.
    pub fn connect(conninfo: &str, schema: &str) -> Result<Self> {
        let name = schema.as_bytes();
        let plain = |c: &u8| c.is_ascii_lowercase() || *c == b'_';
        if !(1..=63).contains(&name.len())
            || !plain(&name[0])
            || !name.iter().all(|c| plain(c) || c.is_ascii_digit())
        {
            return Err(Refusal::invalid("schema name: 1 to 63 of a-z, 0-9, _"));
        }
        let config: tokio_postgres::Config = conninfo
            .parse()
            .map_err(|_| Refusal::invalid("invalid database connection address"))?;
        if !matches!(config.get_ssl_mode(), SslMode::Disable | SslMode::Prefer) {
            return Err(Refusal::invalid("TLS is not configured on this connection"));
        }
        let schema = schema.to_owned();
        let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        let thread = std::thread::Builder::new()
            .name("caln-pg".to_owned())
            .spawn(move || {
                let mut inner = match PgInner::connect(config, schema) {
                    Ok(inner) => {
                        let _ = ready_tx.send(Ok(()));
                        inner
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        Cmd::PutEvents(owner, events, now, reply) => {
                            let o = owner_text(owner);
                            let res = inner.locked(&o, |tx| keep::put_events(tx, &o, &events, now));
                            let _ = reply.send(res);
                        }
                        Cmd::RemoveEvent(owner, event, reply) => {
                            let (o, id) = (owner_text(owner), event.to_string());
                            let res = inner.locked(&o, |tx| keep::remove_event(tx, &o, &id));
                            let _ = reply.send(res);
                        }
                        Cmd::AddReminders(owner, alarms, now, reply) => {
                            let o = owner_text(owner);
                            let res =
                                inner.locked(&o, |tx| keep::add_reminders(tx, &o, &alarms, now));
                            let _ = reply.send(res);
                        }
                        Cmd::RemoveReminder(owner, reminder, reply) => {
                            let (o, id) = (owner_text(owner), reminder.to_string());
                            let res = inner.locked(&o, |tx| keep::remove_reminder(tx, &o, &id));
                            let _ = reply.send(res);
                        }
                        Cmd::Forget(owner, party, reply) => {
                            let o = owner_text(owner);
                            let res = inner.locked(&o, |tx| keep::forget(tx, &o, &party));
                            let _ = reply.send(res);
                        }
                        Cmd::Take(take, reply) => {
                            let _ = reply.send(inner.take(&take));
                        }
                        Cmd::StillDue(key, lease, now, reply) => {
                            let _ = reply.send(inner.still_due(&key, lease, now));
                        }
                        Cmd::Confirm(keys, reply) => {
                            let _ = reply.send(inner.confirm(&keys));
                        }
                        Cmd::NextWake(reply) => {
                            let _ = reply.send(inner.next_wake());
                        }
                    }
                }
            })
            .map_err(|_| Refusal::unavailable("failed to start database thread"))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Pg {
                tx: Some(cmd_tx),
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err(disconnected())
            }
        }
    }

    fn call<T>(&self, build: impl FnOnce(mpsc::Sender<Result<T>>) -> Cmd) -> Result<T> {
        let (reply_tx, reply_rx) = mpsc::channel();
        let tx = self.tx.as_ref().ok_or_else(disconnected)?;
        tx.send(build(reply_tx)).map_err(|_| disconnected())?;
        reply_rx.recv().map_err(|_| disconnected())?
    }
}

impl Clock for Pg {
    fn put_events(&mut self, owner: Owner, events: &[EventTimes], now: Instant) -> Result<()> {
        let events = events.to_vec();
        self.call(|reply| Cmd::PutEvents(owner, events, now, reply))
    }

    fn remove_event(&mut self, owner: Owner, event: CalendarEventId) -> Result<()> {
        self.call(|reply| Cmd::RemoveEvent(owner, event, reply))
    }

    fn add_reminders(&mut self, owner: Owner, alarms: &[Alarm], now: Instant) -> Result<()> {
        let alarms = alarms.to_vec();
        self.call(|reply| Cmd::AddReminders(owner, alarms, now, reply))
    }

    fn remove_reminder(&mut self, owner: Owner, reminder: ReminderId) -> Result<()> {
        self.call(|reply| Cmd::RemoveReminder(owner, reminder, reply))
    }

    fn forget(&mut self, owner: Owner, party: &Party) -> Result<u64> {
        let party = party.clone();
        self.call(|reply| Cmd::Forget(owner, party, reply))
    }

    fn take(&mut self, take: &Take) -> Result<Batch> {
        let take = *take;
        self.call(|reply| Cmd::Take(take, reply))
    }

    fn still_due(&mut self, due: &Due, now: Instant) -> Result<bool> {
        let (key, lease) = (due.key.clone(), due.lease_until.unix_ms());
        self.call(|reply| Cmd::StillDue(key, lease, now.unix_ms(), reply))
    }

    fn confirm(&mut self, keys: &[DueKey]) -> Result<u64> {
        let keys = keys.to_vec();
        self.call(|reply| Cmd::Confirm(keys, reply))
    }

    fn next_wake(&mut self) -> Result<Option<Instant>> {
        self.call(Cmd::NextWake)
    }
}
