#!/usr/bin/env bash
# Scheduled Phase 2 Loopback Transition Script (2026-12-06 23:30 CST)
#
# Idempotently stops any active Phase 1 acoustic evaluation run, verifies
# Jetson readiness, runs eval_pipeline.py --mode loopback (with --vram-stress
# on full scheduled runs), and records outputs & logs under assets/out/.
#
# Usage:
#   tools/phase2_loopback_transition.sh [options]
#
# Options:
#   --target <ssh_target>      Jetson SSH target (defaults to MOZART_JETSON)
#   --manifest <path>          Manifest JSON path
#   --audio-dir <path>         Directory containing WAV test suite
#   --out-dir <path>           Explicit evaluation output dir (optional)
#   --out-root <path>          Base output root (default: ../assets/out)
#   --phase1-pid-file <path>   PID file for active Phase 1 acoustic harness
#   --smoke-case <id>          Run only a single loopback case (no marker written)
#   --iter <tag>               Iteration label (default: phase2_iter0)
#   --dry-run                  Validate locks, SSH, and commands without changes
#   --force                    Run even if completion marker already exists
#   -h, --help                 Show this help
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
REPO_DIR=$(cd "$SCRIPT_DIR/.." && pwd)
DEFAULT_OUT_ROOT=$(realpath -m "$REPO_DIR/../assets/out")
DEFAULT_AUDIO_DIR=$(realpath -m "$REPO_DIR/../assets/20261206_test_suite")
DEFAULT_MANIFEST="$SCRIPT_DIR/test_suite_manifest.json"

TARGET=${MOZART_JETSON:-}
MANIFEST=$DEFAULT_MANIFEST
AUDIO_DIR=$DEFAULT_AUDIO_DIR
OUT_ROOT=$DEFAULT_OUT_ROOT
OUT_DIR=""
PHASE1_PID_FILE=""
SMOKE_CASE=""
ITER_TAG="phase2_iter0"
DRY_RUN=0
FORCE=0

usage() {
  sed -n '2,23p' "$0" | sed 's/^# \{0,1\}//' >&2
}

while [ $# -gt 0 ]; do
  case "$1" in
    -h|--help) usage; exit 0 ;;
    --target) TARGET=${2:?missing --target}; shift 2 ;;
    --manifest) MANIFEST=${2:?missing --manifest}; shift 2 ;;
    --audio-dir) AUDIO_DIR=${2:?missing --audio-dir}; shift 2 ;;
    --out-dir) OUT_DIR=${2:?missing --out-dir}; shift 2 ;;
    --out-root) OUT_ROOT=${2:?missing --out-root}; shift 2 ;;
    --phase1-pid-file) PHASE1_PID_FILE=${2:?missing --phase1-pid-file}; shift 2 ;;
    --smoke-case) SMOKE_CASE=${2:?missing --smoke-case}; shift 2 ;;
    --iter) ITER_TAG=${2:?missing --iter}; shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    --force) FORCE=1; shift ;;
    *) echo "Unknown option: $1" >&2; usage; exit 2 ;;
  esac
done

[ -n "$TARGET" ] || { echo "Error: --target or MOZART_JETSON is required" >&2; exit 2; }
mkdir -p "$OUT_ROOT"
[ -n "$PHASE1_PID_FILE" ] || PHASE1_PID_FILE="$OUT_ROOT/.phase1_acoustic.pid"

LOCK_FILE="$OUT_ROOT/.phase2_transition.lock"
MARKER_FILE="$OUT_ROOT/.phase2_completed"
TS=$(date +%Y%m%d-%H%M%S)
[ -n "$OUT_DIR" ] || OUT_DIR="$OUT_ROOT/${TS}_phase2-loopback_${ITER_TAG}"
TRANSITION_LOG="$OUT_ROOT/${TS}_phase2_transition.log"

exec 9>"$LOCK_FILE"
if ! flock -n 9; then
  echo "Another phase2 transition is already running (lock: $LOCK_FILE)" >&2
  exit 0
fi

if [ "$DRY_RUN" -eq 0 ] && [ -z "$SMOKE_CASE" ] && [ "$FORCE" -eq 0 ] && [ -f "$MARKER_FILE" ]; then
  echo "Phase 2 transition already completed ($(cat "$MARKER_FILE")). Use --force to re-run." >&2
  exit 0
