use std::collections::HashSet;
use std::path::Path;
use std::sync::mpsc::{self, Receiver};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2_event_kit::{
    EKAuthorizationStatus, EKEntityType, EKEvent, EKEventStatus, EKEventStore, EKParticipantStatus,
    EKParticipantType,
};
use objc2_foundation::{NSDate, NSError};
use serde::{Deserialize, Serialize};

const CALENDAR_FILE: &str = "calendar.json";
const MAX_ATTENDEES: usize = 100;

#[derive(Clone, Deserialize, Serialize)]
pub struct Details {
    pub title: String,
    pub attendees: Vec<Attendee>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Attendee {
    pub name: Option<String>,
    pub current_user: bool,
}

impl Details {
    pub fn load(folder: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(folder.join(CALENDAR_FILE)).ok()?).ok()
    }

    pub fn save(&self, folder: &Path) -> Result<(), String> {
        let contents = serde_json::to_vec(self).map_err(|error| error.to_string())?;
        crate::server::write_private(&folder.join(CALENDAR_FILE), &contents)
            .map_err(|error| format!("Couldn’t save the calendar details: {error}"))
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.attendees
            .iter()
            .filter_map(|person| person.name.as_deref())
    }

    pub fn speaker_label(&self, track: &str) -> Option<String> {
        let mut locals = self.attendees.iter().filter(|person| person.current_user);
        let local = locals.next()?;
        if locals.next().is_some() {
            return None;
        }
        match track {
            // Marked like the server's label, so the notes model and the reader know whose notes these are.
            "You" => local.name.as_ref().map(|name| format!("{name} (you)")),
            "Others" if self.attendees.len() == 2 => self
                .attendees
                .iter()
                .find(|person| !person.current_user)?
                .name
                .as_ref()
                .filter(|name| Some(*name) != local.name.as_ref())
                .map(|name| format!("{name} (invited)")),
            _ => None,
        }
    }
}

pub struct Event {
    pub starts_at: f64,
    pub ends_at: f64,
    pub details: Details,
    pub agenda: Option<String>,
}

#[derive(Default)]
pub enum Selection {
    #[default]
    Automatic,
    None,
    Event(Event),
}

impl Selection {
    pub fn details(self, calendar: &Calendar, now: f64) -> Option<Details> {
        if !calendar.has_access() {
            return None;
        }
        match self {
            Self::Automatic => unique_ongoing(calendar.events(now, now + 1.0), now),
            Self::Event(event) if event.ends_at > now => Some(event.details),
            _ => None,
        }
    }
}

fn unique_ongoing(events: Vec<Event>, now: f64) -> Option<Details> {
    let mut active = events.into_iter().filter(|event| {
        event.starts_at <= now
            && now < event.ends_at
            && event
                .details
                .attendees
                .iter()
                .any(|person| !person.current_user)
    });
    let first = active.next()?;
    active.next().is_none().then_some(first.details)
}

pub struct Calendar(Retained<EKEventStore>);

impl Calendar {
    pub fn new() -> Self {
        Self(unsafe { EKEventStore::new() })
    }

    pub fn has_access(&self) -> bool {
        (unsafe { EKEventStore::authorizationStatusForEntityType(EKEntityType::Event) })
            == EKAuthorizationStatus::FullAccess
    }

    pub fn request_access(&self) -> Receiver<bool> {
        let (send, receive) = mpsc::channel();
        let completion = RcBlock::new(move |allowed: Bool, _error: *mut NSError| {
            let _ = send.send(allowed.as_bool());
        });
        unsafe {
            self.0
                .requestFullAccessToEventsWithCompletion(RcBlock::as_ptr(&completion))
        };
        receive
    }

