#!/bin/bash
# Two-machine end-to-end test on one machine: isolated TOKENHOG_HOME + CLAUDE_CONFIG_DIR per "machine".
set -u
B="${TOKENHOG_BIN:-$(cd "$(dirname "$0")/.." && pwd)/target/release/tokenhog}"
E="$(mktemp -d "${TMPDIR:-/tmp}/tokenhog-e2e.XXXXXX")"
PORT=47899
trap 'rm -rf "$E"' EXIT
rm -rf "$E"; mkdir -p "$E"/{hub,remote,hubclaude/projects} "$E"/remoteclaude/projects/-home-trader-bot/sess1/subagents
hub()    { TOKENHOG_HOME="$E/hub"    CLAUDE_CONFIG_DIR="$E/hubclaude"    "$B" "$@"; }
remote() { TOKENHOG_HOME="$E/remote" CLAUDE_CONFIG_DIR="$E/remoteclaude" "$B" "$@"; }
pass() { echo "  PASS  $*"; }; fail() { echo "  FAIL  $*"; FAILED=1; }; FAILED=0
check() { if [ "$1" = "$2" ]; then pass "$3 ($1)"; else fail "$3: got '$1', want '$2'"; fi; }
T=$(date -u +%Y-%m-%dT%H:%M:%S.000Z); WEEK_RESET=$(( $(date +%s) + 200000 ))

# ---- fixture: the "trading box" transcripts ----------------------------------------
P="$E/remoteclaude/projects/-home-trader-bot"
REQ1='{"type":"assistant","requestId":"rq1","sessionId":"sess1","timestamp":"'$T'","cwd":"/home/trader/bot","entrypoint":"sdk-cli","message":{"id":"m1","model":"claude-opus-5-5","content":[{"type":"tool_use","id":"tu1","name":"Bash","input":{"command":"cd /home/trader && python3 bot.py --key=SECRETKEY"}}],"usage":{"input_tokens":10,"cache_read_input_tokens":100000,"output_tokens":2000,"cache_creation":{"ephemeral_5m_input_tokens":5000}}}}'
cat > "$P/sess1.jsonl" <<EOF
{"type":"user","turnOrigin":"human","promptId":"p1","sessionId":"sess1","timestamp":"$T","message":{"role":"user","content":"secret-trading-prompt"}}
$REQ1
$REQ1
{"type":"user","sessionId":"sess1","timestamp":"$T","toolUseResult":{"stdout":"x"},"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu1","content":"0123456789"}]}}
{"type":"user","turnOrigin":"peer","promptId":"p2","sessionId":"sess1","timestamp":"$T","message":{"role":"user","content":"ping"}}
{"type":"assistant","requestId":"rq2","sessionId":"sess1","timestamp":"$T","cwd":"/home/trader/bot","gitBranch":"live-orders","entrypoint":"sdk-cli","message":{"id":"m2","model":"claude-opus-5-5","usage":{"input_tokens":5,"cache_read_input_tokens":120000,"output_tokens":300}}}
{"type":"custom-title","customTitle":"order-bot","sessionId":"sess1"}
{"type":"ai-title","aiTitle":"Rebalance the order book","sessionId":"sess1"}
{"type":"last-prompt","lastPrompt":"secret-trading-prompt: rebalance","leafUuid":"x","sessionId":"sess1"}
{"type":"assistant","sessionId":"sess1","timestamp":"$T","quotaLimits":{"status":"rejected","resetsAt":1795918800,"rateLimitType":"five_hour"},"message":{"id":"x","model":"<synthetic>","usage":{"input_tokens":0}}}
EOF
echo '{"type":"assistant","requestId":"rq3","sessionId":"sess1","agentId":"abc","isSidechain":true,"timestamp":"'$T'","cwd":"/home/trader/bot","entrypoint":"sdk-cli","message":{"id":"m3","model":"claude-opus-5-5","usage":{"input_tokens":1,"cache_read_input_tokens":50000,"output_tokens":800}}}' > "$P/sess1/subagents/agent-abc.jsonl"
echo '{"agentType":"Explore","description":"scan the order logs","spawnDepth":1}' > "$P/sess1/subagents/agent-abc.meta.json"

