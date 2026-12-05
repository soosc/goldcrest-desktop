//! Styled text for the meeting pane: the server's notes and the transcript.

use objc2::AnyThread;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{
    NSColor, NSFont, NSFontAttributeName, NSFontWeightMedium, NSFontWeightSemibold,
    NSForegroundColorAttributeName, NSLinkAttributeName, NSMutableParagraphStyle,
    NSParagraphStyleAttributeName, NSTextAlignment, NSTextTab,
};
use objc2_foundation::{
    NSArray, NSAttributedString, NSDictionary, NSMutableAttributedString, NSRange, NSString, NSURL,
};

use crate::server::{NoteBlock, Remote, Segment};

#[derive(Clone, Copy)]
enum Look {
    Heading,
    /// A heading inside the notes, in the person's words or added by the server.
    Subheading {
        added: bool,
    },
    Body,
    /// Words the server added to the person's notes, which read lighter than their own.
    Added,
    Muted,
    Mark,
    Speaker,
}

#[derive(Clone, Copy)]
enum Layout {
    Plain,
    Heading,
    Item,
    /// A point in the notes, nested this many levels under the one above.
    Point(u8),
    Speaker,
}

const ITEM_INDENT: f64 = 22.0;

pub struct Rich(Retained<NSMutableAttributedString>);

impl Rich {
    fn new() -> Self {
        Self(NSMutableAttributedString::new())
    }

    pub fn text(&self) -> &NSAttributedString {
        &self.0
    }

    pub fn plain(&self) -> String {
        self.0.string().to_string()
    }

    fn run(&mut self, text: &str, look: Look, layout: Layout) -> &mut Self {
        let piece = unsafe {
            NSAttributedString::initWithString_attributes(
                NSAttributedString::alloc(),
                &NSString::from_str(text),
                Some(&attributes(look, layout)),
            )
        };
        self.0.appendAttributedString(&piece);
        self
    }

    fn line(&mut self, text: &str, look: Look, layout: Layout) -> &mut Self {
        self.run(text, look, layout).run("\n", look, layout)
    }

    fn heading(&mut self, text: &str) -> &mut Self {
        self.line(text, Look::Heading, Layout::Heading)
    }

    fn note_block(&mut self, block: &NoteBlock) -> &mut Self {
        let added = !block.from_notes;
        let look = if added { Look::Added } else { Look::Body };
        match block.style.as_str() {
            "heading" => self.line(&block.text, Look::Subheading { added }, Layout::Heading),
            "paragraph" => self.line(&block.text, look, Layout::Plain),
            _ => {
                let layout = Layout::Point(block.depth.min(2));
                self.run("•\t", Look::Mark, layout)
                    .line(&block.text, look, layout)
            }
        }
    }

    /// What the person typed during the meeting, as they typed it.
    pub fn typed_notes(&mut self, text: &str) -> &mut Self {
        if text.trim().is_empty() {
            return self;
        }
        self.heading("Your notes");
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            self.line(line.trim_end(), Look::Body, Layout::Item);
        }
        self
    }

    fn bullet(&mut self, text: &str) -> &mut Self {
        self.run("•\t", Look::Mark, Layout::Item)
            .line(text, Look::Body, Layout::Item)
    }
}

/// A short explanation, one paragraph per entry, with the first one emphasized.
pub fn message(paragraphs: &[&str]) -> Rich {
    let mut rich = Rich::new();
    for (index, paragraph) in paragraphs.iter().enumerate() {
        let look = if index == 0 { Look::Body } else { Look::Muted };
        rich.line(paragraph, look, Layout::Plain);
    }
    rich
}

pub fn brief(
    event: &crate::calendar::Event,
    when: &str,
    history: Result<(&crate::server::Brief, &str), &str>,
) -> Rich {
    let mut rich = Rich::new();
    rich.line(when, Look::Muted, Layout::Plain);
    let attendees = event.details.names().collect::<Vec<_>>();
    if !attendees.is_empty() {
        rich.heading("Calendar attendees")
            .line(&attendees.join(", "), Look::Body, Layout::Plain);
    }
    if let Some(agenda) = event.agenda.as_deref().filter(|agenda| !agenda.is_empty()) {
        rich.heading("Calendar agenda")
            .line(agenda, Look::Body, Layout::Plain);
    }
    rich.heading("Previous meetings");
    match history {
        Err(message) => {
            rich.line(message, Look::Muted, Layout::Plain);
        }
        Ok((history, _)) if history.meetings.is_empty() => {
            rich.line(
                "No related completed meetings in the last 90 days.",
                Look::Muted,
                Layout::Plain,
            );
        }
        Ok((history, address)) => {
            for meeting in &history.meetings {
                let start = rich.0.length();
                let date = meeting
                    .held_at
                    .split('T')
                    .next()
                    .unwrap_or(&meeting.held_at);
                let heading = format!("{} · {date}", meeting.title);
                rich.line(&heading, Look::Speaker, Layout::Speaker);
                let url = NSString::from_str(&format!("{address}/recordings/{}", meeting.id));
                if let Some(url) = NSURL::URLWithString(&url) {
                    let range = NSRange::new(start, rich.0.length() - start - 1);
                    unsafe {
                        rich.0
                            .addAttribute_value_range(NSLinkAttributeName, &url, range)
                    };
                }
                if !meeting.summary.is_empty() {
                    rich.line(&meeting.summary, Look::Body, Layout::Plain);
                }
                for action in &meeting.open_actions {
                    let mut description = String::from("Open action: ");
                    description.push_str(&action.description);
                    if let Some(owner) = &action.owner {
                        description.push_str(&format!(" · {owner}"));
                    }
                    if let Some(date) = &action.due_on {
                        description.push_str(&format!(" · due {date}"));
                    }
                    rich.bullet(&description);
                }
            }
        }
    }
    rich
}

