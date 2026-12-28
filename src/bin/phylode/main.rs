//! Phylode's entry point: reads the command line and runs the command it names, from
//! `install` to `report`. Running the service itself is [`service`].
//!
//! The commands are flat, one verb per job. The three launchd jobs enter through `phylode run
//! service | lists | upgrade`, which the help leaves out because nobody types them.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use phylode::config::Config;
use phylode::journal::{self, LocalZone};
use phylode::upgrade::{self, state};
use phylode::{build, cli, diagnostics, install, paths, report, status};
use phylode::{log_line, out, out_line, plural};

mod service;

/// What `phylode`, `phylode help` and a mistyped command print. What breaks if you change it:
/// `tests/closed_output.rs` checks it lists exactly the commands people type.
const USAGE: &str = "\
Usage:
  sudo phylode install           install or update the boot service
  sudo phylode uninstall         remove the service (your lists and journal stay)
  sudo phylode on                point this Mac's DNS at it
  sudo phylode off               put this Mac's DNS back as it was before on
  phylode allow <domain>         allow a domain
  phylode block <domain>         block a domain
  phylode status                 show the version, configuration and list status
  phylode report [days]          weekly summary (7 days by default)
  sudo phylode forget            delete the lookup journal and saved weekly summaries now
  phylode feedback               a report to paste into a bug report; holds no domains,
                                 addresses or names
  phylode --version              show which version is installed

allow and block each undo the other, taking effect within seconds.
--config <file> reads another configuration than /usr/local/etc/phylode.conf.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match Command::parse(&args) {
        Ok(command) => command.run(),
        Err(message) => {
            log_line!("{message}");
            ExitCode::from(2)
        }
    }
}

enum Command {
    /// `run service`: the service itself, as launchd starts it.
    RunService {
        config_path: PathBuf,
    },
    /// `run lists`: the daily list update, given the list folder and configuration.
    RunLists {
        args: Vec<String>,
    },
    /// `run upgrade`: the upgrade helper.
    RunUpgrade,
    Allow {
        config_path: PathBuf,
        domain: String,
    },
    Block {
        config_path: PathBuf,
        domain: String,
    },
    Status {
        config_path: PathBuf,
    },
    Feedback {
        config_path: PathBuf,
    },
    Report {
        config_path: PathBuf,
        days: u32,
    },
    Install,
    On,
    Off,
    Uninstall,
    Forget,
    Help,
    Version,
}

impl Command {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut rest: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut config_path = PathBuf::from(paths::CONFIG_PATH);

        // --config may appear anywhere, so pull it out before looking at the subcommand.
        if let Some(index) = rest.iter().position(|a| *a == "--config") {
            let value = rest
                .get(index + 1)
                .ok_or_else(|| "--config needs a path to a configuration file".to_string())?;
            config_path = PathBuf::from(value);
            rest.drain(index..=index + 1);
        }