fi

log() {
  local msg="[$(date -u +%Y-%m-%dT%H:%M:%SZ)] $*"
  echo "$msg"
  if [ "$DRY_RUN" -eq 0 ]; then
    echo "$msg" >> "$TRANSITION_LOG"
  fi
}

stop_phase1_if_running() {
  if [ ! -f "$PHASE1_PID_FILE" ]; then
    log "No Phase 1 PID file at $PHASE1_PID_FILE"
    return 0
  fi
  local pid
  pid=$(tr -d '[:space:]' < "$PHASE1_PID_FILE" || true)
  if [ -z "$pid" ] || ! kill -0 "$pid" 2>/dev/null; then
    log "Phase 1 PID ($pid) is not running; cleaning stale PID file"
    [ "$DRY_RUN" -eq 1 ] || rm -f "$PHASE1_PID_FILE"
    return 0
  fi
  if [ "$DRY_RUN" -eq 1 ]; then
    log "[dry-run] Would stop active Phase 1 process PID=$pid"
    return 0
  fi
  log "Stopping active Phase 1 process PID=$pid..."
  kill -TERM "$pid" 2>/dev/null || true
  for _ in $(seq 1 15); do
    if ! kill -0 "$pid" 2>/dev/null; then
      break
    fi
    sleep 1
  done
  if kill -0 "$pid" 2>/dev/null; then
    log "Phase 1 PID=$pid did not exit after 15s; sending SIGKILL"
    kill -KILL "$pid" 2>/dev/null || true
    sleep 1
  fi
  rm -f "$PHASE1_PID_FILE"
}

log "Phase 2 loopback transition starting (dry_run=$DRY_RUN, target=$TARGET, smoke_case=${SMOKE_CASE:-none})"
stop_phase1_if_running

# Verify Jetson SSH, passwordless sudo, and snd-aloop availability without altering service state
SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=5 -o ServerAliveCountMax=3)
PROBE_OUT=$(ssh "${SSH_OPTS[@]}" "$TARGET" 'bash -s' <<'REMOTE'
set -euo pipefail
sudo -n true
SVC_STATE=$(systemctl is-active mozart.service || true)
ALOOP_OK=$(aplay -l 2>/dev/null | grep -c 'Loopback' || true)
echo "sudo=ok svc=$SVC_STATE aloop_matches=$ALOOP_OK"
[ "$ALOOP_OK" -ge 1 ] || { echo "Error: snd-aloop device not found (aloop_matches=$ALOOP_OK)" >&2; exit 1; }
REMOTE
)
log "Jetson probe: $PROBE_OUT"

CMD=(
  python3 "$SCRIPT_DIR/eval_pipeline.py"
  --mode loopback
  --target "$TARGET"
  --manifest "$MANIFEST"
  --audio-dir "$AUDIO_DIR"
  --out-dir "$OUT_DIR"
  --phase phase2-loopback
  --iter "$ITER_TAG"
)
if [ -n "$SMOKE_CASE" ]; then
  CMD+=(--case "$SMOKE_CASE")
else
  CMD+=(--vram-stress)
fi

if [ "$DRY_RUN" -eq 1 ]; then
  log "[dry-run] Would execute: ${CMD[*]}"
  log "[dry-run] Marker $MARKER_FILE NOT written"
  exit 0
fi

# Wait briefly for Jetson queues/processes from any stopped Phase 1 run to settle
sleep 2

log "Executing: ${CMD[*]}"
"${CMD[@]}" 2>&1 | tee -a "$TRANSITION_LOG"
RC=${PIPESTATUS[0]}

if [ "$RC" -ne 0 ]; then
  log "Phase 2 evaluation failed with exit code $RC"
  exit "$RC"
fi

if [ -z "$SMOKE_CASE" ]; then
  printf 'completed_utc=%s out_dir=%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$OUT_DIR" > "$MARKER_FILE"
  log "Wrote completion marker: $MARKER_FILE"
else
  log "Smoke case ($SMOKE_CASE) finished; completion marker NOT written"
fi

log "Phase 2 loopback transition complete -> $OUT_DIR"
