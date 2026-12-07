<p align="center"><img src="brand/mark.svg" width="96" alt="Tokenhog"></p>

# Tokenhog

**Where are my Claude tokens going?**

Tokenhog tracks what your Claude subscription and Claude Code usage costs, shows how close you are to
your plan limits, and tells you what to change to spend less. It runs on your own machines, needs no
account and sends nothing to anyone unless you pair machines through the relay (end-to-end encrypted),
turn on smart trim, or let the plugin ask Claude Haiku about a subagent's task (through your own Claude
Code, about a task that is on its way to Claude anyway). The one exception: once a day your main machine
asks GitHub for the latest release number, with nothing about you in it (`tokenhog config update.check
off` stops it).

- **Plan meter with pace.** Your 5-hour and weekly limits in the menu bar, with a warning when you're
  on track to hit one before it resets.
- **Every session, every machine.** Cost per session, project, model, subagent, skill and MCP server,
  including headless (`claude -p`) and SDK runs. Other machines can send their usage to your main one.
- **Who used the limit.** Which sessions ate the current window, and which ones ate the windows that
  already reset.
- **Recommendations you can apply and undo.** Rules that find what costs tokens without earning them
  (oversized outputs, big contexts, expired caches, expensive models doing simple work, unused skills
  and MCP servers) with an estimated weekly saving. Every change is previewed, backed up and reversible.
- **Proof that a fix worked.** Each applied fix is measured against your own baseline, with a range,
  a verdict and checks that quality didn't drop.
- **Zero token cost.** Recommendations are rule-based and never call a model. The exceptions are
  smart trim, which asks Claude Haiku what to cut from a long conversation (about $0.002 a call) and
  is off until you turn it on, and the plugin's subagent checks below (a fraction of a cent each).

## How it's different

Most Claude usage trackers, like ccusage, read one machine's logs and add up the cost. Tokenhog
starts there and answers the questions that come next:

| | A typical usage tracker | Tokenhog |
|---|---|---|
| Which machines? | The one it runs on | All of them, merged into one plan meter, because your limits are per account, not per computer |
| Your limits | How much is used | Who used it, and whether you'll run out before the reset |
| What to change | Totals to read yourself | Fixes for your own usage, each with a weekly saving, a preview and an undo |
| Did it work? | Hard to tell | Each fix measured against your own baseline, with a verdict |
| Syncing machines | None, or a cloud account | End-to-end encrypted, no account, through a relay that can't read your data |

## Privacy

- Everything stays on your machines in a local SQLite database.
- Tokenhog reads Claude Code's local files and the status line feed. It never reads your credentials
  and never calls undocumented endpoints. From Claude Code's config it reads only your account's ID,
  to tell whether an invite is yours.
- No code, file contents or replies are stored. Of what you type, only your last prompt per session is
  kept, to name sessions in the app. It stays on the machine it was typed on;
  `tokenhog config collect_prompts off` turns it off.
- Besides numbers, Tokenhog keeps session titles, project folders, the paths of files Claude read or
  changed, the hosts it fetched, the program each shell command ran (not its arguments), and the
  names and short descriptions of skills and subagents. These go, sealed, to your main machine.
- Each machine also tells the main machine how much disk Claude Code and Tokenhog use there, and the
  sizes of its 15 biggest sessions (by session ID, which the main machine has already). Never which
  files, and the main machine can't clean anything there.
- No telemetry. Machines you pair talk to each other end-to-end encrypted: directly, or through a
  relay that only ever holds sealed batches it can't read (see below).
- One update check a day: your main machine (or a machine on its own) asks GitHub's API for the latest
  release, a plain request with no account, ID or usage in it. GitHub sees your IP address, as with any
  download. Your other machines learn the answer from the main one. `tokenhog config update.check off`
  turns it off.

## Install

**From Claude Code** (easiest, any system): type

```
/plugin install tokenhog --marketplace Igor-G/tokenhog
```

then ask Claude to "install Tokenhog". It says what will change, asks, and runs the installer below.
The plugin is installed from the latest release's tag, not from the `main` branch, so it only changes
when a new version is released.

