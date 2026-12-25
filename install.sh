#!/bin/sh
# Quotavore installer for macOS and Linux.
#
#   curl -fsSL https://github.com/Igor-G/quotavore/releases/latest/download/install.sh | sh
#
# Installs the `quotavore` command line (and on macOS the menu bar app) from GitHub Releases.
# Every download is checked against the release's SHA256SUMS (and, with the GitHub CLI signed in,
# SHA256SUMS against GitHub's build attestation) before anything is installed; then it offers to set Quotavore up.
#
# Options (after `sh -s --` when piping):
#   --yes          set up without asking
#   --no-setup     only install the files
#   --no-app       skip the menu bar app (macOS)
#   --version V    a specific release, e.g. v0.1.0 (default: the latest)
#   --allow-root   run under sudo anyway (Quotavore is set up for the user who runs it)
# Environment:
#   QUOTAVORE_BIN_DIR   where the command line goes (default: ~/.local/bin)
#   QUOTAVORE_APP_DIR   where the app goes (default: /Applications if writable, else ~/Applications)
#   QUOTAVORE_DIST      a folder or https URL holding the release files, instead of GitHub (for testing)
#
# Everything runs from main(), called on the last line, so a download cut off halfway runs nothing.
set -eu
# Started from the app (its Update button), this gets macOS's bare PATH: look where Homebrew puts
# the GitHub CLI too, after the system's own folders, so the build attestation is still checked.
for d in /opt/homebrew/bin /usr/local/bin; do
  case ":$PATH:" in *":$d:"*) ;; *) [ -d "$d" ] && PATH="$PATH:$d" ;; esac
done

say() { printf '%s\n' "$*"; }
die() { printf 'quotavore install: %s\n' "$*" >&2; exit 1; }

fetch() { # name -> $tmp/name
  case "$base" in
    https://*) curl --proto '=https' --tlsv1.2 -fsSL --retry 2 -o "$tmp/$1" "$base/$1" \
                 || die "couldn't download $base/$1; nothing was installed" ;;
    *) cp "$base/$1" "$tmp/$1" 2>/dev/null || die "not found: $base/$1; nothing was installed" ;;
  esac
}
sha256() {
  if command -v sha256sum > /dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi
}
fetch_checked() { # name
  fetch "$1"
  want=$(awk -v f="$1" '$2 == f || $2 == "*" f { print $1 }' "$tmp/SHA256SUMS")
  [ -n "$want" ] || die "$1 isn't listed in SHA256SUMS; nothing was installed"
  [ "$(sha256 "$tmp/$1")" = "$want" ] || die "$1 doesn't match its checksum; nothing was installed"
}
# The checksums come from the same place as the files. With the GitHub CLI signed in, also check
# GitHub's signed record that SHA256SUMS was built by this repository's release workflow: every
# file is then checked against signed checksums, with one verification instead of one per file
# (each takes several seconds).
attested() { # name
  case "$base" in https://*) ;; *) return 0 ;; esac
  if command -v gh > /dev/null 2>&1 && gh auth status > /dev/null 2>&1 && ! gh attestation verify --help > /dev/null 2>&1; then
    attest_note=1
    say "  (checked against SHA256SUMS; a newer GitHub CLI also checks the build attestation)"
  elif command -v gh > /dev/null 2>&1 && gh auth status > /dev/null 2>&1; then
    # built from this release's own tag, so an older release's files can't pass for it (older
    # versions of the GitHub CLI can't check that)
    ref=""
    tag=${base##*/}
    case "$tag" in v[0-9]*) gh attestation verify --help 2> /dev/null | grep -q -- --source-ref && ref="--source-ref=refs/tags/$tag" ;; esac
    gh attestation verify "$tmp/$1" --repo "$REPO" --signer-workflow "$REPO/.github/workflows/release.yml" ${ref:+"$ref"} > /dev/null 2>&1 \
      || die "$1 has no valid build attestation from $REPO's release workflow; nothing was installed"
  elif [ -z "$attest_note" ]; then
    attest_note=1
    say "  (checked against SHA256SUMS; with the GitHub CLI signed in, the build attestation is checked too)"
  fi
}
unpack() { # archive dir: -o keeps the files owned by whoever runs this (GNU tar, bsdtar and busybox)
  mkdir -p "$2"
  tar -xzof "$1" -C "$2" || die "couldn't unpack $(basename "$1"); nothing was installed"
}

