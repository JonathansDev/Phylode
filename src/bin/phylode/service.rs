//! Runs the gatekeeper in the foreground, as launchd starts it.
//!
//! The startup order is deliberate: bind the listener → start serving immediately → load
//! the blocklist in the background.
//! What breaks if you change it: move list loading ahead of serving and the whole network
//! waits for a list download to finish before it has working name resolution.

use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use phylode::cache::Cache;
use phylode::config::Config;
use phylode::dns::{self, Listener};
use phylode::gatekeeper::{Gatekeeper, Parts};
use phylode::health;
use phylode::install;
use phylode::journal::{self, EventKind, Journal, LocalZone};
use phylode::policy::{AttachedNetworks, Lists, RebindGuard, ServedNetworks};
use phylode::report;
use phylode::upstream::{self, Conductor};
use phylode::{log_line, plural};

use crate::load_config;

/// How often to check whether the list files changed on disk.
///
/// An allow or block is promised to take effect within 10 seconds, so this must be
/// comfortably below that.
const RELOAD_INTERVAL: Duration = Duration::from_secs(2);

pub(crate) fn serve(config_path: &Path) -> ExitCode {
    // The service writes into folders the service account owns. As root it would follow a
    // link that account planted there and write wherever it points (Apple's Secure Coding
    // Guide, "Elevating Privileges Safely": run with the least privilege the work needs).
    // launchd always starts it as _phylode.
    if install::running_as_root() {
        log_line!(
            "Phylode does not run as root. `sudo phylode on` starts it as the _phylode account; \
             to try it out, run it from your own account with a configuration that listens on a \
             port above 1023."
        );
        return ExitCode::from(2);
    }
    let Some(config) = load_config(config_path) else {
        return ExitCode::from(2);
    };
    if let Some(seconds) = phylode::build::TEST_EXIT_AFTER.and_then(|s| s.parse::<u64>().ok()) {
        // A test build standing in for a broken new version (`phylode::build`).
        log_line!("Test build: exiting after {seconds} seconds");
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(seconds));
            std::process::exit(1);
        });
        if seconds == 0 {
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            log_line!("Could not build the async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };

    match runtime.block_on(run(config)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            log_line!("{message}");
            ExitCode::FAILURE
        }
    }
}

async fn run(config: Config) -> Result<(), String> {
    let conductor = Arc::new(
        Conductor::new(config.upstreams())
            .map_err(|error| format!("Upstream configuration is invalid: {error}"))?,
    );

    // In a real deployment launchd binds port 53 and hands us the socket, so the service
    // itself needs no privileges. When not started by launchd (development, manual runs)
    // we bind it ourselves.
    let listener = match Listener::from_launchd() {
        Ok(listener) => {
            let (udp, tcp) = listener.counts();
            log_line!(
                "Adopted launchd's sockets: {udp} UDP, {tcp} TCP (this process is unprivileged)"
            );
            listener
        }
        Err(reason) => {
            log_line!(
                "Not started by launchd ({reason}); binding {:?} directly",
                config.listen()
            );
            Listener::bind(config.listen())
                .await
                .map_err(|error| format!("Could not bind {:?}: {error}", config.listen()))?
        }
    };

    let lists = Lists::new(&config);

    let zone = LocalZone::system_or_utc();
    let journal = match Journal::start(
        config.journal_dir().to_path_buf(),
        config.journal_retention_days(),
        zone.clone(),
        config.journal(),
    ) {
        Ok(journal) => journal,
        Err(error) => {
            log_line!(
                "Warning: the query journal could not be opened; this run will not be journalled: {error}"
            );
            Journal::disabled()
        }
    };

    log_line!(
        "Phylode serving on {:?}; {} (all encrypted, no downgrade), cache limit {}",
        config.listen(),
        plural(conductor.len(), "upstream", "upstreams"),
        config.cache_capacity()
    );
    journal.event(
        EventKind::Started,
        journal::started_detail(config.journal()),
        format_args!(
            "Journalling to {}, kept {} days",
            config.journal_dir().display(),
            config.journal_retention_days()
        ),
    );
    spawn_reloader(lists.clone(), journal.clone());

    if journal.is_open() {
        spawn_archiver(config.clone(), zone);
    }
    spawn_shutdown(journal.clone());

    let upstream_journal = journal.clone();
    upstream::spawn_reprobe(Arc::clone(&conductor), move |down| {
        let (kind, detail) = if down {
            (
                EventKind::UpstreamsDown,
                "every upstream is unreachable; only the cache is holding",
            )
        } else {
            (
                EventKind::UpstreamsRecovered,
                "at least one upstream recovered",
            )
        };
        upstream_journal.event(kind, detail, format_args!("{detail}"));
    });

    // The self health check must be wired up before serving starts, and the address has to
    // be read before the listener is handed over. launchd's KeepAlive only checks whether
    // the process exists; it does nothing when the process is stuck but still alive.
    match listener.probe_target() {
        Some(target) => match health::spawn(target, journal.clone()) {
            Ok(()) => log_line!("Self health check running; test queries go to {target}"),
            Err(error) => log_line!(
                "Warning: could not start the self health check: {error} — \
                     a hang that does not exit will go unnoticed"
            ),
        },
        None => log_line!(
            "Warning: no UDP listener, so this run has no self health check — \
             a hang that does not exit will go unnoticed"
        ),
    }

    let cache = Arc::new(Cache::new(config.cache_capacity(), config.stale_max_age()));
    let own_addresses = listener.local_ips();
    let attached = AttachedNetworks::default();
    match attached.watch() {
        Ok(true) => log_line!("Following this Mac's networks as macOS reports changes"),
        Ok(false) => log_line!(
            "Warning: macOS does not report network changes to Phylode; this Mac's networks \
             are re-read every minute instead"
        ),
        Err(error) => log_line!("Warning: could not start following this Mac's networks: {error}"),
    }
    if !attached.known() {
        log_line!(
            "Warning: macOS has not said which networks this Mac is on; answering every private \
             range until it does"
        );
    }
    let rebind_guard = RebindGuard::with_internal_domains(config.internal_domains())
        .counting_as_inside(config.served_networks())
        .reading_nat64(config.nat64_prefixes())
        .attached_to(attached.clone());
    let gatekeeper = Arc::new(Gatekeeper::new(Parts {
        allowlist: lists.allowlist().clone(),
        blocklist: lists.blocklist().clone(),
        cache,
        conductor,
        journal,
        block_ttl: config.block_ttl(),
        rebind_guard,
        served: ServedNetworks::new(config.served_networks(), attached),
        own_addresses,
    }));
    dns::serve(listener, gatekeeper)
        .await
        .map_err(|error| format!("Service stopped: {error}"))
}