echo "== 1. hub: enable (loopback only for the test), status line sample at 54%, start"
hub hub enable --port $PORT --bind 127.0.0.1 >/dev/null
echo '{"session_id":"h1","rate_limits":{"seven_day":{"used_percentage":54,"resets_at":'$WEEK_RESET'}}}' | NO_COLOR=1 hub statusline >/dev/null
TOKENHOG_HOME="$E/hub" CLAUDE_CONFIG_DIR="$E/hubclaude" "$B" agent > "$E/hub.log" 2>&1 &
HUBPID=$!
curl -s --retry 30 --retry-connrefused --retry-delay 0 --retry-max-time 10 "http://127.0.0.1:$PORT/v1/health" > "$E/health.json"
check "$(jq -r .service "$E/health.json")" "tokenhog-hub" "health endpoint up"

echo "== 2. pair"
URL=$(hub hub pair --name trading-box --host 127.0.0.1 | grep -o "tokenhog://[^']*")
[ -n "$URL" ] && pass "join line minted: ${URL:0:30}…" || fail "no join line"
remote join "$URL" > "$E/join.out" 2>&1; JOIN_RC=$?
check "$JOIN_RC" "0" "remote joined"
check "$(stat -f '%Lp' "$E/remote/config.json")" "600" "remote config.json is owner-only"
check "$(jq -r .machine "$E/remote/config.json")" "trading-box" "remote got its name from the hub"

echo "== 3. replay the same join line (must be refused)"
TOKENHOG_HOME="$E/remote2" CLAUDE_CONFIG_DIR="$E/remoteclaude" "$B" join "$URL" > "$E/join2.out" 2>&1
check "$?" "1" "one-time code cannot be reused"
grep -q "used or expired" "$E/join2.out" && pass "reason reported: used or expired" || fail "unexpected: $(cat "$E/join2.out")"

echo "== 4. remote status line sample at 60% (fresher than the hub's 54%)"
echo '{"session_id":"r1","rate_limits":{"seven_day":{"used_percentage":60,"resets_at":'$WEEK_RESET'}}}' | NO_COLOR=1 remote statusline >/dev/null

echo "== 5. capture what goes over the wire (point the remote at a fake listener first)"
REAL=$(jq -r .hub.url "$E/remote/config.json")
jq '.hub.url = "http://127.0.0.1:47898"' "$E/remote/config.json" > "$E/c.tmp" && mv "$E/c.tmp" "$E/remote/config.json"
nc -l 127.0.0.1 47898 > "$E/wire.bin" & NCPID=$!
remote agent --once > /dev/null 2>&1
kill $NCPID 2>/dev/null; wait $NCPID 2>/dev/null
check "$(sqlite3 "$E/remote/tokenhog.db" 'SELECT COUNT(*) FROM ship_state')" "0" "failed send did not advance any watermark"
SIZE=$(wc -c < "$E/wire.bin" | tr -d ' ')
LEAK=$(LC_ALL=C grep -c -E 'trader|opus|sess1|rq1|Explore|order logs|secret' "$E/wire.bin")
[ "$SIZE" -gt 200 ] && pass "captured a $SIZE-byte request" || fail "nothing captured"
check "$LEAK" "0" "no project, model, session, agent or prompt text visible on the wire"
jq --arg u "$REAL" '.hub.url = $u' "$E/remote/config.json" > "$E/c.tmp" && mv "$E/c.tmp" "$E/remote/config.json"; chmod 600 "$E/remote/config.json"

