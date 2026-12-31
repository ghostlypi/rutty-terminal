# rutty-terminal

The terminal emulator of [rutty](https://jit.ghostlypi.com/ghostlypi/rutty): it reads what programs print and keeps the screen, history and
selection. It draws nothing. The crate is called `rutty-term`.

- `Parser` feeds a program's output to a `Term`, and `Term` is what the window reads lines from.
- `Pty` runs the program. `Listener` hears about titles, answers and the clipboard.
- A cell takes 8 bytes on screen, and 1, 4 or 8 in the history, depending on what is in it.

## Checks

    ./ci.sh          # everything; about a minute once built
    cargo test       # without the comparison and the speed test

`tests/` has rutty's own cases and those of Ghostty, libvterm and Alacritty; [tests/README.md](tests/README.md)
explains the format. `compare/` runs random output through this emulator and through Alacritty's, stops at
the first difference, and times both: `cargo run --release -- 1 10000` there compares 10,000 sessions.

What is missing is listed in `tests/known.txt`.

## License

[BSD 3-Clause](LICENSE). The test cases taken from other projects have their own licences, in
`tests/LICENSES`, and so do the libraries in `compare/vendor/`.