**Every machine you sign in on:** at claude.ai, go to Customize > Plugins > Add > Add marketplace,
enter `Igor-G/tokenhog`, and turn on the Tokenhog plugin. Claude Code then picks it up on every computer
where you sign in with that claude.ai account (Claude Code 2.1.273 or later; not when it signs in with an
API key). On a machine that doesn't have Tokenhog yet, a new session says so once a day, and "install
Tokenhog" does the rest. It never installs anything without a yes, and it stays quiet in Cowork and
cloud sessions, which run in a VM rather than on your computer.

**What the plugin does in your sessions** (Claude Code 2.1.337 or later, with Tokenhog 0.6.2 or later
installed):

- **Each subagent on the model its task needs.** Once you turn routing on (apply the "Subagent lookups
  and research" recommendation in the app or with `tokenhog apply`, or `tokenhog config route.by_task
  on`), lookups and research move to your cheaper model when they start; building, fixing and
  reviewing stay where they are. Turned on once, it's on for every paired machine (0.7 or later). When the rules can't tell
  what a task is, Claude Haiku reads its description and the start of the task and says
  (`route.haiku`). Nothing is ever moved to a pricier model.
- **Forks of big conversations.** A fork starts with a copy of the whole conversation and runs on your
  main model. Above 50k tokens (`route.fork_min_tokens`) the plugin asks whether to start a fresh
  subagent with a short briefing written from the conversation instead (`route.fork`: ask, summary,
  fresh or copy). Fresh subagents then get routed like any other.

Team and Enterprise sign-ins that only allow approved plugin code skip these two; the rest of the
plugin works the same.

**Organisations** (Team or Enterprise): an Owner can make the plugin available to members, or install
it for them by default, under Organization settings > Plugins & skills. It can also be set through
Claude Code's managed settings (`extraKnownMarketplaces` and `enabledPlugins`).

**macOS and Linux**, one line in a terminal:

```sh
curl -fsSL https://github.com/Igor-G/tokenhog/releases/latest/download/install.sh | sh
```

It installs the `tokenhog` command line in `~/.local/bin` and, on macOS, the menu bar app. Every
download is checked against the release's checksums (and, with the GitHub CLI signed in, against
GitHub's build attestation) before anything is installed. Then it asks before it sets anything up:

1. Claude Code's status line runs tokenhog to read your plan limits. Your `~/.claude/settings.json` is
   backed up first, and a status line you already have keeps working.
2. A small background agent starts at login. It backfills your history once, then follows new
   activity as it happens, at around 0% CPU and a few MB of memory.

Options go after `sh -s --`: `--yes` sets up without asking, `--no-setup` only installs the files,
`--no-app` skips the menu bar app. Run it as yourself, not with `sudo`: it sets Tokenhog up for the user
who runs it, so under `sudo` it stops unless you pass `--allow-root`. Root on its own (in a container
or sandbox) is fine.

**Windows** (builds, but not yet tested on real Windows machines): download
`tokenhog-x86_64-pc-windows-msvc.zip` and `SHA256SUMS` from
[Releases](https://github.com/Igor-G/tokenhog/releases) into one folder, and check the zip in
PowerShell there. It should print `True`:

```powershell
$f = 'tokenhog-x86_64-pc-windows-msvc.zip'
(Get-FileHash $f).Hash -eq (Select-String -SimpleMatch $f SHA256SUMS).Line.Split(' ')[0]
```

Then unzip it, put `tokenhog.exe` on your PATH, and run `tokenhog setup` and `tokenhog agent install`.

**Manual download (macOS):** `Tokenhog-macos.dmg` is on the releases page too. The app isn't
notarized by Apple yet, so the first time you open a downloaded copy, macOS asks you to allow it in
System Settings › Privacy & Security. The install script doesn't run into this.

### From source

You need a recent stable [Rust](https://rustup.rs) toolchain. Use stable, not nightly: on nightly, a
dependency (curve25519-dalek 4.1.3) can pick a backend with a known miscomputation (RUSTSEC-2026-0620).

```sh
cargo install --locked --git https://github.com/Igor-G/tokenhog --tag v0.9.0 tokenhog
tokenhog setup && tokenhog agent install

# menu bar app (macOS)
cargo install tauri-cli --version "^2"
git clone https://github.com/Igor-G/tokenhog && cd tokenhog/crates/tokenhog-app
cargo tauri build --bundles app
cp -R ../../target/release/bundle/macos/Tokenhog.app /Applications/
```

### Update

`tokenhog update` installs the newest release the same way the installer does (every file checked
against the release's checksums), keeps your data and settings, and restarts the agent. The app has an
**Update** button when a new version is out, and in Claude Code with the plugin, "update Tokenhog" does
the same after asking. `tokenhog update --check` only says whether there's a newer one.

**Every machine at once:** turn on *Update automatically* in the app's Settings (or `tokenhog config
update.auto on`). Like every setting, it follows the main machine, so each paired machine then installs
new releases by itself within a day. It's off by default.

**The plugin** updates through Claude Code: `/plugin` (or `claude plugin update tokenhog@tokenhog`),
then restart Claude Code. Tokenhog can't do that part for you.

**Which machine runs what:** the app's Machines page shows each machine's Tokenhog, plugin and Claude
Code versions, and says what's out of date there and how to update it. A machine that's behind also
hears it once in Claude Code when a session starts there. Machines report their plugin version from
Tokenhog 0.8 on.

### Uninstall

```sh
tokenhog agent uninstall    # stop the agent and remove it from login items
tokenhog unsetup            # restore your previous status line
rm ~/.local/bin/tokenhog; rm -rf /Applications/Tokenhog.app   # or ~/Applications
```

Your data stays in `~/Library/Application Support/tokenhog` (macOS) or `~/.local/share/tokenhog`
(Linux) until you delete it. Fixes you applied can be undone first with `tokenhog undo`.

## Use

```sh
tokenhog report               # what was collected, by session, project and model
tokenhog advise               # recommendations, with an estimated weekly saving each
tokenhog apply 1 --dry-run    # show exactly what a fix would change
tokenhog apply 1              # apply it (backed up and journaled)
tokenhog applied              # what's applied, and whether it paid off
tokenhog undo                 # revert the most recent fix
tokenhog subagents            # what subagents did and what they cost
tokenhog week                 # a short summary of last week
tokenhog alerts on            # warn before a plan limit runs out
tokenhog clean                # what Claude Code keeps on disk, and what's left over
```

`tokenhog --help` lists everything.

### Disk space

Claude Code keeps every session's transcript, the tool outputs it saved beside it, edit checkpoints,
shell snapshots and pasted text. Some of it outlives what it's for: checkpoints of sessions that
ended weeks ago, snapshots of shells that didn't exit cleanly, whole sessions of temporary folders and
removed worktrees. `tokenhog clean` (or Settings › Storage in the app) shows how much of each there is
and what it's for. Nothing is deleted until you pick it:

```sh
tokenhog clean leftovers      # everything left over (not whole sessions)
tokenhog clean checkpoints    # one kind; --days 30 for older ones only
tokenhog clean old-sessions   # whole sessions unused for 30 days: they can't be resumed after
tokenhog clean sessions       # the biggest sessions: transcript, subagents, tool outputs, checkpoints
tokenhog clean session 3f2a9c1e  # one session that has ended, whatever its age
tokenhog clean --undo         # put the last clean back
tokenhog clean --empty        # free the space now
```

The biggest sessions are usually the ones in use: a long session with many subagents can take
gigabytes. A running session can't be cleaned, since Claude Code is still writing to it; once it has
ended (and 10 minutes have passed), it can. The app shows other machines' biggest sessions too, but
cleaning only happens on the machine itself.

What you clean waits 7 days in `~/.claude/.tokenhog-trash`, then it's deleted; until then
`--undo` puts it back. Tokenhog never touches a running session, anything changed in the last week,
a transcript it hasn't finished reading, or your skills, memory, settings, plugins, agents, commands
and history. Your usage stays in Tokenhog after a session is cleaned. Claude Code deletes old
transcripts itself after `cleanupPeriodDays` (30 by default); Tokenhog shows that setting but doesn't
change it.

Tokenhog tidies its own data once a day: readings of the plan meter older than two weeks are thinned
to one a minute, the database is compacted when that frees space, and only its 3 newest backups of
`settings.json` are kept beyond a month.

### More than one machine

On the main machine, open the app's Settings › Machines › **Create code** (or run `tokenhog hub pair`).
It shows a short code like `K7QM-4TZP`, valid for 15 minutes and one use.

On the other machine, on the same network, ask Claude Code (with the plugin above) to
"join Tokenhog with code K7QM-4TZP". Or, with Tokenhog installed:

```sh
tokenhog join K7QM-4TZP --install-agent
```

Another Mac can also type the code into its own app (Settings › Machines › Send this Mac's usage to
another machine).

The other machine finds the main one with a local network broadcast. The code itself never crosses
the network: both sides prove they know it (SPAKE2), so someone listening can't learn it. Each address
gets three tries and ten wrong guesses in all cancel it. If the broadcast doesn't get through
(separate subnets, a firewall), use the full join line the main machine also shows:
`tokenhog join 'tokenhog://…' --install-agent`, or `--host <address>` over a VPN. On different
networks, turn on the relay (below). `tokenhog doctor` checks connectivity and says what to fix.

**Settings follow the main machine** (0.7 or later on both). A machine that joins takes on the main
machine's settings. After that, a setting changed on any machine (in the app, with `tokenhog config`, or
by answering the plugin's fork question with "always") reaches the main machine with that machine's
next batch, and every other machine with its next reply from the main one: within a minute on the same
network, and through the relay when that machine next has something to send, or within 6 hours. If two
machines change the same setting, the later change wins. Only Tokenhog's own settings travel, never
Claude Code's, and never `collect_prompts`: whether a machine keeps prompts is decided on that machine.

### Machines on other networks: the relay

```sh
tokenhog relay enable     # on the main machine
```

This creates a mailbox on [relay.tokenhog.dev](https://github.com/Igor-G/tokenhog-relay), a small
open-source service on Cloudflare. Paired machines then send there first, at most every 30
minutes, and the main machine collects whenever it's awake. Nothing needs to be reachable: no ports, no tunnel.

- **What the relay sees:** sealed batches, a mailbox id that says nothing about you, each machine's random id, sizes and
  times. Batches are encrypted with each machine's own key before they leave it, and the relay
  holds only hashes of the keys that let a machine send or the main machine collect. It can't
  read your usage, and it can't add to it.
- **What it keeps:** a batch until the main machine collects it, at most 7 days. Each machine may
  have 1 MB waiting; beyond that it keeps the data itself until there's room. If a batch is
  dropped after 7 days, the machine sends that data again: nothing is skipped. A machine that
  can reach the main machine directly sends there when the relay can't take a batch.
- **Limits, so nobody can take it down for everyone:** creating a mailbox costs your machine a few
  seconds of work (a proof of work), and each mailbox has a daily allowance that ordinary use stays
  far below. When the relay says to wait, machines keep their data and send it later. A mailbox with
  no paired machine after 48 hours, or that never received anything in 14 days, is deleted. The
  full list is in the [relay's README](https://github.com/Igor-G/tokenhog-relay#limits).
- **Pairing across the internet:** with a relay, codes get a number in front, like
  `42-K7QM-4TZP`, and work from any network for 10 minutes. Only the number reaches the relay;
  the code itself is still checked with SPAKE2 between the two machines. A machine that pairs
  this way sends its last 3 days, not its whole history.
- **Your own relay:** `tokenhog relay enable --url https://relay.example.com`, with the relay from
  [tokenhog-relay](https://github.com/Igor-G/tokenhog-relay) on your own Cloudflare account (the
  free plan is enough). A machine joining with a code then needs `--relay` with the same address.

`tokenhog relay` shows what this machine uses; `tokenhog relay disable` deletes the mailbox.

### New machines join by themselves: the invite

Turn the relay on once, on the main machine (Settings › Machines › Connect my machines anywhere,
or `tokenhog relay enable`). That also writes the invite, `Downloads/tokenhog-invite.zip`.

Upload that file on claude.ai (Customize › Skills › Upload a skill), and add the Tokenhog plugin
there too (Customize › Plugins › Add marketplace: `Igor-G/tokenhog`). Claude Code brings both to
every machine you sign in on. On a new machine, Claude Code suggests installing Tokenhog; once it's
installed, it joins your main machine by itself. Where Tokenhog is already installed, it joins
within minutes. The main machine ticks off the upload when the skill reaches it, and deletes the
file.

There's no API to add a skill to a claude.ai account for you (Claude Code only downloads them), so
the upload is the one step Tokenhog can't do.

- **Joins by itself, and says so.** A machine joins only with an invite for the Claude account it's
  signed in with, shows a notification, and its next Claude Code session says where it sends; the
  app shows it too. Whoever writes an invite picks where it sends, so someone who can put a skill
  on your account (an organisation's admin) could point a machine at theirs. If you see a join you
  didn't expect, `tokenhog leave` on that machine stops it and keeps it from joining again.
- **What the invite can do:** let a machine ask to join, nothing more. Requests and answers are
  sealed to the two machines; the relay can't read them, and a machine that joined can only send,
  never read. Keep the skill to yourself all the same: anyone with it could add a machine (at most
  5 a day, and you get a notification).
- `tokenhog hub invite` shows who joined lately; `--new` replaces the invite, `--off` ends it.
  `tokenhog hub forget <name>` removes a machine; `tokenhog leave` on a machine stops it sending.
- Not signed in to claude.ai there? `tokenhog hub invite --text` prints the invite, and
  `tokenhog join '<invite>'` uses it.

### Containers and sandboxes

Sessions in Claude Code's own sandbox (`/sandbox`) or auto mode are already counted: they write to
the usual `~/.claude`. So are [ClaudeBox](https://github.com/RchGrav/claudebox) sessions, which
Tokenhog finds in `~/.claudebox` on its own.

A dev container or Docker container keeps its transcripts inside, out of sight. To count them,
share only the transcripts folder with the host by adding this to `devcontainer.json` (the user is
`node` in Anthropic's reference container; change the target path for another user):

```jsonc
"initializeCommand": "mkdir -p \"${localEnv:HOME}${localEnv:USERPROFILE}/.tokenhog/containers/${localWorkspaceFolderBasename}\"",
"mounts": [
  "source=${localEnv:HOME}${localEnv:USERPROFILE}/.tokenhog/containers/${localWorkspaceFolderBasename},target=/home/node/.claude/projects,type=bind"
]
```

For `docker run`, the same is `-v ~/.tokenhog/containers/NAME:/home/node/.claude/projects`.
The container's login and settings stay inside it, and it can't see your other conversations.
Tokenhog reads every folder under `~/.tokenhog/containers`, and doesn't follow symlinks there, so
a container can't point it at other files. A session copied into `~/.claude` as well (for example
by `devc sync`) is counted once. For any other folder of transcripts, list the Claude config
folders in `claude_dirs` in Tokenhog's `config.json`.

Machines off your network (cloud sandboxes, Codespaces, a server elsewhere) can send through the
relay below.

### Optional hooks

Two recommendations install Claude Code hooks when they're worth it on your data. Both are opt-in
through `tokenhog apply`, and both can be undone:

- **Output filter** (`tokenhog filter`): shortens long shell output (colour codes, progress bars,
  repeated lines, passing tests) before it enters the conversation. The full output is kept on disk.
- **Cold-cache check** (`tokenhog coldcache`): when you come back to a large conversation after its
  cache expired, it suggests compacting first and shows what sending it as is would cost.

## Settings

Every threshold and rule can be changed:

```sh
tokenhog config                         # list all settings
tokenhog config coldtrim                # one section
tokenhog config guard.near_pct 85       # change a value
tokenhog config guard.near_pct --reset  # back to the default
tokenhog hide big-context               # hide a recommendation
```

The app has the same settings under the sliders icon. With more than one machine, a change on any of
them reaches the others (see [More than one machine](#more-than-one-machine)).

## Platforms

| | macOS | Linux | Windows |
|---|---|---|---|
| Command line and agent | ✓ | builds; not yet tested on real machines | builds; not yet tested on real machines |
| Menu bar app | ✓ | later | later |

## Project layout

```
crates/tokenhog-core   parsing, cost model, recommendations, tracking (shared)
crates/tokenhog        command line, agent and hub
crates/tokenhog-app    menu bar app (Tauri 2, plain HTML/CSS/JS)
tests/e2e.sh           two-machine end-to-end test
DESIGN.md              how it works and why
```

## Development

```sh
cargo test                                   # unit tests (command line, agent, core)
cargo build -p tokenhog-app                  # the menu bar app (needs a webview toolkit on Linux)
cargo build --release -p tokenhog && tests/e2e.sh   # end-to-end: pairing, shipping, attacks (macOS, needs jq; runs its own agents)
```

The end-to-end test runs two isolated "machines" on one computer, each with its own data directory
and Claude config, and never touches your real ones.

## Disclaimer

Tokenhog is an independent project and is not affiliated with or endorsed by Anthropic. Claude and
Claude Code are trademarks of Anthropic. Costs are estimated from list prices and plan meter readings;
they are not an invoice.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT)
at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this
project by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any
additional terms or conditions.
