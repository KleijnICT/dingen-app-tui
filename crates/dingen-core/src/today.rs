//! Today (conformance "today"): next week, tasks and calendar events per
//! daypart, and which tasks are new in Today.

use crate::dates;
use crate::misc;
use crate::model::Task;
use std::collections::HashMap;

/// "Next week" in the When picker: the next Monday; on a Monday a week later.
pub fn next_week(today: &str) -> String {
    let weekday = dates::weekday(today).unwrap_or(1);
    let days = match (8 - weekday) % 7 {
        0 => 7,
        n => n,
    };
    dates::add_days(today, days).unwrap_or_else(|| today.to_string())
}

/// The tasks of Today in their two sections, each in the order given
/// (entities.md §6.2): `day`, the tasks of the day, and `evening`, This
/// Evening. A stored `morning` or `afternoon` is in `day`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TodaySections {
    pub day: Vec<String>,
    pub evening: Vec<String>,
}

/// Tasks (`(id, daypart)`) in the sections of Today, in the order given.
pub fn today_sections<'a>(tasks: impl IntoIterator<Item = (&'a str, Option<&'a str>)>) -> TodaySections {
    let mut out = TodaySections::default();
    for (id, daypart) in tasks {
        match misc::evening_only(daypart) {
            Some(_) => out.evening.push(id.to_string()),
            None => out.day.push(id.to_string()),
        }
    }
    out
}

/// A calendar event (api.md §2.2).
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub id: String,
    pub calendar_id: String,
    pub title: String,
    pub location: Option<String>,
    pub all_day: bool,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub start_date: String,
    pub end_date: String,
}

impl Event {
    pub fn read(v: &serde_json::Value) -> Option<Event> {
        let text = |k: &str| v.get(k).and_then(serde_json::Value::as_str).map(str::to_string);
        Some(Event {
            id: text("id")?,
            calendar_id: text("calendarId").unwrap_or_default(),
            title: text("title").unwrap_or_default(),
            location: text("location"),
            all_day: v
                .get("allDay")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            start_time: text("startTime"),
            end_time: text("endTime"),
            start_date: text("startDate")?,
            end_date: text("endDate")?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Span {
    AllDay,
    Single,
    First,
    Middle,
    Last,
}

impl Span {
    pub fn name(self) -> &'static str {
        match self {
            Span::AllDay => "allDay",
            Span::Single => "single",
            Span::First => "first",
            Span::Middle => "middle",
            Span::Last => "last",
        }
    }
}

/// How an event shows on a day.
pub fn event_span(event: &Event, date: &str) -> Span {
    if event.all_day {
        Span::AllDay
    } else if event.start_date == event.end_date {
        Span::Single
    } else if date == event.start_date {
        Span::First
    } else if date == event.end_date {
        Span::Last
    } else {
        Span::Middle
    }
}

/// The events on a day: all-day events and middle days first, then by time
/// (`00:00` on the last day), then by title, then by id.
pub fn events_on_day<'a>(events: &'a [Event], date: &str) -> Vec<&'a Event> {
    let mut on: Vec<&Event> = events
        .iter()
        .filter(|e| e.start_date.as_str() <= date && date <= e.end_date.as_str())
        .collect();
    let key = |e: &Event| {
        let span = event_span(e, date);
        let top = matches!(span, Span::AllDay | Span::Middle);
        let time = match span {
            Span::AllDay | Span::Middle => String::new(),
            Span::Last => "00:00".to_string(),
            _ => e.start_time.clone().unwrap_or_default(),
        };
        (!top, time)
    };
    on.sort_by(|a, b| {
        key(a)
            .cmp(&key(b))
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.id.cmp(&b.id))
    });
    on
}

/// The tasks new in Today: open, with a date `d` where `seen < d <= today`
/// (without `seen`, `d == today`), and whose `when` was set on a day before
/// `d` (`set_on`, per task id; unknown is not new).
pub fn new_in_today(
    tasks: &[Task],
    set_on: &HashMap<String, Option<String>>,
    today: &str,
    seen: Option<&str>,
) -> Vec<String> {
    tasks
        .iter()
        .filter(|t| !t.deleted && t.is_open())
        .filter(|t| {
            let Some(d) = t.when.date() else { return false };
            let in_range = match seen {
                Some(seen) => seen < d && d <= today,
                None => d == today,
            };
            let set = set_on.get(&t.id).cloned().flatten();
            in_range && set.is_some_and(|s| s.as_str() < d)
        })
        .map(|t| t.id.clone())
        .collect()
}
