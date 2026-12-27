//! The clock in PostgreSQL, its tables in a schema the caller names.
//!
//! A writing call is one transaction that first takes the owner's lock. Taking
//! due entries serves all owners and locks only the entries it takes, skipping
//! those another worker holds.

use crate::keep::{self, EventRow, ReminderRow, Rows, owner_text, party_text};
use crate::{Alarm, Batch, CalendarEventId, Clock, DueKey, EventTimes, Instant, Owner, Party};
use crate::{Refusal, ReminderId, Result, Take};
use std::collections::BTreeMap;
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
    lease_until bigint NOT NULL, confirmed boolean NOT NULL,
    PRIMARY KEY (owner, reminder, occurrence, at));
CREATE INDEX IF NOT EXISTS entry_queue ON {s}.entry (at, owner, reminder, occurrence)
    WHERE NOT confirmed;
CREATE INDEX IF NOT EXISTS entry_wake ON {s}.entry ((GREATEST(at, lease_until)))
    WHERE NOT confirmed;
"#;

/// Every statement, prepared once. In the order of [`SQL`].
#[derive(Clone, Copy)]
enum Q {
    Lock,
    Event,
    SaveEvent,
    Reminder,
    SaveReminder,
    OfEvent,
    OfParty,
    Open,
    Insert,
    Delete,
    DeleteAll,
    Stale,
    Claim,
    Confirm,
    Wake,
}

const SQL: [&str; 15] = [
    "INSERT INTO {s}.owner_lock VALUES ($1) \
     ON CONFLICT (owner) DO UPDATE SET owner = EXCLUDED.owner",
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
     WHERE owner = $1 AND reminder = $2 AND NOT confirmed",
    "INSERT INTO {s}.entry VALUES ($1, $2, $3, $4, -9223372036854775808, false) \
     ON CONFLICT DO NOTHING",
    "DELETE FROM {s}.entry \
     WHERE owner = $1 AND reminder = $2 AND occurrence = $3 AND at = $4 AND NOT confirmed",
    "DELETE FROM {s}.entry WHERE owner = $1 AND reminder = $2",
    "SELECT owner, id FROM {s}.reminder \
     WHERE expanded_to <= $1 AND expanded_to < 9223372036854775807 \
     ORDER BY expanded_to LIMIT 500",
    "WITH free AS MATERIALIZED ( \
         SELECT owner, reminder, occurrence, at FROM {s}.entry \
         WHERE NOT confirmed AND at <= $1 AND lease_until <= $1 \
         ORDER BY at, owner, reminder, occurrence LIMIT $2 FOR UPDATE SKIP LOCKED), \
     mine AS ( \
         UPDATE {s}.entry e SET lease_until = $3 FROM free f \
         WHERE e.owner = f.owner AND e.reminder = f.reminder \
           AND e.occurrence = f.occurrence AND e.at = f.at \
         RETURNING e.owner, e.reminder, e.occurrence, e.at) \
     SELECT m.owner, m.occurrence, m.at, r.body FROM mine m \
     JOIN {s}.reminder r ON r.owner = m.owner AND r.id = m.reminder \
     ORDER BY m.at, m.owner, m.reminder, m.occurrence",
    "UPDATE {s}.entry e SET confirmed = true \
     FROM unnest($2::text[], $3::text[], $4::bigint[]) AS k (reminder, occurrence, at) \
     WHERE e.owner = $1 AND e.reminder = k.reminder AND e.occurrence = k.occurrence \
       AND e.at = k.at AND NOT e.confirmed",
    "SELECT LEAST( \
         (SELECT min(GREATEST(at, lease_until)) FROM {s}.entry WHERE NOT confirmed), \
         (SELECT min(expanded_to) FROM {s}.reminder WHERE expanded_to < 9223372036854775807))",
];

/// The message of the database can quote data, so it is not passed on.
fn failed(_: tokio_postgres::Error) -> Refusal {
    Refusal::unavailable("database operation failed")
}

