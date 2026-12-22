#!/usr/bin/env bash
# End-to-end checks on one machine: the real signaling server, the real agent
# and a headless viewer, all on 127.0.0.1. Each scenario is a real session.
#
#   scripts/local-e2e.sh                  every scenario except the clipboard one
#   scripts/local-e2e.sh --quick          leave out the slow ones (about 1.5 min instead of 4)
#   scripts/local-e2e.sh --clipboard      also the clipboard scenario (see below)
#   scripts/local-e2e.sh goodbye session  only the named scenarios (naming
#                                         `clipboard` is enough to run it)
#   scripts/local-e2e.sh --list           what there is
#   scripts/local-e2e.sh --keep           keep the logs even when everything passes
#
# Needs cargo, node with `npm install` done in services/signaling, and (macOS)
# screen-recording permission for the terminal it runs in. Written on macOS;
# it should work on Linux with a desktop session, but has not been run there.
#
# What it does to the machine it runs on:
#   - The agent captures this screen. Nothing leaves 127.0.0.1.
#   - No mouse or keyboard input is injected (VV_SMOKE_NO_INPUT).
#   - The clipboard is left alone, except in the opt-in `clipboard` scenario,
#     which uses the real one and puts back what was there as plain text.
#   - Only processes started here are stopped, by PID.

set -u

ROOT=$(cd "$(dirname "$0")/.." && pwd)
PORT=${VV_E2E_PORT:-18080}
URL=ws://127.0.0.1:$PORT
ID=123123123
PW=local-e2e-password
AGENT_BIN=$ROOT/target/release/vv-agent
VIEWER_BIN=$ROOT/target/release/examples/headless_viewer
export VV_SMOKE_NO_INPUT=1

# name : kind : what it checks
SCENARIOS='
session:fast:a plain session delivers video
wrong-password:fast:a wrong password is turned down by the agent; the right one still works
stun-unreachable:fast:an unreachable STUN server does not delay the connection
signaling-restart:fast:the agent re-registers after a server restart; a running session survives it
reconnect-crash:fast:the viewer comes back by itself after the agent dies and restarts
assisted:fast:a session that needed consent is not restarted by itself
consent-withdrawn:fast:a consent question nobody waits for goes away; a late yes lets nobody in
split:fast:desktop and network kept apart as the Windows service does; two sessions in a row
goodbye:fast:closing the agent ends the viewer session for good
self-test:fast:vv-agent --self-test passes and writes its report
signaling-frozen:slow:the agent notices a server that stops answering, and recovers
reconnect-freeze:slow:the viewer notices an agent that stops answering, and comes back
clipboard:clipboard:text is shared both ways, without echo and without leaking earlier copies
'

# ---------------------------------------------------------------- helpers

PIDS=()        # every process this script started
PROBLEMS=()    # what went wrong in the scenario that is running
FAILED=()
SIG='' AGENT='' VIEWER='' VIEWER_CODE='' DIR='' CLIPBOARD_SAVED='' OTP=''

strip_ansi() { sed -E $'s/\x1b\\[[0-9;]*m//g'; }
count() { grep -c -- "$1" "$2" 2>/dev/null || true; }
contains() { grep -q -- "$2" "$1" 2>/dev/null; }
lacks() { ! grep -q -- "$2" "$1" 2>/dev/null; }
has_lines() { [ "$(count "$2" "$1")" -ge "$3" ]; }   # file, pattern, at least n
gone() { ! kill -0 "$1" 2>/dev/null; }

# wait_until <seconds> <command...>: polls until the command succeeds.
wait_until() {
    local deadline=$((SECONDS + $1))
    shift
    until "$@" >/dev/null 2>&1; do
        [ "$SECONDS" -ge "$deadline" ] && return 1
        sleep 0.2
    done
}

# check <what must hold> <command...>: records a problem if the command fails.
check() {
    local what=$1
    shift
    "$@" >/dev/null 2>&1 && return 0
    PROBLEMS+=("$what")
    return 1
}

frames_of() { sed -n -E 's/^RESULT frames=([0-9]+).*/\1/p' "$1" | tail -1; }

# Milliseconds the first connection took ("connected after 287.3ms" / "1.17s").
connect_ms() {
    sed -n -E 's/^connected after ([0-9.]+)(ms|s) .*/\1 \2/p' "$1" | head -1 |
        awk '{ printf "%d", ($2 == "s" ? $1 * 1000 : $1) }'
}

