//! The block and allow lists of one configuration: which files they come from, loading them,
//! reloading them when the files change, and what each load means for the network.
//!
//! What breaks if you change it: what the log and the journal say about a failed load, and so
//! whether the network was still protected, is decided here and nowhere else. Two readings of "the list failed" would let the weekly
//! summary report a gap that did not happen, or miss one that did.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::config::Config;
use crate::journal::{EventKind, Journal};
use crate::plural;

use super::allowlist::{Allowlist, AllowlistError};
use super::blocklist::{Blocklist, BlocklistError, Load, Restored, held_entries, held_path};

/// How the service's log line starts once the blocklist is in memory. `install` watches the
/// log for it. What breaks if you change it: [`News::record`] prints this constant, so the two
/// stay in step; a log line written some other way would never be seen.
pub const BLOCKLIST_LOADED: &str = "Blocklist loaded";

/// The lists one configuration names, shared by the service's queries and its reloader.
/// Cloning is cheap; clones share the loaded lists and what was seen of the files.
#[derive(Clone, Debug)]
pub struct Lists {
    blocklist: Blocklist,
    allowlist: Allowlist,
    files: Arc<Files>,
    seen: Arc<Mutex<Seen>>,
}

/// The files the lists come from.
#[derive(Debug)]
struct Files {
    /// The downloaded lists; one that cannot be used is a failure.
    downloaded: Vec<PathBuf>,
    /// What `phylode block` writes; missing until it is first used.
    blocked: Option<PathBuf>,
    /// What `phylode allow` writes; missing until it is first used.
    allowed: Option<PathBuf>,
}

/// The fingerprints of the files as last looked at, `None` before the first look.
#[derive(Debug, Default)]
struct Seen {
    held: Option<String>,
    blocklist: Option<String>,
    allowlist: Option<String>,
}

/// Something that happened to the lists, for the log and the journal.
#[derive(Debug)]
pub enum News {
    /// The daily update of `list` had under half its entries and was set aside.
    Held { list: PathBuf, entries: usize },
    /// Nothing was loaded yet and a list could not be used, so its backup was.
    Restored(Restored),
    /// The blocklist is in memory, with this many domains.
    BlocklistLoaded(usize),
    /// Not every file could be used, but a list is loaded, with `domains` in it, so blocking
    /// continues.
    BlocklistKept {
        error: BlocklistError,
        domains: usize,
    },
    /// No list is loaded, so nothing is blocked.
    BlocklistFailed(BlocklistError),
    /// The allowlist is in memory, with this many of the user's entries.
    AllowlistLoaded(usize),
    /// The allowlist could not be read; the entries loaded before stay.
    AllowlistFailed(AllowlistError),
}

impl Lists {
    /// The lists `config` names, with nothing loaded yet.
    pub fn new(config: &Config) -> Self {
        Self {
            blocklist: Blocklist::new(),
            allowlist: Allowlist::new(),
            files: Arc::new(Files {
                downloaded: config.blocklists().to_vec(),
                blocked: config.user_blocklist().map(PathBuf::from),
                allowed: config.allowlist().map(PathBuf::from),
            }),
            seen: Arc::default(),
        }
    }

    pub fn blocklist(&self) -> &Blocklist {
        &self.blocklist
    }

    pub fn allowlist(&self) -> &Allowlist {
        &self.allowlist
    }

    /// Loads the blocklist from every file, whether or not the files changed.
    pub fn load_blocklist(&self) -> Load {
        let optional: Vec<&PathBuf> = self.files.blocked.iter().collect();
        self.blocklist.load_all(&self.files.downloaded, &optional)
    }

    /// Loads the allowlist, whether or not its file changed; `None` when the configuration
    /// names no file.
    pub fn load_allowlist(&self) -> Option<Result<usize, AllowlistError>> {
        let path = self.files.allowed.as_deref()?;
        Some(self.allowlist.load_from_file(path))
    }

    /// Loads each list whose files changed since the last call, both on the first, and hands
    /// `tell` everything worth recording as it happens. It reads files, so it blocks the
    /// calling thread.
    ///
    /// What breaks if you change it: the two lists are fingerprinted separately because
    /// `phylode allow` only touches the small allowlist; reloading the million-entry blocklist
    /// for it would cost seconds of CPU and a second copy of the list in memory each time.
    pub fn refresh(&self, mut tell: impl FnMut(News)) {
        let files = &self.files;
        let held: Vec<PathBuf> = files
            .downloaded
            .iter()
            .map(|list| held_path(list))
            .collect();
        if self.changed(|seen| &mut seen.held, &held) {
            for list in &files.downloaded {
                if let Some(entries) = held_entries(list) {
                    tell(News::Held {
                        list: list.clone(),
                        entries,
                    });
                }
            }
        }
        if self.changed(
            |seen| &mut seen.blocklist,
            files.downloaded.iter().chain(&files.blocked),
        ) {
            let load = self.load_blocklist();
            load.restored
                .into_iter()
                .map(News::Restored)
                .for_each(&mut tell);
            // A failed load leaves any list loaded before in place, or at startup uses the
            // files that did read, so whether the network is unprotected depends on whether
            // anything is loaded now; the journal has to tell them apart or the weekly summary
            // reports a gap that did not happen.
            tell(match (load.outcome, self.blocklist.loaded_len()) {
                (Ok(domains), _) => News::BlocklistLoaded(domains),
                (Err(error), Some(domains)) => News::BlocklistKept { error, domains },
                (Err(error), None) => News::BlocklistFailed(error),
            });
        }
        if self.changed(|seen| &mut seen.allowlist, &files.allowed)
            && let Some(outcome) = self.load_allowlist()
        {
            tell(match outcome {
                Ok(entries) => News::AllowlistLoaded(entries),
                Err(error) => News::AllowlistFailed(error),
            });
        }
    }

