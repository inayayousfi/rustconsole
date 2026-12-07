#!/usr/bin/env bash
# Development lab: measure a real stream from the Windows development host without a
# display. See docs/lab.md for the setup this needs and the meaning of each command.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
config="$root/.lab/config"
[[ -f $config ]] && source "$config"
: "${LAB_SSH:?set LAB_SSH (ssh destination of the Windows host) in .lab/config}"
: "${LAB_HOST:?set LAB_HOST (address of the Windows host seen from here) in .lab/config}"
: "${LAB_WINDOWS_WORKSPACE:?set LAB_WINDOWS_WORKSPACE (Windows folder for the copy) in .lab/config}"
LAB_RELAY_PORT=${LAB_RELAY_PORT:-47997}
runs="$root/.lab/runs"
# LAB_BINARY runs another build of the lab, for example to compare two player versions.
lab="${LAB_BINARY:-$root/target/release/rustconsole-lab}"

# Runs a PowerShell script on the Windows host. Encoding keeps multi-line scripts and
# quotes intact through SSH.
windows() {
  local encoded
  encoded=$(printf '%s' "\$ProgressPreference = 'SilentlyContinue'; $1" | iconv -t UTF-16LE | base64 -w0)
  ssh -o BatchMode=yes -o LogLevel=ERROR "$LAB_SSH" "powershell -NoProfile -NonInteractive -EncodedCommand $encoded"
}

windows_script() {
  windows "& '$LAB_WINDOWS_WORKSPACE\\scripts\\lab-windows.ps1' -Action $1 ${2:+-Name $2}"
}

# save NAME keeps a copy of the built host; use NAME runs that copy, to compare versions without
# rebuilding.
kept_host() {
  [[ ${2:-} =~ ^[A-Za-z0-9_-]+$ ]] || { echo "usage: scripts/lab.sh $1 NAME" >&2; exit 2; }
  windows_script "$1" "$2"
}

sync() {
  local archive
  archive=$(mktemp --suffix=.tar)
  (cd "$root" && git ls-files -co --exclude-standard -z | tar --null -cf "$archive" -T -)
  scp -q -o BatchMode=yes -o LogLevel=ERROR "$archive" "$LAB_SSH:rustconsole-lab-source.tar"
  rm -f "$archive"
  # Everything but the build cache and the running binaries is replaced, so files deleted
  # here disappear there too.
  windows "
    \$ErrorActionPreference = 'Stop'
    New-Item -ItemType Directory -Force '$LAB_WINDOWS_WORKSPACE' | Out-Null
    Get-ChildItem -Force '$LAB_WINDOWS_WORKSPACE' | Where-Object Name -notin 'target','run' | Remove-Item -Recurse -Force
    tar -xf (Join-Path \$env:USERPROFILE 'rustconsole-lab-source.tar') -C '$LAB_WINDOWS_WORKSPACE'
    Remove-Item (Join-Path \$env:USERPROFILE 'rustconsole-lab-source.tar')
    'synced'
  "
}

build_lab() {
  [[ -n ${LAB_BINARY:-} ]] && return
  (cd "$root" && cargo build --release --locked -q -p rustconsole-lab)
}

# stream NAME [--scenario FILE] [--seconds N] [--max-mbps N] [--fps N] [--max-delay MS]
stream() {
  local name=$1 scenario="" seconds=60 max_mbps=100 fps=120 max_delay=100
  shift
  while (($#)); do
    case $1 in
      --scenario) scenario=$2 ;;
      --seconds) seconds=$2 ;;
      --max-mbps) max_mbps=$2 ;;
      --fps) fps=$2 ;;
      --max-delay) max_delay=$2 ;;
      *) echo "unknown option $1" >&2; exit 2 ;;
    esac
    shift 2
  done
  build_lab
  mkdir -p "$runs"
  local output address relay_pid=""
  output="$runs/$(date +%Y%m%d-%H%M%S)-$name.jsonl"
  address="$LAB_HOST:47998"
  if [[ -n $scenario ]]; then
    [[ -f $scenario ]] || scenario="$root/scripts/lab-scenarios/$scenario"
    "$lab" relay --listen "127.0.0.1:$LAB_RELAY_PORT" --target "$address" \
      --scenario "$scenario" --seconds $((seconds + 15)) >"${output%.jsonl}.relay.log" 2>&1 &
    relay_pid=$!
    address="127.0.0.1:$LAB_RELAY_PORT"
    sleep 0.5
  fi
  "$lab" stream --address "$address" --seconds "$seconds" --output "$output" \
    --maximum-megabits "$max_mbps" --frames-per-second "$fps" \
    --maximum-delay-milliseconds "$max_delay" --frames-output "${output%.jsonl}.frames" \
    2>"${output%.jsonl}.player.log" || {
    echo "stream failed; last player log lines:" >&2
    tail -5 "${output%.jsonl}.player.log" >&2
  }
  [[ -n $relay_pid ]] && kill "$relay_pid" 2>/dev/null && wait "$relay_pid" 2>/dev/null || true
  echo "== $name  ($output)"
  "$lab" summary "$output" --skip-seconds 3
}

# suite: every scenario in scripts/lab-scenarios, plus a direct run, one after another.
suite() {
  local seconds=${1:-60}
  # One failed run is a result too, so the suite goes on to the next scenario.
  stream direct --seconds "$seconds" || true
  for file in "$root"/scripts/lab-scenarios/*.txt; do
    local name max
    name=$(basename "$file" .txt)
    # A scenario may name the user's bitrate cap in a "# max-mbps N" line.
    max=$(sed -n 's/^# max-mbps \([0-9.]*\).*/\1/p' "$file")
    stream "$name" --scenario "$file" --seconds "$seconds" --max-mbps "${max:-100}" || true
  done
}

case ${1:-} in
  sync) sync ;;
  build) windows_script build ;;
  start) windows_script start ;;
  stop) windows_script stop ;;
  status) windows_script status ;;
  save) kept_host save "${2:-}" ;;
  use) kept_host use "${2:-}" && windows_script start ;;
  up) sync && windows_script build && windows_script start ;;
  stream) shift; stream "$@" ;;
  suite) shift; suite "$@" ;;
  *)
    echo "usage: scripts/lab.sh up|sync|build|start|stop|status|save NAME|use NAME|stream NAME [options]|suite [SECONDS]" >&2
    exit 2
    ;;
esac
