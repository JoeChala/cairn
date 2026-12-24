#!/usr/bin/env bash
# Compares plain `uv sync` with `cairn init` on the same five projects.
#   bench/run.sh            (needs `cargo build --release` first, and network on the first run)
# Env: CAIRN=path/to/cairn  PYTHON=python3  N=number of projects (default 5)  WORK=dir to use (default: a fresh temp dir, removed at the end)
# The two cold columns are network-bound and vary a lot between runs; the repeat column and the disk column do not.
# Each tool gets its own cold uv cache, and that cache counts toward its disk use: cairn calls uv for
# resolving and downloading, so a cairn user has both folders.
set -euo pipefail

CAIRN=${CAIRN:-$(cd "$(dirname "$0")/.." && pwd)/target/release/cairn}
PYTHON=${PYTHON:-python3}
[ -x "$CAIRN" ] || { echo "build first: cargo build --release (looked for $CAIRN)"; exit 1; }
# A flaky connection otherwise fails a 15-minute run at the last project.
export UV_HTTP_TIMEOUT=${UV_HTTP_TIMEOUT:-120} UV_HTTP_RETRIES=${UV_HTTP_RETRIES:-8}
WORK=${WORK:-$(mktemp -d)}
mkdir -p "$WORK"
trap 'chmod -R u+w "$WORK" 2>/dev/null; rm -rf "$WORK"' EXIT

# The first five projects are fixed; more are made from a pool, two or three packages each, so they overlap the way real ones do.
N=${N:-5}
POOL=(requests flask django sqlalchemy numpy pandas matplotlib pytest rich httpx)
declare -A DEPS=(
  [p1]='"requests", "flask"'
  [p2]='"requests", "django"'
  [p3]='"flask", "sqlalchemy"'
  [p4]='"numpy", "pandas"'
  [p5]='"requests", "numpy", "matplotlib"'
)
PROJECTS=()
for ((i = 1; i <= N; i++)); do
  PROJECTS+=("p$i")
  [ -n "${DEPS[p$i]:-}" ] || DEPS[p$i]="\"${POOL[i % 10]}\", \"${POOL[(i + 3) % 10]}\", \"${POOL[(i + 7 + i / 10) % 10]}\""
done

now() { date +%s.%N; }
secs() { awk -v a="$1" -v b="$2" 'BEGIN { printf "%.1f", b - a }'; }
# One du call counts a hardlinked file once, which is what the disk really holds.
mb() { du -skc "$@" | tail -1 | awk '{ printf "%.0f", $1 / 1024 }'; }

make_projects() { # $1 = tool name
  for p in "${PROJECTS[@]}"; do
    mkdir -p "$WORK/$1/$p"
    printf '[project]\nname = "%s"\nversion = "0.1.0"\nrequires-python = ">=3.9"\ndependencies = [%s]\n' \
      "$p" "${DEPS[$p]}" > "$WORK/$1/$p/pyproject.toml"
  done
}

# Runs one command in one project; shows its output only if it fails, so a failure is not a silent exit.
step() {
  local log; log=$(cd "$WORK/$1/$2" && eval "$3" 2>&1) || { echo "FAILED in $1/$2: $3" >&2; echo "$log" | tail -15 >&2; exit 1; }
}

# run_tool NAME CACHE_DIR EXTRA_DIR 'command run inside each project'
run_tool() {
  local name=$1 cache=$2 extra=$3 cmd=$4
  make_projects "$name"
  export UV_CACHE_DIR=$cache
  local t0 t1 t2 t3 first rest again
  t0=$(now); step "$name" p1 "$cmd"; t1=$(now)
  for p in "${PROJECTS[@]:1}"; do step "$name" "$p" "$cmd"; done; t2=$(now)
  local disk
  disk=$(mb "$WORK/$name" "$cache" ${extra:+"$extra"})
  for p in "${PROJECTS[@]}"; do rm -rf "$WORK/$name/$p/.venv"; done
  t3=$(now)
  for p in "${PROJECTS[@]}"; do step "$name" "$p" "$cmd"; done
  local t4; t4=$(now)
  printf '| %s | %ss | %ss | %ss | %s MB |\n' "$name" "$(secs "$t0" "$t1")" "$(secs "$t1" "$t2")" "$(secs "$t3" "$t4")" "$disk"
}

echo "uv $(uv --version | cut -d' ' -f2), $($PYTHON --version), $(uname -sm), $(df -T "$WORK" | awk 'NR==2 {print $2}')"
echo
echo "| tool | first project (cold) | other projects | all $N again, venvs deleted | disk (venvs + caches) |"
echo '|---|---|---|---|---|'
run_tool "uv sync" "$WORK/cache-uv" "" "uv sync --python $PYTHON"
run_tool "uv sync + bytecode" "$WORK/cache-uvb" "" "uv sync --python $PYTHON --compile-bytecode"
CAIRN_HOME=$WORK/home run_tool "cairn init" "$WORK/cache-cairn" "$WORK/home" "$CAIRN init --python $PYTHON"