    /// Whether `files` differ from the last look at them, which `slot` keeps; the first look
    /// counts as different.
    fn changed<'a>(
        &self,
        slot: impl FnOnce(&mut Seen) -> &mut Option<String>,
        files: impl IntoIterator<Item = &'a PathBuf>,
    ) -> bool {
        let now = fingerprint(files.into_iter().map(PathBuf::as_path));
        let mut seen = match self.seen.lock() {
            Ok(seen) => seen,
            // A thread that panicked here left whole fingerprints behind; they still hold.
            Err(poisoned) => poisoned.into_inner(),
        };
        let slot = slot(&mut seen);
        let changed = slot.as_ref() != Some(&now);
        *slot = Some(now);
        changed
    }
}

impl News {
    /// Writes this to the service log and, for what the owner should hear about, to the
    /// journal the weekly summary reads.
    pub fn record(&self, journal: &Journal) {
        match self {
            Self::Held { list, entries } => {
                let name = list.file_name().unwrap_or_default().to_string_lossy();
                let detail = format!(
                    "{name}: update has {}",
                    plural(*entries, "entry", "entries")
                );
                journal.event(
                    EventKind::BlocklistHeld,
                    &*detail,
                    format_args!(
                        "Blocklist update set aside, under half the list in use: {detail}"
                    ),
                );
            }
            Self::Restored(restored) => journal.event(
                EventKind::BlocklistRestored,
                restored.to_string(),
                format_args!("Blocklist could not be used at startup: {restored}"),
            ),
            Self::BlocklistLoaded(domains) => {
                let domains = plural(*domains, "domain", "domains");
                journal.event(
                    EventKind::BlocklistLoaded,
                    &*domains,
                    format_args!("{BLOCKLIST_LOADED}: {domains}"),
                );
            }
            Self::BlocklistKept { error, domains } => journal.event(
                EventKind::BlocklistKept,
                error.to_string(),
                format_args!(
                    "Not every blocklist could be used: {error}. Still blocking with the lists \
                     already loaded ({}).",
                    plural(*domains, "domain", "domains")
                ),
            ),
            Self::BlocklistFailed(error) => journal.event(
                EventKind::BlocklistFailed,
                error.to_string(),
                format_args!("Blocklist failed to load; allowing everything for now: {error}"),
            ),
            Self::AllowlistLoaded(entries) => crate::log_line!(
                "Allowlist loaded: {} (plus {} hardcoded Apple rules)",
                plural(*entries, "entry", "entries"),
                Allowlist::hard_rules().len()
            ),
            // At start-up there are no entries loaded before.
            Self::AllowlistFailed(error) => journal.event(
                EventKind::AllowlistFailed,
                error.to_string(),
                format_args!(
                    "Warning: the allowlist could not be read, so the entries loaded before stay \
                     in effect (none if the service just started) alongside the hardcoded Apple \
                     rules: {error}"
                ),
            ),
        }
    }
}