# macOS: an agent already running as a login item is loaded again, so it starts on the new binary.
# launchd ties a login item loaded at login to the binary it was loaded with, and won't restart it
# on a replaced one. Run in a process group of its own (set -m): when the agent itself runs this
# update, unloading it stops everything in its group.
reload_agent() {
  [ "$(uname -s)" = Darwin ] || return 0
  plist="$HOME/Library/LaunchAgents/dev.quotavore.agent.plist"
  dom="gui/$(id -u)"
  [ -f "$plist" ] && launchctl print "$dom/dev.quotavore.agent" > /dev/null 2>&1 || return 0
  set -m
  sh -c 'launchctl bootout "$1/dev.quotavore.agent" 2> /dev/null
         i=0; until launchctl bootstrap "$1" "$2" 2> /dev/null; do i=$((i + 1)); [ $i -ge 10 ] && exit 1; sleep 1; done' \
    _ "$dom" "$plist" < /dev/null > /dev/null 2>&1 &
  if wait $! 2> /dev/null; then say "  agent: restarted"; else say "  agent: couldn't restart it; run: quotavore agent install"; fi
  set +m
}

# Quotavore was called Tokenhog until 0.10. Where that's installed, its app and command line go,
# and `quotavore migrate` moves its data and login service and re-points Claude Code's settings.
migrate_tokenhog() {
  if [ "$(uname -s)" = Darwin ]; then
    old_data="$HOME/Library/Application Support/tokenhog"
    old_service="$HOME/Library/LaunchAgents/dev.tokenhog.agent.plist"
  else
    old_data="${XDG_DATA_HOME:-$HOME/.local/share}/tokenhog"
    old_service="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/tokenhog-agent.service"
  fi
  [ -d "$old_data" ] || [ -f "$old_service" ] || return 0
  say "  Tokenhog is now Quotavore: moving its data and agent over"
  if [ "$(uname -s)" = Darwin ]; then
    pgrep -a -x tokenhog-app > /dev/null 2>&1 && was_open=1
    pkill -a -x tokenhog-app 2> /dev/null || true
    rm -rf /Applications/Tokenhog.app "$HOME/Applications/Tokenhog.app"
  fi
  "$bin" migrate || say "  run \`quotavore migrate\` once that's sorted"
  for b in "$bin_dir/tokenhog" "$HOME/.local/bin/tokenhog" "$HOME/.cargo/bin/tokenhog"; do
    [ -f "$b" ] && rm -f "$b"
  done
  [ -d "$old_data" ] || say "  (the Claude Code plugin is now quotavore@quotavore: see the README)"
  return 0
}

