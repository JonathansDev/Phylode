//! `phylode status`: what is installed, what the configuration means and what state the lists
//! are in, read from this Mac first and written out after.
//!
//! What breaks if you change it: the lists are loaded the way the service loads them, so the
//! numbers and warnings match what the service has. A shorter way of counting would tell the
//! user a domain is blocked when the service never read it.

use std::fmt::Write as _;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::install;
use crate::journal::{self, LocalZone, OlderDetail};
use crate::plural;
use crate::policy::blocklist::unusable_entries;
use crate::policy::{Allowlist, Lists, held_entries, held_path};
use crate::upgrade::state::{self, Installed, Record};

/// Everything read from this Mac, so that the text can be tested without an installation.
struct Facts<'a> {
    config_path: &'a Path,
    config: &'a Config,
    /// What `install` recorded, if it ever ran.
    installed: Option<Installed>,
    last_upgrade: Option<Record>,
    /// This Mac's address on its network, `None` while it is offline.
    address: Option<IpAddr>,
    zone: String,
    older_detail: OlderDetail,
    blocklists: Vec<ListFile>,
    /// Lists that could not be used, whose backup was read instead.
    restored: Vec<String>,
    blocking: Blocking,
    own_blocklist: Option<ListFile>,
    /// Entries in the user's own allowlist, or why it could not be read; `None` when the
    /// configuration names none.
    allowlist: Option<Result<usize, String>>,
}

/// One list file as it is on disk.
struct ListFile {
    path: PathBuf,
    exists: bool,
    age_in_days: Option<u64>,
    /// Entries that can never match, which loading drops without a word.
    unusable: usize,
    /// Entries in an update that was set aside for holding under half of this list.
    held: Option<usize>,
}

/// What a service starting now would block.
enum Blocking {
    /// Every list was read: this many domains.
    All(usize),
    /// Not every list could be used, and the others hold `domains`.
    Some { error: String, domains: usize },
    /// No list could be used.
    Nothing { error: String },
}

/// The text `phylode status` prints for the configuration read from `config_path`.
pub fn status(config_path: &Path, config: &Config) -> String {
    render(&gather(config_path, config))
}

fn gather<'a>(config_path: &'a Path, config: &'a Config) -> Facts<'a> {
    let lists = Lists::new(config);
    let load = lists.load_blocklist();
    let blocking = match (load.outcome, lists.blocklist().loaded_len()) {
        (Ok(domains), _) => Blocking::All(domains),
        (Err(error), Some(domains)) => Blocking::Some {
            error: error.to_string(),
            domains,
        },
        (Err(error), None) => Blocking::Nothing {
            error: error.to_string(),
        },
    };
    Facts {
        config_path,
        config,
        installed: Installed::read(),
        last_upgrade: state::last_record(),
        address: install::network_address(config),
        zone: LocalZone::system_or_utc().name().to_string(),
        older_detail: journal::older_detail(config.journal_dir(), config.journal()),
        blocklists: config
            .blocklists()
            .iter()
            .map(|path| ListFile::read(path))
            .collect(),
        restored: load.restored.iter().map(ToString::to_string).collect(),
        blocking,
        own_blocklist: config.user_blocklist().map(ListFile::read),
        allowlist: lists
            .load_allowlist()
            .map(|entries| entries.map_err(|error| error.to_string())),
    }
}

impl ListFile {
    fn read(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            exists: path.exists(),
            age_in_days: age_in_days(path),
            unusable: std::fs::read_to_string(path).map_or(0, |text| unusable_entries(&text)),
            held: held_entries(path),
        }
    }

    fn exists_mark(&self) -> &'static str {
        if self.exists {
            ""
        } else {
            " (not created yet)"
        }
    }

    /// How long since the file was updated. The updater runs daily, so more than 3 days means
    /// it is broken and that has to be visible.
    fn age_mark(&self) -> String {
        match self.age_in_days {
            None => String::new(),
            Some(0) => " (updated today)".to_string(),
            Some(1) => " (updated 1 day ago)".to_string(),
            Some(days @ 2..=3) => format!(" (updated {days} days ago)"),
            Some(days) => {
                format!(" (warning: not updated for {days} days; the daily schedule may be broken)")
            }
        }
    }

    fn unusable_mark(&self) -> String {
        match self.unusable {
            0 => String::new(),
            count => format!(
                " (warning: {} can never match — wildcards, adblock rules and Unicode not \
                 written as xn-- are not supported)",
                plural(count, "entry", "entries")
            ),
        }
    }
}

/// Whole days since a file was last modified; `None` when it does not exist.
pub(crate) fn age_in_days(path: &Path) -> Option<u64> {
    let age = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()?
        .elapsed()
        .ok()?;
    Some(age.as_secs() / 86_400)
}

fn render(facts: &Facts) -> String {
    let mut out = String::new();
    render_installation(&mut out, facts);
    render_service(&mut out, facts.config);
    render_journal(&mut out, facts);
    render_blocklists(&mut out, facts);
    render_own_lists(&mut out, facts);
    render_rebinding(&mut out, facts.config);
    out
}

