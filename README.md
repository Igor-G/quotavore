<p align="center"><img src="brand/mark.svg" width="96" alt="Quotavore"></p>

# Quotavore

**Where are my Claude tokens going?**

<p align="center"><img src="docs/screenshot.png" width="760" alt="The Quotavore menu bar app: the 5-hour and weekly limits with their pace, a free limit reset waiting to be used, the sessions working now on two machines, and which sessions used the current 5-hour window"><br><sub>The menu bar app, with example data.</sub></p>

Quotavore tracks what your Claude subscription and Claude Code usage costs, shows how close you are to
your plan limits, and tells you what to change to spend less. It runs on your own machines, needs no
account and sends nothing to anyone unless you pair machines through the relay (end-to-end encrypted),
turn on smart trim, or let the plugin ask Claude Haiku about a subagent's task (through your own Claude
Code, about a task that is on its way to Claude anyway). The one exception: once a day your main machine
asks GitHub for the latest release number, with nothing about you in it (`quotavore config update.check
off` stops it).

- **Plan meter with pace.** Your 5-hour and weekly limits in the menu bar, with a warning when you're
  on track to hit one before it resets. When your plan changes mid-window (say Max to Ultra), the meter
  follows the new limits from the first response that shows them.
- **Every session, every machine.** Cost per session, project, model, subagent, skill and MCP server,
  including headless (`claude -p`) and SDK runs. Other machines can send their usage to your main one.
- **Who used the limit.** Which sessions ate the current window, and which ones ate the windows that
  already reset.
- **Anthropic's offers, before they run out.** Extra usage for a while, a free limit reset: a notification
  when one appears, when a reset is worth using, and before it ends.
- **Recommendations you can apply and undo.** Rules that find what costs tokens without earning them
  (oversized outputs, big contexts, expired caches, expensive models doing simple work, unused skills
  and MCP servers) with an estimated weekly saving. Every change is previewed, backed up and reversible.
- **Proof that a fix worked.** Each applied fix is measured against your own baseline, with a range,
  a verdict and checks that quality didn't drop.
- **Zero token cost.** Recommendations are rule-based and never call a model. The exceptions are
  smart trim, which asks Claude Haiku what to cut from a long conversation (about $0.002 a call) and
  is off until you turn it on, and the plugin's subagent checks below (a fraction of a cent each).

## How it's different

Most Claude usage trackers, like ccusage, read one machine's logs and add up the cost. Quotavore
starts there and answers the questions that come next:

| | A typical usage tracker | Quotavore |
|---|---|---|
| Which machines? | The one it runs on | All of them, merged into one plan meter, because your limits are per account, not per computer |
| Your limits | How much is used | Who used it, and whether you'll run out before the reset |
| What to change | Totals to read yourself | Fixes for your own usage, each with a weekly saving, a preview and an undo |
| Did it work? | Hard to tell | Each fix measured against your own baseline, with a verdict |
| Syncing machines | None, or a cloud account | End-to-end encrypted, no account, through a relay that can't read your data |

## Privacy

- Everything stays on your machines in a local SQLite database.
- Quotavore reads Claude Code's local files and the status line feed. It never reads your credentials
  and never calls undocumented endpoints. From Claude Code's config it reads only your account's ID,
  to tell whether an invite is yours, and the notices about temporary offers (extra usage, a free limit reset).
- No code, file contents or replies are stored. Of what you type, only your last prompt per session is
  kept, to name sessions in the app. It stays on the machine it was typed on;
  `quotavore config collect_prompts off` turns it off.
- Besides numbers, Quotavore keeps session titles, project folders, git branch names, the paths of files Claude read or
  changed, the hosts it fetched, the program each shell command ran (not its arguments), and the
  names and short descriptions of skills and subagents. These go, sealed, to your main machine.
- Two savings keep text, on the machine it came from only, in files only you can read: the full output
  of a command whose output was trimmed (two days), and the outputs taken out of a session's trimmed
  copy (until the copy is gone or unused for a month).
- Each machine also tells the main machine how much disk Claude Code and Quotavore use there, and the
  sizes of its 15 biggest sessions (by session ID, which the main machine has already). Never which
  files, and the main machine can't clean anything there.
- No telemetry. Machines you pair talk to each other end-to-end encrypted: directly, or through a
  relay that only ever holds sealed batches it can't read (see below).
- One update check a day: your main machine (or a machine on its own) asks GitHub's API for the latest
  release, a plain request with no account, ID or usage in it. GitHub sees your IP address, as with any
  download. Your other machines learn the answer from the main one. `quotavore config update.check off`
  turns it off.

