---
name: verify
description: How to run Phylode and watch a change at its real surfaces — the DNS socket, the command line, the weekly summary and the install workflow. Use when verifying a change at runtime rather than through tests.
---

# Verifying Phylode at runtime

Phylode is a DNS service, so a change is verified by running it and sending it queries,
not by reading the code or running the test suite.

What to verify is listed in the feature map, [Features.md](Features.md): one file per surface
under `Features/`. A change to what a user sees updates its feature file in the same commit.

## Start a scratch instance

The release binary is built in CI: every Install test run keeps it for three days as the
artifact `phylode-release` (`.github/workflows/install.yml`, which also has a manual trigger).
Download the artifact of the run for the commit under test and unpack it to
`target/release/phylode` rather than compiling on a laptop. Only when no run fits, and on the
owner's Mac only after asking, build it yourself with `cargo build --release`. Then:

```bash
W=$(mktemp -d)
printf '# Number of entries: 1\nads.example.com\n' > "$W/list.txt"
printf 'listen = [::]:15353\nupstream = "tls 1.1.1.1 cloudflare-dns.com"\nblock_ttl_secs = 2\nblocklist = %s/list.txt\nallowlist = %s/allow.txt\nuser_blocklist = %s/block.txt\njournal_dir = %s/journal\n' "$W" "$W" "$W" "$W" > "$W/c.conf"
./target/release/phylode run service --config "$W/c.conf" > "$W/serve.log" 2>&1 &
echo $! > "$W/pid"
```

Ready means answering, not merely started: `dig @::1 -p 15353 example.com +short` returns
an address. Without `allowlist` and `user_blocklist` in the configuration, `allow` and
`block` stop with an error naming the missing key.

## Doctor

Run before driving, and again after anything surprising. All read-only:

- `kill -0 "$(cat "$W/pid")"`: the instance this run started is alive (never find it by name).
- `./target/release/phylode --version` matches `version` in `Cargo.toml`: the build is current.
- `lsof -nP -a -p "$(cat "$W/pid")" -i :15353`: our process holds the port.
- `./target/release/phylode --config "$W/c.conf" status`: reads this run's files, not
  `/usr/local/etc/phylode.conf`.

- Port 53 is bound by launchd in a real install; use a high port. 5353 belongs to mDNSResponder.
- Use the release binary. With the macOS application firewall on, a binary the firewall
  has not allowed gets no incoming traffic except over loopback, and every off-loopback
  test then looks like "no reply". Check `socketfilterfw --listapps`; never change firewall
  settings to get a test through.
- What the service did is in `$W/serve.log` and `$W/journal/events-*.tsv`.

## Drive it

| To see | Do |
|---|---|
| A served device | `dig @::1 -p 15353 example.com` (loopback is always served and never rate-limited), or from the Mac's private address with `dig -b <addr> @<addr>` (served and rate-limited) |
| A source outside the served networks | Query from the Mac's own public IPv6 address with `dig -b <addr> @<addr>`. An `outside-client` event proves the packet arrived |
| Packets `dig` will not send (malformed, response-type) | `printf '<bytes>' \| nc -6 -u -w 2 [-s <addr>] <addr> 15353 \| xxd` |
| TCP connection slots | Hold connections with `sleep 8 \| nc -6 ...`, then count the service's established sockets with `lsof -a -p <pid> -iTCP -sTCP:ESTABLISHED`. Each source may hold three |
| List loading | Replace the list file with `mv` while the service runs; it reloads within seconds. `phylode --config <file> status` and `report` read the same files |
| The daily updater | `./target/release/phylode run lists <scratch dir> "$W/c.conf"` downloads the real lists with the script compiled in; to test its limits, run an edited copy of `deploy/update-blocklists.sh` with `bash` |
| The installer | It changes system settings: never run it locally. Push to a branch, run `install.yml` (manual trigger) and read the run log |

## Always run the control

A missing reply proves nothing until the same path has produced a reply. For an outside
source, restart with `serve_network = <addr>/128` and confirm a query is answered; for raw
packets, send a well-formed query first.

## Gotchas

- In zsh, an unquoted variable holding several arguments is passed as one argument.
- A pipeline's exit status is the last command's, not the script's.
- `nc` keeps running until its input ends even after the service closes the connection;
  judge TCP from the service's side with `lsof`, not from how long `nc` ran.
- `$TMPDIR` points somewhere different inside and outside the command sandbox. Write the
  scratch directory's absolute path into a variable once and reuse it, or processes started
  from one side cannot find files written from the other.

## Clean up before reporting

The Mac running these checks is the owner's own machine, so a verification leaves nothing
behind. Copy the evidence you will quote (`serve.log`, the journal files, command output) out
of the scratch directory first. Then stop the instance by its pid (`kill "$(cat "$W/pid")"`),
never by name, and every other instance you started, remove every worktree
and scratch directory you created, and show that they are gone: `pgrep -fl phylode` finds
no instance, `git worktree list` shows only the main checkout, and the scratch paths no
longer exist. Put that output in the report.

## Model checks

A model checker (TLC) tries every order of steps in a small TLA+ model, which tests cannot.
The `Model check` workflow (`.github/workflows/model.yml`) runs each model, and also runs it
against the broken order it guards, which must fail; never run TLC on the owner's Mac.

| Model | Promise | Covers | Matches the code of |
|---|---|---|---|
| `verification/DnsSwitch.tla` | once `off` finishes, every network service has the DNS it had before `on`, whatever is interrupted | `on`, `switch_service`, `off`, `read_saved_dns`, `write_saved_dns` in `src/install/switch.rs` | `Fix: Keep hand-set DNS servers when phylode on is interrupted` |
| `verification/UpstreamSwitch.tla` | a query is answered while one upstream keeps working; a repaired upstream comes back to the front; an outage of every upstream and its end are written to the journal, once each | `resolve_once`, `order`, `reprobe`, `reprobe_demoted`, `all_demoted`, `any_answers`, `spawn_reprobe` in `src/upstream/mod.rs`; its `on_change` in `src/bin/phylode/service.rs` | `Fix: Record one outage of every upstream as one, not two` |

`UpstreamSwitch.cfg` checks what must never happen and `UpstreamSwitchLiveness.cfg` what must
happen in the end, both with two queries racing the background probe; the second takes a few
minutes. Three of the four broken versions run with one query, which is enough to break
them. An outage shorter than one probe interval (half a second) can end before the background
task looks, and is then not written to the journal; the promise covers outages that last.

When a change touches a covered function, read it against the model: each action names the
call it stands for. Update the model from the code, never to make it pass, and move the last
column to the commit that confirmed it. A counterexample is replayed against the code step
by step; if every step can happen, it is a bug: write the failing test, then fix the code.
