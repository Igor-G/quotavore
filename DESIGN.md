# quotavore — design (v0 draft)

Decisions taken 2026-11-28.

## Decisions

| Topic | Decision |
|---|---|
| Front-end | Menu bar (tray) app with a rich popover + detail window |
| Plan meter source | Status line feed (no credentials). `/api/oauth/usage` = later, opt-in |
| Machines | Every machine runs a tiny **agent**; the main machine also runs the **hub** + UI |
| Networking | No third-party provider. Hub = small HTTPS server on the main machine; LAN → direct → reverse → self-hosted relay |
| Distribution | Open source; single machine works with zero config; one pasted line adds a machine |
| Platforms | Agent: macOS, Linux, Windows (x64 + arm64) from day one. Hub/UI: macOS first, Linux/Windows later from the same code |
| Language | **Rust** core (agent + hub) + **Tauri v2** for the tray UI |
| Auto-apply defaults | Tier 0–1 on, Tier 2 ask once per change, Tier 3 opt-in, "never" list stays manual |
| Token cost of the tool | Zero. Rule-based recommendations only |

## The name (2026-12-07, 0.10)

Until 0.10 this was Tokenhog. Another, unrelated app took that name first (tokenhog.app), so it
became Quotavore: the quota-eater, what the tool finds. Everything that carries the name changed with
it, protocol labels included: there were no other installs to stay compatible with. The one thing
kept from before is `quotavore migrate` (`rename.rs`), which the installer runs where it finds a
Tokenhog install: it removes Tokenhog's login service, moves its data folder (`tokenhog.db` becomes
`quotavore.db`) and the trash in Claude Code's folder, and points the status line and hooks in
Claude Code's settings at the new binary. The installer removes the old app and command line.

## Why the plan meter does not need the Keychain token (for now)

- The status line script receives `rate_limits.five_hour/seven_day.used_percentage` from Claude Code
  itself, which is already logged in. We never touch a credential.
- It only fires while some Claude Code session is open (on any paired machine). Gaps — e.g. only
  claude.ai chat on the phone — show up as a jump in the residual the next time any session reports.
- The token path (read `Claude Code-credentials` from Keychain / `~/.claude/.credentials.json`, call
  undocumented `/api/oauth/usage`) gives an always-live meter + Opus/Sonnet split. Costs: handles your
  account credential, triggers an OS keychain prompt, endpoint can change. Later, opt-in, read-only,
  never leaves the machine. Possibly via a user-created `claude setup-token` instead of Claude Code's
  own credential (untested).

## Components

```
one Rust workspace
├── core      parser (versioned, tolerant), cost model, rule engine, record schema
├── agent     `quotavore agent`      — every machine, headless, ~MBs
│             `quotavore statusline` — the status line command (records meter, prints a line, exits)
├── hub       `quotavore hub`        — main machine: ingest, SQLite, reconciler, actuator, OTLP receiver
└── app       Tauri tray app    — main machine: UI over the hub's local API
```

### Agent (per machine, super light)
- Watches the Claude config dir (`CLAUDE_CONFIG_DIR` or `~/.claude`; `%USERPROFILE%\.claude` on
  Windows) with native file events (FSEvents / inotify / ReadDirectoryChangesW). No polling.
- Parses only appended bytes (per-file offsets). Emits compact records: request usage, turn origin,
  subagent meta, tool-result sizes, limit-hit events, live session registry. **No prompt or code text.**
- `quotavore statusline`: reads stdin JSON → appends a meter sample to the local spool → prints a status
  line → exits. Target < 10 ms, no network on this path. Chains to a pre-existing status line command.
- Optional `http` hooks to `127.0.0.1` (no process spawn, `async: true`, fail open) — only for nudges.
- Spool: local append-only log; ships batches to the hub; **store-and-forward** (the hub is a laptop
  that sleeps). Records are idempotent (`requestId`+`message.id`), so retries never double count.
- First run backfills history.

### Install on any machine
```
macOS/Linux : curl -fsSL <url>/install.sh | sh        (later: Homebrew, .deb/.rpm)
Windows     : irm <url>/install.ps1 | iex             (later: winget / scoop)
then        : quotavore agent pair <CODE>                  (code shown in the app: "Add machine")
              quotavore agent install                      (service + status line entry, with backup)
undo        : quotavore agent uninstall                    (removes service, restores settings)
```
- Service: launchd LaunchAgent (macOS) · systemd `--user` unit + `loginctl enable-linger` for headless
  boxes (Linux) · Task Scheduler at logon (Windows).
- Pairing exchanges hub address + per-machine key and pins the hub certificate.

### Transport — no third-party provider, ever
The hub is a small HTTPS server inside `quotavore hub` on the main machine. Agents try, in order:

1. **LAN** — hub announced over mDNS; agents find it automatically. Covers most home/office setups.
2. **Direct address** — any reachable `host:port` of the hub (static IP, router port-forward, VPN the
   user already runs). Optional automatic port mapping via UPnP-IGD / NAT-PMP / PCP, **off by default**
   (opening an internet port on a laptop must be a conscious choice).
3. **Reverse (pull)** — when the *agent* is the reachable side (a server with a public IP, like a
   cloud VM), the hub connects to the agent instead. Same protocol, same auth.
4. **Tunnel** — *(removed in 0.5: the relay covers other networks; see below)* built-in **SSH** (`ssh -R` / `-L`) to any box the user can already SSH into (often the
   remote machine itself); SSH is on every OS and needs no provider. Tunnel tools the user already has
   installed (cloudflared, ngrok, bore, …) are detected and *offered*, never required.
5. **Self-hosted relay** — `quotavore relay`, the same binary, runnable on any box the user owns. For when
   nothing above works (laptop behind CGNAT / hotel Wi-Fi). Batches are end-to-end encrypted to the
   hub's key, so the relay is untrusted and sees only ciphertext.

