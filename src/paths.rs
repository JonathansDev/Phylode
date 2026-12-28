//! Every place on this Mac that Phylode installs to, writes to or reads by default.
//!
//! What breaks if you change it: the files in `deploy/` and the commands in the README spell
//! the same paths out, and a Mac that already runs Phylode has its files at the old ones.
//! The test below fails when a file in `deploy/` names a path that is not here.

/// Where `install` writes the configuration, and where every command reads it by default.
pub const CONFIG_PATH: &str = "/usr/local/etc/phylode.conf";
/// The installed copy: the only program the three launchd jobs run, at a path that never
/// changes from one version to the next, because macOS lists background items by path.
pub const BINARY_PATH: &str = "/usr/local/bin/phylode";

pub const GATEKEEPER_PLIST_PATH: &str = "/Library/LaunchDaemons/com.Phylode.gatekeeper.plist";
pub const UPDATE_PLIST_PATH: &str = "/Library/LaunchDaemons/com.Phylode.blocklist-update.plist";
pub const UPGRADE_PLIST_PATH: &str = "/Library/LaunchDaemons/com.Phylode.upgrade.plist";
pub const NEWSYSLOG_PATH: &str = "/etc/newsyslog.d/phylode.conf";
/// A copy of the list update script left by an early install, whose job ran it with `bash`.
/// Install and uninstall remove it.
pub const LEGACY_UPDATE_SCRIPT_PATH: &str = "/usr/local/libexec/phylode-update-lists";

/// The user's own lists, which administrators can change without sudo.
pub const ETC_DIR: &str = "/usr/local/etc/phylode";
/// The downloaded lists, which belong to the service account.
pub const LISTS_DIR: &str = "/usr/local/etc/phylode/lists";
/// Where `on` keeps each network service's DNS servers from before, one `service<TAB>servers`
/// line each, `empty` meaning automatic.
pub const DNS_BEFORE_ON_PATH: &str = "/usr/local/etc/phylode/dns-before-on.tsv";

pub const LOG_DIR: &str = "/var/log/phylode";
/// The service's error log, as set by `StandardErrorPath` in the gatekeeper plist.
pub const SERVICE_LOG: &str = "/var/log/phylode/stderr.log";
/// The logs launchd writes for the three jobs (`StandardOutPath`, `StandardErrorPath`), which
/// newsyslog rotates as root. Created by `install` and handed to the service account.
pub const SERVICE_LOGS: [&str; 4] = [
    SERVICE_LOG,
    "/var/log/phylode/stdout.log",
    "/var/log/phylode/update.log",
    "/var/log/phylode/upgrade.log",
];
/// Where the journal goes when the configuration names no `journal_dir`.
///
/// What breaks if you change it: it is the only folder under [`LOG_DIR`] that `install` gives
/// to the service account. Any other belongs to root, so the service cannot open its journal
/// there and runs without one.
pub const JOURNAL_DIR: &str = "/var/log/phylode/queries";

/// What `install` and the upgrade helper remember between runs ([`crate::upgrade::state`]):
/// root's, readable by everyone so `phylode status` and the weekly summary need no sudo,
/// writable only by root because the helper runs what it finds here as root.
pub const STATE_DIR: &str = "/usr/local/libexec/phylode";
/// `<version>\t<source>`, written by every successful install.
pub const INSTALLED_PATH: &str = "/usr/local/libexec/phylode/installed";
/// One record per line; see [`crate::upgrade::state::Record`].
pub const HISTORY_PATH: &str = "/usr/local/libexec/phylode/history.tsv";
/// Versions never to try again, one per line.
pub const REJECTED_PATH: &str = "/usr/local/libexec/phylode/rejected";
/// `<version>\t<YYYY-MM-DD>`: the version the helper last ran an install of, and the day.
pub const TRIED_PATH: &str = "/usr/local/libexec/phylode/tried";
/// Where the helper copies Homebrew's download before checking it.
pub const INCOMING_PATH: &str = "/usr/local/libexec/phylode/incoming";
/// The files `install` replaced, kept until the next install.
pub const PREVIOUS_DIR: &str = "/usr/local/libexec/phylode/previous";
/// Held by the helper while it runs, so only one runs at a time.
pub const LOCK_PATH: &str = "/usr/local/libexec/phylode/lock";

#[cfg(test)]
mod tests {
    use super::*;

    /// The paths under the folders Phylode installs to that `text` names.
    fn named_in(text: &str) -> Vec<&str> {
        text.split(|c: char| !(c.is_ascii_alphanumeric() || "/._-".contains(c)))
            .map(|word| {
                word.trim_start_matches(|c| c != '/')
                    .trim_end_matches(['.', '/'])
            })
            .filter(|word| {
                ["/usr/local/", "/var/", "/etc/", "/Library/"]
                    .iter()
                    .any(|folder| word.starts_with(folder))
            })
            .collect()
    }

    /// Should change: nothing here when a path moves, only the constant and the file.
    /// Should not change: a file in `deploy/` that names a path nothing installs, reads or
    /// rotates, which would show only on a Mac that runs `install`.
    #[test]
    fn deploy_files_name_only_paths_listed_here() {
        let lists = ["hagezi-main.txt", "hagezi-tif.txt"].map(|name| format!("{LISTS_DIR}/{name}"));
        let own = ["allow.txt", "block.txt"].map(|name| format!("{ETC_DIR}/{name}"));
        let mut known: Vec<&str> = vec![CONFIG_PATH, BINARY_PATH, LISTS_DIR, JOURNAL_DIR];
        known.extend(SERVICE_LOGS);
        known.extend(lists.iter().chain(&own).map(String::as_str));

        for (file, text, expected) in [
            (
                "gatekeeper.plist",
                include_str!("../deploy/com.Phylode.gatekeeper.plist"),
                4,
            ),
            (
                "blocklist-update.plist",
                include_str!("../deploy/com.Phylode.blocklist-update.plist"),
                5,
            ),
            (
                "upgrade.plist",
                include_str!("../deploy/com.Phylode.upgrade.plist"),
                3,
            ),
            (
                "update-blocklists.sh",
                include_str!("../deploy/update-blocklists.sh"),
                4,
            ),
            ("phylode.conf", include_str!("../deploy/phylode.conf"), 5),
            (
                "newsyslog.conf",
                include_str!("../deploy/phylode.newsyslog.conf"),
                4,
            ),
        ] {
            let mut named = named_in(text);
            named.retain(|path| *path != "/etc/newsyslog.d");
            assert!(
                named.len() >= expected,
                "{file}: found only {named:?}; the search no longer sees its paths"
            );
            for path in named {
                assert!(
                    known.contains(&path),
                    "{file} names {path}, not in paths.rs"
                );
            }
        }
    }
}