start_signaling() {
    local want=$(($(count 'listening on' "$DIR/signaling.log") + 1))
    (cd "$ROOT/services/signaling" && PORT=$PORT HOST=127.0.0.1 exec node --import tsx src/main.ts) \
        >>"$DIR/signaling.log" 2>&1 &
    SIG=$!
    PIDS+=("$SIG")
    check "the signaling server started" wait_until 20 has_lines "$DIR/signaling.log" 'listening on' "$want"
}

stop_signaling() {
    kill "$SIG" 2>/dev/null
    wait "$SIG" 2>/dev/null
}

# start_agent [extra agent arguments]: unattended, and without touching the
# clipboard unless AGENT_FLAGS says otherwise. Waits for it to register.
start_agent() {
    local want=$(($(count "agent $ID online" "$DIR/signaling.log") + 1))
    # shellcheck disable=SC2086  # AGENT_FLAGS is a list of flags on purpose
    VV_UNATTENDED_PASSWORD=$PW "$AGENT_BIN" --server "$URL" --id "$ID" ${AGENT_FLAGS---no-clipboard} "$@" \
        >>"$DIR/agent.log" 2>&1 &
    AGENT=$!
    PIDS+=("$AGENT")
    check "the agent registered with the server" \
        wait_until 20 has_lines "$DIR/signaling.log" "agent $ID online" "$want"
}

# An agent that asks its user about every session, and whose user is this
# script: answers go in with `answer`. Sets OTP to its one-time password.
start_asking_agent() {
    mkfifo "$DIR/answers"
    "$AGENT_BIN" --server "$URL" --id "$ID" --no-clipboard <"$DIR/answers" >>"$DIR/agent.log" 2>&1 &
    AGENT=$!
    PIDS+=("$AGENT")
    exec 9>"$DIR/answers"
    check "the agent registered with the server" \
        wait_until 20 has_lines "$DIR/signaling.log" "agent $ID online" 1
    OTP=$(strip_ansi <"$DIR/agent.log" | sed -n -E 's/.*Contraseña:[[:space:]]+([^[:space:]]+).*/\1/p' | head -1)
    check "the agent showed a one-time password" test -n "$OTP"
}

# asked <n>: the agent has put its consent question on screen n times. An
# answer only counts once the question is there, so wait for it.
asked() { wait_until 20 has_lines "$DIR/agent.log" '¿Permitir?' "$1"; }

answer() { echo "$1" >&9; }

# start_viewer <name> <seconds> [password]: in the background; output in <name>.out
start_viewer() {
    "$VIEWER_BIN" "$URL" "$ID" "${3:-$PW}" "$2" >"$DIR/$1.out" 2>&1 &
    VIEWER=$!
    PIDS+=("$VIEWER")
}

# wait_viewer [seconds]: sets VIEWER_CODE (124 if it had to be stopped).
wait_viewer() {
    if [ -n "${1:-}" ] && ! wait_until "$1" gone "$VIEWER"; then
        kill "$VIEWER" 2>/dev/null
        wait "$VIEWER" 2>/dev/null
        VIEWER_CODE=124
        return
    fi
    wait "$VIEWER" 2>/dev/null
    VIEWER_CODE=$?
}

# run_viewer <name> <seconds>: a whole session, start to finish.
run_viewer() {
    start_viewer "$@"
    wait_viewer
}

connected() { wait_until 20 contains "$DIR/$1.out" '^connected after'; }

# A session that ran to its end, with video, on the first connection.
expect_session() {
    local out=$DIR/$1.out
    check "$1: the viewer finished cleanly (exit code $VIEWER_CODE)" test "$VIEWER_CODE" -eq 0
    check "$1: video frames arrived" test "$(frames_of "$out")" -gt 0
    check "$1: the session did not drop" lacks "$out" '^reconnecting'
}

