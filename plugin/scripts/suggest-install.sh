#!/bin/sh
# Tokenhog plugin, at session start: if this machine doesn't have Tokenhog yet, say so once a day.
# The plugin often arrives on its own (synced from a claude.ai account, or an organisation), so a
# new machine is where this matters. It never installs anything: it only suggests.

# Only where Claude Code runs on the user's own computer. Cowork and cloud sessions run in a VM that
# Tokenhog would never be installed in, so a suggestion there is noise.
[ -n "${CLAUDE_CODE_REMOTE:-}" ] && exit 0
case "${CLAUDE_CODE_ENTRYPOINT:-}" in local-agent*|cowork*|remote*) exit 0 ;; esac

bin() {
  command -v tokenhog 2>/dev/null && return 0
  [ -x "$HOME/.local/bin/tokenhog" ] && { echo "$HOME/.local/bin/tokenhog"; return 0; }
  command -v tokenhog.exe 2>/dev/null && return 0
  [ -n "${LOCALAPPDATA:-}" ] && [ -f "$LOCALAPPDATA/Programs/tokenhog/tokenhog.exe" ] && { echo "$LOCALAPPDATA/Programs/tokenhog/tokenhog.exe"; return 0; }
  return 1
}
# Installed: Tokenhog says, once, that this machine joined its main machine, or offers the invite
# on this Claude account (once a day, until the user says yes or no).
if t=$(bin); then
  "$t" hook-notice 2>/dev/null
  exit 0
fi

# Is there an invite on this account? Then saying yes to installing also joins the main machine.
invite=""
for f in "${CLAUDE_CONFIG_DIR:-$HOME/.claude}"/skills/synced/*/tokenhog-invite/SKILL.md "${CLAUDE_CONFIG_DIR:-$HOME/.claude}"/skills/tokenhog-invite/SKILL.md; do
  [ -f "$f" ] && { invite=1; break; }
done

dir="${CLAUDE_PLUGIN_DATA:-$HOME/.claude/plugins/data/tokenhog}"
[ -e "$dir/never" ] && exit 0
today=$(date +%Y-%m-%d)
[ "$(cat "$dir/suggested" 2>/dev/null)" = "$today" ] && exit 0
mkdir -p "$dir" 2>/dev/null && printf '%s\n' "$today" > "$dir/suggested" 2>/dev/null

never=$(printf '%s' "$dir/never" | sed 's/\\/\\\\/g; s/"/\\"/g')
if [ -n "$invite" ]; then
  what="Tokenhog isn't installed on this machine yet. Your Claude account has a Tokenhog invite (made by running tokenhog hub invite on your main machine): say \\\"install Tokenhog\\\" to install it and send this machine's usage there, or \\\"don't suggest Tokenhog again\\\"."
else
  what="Tokenhog isn't installed on this machine yet. Say \\\"install Tokenhog\\\" to set it up, or \\\"don't suggest Tokenhog again\\\"."
fi
cat <<JSON
{"systemMessage": "$what",
 "hookSpecificOutput": {"hookEventName": "SessionStart",
  "additionalContext": "The Tokenhog plugin is enabled but Tokenhog itself isn't installed on this machine; the user was shown a one-line suggestion. If they ask to install it, use the tokenhog install skill (it asks before changing anything). If they say not to suggest it again, create the empty file \"$never\". Don't bring it up yourself otherwise."}}
JSON
