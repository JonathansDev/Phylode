//! The text of the journal's lines, written and read back in one place.
//!
//! What breaks if you change it: files already on disk keep the old layout for as long as the
//! journal is retained, so a line written by the version before must still read back here.
//! Nothing outside this file splits a journal line or compares an outcome by its text; a
//! reader that did would drop a renamed outcome from the weekly summary without a word.

use crate::config::JournalDetail;

use super::{Civil, Disposition, Event, EventKind, LocalZone, Record, USER_ALLOWED, unix_seconds};

/// What a line holds in place of a field the `journal` level leaves out, or of an empty one.
const HIDDEN: &str = "-";
/// What a line holds in place of the device when the `journal` level leaves it out.
const HIDDEN_DEVICE: &str = "0.0.0.0";
/// What comes before the `journal` level in the detail of a "started" event.
const STARTED_LEVEL: &str = "journal = ";

/// Formats a record as one TSV line. The field order is fixed; changing it makes existing
/// files inconsistent with new ones.
///
/// `detail` decides what the line keeps: `All` everything, `Domains` everything but the device
/// ([`HIDDEN_DEVICE`]), `Zero` only the day and the outcome, so the weekly summary can still
/// count. Lines already on disk are never rewritten; they expire with the retention or go with
/// `phylode forget`.
pub(super) fn format_line(record: &Record, zone: &LocalZone, detail: JournalDetail) -> String {
    let civil = Civil::from_unix(unix_seconds(record.at), zone);
    let outcome = record.disposition.as_str();
    match detail {
        JournalDetail::All | JournalDetail::Domains => format!(
            "{}\t{}\t{}\t{}\t{outcome}\t{}\n",
            civil.timestamp_string(),
            if detail == JournalDetail::All {
                record.client.to_string()
            } else {
                HIDDEN_DEVICE.to_string()
            },
            sanitize(&record.name),
            sanitize(&record.record_type),
            sanitize(&record.reason),
        ),
        JournalDetail::Zero => format!(
            "{} 00:00:00\t{HIDDEN_DEVICE}\t{HIDDEN}\t{HIDDEN}\t{outcome}\t{HIDDEN}\n",
            civil.date_string()
        ),
    }
}

/// Formats an event as one TSV line: time, kind, detail.
pub(super) fn format_event(event: &Event, zone: &LocalZone) -> String {
    let civil = Civil::from_unix(unix_seconds(event.at), zone);
    format!(
        "{}\t{}\t{}\n",
        civil.timestamp_string(),
        event.kind.as_str(),
        sanitize(&event.detail),
    )
}

/// One lookup read back from a journal file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoggedQuery<'a> {
    device: Option<&'a str>,
    domain: Option<&'a str>,
    outcome: Option<Disposition>,
    reason: Option<&'a str>,
}

impl<'a> LoggedQuery<'a> {
    /// Reads one line; `None` for a malformed one. The service writes the journal itself, but
    /// the disk may still damage it, and a restart may cut the last line short.
    pub fn parse(line: &'a str) -> Option<Self> {
        let mut fields = line.trim_end_matches('\n').split('\t');
        let (_time, device, domain) = (fields.next()?, fields.next()?, fields.next()?);
        let (_record_type, outcome) = (fields.next()?, fields.next()?);
        let kept = |field: &'a str, hidden: &str| (field != hidden).then_some(field);
        Some(Self {
            device: kept(device, HIDDEN_DEVICE),
            domain: kept(domain, HIDDEN),
            outcome: Disposition::from_wire(outcome),
            reason: fields.next().and_then(|reason| kept(reason, HIDDEN)),
        })
    }

    /// The device that asked, unless the `journal` level left it out.
    pub fn device(&self) -> Option<&'a str> {
        self.device
    }

    /// The domain asked for, unless the `journal` level left it out.
    pub fn domain(&self) -> Option<&'a str> {
        self.domain
    }

    /// How the lookup was handled; `None` for an outcome this version does not know.
    pub fn outcome(&self) -> Option<Disposition> {
        self.outcome
    }

    /// Whether it was answered because the user allowed the domain with `phylode allow`.
    /// Apple's hard rules do not count.
    pub fn allowed_by_user(&self) -> bool {
        self.outcome == Some(Disposition::Allowed) && self.reason == Some(USER_ALLOWED)
    }
}

/// One service event read back from a journal file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoggedEvent {
    time: String,
    code: String,
    detail: String,
}

impl LoggedEvent {
    /// Reads one line; `None` for a malformed one.
    pub fn parse(line: &str) -> Option<Self> {
        let mut fields = line.trim_end_matches('\n').split('\t').map(str::to_string);
        Some(Self {
            time: fields.next()?,
            code: fields.next()?,
            detail: fields.next()?,
        })
    }

    /// When it happened, in this Mac's local time.
    pub fn time(&self) -> &str {
        &self.time
    }

    /// The day it happened (`YYYY-MM-DD`).
    pub fn day(&self) -> &str {
        self.time.split(' ').next().unwrap_or(&self.time)
    }

    /// The kind's code as the file holds it, for grouping events of the same kind.
    pub fn code(&self) -> &str {
        &self.code
    }

    /// What happened; `None` for a kind this version does not know.
    pub fn kind(&self) -> Option<EventKind> {
        EventKind::from_wire(&self.code)
    }

    /// What happened, as the sentence the owner reads. A kind this version does not know is
    /// given by its code: better than the line vanishing, because at least the time shows
    /// something happened.
    pub fn label(&self) -> &str {
        match self.kind() {
            Some(kind) => kind.label(),
            None => &self.code,
        }
    }

    pub fn detail(&self) -> &str {
        &self.detail
    }