main() {
  REPO="Igor-G/quotavore"
  ASSUME_YES=0 SETUP=1 APP=1 VERSION="" ALLOW_ROOT=0

  while [ $# -gt 0 ]; do
    case "$1" in
      --yes|-y) ASSUME_YES=1 ;;
      --no-setup) SETUP=0 ;;
      --no-app) APP=0 ;;
      --allow-root) ALLOW_ROOT=1 ;;
      --version) [ $# -ge 2 ] || die "--version needs a value"; VERSION="$2"; shift ;;
      -h|--help) say "usage: install.sh [--yes] [--no-setup] [--no-app] [--version vX.Y.Z] [--allow-root]"; exit 0 ;;
      *) die "unknown option: $1" ;;
    esac
    shift
  done

  # Quotavore belongs to the user who runs Claude Code: it goes in their home folder, changes their
  # ~/.claude/settings.json and starts an agent at their login. Under sudo all of that would be
  # root's. Root on its own is fine: in containers and cloud sandboxes it's the only user.
  if [ "$(id -u)" = 0 ] && [ -n "${SUDO_USER:-}" ] && [ "$ALLOW_ROOT" != 1 ]; then
    die "don't run this with sudo: Quotavore installs into the home folder of the user who runs it
  and tracks that user's Claude Code, so under sudo it would be set up for root, not $SUDO_USER.
  Run it as yourself, or pass --allow-root if root really is the user who runs Claude Code."
  fi

  # ---- what to download -----------------------------------------------------------------
  os=$(uname -s)
  arch=$(uname -m)
  case "$arch" in
    arm64|aarch64) arch=aarch64 ;;
    x86_64|amd64) arch=x86_64 ;;
    *) die "no prebuilt binary for $arch; build from source: https://github.com/$REPO#install" ;;
  esac
  case "$os" in
    Darwin)
      # an Intel shell under Rosetta on Apple Silicon still gets the native binary
      [ "$arch" = x86_64 ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ] && arch=aarch64
      target="$arch-apple-darwin" ;;
    Linux)
      target="$arch-unknown-linux-musl"; APP=0 ;;
    *)
      die "this script is for macOS and Linux; on Windows download the .zip from https://github.com/$REPO/releases" ;;
  esac

  if [ -n "${QUOTAVORE_DIST:-}" ]; then
    base="${QUOTAVORE_DIST%/}"
    case "$base" in http://*) die "QUOTAVORE_DIST must be a folder or an https:// URL" ;; esac
  elif [ -n "$VERSION" ]; then
    base="https://github.com/$REPO/releases/download/$VERSION"
  else
    base="https://github.com/$REPO/releases/latest/download"
  fi

  bin_dir="${QUOTAVORE_BIN_DIR:-$HOME/.local/bin}"
  if [ -n "${QUOTAVORE_APP_DIR:-}" ]; then
    app_dir="$QUOTAVORE_APP_DIR"
  elif [ -w /Applications ]; then
    app_dir=/Applications
  else
    app_dir="$HOME/Applications"
  fi

  tmp=$(mktemp -d "${TMPDIR:-/tmp}/quotavore-install.XXXXXX")
  trap 'rm -rf "$tmp"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  attest_note=""

  # ---- download and check everything before installing anything ---------------------------
  say "Installing Quotavore ($target) from $base"
  fetch SHA256SUMS
  attested SHA256SUMS
  fetch_checked "quotavore-$target.tar.gz"
  if [ "$APP" = 1 ]; then fetch_checked Quotavore-macos.app.tar.gz; fi

  unpack "$tmp/quotavore-$target.tar.gz" "$tmp/cli"
  [ -f "$tmp/cli/quotavore-$target/quotavore" ] || die "quotavore-$target.tar.gz has no quotavore inside; nothing was installed"
  if [ "$APP" = 1 ]; then
    unpack "$tmp/Quotavore-macos.app.tar.gz" "$tmp/app"
    [ -d "$tmp/app/Quotavore.app" ] || die "Quotavore-macos.app.tar.gz has no Quotavore.app inside; nothing was installed"
  fi

  # ---- command line -----------------------------------------------------------------------
  mkdir -p "$bin_dir"
  cp "$tmp/cli/quotavore-$target/quotavore" "$bin_dir/.quotavore.new"
  chmod 755 "$bin_dir/.quotavore.new"
  mv -f "$bin_dir/.quotavore.new" "$bin_dir/quotavore" # a running agent keeps the old file until it restarts
  bin="$bin_dir/quotavore"
  say "  command line: $bin ($("$bin" --version))"

  # ---- menu bar app (macOS) ---------------------------------------------------------------
  app=""
  if [ "$APP" = 1 ]; then
    mkdir -p "$app_dir"
    # copy next to the old app first, so the old one goes only once the new one is complete
    rm -rf "$app_dir/.Quotavore.app.new"
    mv "$tmp/app/Quotavore.app" "$app_dir/.Quotavore.app.new"
    # -a: by default pgrep and pkill skip their own ancestors, and when the app's Update button
    # started this, the app is one (BSD pgrep; this part only runs on macOS)
    was_open=0
    pgrep -a -x quotavore-app > /dev/null 2>&1 && was_open=1
    pkill -a -x quotavore-app 2> /dev/null || true
    rm -rf "$app_dir/Quotavore.app"
    mv "$app_dir/.Quotavore.app.new" "$app_dir/Quotavore.app"
    app="$app_dir/Quotavore.app"
    say "  menu bar app: $app"
  fi

  migrate_tokenhog

  # ---- set up -----------------------------------------------------------------------------
  setup_now=0
  if [ "$SETUP" = 1 ]; then
    say ""
    say "Quotavore needs two things to work:"
    say "  1. Claude Code's status line runs quotavore to read your plan limits"
    say "     (your ~/.claude/settings.json is backed up first; an existing status line keeps working)."
    say "  2. A small background agent that starts at login and reads Claude Code's local files."
    if [ "$ASSUME_YES" = 1 ]; then
      setup_now=1
    elif [ -r /dev/tty ] && { exec 3< /dev/tty; } 2> /dev/null; then
      printf 'Set them up now? [Y/n] '
      read -r answer <&3 || answer=n
      exec 3<&-
      case "$answer" in ""|y|Y|yes|Yes) setup_now=1 ;; esac
    fi
  fi
  # `quotavore update` from 0.8.3 on restarts the agent itself once this is done (QUOTAVORE_RELOADS);
  # older ones need it done here
  if [ "$setup_now" != 1 ] && [ -z "${QUOTAVORE_RELOADS:-}" ]; then
    reload_agent
  fi
  if [ "$setup_now" = 1 ]; then
    [ -d "${CLAUDE_CONFIG_DIR:-$HOME/.claude}" ] || say "  (Claude Code's folder doesn't exist yet; Quotavore starts tracking once you use Claude Code)"
    "$bin" setup || say "  the status line isn't set up; once that's sorted, run: $bin setup"
    "$bin" agent install || say "  the agent isn't running yet; once that's sorted, run: $bin agent install"
  elif [ "$SETUP" = 1 ]; then
    say "Skipped. To set up later:  quotavore setup && quotavore agent install"
  fi

  # ---- done -------------------------------------------------------------------------------
  if [ -n "${QUOTAVORE_UPDATING:-}" ]; then # `quotavore update`: no first-run tips, and the app
    # opens again only if it was open (an automatic update shouldn't open it)
    [ -n "$app" ] && [ "${was_open:-0}" = 1 ] && { open "$app" 2> /dev/null || true; }
    return 0
  fi
  say ""
  case ":$PATH:" in
    *":$bin_dir:"*) ;;
    *)
      say "Add $bin_dir to your PATH to run \`quotavore\`, e.g.:"
      case "$(basename "${SHELL:-sh}")" in
        fish) say "  fish_add_path $bin_dir" ;;
        zsh) say "  echo 'export PATH=\"$bin_dir:\$PATH\"' >> ~/.zshrc" ;;
        # a login shell (macOS's Terminal, ssh) reads .bash_profile and not .bashrc
        bash) rc=.bashrc; [ "$os" = Darwin ] && rc=.bash_profile
              say "  echo 'export PATH=\"$bin_dir:\$PATH\"' >> ~/$rc" ;;
        *) say "  echo 'export PATH=\"$bin_dir:\$PATH\"' >> ~/.profile" ;;
      esac
      ;;
  esac
  if [ -n "$app" ]; then
    open "$app" 2> /dev/null || true
    say "Quotavore is in your menu bar. Try \`quotavore advise\` for ways to spend less."
  else
    say "Done. Try \`quotavore report\` and \`quotavore advise\`."
  fi
}

main "$@"
