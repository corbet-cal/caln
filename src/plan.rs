//! From an event and a reminder to the planned times. Pure: no store, no clock.

use crate::{Anchor, EventTimes, Moment, Time, Trigger};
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
/// 0000-01-01T00:00:00.000Z and 9999-12-31T23:59:59.999Z.
const FIRST_MS: i64 = -62_167_219_200_000;
const LAST_MS: i64 = 253_402_300_799_999;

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
    /// Expansion stopped before reaching the end of the requested span.
    pub stopped_early: bool,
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
        Moment::Trigger(Trigger::BeforeStart(_)) => start
            .as_millisecond()
            .saturating_sub(ahead(moment).0)
            .clamp(FIRST_MS, LAST_MS),
        Moment::OnDay { days_before, at } => {
            let day = start.to_zoned_datetime(tz.clone()).date();
            let Some(day) = day.checked_sub(i64::from(days_before).days()).ok() else {
                return Some(FIRST_MS);
            };
            let wall = day
                .at(0, 0, 0, 0)
                .checked_add(i64::from(at.minutes()).minutes())
                .ok()?;
            // jiff's default is the rule promised: after a gap, first of two.
            let Ok(zoned) = wall.to_zoned_datetime(tz.clone()) else {
                return Some(FIRST_MS);
            };
            zoned.timestamp().as_millisecond().clamp(FIRST_MS, LAST_MS)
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
                let occurrence = if matches!(moment, Moment::Trigger(Trigger::At(_))) {
                    String::new()
                } else {
                    local(*start, &tz).ok()?
                };
                Some((occurrence, planned(moment, t, &tz)?))
            });
            match found {
                Some((occurrence, at)) => {
                    let item = Item { occurrence, at };
                    out.items.push((item, end.unix_ms()));
                }
                None => out.unplaced = true,
            }
        }
        Time::Series {
            floating,
            members,
            anchor,
        } => series(
            &mut out,
            floating.as_str(),
            members,
            *anchor,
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

/// Replaces overrides inside `span` that cannot be placed with
/// `{"excluded": true}` so `calz::expand` can continue past them to later valid
/// occurrences. Returns `None` if no override caused the failure.
fn sanitize_unplaced_overrides(
    members: &Map<String, Value>,
    span: (Timestamp, Timestamp),
    tz: &TimeZone,
) -> Option<Map<String, Value>> {
    let all = members.get("recurrenceOverrides")?.as_object()?;
    let span_low = span.0.as_millisecond().saturating_sub(3 * DAY);
    let span_high = span.1.as_millisecond().saturating_add(3 * DAY);
    let mut bad = Vec::new();
    for (key, patch) in all {
        let Some(patch_obj) = patch.as_object() else {
            bad.push(key.clone());
            continue;
        };
        if patch_obj.get("excluded").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let key_rough = rough(key);
        let moved_rough = patch_obj
            .get("start")
            .and_then(Value::as_str)
            .and_then(rough);
        let in_window = key_rough.is_none()
            || key_rough.is_some_and(|t| (span_low..=span_high).contains(&t))
            || moved_rough.is_some_and(|t| (span_low..=span_high).contains(&t));
        if !in_window {
            continue;
        }
        let Some(probe_start) = moved_rough.or(key_rough) else {
            bad.push(key.clone());
            continue;
        };
        let mut single = Map::new();
        for field in [
            "timeZone",
            "duration",
            "showWithoutTime",
            "status",
            calz::ZONE_CHECK,
        ] {
            if let Some(v) = members.get(field) {
                single.insert(field.to_owned(), v.clone());
            }
        }
        single.insert("start".to_owned(), key.clone().into());
        for (k, v) in patch_obj {
            single.insert(k.clone(), v.clone());
        }
        let probe_span = (stamp(probe_start - 3 * DAY), stamp(probe_start + 3 * DAY));
        if calz::expand(&single, probe_span, tz).unplaced.is_some() {
            bad.push(key.clone());
        }
    }
    if bad.is_empty() {
        return None;
    }
    let mut sanitized = members.clone();
    if let Some(Value::Object(ov)) = sanitized.get_mut("recurrenceOverrides") {
        let mut excluded = Map::new();
        excluded.insert("excluded".to_owned(), Value::Bool(true));
        for key in bad {
            ov.insert(key, Value::Object(excluded.clone()));
        }
    }
    Some(sanitized)
}

#[allow(clippy::too_many_arguments)]
fn series(
    out: &mut Plan,
    floating: &str,
    members: &Map<String, Value>,
    anchor: Option<Anchor>,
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
    let start_str = members.get("start").and_then(Value::as_str);
    let (Some(tz), Some(start)) = (calz::zone(floating), start_str.and_then(rough)) else {
        out.unplaced = true;
        out.stopped_early = true;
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
    let mut found = calz::expand(members, span, &tz);
    out.unplaced = found.unplaced.is_some();
    if found.unplaced.is_some()
        && let Some(sanitized) = sanitize_unplaced_overrides(members, span, &tz)
    {
        found = calz::expand(&sanitized, span, &tz);
    }
    out.stopped_early = found.unplaced.is_some();
    for occurrence in found.occurrences {
        if occurrence.event.get("status").as_deref() == Some(&Value::from("cancelled")) {
            continue;
        }
        let zone = occurrence.zone.as_deref().and_then(calz::zone);
        let zone = zone.as_ref().unwrap_or(&tz);
        let (occ_start, end) = if let Some(a) = anchor {
            let ms = if occurrence.recurrence_id.as_deref() == start_str {
                a.first_start.unix_ms()
            } else {
                occurrence.start.as_millisecond() + a.first_start.unix_ms().rem_euclid(1000)
            };
            let Ok(ts) = Timestamp::from_millisecond(ms) else {
                out.unplaced = true;
                continue;
            };
            (ts, ms.saturating_add(a.duration_ms))
        } else {
            (occurrence.start, occurrence.end.as_millisecond())
        };
        let Some(at) = planned(moment, occ_start, zone) else {
            out.unplaced = true;
            continue;
        };
        if windowed && !(at < to && (at >= from || end >= running)) {
            continue;
        }
        let item = Item {
            occurrence: occurrence
                .recurrence_id
                .unwrap_or_else(|| start_str.unwrap_or_default().to_owned()),
            at,
        };
        out.items.push((item, end));
    }
}