echo "== 6. ship for real"
remote agent --once 2> "$E/ship.log"
grep -h "shipped" "$E/ship.log" | sed 's/^/        /'
Q() { sqlite3 "$E/hub/tokenhog.db" "$1"; }
check "$(Q "SELECT COUNT(*) FROM requests WHERE machine='trading-box'")" "3" "hub has 3 requests (streaming duplicate merged)"
check "$(Q "SELECT turn_origin FROM requests WHERE req_id='rq2'")" "peer" "turn origin survived"
check "$(Q "SELECT entrypoint FROM requests WHERE req_id='rq1'")" "sdk-cli" "-p / SDK surface survived"
check "$(Q "SELECT agent_type||' / '||description FROM agents WHERE agent_id='abc'")" "Explore / scan the order logs" "subagent meta survived"
check "$(Q "SELECT COUNT(*) FROM limit_hits")" "1" "limit hit survived"
check "$(Q "SELECT MAX(week_pct) FROM meter WHERE machine='trading-box'")" "60.0" "remote meter sample arrived"
check "$(jq -r .week.pct "$E/hub/meter.current.json")" "60.0" "hub's shared meter lifted 54 -> 60 by the remote reading"
check "$(echo '{}' | NO_COLOR=1 hub statusline | grep -o 'wk [0-9]*%')" "wk 60%" "hub status line now shows the account-wide 60%"
check "$(Q "SELECT name FROM machines")" "trading-box" "machine registered"
check "$(Q "SELECT tool||' '||target||' '||turn_id FROM tool_calls WHERE tool_use_id='tu1'")" "Bash python3 p1" "tool call arrived with its program name and turn"
check "$(Q "SELECT COUNT(*) FROM tool_calls WHERE target LIKE '%SECRET%'")" "0" "command arguments never stored"
check "$(Q "SELECT bytes FROM tool_outputs WHERE tool_use_id='tu1'")" "10" "tool output size arrived"
check "$(Q "SELECT turn_id FROM requests WHERE req_id='rq2'")" "p2" "request grouped under the peer turn"
check "$(Q "SELECT origin FROM turns WHERE prompt_id='p2'")" "peer" "turn row arrived"
check "$(Q "SELECT group_concat(kind||'='||value, ' ') FROM (SELECT kind, value FROM session_meta WHERE session_id='sess1' ORDER BY kind)")" "ai_title=Rebalance the order book branch=live-orders prompt=secret-trading-prompt: rebalance title=order-bot" "session title, generated title, last prompt and branch arrived"
check "$(TOKENHOG_HOME="$E/hub" CLAUDE_CONFIG_DIR="$E/hubclaude" "$B" dash | jq -r '.top["week"][] | select(.session_id=="sess1") | .label + " / " + .info.ai_title')" "order-bot / Rebalance the order book" "dashboard names the remote session by its title"

echo "== 7. attacks"
MID=$(jq -r .hub.machine_id "$E/remote/config.json")
code() { curl -s -o /dev/null -w '%{http_code}' "$@"; }
check "$(head -c 300 /dev/urandom | code -X POST -H "X-Tokenhog-Machine: $MID" --data-binary @- http://127.0.0.1:$PORT/v1/ingest)" "403" "forged batch for a real machine rejected"
check "$(head -c 300 /dev/urandom | code -X POST -H "X-Tokenhog-Machine: deadbeef" --data-binary @- http://127.0.0.1:$PORT/v1/ingest)" "403" "unknown machine rejected"
check "$(code -X POST --data-binary 'x' http://127.0.0.1:$PORT/v1/ingest)" "403" "missing machine header rejected before reading the body"
check "$(head -c 300 /dev/urandom | code -X POST -H "X-Tokenhog-Pairing: 00112233aabbccdd" --data-binary @- http://127.0.0.1:$PORT/v1/pair)" "403" "pairing with an unknown code rejected before reading the body"
check "$(code http://127.0.0.1:$PORT/v1/ingest)" "404" "GET on ingest is not a thing"
check "$(Q "SELECT COUNT(*) FROM requests")" "3" "nothing got in"

echo "== 8. laptop asleep: hub down, remote keeps data, catches up later"
kill $HUBPID; wait $HUBPID 2>/dev/null
check "$(curl -s -o /dev/null -w "%{http_code}" http://127.0.0.1:$PORT/v1/health)" "000" "hub is really down"
echo '{"type":"assistant","requestId":"rq4","sessionId":"sess1","timestamp":"'$T'","cwd":"/home/trader/bot","entrypoint":"sdk-cli","message":{"id":"m4","model":"claude-opus-5-5","usage":{"input_tokens":1,"cache_read_input_tokens":10,"output_tokens":10}}}' >> "$P/sess1.jsonl"
remote agent --once 2> "$E/down.log"
grep -q "hub unreachable" "$E/down.log" && pass "remote noticed the hub is down and kept the row" || fail "$(cat "$E/down.log")"
TOKENHOG_HOME="$E/hub" CLAUDE_CONFIG_DIR="$E/hubclaude" "$B" agent > "$E/hub2.log" 2>&1 & HUBPID=$!
curl -s --retry 30 --retry-connrefused --retry-delay 0 --retry-max-time 10 "http://127.0.0.1:$PORT/v1/health" >/dev/null
remote agent --once 2>/dev/null
check "$(Q "SELECT COUNT(*) FROM requests WHERE req_id='rq4'")" "1" "row written while the hub slept arrived after wake-up"
check "$(Q "SELECT COUNT(*) FROM requests")" "4" "no duplicates after the retry"