    pub fn events(&self, from: f64, until: f64) -> Vec<Event> {
        if !self.has_access() {
            return Vec::new();
        }
        let start = NSDate::dateWithTimeIntervalSince1970(from);
        let end = NSDate::dateWithTimeIntervalSince1970(until);
        let mut events: Vec<_> = unsafe {
            let predicate = self
                .0
                .predicateForEventsWithStartDate_endDate_calendars(&start, &end, None);
            self.0
                .eventsMatchingPredicate(&predicate)
                .iter()
                .filter_map(|event| event_details(&event))
                .collect()
        };
        events.retain(|event| event.ends_at > from);
        events.sort_by(|a, b| a.starts_at.total_cmp(&b.starts_at));
        events
    }
}

fn event_details(event: &EKEvent) -> Option<Event> {
    // These objects all come from the same event store, and remain on the UI thread.
    unsafe {
        if event.isAllDay() || event.status() == EKEventStatus::Canceled {
            return None;
        }
        let title = display_text(&event.title().to_string())?;
        let mut people = event
            .attendees()
            .map_or_else(Vec::new, |people| people.to_vec());
        if let Some(organizer) = event.organizer() {
            people.push(organizer);
        }
        if people.iter().any(|person| {
            person.isCurrentUser() && person.participantStatus() == EKParticipantStatus::Declined
        }) {
            return None;
        }
        let mut seen = HashSet::new();
        let attendees = people
            .into_iter()
            .filter_map(|person| {
                let kind = person.participantType();
                if matches!(kind, EKParticipantType::Room | EKParticipantType::Resource)
                    || person.participantStatus() == EKParticipantStatus::Declined
                    || !seen.insert(person.URL().absoluteString()?.to_string().to_lowercase())
                {
                    return None;
                }
                let name = person
                    .name()
                    .map(|name| name.to_string())
                    .filter(|name| kind != EKParticipantType::Group && !name.contains('@'))
                    .and_then(|name| display_text(&name));
                Some(Attendee {
                    name,
                    current_user: person.isCurrentUser(),
                })
            })
            .take(MAX_ATTENDEES)
            .collect();
        Some(Event {
            starts_at: event.startDate().timeIntervalSince1970(),
            ends_at: event.endDate().timeIntervalSince1970(),
            details: Details { title, attendees },
            agenda: event
                .notes()
                .map(|notes| notes.to_string().trim().chars().take(1500).collect()),
        })
    }
}

fn display_text(text: &str) -> Option<String> {
    let display: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect();
    let display = display.trim_end();
    (!display.is_empty()).then(|| display.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(ends_at: f64, guests: &[Option<&str>]) -> Event {
        let mut attendees = vec![Attendee {
            name: Some("Priya".into()),
            current_user: true,
        }];
        attendees.extend(guests.iter().map(|name| Attendee {
            name: name.map(str::to_owned),
            current_user: false,
        }));
        Event {
            starts_at: 5.0,
            ends_at,
            agenda: None,
            details: Details {
                title: "Design review".into(),
                attendees,
            },
        }
    }

    #[test]
    fn matches_one_active_meeting_with_guests() {
        assert!(unique_ongoing(vec![event(10.0, &[])], 8.0).is_none());
        assert!(unique_ongoing(vec![event(10.0, &[None]), event(12.0, &[None])], 8.0).is_none());
        assert!(unique_ongoing(vec![event(10.0, &[None])], 10.0).is_none());
        assert_eq!(
            unique_ongoing(vec![event(10.0, &[None]), event(12.0, &[])], 8.0)
                .unwrap()
                .title,
            "Design review"
        );
    }

    #[test]
    fn labels_remote_audio_only_for_one_named_guest() {
        let pair = event(10.0, &[Some("Alex")]).details;
        assert_eq!(pair.speaker_label("You").as_deref(), Some("Priya (you)"));
        assert_eq!(
            pair.speaker_label("Others").as_deref(),
            Some("Alex (invited)")
        );
        let group = event(10.0, &[Some("Alex"), None]).details;
        assert_eq!(group.speaker_label("Others"), None);
    }
}