fn render_installation(out: &mut String, facts: &Facts) {
    let _ = writeln!(out, "{}", version_line(facts.installed.as_ref()));
    if let Some(record) = &facts.last_upgrade {
        let _ = writeln!(
            out,
            "Last upgrade: {} — {}",
            record.timestamp(),
            record.change().sentence()
        );
    }
    let _ = writeln!(out, "Configuration: {}", facts.config_path.display());
    let extra: Vec<String> = facts
        .config
        .served_networks()
        .iter()
        .map(|network| format!(", {network}"))
        .collect();
    let _ = writeln!(
        out,
        "Answers: this Mac and devices on private network ranges{}",
        extra.concat().replacen(", ", ", plus ", 1)
    );
    let _ = match facts.address {
        Some(address) => writeln!(out, "Other devices reach it at: {address}"),
        None => writeln!(
            out,
            "Other devices reach it at: unknown (this Mac is offline)"
        ),
    };
    let _ = writeln!(
        out,
        "Time zone for journal dates: {} (this Mac's setting)",
        facts.zone
    );
}

/// This program's version and, when `install` recorded one, the installed copy's version and
/// where it came from.
fn version_line(installed: Option<&Installed>) -> String {
    let own = env!("CARGO_PKG_VERSION");
    match installed {
        None => format!("Version: {own}"),
        Some(installed) if installed.version().to_string() == own => {
            format!("Version: {own}, {}", installed.source().label())
        }
        Some(installed) => format!(
            "Version: {own} (the installed copy is {}, {})",
            installed.version(),
            installed.source().label()
        ),
    }
}

fn render_service(out: &mut String, config: &Config) {
    let _ = writeln!(
        out,
        "Upstreams: {}, all encrypted; never downgrades to plaintext when unreachable",
        plural(config.upstreams().len(), "server", "servers")
    );
    for upstream in config.upstreams() {
        let _ = writeln!(
            out,
            "  · {:?} {} (certificate name {})",
            upstream.protocol(),
            upstream.ip(),
            upstream.server_name()
        );
    }
    let _ = writeln!(
        out,
        "Protection: {} ({}, updated daily)",
        config.protection().name(),
        config.protection().lists()
    );
    let _ = writeln!(
        out,
        "Blocked answers cached by devices for: {:?}",
        config.block_ttl()
    );
}

fn render_journal(out: &mut String, facts: &Facts) {
    let config = facts.config;
    let _ = writeln!(
        out,
        "Query journal: {}, kept {} days, journal = {}",
        config.journal_dir().display(),
        config.journal_retention_days(),
        config.journal().name()
    );
    let _ = match &facts.older_detail {
        OlderDetail::None => Ok(()),
        OlderDetail::NotApplied(running) => writeln!(
            out,
            "  The running service still keeps {}; journal = {} applies once it restarts: \
             sudo phylode install",
            running.name(),
            config.journal().name()
        ),
        OlderDetail::Until(day) => writeln!(
            out,
            "  Lookups up to {day} keep more than {} does. They are deleted after {}, and weekly \
             summaries saved by then after 12 weeks; to delete both now: sudo phylode forget",
            config.journal().name(),
            days_after(day, config.journal_retention_days())
        ),
    };
}

/// The date `days` after `day` (both `YYYY-MM-DD`): the last day a journal file for `day` is
/// kept when the retention is `days`.
fn days_after(day: &str, days: u32) -> String {
    day.parse::<jiff::civil::Date>()
        .ok()
        .and_then(|date| {
            date.checked_add(jiff::Span::new().days(i64::from(days)))
                .ok()
        })
        .map_or_else(
            || format!("{days} days after {day}"),
            |date| date.to_string(),
        )
}

fn render_blocklists(out: &mut String, facts: &Facts) {
    let _ = writeln!(
        out,
        "Blocklists: {}",
        plural(facts.blocklists.len(), "file", "files")
    );
    for list in &facts.blocklists {
        let _ = writeln!(
            out,
            "  · {}{}{}{}",
            list.path.display(),
            list.exists_mark(),
            list.age_mark(),
            list.unusable_mark()
        );
        if let Some(entries) = list.held {
            let _ = writeln!(
                out,
                "    Warning: the last update had only {}, under half of this list, so it was set \
                 aside and this list is still in use. If the list really did shrink, use the \
                 update with: sudo mv {} {}",
                plural(entries, "entry", "entries"),
                held_path(&list.path).display(),
                list.path.display()
            );
        }
    }
    for restored in &facts.restored {
        let _ = writeln!(
            out,
            "  Warning: {restored}. The service keeps any list it loaded before; if it \
             restarted now it would use that backup"
        );
    }
    let _ = match &facts.blocking {
        Blocking::All(domains) => writeln!(
            out,
            "  {} will be blocked in total",
            plural(*domains, "domain", "domains")
        ),
        Blocking::Some { error, domains } => writeln!(
            out,
            "  Warning: {error}. The service keeps any list it loaded before; if it \
             restarted now it would start with only the lists that read ({})",
            plural(*domains, "domain", "domains")
        ),
        Blocking::Nothing { error } => writeln!(
            out,
            "  Warning: {error}. The service keeps any list it loaded before, but would \
             start with none if it restarted now"
        ),
    };
}