/// A clock on one connection. Several may work on the same schema at once.
pub struct Pg {
    client: Client,
    statements: Vec<Statement>,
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
        self.run(Q::Insert, &[&owner, &reminder, &occurrence, &at])?;
        Ok(())
    }

    fn delete(&mut self, owner: &str, reminder: &str, occurrence: &str, at: i64) -> Result<()> {
        self.run(Q::Delete, &[&owner, &reminder, &occurrence, &at])?;
        Ok(())
    }

    fn delete_all(&mut self, owner: &str, reminder: &str) -> Result<()> {
        self.run(Q::DeleteAll, &[&owner, &reminder])?;
        Ok(())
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
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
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
            let last = format!("{schema}.entry_wake");
            let made: bool = tx
                .query_one("SELECT to_regclass($1::text) IS NOT NULL", &[&last])
                .await
                .map_err(failed)?
                .get(0);
            if !made {
                let tables = format!("CREATE SCHEMA IF NOT EXISTS {{s}};{TABLES}");
                tx.batch_execute(&tables.replace("{s}", schema))
                    .await
                    .map_err(failed)?;
            }
            tx.commit().await.map_err(failed)?;
            let mut statements = Vec::with_capacity(SQL.len());
            for sql in SQL {
                let sql = sql.replace("{s}", schema);
                statements.push(client.prepare(&sql).await.map_err(failed)?);
            }
            Ok::<_, Refusal>((client, statements))
        })?;
        Ok(Pg {
            client,
            statements,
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
    /// takes back what it wrote.
    fn locked<T>(&mut self, owner: &str, work: impl FnOnce(&mut Tx<'_>) -> Result<T>) -> Result<T> {
        let mut tx = self.begin()?;
        tx.run(Q::Lock, &[&owner])?;
        let out = work(&mut tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Writes out every series that is used up, a transaction per owner.
    fn extend_all(&mut self, now: i64, batch: &mut Batch) -> Result<()> {
        loop {
            let tx = self.begin()?;
            let found = tx.rows(Q::Stale, &[&now])?;
            tx.commit()?;
            if found.is_empty() {
                return Ok(());
            }
            let mut by_owner: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for row in found {
                by_owner.entry(row.get(0)).or_default().push(row.get(1));
            }
            for (owner, ids) in by_owner {
                let unplaced = self.locked(&owner, |tx| {
                    let mut unplaced = Vec::new();
                    for id in &ids {
                        if keep::extend(tx, &owner, id, now)? {
                            unplaced.push(ReminderId::parse(id)?);
                        }
                    }
                    Ok(unplaced)
                })?;
                let who = keep::owner_of(&owner)?;
                batch
                    .unplaced
                    .extend(unplaced.into_iter().map(|id| (who, id)));
            }
        }
    }
}

impl Clock for Pg {
    fn put_events(&mut self, owner: Owner, events: &[EventTimes], now: Instant) -> Result<()> {
        let owner = owner_text(owner);
        self.locked(&owner, |tx| keep::put_events(tx, &owner, events, now))
    }

    fn remove_event(&mut self, owner: Owner, event: CalendarEventId) -> Result<()> {
        let (owner, id) = (owner_text(owner), event.to_string());
        self.locked(&owner, |tx| keep::remove_event(tx, &owner, &id))
    }

    fn add_reminders(&mut self, owner: Owner, alarms: &[Alarm], now: Instant) -> Result<()> {
        let owner = owner_text(owner);
        self.locked(&owner, |tx| keep::add_reminders(tx, &owner, alarms, now))
    }

    fn remove_reminder(&mut self, owner: Owner, reminder: ReminderId) -> Result<()> {
        let (owner, id) = (owner_text(owner), reminder.to_string());
        self.locked(&owner, |tx| keep::remove_reminder(tx, &owner, &id))
    }

    fn forget(&mut self, owner: Owner, party: &Party) -> Result<u64> {
        let owner = owner_text(owner);
        self.locked(&owner, |tx| keep::forget(tx, &owner, party))
    }

    fn take(&mut self, take: &Take) -> Result<Batch> {
        keep::check_take(take)?;
        let now = take.now.unix_ms();
        let mut batch = Batch::default();
        self.extend_all(now, &mut batch)?;
        let until = now.saturating_add(keep::millis(take.lease));
        let tx = self.begin()?;
        let limit = i64::from(take.limit);
        for row in tx.rows(Q::Claim, &[&now, &limit, &until])? {
            let alarm: Alarm = read(row.get(3))?.ok_or_else(keep::damaged)?;
            let owner: String = row.get(0);
            batch
                .due
                .push(keep::due(take, &owner, row.get(1), row.get(2), alarm)?);
        }
        tx.commit()?;
        Ok(batch)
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

    fn next_wake(&mut self) -> Result<Option<Instant>> {
        let tx = self.begin()?;
        let next: Option<i64> = tx
            .rows(Q::Wake, &[])?
            .first()
            .and_then(|r| r.get::<_, Option<i64>>(0));
        tx.commit()?;
        next.map(Instant::from_unix_ms).transpose()
    }
}
