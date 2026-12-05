//! What the person types while a meeting records, and when they typed each line. The server writes the notes around
//! what was typed, and the times tell it which part of the conversation each line is about.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Saved in the meeting's folder as the person types, so nothing is lost if the app quits.
pub const TYPED_NOTES_FILE: &str = "typed_notes.json";
/// The template picked for the meeting, saved in its folder.
const TEMPLATE_FILE: &str = "template.json";
/// The server's limits on typed notes.
const NOTES_LENGTH: usize = 50_000;
const MAX_LINES: usize = 10_000;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TypedNotes {
    pub text: String,
    /// Milliseconds into the meeting when each line of `text` was started, one entry per line; `None` for blank
    /// lines.
    pub typed_at_ms: Vec<Option<u64>>,
}

impl TypedNotes {
    /// Takes the notepad's new text. Lines that were there before keep their times, a line edited in place keeps the
    /// time it was started, and new lines get `now_ms`.
    pub fn update(&mut self, text: &str, now_ms: u64) {
        let old: Vec<&str> = self.text.split('\n').collect();
        let new: Vec<&str> = text.split('\n').collect();
        let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
        let suffix = old[prefix..]
            .iter()
            .rev()
            .zip(new[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let old_middle = prefix..old.len() - suffix;
        let new_middle = prefix..new.len() - suffix;
        let time_of = |index: usize| self.typed_at_ms.get(index).copied().flatten();

        let mut times: Vec<Option<u64>> = (0..prefix).map(time_of).collect();
        // The same number of lines changed: each was edited in place, so it keeps the time it was started.
        let in_place = old_middle.len() == new_middle.len();
        for (offset, line) in new[new_middle].iter().enumerate() {
            let earlier = if in_place {
                time_of(old_middle.start + offset)
            } else {
                old_middle
                    .clone()
                    .find(|&index| old[index] == *line)
                    .and_then(time_of)
            };
            times.push(if line.trim().is_empty() {
                None
            } else {
                earlier.or(Some(now_ms))
            });
        }
        times.extend((old.len() - suffix..old.len()).map(time_of));
        self.text = text.to_owned();
        self.typed_at_ms = times;
    }

    pub fn is_blank(&self) -> bool {
        self.text.trim().is_empty()
    }

    pub fn load(folder: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(folder.join(TYPED_NOTES_FILE)).ok()?).ok()
    }

    pub fn save(&self, folder: &Path) -> Result<(), String> {
        let json = serde_json::to_vec_pretty(self).map_err(|error| error.to_string())?;
        crate::server::write_private(&folder.join(TYPED_NOTES_FILE), &json)
            .map_err(|error| format!("Couldn’t save your notes: {error}"))
    }

    /// The notes and their times as the server's `notes` and `notes_typed_at_ms` fields take them, cut to its
    /// limits, or `None` when nothing was typed.
    pub fn for_upload(&self) -> Option<(String, String)> {
        if self.is_blank() {
            return None;
        }
        let mut text = self.text.clone();
        if let Some((cut, _)) = text.char_indices().nth(NOTES_LENGTH) {
            text.truncate(cut);
        }
        let lines = text.split('\n').count().min(MAX_LINES);
        let times: Vec<Option<u64>> = (0..lines)
            .map(|index| self.typed_at_ms.get(index).copied().flatten())
            .collect();
        let times = serde_json::to_string(&times).unwrap_or_else(|_| "[]".into());
        Some((text, times))
    }
}

/// The template someone picked for a meeting. Keys belong to one server, so it remembers which.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct TemplateChoice {
    server: String,
    /// A template's key, or empty for no template.
    key: String,
}

pub fn save_template(folder: &Path, server: &str, key: &str) -> Result<(), String> {
    let choice = TemplateChoice {
        server: server.to_owned(),
        key: key.to_owned(),
    };
    let json = serde_json::to_vec_pretty(&choice).map_err(|error| error.to_string())?;
    crate::server::write_private(&folder.join(TEMPLATE_FILE), &json)
        .map_err(|error| format!("Couldn’t save the template you picked: {error}"))
}

