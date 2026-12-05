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
check "$(Q "SELECT group_concat(kind||'='||value, ' ') FROM (SELECT kind, value FROM session_meta WHERE session_id='sess1' ORDER BY kind)")" "ai_title=Rebalance the order book branch=live-orders title=order-bot" "session title, generated title and branch arrived; the prompt stayed home"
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
check "$(jq -r '[.checks[] | select(.title | test("isn.t reachable"))] | length' "$E/doc_remote3.json")" "1" "hub down: doctor says it isn't reachable right now"

echo "== 11. the hub's LAN address changes: the machine follows it, after checking it's really the hub"
hub hub enable --port $PORT --bind 0.0.0.0 >/dev/null
TOKENHOG_HOME="$E/hub" CLAUDE_CONFIG_DIR="$E/hubclaude" "$B" agent > "$E/hub6.log" 2>&1 & HUBPID=$!
curl -s --retry 30 --retry-connrefused --retry-delay 0 --retry-max-time 10 "http://127.0.0.1:$PORT/v1/health" >/dev/null
sqlite3 "$E/hub/tokenhog.db" "UPDATE machines SET key_hex = '$(jq -r .hub.key "$E/remote/config.json")' WHERE name='trading-box'"
remote agent --once > /dev/null 2>&1
ADV=$(jq -r '.hub.urls[0] // empty' "$E/remote/config.json")
if [ -z "$ADV" ]; then
  pass "(no LAN address on this runner: address following not testable here)"
else
  check "${ADV##*:}" "$PORT" "learned the hub's LAN address from its reply"
  # a stranger answering /v1/health at a stale address must not be adopted
  python3 -c 'import http.server as h
class H(h.BaseHTTPRequestHandler):
  def do_GET(s): s.send_response(200); s.end_headers(); s.wfile.write(b"{\"ok\":true,\"protocol\":1}")
  def do_POST(s): s.send_response(403); s.end_headers()
  def log_message(s,*a): pass
h.HTTPServer(("127.0.0.1",47898),H).serve_forever()' & FAKEPID=$!
  sleep 1
  jq --arg adv "$ADV" '.hub.url = "http://127.0.0.1:9" | .hub.urls = ["http://127.0.0.1:47898", $adv]' "$E/remote/config.json" > "$E/c.json" && mv "$E/c.json" "$E/remote/config.json"; chmod 600 "$E/remote/config.json"
  remote agent --once > "$E/r4.log" 2>&1
  kill $FAKEPID 2>/dev/null; wait $FAKEPID 2>/dev/null
  check "$(jq -r .hub.url "$E/remote/config.json")" "$ADV" "dead address replaced by the advertised one that proves it's the hub"
  grep -q "switching to $ADV" "$E/r4.log" && pass "and says so in the agent log" || fail "$(cat "$E/r4.log")"
fi
kill $HUBPID 2>/dev/null; wait $HUBPID 2>/dev/null

echo "== 12. SSH and public tunnels are gone; a leftover from 0.4 is cleaned up"
check "$(hub hub expose 2>&1 | grep -c "unrecognized subcommand")" "1" "hub expose no longer exists"
check "$(hub tunnel list 2>&1 | grep -c "unrecognized subcommand")" "1" "tunnel no longer exists"
check "$(hub hub pair --ssh x@y 2>&1 | grep -c "unexpected argument")" "1" "hub pair --ssh no longer exists"
sh -c 'exec -a "ssh -N -o ExitOnForwardFailure=yes -R 127.0.0.1:47801:127.0.0.1:47899 old@box" sleep 300' & OLDPID=$!
sleep 0.3
echo "$OLDPID" > "$E/hub/tunnels.pids"; echo '[]' > "$E/hub/tunnels-status.json"
TOKENHOG_HOME="$E/hub" CLAUDE_CONFIG_DIR="$E/hubclaude" "$B" agent > "$E/hub7.log" 2>&1 & HUBPID=$!
sleep 2
kill -0 $OLDPID 2>/dev/null && { fail "0.4's leftover tunnel $OLDPID still running"; kill $OLDPID; } || pass "0.4's leftover tunnel process was stopped"
[ -e "$E/hub/tunnels.pids" ] || [ -e "$E/hub/tunnels-status.json" ] && fail "0.4 tunnel files left behind" || pass "and its files removed"
kill $HUBPID 2>/dev/null; wait $HUBPID 2>/dev/null
echo; [ $FAILED = 0 ] && echo "ALL CHECKS PASSED" || echo "SOME CHECKS FAILED"