stop_all() {
    local pid
    if [ ${#PIDS[@]} -gt 0 ]; then
        for pid in "${PIDS[@]}"; do
            kill -CONT "$pid" 2>/dev/null   # a stopped process ignores the rest
            kill "$pid" 2>/dev/null
        done
        for pid in "${PIDS[@]}"; do
            wait "$pid" 2>/dev/null
        done
    fi
    PIDS=()
    { exec 9>&-; } 2>/dev/null
    if [ -n "$CLIPBOARD_SAVED" ]; then
        LC_CTYPE=UTF-8 pbcopy <"$CLIPBOARD_SAVED"
        rm -f "$CLIPBOARD_SAVED"
        CLIPBOARD_SAVED=''
    fi
}

# --------------------------------------------------------------- scenarios

scenario_session() {
    start_signaling
    start_agent
    run_viewer first 4
    expect_session first
}

# The password is proved between viewer and agent and never sent (ADR-0011),
# so it is the agent, not the server, that turns a wrong one down.
scenario_wrong_password() {
    start_signaling
    start_agent
    start_viewer wrong 3 not-the-password
    wait_viewer 20
    check "the wrong password was rejected" contains "$DIR/wrong.out" 'invalid credentials'
    check "no session came of it" lacks "$DIR/wrong.out" '^connected after'
    check "the agent reported the attempt" contains "$DIR/agent.log" 'Intento de conexión rechazado'
    run_viewer right 3
    expect_session right
}

# Each side waits at most 300 ms for its ICE candidates (ADR-0008). Before
# that, a STUN server that never answers cost 4 s per side.
scenario_stun_unreachable() {
    start_signaling
    start_agent --stun stun:10.255.255.1:3478
    run_viewer first 2
    expect_session first
    local ms
    ms=$(connect_ms "$DIR/first.out")
    check "connected in under 2 s although STUN never answers (took ${ms:-?} ms)" test "${ms:-99999}" -lt 2000
}

scenario_signaling_restart() {
    start_signaling
    start_agent
    run_viewer before 3
    expect_session before

    stop_signaling
    sleep 2
    start_signaling
    check "the agent registered again after the server restarted" \
        wait_until 45 has_lines "$DIR/signaling.log" "agent $ID online" 2
    run_viewer after 3
    expect_session after

    # Media and input are peer-to-peer: losing the server mid-session is not
    # losing the session.
    start_viewer during 10
    check "during: connected" connected during
    sleep 4
    stop_signaling
    wait_viewer
    expect_session during

    start_signaling
    check "the agent registered again after the session that outlived the server" \
        wait_until 45 has_lines "$DIR/signaling.log" "agent $ID online" 3
}

# Frozen, not closed: no FIN, no RST. Only the keep-alive pings can tell.
scenario_signaling_frozen() {
    start_signaling
    start_agent
    kill -STOP "$SIG"
    check "the agent noticed the silent server within 60 s" \
        wait_until 60 contains "$DIR/agent.log" 'Sin conexión con el servidor'
    kill -CONT "$SIG"
    check "the agent registered again once the server answered" \
        wait_until 45 has_lines "$DIR/agent.log" 'listo para recibir' 2
    run_viewer after 3
    expect_session after
}

# Checks shared by the two scenarios where the viewer has to come back.
expect_reconnection() {
    local out=$DIR/$1.out at_reconnect
    check "the viewer finished cleanly (exit code $VIEWER_CODE)" test "$VIEWER_CODE" -eq 0
    check "the viewer reported the drop" contains "$out" '^reconnecting'
    check "the viewer connected a second time" has_lines "$out" '^connected after' 2
    at_reconnect=$(sed -n -E 's/^connected after .*frames so far: ([0-9]+)\)/\1/p' "$out" | tail -1)
    check "video kept arriving after the reconnection" test "$(frames_of "$out")" -gt "${at_reconnect:-999999}"
}

scenario_reconnect_crash() {
    start_signaling
    start_agent
    VV_SMOKE_RECONNECT=120 start_viewer viewer 20
    check "connected" connected viewer
    sleep 4
    kill -9 "$AGENT"
    wait "$AGENT" 2>/dev/null
    sleep 3
    start_agent
    wait_viewer
    expect_reconnection viewer
}

# The agent stops answering for 45 s (a network outage, a PC asleep) and
# then carries on. ICE needs about 30 s to call the connection failed, and
# that goes for the agent too: if on waking it does not get to read that the
# viewer hung up, it stays busy with the old session for as long. The viewer
# is given time for that slower path as well.
scenario_reconnect_freeze() {
    start_signaling
    start_agent
    VV_SMOKE_RECONNECT=120 start_viewer viewer 100
    check "connected" connected viewer
    sleep 4
    kill -STOP "$AGENT"
    sleep 45
    kill -CONT "$AGENT"
    wait_viewer
    expect_reconnection viewer
    check "the drop was detected as a lost connection" \
        contains "$DIR/viewer.out" 'se perdió la conexión con el equipo remoto'
}

# The viewer gives up while the agent's user is still deciding. The question
# must not stay behind: answered later, it would be a yes to nobody, or to
# whoever asks next.
scenario_consent_withdrawn() {
    start_signaling
    start_asking_agent
    start_viewer impatient 60 "$OTP"
    check "the agent asked its user" asked 1
    kill "$VIEWER"
    wait "$VIEWER" 2>/dev/null
    check "the question was withdrawn when the viewer left" \
        wait_until 10 contains "$DIR/agent.log" 'La solicitud de acceso se retiró'
    answer s   # the yes that came too late
    sleep 1

    start_viewer viewer 3 "$OTP"
    check "the next viewer is asked about too" asked 2
    sleep 2
    check "the late yes did not let the next viewer in" lacks "$DIR/viewer.out" '^connected after'
    answer s
    wait_viewer 30
    expect_session viewer
}

# Consent per session: the one-time password rotates and someone would have
# to accept again, so a dropped session must simply end.
scenario_assisted() {
    start_signaling
    start_asking_agent
    VV_SMOKE_RECONNECT=120 start_viewer viewer 20 "$OTP"
    check "the agent asked its user" asked 1
    answer s
    check "connected (consent given)" connected viewer
    sleep 3
    kill -9 "$AGENT"
    wait "$AGENT" 2>/dev/null
    wait_viewer 20
    check "the viewer ended when the session dropped (exit code $VIEWER_CODE)" \
        contains "$DIR/viewer.out" 'session ended early'
    check "the viewer did not try to reconnect" lacks "$DIR/viewer.out" '^reconnecting'
}

# The pipes between the two processes of the Windows service, within one.
scenario_split() {
    start_signaling
    AGENT_FLAGS='--no-clipboard --split' start_agent
    run_viewer first 4
    expect_session first
    run_viewer second 3
    expect_session second
    # Closing goes the way the service does it: through the desktop's side.
    VV_SMOKE_RECONNECT=120 start_viewer viewer 30
    check "connected" connected viewer
    sleep 2
    kill -INT "$AGENT"
    check "the agent exited within 5 s of the interrupt" wait_until 5 gone "$AGENT"
    wait_viewer 10
    check "the viewer was told the remote side ended the session" \
        contains "$DIR/viewer.out" 'sesión finalizada por el equipo remoto'
    check "the viewer did not try to reconnect" lacks "$DIR/viewer.out" '^reconnecting'
}

# Ctrl+C on the agent is a deliberate end: the viewer is told, and does not
# come back even though it is allowed to reconnect after a drop.
scenario_goodbye() {
    start_signaling
    start_agent
    VV_SMOKE_RECONNECT=120 start_viewer viewer 30
    check "connected" connected viewer
    sleep 3
    kill -INT "$AGENT"
    check "the agent exited within 5 s of the interrupt" wait_until 5 gone "$AGENT"
    wait "$AGENT" 2>/dev/null
    local code=$?
    check "the agent exited with code 0 (got $code)" test "$code" -eq 0
    wait_viewer 10
    check "the viewer was told the remote side ended the session" \
        contains "$DIR/viewer.out" 'sesión finalizada por el equipo remoto'
    check "the viewer did not try to reconnect" lacks "$DIR/viewer.out" '^reconnecting'
    check "the agent recorded a deliberate end" contains "$DIR/agent.log" 'ended on this device'
}

scenario_self_test() {
    (cd "$DIR" && "$AGENT_BIN" --self-test --self-test-seconds 4 >selftest.out 2>&1)
    local code=$?
    check "the self-test passed (exit code $code)" test "$code" -eq 0
    check "the report says every session got video" \
        contains "$DIR/vv-report.txt" 'Todas las pruebas recibieron vídeo'
}

# Opt-in: the agent's side of this is the real clipboard of this machine.
scenario_clipboard() {
    local from_viewer='del viewer: "ñ" €'
    CLIPBOARD_SAVED=$DIR/clipboard.saved
    LC_CTYPE=UTF-8 pbpaste >"$CLIPBOARD_SAVED"
    printf 'copiado antes de la sesion' | LC_CTYPE=UTF-8 pbcopy

    start_signaling
    AGENT_FLAGS='' start_agent
    VV_SMOKE_CLIPBOARD=$from_viewer start_viewer viewer 8
    check "connected" connected viewer
    sleep 2
    check "the viewer's text reached this machine's clipboard" \
        test "$(LC_CTYPE=UTF-8 pbpaste)" = "$from_viewer"
    printf 'del agente\nsegunda linea' | LC_CTYPE=UTF-8 pbcopy
    sleep 1.5
    wait_viewer
    local out=$DIR/viewer.out
    check "text copied during the session reached the viewer" contains "$out" '^clipboard from agent: del agente$'
    check "with its line break" contains "$out" '^segunda linea$'
    check "what was copied before the session stayed here" lacks "$out" 'copiado antes de la sesion'
    check "the viewer's own text was not sent back to it" lacks "$out" 'clipboard from agent: del viewer'
}

# -------------------------------------------------------------------- main

usage() { sed -n '2,/^$/p' "$0" | sed -E 's/^# ?//'; }

list() {
    echo "$SCENARIOS" | awk -F: 'NF == 3 { printf "  %-20s %-10s %s\n", $1, "(" $2 ")", $3 }'
}

kind_of() { echo "$SCENARIOS" | awk -F: -v n="$1" '$1 == n { print $2 }'; }

QUICK=0 WITH_CLIPBOARD=0 KEEP=0
SELECTED=()
for arg in "$@"; do
    case $arg in
        --quick) QUICK=1 ;;
        --clipboard) WITH_CLIPBOARD=1 ;;
        --keep) KEEP=1 ;;
        --list) list; exit 0 ;;
        -h | --help) usage; exit 0 ;;
        -*) echo "unknown option: $arg" >&2; exit 2 ;;
        *)
            [ -n "$(kind_of "$arg")" ] || { echo "unknown scenario: $arg (see --list)" >&2; exit 2; }
            SELECTED+=("$arg")
            ;;
    esac
