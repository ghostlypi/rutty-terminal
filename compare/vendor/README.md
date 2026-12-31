# Vendored libraries

Only the comparison in `compare/` uses these; rutty itself does not. They stay patched so that
an intended difference does not hide a real one.


`vte` 0.15.0 and `alacritty_terminal` 0.26.0 from crates.io, without their tests, plus:

- Runs of printable ASCII go to the grid a row at a time instead of a character at a time:
  `Perform::print_ascii` and `ascii_run` in vte, `Handler::input_ascii` in both.
- Scrolling prefetches the row it will reuse 16 lines later (`Storage::prefetch_next`). With a
  long history that row is not in the processor's caches, which was most of the cost of a line.
- `Config::compact_history` packs history as it scrolls away: `grid/packed.rs` (blocks of 64 lines),
  `term/packed.rs` (the format), `Storage::cold`. Resizing goes through it block by block. Off, the
  storage works as before. `FIRST=1 SEEDS=1000 cargo test --release packed_history` compares both on
  random output.
- Bugs of the original fixed: the scroll position ran past the end of history when part of the screen
  scrolled; old background colors came back after widening the window; copying up to a wide character
  that had wrapped took the character above instead.
- More bugs fixed, found by comparing: deleting characters erased text before the cursor; a scroll region
  below the screen; erasing above the cursor on the second line left the first; half of a wide character stayed
  behind after erasing, inserting and deleting; a character was lost after one cut in two between reads;
  a tab dropped accents; scrolling below the top moved the view.
- Changed with rutty 0.1.5, after the tests of other terminals: cursor up and down stop at the scroll region; positions
  in origin mode; IL and DL go to column 0 and end wrapped lines; ICH, DCH and ECH forget a pending wrap; DECALN homes the
  cursor; SGR 21 is a double underline; 1049 always clears; a shorter window keeps text below the cursor.