        match rest.as_slice() {
            [] | ["--help" | "-h" | "help"] => Ok(Self::Help),
            ["--version" | "-V" | "version"] => Ok(Self::Version),
            ["run", "service"] => Ok(Self::RunService { config_path }),
            ["run", "lists", args @ ..] if args.len() <= 2 => Ok(Self::RunLists {
                args: args.iter().map(ToString::to_string).collect(),
            }),
            ["run", "upgrade"] => Ok(Self::RunUpgrade),
            ["status"] => Ok(Self::Status { config_path }),
            ["feedback"] => Ok(Self::Feedback { config_path }),
            ["install"] => Ok(Self::Install),
            ["on"] => Ok(Self::On),
            ["off"] => Ok(Self::Off),
            ["uninstall"] => Ok(Self::Uninstall),
            ["forget"] => Ok(Self::Forget),
            ["report"] => Ok(Self::Report {
                config_path,
                days: 7,
            }),
            ["report", days] => Ok(Self::Report {
                config_path,
                days: days
                    .parse()
                    .ok()
                    .filter(|&days: &u32| days > 0)
                    .ok_or_else(|| format!("days must be a positive integer; got {days}"))?,
            }),
            ["allow", domain] => Ok(Self::Allow {
                config_path,
                domain: (*domain).to_string(),
            }),
            ["block", domain] => Ok(Self::Block {
                config_path,
                domain: (*domain).to_string(),
            }),
            ["allow" | "block"] => Err(format!("Which domain?\n\n{USAGE}")),
            other => Err(format!(
                "Unknown command: phylode {}\n\n{USAGE}",
                other.join(" ")
            )),
        }
    }

    fn run(self) -> ExitCode {
        match self {
            Self::Help => {
                out_line!("{USAGE}");
                ExitCode::SUCCESS
            }
            Self::Version => {
                if build::is_test_build() {
                    out_line!("Phylode {} (test build)", env!("CARGO_PKG_VERSION"));
                } else {
                    out_line!("Phylode {}", env!("CARGO_PKG_VERSION"));
                }
                ExitCode::SUCCESS
            }
            Self::RunService { config_path } => service::serve(&config_path),
            Self::RunLists { args } => match install::run_list_update(&args) {
                Ok(status) => status
                    .code()
                    .and_then(|code| u8::try_from(code).ok())
                    .map_or(ExitCode::FAILURE, ExitCode::from),
                Err(error) => {
                    log_line!("Could not run the list update: {error}");
                    ExitCode::FAILURE
                }
            },
            Self::RunUpgrade => match upgrade::run() {
                Ok(step) => {
                    log_line!("{} {step}", journal_now());
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    log_line!("{} {error}", journal_now());
                    ExitCode::FAILURE
                }
            },
            Self::Allow {
                config_path,
                domain,
            } => edit(&config_path, &domain, cli::allow),
            Self::Block {
                config_path,
                domain,
            } => edit(&config_path, &domain, cli::block),
            Self::Status { config_path } => status(&config_path),
            Self::Feedback { config_path } => {
                out!("{}", diagnostics::feedback(&config_path));
                ExitCode::SUCCESS
            }
            Self::Report { config_path, days } => weekly_report(&config_path, days),
            Self::Install => {
                let result = install::install();
                let failed = result.is_err();
                let code = finish(result);
                if failed && install::this_mac_uses_it() {
                    log_line!(
                        "This Mac still uses Phylode for DNS, and it may not be running now. To \
                         get DNS back until install succeeds: sudo phylode off"
                    );
                }
                code
            }
            Self::On => finish(install::on().map(|switched| {
                out_line!("This Mac now uses Phylode for DNS on:");
                for service in switched.services {
                    out_line!("  {service}");
                }
                out_line!("To switch back: sudo phylode off");
                out_line!();
                out_line!("{}", network_hint(switched.network_address));
            })),
            Self::Off => finish(install::off().map(|services| {
                if services.is_empty() {
                    out_line!("No network service was using Phylode; nothing changed.");
                } else {
                    out_line!("DNS is back to how it was before phylode on, on:");
                    for service in services {
                        out_line!("  {service}");
                    }
                }
            })),
            Self::Uninstall => {
                // Read before uninstall removes it.
                let installed = state::Installed::read();
                finish(install::uninstall().map(|restored| {
                    for service in restored {
                        out_line!("DNS back as it was: {service}");
                    }
                    out_line!("Removed.\n\n{}", install::leftovers_message());
                    if installed.is_some_and(|i| i.source() == state::Source::Homebrew) {
                        out_line!("Homebrew's copy is still there. To remove it too:");
                        out_line!("  brew uninstall phylode");
                    }
                }))
            }
            Self::Forget => finish(install::forget().map(|removed| {
                out_line!(
                    "Deleted {}: every recorded lookup and saved weekly summary. Lookups from now \
                     on are kept as the journal setting says.",
                    plural(removed, "file", "files")
                );
            })),
        }
    }
}

/// How the rest of the network starts using this Mac.
fn network_hint(address: Option<std::net::IpAddr>) -> String {
    match address {
        Some(address) => format!(
            "Other devices on this network can use it too: set {address} as the DNS server in \
             your router's DHCP settings, or on each device. Keep this Mac's address fixed (a \
             DHCP reservation on the router), or devices lose it when it changes."
        ),
        None => "This Mac has no network connection right now, so there is no address to give \
                 other devices yet; run phylode status once it is connected."
            .to_string(),
    }
}

/// Prints an install-family error and turns the result into an exit code.
fn finish(result: Result<(), install::InstallError>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log_line!("Did not finish: {error}");
            ExitCode::FAILURE
        }
    }
}

type EditFn = fn(&str, Option<&Path>, Option<&Path>) -> Result<cli::Outcome, cli::CliError>;