done
if [ ${#SELECTED[@]} -eq 0 ]; then
    while IFS=: read -r name kind _; do
        [ -n "$name" ] || continue
        [ "$kind" = slow ] && [ "$QUICK" -eq 1 ] && continue
        [ "$kind" = clipboard ] && [ "$WITH_CLIPBOARD" -eq 0 ] && continue
        SELECTED+=("$name")
    done <<<"$SCENARIOS"
fi

command -v cargo >/dev/null || { echo "cargo not found in PATH" >&2; exit 2; }
command -v node >/dev/null || { echo "node not found in PATH" >&2; exit 2; }
[ -x "$ROOT/services/signaling/node_modules/.bin/tsx" ] ||
    { echo "run 'npm install' in services/signaling first" >&2; exit 2; }
if (exec 3<>"/dev/tcp/127.0.0.1/$PORT") 2>/dev/null; then
    echo "port $PORT is in use; set VV_E2E_PORT to another one" >&2
    exit 2
fi

echo "Building the agent and the headless viewer (release)..."
(cd "$ROOT" && cargo build --release --quiet -p vv-agent &&
    cargo build --release --quiet -p vv-engine --example headless_viewer) || exit 2

TMP=${TMPDIR:-/tmp}
WORK=$(mktemp -d "${TMP%/}/vv-e2e.XXXXXX")
trap 'stop_all; exit 130' INT TERM
trap stop_all EXIT

for name in "${SELECTED[@]}"; do
    DIR=$WORK/$name
    mkdir -p "$DIR"
    PROBLEMS=()
    printf '%-20s ' "$name"
    if [ "$name" = clipboard ] && ! command -v pbcopy >/dev/null; then
        echo "skipped (needs pbcopy/pbpaste: macOS only)"
        continue
    fi
    started=$SECONDS
    "scenario_${name//-/_}"
    stop_all
    if [ ${#PROBLEMS[@]} -eq 0 ]; then
        echo "ok      ($((SECONDS - started)) s)"
    else
        echo "FAILED  ($((SECONDS - started)) s)"
        for problem in "${PROBLEMS[@]}"; do
            echo "    - $problem"
        done
        echo "    logs: $DIR"
        FAILED+=("$name")
    fi
done

echo
if [ ${#FAILED[@]} -gt 0 ]; then
    echo "Failed: ${#FAILED[@]} of ${#SELECTED[@]} (${FAILED[*]})"
    echo "Logs kept in $WORK"
    exit 1
fi
echo "Passed: ${#SELECTED[@]} of ${#SELECTED[@]}."
if [ "$KEEP" -eq 1 ]; then
    echo "Logs kept in $WORK"
else
    rm -rf "$WORK"
fi