pub fn notes(remote: &Remote) -> Rich {
    let mut rich = Rich::new();
    if !remote.enhanced_notes.is_empty() {
        rich.heading("Notes");
        for block in &remote.enhanced_notes {
            rich.note_block(block);
        }
    } else if let Some(typed) = remote.notes.as_deref() {
        rich.typed_notes(typed);
    }
    if let Some(summary) = remote
        .summary
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        rich.heading("Summary");
        for paragraph in summary.split("\n\n") {
            rich.line(paragraph.trim(), Look::Body, Layout::Plain);
        }
    }
    if !remote.action_items.is_empty() {
        rich.heading("Action items");
        for item in &remote.action_items {
            rich.run("☐\t", Look::Mark, Layout::Item).run(
                &item.description,
                Look::Body,
                Layout::Item,
            );
            let details: Vec<String> = [
                item.owner.clone(),
                item.due_on.as_ref().map(|due| format!("due {due}")),
            ]
            .into_iter()
            .flatten()
            .collect();
            if !details.is_empty() {
                rich.run(
                    &format!("  —  {}", details.join(", ")),
                    Look::Muted,
                    Layout::Item,
                );
            }
            rich.run("\n", Look::Body, Layout::Item);
        }
    }
    for (heading, items) in [
        ("Decisions", &remote.decisions),
        ("Follow-ups", &remote.follow_ups),
    ] {
        if !items.is_empty() {
            rich.heading(heading);
            for item in items {
                rich.bullet(item);
            }
        }
    }
    if rich.0.length() == 0 {
        return message(&["The server found nothing to note in this meeting."]);
    }
    rich
}

pub fn server_transcript(segments: &[Segment]) -> Rich {
    let mut rich = Rich::new();
    for segment in segments {
        transcript_line(
            &mut rich,
            segment.speaker_label.as_deref().unwrap_or(&segment.speaker),
            segment.starts_at_ms,
            &segment.text,
        );
    }
    rich
}

pub fn live_transcript(
    segments: &[crate::transcribe::TimedText],
    calendar: Option<&crate::calendar::Details>,
) -> Rich {
    let mut rich = message(&["Live preview · Updated as this Mac transcribes"]);
    let microphone = calendar.and_then(|event| event.speaker_label("You"));
    let remote = calendar.and_then(|event| event.speaker_label("Others"));
    for segment in segments {
        let label = match segment.speaker.as_str() {
            "You" => microphone.as_deref(),
            "Others" => remote.as_deref(),
            _ => None,
        };
        transcript_line(
            &mut rich,
            label.unwrap_or(&segment.speaker),
            segment.starts_at_ms,
            &segment.text,
        );
    }
    rich
}

fn transcript_line(rich: &mut Rich, speaker: &str, starts_at_ms: u64, text: &str) {
    rich.line(
        &format!("{speaker}  ·  {}", clock(starts_at_ms / 1000)),
        Look::Speaker,
        Layout::Speaker,
    )
    .line(text, Look::Body, Layout::Plain);
}

/// Styles the transcript this Mac wrote: blocks of `[hh:mm:ss] Speaker` followed by what they said.
pub fn local_transcript(text: &str) -> Rich {
    let mut rich = Rich::new();
    for block in text
        .split("\n\n")
        .map(str::trim)
        .filter(|block| !block.is_empty())
    {
        let (first, rest) = block.split_once('\n').unwrap_or((block, ""));
        let speaker = first
            .strip_prefix('[')
            .and_then(|line| line.split_once("] "))
            .and_then(|(time, speaker)| Some(format!("{speaker}  ·  {}", clock(seconds(time)?))));
        match speaker {
            Some(speaker) => {
                rich.line(&speaker, Look::Speaker, Layout::Speaker).line(
                    rest.trim(),
                    Look::Body,
                    Layout::Plain,
                );
            }
            None => {
                rich.line(block, Look::Body, Layout::Plain);
            }
        }
    }
    rich
}