fn edit(config_path: &Path, domain: &str, action: EditFn) -> ExitCode {
    let Some(config) = load_config(config_path) else {
        return ExitCode::from(2);
    };
    match action(domain, config.allowlist(), config.user_blocklist()) {
        Ok(outcome) => {
            out_line!("{}", outcome.message());
            ExitCode::SUCCESS
        }
        Err(error) => {
            log_line!("{error}");
            ExitCode::from(2)
        }
    }
}

fn status(config_path: &Path) -> ExitCode {
    let Some(config) = load_config(config_path) else {
        return ExitCode::from(2);
    };
    out!("{}", status::status(config_path, &config));
    ExitCode::SUCCESS
}

/// Now, as the journal writes times, for the upgrade helper's log.
fn journal_now() -> String {
    journal::Civil::from_unix(journal::unix_now(), &LocalZone::system_or_utc()).timestamp_string()
}

fn weekly_report(config_path: &Path, days: u32) -> ExitCode {
    let Some(config) = load_config(config_path) else {
        return ExitCode::from(2);
    };
    // The journal holds nothing older than its retention, so a longer span only adds empty days.
    let kept = config.journal_retention_days();
    if days > kept {
        out_line!("The journal keeps {kept} days, so this covers the last {kept}.\n");
    }
    let dates = report::recent_days(
        journal::unix_now(),
        &LocalZone::system_or_utc(),
        days.min(kept.max(1)),
    );
    let summary =
        report::Summary::gather(config.journal_dir(), &dates).with_upgrades(&state::history_text());
    out_line!("{}", summary.render());
    let archive = config.journal_dir().join(report::archive::ARCHIVE_DIR);
    if archive.is_dir() {
        out_line!(
            "Past weekly summaries are kept in {} (12 weeks)",
            archive.display()
        );
    }
    ExitCode::SUCCESS
}

fn load_config(path: &Path) -> Option<Config> {
    match Config::load(path) {
        Ok(config) => Some(config),
        Err(error) => {
            log_line!(
                "Could not use the configuration file {}: {error}",
                path.display()
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Should change: `--version`, `-V` and `version` ask for the version.
    /// Should not change: an unknown word is still refused, with the usage.
    #[test]
    fn the_version_can_be_asked_for() {
        for word in ["--version", "-V", "version"] {
            let args = vec![word.to_string()];
            assert!(
                matches!(Command::parse(&args), Ok(Command::Version)),
                "{word}"
            );
        }
        let args = vec!["versions".to_string()];
        assert!(Command::parse(&args).is_err());
    }

    fn parse(words: &[&str]) -> Result<Command, String> {
        let args: Vec<String> = words.iter().map(ToString::to_string).collect();
        Command::parse(&args)
    }

    /// Should change: bare `phylode` prints the help instead of starting the service, the
    /// service and the two other launchd jobs enter through `run`, and `feedback` replaces
    /// `diagnostics`.
    /// Should not change: `--config` still applies wherever it is written.
    #[test]
    fn the_commands_are_flat_and_launchd_enters_through_run() {
        assert!(matches!(parse(&[]), Ok(Command::Help)));
        assert!(matches!(parse(&["help"]), Ok(Command::Help)));
        assert!(matches!(
            parse(&["run", "service", "--config", "/tmp/x.conf"]),
            Ok(Command::RunService { config_path }) if config_path == Path::new("/tmp/x.conf")
        ));
        assert!(matches!(
            parse(&["--config", "/tmp/x.conf", "run", "service"]),
            Ok(Command::RunService { config_path }) if config_path == Path::new("/tmp/x.conf")
        ));
        assert!(matches!(
            parse(&["run", "lists", "/a", "/b"]),
            Ok(Command::RunLists { args }) if args == ["/a", "/b"]
        ));
        assert!(
            matches!(parse(&["run", "lists"]), Ok(Command::RunLists { args }) if args.is_empty())
        );
        assert!(parse(&["run", "lists", "/a", "/b", "/c"]).is_err());
        assert!(matches!(
            parse(&["run", "upgrade"]),
            Ok(Command::RunUpgrade)
        ));
        assert!(parse(&["run"]).is_err());
        assert!(matches!(parse(&["feedback"]), Ok(Command::Feedback { .. })));
        assert!(parse(&["diagnostics"]).is_err());
        assert!(parse(&["--config", "/tmp/x.conf"]).is_ok_and(|c| matches!(c, Command::Help)));
    }
}
