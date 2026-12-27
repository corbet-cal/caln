//! From an event and a reminder to the planned times. Pure: no store, no clock.

use crate::{EventTimes, Moment, Time, Trigger};
use crate::{Instant, Refusal, Result};
use calz::jiff::civil::DateTime;
use calz::jiff::tz::TimeZone;
use calz::jiff::{Timestamp, ToSpan};
use serde_json::{Map, Value};

pub(crate) const DAY: i64 = 86_400_000;
/// How far ahead a series is written out. After this the clock asks to be
/// woken to write out the next stretch.
pub(crate) const HORIZON: i64 = 8 * DAY;
/// Room for zone offsets and clock changes around a span.
pub(crate) const SLACK: i64 = 2 * DAY;
/// `expanded_to` of a reminder that needs no further writing out.
pub(crate) const DONE: i64 = i64::MAX;
/// A series with more occurrences than this is not searched for its end.
const COUNTED: u64 = 10_000;

pub(crate) struct Item {
    pub occurrence: String,
    pub at: i64,
}

#[derive(Default)]
pub(crate) struct Plan {
    /// The planned times asked for.
    pub items: Vec<(Item, i64)>,
    pub recurring: bool,
    /// Nothing can follow after the span asked for.
    pub done: bool,
    pub unplaced: bool,
}

pub(crate) fn unplaceable() -> Refusal {
    Refusal::invalid("the times of the event cannot be placed")
}

/// The wall-clock text of an instant in a zone.
pub(crate) fn local(at: Instant, tz: &TimeZone) -> Result<String> {
    let t = Timestamp::from_millisecond(at.unix_ms()).map_err(|_| unplaceable())?;
    let wall = t.to_zoned_datetime(tz.clone()).datetime();
    Ok(wall.strftime("%Y-%m-%dT%H:%M:%S").to_string())
}

/// How long before the start of an occurrence the reminder is, at least and at
/// most.
pub(crate) fn ahead(moment: &Moment) -> (i64, i64) {
    match *moment {
        Moment::Trigger(Trigger::BeforeStart(m)) => {
            let ms = i64::from(m) * 60_000;
            (ms, ms)
        }
        Moment::Trigger(Trigger::At(_)) => (0, 0),
        Moment::OnDay { days_before, .. } => {
            let d = i64::from(days_before) * DAY;
            (d - SLACK, d + SLACK)
        }
    }
}

/// The planned time for an occurrence that starts at `start` in `tz`.
fn planned(moment: &Moment, start: Timestamp, tz: &TimeZone) -> Option<i64> {
    let at = match *moment {
        Moment::Trigger(Trigger::At(at)) => at.unix_ms(),
        Moment::Trigger(Trigger::BeforeStart(_)) => start.as_millisecond() - ahead(moment).0,
        Moment::OnDay { days_before, at } => {
            let day = start.to_zoned_datetime(tz.clone()).date();
            let day = day.checked_sub(i64::from(days_before).days()).ok()?;
            let wall = day
                .at(0, 0, 0, 0)
                .checked_add(i64::from(at.minutes()).minutes())
                .ok()?;
            // jiff's default is the rule promised: after a gap, first of two.
            wall.to_zoned_datetime(tz.clone())
                .ok()?
                .timestamp()
                .as_millisecond()
        }
    };
    Instant::from_unix_ms(at).ok().map(Instant::unix_ms)
}

/// The planned times of one reminder with `from <= at < to`, and also those
/// before `from` whose occurrence is not over at `running`. A single event and a
/// fixed instant give their one time whatever is asked.
pub(crate) fn plan(event: &EventTimes, moment: &Moment, from: i64, to: i64, running: i64) -> Plan {
    let mut out = Plan {
        done: true,
        ..Plan::default()
    };
    match event.time() {
        Time::Single {
            start,
            end,
            zone,
            cancelled,
        } => {
            if *cancelled {
                return out;
            }
            let found = calz::zone(zone.as_str()).and_then(|tz| {
                let t = Timestamp::from_millisecond(start.unix_ms()).ok()?;
                planned(moment, t, &tz)
            });
            match found {
                Some(at) => {
                    let item = Item {
                        occurrence: String::new(),
                        at,
                    };
                    out.items.push((item, end.unix_ms()));
                }
                None => out.unplaced = true,
            }
        }
        Time::Series { floating, members } => series(
            &mut out,
            floating.as_str(),
            members,
            moment,
            from,
            to,
            running,
        ),
    }
    out
}