/// The template to ask `server` for, or `None` to let it use the account's default: nothing was picked, or it was
/// picked from another server's templates.
pub fn template_for(folder: &Path, server: &str) -> Option<String> {
    let choice: TemplateChoice =
        serde_json::from_slice(&std::fs::read(folder.join(TEMPLATE_FILE)).ok()?).ok()?;
    (choice.server == server).then_some(choice.key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(steps: &[(&str, u64)]) -> TypedNotes {
        let mut notes = TypedNotes::default();
        for (text, now) in steps {
            notes.update(text, *now);
        }
        notes
    }

    #[test]
    fn times_each_line_from_when_it_was_started() {
        let notes = typed(&[
            ("p", 1_000),
            ("pricing", 2_000),
            ("pricing\n", 3_000),
            ("pricing\nq3", 9_000),
            ("pricing\nq3??", 12_000),
        ]);
        assert_eq!(notes.typed_at_ms, vec![Some(1_000), Some(9_000)]);
    }

    #[test]
    fn keeps_times_when_lines_are_added_or_removed_around_them() {
        let mut notes = typed(&[("one\nthree", 1_000)]);
        notes.update("one\ntwo\nthree", 5_000);
        assert_eq!(
            notes.typed_at_ms,
            vec![Some(1_000), Some(5_000), Some(1_000)]
        );
        notes.update("zero\none\ntwo\nthree", 7_000);
        assert_eq!(
            notes.typed_at_ms,
            vec![Some(7_000), Some(1_000), Some(5_000), Some(1_000)]
        );
        notes.update("zero\nthree", 8_000);
        assert_eq!(notes.typed_at_ms, vec![Some(7_000), Some(1_000)]);
    }

    #[test]
    fn blank_lines_have_no_time() {
        let notes = typed(&[("a\n\n  \nb", 4_000)]);
        assert_eq!(
            notes.typed_at_ms,
            vec![Some(4_000), None, None, Some(4_000)]
        );
    }

    #[test]
    fn a_pasted_block_keeps_lines_it_already_had() {
        let mut notes = typed(&[("alpha", 1_000)]);
        notes.update("beta\nalpha\ngamma", 6_000);
        assert_eq!(
            notes.typed_at_ms,
            vec![Some(6_000), Some(1_000), Some(6_000)]
        );
    }

    #[test]
    fn sends_the_notes_within_the_servers_limits() {
        assert_eq!(TypedNotes::default().for_upload(), None);
        assert_eq!(typed(&[("  \n", 0)]).for_upload(), None);

        let notes = typed(&[("pricing\n\nq3", 2_500)]);
        assert_eq!(
            notes.for_upload(),
            Some(("pricing\n\nq3".into(), "[2500,null,2500]".into()))
        );

        let long = typed(&[(&"x".repeat(NOTES_LENGTH + 10), 1)]);
        let (text, times) = long.for_upload().unwrap_or_default();
        assert_eq!(
            (text.chars().count(), times.as_str()),
            (NOTES_LENGTH, "[1]")
        );
    }

    #[test]
    fn remembers_the_template_picked_for_the_server_it_came_from() {
        let folder =
            std::env::temp_dir().join(format!("goldcrest-template-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap_or_default();
        assert_eq!(template_for(&folder, "https://a"), None);
        assert!(save_template(&folder, "https://a", "standup").is_ok());
        assert_eq!(
            template_for(&folder, "https://a").as_deref(),
            Some("standup")
        );
        assert_eq!(template_for(&folder, "https://b"), None);
        assert!(save_template(&folder, "https://a", "").is_ok());
        assert_eq!(template_for(&folder, "https://a").as_deref(), Some(""));
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn saves_and_loads_from_the_meeting_folder() {
        let folder = std::env::temp_dir().join(format!("goldcrest-notepad-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap_or_default();
        let notes = typed(&[("pricing", 1_000)]);
        assert!(notes.save(&folder).is_ok());
        assert_eq!(TypedNotes::load(&folder), Some(notes));
        let _ = std::fs::remove_dir_all(&folder);
    }
}