    /// For a "started" event, the `journal` level the service started with; a start recorded
    /// without one was a version that always kept everything. `None` for any other event.
    pub(super) fn started_level(&self) -> Option<JournalDetail> {
        (self.kind() == Some(EventKind::Started)).then(|| {
            self.detail
                .rsplit_once(STARTED_LEVEL)
                .and_then(|(_, level)| JournalDetail::parse(level))
                .unwrap_or(JournalDetail::All)
        })
    }
}

/// The detail of the event written each time the service starts. It names the `journal` level
/// in use, which is how [`super::older_detail`] tells when lookups were kept at more detail.
pub fn started_detail(level: JournalDetail) -> String {
    format!("Phylode started serving; {STARTED_LEVEL}{}", level.name())
}

/// Text read back from the journal directory, made safe to print: control characters other
/// than tabs and line breaks become `_`.
///
/// What breaks if you change it: the service account can write those files, so whoever took
/// it over could hide terminal escape sequences in them; printed as read, they would act on
/// the administrator's terminal. `sanitize` only covers what this program writes.
pub fn printable(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() && c != '\t' && c != '\n' {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// Strips characters that would break "one record per line, one field per column"; empty
/// values become `-`.
///
/// What breaks if you change it: domain names come off the network and are untrusted input.
/// Without this substitution, a name containing a newline could forge an entire query entry
/// in the journal. Empty values become `-` because a trailing empty column is swallowed by
/// any reader that trims whitespace, silently shortening the row.
fn sanitize(value: &str) -> String {
    if value.is_empty() {
        return HIDDEN.to_string();
    }
    value
        .chars()
        .map(|c| if c.is_control() || c == '\t' { '_' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn record(name: &str, disposition: Disposition, reason: &'static str) -> Record {
        Record {
            at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_789_388_676),
            client: "192.168.0.9".parse().unwrap(),
            name: name.to_string(),
            record_type: "A".into(),
            disposition,
            reason: reason.into(),
        }
    }

    /// Should change: every outcome written reads back as itself, at every level, whatever
    /// the name holds; what the level leaves out reads back as absent.
    /// Should not change: an outcome this version does not know is still a lookup.
    #[test]
    fn a_written_lookup_reads_back() {
        let zone = LocalZone::utc();
        for &outcome in Disposition::ALL {
            for (name, read_name) in [
                ("shop.example.com", Some("shop.example.com")),
                ("a\tb\n\u{1b}c.example.com", Some("a_b__c.example.com")),
                ("", None),
            ] {
                let written = record(name, outcome, "a list");
                let line = format_line(&written, &zone, JournalDetail::All);
                let read = LoggedQuery::parse(&line).unwrap();
                assert_eq!(read.outcome(), Some(outcome), "{line}");
                assert_eq!(read.device(), Some("192.168.0.9"), "{line}");
                assert_eq!(read.domain(), read_name, "{line}");

                let line = format_line(&written, &zone, JournalDetail::Domains);
                let read = LoggedQuery::parse(&line).unwrap();
                assert_eq!((read.device(), read.domain()), (None, read_name), "{line}");

                let line = format_line(&written, &zone, JournalDetail::Zero);
                let read = LoggedQuery::parse(&line).unwrap();
                assert_eq!((read.device(), read.domain()), (None, None), "{line}");
                assert_eq!(read.outcome(), Some(outcome), "{line}");
            }
        }
        let retired = "2026-09-14 10:00:00\t192.168.0.9\ta.example.com\tA\tretired\t-\n";
        assert_eq!(LoggedQuery::parse(retired).unwrap().outcome(), None);
        assert_eq!(LoggedQuery::parse("2026-09-14 10:00:00\t192.168.0.9"), None);
    }

    /// Should change: only a lookup answered through `phylode allow` counts as one.
    /// Should not change: Apple's hard rules, ordinary allows and a blocked lookup do not.
    #[test]
    fn a_lookup_the_user_allowed_is_told_apart() {
        for (outcome, reason, expected) in [
            (Disposition::Allowed, USER_ALLOWED, true),
            (Disposition::Allowed, "Apple service, always allowed", false),
            (Disposition::Allowed, "", false),
            (Disposition::Blocked, USER_ALLOWED, false),
        ] {
            let written = record("shop.example.com", outcome, reason);
            let line = format_line(&written, &LocalZone::utc(), JournalDetail::All);
            assert_eq!(
                LoggedQuery::parse(&line).unwrap().allowed_by_user(),
                expected,
                "{line}"
            );
        }
    }

    /// Should change: an event reads back with its day, kind and detail, and a start gives the
    /// `journal` level it recorded.
    /// Should not change: a kind this version does not know keeps its time and code.
    #[test]
    fn a_written_event_reads_back() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_789_388_676);
        for &kind in EventKind::ALL {
            let event = Event {
                at,
                kind,
                detail: started_detail(JournalDetail::Domains),
            };
            let line = format_event(&event, &LocalZone::fixed_hours(8));
            let read = LoggedEvent::parse(&line).unwrap();
            assert_eq!(read.time(), "2026-09-14 20:24:36");
            assert_eq!(read.day(), "2026-09-14");
            assert_eq!(read.kind(), Some(kind));
            assert_eq!(read.label(), kind.label());
            assert_eq!(read.detail(), event.detail);
            assert_eq!(
                read.started_level(),
                (kind == EventKind::Started).then_some(JournalDetail::Domains)
            );
        }
        let retired = LoggedEvent::parse("2026-09-14 10:00:00\tretired\tgone").unwrap();
        assert_eq!(retired.kind(), None);
        assert_eq!(retired.label(), "retired");
    }
}