echo "== 9. single instance: a second hub agent must refuse to start"
hub agent > "$E/second.log" 2>&1; RC=$?
check "$RC" "0" "second agent exits cleanly (status 0, so launchd won't respawn it)"
grep -q "already running" "$E/second.log" && pass "and says why" || fail "$(cat "$E/second.log")"

echo "== 10. doctor: member sees the hub and its key accepted; hub sees the machine"
remote doctor --json > "$E/doc_remote.json"
check "$(jq -r .role "$E/doc_remote.json")" "member" "remote knows it is a member"
check "$(jq -r '[.checks[] | select(.title | endswith("key is accepted"))] | length' "$E/doc_remote.json")" "1" "authenticated ping accepted"
check "$(jq -r '[.checks[] | select(.level=="fail" and (.title | startswith("agent") | not))] | length' "$E/doc_remote.json")" "0" "no failures on a healthy member (its agent runs --once here)"
hub doctor --json > "$E/doc_hub.json"
check "$(jq -r .role "$E/doc_hub.json")" "hub" "hub knows it is the hub"
check "$(jq -r '[.checks[] | select(.title | startswith("trading-box: last report"))] | length' "$E/doc_hub.json")" "1" "hub lists the machine as reporting"
sqlite3 "$E/hub/tokenhog.db" "UPDATE machines SET key_hex = '00' || substr(key_hex, 3)"
remote doctor --json > "$E/doc_remote2.json"
check "$(jq -r '[.checks[] | select(.title | startswith("the hub doesn"))] | length' "$E/doc_remote2.json")" "1" "doctor detects a revoked/changed key"
kill $HUBPID 2>/dev/null; wait $HUBPID 2>/dev/null
remote doctor --json > "$E/doc_remote3.json"
check "$(jq -r '[.checks[] | select(.title | test("isn.t reachable"))][0].detail' "$E/doc_remote3.json" | grep -c 'tunnel is down')" "1" "hub down (loopback = via tunnel): doctor says the tunnel is down and data is buffered"

echo "== 11. tunnel supervisor (fake ssh): one tunnel up, one with a key problem explained"
mkdir -p "$E/fakebin"
cat > "$E/fakebin/ssh" <<'SH'
#!/bin/sh
for a; do last=$a; done
case "$last" in
  bad@box) echo "bad@box: Permission denied (publickey)." >&2; exit 255 ;;
  *) while :; do sleep 1; done ;;
esac
SH
chmod +x "$E/fakebin/ssh"
jq '.tunnels = [{"ssh":"ok@box","remote_port":47801},{"ssh":"bad@box","remote_port":47802}]' "$E/hub/config.json" > "$E/c.json" && mv "$E/c.json" "$E/hub/config.json"
PATH="$E/fakebin:$PATH" TOKENHOG_HOME="$E/hub" CLAUDE_CONFIG_DIR="$E/hubclaude" "$B" agent > "$E/hub3.log" 2>&1 & HUBPID=$!
sleep 8
check "$(jq -r '.[] | select(.ssh=="ok@box") | .state' "$E/hub/tunnels-status.json")" "up" "healthy tunnel reported up"
check "$(jq -r '.[] | select(.ssh=="bad@box") | .state' "$E/hub/tunnels-status.json")" "down" "broken tunnel reported down"
jq -r '.[] | select(.ssh=="bad@box") | .error' "$E/hub/tunnels-status.json" | grep -q "ssh-copy-id bad@box" && pass "and explains the fix (ssh-copy-id)" || fail "$(cat "$E/hub/tunnels-status.json")"
kill -9 $HUBPID 2>/dev/null; wait $HUBPID 2>/dev/null
ORPHAN=$(cat "$E/hub/tunnels.pids")
PATH="$E/fakebin:$PATH" TOKENHOG_HOME="$E/hub" CLAUDE_CONFIG_DIR="$E/hubclaude" "$B" agent > "$E/hub4.log" 2>&1 & HUBPID=$!
sleep 2
kill -0 $ORPHAN 2>/dev/null && fail "orphaned tunnel $ORPHAN from the killed agent still running" || pass "orphaned tunnel from a kill -9'd agent was reaped"
kill $HUBPID 2>/dev/null; wait $HUBPID 2>/dev/null
for p in $(cat "$E/hub/tunnels.pids" 2>/dev/null); do kill $p 2>/dev/null; done