/// Fingerprints each file by inode, nanosecond modification time and size; a change means
/// reload.
///
/// What breaks if you change it: `phylode allow` writes to a staging file and renames it,
/// which changes the inode every time. Drop the inode and compare only whole seconds and
/// size, and allowing two domains of equal length within the same second silently loses the
/// second one.
fn fingerprint<'a>(paths: impl IntoIterator<Item = &'a Path>) -> String {
    use std::os::unix::fs::MetadataExt;

    let mut parts = Vec::new();
    for path in paths {
        let mark = std::fs::metadata(path)
            .ok()
            .map(|meta| {
                let modified = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                format!("{}:{modified}:{}", meta.ino(), meta.len())
            })
            .unwrap_or_else(|| "missing".to_string());
        parts.push(format!("{}={mark}", path.display()));
    }
    parts.join("|")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Verdict;

    /// Should change: replacing an allowlist of identical size by rename within the same
    /// second still changes the fingerprint (this is exactly how `phylode allow` writes).
    /// Should not change: an untouched file keeps its fingerprint.
    #[test]
    fn a_same_second_same_size_replacement_is_still_detected() {
        let dir = std::env::temp_dir().join(format!("phylode-sig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let allow = dir.join("allow.txt");
        std::fs::write(&allow, "aaaa.com\n").unwrap();
        let before = fingerprint([allow.as_path()]);
        assert_eq!(before, fingerprint([allow.as_path()]));

        let staged = dir.join("allow.txt.tmp");
        std::fs::write(&staged, "bbbb.com\n").unwrap();
        std::fs::rename(&staged, &allow).unwrap();
        assert_ne!(before, fingerprint([allow.as_path()]));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A folder with one downloaded list, and the lists of a configuration naming it, an
    /// allowlist and an own blocklist that do not exist yet.
    fn lists(tag: &str) -> (PathBuf, Lists) {
        let dir = std::env::temp_dir().join(format!("phylode-lists-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ads.txt"), "ads.example.com\n").unwrap();
        let at = dir.display();
        let config = Config::parse(&format!(
            "listen = 127.0.0.1:15353\n\
             upstream = tls 192.0.2.1 dns.example.net\n\
             blocklist = {at}/ads.txt\n\
             allowlist = {at}/allow.txt\n\
             user_blocklist = {at}/block.txt\n"
        ))
        .unwrap();
        (dir, Lists::new(&config))
    }

    /// The kinds of news one refresh gives, in order.
    fn refreshed(lists: &Lists) -> Vec<&'static str> {
        let mut told = Vec::new();
        lists.refresh(|news| {
            told.push(match news {
                News::Held { .. } => "held",
                News::Restored(_) => "restored",
                News::BlocklistLoaded(_) => "loaded",
                News::BlocklistKept { .. } => "kept",
                News::BlocklistFailed(_) => "failed",
                News::AllowlistLoaded(_) => "allowlist loaded",
                News::AllowlistFailed(_) => "allowlist failed",
            });
        });
        told
    }

    /// Should change: `phylode allow` and `phylode block` take effect at the next refresh,
    /// each reloading only its own list.
    /// Should not change: a refresh with no file touched does nothing.
    #[test]
    fn only_the_list_whose_file_changed_is_reloaded() {
        let (dir, lists) = lists("changed");
        assert_eq!(
            lists.blocklist().lookup("ads.example.com"),
            Verdict::Unavailable
        );
        assert_eq!(refreshed(&lists), ["loaded", "allowlist loaded"]);
        assert_eq!(
            lists.blocklist().lookup("ads.example.com"),
            Verdict::Blocked
        );
        assert!(refreshed(&lists).is_empty());

        std::fs::write(dir.join("allow.txt"), "shop.example.com\n").unwrap();
        assert_eq!(refreshed(&lists), ["allowlist loaded"]);
        assert!(lists.allowlist().allows("shop.example.com"));

        std::fs::write(dir.join("block.txt"), "mine.example.com\n").unwrap();
        assert_eq!(refreshed(&lists), ["loaded"]);
        assert_eq!(
            lists.blocklist().lookup("mine.example.com"),
            Verdict::Blocked
        );
        assert!(refreshed(&lists).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Should change: a list damaged while one is loaded is reported as kept, and blocking
    /// goes on; damaged with nothing loaded and no backup it is reported as failed; with a
    /// backup, as restored.
    /// Should not change: a repaired list loads as usual.
    #[test]
    fn a_failed_load_is_told_apart_by_whether_anything_still_blocks() {
        let (dir, running) = lists("damaged");
        assert_eq!(refreshed(&running), ["loaded", "allowlist loaded"]);
        let list = dir.join("ads.txt");
        std::fs::write(&list, "# nothing left\n").unwrap();
        assert_eq!(refreshed(&running), ["kept"]);
        assert_eq!(
            running.blocklist().lookup("ads.example.com"),
            Verdict::Blocked
        );

        let config = |lists: &Lists| Lists {
            blocklist: Blocklist::new(),
            seen: Arc::default(),
            ..lists.clone()
        };
        let starting = config(&running);
        assert_eq!(refreshed(&starting), ["failed", "allowlist loaded"]);
        assert_eq!(
            starting.blocklist().lookup("ads.example.com"),
            Verdict::Unavailable
        );

        std::fs::write(dir.join("ads.prev.txt"), "ads.example.com\n").unwrap();
        let starting = config(&running);
        assert_eq!(
            refreshed(&starting),
            ["restored", "loaded", "allowlist loaded"]
        );

        std::fs::write(&list, "ads.example.com\nnew.example.com\n").unwrap();
        assert_eq!(refreshed(&running), ["loaded"]);
        assert_eq!(running.blocklist().loaded_len(), Some(2));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Should change: an update set aside is reported once, and again only when it changes.
    /// Should not change: the list in use is not reloaded for it.
    #[test]
    fn an_update_set_aside_is_reported_once() {
        let (dir, lists) = lists("held");
        assert_eq!(refreshed(&lists), ["loaded", "allowlist loaded"]);
        std::fs::write(dir.join("ads.held.txt"), "few.example.com\n").unwrap();
        assert_eq!(refreshed(&lists), ["held"]);
        assert!(refreshed(&lists).is_empty());
        std::fs::remove_file(dir.join("ads.held.txt")).unwrap();
        assert!(refreshed(&lists).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
