#!/usr/bin/env bash
# SCRATCH: record every decision of every adaptive controller that the closed-loop
# tests build, into the directory given as $1. Run from anywhere inside the repo.
# usage: golden.sh <out dir> [extra cargo args]
set -u
out=$(realpath -m "$1"); shift
rm -rf "$out"; mkdir -p "$out"
cd "$(git rev-parse --show-toplevel)"
GOLDEN_DIR="$out" cargo test --locked --no-fail-fast -p netanvil-core \
  --test queue_control --test closed_loop_control --test closed_loop_robustness \
  --test control_policies --test controller_behavior --test open_loop_response \
  --test any_valid_config "$@" 2>&1 | grep -E "^test result|^test .* FAILED|^error(\[|:)|Running" > "$out/RESULT.txt"
echo "files: $(ls "$out" | wc -l)" >> "$out/RESULT.txt"
cat "$out/RESULT.txt"