/// Formats seconds like 2:05 or 1:02:05.
pub fn clock(seconds: u64) -> String {
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn seconds(time: &str) -> Option<u64> {
    time.split(':').try_fold(0u64, |total, part| {
        Some(total * 60 + part.parse::<u64>().ok()?)
    })
}

/// Lines a bullet up `depth` levels in, with its text after a tab and wrapped lines under the text.
fn indent(paragraph: &NSMutableParagraphStyle, depth: u8) {
    let start = ITEM_INDENT * f64::from(depth);
    let tab = unsafe {
        NSTextTab::initWithTextAlignment_location_options(
            NSTextTab::alloc(),
            NSTextAlignment::Left,
            start + ITEM_INDENT,
            &NSDictionary::new(),
        )
    };
    paragraph.setTabStops(Some(&NSArray::from_retained_slice(&[tab])));
    paragraph.setFirstLineHeadIndent(start);
    paragraph.setHeadIndent(start + ITEM_INDENT);
    paragraph.setParagraphSpacing(6.0);
}

fn attributes(look: Look, layout: Layout) -> Retained<NSDictionary<NSString, AnyObject>> {
    let (font, color) = match look {
        Look::Heading => (
            NSFont::systemFontOfSize_weight(15.0, unsafe { NSFontWeightSemibold }),
            NSColor::labelColor(),
        ),
        Look::Subheading { added } => (
            NSFont::systemFontOfSize_weight(14.0, unsafe { NSFontWeightSemibold }),
            if added {
                NSColor::secondaryLabelColor()
            } else {
                NSColor::labelColor()
            },
        ),
        Look::Body => (NSFont::systemFontOfSize(14.0), NSColor::labelColor()),
        Look::Added => (
            NSFont::systemFontOfSize(14.0),
            NSColor::secondaryLabelColor(),
        ),
        Look::Muted => (
            NSFont::systemFontOfSize(13.0),
            NSColor::secondaryLabelColor(),
        ),
        Look::Mark => (
            NSFont::systemFontOfSize(14.0),
            NSColor::tertiaryLabelColor(),
        ),
        Look::Speaker => (
            NSFont::systemFontOfSize_weight(12.0, unsafe { NSFontWeightMedium }),
            NSColor::secondaryLabelColor(),
        ),
    };
    let paragraph = NSMutableParagraphStyle::new();
    paragraph.setLineSpacing(2.0);
    match layout {
        Layout::Plain => paragraph.setParagraphSpacing(10.0),
        Layout::Heading => {
            paragraph.setParagraphSpacingBefore(14.0);
            paragraph.setParagraphSpacing(6.0);
        }
        Layout::Item => indent(&paragraph, 0),
        Layout::Point(depth) => indent(&paragraph, depth),
        Layout::Speaker => {
            paragraph.setParagraphSpacingBefore(6.0);
            paragraph.setParagraphSpacing(2.0);
        }
    }
    let font: &AnyObject = &font;
    let color: &AnyObject = &color;
    let paragraph: &AnyObject = &paragraph;
    let keys = unsafe {
        [
            NSFontAttributeName,
            NSForegroundColorAttributeName,
            NSParagraphStyleAttributeName,
        ]
    };
    NSDictionary::from_slices(&keys, &[font, color, paragraph])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(json: &str) -> Remote {
        serde_json::from_str(json).ok().unwrap()
    }

    #[test]
    fn puts_the_notes_written_around_typed_ones_first() {
        let remote = remote(
            r#"{"id":1,"title":"Pricing","status":"ready","summary":"Short.","notes":"pricing",
            "enhanced_notes":[{"style":"heading","text":"Pricing","from_notes":true},
            {"style":"point","depth":1,"text":"Too high for SMB","from_notes":false},
            {"style":"paragraph","text":"Nothing on Q3.","from_notes":false}]}"#,
        );
        assert_eq!(
            notes(&remote).plain(),
            "Notes\nPricing\n•\tToo high for SMB\nNothing on Q3.\nSummary\nShort.\n"
        );
    }

    #[test]
    fn shows_typed_notes_as_they_were_when_the_server_wrote_nothing_around_them() {
        let remote =
            remote(r#"{"id":1,"title":"Pricing","status":"ready","notes":"pricing\n\nq3"}"#);
        assert_eq!(notes(&remote).plain(), "Your notes\npricing\nq3\n");
    }

    #[test]
    fn formats_clock_times() {
        assert_eq!(clock(5), "0:05");
        assert_eq!(clock(125), "2:05");
        assert_eq!(clock(3725), "1:02:05");
        assert_eq!(seconds("01:02:05"), Some(3725));
    }
}