echo "== 12. pair over SSH, whole flow (fake ssh runs the 'remote' side locally in its own sandbox)"
mkdir -p "$E/sshbin" "$E/remote3" "$E/remoteclaude3/projects"
cat > "$E/sshbin/ssh" <<SH
#!/bin/sh
while [ \$# -gt 0 ]; do case "\$1" in -o|-R) shift 2;; -N|-T) tunnel=1; shift;; *) break;; esac; done
shift  # the target
[ -n "\$tunnel" ] && exec sh -c 'while :; do sleep 1; done'
TOKENHOG_HOME="$E/remote3" CLAUDE_CONFIG_DIR="$E/remoteclaude3" PATH="$(dirname "$B"):\$PATH" sh -c "\$*"
SH
chmod +x "$E/sshbin/ssh"
jq 'del(.tunnels)' "$E/hub/config.json" > "$E/c.json" && mv "$E/c.json" "$E/hub/config.json"
PATH="$E/sshbin:$PATH" TOKENHOG_HOME="$E/hub" CLAUDE_CONFIG_DIR="$E/hubclaude" "$B" agent > "$E/hub5.log" 2>&1 & HUBPID=$!
curl -s --retry 30 --retry-connrefused --retry-delay 0 --retry-max-time 10 "http://127.0.0.1:$PORT/v1/health" >/dev/null
PATH="$E/sshbin:$PATH" hub hub pair --ssh trader@vps --name vps-bot > "$E/sshpair.out" 2>&1; RC=$?
check "$RC" "0" "hub pair --ssh succeeded"
grep -q "paired 'vps-bot'" "$E/sshpair.out" && pass "reports the machine as paired" || fail "$(cat "$E/sshpair.out")"
check "$(jq -r '.tunnels[0].ssh' "$E/hub/config.json")" "trader@vps" "tunnel recorded for the agent to keep open"
check "$(jq -r .machine "$E/remote3/config.json")" "vps-bot" "the other side joined under the chosen name"
check "$(jq -r .hub.url "$E/remote3/config.json")" "http://127.0.0.1:$PORT" "and ships to its loopback (the tunnel)"
check "$(sqlite3 "$E/hub/tokenhog.db" "SELECT COUNT(*) FROM machines WHERE name='vps-bot'")" "1" "hub registered it"
kill $HUBPID 2>/dev/null; wait $HUBPID 2>/dev/null
for p in $(cat "$E/hub/tunnels.pids" 2>/dev/null); do kill $p 2>/dev/null; done

echo "== 13. public tunnel (hub expose) with a fake bore and a fake ngrok"
mkdir -p "$E/pubbin" "$E/remote4"
cat > "$E/pubbin/bore" <<SH
#!/bin/sh
# fake bore: "forwards" by pointing at the hub itself
echo "2026-11-30T10:00:00Z  INFO bore_cli::client: connected to server remote_port=$PORT"
echo "2026-11-30T10:00:00Z  INFO bore_cli::client: listening at 127.0.0.1:$PORT"
while :; do sleep 1; done
SH
cat > "$E/pubbin/ngrok" <<'SH'
#!/bin/sh
echo 't=2026-11-30 lvl=eror msg="failed to reconnect session" err="authentication failed: Usage of ngrok requires a verified account and authtoken. ERR_NGROK_4018"'
exit 1
SH
chmod +x "$E/pubbin/bore" "$E/pubbin/ngrok"
jq 'del(.tunnels) | .expose = {"tool":"bore"}' "$E/hub/config.json" > "$E/c.json" && mv "$E/c.json" "$E/hub/config.json"
PATH="$E/pubbin:$PATH" TOKENHOG_HOME="$E/hub" CLAUDE_CONFIG_DIR="$E/hubclaude" "$B" agent > "$E/hub6.log" 2>&1 & HUBPID=$!
for i in $(seq 1 20); do [ "$(jq -r .state "$E/hub/expose-status.json" 2>/dev/null)" = up ] && break; sleep 0.5; done
check "$(jq -r .state "$E/hub/expose-status.json")" "up" "public tunnel reported up"
check "$(jq -r .url "$E/hub/expose-status.json")" "http://127.0.0.1:$PORT" "with the address the tool printed"
check "$(jq -r .expose.port "$E/hub/config.json")" "$PORT" "bore's port pinned so the address survives restarts"
check "$(hub hub expose | head -1)" "bore: up at http://127.0.0.1:$PORT" "hub expose shows it"
LINE=$(hub hub pair --public --name roamer | grep -o "tokenhog://[^']*")
check "${LINE%/*}" "tokenhog://127.0.0.1:$PORT" "pair --public hands out the public address"
TOKENHOG_HOME="$E/remote4" CLAUDE_CONFIG_DIR="$E/remoteclaude" "$B" join "$LINE" > "$E/join4.out" 2>&1
check "$(jq -r .machine "$E/remote4/config.json")" "roamer" "a machine joined through the public address"
check "$(jq -c .hub.urls "$E/remote4/config.json")" "[\"http://127.0.0.1:$PORT\"]" "and learned the hub's advertised addresses"
hub doctor --json > "$E/doc_pub.json"
check "$(jq -r '[.checks[] | select(.title | startswith("reachable from the internet at http://127.0.0.1:'$PORT'"))] | length' "$E/doc_pub.json")" "1" "doctor verifies the public address end to end"
# the address it used stops working: it follows the advertised one
jq '.hub.url = "http://127.0.0.1:9"' "$E/remote4/config.json" > "$E/c.json" && mv "$E/c.json" "$E/remote4/config.json"; chmod 600 "$E/remote4/config.json"
TOKENHOG_HOME="$E/remote4" CLAUDE_CONFIG_DIR="$E/remote4claude" "$B" agent --once > "$E/r4.log" 2>&1
check "$(jq -r .hub.url "$E/remote4/config.json")" "http://127.0.0.1:$PORT" "dead address replaced by an advertised one that answers"
grep -q "switching to http://127.0.0.1:$PORT" "$E/r4.log" && pass "and says so in the agent log" || fail "$(cat "$E/r4.log")"
# crash with the tool running: the next agent must stop it first (ngrok allows one per account)
TOOLPID=$(cat "$E/hub/expose.pid"); kill -9 $HUBPID 2>/dev/null; wait $HUBPID 2>/dev/null
kill -0 $TOOLPID 2>/dev/null && pass "(tool survived the crash, as it would)" || pass "(tool exited with the agent)"
jq '.expose = {"tool":"ngrok"}' "$E/hub/config.json" > "$E/c.json" && mv "$E/c.json" "$E/hub/config.json"
PATH="$E/pubbin:$PATH" TOKENHOG_HOME="$E/hub" CLAUDE_CONFIG_DIR="$E/hubclaude" "$B" agent > "$E/hub7.log" 2>&1 & HUBPID=$!
sleep 3
kill -0 $TOOLPID 2>/dev/null && fail "orphaned bore $TOOLPID still running" || pass "orphaned tunnel tool from the crashed agent was stopped"
check "$(jq -r .state "$E/hub/expose-status.json")" "down" "ngrok without an account reported down"
jq -r .error "$E/hub/expose-status.json" | grep -q "ngrok config add-authtoken" && pass "with the fix (add-authtoken)" || fail "$(cat "$E/hub/expose-status.json")"
check "$(hub hub expose nosuchtool 2>&1 | grep -c 'unknown tunnel')" "1" "unknown tool refused"
kill $HUBPID 2>/dev/null; wait $HUBPID 2>/dev/null
echo; [ $FAILED = 0 ] && echo "ALL CHECKS PASSED" || echo "SOME CHECKS FAILED"
