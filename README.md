<p align="center"><img src="brand/mark.svg" width="96" alt="Tokenhog"></p>

# Tokenhog

**Where are my Claude tokens going?**

Tokenhog tracks what your Claude subscription and Claude Code usage costs, shows how close you are to
your plan limits, and tells you what to change to spend less. It runs on your own machines, needs no
account and sends nothing to anyone.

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
- **Zero token cost.** Recommendations are rule-based. Tokenhog never calls a model.

## Privacy

- Everything stays on your machines in a local SQLite database.
- Tokenhog reads Claude Code's local files and the status line feed. It never reads your credentials
  and never calls undocumented endpoints.
- No code is stored. The only text kept is your last prompt per session, used to name sessions in the
  app (and on your main machine, if you pair machines). `tokenhog config collect_prompts off`
  turns that off.
- No telemetry. Machines you pair talk to each other directly, end-to-end encrypted.

## Install

**macOS and Linux**, one line:

```sh
curl -fsSL https://github.com/Igor-G/tokenhog/releases/latest/download/install.sh | sh
```

It installs the `tokenhog` command line in `~/.local/bin` and, on macOS, the menu bar app. Every
download is checked against the release's checksums. Then it asks before it sets anything up:

1. Claude Code's status line runs tokenhog to read your plan limits. Your `~/.claude/settings.json` is
   backed up first, and a status line you already have keeps working.
2. A small background agent starts at login. It backfills your history once, then follows new
   activity as it happens, at around 0% CPU and a few MB of memory.

Options go after `sh -s --`: `--yes` sets up without asking, `--no-setup` only installs the files,
`--no-app` skips the menu bar app.

**Windows:** download `tokenhog-x86_64-pc-windows-msvc.zip` from
[Releases](https://github.com/Igor-G/tokenhog/releases), put `tokenhog.exe` on your PATH, then run
`tokenhog setup` and `tokenhog agent install`.

**Manual download (macOS):** `Tokenhog-macos.dmg` is on the releases page too. The app isn't
notarized by Apple yet, so the first time you open a downloaded copy, macOS asks you to allow it in
System Settings › Privacy & Security. The install script doesn't run into this.

### From source

You need a recent stable [Rust](https://rustup.rs) toolchain.

```sh
cargo install --locked --git https://github.com/Igor-G/tokenhog tokenhog
tokenhog setup && tokenhog agent install

# menu bar app (macOS)
cargo install tauri-cli --version "^2"
git clone https://github.com/Igor-G/tokenhog && cd tokenhog/crates/tokenhog-app
cargo tauri build --bundles app
cp -R ../../target/release/bundle/macos/Tokenhog.app /Applications/
```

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
```

`tokenhog --help` lists everything.

### More than one machine

On the main machine:

```sh
tokenhog hub enable
tokenhog hub pair --name laptop-2      # prints a one-time join line
```

On the other machine, after installing:

```sh
tokenhog join 'tokenhog://…' --install-agent
```

If the machines aren't on the same network, `tokenhog hub pair --ssh user@host` sets up an SSH tunnel
and pairs in one step. `tokenhog doctor` checks connectivity and says what to fix.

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

The app has the same settings under the sliders icon.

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
cargo build --release -p tokenhog && tests/e2e.sh   # end-to-end: pairing, shipping, tunnels (macOS, needs jq)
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
