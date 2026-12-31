#!/bin/bash
# Every check of the emulator: ./ci.sh [SESSIONS]. About a minute once built.
#   emulator  its own tests, and those of Alacritty, Ghostty and libvterm (tests/)
#   compare   random output through it and through Alacritty's emulator; new sessions every time
#   speed     it must stay well ahead of Alacritty's on the same machine
set -uo pipefail
cd "$(dirname "$0")"
sessions=${1:-20000}
first=${FIRST:-$(( $(date +%s) * 1000 ))}
out=${OUT:-$PWD/target/ci}
mkdir -p "$out"
export CARGO_TARGET_DIR=$out/build
failed=0
report() { if [ "$2" = 0 ]; then echo "ok      $1"; else echo "FAILED  $1, see $out/$1.txt"; tail -n "${3:-40}" "$out/$1.txt"; failed=1; fi; }

# Building first, so that nothing is timed or timed out while the compiler runs.
cargo test -p rutty-term --no-run --locked > "$out/build-emulator.txt" 2>&1; report build-emulator $?
(cd compare && cargo build --release --locked && cargo build --profile speed --locked) > "$out/build-compare.txt" 2>&1; report build-compare $?
[ $failed = 0 ] || exit 1

cargo test -p rutty-term --locked --no-fail-fast -- --nocapture > "$out/emulator.txt" 2>&1 & tests=$!
"$CARGO_TARGET_DIR/release/compare" "$first" "$sessions" "$(nproc)" > "$out/compare.txt" 2>&1 & compare=$!
wait $tests; report emulator $? 80
wait $compare; r=$?; report compare $r
[ $r = 0 ] || echo "        again: $CARGO_TARGET_DIR/release/compare SEED 1, with the seed from above"
grep -hE '^[a-z]+: [0-9]+ cases' "$out/emulator.txt" | sed 's/^/        /'
grep -h 'no difference' "$out/compare.txt" | sed 's/^/        /'

# Alone, and against the other emulator, so that it means the same on every machine.
[ -s "$out/speed/color.txt" ] || { mkdir -p "$out/speed" && python3 -I compare/gen.py "$out/speed"; }
"$CARGO_TARGET_DIR/speed/compare" speed "$out/speed/plain.txt" "$out/speed/color.txt" > "$out/speed.txt" 2>&1; r=$?
sed 's/^/        /' "$out/speed.txt"
[ $r = 0 ] && awk '{ for (i = 1; i <= NF; i++) if ($i == "rutty") a = $(i + 1); else if ($i == "before") b = $(i + 1)
  if (a < b * ($1 ~ /plain/ ? 1.7 : 1.15)) { print "too slow: " $0; bad = 1 } } END { exit bad || NR == 0 }' "$out/speed.txt" >> "$out/speed.txt"
report speed $? 5
exit $failed