/// Background task: on a stop signal (the SIGTERM launchd sends when stopping the service or
/// shutting down, or Ctrl-C in a terminal), record a "service stopped" event, wait for the
/// journal to reach disk, then exit cleanly.
///
/// What breaks if you change it: without handling these signals the process is killed
/// outright and neither the last batch of records nor the stop event survives. The boot
/// service sets KeepAlive, so launchd still restarts it after a clean exit as configured.
fn spawn_shutdown(journal: Journal) {
    tokio::spawn(async move {
        let Some(reason) = wait_for_stop_signal().await else {
            return;
        };
        journal.event(
            EventKind::Stopped,
            format!("received {reason}"),
            format_args!("Received {reason}; flushing the journal before exiting"),
        );
        let _ = tokio::task::spawn_blocking(move || journal.exit(0)).await;
    });
}

/// Waits for SIGTERM or Ctrl-C and reports which arrived. If the signal handler cannot be
/// installed, prints a warning and returns `None` (the process still terminates the default
/// way).
async fn wait_for_stop_signal() -> Option<&'static str> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(stream) => stream,
        Err(error) => {
            log_line!(
                "Warning: could not install the stop signal handler; the last few records may be \
                 lost on shutdown: {error}"
            );
            return None;
        }
    };
    tokio::select! {
        _ = terminate.recv() => Some("a stop signal"),
        _ = tokio::signal::ctrl_c() => Some("an interrupt (Ctrl-C)"),
    }
}

/// How often to check whether last week has been archived. Archiving is needed once, after
/// a Monday, so an hour of latency is irrelevant.
const ARCHIVE_CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Background task: at startup and hourly thereafter, archive last week's summary (weekly
/// summaries are kept for 12 weeks).
///
/// What breaks if you change it: archiving has to happen inside the detailed journal's
/// 10-day window, so a service stopped for more than 3 days misses that week entirely.
fn spawn_archiver(config: Config, zone: LocalZone) {
    tokio::spawn(async move {
        loop {
            let dir = config.journal_dir().to_path_buf();
            let zone = zone.clone();
            let now = journal::unix_now();
            let result =
                tokio::task::spawn_blocking(move || report::archive::archive_due(&dir, now, &zone))
                    .await;
            match result {
                Ok(Ok(Some(path))) => {
                    log_line!("Archived last week's summary: {}", path.display());
                }
                Ok(Ok(None)) => {}
                Ok(Err(error)) => {
                    log_line!("Warning: could not archive last week's summary: {error}");
                }
                Err(error) => log_line!("Warning: the archiving task was interrupted: {error}"),
            }
            tokio::time::sleep(ARCHIVE_CHECK_INTERVAL).await;
        }
    });
}

/// Background task: load the lists once, then reload the ones whose files changed.
///
/// What breaks if you change it: the first load deliberately does not block startup. When
/// loading fails every query is allowed through, but the reason has to be printed where
/// someone can see it.
fn spawn_reloader(lists: Lists, journal: Journal) {
    tokio::spawn(async move {
        loop {
            let (lists, journal) = (lists.clone(), journal.clone());
            let _ = tokio::task::spawn_blocking(move || {
                lists.refresh(|news| news.record(&journal));
            })
            .await;
            tokio::time::sleep(RELOAD_INTERVAL).await;
        }
    });
}
