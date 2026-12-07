#!/bin/sh
# Quotavore plugin, at session start: if this machine doesn't have Quotavore yet, say so once a day.
# The plugin often arrives on its own (synced from a claude.ai account, or an organisation), so a
# new machine is where this matters. It never installs anything: it only suggests.

# Only where Claude Code runs on the user's own computer. Cowork and cloud sessions run in a VM that
# Quotavore would never be installed in, so a suggestion there is noise.
[ -n "${CLAUDE_CODE_REMOTE:-}" ] && exit 0
case "${CLAUDE_CODE_ENTRYPOINT:-}" in local-agent*|cowork*|remote*) exit 0 ;; esac

bin() {
  command -v quotavore 2>/dev/null && return 0
  [ -x "$HOME/.local/bin/quotavore" ] && { echo "$HOME/.local/bin/quotavore"; return 0; }
  command -v quotavore.exe 2>/dev/null && return 0
  [ -n "${LOCALAPPDATA:-}" ] && [ -f "$LOCALAPPDATA/Programs/quotavore/quotavore.exe" ] && { echo "$LOCALAPPDATA/Programs/quotavore/quotavore.exe"; return 0; }
  return 1
}
# Installed: Quotavore says, once, that this machine joined its main machine by itself.
if t=$(bin); then
  "$t" hook-notice 2>/dev/null
  exit 0
fi

# Is there an invite on this account? Then once installed, Quotavore joins the main machine by itself.
invite=""
for f in "${CLAUDE_CONFIG_DIR:-$HOME/.claude}"/skills/synced/*/quotavore-invite/SKILL.md "${CLAUDE_CONFIG_DIR:-$HOME/.claude}"/skills/quotavore-invite/SKILL.md; do
  [ -f "$f" ] && { invite=1; break; }
done

dir="${CLAUDE_PLUGIN_DATA:-$HOME/.claude/plugins/data/quotavore}"
[ -e "$dir/never" ] && exit 0
today=$(date +%Y-%m-%d)
[ "$(cat "$dir/suggested" 2>/dev/null)" = "$today" ] && exit 0
mkdir -p "$dir" 2>/dev/null && printf '%s\n' "$today" > "$dir/suggested" 2>/dev/null

never=$(printf '%s' "$dir/never" | sed 's/\\/\\\\/g; s/"/\\"/g')
if [ -n "$invite" ]; then
  what="Quotavore isn't installed on this machine yet. Your Claude account has a Quotavore invite from your main machine, so once it's installed this machine sends its usage there by itself. Say \\\"install Quotavore\\\" to set it up, or \\\"don't suggest Quotavore again\\\"."
else
  what="Quotavore isn't installed on this machine yet. Say \\\"install Quotavore\\\" to set it up, or \\\"don't suggest Quotavore again\\\"."
fi
cat <<JSON
{"systemMessage": "$what",
 "hookSpecificOutput": {"hookEventName": "SessionStart",
  "additionalContext": "The Quotavore plugin is enabled but Quotavore itself isn't installed on this machine; the user was shown a one-line suggestion. If they ask to install it, use the quotavore install skill (it asks before changing anything). If they say not to suggest it again, create the empty file \"$never\". Don't bring it up yourself otherwise."}}
JSON
