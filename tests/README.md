# Tests of the emulator

`cargo test -p rutty-term` runs them; `./ci.sh` in the project's folder runs everything.

- `cases/rutty.case`: rutty's own. Every bug found gets a case.
- `cases/ghostty.case`, `cases/libvterm.case`: the tests of those two, turned into cases by `import.py`.
- `cases/alacritty/`: recordings of vim, tmux, htop, vttest and others with every cell they must leave.
- `known.txt`: where rutty differs, and why. `MISSING` is a to-do list. A case that starts to pass must leave it.

A case is a `# name` and steps, one per line; arguments are JSON.

    size LINES COLS HISTORY      a new terminal
    send "text\u001b[m"
    resize LINES COLS
    screen ["line", "line"]      all lines, without blanks at the end; joined: wrapped ones as one
    line N "text"                rect TOP LEFT BOTTOM RIGHT ["text"]
    row N / col N / pending true the cursor, and whether the next character wraps
    history N                    lines in it
    reply "text"                 what the terminal answered since the last time
    pen "bold" 1                 what a character written now looks like
    char|cluster|width|marked|linked|back HISTORY LINE COL VALUE     a cell
    wraps HISTORY LINE true      with HISTORY true, lines count from its start

`CASE="reverse wrap" cargo test -p rutty-term --test conformance -- --nocapture` shows how matching cases do.
`import.py SOURCES` makes the files again from newer checkouts.