fn render_own_lists(out: &mut String, facts: &Facts) {
    let _ = match &facts.own_blocklist {
        Some(list) => writeln!(
            out,
            "Your own blocklist: {}{}{}",
            list.path.display(),
            list.exists_mark(),
            list.unusable_mark()
        ),
        None => writeln!(
            out,
            "Your own blocklist: no user_blocklist set in the configuration"
        ),
    };
    let _ = match facts.config.allowlist().zip(facts.allowlist.as_ref()) {
        Some((path, Ok(entries))) => writeln!(
            out,
            "Your own allowlist: {} ({})",
            path.display(),
            plural(*entries, "entry", "entries")
        ),
        Some((_, Err(error))) => writeln!(out, "Your own allowlist: not loaded ({error})"),
        None => writeln!(
            out,
            "Your own allowlist: no allowlist set in the configuration"
        ),
    };
    let _ = writeln!(
        out,
        "Always allowed (hardcoded, not configurable): {}",
        Allowlist::hard_rules().join(", ")
    );
}

fn render_rebinding(out: &mut String, config: &Config) {
    let _ = match config.internal_domains() {
        [] => writeln!(out, "Rebinding defense: on, with no exempt domains"),
        domains => writeln!(
            out,
            "Rebinding defense: on; these domains are exempt (may point inward): {}",
            domains.join(", ")
        ),
    };
    if !config.nat64_prefixes().is_empty() {
        let prefixes: Vec<String> = config
            .nat64_prefixes()
            .iter()
            .map(ToString::to_string)
            .collect();
        let _ = writeln!(
            out,
            "NAT64 prefixes the rebinding defense also reads: 64:ff9b::/96, {}",
            prefixes.join(", ")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upgrade::Version;
    use crate::upgrade::state::Source;

    #[test]
    fn the_version_line_names_where_the_installed_copy_came_from() {
        let own = Version::current().unwrap();
        let older = Version::parse("0.0.1").unwrap();
        assert_eq!(version_line(None), format!("Version: {own}"));
        assert_eq!(
            version_line(Some(&Installed::new(own, Source::Homebrew))),
            format!("Version: {own}, installed from Homebrew")
        );
        assert_eq!(
            version_line(Some(&Installed::new(older, Source::Built))),
            format!("Version: {own} (the installed copy is 0.0.1, built from source)")
        );
    }

    /// Should change: a list the daily update stopped reaching, an update set aside, a list
    /// that cannot be read and lookups kept in more detail than asked for each get a line
    /// that says so, with the command that settles it.
    /// Should not change: the same Mac with nothing wrong prints no warning.
    #[test]
    fn what_needs_attention_is_said_and_nothing_else_is() {
        let config = Config::parse(
            "listen = 127.0.0.1:53\n\
             upstream = tls 192.0.2.1 dns.example.net\n\
             blocklist = /lists/main.txt\n\
             serve_network = 198.51.100.0/24\n\
             serve_network = 203.0.113.0/24\n",
        )
        .unwrap();
        let list = |age, held| ListFile {
            path: "/lists/main.txt".into(),
            exists: true,
            age_in_days: Some(age),
            unusable: 0,
            held,
        };
        let healthy = Facts {
            config_path: Path::new("/etc/example.conf"),
            config: &config,
            installed: None,
            last_upgrade: None,
            address: None,
            zone: "UTC".to_string(),
            older_detail: OlderDetail::None,
            blocklists: vec![list(3, None)],
            restored: Vec::new(),
            blocking: Blocking::All(2),
            own_blocklist: None,
            allowlist: None,
        };
        let text = render(&healthy);
        assert!(!text.to_lowercase().contains("warning"), "{text}");
        assert!(text.contains("  2 domains will be blocked in total\n"));
        assert!(text.contains("ranges, plus 198.51.100.0/24, 203.0.113.0/24\n"));

        let text = render(&Facts {
            blocklists: vec![list(4, Some(1))],
            blocking: Blocking::Nothing {
                error: "no list could be read".to_string(),
            },
            older_detail: OlderDetail::Until("2026-02-25".to_string()),
            ..healthy
        });
        for expected in [
            "not updated for 4 days",
            "had only 1 entry, under half of this list",
            "sudo mv /lists/main.held.txt /lists/main.txt",
            "Warning: no list could be read.",
            "deleted after 2026-03-07",
            "sudo phylode forget",
        ] {
            assert!(text.contains(expected), "missing {expected:?}:\n{text}");
        }
    }
}