/// A local time of the event read as if it were UTC: good enough to choose the
/// span to expand, which has slack on both sides.
fn rough(text: &str) -> Option<i64> {
    let wall: DateTime = text.parse().ok()?;
    let t = wall.to_zoned_datetime(TimeZone::UTC).ok()?;
    Some(t.timestamp().as_millisecond())
}

fn stamp(ms: i64) -> Timestamp {
    // Far outside any instant of ours, but inside what jiff holds.
    let edge = 250_000_000_000_000;
    Timestamp::from_millisecond(ms.clamp(-edge, edge)).unwrap_or(Timestamp::UNIX_EPOCH)
}

/// The last local start a rule can give, if it has an end that is cheap to find.
fn rule_end(members: &Map<String, Value>, rule: &Value) -> Option<i64> {
    if let Some(until) = rule.get("until").and_then(Value::as_str) {
        return rough(until);
    }
    let count = rule.get("count")?.as_u64().filter(|c| *c <= COUNTED)?;
    let start: DateTime = members.get("start")?.as_str()?.parse().ok()?;
    let rule = calz::recur::Rule::parse(rule).ok()?;
    let all = rule.starts(start, start, DateTime::MAX).ok()?;
    // Fewer than counted means the walk stopped at the edge of the calendar.
    let last = all.last().filter(|_| all.len() as u64 == count)?;
    rough(&last.strftime("%Y-%m-%dT%H:%M:%S").to_string())
}

fn series(
    out: &mut Plan,
    floating: &str,
    members: &Map<String, Value>,
    moment: &Moment,
    from: i64,
    to: i64,
    running: i64,
) {
    let fixed = match moment {
        Moment::Trigger(Trigger::At(at)) => Some(at.unix_ms()),
        _ => None,
    };
    if let Some(at) = fixed {
        if members.get("status").and_then(Value::as_str) != Some("cancelled") {
            let item = Item {
                occurrence: String::new(),
                at,
            };
            out.items.push((item, at));
        }
        return;
    }
    let (Some(tz), Some(start)) = (
        calz::zone(floating),
        members.get("start").and_then(Value::as_str).and_then(rough),
    ) else {
        out.unplaced = true;
        return;
    };
    let rules: Vec<&Value> = members
        .get("recurrenceRule")
        .filter(|r| !r.is_null())
        .into_iter()
        .chain(
            members
                .get("recurrenceRules")
                .and_then(Value::as_array)
                .into_iter()
                .flatten(),
        )
        .collect();
    let overrides = members
        .get("recurrenceOverrides")
        .and_then(Value::as_object)
        .filter(|o| !o.is_empty());
    out.recurring = !rules.is_empty() || overrides.is_some();
    // the first and last local starts that the changed occurrences name
    let (mut first, mut last) = (start, start);
    for (key, patch) in overrides.into_iter().flatten() {
        let moved = patch.get("start").and_then(Value::as_str);
        for t in [Some(key.as_str()), moved]
            .into_iter()
            .flatten()
            .filter_map(rough)
        {
            first = first.min(t);
            last = last.max(t);
        }
    }
    let (near, far) = ahead(moment);
    let windowed = !rules.is_empty();
    let span = if windowed {
        let low = from.saturating_add(near).saturating_sub(SLACK);
        let high = to.saturating_add(far).saturating_add(SLACK);
        (stamp(low), stamp(high.max(low.saturating_add(DAY))))
    } else {
        // finitely many occurrences: all at once
        (stamp(first - 3 * DAY), stamp(last + 3 * DAY))
    };
    if !rules.is_empty() {
        let end = rules
            .iter()
            .map(|r| rule_end(members, r))
            .try_fold(i64::MIN, |max, end| Some(max.max(end?)));
        out.done = end.is_some_and(|end| to.saturating_add(near) - SLACK > end.max(last) + SLACK);
    }
    let found = calz::expand(members, span, &tz);
    out.unplaced = found.unplaced.is_some();
    for occurrence in found.occurrences {
        if occurrence.event.get("status").as_deref() == Some(&Value::from("cancelled")) {
            continue;
        }
        let zone = occurrence.zone.as_deref().and_then(calz::zone);
        let zone = zone.as_ref().unwrap_or(&tz);
        let Some(at) = planned(moment, occurrence.start, zone) else {
            out.unplaced = true;
            continue;
        };
        let end = occurrence.end.as_millisecond();
        if windowed && !(at < to && (at >= from || end >= running)) {
            continue;
        }
        let item = Item {
            occurrence: occurrence.recurrence_id.unwrap_or_default(),
            at,
        };
        out.items.push((item, end));
    }
}