**Connectivity doctor** (`quotavore doctor net`, and the app's "Add machine" flow): probes LAN discovery,
direct reachability, reverse reachability, SSH access and installed tunnel tools on both sides, then
recommends the first option that works and explains why the others don't.

Always: store-and-forward on the agent (hub sleeps), idempotent records, per-machine keys from pairing,
pinned hub certificate. Agentless OTel mode remains for CI / cloud containers.

Honest limit: a laptop behind NAT is not reachable from the internet without either a port mapping,
a reverse connection, or a relay somewhere. There is no fourth option that avoids all three.

### Hub (main machine)
- Ingest API (agents + OTLP), SQLite (WAL), reconciler ($ ↔ %, residual), rule engine, actuator
  (tiered, snapshot + revert), local API for the UI, notifications.

### UI (menu bar)
- Tray icon: 5h usage ring (+ colour as it nears the limit).
- Popover: 5h and weekly gauges with reset countdowns · "burning now" (live sessions: machine,
  project, $/h, context, busy/idle) · top sessions this week · "claude.ai chat & untracked" residual.
- Detail window: session timeline · cost breakdown · agents (type, task, cost) · MCP / skills ·
  who started each turn · recommendations with **Apply / Undo** · Machines (paired, last seen, add) ·
  Settings (tiers, notifications).
- Notifications: nearing 5h limit · idle session holding a large context · peer/task-notification
  storms · runaway subagents · limit hit.

## Open-source, install-and-go

Principle: **one machine = install and it works, zero config.** Multi-machine is an add-on.

- **First run (single machine):** install the app → it starts the local agent + hub → asks once to add
  the status line to `~/.claude/settings.json` (shows the diff, keeps a backup) → backfills history →
  dashboard is populated within seconds. No account, no network, no pairing.
- **Add a machine:** "Add machine" in the app shows **one line** to paste on the other machine, with the
  pairing code embedded, e.g.
  `curl -fsSL <release-url>/install.sh | sh -s -- --pair "quotavore://192.168.1.20:7878#K7Q-4MX"`
  (PowerShell equivalent on Windows). It installs, pairs, registers the service, done.
- **Channels:** GitHub Releases (single binaries + checksums) · Homebrew (formula for the CLI, cask for
  the app) · winget + Scoop · `.deb` / `.rpm` / AUR · `cargo install` for developers.
- **Signing:** macOS app signed + notarized, Windows binaries code-signed — otherwise Gatekeeper and
  SmartScreen warnings break "just install it". This needs an Apple Developer ID and a Windows signing
  certificate (yearly cost for the maintainer).
- **Safe defaults for strangers' machines:** local-only until the user enables "accept other machines";
  no prompt or code text ever leaves a machine; the project itself collects **no telemetry**; never
  calls undocumented endpoints by default.
- **Robust across thousands of setups — documented interfaces first:**
  - Live feed via **OpenTelemetry** (documented): the agent sets Claude Code's OTel env in
    `settings.json` to export to the agent's own `127.0.0.1` OTLP endpoint. If the user already exports
    OTel somewhere, the agent forwards a copy there (tee), so nothing they have breaks.
  - Plan meter via the **status line** (documented).
  - **Transcripts** (internal format) only for backfill and the extras OTel lacks (turn origin,
    subagent meta). Tolerant, version-gated parser + per-version fixtures in CI, so a format change
    degrades detail instead of breaking tracking.
- **Licence:** MIT OR Apache-2.0. Name and branding must not imply it is an Anthropic product.

## Performance budget (targets, to be measured)
- Agent idle: ~0% CPU, < 10 MB RSS. Event-driven only.
- Status line command: < 10 ms per run (it runs on every assistant message).
- Hooks: in-process HTTP to localhost, async, fail open. Never blocks a turn.
- UI: webview alive only while the popover/window is open.

## Why Rust + Tauri
- Single static binaries for mac/linux/windows × x64/arm64; no runtime on remote machines.
- Lowest memory and fastest cold start (matters for the status line command).
- Tauri uses the OS webview (not bundled Chromium) → small app, cross-platform tray from one codebase,
  so the hub/UI can move to Linux/Windows later without a rewrite.
- Rejected: Swift (macOS-only), Electron (heavy), Python/Node (runtime on every box, slower startup),
  Go+Wails (viable, slightly heavier; fallback if iteration speed matters more).

## Findings from M1 (agent + status line)

- **Status line meter is per-session and can be stale.** Each session reports the limits from its own
  last API response; idle sessions report lower values than active ones for the same window, and
  drop a window entirely once its reset passes. Rule: **true reading = MAX(pct) over samples with the
  same `resets_at`.** Values are integers.
- **Except when the plan's limits change inside a window.** Going from Max to Ultra mid-week, the busy
  session's next response said week 0% (it had said 94% two minutes before) under the same `resets_at`,
  and had no `five_hour` window at all: usage starts again on the new plan, and Ultra has no 5-hour
  limit. MAX alone kept showing 94% (and 99% of a 5-hour window that no longer existed) for days. A
  session can't show less than it did unless that happens, and an idle session repeats the same numbers,
  so the rule is: a reading at least 5 points below where the window stood 10 minutes before, from a
  session whose cost or limits moved since it last showed (it just got a response), is a **limit
  change**. Ten minutes is the longest a response takes, and a response carries the numbers from when
  its request went out: on a busy 5-hour window a slow one trails the others by several points, which
  isn't a change, and for ten minutes after a change an answer near the old number is ignored. The
  window counts again from that reading, and from then on only such fresh readings count in it (an idle
  session would bring the old number back). A fresh response with `seven_day` and no `five_hour` means
  the plan has no 5-hour limit. A session's first reading isn't fresh: after a plugin update, sessions
  idle for days start showing up with numbers from then. Over the 9,484 readings of the week it happened
  in, fresh readings were never more than a point behind the window, and the rule finds exactly the one
  change. The status line keeps each session's last numbers in `meter.current.json`; the agent runs the
  stored readings through the same rules (`limits.rs`) and keeps the changes in `limit_changes` (the
  status line's file takes from them a change it doesn't know, such as one from before this version). A
  window then counts from its latest change: its reading, its spend and pace, "who used it", and the
  price of a point, learned only from windows that opened after the change.
- **Offers** (`offers.rs`): "2x usage until ...", "a limit reset to use by ...". Claude Code keeps the notices it
  shows for these in `.claude.json`, with dates; the agent reads them when the file changed, at most every 10
  minutes. Their names are internal and change, so a notice counts by its words and dates, and anything else is
  skipped: a reworded offer is missed, not misread. Days without a year or time end at 11:59 pm in California.
  `claude -p /usage` and the `get_usage` control request also work without tokens or credentials, but neither
  says whether a reset is unused, and each starts a Claude Code process, so they aren't used. A reset stops
  showing when the weekly meter falls to 3% or less inside its window, or when the user says it's used. During
  a "2x" the same spend moves the meter less, so offers are kept after they end and spend inside one counts
  divided by its factor when the price of a point is learned and used (`counted_cost`). The offer says "up to",
  so the factor is the most it can be.
  Notifications (`offers::due`, from the guard's minute, config `guard.offers`, off with `limit_alerts`): an offer
  is new; a reset is worth using (weekly limit at 80%, more than a day to its own reset); a reset's last day; its
  last call, 3 hours before the end or at 20:00 the evening before; extra usage has 2 days left (a quarter of a
  short offer). Each once (`offers_told`, not guard.json, which forgets after 40), one a minute, only the latest that
  applies, and none from 22:00 to 8:00 unless the offer would be over by 9:00.
- **Calibration is a lower bound.** Tracked spend ÷ meter % under-estimates what 1% is worth, because
  untracked use (other machines, claude.ai chat) also moves the meter. Per-session "points" are therefore an
  upper bound until other machines are tracked.
- Measured cost: binary 2.9 MB · status line p50 5.7 ms / p95 8.4 ms · cold backfill of ~3 GB of
  transcripts in ~5 s at 38 MB peak · steady state 0.0% CPU, ~3.9 MB RSS · catch-up sweep 0.01 s.
- Totals cross-checked against an independent script over the same 7 days: cost and request counts
  agree within 0.2% (the difference is the window moving between runs).

## M2: login service + hub (built)

- `quotavore agent install|uninstall|status|restart` — launchd LaunchAgent (`ProcessType=Background`,
  `Nice 10`, low-priority IO, restart on crash only) · systemd `--user` unit · Task Scheduler at logon.
  Service files are pure functions, unit-tested on every OS; Linux/Windows install paths are compiled
  but not yet run on real machines (needs CI runners).
- Single instance per machine via an OS file lock; a second agent exits 0 so launchd/systemd don't respawn it.
- `quotavore hub enable [--port 47800] [--bind ADDR]`, `quotavore hub pair [--name] [--host] [--ttl]`,
  `quotavore hub machines`, `quotavore hub rename <name> <new-name>`, `quotavore join '<line>'`.
- **Wire protocol `quotavore-v1`: no TLS.** TLS needs certificates bound to an address, and a laptop's IP
  changes with every network, so pinned certs would keep breaking. Instead (magic-wormhole model):
  one-time 128-bit secret in the pasted join line → derived pairing key → sealed hello → hub returns a
  sealed per-machine 256-bit key → every batch sealed with XChaCha20-Poly1305 (random nonce, AAD binds
  purpose + machine, timestamp rejects stale captures; a batch replayed within that window is
  refused by its nonce, so it can't use up the machine's daily allowance either).
  Pure Rust, no C, so it cross-compiles everywhere. Only `/v1/health` is unauthenticated.
- **Join lines have forward secrecy** (from 0.6). A join line can linger (shell history, a chat).
  The joiner's hello also carries a one-time X25519 key; the hub answers with its own and seals the
  machine key with a key from both the exchange and the line's secret. A copy of the line found
  later can't open a recording of the pairing. Older joiners and hubs fall back to the line alone.
- **The hub's server limits.** Head within 10 s however slowly it trickles in; 32 connections, 4
  per address (IPv6 by its /64); a direct batch up to 16 MiB (machines keep theirs to 8 MiB);
  48 MiB of bodies held at once in all, and 16 MiB from one address, so one address can't hold
  up ingest, pings and pairing for the others; a body slower than 32 KiB/s after its first 5 s
  is cut off; 2 GiB a day per machine, direct and relayed together. A short code allows 3 wrong
  tries per address, checked at both steps, and 4 open exchanges per address; an exchange's
  second step must come within 60 s of its first. A machine's authenticated ping carries a nonce
  the hub echoes. A direct batch replayed within its freshness window is refused by (machine,
  nonce); the hub remembers the last 100,000 and forgets the oldest first. Another machine's
  meter reading can raise the current window but not replace the window the hub read itself in
  the last 30 minutes: it never changes when the hub last read that window, and a reading from
  the future or older than the window's length is dropped.
- **A bad row doesn't hold up a batch.** A row that breaks a constraint (a missing key) is
  skipped. Anything else that fails an import fails the whole batch, and the hub's marks don't
  move past it.
- Store-and-forward without a spool: the agent's SQLite is the buffer; per-table rowid watermarks only
  advance after the hub's sealed ack. Retries never double count (meter has a unique index).
- Hub import validates column names against its schema and overwrites `machine` with the authenticated
  name (no SQL injection, no impersonation). Remote meter readings lift the hub's shared meter.
- **Short codes** (`code.rs`): `K7QM-4TZP`, 8 Crockford base32 characters (40 bits), typed instead
  of pasted. The joiner broadcasts `quotavore-v1 find` (UDP, port 47800, plus each interface's
  broadcast address and loopback); a hub answers with its port and name only while a code is open.
  Then SPAKE2 (`/v1/pake`, the hub keeps the derived key for 60 s), and the usual sealed hello on
  `/v1/pair` with the session in `X-Quotavore-Pake`. A hello that doesn't open is a wrong guess: 3
  from one address lock that address out, 10 in all cancel the code. One open code per hub, so the hub knows which password to use. Nothing in the
  broadcast or the exchange lets a listener test guesses offline; a fake hub that answers the
  broadcast gets one guess per joiner attempt and never sees usage, because the joiner saves a hub
  only after the hub's reply opens with the agreed key. It saves the address it reached only if
  that sealed reply lists it; otherwise the first address the reply lists (anything on the
  network can answer the broadcast and pass the exchange on to the real hub). Using a code
  expires the join line `hub pair` showed with it, and using that join line expires the code.
  Strangers can spend a code's 10 wrong guesses in all, or fill the 32 open exchanges, and so
  cancel or stall pairing for a while. We accept that: it costs them nothing they can use, and a
  new code takes a second.
- **No unsealed source can set where a machine sends usage.** Hub addresses are saved from the
  sealed pairing reply and updated only from sealed acknowledgements, and `wire::clean_urls` keeps
  only plain `http(s)://host[:port]` values (no credentials, paths or other schemes, at most 8).
  The plugin's skills use only codes the user typed into the conversation, and install only from
  the official release address.
- **Transcripts from containers** (`paths::transcript_roots`): besides `~/.claude/projects`, the agent
  reads ClaudeBox slots (`~/.claudebox/projects/*/*/.claude/projects`), every folder under
  `~/.quotavore/containers` (a container mounts one over its `~/.claude/projects`, so only transcripts
  reach the host and its login stays inside), and `claude_dirs` from config.json. Requests are keyed
  by (requestId, message.id), so a session found in two places counts once. These folders are
  writable by the container, so the agent never reads a transcript through a symlink. Docker volumes
  aren't read directly: on macOS they live inside Docker's VM.
- **The plugin asks, never installs.** Where Quotavore is missing, each interactive session asks
  "Install Quotavore?" (the module's `session.start`, through `$.ui.ask`, 1.5 s after start so the
  first prompt never waits on it): yes submits "Install Quotavore on this machine." and the install
  skill asks again before it changes anything; "don't ask again" leaves a `never` file in the plugin's
  data folder. (Until 0.10.9 it was one line at most once a day, easy to scroll past.) Whether to ask is
  `plugin/scripts/suggest-install.sh --ask`, so one script holds the rules: never in Cowork or cloud
  sessions (`CLAUDE_CODE_ENTRYPOINT` local-agent/cowork/remote, or `CLAUDE_CODE_REMOTE`), never after
  "don't ask again". The same script as the SessionStart command hook prints the one-line suggestion
  for a Claude Code that doesn't run modules; it stays quiet when the module asked within the last
  week (an `asks` file the `--ask` run touches). When it says nothing it adds nothing to the
  conversation. The plugin reaches new machines through
  claude.ai account sync or an organisation's settings, not through Quotavore itself.
- Verified by a 30-check two-machine simulation (`tests/e2e.sh`): pairing, one-time codes,
  owner-only config, wire capture shows no plaintext, dedup, subagent meta, limit hits, -p surface,
  forged/unknown/missing-header requests rejected, hub-down store-and-forward, single instance.
- Known gap: rows updated *after* they were shipped (e.g. a later streaming row adding a tool name)
  are not re-shipped; token counts are final on the first row in all observed versions.

## Open items
- Hub reachability while laptop sleeps (store-and-forward covers it; relay if not enough).
- `used_percentage` resolution and per-model weighting — measure once the status line feed is live.
- Linux tray icons depend on AppIndicator support in the desktop environment.
- Background sessions (`claude --bg` / `claude agents`) are Claude Code processes → covered by transcripts; verify.

## M3: recommendations (built)

`quotavore advise` → numbered findings: evidence, weekly $ impact, estimated saving in $ and
weekly points (≤, since $/point is a lower bound), and a fix. `quotavore apply <n|id>` [--dry-run],
`quotavore undo [id]` [--force], `quotavore applied`, `quotavore auto on|off`.

Data added for it (schema v3, re-read once): `tool_calls` (tool + a short target: file path, shell
program name, host, subagent type; never arguments), `tool_outputs` (text bytes + image count per call),
`turns` (origin, scheduled task, compaction boundaries), `requests.turn_id`. All insert-only → shipped
to the hub like everything else.

**Carry cost model.** Each conversation (session + agent) is replayed: an output joins the context, pays
one cache write and a cache read per later request, and leaves at a compaction or when the request's
real context is too small to still hold it (oldest first, as Claude Code clears old tool results). So the
estimate can never exceed what was actually sent.

Rules: big-context (`CLAUDE_AUTOCOMPACT_PCT_OVERRIDE`), subagent-model (`CLAUDE_CODE_SUBAGENT_MODEL`;
skips forks, notes Explore/Plan aren't covered), carry by group (images, bash → `BASH_MAX_OUTPUT_LENGTH`
only if a cap saves ≥$10/wk, read, web, per MCP server → `MAX_MCP_OUTPUT_TOKENS`), rereads, turns you
didn't type (peer / task_notification / scheduled), $15+ turns, cold-cache rewrites, MCP spend per
session-root project (`permissions.deny` in that project's `.claude/settings.local.json`).

Apply safety: backup of the touched file; journal (`actions.json`) with before/after per JSON path; undo
restores only if the value is still ours (Append removes only our entry; empty objects we created are
pruned); verification = the same slice's share of spend before vs after (activity-independent).

Tiers: **auto** (reversible, behaviour-neutral; applied hourly by the agent when `auto on`), **review**
(trade-off; only by `apply`), **advice** (habit). No v1 rule is auto-tier: every verified knob changes
behaviour (model, compaction, truncation, permissions). Auto-tier candidates need before/after data first.

## M4: menu bar app (built)

`crates/quotavore-app`, Tauri 2, plain HTML/JS/CSS in `ui/` (no npm, no build step).
It's excluded from `default-members`, so `cargo build` and `cargo install --path crates/quotavore`
never need a webview toolkit.

- **Shared code.** The app links `quotavore-core` and reads the same SQLite database the agent
  writes (WAL allows concurrent readers). Apply and undo moved to `quotavore_core::actions`, so
  the app's buttons and `quotavore apply`/`undo` run identical code: the same backup, journal,
  "already in place" check and "changed since?" refusal. `quotavore_core::dash` builds the JSON
  the popover renders; `quotavore dash [--recs]` prints the same JSON for debugging.
- **Tray.**
  - The icon is drawn at runtime: the bitten token, its bite growing with the 5-hour window.
    On macOS it's a template image.
  - The title reads `5h% · week%`. The tooltip gives both reset times. It refreshes every 15 s.
- **Popover.**
  - A frameless window with native popover vibrancy on macOS. It's placed under the tray icon,
    or above it when the taskbar is at the bottom, and hides when it loses focus.
  - **Only alive while it's used** (0.10.5). The window isn't built at launch. Hidden for 10 minutes (45 s until 0.10.17)
    (`KEEP_HIDDEN`), it's destroyed, which ends its web content process, most of the app's
    memory; opening it again builds a fresh one, shown when its page has loaded
    (`on_page_load`). A ticket bumped on each show and hide stops a pending close if it was
    opened again. The app ignores the exit request that closing its last window makes
    (`RunEvent::ExitRequested` with no code); Quit still ends it. Measured on macOS: about
    100 MB open, about 55 MB closed (the app plus WebKit's GPU and network processes, which
    stay).
  - Two meters with **pace**: tracked spend in the last 30 min (5h) or 24 h (week), as a share
    of the window's tracked spend, scaled to meter points and extrapolated to the reset. Both
    sides are tracked spend, so the untracked-use bias cancels out. It warns "hits the limit ~HH:MM"
    when that comes before the reset, and needs at least 15 min of window first.
  - Tabs (renamed in the 2026-12-03 redesign, below):
    - **Now**: sessions working now (registry status plus traffic in the last 15 min, so
      other machines show too) with $/h burn; idle open sessions are collapsed.
    - **Usage** (was Who used it): each session's share of the current 5h or week window, as a
      stacked bar by turn origin, with a copyable `claude --resume <id>`.
    - **Savings** (was Fixes): recommendations with a two-step Apply (preview of the exact
      setting, then confirm), Undo, and applied history with measured outcome.
    - Settings (the gear): the warning and auto-apply switches, **Machines** (paired machines and
      pairing, was a tab), and Advanced (every `quotavore config` key).
  - Banners appear when the agent isn't running (detected by whether `agent.lock` is held) or
    the status line isn't set up.
- **Bundle.** `cargo tauri build --bundles app` (in `crates/quotavore-app`) makes `Quotavore.app`, 6.6 MB. Bundle id `dev.quotavore.menubar`.
- **Single instance.** `app.lock` ensures one instance. On macOS there's no Dock icon (Accessory
  activation policy).
- **Not yet.** Launch at login, one-click pairing, bundling the CLI inside the app (M6).

## M5: connectivity doctor and pairing (built)

`quotavore_core::{net, doctor, remote}`. The CLI and the app share all of it.

- **Addresses.** Every IPv4 address on this machine, classified as same network (RFC 1918),
  VPN/overlay (tun/utun/wg/zt/ppp/ipsec interfaces, 100.64/10) or public. The default-route
  address comes first. There's no provider-specific detection: any address that reaches the hub
  works.
- **Probe.** A raw HTTP/1.0 `GET /v1/health`, so core keeps no HTTP stack. Each failure is
  classified with what to do about it: name doesn't resolve, connection refused (hub off or
  agent down), timeout (firewall, different network or asleep), no route, something else on the
  port, protocol mismatch. A sealed `POST /v1/ping` proves the machine's key is still accepted
  without sending any data.
- **Doctor** (`quotavore doctor [--json]`, and the app's Machines tab), by role:
  - *hub*:
    - agent running (via the `agent.lock` probe)
    - hub answers locally
    - bind scope
    - the macOS application firewall state for the agent's exact binary (recorded in `agent.exe`)
      and how to allow it
    - addresses to give other machines
    - each paired machine's last report
    - tunnel states
  - *member*: reachability with a reason, key accepted, rows still waiting to ship. When the hub
    URL is loopback, a failure is read as "the tunnel is down, data is buffered".
  - *standalone*: the next step.
  - For other networks it lists the tunnel tools found on PATH: ssh, plus bore and ngrok as
    optional TCP relays, which see only sealed bytes.
- **Pairing over SSH** *(removed in 0.5 with the tunnel supervisor below: the relay pairs and sends
  across networks with nothing to keep running or reachable. A 0.5 agent stops a 0.4 tunnel it
  finds and deletes its files.)* (`quotavore hub pair --ssh user@host`, or "Other network (SSH)" in the app).
  The main machine is usually the one behind NAT, and it can SSH out. So:
  1. Check SSH key login with `BatchMode=yes` (never prompt) and `StrictHostKeyChecking=accept-new`.
     ssh errors are turned into a fix, e.g. `ssh-copy-id`.
  2. Find the remote's OS/arch and its quotavore binary.
  3. Turn on the hub if needed, bound to 127.0.0.1, which is all a tunnel needs.
  4. Record the tunnel in config.json and restart the agent.
  5. Mint a join code for `127.0.0.1:<port>`, then run
     `quotavore join … --install-agent` over SSH, retrying while the tunnel comes up.

  If quotavore isn't installed there, it returns the join line to run after installing.
- **Tunnel supervisor** (in the agent):
  - It runs `ssh -N -R 127.0.0.1:P:127.0.0.1:P` with keepalives and `ExitOnForwardFailure`.
    "Up" means still alive after 5 s. Restarts back off from 5 s to 300 s.
  - stderr is explained the same way. States are written to `tunnels-status.json`.
  - Child pids go in `tunnels.pids`. A restarted agent reaps orphans whose command line is still
    one of our tunnels (so a recycled pid is never touched).
  - `quotavore tunnel list|remove`.
- **App.**
  - An "Accept other machines" switch (binds 0.0.0.0).
  - Add-a-machine:
    - *Same network / VPN*: pick an address or enter a relay host:port. It mints a join code and
      shows "✓ paired" when the machine appears.
    - *Other network (SSH)*: user@host → Connect & pair, with live progress lines streamed as
      `pair-log` events.
  - A tunnel list with Remove, and the doctor's checks with copyable fixes.
- **Tests.**
  - Unit: address classification, host:port parsing, probe failure classes, tunnel command
    line, ssh error explanations.
  - e2e (53 checks at M5; 55 with session details):
    - doctor on member and hub, a revoked key, hub down
    - the tunnel supervisor with a fake ssh (healthy tunnel up; broken tunnel down with the
      ssh-copy-id fix; orphan from a `kill -9` reaped)
    - the whole `hub pair --ssh` flow, with a fake ssh running the other side in its own sandbox

## Session details and use from outside Claude Code (built)

- **Session details.** `session_meta(session_id, kind, value, machine)` is insert-only and
  shipped to the hub. The latest value of each kind wins (by rowid).
  - Kinds: `title` (/rename), `ai_title` (Claude Code's generated title), `prompt` (the
    `last-prompt` row, already shortened by Claude Code) and `branch` (from `gitBranch`).
  - `"collect_prompts": false` in config.json keeps prompt text out.
  - `dash::Info` adds the start time, the number of typed prompts, the main thread's last
    tool calls, the subagents active in the last 5 min, and `context`: the last prompt of
    at least 25 characters when the latest one is a nudge like "go".
  - Label order: /rename title, then the registry name, then the generated title, then
    the folder.
  - Migration v4 re-reads every transcript once (~10 s per GB).
  - New indexes on `(session_id, ts)` keep the snapshot at about 0.15 s.
- **Use from outside Claude Code** (claude.ai chat, desktop/mobile apps, unpaired machines).
  - `calib::rate` learns $ per 5h point as the median of tracked $ ÷ max % over the last
    3 weeks' 5h windows that reached at least 5% (needs at least 3 windows). Windows with
    outside use fall below the true value, so the median holds as long as most windows
    are mostly Claude Code.
  - A week point = the 5h price × (Σ Δ5h ÷ Σ Δweek) within the same windows. Both meters
    see all use, so that ratio has no tracking bias.
  - Per window: per = max(learned, this window's lower bound); untracked = pct − tracked ÷ per.
  - Session points now use `per`, so they no longer absorb outside use. The rest is shown
    as an "Outside Claude Code" row when it is at least 1 point.

## Public tunnel, session types, status-line tips (built; the public tunnel removed in 0.5)

*`hub expose` is gone in 0.5. A hub on the internet answered anyone who found its address, and a
quick tunnel's address changed under the machines that used it. The relay replaced it: nothing on
the main machine is reachable from outside. The LAN address following described here stays, and
a machine now switches only to an address that proves it holds that machine's key.*

- **`quotavore hub expose ngrok|bore|cloudflared|https://own.address`** (`core::expose`,
  CLI `tunnel::ExposeSup`) puts the hub on the internet.
  - The agent supervises the tool: backoff restarts, it reads the public address from
    the tool's output, and it reaps an orphaned tool after a crash (matched by command
    line + hub port; ngrok allows one tunnel per free account).
  - The tool writes its log in append mode, and the agent empties it past 1 MB.
  - The hub itself stays on 127.0.0.1.
  - Address stability: ngrok gives one fixed free domain. bore's port is pinned after
    the first start. A cloudflared quick tunnel gets a new address on every restart.
  - Join lines: `quotavores://host/CODE` = https.
  - Members talk HTTP(S) via ureq + rustls in core (`net::request_url`, `probe_url`).
- **The hub on the internet:** a POST is admitted only for a known machine id or a live
  pairing id, checked BEFORE the body is read. Pairing bodies are capped at 64 KB.
- **Address following:** every ack (and the pair reply) carries `urls`, which is
  `expose::advertised`: the public address, plus LAN addresses when bound beyond
  loopback. Members keep them as `hub.urls`. When the address in use fails, they probe
  the others and switch to the first that answers.
- **Session kind** (`Info.kind`): terminal | ide | desktop | cloud | headless (`sdk-*`
  entrypoint or first turn `sdk`) | scheduled (first turn) | background (registry kind
  not interactive). Shown as a badge; sessions that run on their own get the inverted badge.
- **Tips** (`core::tips`) are ranked by the $ at stake and fed by:
  - the status line JSON (context size, `prompt_cache.warm`), or, in the app, the last
    request with its cache TTL;
  - a few indexed queries on that session: the running prompt's cost, Opus subagents
    today, turns you didn't type, MCP results;
  - unapplied recommendations from advice.json, so a tip can end in `quotavore apply <id>`.
  - Status line: a second row fitted to `COLUMNS` (the action is dropped first when it
    doesn't fit), via a read-only DB open; it takes 10–60 ms. `"statusline_tips": false`
    turns it off.
  - App: the expanded session lists all tips, and a tip worth ≥ $5 shows in the row.
- e2e: 71 checks (section 13: fake bore and ngrok, `pair --public`, join, address
  following, orphan reap, a missing authtoken explained, strangers refused before the
  body is read).

## Recommendation fixes and what we took from CodeBurn and /usage (built, 2026-12-01)

- **Shell cap** writes `bashOutputMaxChars: 15000` (v2.1.261+), not `BASH_MAX_OUTPUT_LENGTH` (that only limits read-back).
  Saving counts successful outputs above 15K that would become a 2,000-char preview + path, minus 30% for follow-up greps.
- **Compaction** writes `autoCompactWindow: 300000` (clamped on 200K models, so no thrashing), not
  `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE=30` (a percentage that also hits subagents and fires at ~60K on 200K models).
  "Already handled" checks the top-level key, every `modelSettings.<model>.autoCompactWindow`, and both env vars.
- **Settings scopes and versions**: rules read managed-settings.json as well as the user file, plus the process env,
  and `claude --version` (PATH, then ~/.local/bin, ~/.claude/local, Homebrew). Unknown or too-old version = advice only.
- **Measured vs estimated** on every saving (`basis`): measured = the same requests repriced (exact); estimated = a model.
- **Cache TTL rule** (CodeBurn's one-hour-cache idea, both directions): reprices main and subagent conversations under
  1h vs 5m. They differ only after 5–60 min pauses; proposes `promptCacheTtl` / `subagentPromptCacheTtl` when the other
  TTL saves ≥ $5/week.
- **Effort rule** (from /usage): `modelSettings.<model>.effortLevel` pinned above the model default; slice = output cost.
- **Verdicts** (CodeBurn `act report`): worked ≥ 70% of the estimate, partial, no effect (+ undo hint); "early" under 3 days.
- Not taken: grades that count findings instead of dollars, flat per-unit savings, User-Agent spoofing, summing
  overlapping findings. Still to take: MCP tool coverage from `deferred_tools_delta`, unused skills/agents, alwaysLoad
  and tool-search regressions, long-context and fast-mode premiums by repricing, evidence-based model defaults.

## Past windows in "Who used it" (built, 2026-12-01)

The list was scoped to the current plan window only, so a reset (5h, or the weekly one)
emptied it although every request was still in the database. Now `calib::history` lists
windows that already reset: 5h windows from meter readings (they open on the first
message after a reset, so they can't be inferred), and weeks from the fixed weekly
schedule back to the first tracked request. The app steps through them with ‹ ›, and an
empty current window links to the one before. Weeks with no meter reading show share of
spend, not points: today's price of a point doesn't hold for them (one priced out at 127%).
CLI: `quotavore dash --window week --back 1`.

## App polish pass (built, 2026-12-01)

- Pace: no projection until a fifth of the window has passed, and it averages the last
  30 minutes with the window's own rate. "Hits the limit" still fires at once on a burst,
  from 10% up.
- Findings: savings first (by saving), then "worth knowing" (by spend involved), then
  smaller ones folded away; each card says "Saves ≈$X/wk of $Y/wk it touches". Evidence
  names sessions as the app does ("Fernway (~/code/notes-app)") with local times.
  "<server> results stay in context" folds into "<server> in <project>". Compaction finding
  counts the part above 300k, the same line the fix compacts at.
- Now tab: one compact meter card; sessions idle over a day are grouped without tips;
  spend is by plan window (this 5h, this week, last week → opens that week in Who used it);
  session tips that have a fix link to its card.
- Hub: configured 0.0.0.0 listens on 127.0.0.1 until a machine is paired or a join code is
  out (`net::hub_listen`); the agent re-checks every 3 s and rebinds. Explicit
  `--bind 127.0.0.1` is kept.

## Brand: the bitten token (built 2026-12-01, redrawn 2026-12-08)

The mark is a token, a superellipse of power 4, with a bite out of its top-left corner. The
bite is the 5-hour meter in the menu bar: a nibble when the window is fresh, the whole corner
when it is used up, always with three teeth (each side tooth sits where the bite crosses the
token's edge, so neither disappears at low fill; a test checks it). One geometry
(`quotavore_core::brand`) draws the tray icon at runtime, and
`cargo run -p quotavore-app --example icons` regenerates the app icons, the popover's header
mark and `brand/*.svg`.

- **Why a token.** The Tokenhog mark was a coin stamped with a pig's snout; the snout meant
  nothing once the name changed. A square token says "tokens" rather than money, and doesn't
  read as a cookie, a coin or Apple's logo. No logo we found fills up with use, and that is
  the strongest claim to originality the mark has.
- **Top-left only.** A right-side bite on a round shape is Apple's (EUIPO, May 2026: Apple won
  against a right-bitten round fruit in tech goods despite "very low" similarity).
- **One flat shape.** No rim, no inner detail, no tilt: the same mark from 16 px up.
- **App icon.** A dark squircle with the token in lit teal and a faint light edge, so it
  keeps an outline on a dark Dock. Not the bitten shape as the whole icon: since macOS 26 the
  system puts any non-squircle icon on a grey tile.
- **Colour.** Teal (#0E8F87 on light, #3CCFC3 lit on dark) is the brand only. It replaced
  pink, which another Claude tracker's mascot uses (with gold), and orange sits too close to
  Anthropic's. The UI's action colour stays blue and the only red means "over the limit".
- **Still to do:** a formal trademark search (classes 9 and 42) and an image search on
  WIPO's Global Brand Database before registering anything.

## Plan-% priced per kind of work (built, 2026-12-01)

The plan meter doesn't charge every list-price dollar alike (claude -p reportedly ~1.8x per
token, anthropics/claude-code#97074), so `calib::rate` now learns a price per kind of work:
model family × interactive or headless (entrypoint `sdk*`). Each past 5h window's meter
readings are cut into stretches of 5+ points (the meter reads whole points, so shorter is
noise); a stretch where one kind is 80%+ of the spend gives that kind a $/pt. Three such
stretches make a learned price: their median, pulled toward the shared price by two
stretches' worth. Others keep the shared price and say so. Windows and sessions are then
priced kind by kind (`Rate::points`), so a headless-heavy session shows its real weight,
and "outside Claude Code" is what the per-kind pricing can't explain. The guard that a
window's price can't be cheaper than its own spend proves now allows for the meter's
whole-point rounding (tracked / (pct + 1)). `quotavore calibration` prints the table; the
app shows it under "How points are priced".

## Limit guard (built, 2026-12-02)

Claude Code documents no pre-limit warning (only "You've hit your session limit") and no
plan-usage API beyond the status line's `rate_limits` (Pro/Max/Ultra, plus `spend_limit`
behind a gateway). So `guard::assess` turns the meters into at most one alert: Near (≥90%),
Soon (runs out within 45 min for 5h / 12 h for the week at the recent pace, from 25%), Pace
(runs out before the reset, from 40% / 60%). It names up to two sessions with ≥20% of the
recent spend (last 30 min for 5h, last day for the week), what drives each when one thing
is >50% (subagents, peer messages, background tasks, scheduled, `claude -p`), and the open
recommendation that fits. The agent runs it every minute (`guard::tick`): writes
alert.json, and notifies once per window × level (guard.json). It shows in three places:
a system notification (osascript / notify-send), the popover's banner (Show the session,
See the fix, Who used it), and the Claude Code status line, ahead of any tip, at no token
cost (the status line isn't sent to the model). `quotavore alerts on|off|test`. Considered
and not used yet: a UserPromptSubmit hook `systemMessage` (the docs don't confirm which
events display it, and hooks need the user's consent to install); OTel `api_error` 429s
(reactive, not predictive). Next: SessionStart resume fields for the cold-resume tip.

## Results in plan %, and an auto tier that checks itself (built, 2026-12-02)

Every measured outcome also says its saving as a share of the weekly limit
(`saving_pct_week` = $ saved ÷ the learned weekly $/pt); the Fixes tab leads with what the
fixes in place give back, counting only confident (3+ day) measurements. The auto tier now
requires a measurable metric (`auto_eligible`): a fix that can't be checked can't undo
itself. `auto_tick` first undoes automatic fixes that measured "no effect" after 3+ days
(`revert_failures`, journaled with `reverted`; a setting the user changed since is left
alone), then applies new eligible ones, never one applied before. Cache TTL is the first
auto rule (only the price of cache writes changes; cache-write share measures it). Checked
and left as advice: turning off background requests (away summaries, prompt suggestions)
— they never appear in transcripts, so their effect can't be measured here. Auto-apply
stays opt-in.

## Attached context, cache timing, weekly summary, subagents (built, 2026-12-02)

**Attached context.** Transcripts record what Claude Code attaches: `instructions` (CLAUDE.md,
MEMORY.md), `nested_memory` (path rules), `skill_listing`, `invoked_skills`,
`mcp_instructions_delta`, `hook_additional_context`, `agent_listing_delta`. Ingest keeps their
sizes in `context_items` (shipped to the hub like the rest; migration v5 re-reads
transcripts once). `advise::context_costs` prices each item by the later main-thread requests
of its session at the cache-read price (≈4 chars/token; a lower bound). Findings: the skill
listing, with `skillOverrides: "name-only"` for the user's own skills (in ~/.claude/skills)
unused for 30 days (bundled, account and plugin skills are left alone; plugins aren't
affected by skillOverrides); invoked skill bodies that stay (`context: fork` for your own);
instruction files over budget (under 200 lines, `.claude/rules` with `paths:`, block HTML
comments are stripped, @imports don't help, MEMORY.md loads 200 lines / 25KB). Formats checked
against code.claude.com on 2026-12-02. A 900-line CLAUDE.md is about 20k tokens on
every request.

**Cache timing.** The status-line tips use Claude Code's `prompt_cache.recache_tokens_if_cold`
and `expires_at`: a countdown in the last 3 minutes before a big warm cache expires, and the
cold-cache cost in plan % (the agent leaves the learned $/pt in alert.json so the status line
needn't query).

**Weekly summary.** `summary::week`: use, top sessions in points, outside Claude Code, what fixes
gave back, the biggest saving left. Notified once in the day after a week resets;
`quotavore week [--back N]`.

**Subagents.** `subagents::profile`: each run (agent id) with type, purpose from its tool mix
(Bash commands count as what they stand in for: grep/sed/cat as reading, curl as fetching),
model, cost, peak context, cost past 100k, setup cost, nesting depth. Findings: large subagent
contexts, nested subagents, runs over $10; the subagent-model finding now splits spend by
purpose and offers a read-only `researcher.md` on Sonnet when research and exploring are 40%+
of it. `quotavore subagents [--days N]`; the app shows it under "Who used it".

## Settings registry (`prefs.rs`)

Every knob is one entry in `prefs::ALL`: key, section, label, help, type (on/off, number with range and unit, choice, list) and default. Values live in config.json under the key; a missing key means the default, and out-of-range values are clamped. `quotavore config` and the app's settings view (the sliders icon) are both generated from the registry, so a new knob appears in both by being listed there. Sections cover recommendations (minimum saving, hidden ids, the cheaper model to suggest, caps, compaction window), automatic fixes, tracking, the limit guard, status-line tips, the output filter, model routing, and privacy.

## Tracking whether fixes work (`track.rs`)

A fix is measured per local day: the metric's share of that day's spend, `track.baseline_days` before the change and every day after it. The day of the change is split at the moment it was made. Closed days are cached in `daily` once every machine could have reported them (36 h).

- **Range, not a point:** spend-weighted means before and after, with a 90% range from how much the days vary. The verdict uses the range: worked or partial only when the whole range is above zero, costs more when it is all below, no effect when even its top is under a quarter of the estimate, otherwise "too early to tell". Automatic fixes are undone on "no effect" or "costs more" (`auto.revert_no_effect`).
- **Adoption:** settings load when a session starts. Each kind of change has a check that it shows in requests from sessions started after it: subagents on the new model, no output over the cap, cache writes on the new TTL, a shorter skill listing, the filter trimming, the new agent being picked. The result is "in effect", "waiting" or "not in effect", plus the share of spend still in sessions opened before the change ("restart them").
- **Side effects:** requests per prompt, subagent runs per prompt, failed tool calls and retries after a failure (a shell command run again right after it failed), before vs after. A rise past `track.rework_pct` turns "worked" into "cheaper, more rework". `quotavore trend` shows the same numbers week by week.
- **Habits are measurable too:** `quotavore track <n>` (the Track button) journals an advice recommendation with no changes and measures it the same way. Every recommendation now has a metric.

## Model routing (`route.rs`)

No hook picks the main conversation's model, and switching it rebuilds its cache, so routing happens where a fresh context starts anyway: subagents, skills that start their own session, and headless runs.
- **`route:researcher`** writes `~/.claude/agents/researcher.md`: read-only tools, `model: <cheaper>`. It is offered when research and code reading by subagents on the top model are worth `route.min_usd_week`.
- **`route:skill:<name>`**, for the user's own skills whose tool calls are mostly reads (`route.read_only_share`) and that mostly start their own session, adds `model:` to SKILL.md's front matter. Skills used mid-conversation get advice to use `context: fork` instead.
- **`route:headless`** is advice to pass `--model` to `claude -p` and scheduled jobs.

File writes are a new change type (`Target::File` + `Op::Write { content, expect }`). A write is refused if the file changed since the recommendation was computed. Undo restores or removes the file, and only if nobody edited it since.

### Picking each subagent's model from its task (`taskmodel.rs`, built 2026-12-03)

A fixed model for every subagent (`CLAUDE_CODE_SUBAGENT_MODEL`, an agent file's `model:`) is too blunt. In a month of real general-purpose launches, about one in eight was a lookup or research task. The rest was building, fixing and reviewing, or unclear.

Most of the reading-heavy spend was reviews, so "read-only" doesn't mean "safe on a cheaper model". What the task asks for does.

- **The lever:** the Agent tool's `model` input outranks the agent file and the env var. A PreToolUse hook on `Agent|Task` can set it with `updatedInput`.
  - Checked on 2.1.335: it works without `permissionDecision`, so the hook never touches permissions.
  - A subagent starts a fresh context, so its model costs no cache.
- **Classifier (`classify`):** the short description decides when it names a kind ("Docs lookup", "Fix: cache layer", "Price scan"); otherwise the instructions in the first 400 characters of the prompt do.
  - review (review, audit, debug, diagnose, design…) wins over build (edit, fix, implement, write, synthesise, run tests…), which wins over gather (research, search, scan, survey, census, compare, analyse, look up, find, collect, summarise…).
  - In the prompt a verb counts only as an instruction: opening its clause, after nothing but lead-in words ("Please fix", "Your task is to build", "then edit"). Clauses split at punctuation and at "and", "then", "or". Verbs that describe the world don't count: "for an owner who writes Python", "tools they can use to build a forecast", "the menu rules create a gap". An "-ing" word opening a list item names a topic, not an order.
  - "Write your notes/findings to …" is how a lookup hands back its work, not an edit.
  - Words after a negation don't count ("do not edit anything").
  - Gather also needs no edit asked for anywhere in the prompt (as an instruction).
  - Anything else is unclear.
  - Fixed in 0.6.1: the first version matched verbs anywhere in the opening, so research prompts that described who the work was for ("an owner who writes Python", "tools to build a forecast") read as building, and the old default then moved them up to the main model.
  - Tested by classifying several hundred real launch prompts from transcripts, compared with what each agent then did (its tool mix). Nothing that edited code was sent to the cheaper model.
- **Decision (`decide`):**
  - gather goes to `advise.cheaper_model`, never above the model the subagent would get anyway (the env var, else the main conversation's);
  - build and review keep that model. Routing only ever moves a subagent down. `route.keep_work_on_main` (off by default since 0.6.1) moves them up to the main model when the env var sets a cheaper one;
  - unclear tasks are left alone.
- **A launch that names a model:** a clear lookup on a pricier model than `advise.cheaper_model` moves down (`route.lower_named`, on by default); nothing named is moved up, and other named launches are left alone. Claude often names a model out of habit, and once a session has seen a hook rewrite a launch it keeps writing the model itself.
- **Never touched:** forks (they always run on the parent's model), built-in and plugin agents, and agents whose file sets `model:`. The mod below handles forks.
- **Auto mode:** a hook's `updatedInput` without a permission decision is denied once ("a hook changed this call's input after auto mode reviewed it") and Claude re-issues the call with the hook's input, model included. The hook never grants permissions, so this round trip stays. Since 0.6.2 the mod routes instead where it runs, with no round trip.
- **The main conversation's model:** read from the message that launches the agent, found by `tool_use_id` in the transcript. Claude Code can write that message a moment after the hook starts, so the hook waits up to 0.5 s for it.
- **Settings:**
  - `route.by_task`: on | dry-run | off. Dry-run only records what it would do.
  - `route.by_task_notice` puts a one-line `systemMessage` in Claude Code when it changes a model.
- **Records:**
  - Each decision goes to `taskmodel.jsonl` (no prompt text). The agent copies it into `hook_events` (kind `taskmodel`), and tracking counts it.
  - At ingest every subagent gets `agents.task_kind` from its first prompt (schema v7 re-reads subagent transcripts once). That's the basis for the `route:by-task` recommendation and its metric (`TopTierShare gather_subagents`).
- **The recommendation (`route:by-task`):**
  - A saving: lookups and research that ran on the top model, repriced on the cheaper one. With the env var set, those are the launches where Claude named the top model.
  - Before 0.6.1 it was offered with the env var set as a "quality fix" that kept building and reviewing on the main model. That raised spend, so it's gone.
  - When the hook is installed, `subagent-model` (the env var) isn't offered.
- **Checked end to end:** `claude -p --model opus` in a scratch project with the hook.
  - A lookup with no env var ran on Sonnet.
  - A bug fix with `CLAUDE_CODE_SUBAGENT_MODEL=sonnet` ran on Opus (with `route.keep_work_on_main` on, the default then).
- **Found on the way:** Claude Code re-reads settings.json in open sessions. A session opened before `CLAUDE_CODE_SUBAGENT_MODEL=sonnet` was applied ran its next subagent on Sonnet, and its shell had the variable.
  - Tracking therefore counts use in any session as a change working.
  - "Not working" is judged only on sessions opened after the change, since not every setting may apply mid-session.

### The Quotavore mod: routing at spawn, Haiku, forks (`plugin/hooks/register.ts`, built 2026-12-06)

The plugin carries a Claude Code mod (a hooks module, beside its command hooks in `hooks/hooks.json`). The mod stays thin. Rules, settings and records are the binary's: `quotavore taskmodel --from-mod` takes one JSON object (`op`: `session`, `spawn` or `fork`) and answers one. Without Quotavore 0.6.2 or later installed the mod does nothing.

Checked live on Claude Code 2.1.337 (`claude -p --plugin-dir`, Haiku as the main model, auto mode):
- **`agent.spawn` sets the model after the permission check.** Auto mode doesn't bounce it: a subagent set to Sonnet there ran on Sonnet.
- **A fork can't become another agent at `agent.spawn`:** "a hook's subagentType 'general-purpose' names no agent this call can dispatch".
- **Rewriting the Agent call in `tool.call` works in the default mode; auto mode bounces it** like `updatedInput`. A refusal (`{ deny }`) isn't bounced.
- **`$.model.fork` writes a briefing from the main conversation:** its cached prefix plus one prompt, about $0.05 on a 200k-token Opus conversation.

So:
- **Routing:** `agent.spawn` asks the binary (`decide`, as the hook). When the rules can't place a task (`skip-unclear`) and `route.haiku` is on, Claude Haiku gets the description and the first 4,000 characters (8 s timeout, about $0.0002), and the binary decides again with its answer as a hint.
  - The rules come first: Haiku only fills in where they found nothing.
  - Logged with `via: haiku`, and counted as `…:haiku` in `hook_events`.
  - Routing stays opt-in. Until 0.7 the mod routed only where the routing hook was installed; from 0.7 `route.by_task` is the opt-in (see "Settings that follow the main machine"). `session.start` writes `mod-sessions/<session id>`, and the hook steps aside for those sessions.
- **Forks of the main conversation:**
  - Under `route.fork_min_tokens` (50k) they run as asked.
  - Above it, `route.fork` decides: `ask` (the default), `summary`, `fresh` or `copy`.
  - `ask` puts one question to the user for a batch of forks (the answer holds for 60 s). It offers fresh with a briefing (recommended), copy, or always fresh. Dismissed, or with nobody to ask (`-p`), the fork runs.
  - `summary` and `fresh` refuse the fork, telling Claude to start a general-purpose subagent with a self-contained prompt. For `summary` the mod starts the briefing as it refuses. At spawn it puts the briefing in front of the new prompt, matched by description, else the newest refusal within 2 minutes; then the subagent is routed like any other.
  - Forks started inside a subagent are left alone: `$.model.fork` forks only the main conversation.
  - Each outcome is logged as `fork-summary`, `fork-fresh` or `fork-copy`.
- **Checked end to end:** a Haiku session was told a project name and a deadline, then asked to fork a subagent to recall them.
  - Claude re-sent the same thin prompt as a general-purpose agent, which started with the briefing ("Quillmere, March 3.") and answered right.
  - In the run before the briefing was added, the same re-sent prompt got "nothing in this conversation names a project".
- **Team and Enterprise sign-ins with the built-in guard don't run user-installed mods.** There the hook still routes (with the auto-mode round trip), and forks run as asked.

## Context filtering (`filter.rs`)

Trimming context on the way in is the only trim that costs nothing, because nothing is cached yet. `quotavore filter` is a PostToolUse hook on Bash. It returns `hookSpecificOutput.updatedToolOutput` with the tool's own fields and shortened stdout and stderr:
- strips colour codes;
- collapses progress bars and redraws;
- folds runs of repeated lines (numbers may differ only in lines that carry text);
- drops passing tests from cargo, pytest, jest and go when a run shows 5 or more.

Commands whose output is data Claude asked for are never touched: file reads, grep, git diff and log, curl, sqlite3. The full output is kept for two days under `filtered/` and the trimmed output ends with its path. Each trim is logged to `filter.jsonl` (sizes only), and the agent loads it into `filter_events`. The carry model then uses the trimmed size. The hooks' logs are read from where the last read ended, not whole every minute.

At ingest every tool output gets `trim`, the bytes the filter would remove. So the recommendation's saving is a replay of the user's own last 7 days. When most shell output is file and data reads, the saving is small and the finding stays under the threshold.

The related advice findings are:
- **`dead-ends`:** failed tool output kept in context, with the fix "/rewind past it". The status line also shows a dead-end tip after a turn that mostly failed.
- **`superseded`:** older copies of a command that was run again.

## Trimming on a cold cache (`coldtrim.rs`)

After a break longer than the cache lifetime, the next message re-writes the whole conversation anyway, so that is the cheapest moment to trim it. Compacting then costs only the summary (output, then a small cache write), and every later message re-reads the summary instead of the conversation. The estimate counts the smaller context over the next `coldtrim.horizon_requests` (default 50) and assumes a `coldtrim.summary_tokens` summary (default 20k).

Claude Code already does part of this: `idleCompaction` (on by default, v2.1.290+) compacts a conversation about an hour after its last request. It only does so on the one-hour cache and from `CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS` (default 200k, floor 100k). Hooks can't run /compact. So there are two recommendations:
- **`cold-cache:idle`** lowers that threshold to `coldtrim.min_tokens` (default 150k). It is offered when cold returns between the two thresholds were not compacted. Adoption check: idle returns to big one-hour-cache conversations that were compacted since.
- **`cold-cache:gate`** is a UserPromptSubmit hook (`quotavore coldcache`) for what idle compaction misses: the five-minute cache, and sessions resumed after they were closed.
  - When the last main request is older than the cache lifetime, the context is at least `coldtrim.min_tokens`, and there was no compaction since, the hook blocks the first message. Its reason states the re-write cost and the per-message cost, and suggests /compact, /rewind › Summarize up to here, or /clear. Claude Code echoes the original prompt under the reason.
  - Sending again within `coldtrim.resend_minutes` goes through.
  - `coldtrim.mode` = gate (stop the first message) | remind (a `systemMessage` notice only) | off.
  - Events go to `coldtrim.jsonl`, then to `hook_events`. Adoption shows how many stopped messages were trimmed rather than re-sent.

Both use the `cold_resume` part metric, which measures what re-writing an expired cache costs, so tracking shows the effect.

## When and where to trim (`trim.rs`, 2026-12-03)

One engine decides the moment, the cut point and what to drop. It feeds the status-line tips, the cold-cache gate and `quotavore trim [session] [--json]`.

- **Cost model** (r = cache read, w = cache write, o = output):
  - Cold: the next message re-writes everything anyway, so a dropped token saves w once and r on every later request. Only quality is at stake.
  - Warm: a cut that removes R and leaves T after it re-writes T. It pays back after about `(w − r)/r · T/R` requests (k ≈ 11–24 on the 5-minute cache, 19–39 on the one-hour one). Cuts near the end are cheap while warm; cuts near the start wait for cold.
- **Stale outputs** (main thread, since the last compaction or the last drop of 5k+ context, which means Claude Code cleared tool results itself):
  - a Read whose file was later re-read or rewritten;
  - a build, test or status command (`RERUNS`) that was later re-run;
  - the part of shell output the output filter would cut;
  - failed calls and images from before the last request.

  Each one records the context after it, which is what removing it re-writes while warm.
- **Forecasts from the user's own history (30 days):**
  - Further requests: the median among past sessions that got this far. A session longer than almost all past ones gets a quarter of its requests so far. Capped by `coldtrim.horizon_requests`.
  - Comeback: after this long away, around this hour, the share of breaks that ended after the cache expired, and the share of sessions that were never resumed.
- **Decisions:**
  - Warm, stale stretch at the end: the `trim-tail` tip, "/rewind › N messages back › Summarize from here". It shows only when the end is mostly stale, 30k+, pays back within half the forecast and saves at least $0.25.
  - Warm, near expiry: `cache-expiring` shows only when you're likely back late (`late × cold compaction > 1.5 × warm compaction`). Coming back in time, or not at all, makes compacting now a waste.
  - Cold: the gate and the `cold-cache` tip name what to drop: `/compact drop the old output of cargo test, earlier reads of app.rs; keep decisions…`. The gate stays quiet when compacting won't pay back over the forecast.
- **Limits found on real sessions:** these rules find 0–1% stale. Most reading happens through `grep`/`sed`/`cat`, whose target is only the command name, and the "referenced later" test marks almost everything referenced. Content-aware picking needs the transcript (see the spike below).

### Spike: a trimmed copy of the session (2026-12-03, Claude Code 2.1.335)

The test wrote a copy of the session transcript under a new id with chosen tool outputs replaced by a stub, then resumed it.
- **Results:**
  - Resuming worked with and without signed thinking blocks, with no "bound to a different conversation" error. An edited history starts a new server thread (`thread: create`).
  - Claude read the stub and re-read the file when it needed it.
  - Warm: the resume read the untouched prefix from the original's cache and wrote only what came after the first stub.
  - Cold: the copy re-writes the smaller size.
- **Rules:**
  - Leave the original untouched. Rewrite `sessionId`, give the copy its own `custom-title`, and copy `~/.claude/file-history/<id>/`.
  - Edit only `tool_result` content and its `toolUseResult` copy for tools whose results can be fetched again. Never edit `tool_use`, Claude's text or thinking, prompts, compact summaries, Edit/Write inputs, or the last two turns.
  - Refuse unknown line types or newer Claude Code versions.
- **Haiku as the picker:** `claude -p --model haiku` with no tools or settings reads a ~1.6k-token digest: prompts, Claude's remarks, and each big output with its target, size and first line. It cost about $0.002 and took about 10 s.
  - It dropped 52k of 57k tool-output tokens and flagged a dead-end stretch where these rules found nothing.
  - Too slow for the prompt hook. Run it ahead of time (idle near expiry, or cold), cache the answer, and keep these rules as the floor.

### Smart trim (`smarttrim.rs`, built 2026-12-03)

Off by default: `quotavore config smarttrim.enabled on`, or Settings › Advanced in the app.
- **Digest:** the transcript after the last `compact_boundary`, main thread only. It has one line per prompt, per remark of Claude's (90 characters) and per tool output.
  - Candidates are numbered. A candidate is a fetchable tool's output (Read, Grep, Glob, Bash, Web*, MCP) of at least 400 tokens, from before the last two prompts. It carries a `superseded` flag (same file re-read or edited later, same command re-run).
  - Other big outputs are listed as "kept".
- **Picker:** `claude -p --model haiku --tools "" --strict-mcp-config --setting-sources "" --no-session-persistence --output-format json`, with the digest on stdin. Running with no settings means no hooks fire. It times out after 3 minutes.
  - The reply is parsed for `drop[n, why]` and `dead_ends`. Only numbered candidates can be dropped, each once. A dead end's turns must be `T<n>` or `T<n>-T<m>` within the digest. Its reasons stay data: they are shown quoted as Haiku's words, on one line without control characters, and never become a command or text in the session.
  - The picks are saved to `smarttrim/<id>.json` and stay valid until the session sends another request. Each call is logged to `smarttrim.jsonl` (cost, tokens, ms, picks).
- **When:**
  - The agent's minute sweep makes one call at a time, for the biggest conversation of at least `smarttrim.min_tokens` (100k) whose cache expires within 10 minutes or has expired (last request within 2 days), with no compaction since and no current picks.
  - At most `smarttrim.max_per_day` (30) calls in 24 hours. A failed call waits 6 hours.
  - `quotavore trim --smart` asks on demand, whether the setting is on or off.
- **Use:**
  - Picked outputs join the plan as `picked` (with Haiku's reason). The `/compact` line is built by Quotavore from what was picked (file names and commands, stripped of quotes and shell characters), never from the model's text.
  - The gate adds "or keep the conversation word for word without N stale tool outputs: `! quotavore trim --fork`, then /resume" when 10k+ tokens are picked.
- **Fork (`quotavore trim --fork`):** writes a copy next to the original under a new id, using the smart picks, or else the rule-based stale outputs. Each is re-checked against the candidates.
  - The copy drops `NOT_COPIED` lines: titles, the remote bridge, frame links, artifact monitors, the cost total, and `api-request*` records.
  - It rewrites `sessionId` and every uuid field (the chain stays intact) and replaces each picked `tool_result` with a stub. The stub is fixed wording: the output's tool and target, its size and the stash path `trimmed/<new>/<tool_use_id>.json`. The copy and the stash are owner-only; the agent deletes a stash whose copy is gone (after a day) or that nothing used for a month.
  - Its `toolUseResult` is replaced, and it gets a "✂ <title>" `custom-title`. `file-history/<id>` is copied, and the file is written via a temp file and rename.
- **When a copy can be made (`trim::fork_hold`):** only when nothing has run in the session for a minute (no request, and Claude Code's session registry doesn't say busy) and its cache has expired.
  - A copy starts without a cache, so making it while the cache is warm re-sends the whole conversation early. The CLI refuses that unless `--force` is passed.
  - Run inside the session (`! quotavore trim --fork`, which sets `CLAUDE_CODE_SESSION_ID`), the CLI means that session, and ignores the registry's "busy", which the command itself can cause.
- **When the gate stops a message (`coldtrim.fork`, on by default):** if 10k+ tokens can go, the gate makes the copy right away, names it in its message, and puts the stopped message on the clipboard (macOS). Switching (/resume, pick ✂, paste) is the only step left. The original stays byte-identical.
- **Tokens per byte, measured:** the context grows by an output's tokens when it is the only thing between two requests. Over a month of such outputs (shell, file reads, MCP) the median was about 2.4 bytes per token, so `BYTES_PER_TOKEN` is 2.5, not the prose figure of 4. With 4, trimmed copies came out about 1.6× smaller than estimated.
- **From the app:** an idle session on this machine, with an expired cache and 10k+ tokens to drop, shows "✂ N old tool outputs can go" and a **Trim and reopen** button (`dash::Live.fork`, cached for a minute per session).
  - The button writes the copy, then opens it in a new Terminal window in the session's folder: a `.command` script running the user's login shell with `claude --resume <copy>`.
  - Without Terminal.app, the command is copied to the clipboard instead.
  - Nothing can switch a running Claude Code window to another session, so the old window stays open, and the user is told to close it.
- **Checked end to end (2.1.335):** a three-turn Haiku session was picked ($0.0003), forked and resumed. Claude said the output was gone and re-ran the command; the resume read 38k from the cache and wrote 9k.
- **On one real 350k session:** 17 picks with reasons and 2 dead ends, for $0.0026 in 11 s. It picked only 14k, because most of that context was conversation and system prompt rather than tool output.

## Install and releases (built, 2026-12-02)

- **Release workflow** (`.github/workflows/release.yml`, on a `v*` tag; run by hand to build without
  publishing): the command line for aarch64/x86_64 macOS, static musl Linux (x86_64, aarch64) and
  Windows x64; the app as a universal `Quotavore.app` (ad-hoc signed) in a `.tar.gz` and a `.dmg`;
  one `SHA256SUMS`; `install.sh` attached so `releases/latest/download/install.sh` always matches.
  The publish job refuses a tag that differs from the workspace version.
- **`install.sh`** (macOS, Linux): picks the target (native arm64 under Rosetta), verifies each file
  against `SHA256SUMS` before installing anything, puts the CLI in `~/.local/bin` (atomic rename, so
  a running agent is unaffected until restart) and the app in `/Applications` (or `~/Applications`),
  then asks on the terminal before `quotavore setup` + `agent install` (`--yes`, `--no-setup`,
  `--no-app`, `--version`). With no terminal it skips setup and prints the two commands.
  `QUOTAVORE_DIST` installs from a local folder, which is how it's tested.
  A file fetched with curl carries no quarantine flag, so the unsigned app opens without the
  Gatekeeper prompt; the `.dmg` from a browser still gets it until there's a Developer ID.
- **`paths::cli()`** finds the command line for hooks and for the app: this process, then
  `~/.local/bin`, then `~/.cargo/bin`, then PATH (a GUI app's PATH is minimal).
- **App:** the "not collecting" and "no plan meter" banners run `agent install` / `setup` through
  that CLI with one click, so the status line and the login service point at the CLI, not the app.

## Popover redesign (built, 2026-12-03)

The popover had grown one fact at a time until it said the same thing in several places. The
redesign keeps every number and moves most of them one tap deeper. Mockups, before and after:
the "Quotavore popover redesign" Design canvas.

- **Each fact once.** The meter says when a limit runs out ("▲ Runs out ~14:00 · resets 17:10").
  The warning under it adds only who is using it and what to do, folded to one line. It can be
  opened, and closed with ×; a closed warning stays closed until one with another id comes (kept
  in the webview's localStorage). The session tip with id `limit` is no longer repeated under
  every session.
- **Meters:** name, percentage, bar and one line of words. The bar's colour follows the status
  (red when it runs out before the reset, amber when on pace for 90%+), so it can't be green
  while the line says it runs out. What 1% is worth and the share from outside Claude Code are in
  the meter's tooltip and on Usage. An old reading says so ("reading from 2h ago").
- **Rows are two lines.** A session: name and $/h, then its current step (or how long ago) and
  model. Its kind badge shows only when it isn't a terminal. Tips other than the limit one show
  as one blue line. Everything else (about, last prompt, steps, path, resume command) opens in
  place. A suggestion: its title without the amount, its share of the weekly limit, then "≈$X/wk ·
  changes a setting / safe change / a habit to change". Opening it shows the buttons first, then
  what to do and the evidence.
- **Three tabs**, named for the question each answers: Now, Usage, Savings. The switches and
  Machines moved to Settings, a full page with Back that hides the meters and tabs. The header
  is the mark, the name and the gear. The footer is gone: "Updated", Refresh and Quit are at the
  bottom of Settings.
- **Usage:** `‹ window ›` and the 5h/Week switch on one line; shares shown as % of the limit
  ("1.0%", was "1.0 pts"); a legend only when more than one kind of turn is present; the window's
  list-price spend and today's in one note; the pricing notes and the per-kind price table under
  "How this is counted".
- **Savings:** one headline ("Save up to 17% of your weekly limit"), one list of savings,
  findings without a saving folded under "Where the rest goes", applied changes as rows with their
  verdict.
- **Look: "Glass"** (picked from three directions on the canvas: Glass, Rings, Mono). Rounded
  groups (16 px) without borders on the window's own vibrancy, separated by space and a soft fill
  instead of hairlines; pill tabs, buttons and toasts; the two limits as side-by-side tiles with a
  34 px figure and an 8 px capsule bar. A limit with nothing wrong is plain ink, not green: colour
  appears only for amber (on pace for 90%+) and red (runs out before the reset). Sessions carry a
  rounded initial in a soft colour of their own (a fixed set of hues that don't read as a state,
  picked by a hash of the name) with the status dot on its corner. What there is to save is the
  one brand moment (`brand-tint` behind a `brand-ink` figure). Section heads are sentence case.

## The relay (built, 2026-12-05)

Machines on other networks send through a mailbox on the internet, the relay
([quotavore-relay](https://github.com/Igor-G/quotavore-relay): a Cloudflare Worker with one Durable
Object per mailbox). Its plan and API are in that repo's PLAN.md. This replaces the self-hosted TCP
relay from the transport list above.

- **Relay first, direct as the fallback, then keep it locally.** A machine with `hub.relay` sends
  there on the pace below while it has something new. If the relay is full (507) or
  unreachable, it sends directly for the next 30 minutes, if it can reach the hub. If neither
  works the data stays in its database.
- **Sized for the free plan.** One relay serves every Quotavore user from Cloudflare's free
  allowance: 100,000 requests and 100,000 rows written a day, 5 GB stored. Machines send on a pace
  set by how much of their box's day is used (0.10.11, below), and the hub collects as often at
  most (batches that arrive meanwhile are collected together). A batch costs the relay three calls
  and about six rows written (stored, deleted, the machine's receipt replaced, the box's counters).
  A user with one other machine busy 8 hours a day costs about 150 calls and 300 rows, so a relay
  holds several hundred such users; past that the shared pool's limits hold, and machines wait or
  send directly. Boxes are capped (1,500 at 3 MiB each) to stay under 5 GB.
- **Watermarks move to the hub's marks, never past them.** Each batch says, per table, where it
  starts and ends (`from`, `to`). The hub keeps, per machine, how far it has everything
  (`machines.ship_marks`); it imports a batch only if it starts within that, then moves the marks
  on. Its receipt (one per machine, replaced in place) carries the marks and the batch numbers it
  dealt with; the machine moves `ship_state` to the marks. If the hub dealt with a batch the marks
  don't cover, the hub refused it because one before it never arrived (the relay drops what
  waited 7 days): the machine drops everything waiting and sends again from the marks. Nothing is
  skipped. Imports are upserts, so a batch that overlaps what the hub has counts once. A machine
  paired from 0.6 starts with empty marks, so even its first batch can't be skipped; one paired
  earlier takes its first batch with marks as the start. Direct sends carry the same marks and
  move them when they follow on; their watermarks still move on the reply.
- **One bad batch doesn't hold up the rest.** A relayed batch that can't be imported is refused
  like one that doesn't follow on: the hub logs it, the relay may delete it, the marks stay, and
  the receipt makes its machine send again from them. The batches after it, from every machine,
  are collected as usual. Only a busy database stops a collection where it is.
- **Replays bring nothing.** The relay could hand over a stored batch again, any time. A batch
  whose `to` is at or below the hub's marks for every table brings nothing new: its receipt
  confirms it, but it isn't imported or counted against the daily allowance, and it doesn't
  touch the machine's live sessions, last seen or version. A batch sealed more than 8 days ago
  is dropped (the relay deletes what waited 7). For machines from before 0.6 the batch number
  rule stays; one of their batches over the daily limit isn't confirmed and waits.
- **Batch numbers.** Each batch also carries `batch`, a per-machine counter stored before the
  batch leaves (never reused after a crash). The hub keeps the highest (`machines.relay_batch`).
  For machines from before 0.6, whose batches carry no marks, it imports only newer numbers.
- **A new box costs a little work.** `GET /v1` gives `pow: {bits, day}`. Before `POST /v1/box`
  the hub finds a nonce (lowercase hex) such that
  `sha256("quotavore-box:" + read_hash + ":" + day + ":" + nonce)` starts with that many zero
  bits, on all cores. It refuses more than 32 bits. If the day changed meanwhile (403 `pow`), it
  tries once more with the new values.
- **When the relay says wait.** A 429 carries `{"error": "quota"|"busy"|"rate_limited",
  "until"}` and/or `Retry-After`. Until then (a day at most) no call goes to that relay: the hub
  collects and registers after it, a machine sends directly meanwhile where it can. Each wait is
  logged once and shown in the app (`relay-status.json`, `send-status.json`).
- **A box the relay doesn't know** (404: it expired, or was made before 0.6.1): the hub says so
  once, in its log and the app, and stops using it. `quotavore relay enable` then makes a new
  one; machines that send only through the relay pair again.
- **Compressed.** Relayed batches are zstd-compressed before sealing (the caps count bytes).
  Readers tell the two kinds apart by the first byte of the plaintext. Direct sends stay plain
  JSON, so older hubs keep working.
- **Keys.** The hub's read key is random; the relay stores its hash. Each machine's send key is
  `derive("relay-send", machine_key)`: both ends know it, it's never sent, and the relay stores
  its hash. The hub registers every paired machine's send key in its box (`machines.relay_box`).
- **The hub holds a WebSocket** while it's awake. The relay sends `{"n"}` when something arrives
  and doesn't bill a hibernating socket. A ping every 50 s keeps proxies from closing it; the relay
  answers without waking. Without the socket the hub checks every 15 minutes; with it, every
  6 hours in case a notice was missed. It reads at most 8 pages per collection and messages of at
  most 64 KiB. A page ends at a size or a number of items, whichever comes first; with more
  waiting, the hub collects again a minute later.
- **Every call into a box counts, so none is wasted (0.10.10).** Cloudflare closes WebSockets now
  and then (a restart, a deploy: "reset without closing handshake" in the log), and unloads a box
  seconds after each call while its socket hibernates. The relay used to count a box's unspent
  grant as used whenever it saved its counters, so each reload cost a whole grant: a new box was
  out of its day's allowance after about 17 wake-ups, and the first machine joining with the
  invite got "used up its daily allowance". The relay now stores its exact counters and the grant
  after every call (one row written, counted), so a reload costs nothing. On the hub, a socket that
  held a minute comes back in 5 s; one that keeps dropping at once backs off 5, 10, 20 s… up to
  5 minutes, at most about 300 calls a day; a reconnect doesn't collect (the relay's first message
  says what waits). The relay's messages carry `u`, the share of today's allowance used, which
  `quotavore relay` shows and the log notes at 50% and 80%. A machine joining with the invite looks
  for the answer every 3 s for 30 s, then every 15 s, and after three unanswered tries asks hourly;
  it waits out a relay that said wait. The agent's log lines carry the date and time. Tested with
  the relay's own code under wrangler dev, restarted every 75 s with a hub and a joining machine.
- **What's new on another machine shows within a minute or two (0.10.11).** Machines used to send
  through the relay at most every 30 minutes, and the hub to collect at most every 30 minutes, so a
  session started on a server showed on the main machine up to an hour later. Now the relay's
  answers to a send and to reading receipts carry `u` too, and both sides pace by it
  (`relay::pace`): while under half the box's day is used, a Claude Code session the main machine
  hasn't seen goes within a minute of the last send (a `claude -p` run doesn't hurry anything) and
  everything else (new rows, a session going busy or idle, one ending) every 10 minutes; the first
  change after a quiet spell goes at once. From 50% it's 5 and 30 minutes, from 70% 30 and 60, from
  85% four hours, leaving the rest for the hub's connection and machines joining. The hub collects
  at most every first one, counted from a collect that took something (one that found nothing, at
  start or on a timer, doesn't hold up what arrives next). A batch with no new rows still carries the sessions, so the main
  machine sees one start before its first prompt; the hub used to confirm such a batch without
  looking inside (it brought no rows past the marks), so through the relay a session's start, or
  its going idle, only showed once its next usage arrived. Now a batch newer than the last one
  taken has its sessions taken whatever its rows; a copy of an older one changes nothing. The relay's tests hold the worst day to it: three
  machines busy around the clock, the WebSocket dropping every 15 minutes, end a new box's day at
  88%, each machine having sent about 60 times. Tested end to end with the relay's own code under
  wrangler dev, a hub and a joined machine: a session running when the agent starts shows on the hub
  after 1 s, one started after a quiet spell after 7 s, one started straight after a send after a
  minute, and a session turning busy on the 10-minute beat, using 5% of a new box's day. `quotavore doctor` on a main machine that
  only collects through the relay now says so (it used to say "standalone"), with the connection
  and the day's use; on a machine paired through the relay it shows the last send, and a main
  machine out of reach directly is no longer a warning there.
- **Which machine a session runs on is a coloured tag, and a machine can be renamed (0.10.11).**
  With more than one machine, each session on the Now tab and in the window's list carries a tag
  with the machine's name in a colour of its own (this Mac's is plain and says "This Mac"); it used
  to be the last words of the grey line under the title. A machine is named once, when it pairs,
  and a server's own hostname is often a string of digits, so the hub can rename it
  (`quotavore hub rename`, or Rename on the Machines page). Rows carry the machine's name, not its
  id, so the rename rewrites every table with a `machine` column in one transaction; batches are
  taken under the name the hub keeps for the machine's id, so what arrives later follows. A name
  is at most 40 characters, without control characters, and can't be this machine's or another's.
- **Updating other machines from the main one (0.10.12).** The Machines page has **Update** on each
  machine that's behind and **Update all** (this machine too) once more than one is; the CLI is
  `quotavore hub update <name>` / `--all`. Asking writes the release and the time to the machine's row
  (`machines.update_to`, `update_at`); every reply and receipt to that machine carries it as `update`
  until the machine reports that version (`hub::ask_for`), and a newer ask makes the hub's relay loop
  leave a fresh receipt for each relayed machine within 30 s, as a settings change does. The machine
  keeps the ask (`update.json` `asked`) and installs at once, through the same path as `update.auto`
  (`update --yes --no-restart`, then the login service restarts the agent), whatever `update.auto`
  says. When it can't (no login service to restart it, Windows) or the installer fails, it says why in
  its next batch (`about.update_error`), sent within the minute like a changed setting, and the page
  shows it with Try again. Delivery is as quick as the machine hears from the main one: on the same
  network a machine sends every 30 s; through the relay a machine with nothing to send now reads its
  receipt every hour instead of every 6 (24 calls a day each, of a young box's 600). Tested end to end
  through the relay's own code under wrangler dev: the ask reached a joined machine, and its answer
  (no login service in the test) was on the main machine 102 s later, with nothing installed. A
  machine before 0.10.12 ignores the field, so the page tells the user to run `quotavore update` there
  once; Windows machines get no button. Asking isn't a new kind of trust: the main machine could
  already turn `update.auto` on for every machine, and what's installed is the same
  release from GitHub, checked against its checksums, never anything the main machine supplies.
- **A busy relay slows everyone a little instead of refusing anyone (relay, 2026-12-10).** The
  relay's free-plan budget is shared, but machines paced only by their own box's day, so a full
  relay refused everyone for the rest of the UTC day at once. Simulated over a day (users across
  time zones, 1 to 3 machines each in use 8 hours, 0.10.14's costs), that came at about 200 users,
  and at about 100 in a launch week, when boxes younger than 7 days could have only 30% of it.
  Now the budget tells each box with every grant how hard the day is being spent (the share used
  against the share of the day gone, `load` in the relay's budget.ts), and the box answers `u` as
  the larger of that and its own share, so machines from 0.10.11 slow down by themselves: every
  30 minutes from 80% of the pace that would spend the day exactly, hourly at it. New boxes may
  have everything older boxes won't need (all but a quarter more than they had the day before), or
  their 30% if that's more. In the same simulation 200 users get news every 15 minutes or so and
  300 every half hour, none refused, and older users are never refused in a wave of new ones. The
  relay also says the box's own share (`o`): the app and `quotavore doctor` show that as the box's
  use, and say when the relay is busy.
- **Live: batches pass through the relay without being stored (0.10.15).** Every stored round
  writes rows (the batch, its deletion, the receipt, the box's counters), and rows written are the
  free plan's scarcest allowance; Cloudflare's other storage doesn't help (KV allows 1,000 writes a
  day, the Cache API is per data center). WebSocket messages are different: outgoing ones are free,
  incoming ones count a twentieth of a request, and a hibernating socket costs nothing while idle.
  So each machine keeps a socket of its own to the box (`ship::Live`, the relay's `GET live`), and
  the hub opens its socket with `?live=1`. While the hub's socket is there, a batch goes over the
  machine's socket, the box passes it to the hub, and the hub's receipt comes back the same way:
  about a tenth of a call per round and no rows, so machines send every 2 minutes and a new session
  within 15 seconds (`relay::pace_live`). The box tells the hub which machines have a socket open,
  which keeps them marked seen without the hourly batch. The machine still keeps each batch
  (`relay_out`) until its receipt comes; one with no receipt within 90 seconds starts again from
  where the hub has everything, and the hub takes rows it already has without counting them twice.
  - *While the main machine is away, machines keep their batches*: nothing is
    stored for a hub that isn't there to collect it. The box takes a hub socket that hasn't pinged
    in 150 seconds for gone (asleep), and says so to a machine that sends. A machine with something
    new tries again every 5 minutes, since a hub that wakes on the same connection isn't announced
    again (a hub that notices it slept, by a jump in the clock, reconnects, which is). After 3 hours
    away a machine stores one batch at most every 3 hours, so its data still arrives if the two are
    never on together.
  - *The box's counters travel with the sockets.* A message doesn't write the counters row; the
    day's counters go into the sockets' attachments (kept through hibernation, gone with the
    socket), the box takes the furthest along when it wakes, and stores them every 200 messages and
    when a socket closes. The box's age goes with them, so a message the box wakes for reads no
    rows either: loading its meta and machines read about 20 rows a round, which made rows read
    the limit (about 740 machines). Measured, a machine in use 8 hours a day costs about 34 calls
    and 22 rows written, so the relay's requests cover about 2,300 machines (some 1,700 users),
    against about 200 users the stored way.
  - Older apps and relays, and a machine that can't open its socket, use the stored way: a hub from
    before 0.10.15 gets `old` (machines store for it), and a machine's `GET live` on an older relay
    is a 404, tried again every 6 hours.
- **Fewer relay calls (0.10.14).** Measured against the relay's own code, a round (a machine's
  batch, collected and confirmed) cost a box about 3.4 calls and 6.4 rows written, and an idle
  machine with a Claude Code session open kept paying it: its status line writes a reading a minute,
  all alike, and each counted as something new. Three changes:
  - *Readings that only repeat aren't news.* A meter reading the same as the one before it in its
    session (`ship::repeats`, everything but the time) doesn't make a batch due; it goes with the
    next batch due for something else.
  - *An hourly batch instead of an hourly receipt read.* With nothing new, a machine sends one batch
    an hour (as seldom as `relay::pace` says once the box's day fills), whatever repeats waited
    included: the main machine hears it's there, and the relay's answer brings the receipts, as
    reading them alone did. A machine that has sent through the relay counts as there for 75
    minutes after its last report (the Machines page, `quotavore doctor`), not 15.
  - *Confirming with the next collection.* The relay's `POST /collect` confirms the last collection
    and returns what waits after it, so a hub holds each confirmation (`relay::Collector`) until
    its next collection, a settings push (which names the held batches in the same receipts, as a
    receipt replaces the one before), or 15 minutes. A round is then about 2.4 calls and 5.4 rows.
    A relay says it takes the call in its pages (`c`); without that, or on a 404 from it (a relay
    rolled back), the hub confirms and collects separately, as before. A confirmation lost with a
    restart costs nothing: the batches come again and are confirmed as copies.
  The relay's counters row is still written after every call it takes: kept only in memory, an
  unloaded box (every few seconds while its hub's WebSocket hibernates) would forget calls and could
  be used past its allowance. Fewer calls write it less often.
- **The installed plugin counts, not only the running one.** A plugin's version is what its last
  session said at start, so after an update every session already running still reports the old one
  and the Machines page kept offering Update. Each machine now also reads which Quotavore plugin
  Claude Code has installed (`plugins/installed_plugins.json`, the newest entry) and sends it with
  its batches (`about.plugin_installed`, `machines.plugin_installed`, DB v16). Installed and current
  means nothing to update: the page says Claude Code uses it from its next start instead.
- **Which machine a recommendation comes from.** With more than one machine in the window, each
  recommendation lists the machines whose own sessions show it, most first, with their weekly spend
  on it ("mostly on …" in its row; `on:` in `quotavore advise`). The amounts come from the per-machine
  reruns that already decide where a fix belongs (`actions::scope_amounts`): each is the finding's
  `impact_usd_week` on that machine's rows alone, so a machine below the finding's threshold isn't
  listed and the parts need not add up to the whole. A fix applied here changes this machine's files
  only, so when it also shows on others the row says to apply it there too.
- **Machines learn about the relay from every confirmation** (`relay` next to `urls`), so
  `quotavore relay enable` reaches existing machines without re-pairing, and `disable` stops them.
- **Only at relay.quotavore.com.** The Worker has no workers.dev or preview address, so every
  request passes the zone's rate-limiting rule. Clients never follow redirects.
- **Pairing across the internet with nameplates** (as in magic-wormhole). The relay hands the hub a
  small number; the code becomes `42-K7QM-4TZP`. The two machines run the same SPAKE2 exchange as
  on a network, with the relay passing the messages: only the number reaches it. A nameplate
  lasts 10 minutes and carries one attempt. The hub's agent answers it (`code::open_plate`), so
  a code made in the app works too. The joiner sends a random tag (`X-Joiner`, 16 hex) with
  every call of one attempt. The hub checks the code is still open before each hello, and again
  before it adds the machine, so one poll full of guesses can't go past 10.
- **The last 3 days.** A machine that pairs with a hub that has a relay records `hub.since`, and
  sends only rows from after it through the relay: by `ts` or `ts_ms`, or by the time of the
  session's requests. Older history stays on that machine.


## Invites: machines join by themselves (built, 2026-12-05)

Goal: turn the relay on once on the main machine; every other machine signed in to your account
then joins by itself. A new machine needs only "install Quotavore"; one that has it needs nothing.
Two things travel with a claude.ai account to every Claude Code it signs in
to (documented: plugins added on claude.ai load as `<name>@synced`; skills are copied to
`~/.claude/skills/synced/`):

- **The Quotavore plugin**, added once on claude.ai from the public marketplace
  (`Igor-G/quotavore`). Its session-start hook suggests installing Quotavore where it's missing.
  It never installs by itself: that's one sentence from you ("install Quotavore").
- **The invite**, a private skill (`quotavore-invite`) the main machine writes as a zip when the
  relay is turned on (`connect::enable`; `quotavore hub invite` shows it) and you upload once. `disable-model-invocation: true` and
  `user-invocable: false` keep it out of Claude's context and the `/` menu. Quotavore finds it in
  `skills/synced/*/quotavore-invite/` (or `skills/quotavore-invite/`), nowhere else.

**Why the upload stays manual.** Claude Code downloads the account's skills and never uploads
them, and the only skills API (`/v1/skills`) is per API workspace, not per claude.ai account. No
documented way exists for a program to put a skill on a claude.ai account, so the upload is the one
step left to you. The app and `relay enable` say exactly where, tick it off when the skill comes
back down to the main machine (its own synced skills hold the same key), and then delete the zip
(only if it's still exactly the file Quotavore wrote).

**Joining with no question asked, by choice.** Whoever writes an invite picks the hub it joins,
and the account ID in it is whatever its writer put there (account IDs aren't secret:
organisations see their members', and telemetry carries them). So an invite that someone else got
into your skills (an organisation admin's skill, a skill shared with you) sends that machine's
usage to *their* hub. A security review raised this, and for a while each machine asked once. You
chose joining by itself over that question; what's left to catch it:

- The machine shows a notification ("Quotavore joined your main machine … Not yours? quotavore
  leave"), its next Claude Code session says once where it sends, and the app's Machines page shows
  the hub's name, "joined by itself" and the date.
- Two invites for the same account (yours and a planted one): the machine joins neither and says
  why.
- `quotavore leave` (or Leave in the app) stops it and keeps it from joining by itself again
  (`auto_join: false`); Join again undoes that.
- The machine records how it joined (`hub.joined = "invite"`, `joined_at`).

Why a secret in a skill, and not the Claude account itself: the relay can't check who you are on
claude.ai without your Claude credentials, and Quotavore never handles those. So the account
carries a secret instead, and the account's own login protects it. The account ID (from
`.claude.json`) is only used to tell whether an invite is yours. The only other thing read there is
the notices about temporary offers (`offers.rs`).

**Protocol** (`enroll.rs`; relay API in quotavore-relay's PLAN.md):

- The invite: relay, box, the hub's X25519 public key, a 256-bit secret `E`, the hub's Claude
  account ID. The relay stores `sha256(hex(derive("relay-enroll", E)))`, so only invite holders
  can leave requests.
- The machine makes a one-time X25519 key and seals its hello with
  `derive("enroll-key", X25519(one-time, hub) ‖ machine pub ‖ hub pub ‖ E)`, AAD
  `enroll:<box>:<request id>`, timestamped. The hub opens it, adds the machine, registers its send
  key, and answers sealed with the same key (AAD `enroll-ok:…`).
- Each one-time public key is accepted once (`enroll_seen`); low-order keys are refused.

**What each party can do:**

| Who | Can | Can't |
|---|---|---|
| The relay | see that a request and an answer were left, their sizes and times | read either; pose as the hub (no private key); add a machine (no E) |
| Someone with the invite | add *one more sending machine* (5 a day at most; the hub notifies you and lists it) | read anything: machines only send, the hub never sends usage back; read others' requests or answers; pose as the hub |
| Someone watching the network or the relay, even with the invite | nothing | open a request or an answer (needs the one-time key or the hub's private key) |
| A machine that joined | send its own usage; replace its own rows | replace another machine's rows (`import_rows` skips keys another machine owns) |

**Accounts.** A machine joins with an invite only when it carries the Claude account the machine
is signed in with (`enroll::pick`). That keeps your invite from working on someone else's machine
(a skill shared by mistake), and theirs on yours. It is a filter, not a defence: the writer of an
invite sets the account. The hub doesn't check
accounts at all: what a joining machine says about its account proves nothing, so the hub relies
on the invite's secret, 5 joins a day, a notification and its log.

**What a machine that joined can't do to the hub:** replace rows another machine sent (the stored
row's owner decides, `import_rows`), take the name of a removed machine to inherit its rows
(`unique_name` skips names that have usage), or pin the status line with a made-up meter reading
(readings from the future, percentages outside 0–100 and resets further ahead than the window
are dropped). Its OS and version are kept short and printable.

**Residual risk (accepted).** Someone who can put a skill on your claude.ai account gets the usage
of the machines that join with it, until you notice the notification or the app and run
`quotavore leave`. They never get anything from your main machine. The hook and skills only show names Quotavore
cleaned (`sanitize_name`).

**Seeing it.** The main machine's app shows the relay (live, or the error), whether the invite is
on the account, and the latest joins; each machine shows "via relay" and "joined by itself". A
machine that sends shows where, how, when it last sent and what's wrong if it can't. The agents
keep this in `relay-status.json` and `send-status.json`; `connect::status` gathers it for the app.

**Undoing it.** The hub logs every request (`quotavore hub invite` lists the latest)
and shows a notification when a machine joins. So does the machine, and its next Claude Code
session says once that it joined and where. `quotavore leave` stops a machine and keeps it from joining again;
`quotavore hub forget <name>` removes a machine on the hub; `--new` replaces the invite, `--off`
ends it.

## Settings that follow the main machine (`sync.rs`, built 2026-12-06)

Goal: a setting is changed once, on any machine, and every paired machine follows, with nothing to configure per machine beyond pairing.

- **What travels:** every setting in the registry (`prefs::ALL`) except `collect_prompts`, which stays a decision of each machine. Each is checked against its type and range on arrival; nothing else in config.json (hub, relay, keys) ever travels, and nothing of Claude Code's.
- **One way only** (`sync::FROM_MAIN`, 0.10.20): `auto_apply`, `smarttrim.enabled`, `smarttrim.max_per_day`, `update.auto` and `history.detail_days` go from the main machine to the others and never up. Anyone with the invite can add a machine; that machine must not switch on, elsewhere, something that edits Claude Code's settings, sends conversation parts to a model, installs software or drops history.
- **Clocks per setting:** `sync.at` holds when each setting last changed (ms), `sync.seen` what this machine saw last. A machine notices its own changes by comparing the two, whoever wrote config.json (CLI, app, plugin). The first look stamps nothing: what was set before counts as old.
- **Up:** each batch carries the settings this machine changed (`settings`: key → [value, at]); a changed setting alone is reason to send one (no rows). The main machine takes a setting only if its time is later than its own. Times more than a minute ahead of the main machine's clock count as a minute ahead, so a fast clock can't win for long.
- **Down:** every reply and receipt from the main machine (`hub::ack`) carries all its settings. A machine takes those at least as new as its own, so at pairing (both at 0) the main machine's values win: a new machine takes on the main machine's settings. When the values already match it takes the main machine's time, so a time capped on the way agrees again.
- **The relay needed no change.** Receipts already go back to each machine, sealed with its key. When the main machine's settings change it leaves a fresh receipt for every machine paired through the relay (`done` with `upto` 0: nothing confirmed or deleted; marks as stored, no batches named). A machine reads receipts whenever it sends, and with nothing to send it sends a batch every hour from 0.10.14 (before that it read its receipt every hour, and every 6 hours before 0.10.12). A receipt that names no batches still clears the sent batches its marks cover (`settle_marks`).
- **Before reading anything from another machine, a machine notes its own changes,** so one made a moment ago isn't lost to an older value arriving.
- **Routing is a setting now.** `route.by_task` defaults to off and is the opt-in: the plugin routes wherever it's on, with no hook needed. Applying the "Subagent lookups and research" recommendation turns it on, and may be done on the main machine for spend from other machines; undoing it turns it off. The first look on a machine where the routing hook was installed before 0.7 turns it on.
- **Checked end to end** with two Quotavore homes on one Mac: over localhost (a change up in 2 s, down within the 30 s check-in) and through a local copy of the relay (`wrangler dev`): up in 4 s, the main machine's push within 20 s, taken when the machine's agent restarted and on its next send. At pairing the new machine took the main machine's settings; `collect_prompts` stayed its own.

## Updates and versions per machine (`update.rs`, built 2026-12-06)

Goal: updating Quotavore is one click or one command on any machine, and the main machine shows which version each machine runs and what to do where it's behind.

- **Knowing the latest release.** The main machine (or a machine on its own) asks GitHub's API for the latest release once a day (`update.check`, on by default): one unauthenticated GET, no ID or usage in it, redirects not followed, a failure tried again the next day. Paired machines never ask: the main machine's replies and receipts (`hub::ack`) carry `latest`, and a machine keeps the highest version it has heard (`update::learn`). Kept in `update.json` next to the database. Settings › Updates shows when it last asked, and **Check now** asks at once (the same GET; `check_updates`, not offered on a paired machine). The header's refresh reloads the numbers only.
- **The plugin's version.** The plugin's session-start hook already ran `quotavore hook-notice`; the hook runs with `CLAUDE_PLUGIN_ROOT`, so Quotavore reads the plugin's own manifest from there and keeps its version (`plugin.json` in Quotavore's folder). No change to the plugin's script, so an older Quotavore under a newer plugin just ignores it. Each batch carries it up (`about`), and the main machine keeps the newest report per machine (`machines.plugin_version`, `plugin_at`; schema 12). The plugin is released with Quotavore, so its target is the latest release, or the Quotavore it runs with when no release is known.
- **Claude Code's version** per machine comes from the requests already recorded (`cc_version` of the latest one). Shown, not compared: Claude Code updates itself.
- **Saying so.** The app: a banner when this Mac is behind (closable per version), an Update row and the auto-update switch in Settings, and on the Machines page each machine's three versions with what's out and what to do there. Claude Code: the session-start notice says once per new state, then weekly, what's behind on that machine and how to update it.
- **`quotavore update`** runs the release's own `install.sh` for that version with `--no-setup`, into the folder this binary is in and, on macOS, where the app already is (no app installed: `--no-app`). The installer checks every file against the release's checksums, replaces the binary atomically and the app only once the new one is complete, closes and reopens the app. Then the agent restarts through the login service. `--to VERSION` installs a given release (older too); `--check` only says. A failed install is kept (`failed`) and shown in Settings. The app's button runs `quotavore update --yes` in its own process group with output to `update.log`, since the installer closes the app midway. The installer itself is checked against SHA256SUMS before it runs, and with the GitHub CLI signed in the attestation must be for this release's own tag, so an older release's files can't pass for a newer one.
- **`update.auto`** (off by default; a synced setting, so turning it on once turns it on for every machine): the agent's hourly tick installs a newer known release with `quotavore update --yes --no-restart` (at most one try per version per day), then asks the login service to restart it. Only where the agent runs as a login service, and not on Windows yet.
- **The plugin is updated too (0.10.8).** Claude Code checks a third-party marketplace only when the user turns auto-update on for it (`/plugin` › Marketplaces), and a marketplace can't turn that on itself. So when the plugin is behind (it says its version at each Claude Code start), `quotavore update` (and with it the app's button) runs Claude Code's own `claude plugin marketplace update quotavore` and `claude plugin update quotavore@quotavore` after installing, or on its own when only the plugin is behind. `claude` is found on PATH or where its installer puts it (`smarttrim::claude_bin`: the app and agent run with a short PATH), each step gets 2 minutes, and a failure only says what to do in `/plugin`. The new plugin loads at Claude Code's next start or `/reload-plugins`. With `update.auto` the agent does the same when only the plugin is behind, at most once a day per version (`plugin_tried` in `update.json`): the plugin reports its new version only once Claude Code restarts, so without the limit it would update again every hour.
- **The plugin follows Quotavore, synced copies included (0.10.10).** A plugin from the claude.ai
  account (`quotavore@synced`) only changes when claude.ai fetches the marketplace again; on
  2026-12-09 claude.ai's own sync of the marketplace still offered 0.10.8 after 0.10.9 was out, and
  only removing and re-adding the marketplace picked it up. Claude Code loads a plugin installed on
  the machine in place of a synced one with the same name, so `update_plugin` now adds the
  marketplace (`claude plugin marketplace add Igor-G/quotavore`) and installs
  `quotavore@quotavore` where they aren't there yet (it reads `claude plugin marketplace list --json`
  and `claude plugin list --json`), and updates them where they are. The agent does this whenever
  the plugin is behind the Quotavore installed here, `update.auto` or not: that's the version the
  user already chose, and nothing else would move a synced copy. It never goes past the Quotavore
  here (a plugin newer than its `quotavore` could ask it for things it doesn't know). The marketplace
  entry also carries `version` (equal to plugin.json's, which Claude Code reads first), in case
  claude.ai reads the version from the marketplace file alone.
- **macOS: load the agent again, don't just restart it.** A login item launchd loaded at login carries a launch constraint for the binary it was loaded with; after the binary is replaced, `launchctl kickstart -k` fails with `OS_REASON_CODESIGNING` and the agent stays down (found upgrading a Mac to 0.8.0; fixed in 0.8.1). So the installer, when it replaced the binary and won't run setup, unloads and loads the job again (`bootout` + `bootstrap`, retried while the old job goes away), in a process group of its own (`set -m`) so it survives when the agent being replaced is the one updating. `quotavore update` does the same (`service::reload`), and the agent's own update starts `quotavore agent reload` in a separate process group. From 0.8.3, `quotavore update` sets `QUOTAVORE_RELOADS` so the installer leaves the reload to it (once, not twice), and the installer closes the app with `pkill -a`: BSD `pkill` skips its own ancestors, and when the app's Update button starts the update, the app is one.
- **Checked end to end** with two Quotavore homes on one Mac over localhost: the remote learned a newer release from the main machine within seconds, the main machine stored the remote's plugin version, the remote's Claude Code notice named both, and `quotavore update --to 0.7.0` in a temporary home installed the published 0.7.0 over the new build.

## Disk space (`storage.rs`, `quotavore clean`, built 2026-12-07)

What Claude Code keeps under `~/.claude` grows with every session, and Quotavore's own data grew too (a spool that was never trimmed, a meter table taking thousands of rows a day).

**Quotavore tidies after itself** (`storage::hourly`, from the agent's hourly tick):
- **The spool** is moved aside to `meter.ndjson.1` once it's read to the end and over 1 MiB. Both offsets change in one transaction before the rename (put back if the rename fails). A status line that opened the old file just before the move still writes there, so the old file is read first on each pass and deleted after a minute without writes.
- **Once a day** (`tidy.json`): `raw_rate_limits` and `raw_prompt_cache` (written, never read) are cleared after 2 days. Meter rows older than 14 days are thinned to the last per machine, window and minute, plus each window's first. Readers use the max or min per window and a running max, so the climb survives. Only rows already shipped (rowid ≤ the ship watermark) are thinned on a machine that sends to a hub. VACUUM when whole pages are free or after a big clean-up (shrunk rows leave part-filled pages, not free ones: clearing the raw fields frees about a sixth of the file with a freelist of 0). Settings backups (`*.quotavore-backup-*`, `*.wmta-backup-*`) beyond the newest 3 per file go after 30 days; undo uses the journal, not these. The cleaning trash is emptied of entries over 7 days old.
- **The database stays small** (0.10.4, schema 14): no index that a longer `(session_id, …)` one already covers, and no `tool_results` rows (`tool_outputs` has the same sizes per call; the table stays, empty, so an older machine's batch still imports, and the hub drops those rows). Every connection sets `journal_size_limit` (4 MiB), and each upkeep ends with `wal_checkpoint(TRUNCATE)`: the write-ahead log had grown to tens of MB and never shrank. `VACUUM` runs when a tenth of the file is free (8 MiB or more), and then within the hour rather than at the next daily upkeep.
- **Old days fold into totals** (`history.detail_days`, 60 by default, 30 to 3650). In the daily upkeep, requests older than that become one row per machine, session, agent, UTC day and the columns readers group by (project, model, entrypoint, effort, sidechain, turn origin, fast, skill, MCP server and tool, version): tokens, cost and web counts summed, `req_id = 'day'`, `msg_id` the group's key, `turn_id` and `tools` dropped. Every total stays exact; counts of requests and per-request maxima over those days don't, and nothing reads them that far back (recommendations look 3 to 21 days back, fix tracking's baseline at most 60). Old `tool_calls`, `tool_outputs` and `filter_events` go. The folded row keeps its group's lowest rowid and a machine that ships folds only below each table's watermark, so it never sends a folded row and the main machine folds its own copy; a late row for a folded day (a long-offline machine's backlog) folds into the existing row. Only requests that have been in the database 8 days are folded (`SETTLE_DAYS`; each upkeep records the highest rowid in `tidy.json`): a batch sent again because its receipt was lost, which the relay keeps at most 7 days, meets the same rows unfolded and replaces them instead of adding to a folded one. `upsert_request` skips a request more than 30 days old whose session-day is already folded, so a transcript read again from the start (some upgrades do) doesn't count it twice. The newest row of each shipped table always stays: SQLite numbers new rows from it, and starting again below a machine's watermark would keep its new rows from ever being sent.
- **`storage.json`**, written hourly (and by the app after each look at Storage, so a clean shows at once; `save_summary`): the sizes (Claude Code's data, the left-over part, what could go with finished sessions, Quotavore's own) and the disk's free and total space. `about()` sends them sealed to the hub, which keeps them in `machines.storage` (schema 13) for the Machines page. Never paths. The fields added in 0.10.2 (`reclaimable`, `free`, `disk`) are null from older machines.

**Cleaning is the user's choice**, from `quotavore clean` or Settings › Storage. Each kind of leftover has a minimum age (unchanged for N days, `--days` to raise it):

| kind | what | days |
| --- | --- | --- |
| gone-folders | a project whose folder no longer exists, under home or a temp folder: the whole project folder, or all but `memory/` when that has files | 7 |
| tool-outputs | `<session>/tool-results` | 14 |
| checkpoints | `file-history/<session>`, aged by the session's last use | 14 |
| shell-snapshots | ones that can't belong to a running session | 7 |
| pasted-text | `paste-cache` | 30 |
| old-sessions | a whole session: transcript, its folder and checkpoints | 30 |

- **Never**: a running session (`sessions/<pid>.json`), a transcript Quotavore hasn't read to the end (`files.offset`; held and counted), anything outside those four folders (`allowed()`: projects, file-history, shell-snapshots, paste-cache, at least two levels down, no `..`), and skills, memory, settings, plugins, agents, commands, rules, CLAUDE.md, history, sessions, credentials, teams, output styles, hooks. Transcripts aren't rewritten (stripping duplicated tool results and images would save more, but risks a session Claude Code can't load).
- **The trash** is `~/.claude/.quotavore-trash/<id>/` (0700, same disk as the files, so a clean is a rename): `files/<n>`, `meta.json` and `moved.ndjson` (from, to, bytes). The list on screen is never trusted: a clean scans again. Undo moves back only what's still in the box and never over something that appeared since. Emptied after 7 days, or now with `--empty`. Not the system Trash: that would keep the space taken until emptied, and putting files back from it can't be exact.
- **Biggest sessions.** Every session is sized (transcript, subagents, tool outputs and the rest of its folder, checkpoints) and the 30 biggest listed, running ones too, since that's usually where the space is. One that has ended can be cleaned whatever its age (`clean_sessions`: looked up in a new scan, by id or its first 8+ characters). Held: running, changed in the last 10 minutes (it may be resuming), or not read to the end.
- **Finished sessions** (0.10.2): one not running, fully read, unused for 3+ days (`FINISHED_DAYS`) and 100 MB or more (`FINISHED_MIN_BYTES`) is listed first on the Storage page, and counts in what could go (`reclaimable_bytes`: the groups and these sessions, each file once, since a session's tool outputs and checkpoints may be leftovers too). Still cleaned one at a time: whether a session will be resumed is the user's call.
- **When the main screen speaks up** (`diskNote` in the app): a gigabyte or more could go, or the disk is nearly full (under 20 GB or a tenth free; `fs4::statvfs` on the disk `~/.claude` is on) and 100 MB could. A banner, after the limit warning and the update notice; closed, it waits until twice as much could go. Free space is the point: 4 GB matters on a full disk and not on an empty one, and most days nothing is worth cleaning (Claude Code deletes transcripts after 30 days itself).
- **Only locally.** Machines show each other sizes and session ids, never paths: `storage.json` carries the 15 biggest sessions, `plausible_summary` keeps only the numbers, a well-formed id and `running`, and the main machine adds titles and project names from its own database. No command over the hub or relay cleans anything.

## Review of 2026-12-22

What a full review changed, beyond single bugs:

- **Prices** are worked out where they're shown. The main machine prices the rows it receives from their tokens
  (a machine may run a version with an older price table), and migration 17 priced what was stored again. Folded
  days of a model whose price depends on the size of each prompt keep their cost: a sum can't be priced again.
- **Shell commands**: only the program is kept, plus the subcommand of a known list of tools (`SUBCOMMANDS`). Rows from
  older machines are cleaned on arrival, and migration 17 cleaned the stored ones. Hosts lose any `user:password@`.
- **The minute tick** works out the price of a point once, and writes the weekly summary only when it's going to send it.
- **Light on the machine**: what takes work and hardly changes is kept for a moment in the process that asked (`keep.rs`):
  the price of a point 10 minutes (or until the plan's limits change), past windows and a session's name and machine a
  minute, a session's tips 20 seconds. A partial index (`requests_main`) answers "how many requests did past sessions
  make" for the status line. The agent reads changed files at most every 2 seconds and sleeps in between instead of
  waking for each write. The menu bar icon is drawn again only when its numbers change, and the busy dot is animated by
  scaling and fading, which paints nothing again.
- **The popover opens with what it showed last** and refreshes behind it. Its page is kept 10 minutes after closing; after
  that it's freed, and loaded again when the pointer reaches the icon, so a click finds it ready. The numbers are worked
  out while the page loads, and never wait for the recommendations.
- **A broken config.json** is never saved over: it holds the pairing and its keys.
- **A fix is applied whole or not at all**; restoring over a file edited since keeps the edits in a backup.
- **Notifications off** for Quotavore in System Settings means off: `--notify` exits 3 and osascript isn't tried.
- **The popover** writes only what changed, keeps focus and selection across refreshes, and works from the keyboard. It isn't
  closed while a pairing code is valid. Anything deleted for good asks on a second, different button.
- **Left as they are**: a member waits up to 3 hours when the main machine is on but can't keep a socket to the relay (its
  data is late, not lost; knowing better would cost the relay a stored row per collection).