## Install

**From Claude Code** (easiest, any system): type

```
/plugin install quotavore --marketplace Igor-G/quotavore
```

then ask Claude to "install Quotavore". It says what will change, asks, and runs the installer below.
The plugin is installed from the latest release's tag, not from the `main` branch, so it only changes
when a new version is released.

**Every machine you sign in on:** at claude.ai, go to Customize > Plugins > Add > Add marketplace,
enter `Igor-G/quotavore`, and turn on the Quotavore plugin. Claude Code then picks it up on every computer
where you sign in with that claude.ai account (Claude Code 2.1.273 or later; not when it signs in with an
API key). On a machine that doesn't have Quotavore yet, each new session asks whether to install it,
until you say yes or "don't ask again" (older Claude Code versions show a one-line suggestion instead,
and "install Quotavore" does the rest). It never installs anything without a yes, and it stays quiet in
Cowork and cloud sessions, which run in a VM rather than on your computer.

**What the plugin does in your sessions** (Claude Code 2.1.337 or later, with Quotavore 0.6.2 or later
installed):

- **Each subagent on the model its task needs.** Once you turn routing on (apply the "Subagent lookups
  and research" recommendation in the app or with `quotavore apply`, or `quotavore config route.by_task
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
curl -fsSL https://github.com/Igor-G/quotavore/releases/latest/download/install.sh | sh
```

It installs the `quotavore` command line in `~/.local/bin` and, on macOS, the menu bar app. Every
download is checked against the release's checksums (and, with the GitHub CLI signed in, against
GitHub's build attestation) before anything is installed. Then it asks before it sets anything up:

1. Claude Code's status line runs quotavore to read your plan limits. Your `~/.claude/settings.json` is
   backed up first, and a status line you already have keeps working.
2. A small background agent starts at login. It backfills your history once, then follows new
   activity as it happens, at around 0% CPU and a few MB of memory.

Options go after `sh -s --`: `--yes` sets up without asking, `--no-setup` only installs the files,
`--no-app` skips the menu bar app. Run it as yourself, not with `sudo`: it sets Quotavore up for the user
who runs it, so under `sudo` it stops unless you pass `--allow-root`. Root on its own (in a container
or sandbox) is fine.

**Windows** (builds, but not yet tested on real Windows machines): download
`quotavore-x86_64-pc-windows-msvc.zip` and `SHA256SUMS` from
[Releases](https://github.com/Igor-G/quotavore/releases) into one folder, and check the zip in
PowerShell there. It should print `True`:

```powershell
$f = 'quotavore-x86_64-pc-windows-msvc.zip'
(Get-FileHash $f).Hash -eq (Select-String -SimpleMatch $f SHA256SUMS).Line.Split(' ')[0]
```

Then unzip it, put `quotavore.exe` on your PATH, and run `quotavore setup` and `quotavore agent install`.

**Manual download (macOS):** `Quotavore-macos.dmg` is on the releases page too. It holds the menu bar
app only, which needs the command line the install script brings. The app isn't
notarized by Apple yet, so the first time you open a downloaded copy, macOS asks you to allow it in
System Settings › Privacy & Security. The install script doesn't run into this.

### From source

You need a recent stable [Rust](https://rustup.rs) toolchain. Use stable, not nightly: on nightly, a
dependency (curve25519-dalek 4.1.3) can pick a backend with a known miscomputation (RUSTSEC-2026-0620).

```sh
cargo install --locked --git https://github.com/Igor-G/quotavore --tag v0.10.20 quotavore
quotavore setup && quotavore agent install

# menu bar app (macOS)
cargo install tauri-cli --version "^2"
git clone https://github.com/Igor-G/quotavore && cd quotavore/crates/quotavore-app
cargo tauri build --bundles app
cp -R ../../target/release/bundle/macos/Quotavore.app /Applications/
```

### Update

`quotavore update` installs the newest release the same way the installer does (every file checked
against the release's checksums), keeps your data and settings, and restarts the agent. The app has an
**Update** button when a new version is out, and in Claude Code with the plugin, "update Quotavore" does
the same after asking. `quotavore update --check` only says whether there's a newer one.

**Other machines, from the main one:** on the app's Machines page, **Update** next to a machine that's
behind installs the new release there, and **Update all** does every machine behind, this one included
(or `quotavore hub update <name>` / `--all`). The machine installs it as soon as it next hears from the
main machine: within a minute on the same network, within the hour through the relay. If it can't (its
agent isn't a login service, or it runs Windows), the Machines page says why. This needs 0.10.12 or
later on that machine; an older one needs `quotavore update` there once.

**Every machine, always:** turn on *Update automatically* in the app's Settings (or `quotavore config
update.auto on`). Like every setting, it follows the main machine, so each paired machine then installs
new releases by itself within a day. It's off by default.

**The plugin** follows the Quotavore installed on each machine, by itself: when it falls behind,
Quotavore's agent updates it within the hour with Claude Code's own commands (`quotavore update` and the
app's Update button do it at once), and Claude Code uses it from its next start. A plugin that came
from your claude.ai account only changes when claude.ai fetches the marketplace again, so on a machine
with Quotavore, Quotavore installs its own copy of the plugin from the marketplace, which Claude Code
loads in place of the synced one and Quotavore keeps current. On machines without Quotavore, the copy
on claude.ai is what runs: to bring it up to date, remove the quotavore marketplace on claude.ai's
Plugins page and add `Igor-G/quotavore` again.

**Which machine runs what:** the app's Machines page shows each machine's Quotavore, plugin and Claude
Code versions, and says what's out of date there and how to update it. A machine that's behind also
hears it once in Claude Code when a session starts there. Machines report their plugin version from
Quotavore 0.8 on.

### Uninstall

```sh
quotavore undo               # optional: fixes you applied, the latest first; repeat for more
quotavore leave              # only if this machine sends to another one
quotavore relay disable      # only if you turned the relay on: it deletes the mailbox
quotavore agent uninstall    # stop the agent and remove it from login items
quotavore unsetup            # restore your previous status line and take out Quotavore's hooks
rm ~/.local/bin/quotavore
```

Then quit the menu bar app (right-click its icon) and delete `Quotavore.app` from `/Applications` or
`~/Applications`, and remove the plugin in Claude Code with `/plugin`. Your data stays in
`~/Library/Application Support/quotavore` (macOS) or `~/.local/share/quotavore` (Linux) until you
delete it, and what you cleaned in `~/.claude/.quotavore-trash`.

## Use

```sh
quotavore report               # what was collected, by session, project and model
quotavore advise               # recommendations, with an estimated weekly saving each
quotavore apply 1 --dry-run    # show exactly what a fix would change
quotavore apply 1              # apply it (backed up and journaled)
quotavore applied              # what's applied, and whether it paid off
quotavore undo                 # revert the most recent fix
quotavore subagents            # what subagents did and what they cost
quotavore week                 # a short summary of last week
quotavore alerts on            # warn before a plan limit runs out
quotavore offers               # Anthropic's temporary offers, and how to use them
quotavore config guard.offers off  # no notifications about them
quotavore clean                # what Claude Code keeps on disk, and what's left over
```

`quotavore --help` lists everything.

### Disk space

Claude Code keeps every session's transcript, the tool outputs it saved beside it, edit checkpoints,
shell snapshots and pasted text. Some of it outlives what it's for: checkpoints of sessions that
ended weeks ago, snapshots of shells that didn't exit cleanly, whole sessions of temporary folders and
removed worktrees. `quotavore clean` (or Settings › Storage in the app) shows how much of each there is
and what it's for, the big sessions you haven't used for 3 days or more, and the disk's free space.
The app's main screen mentions it only when it's worth a look: a gigabyte or more could go, or the
disk is nearly full. Nothing is deleted until you pick it:

```sh
quotavore clean leftovers      # everything left over (not whole sessions)
quotavore clean checkpoints    # one kind; --days 30 for older ones only
quotavore clean old-sessions   # whole sessions unused for 30 days: they can't be resumed after
quotavore clean sessions       # the biggest sessions: transcript, subagents, tool outputs, checkpoints
quotavore clean session 3f2a9c1e  # one session that has ended, whatever its age
quotavore clean --undo         # put the last clean back
quotavore clean --empty        # free the space now
```

The biggest sessions are usually the ones in use: a long session with many subagents can take
gigabytes. A running session can't be cleaned, since Claude Code is still writing to it; once it has
ended (and 10 minutes have passed), it can. The app shows other machines' biggest sessions too, but
cleaning only happens on the machine itself.

What you clean waits 7 days in `~/.claude/.quotavore-trash`, then it's deleted; until then
`--undo` puts it back. Quotavore never touches a running session, a transcript it hasn't finished reading, or your skills, memory, settings, plugins, agents, commands
and history. Your usage stays in Quotavore after a session is cleaned. Claude Code deletes old
transcripts itself after `cleanupPeriodDays` (30 by default); Quotavore shows that setting but doesn't
change it.

Quotavore tidies its own data once a day: readings of the plan meter older than two weeks are thinned
to one a minute, the database is compacted when that frees space, and only its 3 newest backups of
`settings.json` are kept beyond a month.

### More than one machine

On the main machine, open the app's Settings › Machines › **Create code** (or run `quotavore hub pair`).
It shows a short code like `K7QM-4TZP`, valid for 15 minutes and one use.

On the other machine, on the same network, ask Claude Code (with the plugin above) to
"join Quotavore with code K7QM-4TZP". Or, with Quotavore installed:

```sh
quotavore join K7QM-4TZP --install-agent
```

Another Mac can also type the code into its own app (Settings › Machines › Send this Mac's usage to
another machine).

The other machine finds the main one with a local network broadcast. The code itself never crosses
the network: both sides prove they know it (SPAKE2), so someone listening can't learn it. Each address
gets three tries and ten wrong guesses in all cancel it. If the broadcast doesn't get through
(separate subnets, a firewall), use the full join line the main machine also shows:
`quotavore join 'quotavore://…' --install-agent`, or `--host <address>` over a VPN. On different
networks, turn on the relay (below). `quotavore doctor` checks connectivity and says what to fix.

**Settings follow the main machine** (0.7 or later on both). A machine that joins takes on the main
machine's settings. After that, a setting changed on any machine (in the app, with `quotavore config`, or
by answering the plugin's fork question with "always") reaches the main machine with that machine's
next batch, and every other machine with its next reply from the main one: within a minute on the same
network, and through the relay when that machine next has something to send, or within the hour. If two
machines change the same setting, the later change wins. Only Quotavore's own settings travel, never
Claude Code's, and never `collect_prompts`: whether a machine keeps prompts is decided on that machine.
Five go one way only, from the main machine to the others: `auto_apply`, `smarttrim.enabled`,
`smarttrim.max_per_day`, `update.auto` and `history.detail_days`. Changed on another machine, they hold
there alone.

### Machines on other networks: the relay

```sh
quotavore relay enable     # on the main machine
```

This creates a mailbox on [relay.quotavore.com](https://github.com/Igor-G/quotavore-relay), a small
open-source service on Cloudflare. Paired machines then send there first: a new Claude Code session
shows on the main machine within a minute or two, everything else every 10 minutes (less often late
on a busy day, to stay within the relay's daily allowance), and the main machine collects whenever it's awake. Nothing needs to be reachable: no ports, no tunnel.

- **What the relay sees:** sealed batches, a mailbox id that says nothing about you, each machine's random id, sizes and
  times, and, like any server, the address each request comes from. Batches are encrypted with each machine's own key before they leave it, and the relay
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
  full list is in the [relay's README](https://github.com/Igor-G/quotavore-relay#limits).
- **Pairing across the internet:** with a relay, codes get a number in front, like
  `42-K7QM-4TZP`, and work from any network for 10 minutes. Only the number reaches the relay;
  the code itself is still checked with SPAKE2 between the two machines. A machine that pairs
  this way sends its last 3 days, not its whole history.
- **Your own relay:** `quotavore relay enable --url https://relay.example.com`, with the relay from
  [quotavore-relay](https://github.com/Igor-G/quotavore-relay) on your own Cloudflare account (the
  free plan is enough). A machine joining with a code then needs `--relay` with the same address.

`quotavore relay` shows what this machine uses; `quotavore relay disable` deletes the mailbox.

### New machines join by themselves: the invite

Turn the relay on once, on the main machine (Settings › Machines › Connect my machines anywhere,
or `quotavore relay enable`). That also writes the invite, `Downloads/quotavore-invite.zip`.

Upload that file on claude.ai (Plugins in the sidebar › Add › Upload plugin; where the sidebar shows
Customize instead, Customize › Skills › + › Create skill › Upload a skill), check the skill is switched
on, and add the Quotavore plugin there too (Plugins, then add the marketplace `Igor-G/quotavore`). Claude Code brings both to
every machine you sign in on. On a new machine, Claude Code asks whether to install Quotavore; once
it's installed, it joins your main machine by itself. [The guide](https://quotavore.com/guides/track-claude-code-usage-across-machines/#invite)
shows how claude.ai's Plugins page looks once both are there. Where Quotavore is already installed, it joins
within minutes. The main machine ticks off the upload when the skill reaches it, and deletes the
file.

There's no API to add a skill to a claude.ai account for you (Claude Code only downloads them), so
the upload is the one step Quotavore can't do.

- **Joins by itself, and says so.** A machine joins only with an invite for the Claude account it's
  signed in with, shows a notification, and its next Claude Code session says where it sends; the
  app shows it too. Whoever writes an invite picks where it sends, so someone who can put a skill
  on your account (an organisation's admin) could point a machine at theirs. If you see a join you
  didn't expect, `quotavore leave` on that machine stops it and keeps it from joining again.
- **What the invite can do:** let a machine ask to join, nothing more. Requests and answers are
  sealed to the two machines; the relay can't read them. A machine that joined sends its usage and
  never sees yours or another machine's. It does share settings with the main machine, except the
  ones only the main machine decides (above). Keep the skill to yourself all the same: anyone with it could add a machine (at most
  5 a day, and you get a notification).
- `quotavore hub invite` shows who joined lately; `--new` replaces the invite, `--off` ends it.
  `quotavore hub forget <name>` removes a machine, `quotavore hub rename <name> <new-name>` renames
  one (also on the app's Machines page); `quotavore leave` on a machine stops it sending.
- Not signed in to claude.ai there? `quotavore hub invite --text` prints the invite, and
  `quotavore join '<invite>'` uses it.

### Containers and sandboxes

Sessions in Claude Code's own sandbox (`/sandbox`) or auto mode are already counted: they write to
the usual `~/.claude`. So are [ClaudeBox](https://github.com/RchGrav/claudebox) sessions, which
Quotavore finds in `~/.claudebox` on its own.

A dev container or Docker container keeps its transcripts inside, out of sight. To count them,
share only the transcripts folder with the host by adding this to `devcontainer.json` (the user is
`node` in Anthropic's reference container; change the target path for another user):

```jsonc
"initializeCommand": "mkdir -p \"${localEnv:HOME}${localEnv:USERPROFILE}/.quotavore/containers/${localWorkspaceFolderBasename}\"",
"mounts": [
  "source=${localEnv:HOME}${localEnv:USERPROFILE}/.quotavore/containers/${localWorkspaceFolderBasename},target=/home/node/.claude/projects,type=bind"
]
```

For `docker run`, the same is `-v ~/.quotavore/containers/NAME:/home/node/.claude/projects`.
The container's login and settings stay inside it, and it can't see your other conversations.
Quotavore reads every folder under `~/.quotavore/containers`, and doesn't follow symlinks there, so
a container can't point it at other files. A session copied into `~/.claude` as well (for example
by `devc sync`) is counted once. For any other folder of transcripts, list the Claude config
folders in `claude_dirs` in Quotavore's `config.json`.

Machines off your network (cloud sandboxes, Codespaces, a server elsewhere) can send through the
relay below.

### Optional hooks

Two recommendations install Claude Code hooks when they're worth it on your data. Both are opt-in
through `quotavore apply`, and both can be undone:

- **Output filter** (`quotavore filter`): shortens long shell output (colour codes, progress bars,
  repeated lines, passing tests) before it enters the conversation. The full output is kept on disk.
- **Cold-cache check** (`quotavore coldcache`): when you come back to a large conversation after its
  cache expired, it suggests compacting first and shows what sending it as is would cost.

## Settings

Every threshold and rule can be changed:

```sh
quotavore config                         # list all settings
quotavore config coldtrim                # one section
quotavore config guard.near_pct 85       # change a value
quotavore config guard.near_pct --reset  # back to the default
quotavore hide big-context               # hide a recommendation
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
crates/quotavore-core   parsing, cost model, recommendations, tracking (shared)
crates/quotavore        command line, agent and hub
crates/quotavore-app    menu bar app (Tauri 2, plain HTML/CSS/JS)
tests/e2e.sh            two-machine end-to-end test
DESIGN.md               how it works and why
```

## Development

```sh
cargo test                                   # unit tests (command line, agent, core)
cargo build -p quotavore-app                  # the menu bar app (needs a webview toolkit on Linux)
cargo build --release -p quotavore && tests/e2e.sh   # end-to-end: pairing, shipping, attacks (macOS, needs jq; runs its own agents)
```

The end-to-end test runs two isolated "machines" on one computer, each with its own data directory
and Claude config, and never touches your real ones.

## Disclaimer

Quotavore is an independent project and is not affiliated with or endorsed by Anthropic. Claude and
Claude Code are trademarks of Anthropic. Costs are estimated from list prices and plan meter readings;
they are not an invoice.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT)
at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this
project by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any
additional terms or conditions.
