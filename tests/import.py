#!/usr/bin/env python3
"""Turns the tests of other terminals into cases/*.case and cases/alacritty/, for conformance.rs.

    import.py SOURCES       where SOURCES has checkouts named ghostty, libvterm and alacritty

What cannot be said in escape sequences (their internals) is left out; the counts at the end say how much."""
import json, os, re, sys, zlib

src, out = sys.argv[1], os.path.join(os.path.dirname(os.path.abspath(__file__)), "cases")
J = lambda s: json.dumps(s, ensure_ascii=True)
E = "\x1b"


class Skip(Exception):
    pass


class Case:
    def __init__(self, name):
        self.name, self.lines, self.checks = name, [], 0

    def send(self, s):
        if self.lines and self.lines[-1][0] == "send":
            self.lines[-1][1] += s
        else:
            self.lines.append(["send", s])

    def do(self, verb, *args):
        self.lines.append([verb, *args])

    def check(self, verb, *args):
        self.checks += 1
        self.do(verb, *args)

    def text(self):
        return "\n".join(["# " + self.name] + [" ".join([l[0]] + [J(a) for a in l[1:]]) for l in self.lines]) + "\n"


def trim(lines):
    lines = [l.rstrip(" ") for l in lines]
    while lines and not lines[-1]:
        lines.pop()
    return lines


def save(name, cases, dropped, about):
    seen, text = {}, about
    for c in cases:
        seen[c.name] = n = seen.get(c.name, 0) + 1
        if n > 1:
            c.name += f" ({n})"
        text += "\n" + c.text()
    open(os.path.join(out, name), "w").write(text)
    print(f"{name}: {len(cases)} cases, {sum(c.checks for c in cases)} checks; {len(dropped)} left out")
    why = {}
    for d in dropped:
        why[d] = why.get(d, 0) + 1
    if os.environ.get("WHY"):
        for k, n in sorted(why.items(), key=lambda x: -x[1])[:60]:
            print(f"   {n} {k[:150]}")


# Ghostty: statements of `test "..." { ... }` in Terminal.zig, by pattern.
MODES = {"enable_left_and_right_margin": "?69", "enable_mode_3": "?40", "grapheme_cluster": "?2027", "insert": "4", "keypad_keys": "?66", "linefeed": "20",
         "origin": "?6", "reverse_wrap": "?45", "reverse_wrap_extended": "?1045", "synchronized_output": "?2026", "wraparound": "?7"}
COLORS = "black red green yellow blue magenta cyan white bright_black bright_red bright_green bright_yellow bright_blue bright_magenta bright_cyan bright_white".split()
N = r"(0x[0-9A-Fa-f]+|\d+)"


def zig(s):
    s = re.sub(r"\\u\{([0-9A-Fa-f]+)\}", lambda m: chr(int(m[1], 16)), s)
    b = re.sub(r"\\(x[0-9A-Fa-f]{2}|.)", lambda m: chr(int(m[1][1:], 16)) if m[1][0] == "x" else {"n": "\n", "r": "\r", "t": "\t"}.get(m[1], m[1]), s)
    if any(0x80 <= ord(c) < 0x100 for c in b) and r"\x" in s:
        raise Skip("raw bytes")
    return b


def char(s):
    return zig(s[1:-1]) if s[0] == "'" else chr(int(s, 0))


def statements(body):
    cur = ""
    for line in body:
        line = re.sub(r"\s*//.*$", "", line) if '"' not in line else re.sub(r";\s*//.*$", ";", line)
        line = line.strip()
        if not line or line.startswith("//") or not cur and line in "{}":
            continue
        cur += (" " if cur else "") + line
        bare = re.sub(r"'(\\.|[^'])*'|\"(\\.|[^\"])*\"", "", cur)
        if all(bare.count(a) == bare.count(b) for a, b in ("()", "{}")) and bare[-1] in ";}":
            yield re.sub(r"\s+", " ", cur) if '"' not in cur else cur
            cur = ""
        elif bare.count("(") == bare.count(")") and bare.endswith("{"):
            raise Skip("block: " + re.sub(r"\d+", "N", cur))


def ghostty():
    cases, dropped = [], []
    text = open(src + "/ghostty/src/terminal/Terminal.zig").read()
    for m in re.finditer(r'^test "(.*?)" \{\n(.*?)^\}', text, re.M | re.S):
        c = Case(m[1])
        if not m[1].startswith("Terminal: ") or "error.OutOfMemory" in m[2] or "tripwire" in m[2]:
            dropped.append("about Ghostty's insides")
            continue
        c.name = m[1][10:]
        try:
            one(c, m[2])
            if not c.checks:
                raise Skip("nothing left to check")
            cases.append(c)
        except Skip as e:
            dropped.append(str(e))
    save("ghostty.case", cases, dropped, "# From Ghostty, src/terminal/Terminal.zig. MIT, see LICENSES. Made by import.py.\n")


def unroll(body):
    """Writes out `for (0..5) |x| {`."""
    f = re.search(r"init\([^;]*?;", body, re.S)
    size = dict(re.findall(r"\.(cols|rows) = (\d+)", f[0])) if f else {}

    def loop(m):
        a, b = (size.get(x[2:], x) if x.startswith("t.") else x for x in (m[2], m[3]))
        if not (a.isdigit() and b.isdigit()) or int(b) - int(a) > 200:
            return m[0]
        inside = m[5] if m[5] is not None else m[6]
        return "".join(re.sub(rf"\b{m[4]}\b", str(i), re.sub(rf"@intCast\({m[4]}\)", str(i), inside)) for i in range(int(a), int(b)))

    for _ in range(3):
        body = re.sub(r"^( *)for \((\d+|t\.\w+)\.\.(\d+|t\.\w+)\) \|(\w+)\| (?:\{\n(.*?\n)\1\}|(.*?;\n))", loop, body, flags=re.M | re.S)
    return body


def one(c, body):
    body = unroll(body)
    cell, last, size, margin = None, None, [0, 0], [None, None]
    cp = lambda a: f"{E}[{a}"
    simple = [
        (r"t\.carriageReturn\(\);", "\r"), (r"t\.linefeed\(\);", "\n"), (r"t\.index\(\);", E + "D"), (r"t\.reverseIndex\(\);", E + "M"), (r"t\.backspace\(\);", "\b"),
        (r"t\.horizontalTab\(\);", "\t"), (r"t\.horizontalTabBack\(\);", cp("Z")), (r"t\.saveCursor\(\);", E + "7"), (r"t\.restoreCursor\(\);", E + "8"),
        (r"t\.fullReset\(\);", E + "c"), (r"t\.softReset\(\);", cp("!p")), (r"t\.decaln\(\);", E + "#8"), (r"t\.backIndex\(\);", E + "6"), (r"t\.forwardIndex\(\);", E + "9"),
        (r"t\.tabClear\(\.all\);", cp("3g")), (r"t\.tabClear\(\.current\);", cp("g")), (r"t\.tabSet\(\);", E + "H"), (r"t\.tabReset\(\);", cp("?5W")),
        (r"t\.screens\.active\.endHyperlink\(\);", f"{E}]8;;{E}\\"), (r"t\.setProtectedMode\(\.dec\);", cp('1"q')), (r"t\.setProtectedMode\(\.iso\);", E + "V"),
        (r"t\.setAttribute\(\.\{ \.unset = \{\} \}\);", cp("m")), (r"t\.setAttribute\(\.\{ \.bold = \{\} \}\);", cp("1m")), (r"t\.setAttribute\(\.\{ \.italic = \{\} \}\);", cp("3m")),
        (r"t\.setAttribute\(\.\{ \.inverse = \{\} \}\);", cp("7m")), (r"t\.setAttribute\(\.\{ \.faint = \{\} \}\);", cp("2m")), (r"t\.setAttribute\(\.\{ \.underline = \.single \}\);", cp("4m")),
    ]
    count = {"setCursorPos": "H", "setTopAndBottomMargin": "r", "setLeftAndRightMargin": "s", "insertLines": "L", "deleteLines": "M", "insertBlanks": "@", "deleteChars": "P",
             "eraseChars": "X", "cursorLeft": "D", "cursorRight": "C", "cursorUp": "A", "cursorDown": "B", "scrollUp": "S", "scrollDown": "T", "printRepeat": "b",
             "insertColumns": "'}", "deleteColumns": "'~", "cursorRowRelative": "e", "cursorColRelative": "a"}
    for s in statements(re.sub(r'" \+\+ "', "", body).split("\n")):
        s = re.sub(r"^try ", "", s)
        if m := re.fullmatch(r"var t = try init\([^,]+, [^,]+, \.\{(.*)\}\);", s):
            f = dict(re.findall(r"\.(\w+) = ([\d_]+)", m[1]))
            if not f.keys() >= {"cols", "rows"} or f.keys() - {"cols", "rows", "max_scrollback_bytes", "max_scrollback_lines"}:
                raise Skip("options: " + m[1])
            size = [int(f["rows"]), int(f["cols"])]
            none = "0" in (f.get("max_scrollback_bytes"), f.get("max_scrollback_lines"))
            c.do("size", *size, 0 if none else 1000)
            continue
        for p, seq in simple:
            if re.fullmatch(p, s):
                c.send(seq)
                break
        else:
            if m := re.fullmatch(r"for \((\"(?:\\.|[^\"])*\")\) \|(\w+)\| try t\.print\(\2\);", s):
                c.send(zig(m[1][1:-1]))
            elif m := re.fullmatch(r"for \(" + N + r"\.\." + N + r"\) \|_\| (?:try )?t\.(\w+)\((.*)\);", s):
                n = int(m[2], 0) - int(m[1], 0)
                if m[3] == "print" and re.fullmatch(r"'.'", m[4]):
                    c.send(char(m[4]) * n)
                elif m[3] in ("linefeed", "index", "reverseIndex") and not m[4]:
                    c.send({"linefeed": "\n", "index": E + "D", "reverseIndex": E + "M"}[m[3]] * n)
                else:
                    raise Skip(re.sub(r"\d+", "N", s))
            elif m := re.fullmatch(r"t\.print\(('(?:\\?.|\\u\{\w+\}|\\x..)'|" + N + r")\);", s):
                c.send(char(m[1]))
            elif m := re.fullmatch(r't\.printString\("(.*)"\);', s):
                c.send(zig(m[1]).replace("\n", "\r\n"))
            elif m := re.fullmatch(r's\.nextSlice\("(.*)"\);', s):
                c.send(zig(m[1]))
            elif re.fullmatch(r"(var|const) s = t\.vtStream\(\);|defer .*|const (alloc|io_impl|page|row|cell|cps|pages|id|cursor|list_cell2?) = (?!.*getCell).*|(var|const) (buf|rand|prng)\b.*|_ = .*isDirty.*|t\.clearDirty\(\);|t\.screens\.active\.cursor\.page_pin\..*Integrity.*", s):
                pass
            elif m := re.fullmatch(r"t\.(\w+)\((?:" + N + r"(?:, " + N + r")?)?\);", s):
                if m[1] not in count:
                    raise Skip(m[1])
                args = [str(int(a, 0)) for a in m.groups()[1:] if a is not None]
                if m[1] != "setCursorPos" and "Margin" not in m[1] and args == ["0"]:
                    raise Skip("a count of 0 means 1 in an escape sequence")
                c.send(cp(";".join(args) + count[m[1]]))
            elif m := re.fullmatch(r"t\.setCursorPos\(t\.screens\.active\.cursor\.y( \+ 1)?, " + N + r"\);", s):
                if not m[1]:
                    raise Skip("cursor row used as it is")
                c.send(cp(m[2] + "G"))
            elif m := re.fullmatch(r"t\.scrolling_region\.(left|right|top|bottom) = " + N + ";", s):
                if m[1] in ("top", "bottom"):
                    raise Skip("half a scrolling region")
                margin[m[1] == "right"] = int(m[2], 0)
                if None not in margin:
                    c.send(f"{E}7{E}[{margin[0] + 1};{margin[1] + 1}s{E}8")
                    margin = [None, None]
            elif m := re.fullmatch(r"t\.modes\.set\(\.(\w+), (true|false)\);", s):
                if m[1] not in MODES:
                    raise Skip("mode " + m[1])
                seq = cp(MODES[m[1]] + ("h" if m[2] == "true" else "l"))
                c.send(seq)
            elif m := re.fullmatch(r"t\.setMode\(\.(\w+), (true|false)\);", s):
                raise Skip("setMode")
            elif m := re.fullmatch(r't\.switchScreenMode\(\.@"(\d+)", (true|false)\);', s):
                c.send(cp(f"?{m[1]}{'h' if m[2] == 'true' else 'l'}"))
            elif m := re.fullmatch(r"t\.eraseDisplay\(\.(\w+), (true|false)\);", s):
                n = {"below": "0", "above": "1", "complete": "2", "scrollback": "3"}.get(m[1])
                if n is None:
                    raise Skip("erase " + m[1])
                c.send(cp(("?" if m[2] == "true" else "") + n + "J"))
            elif m := re.fullmatch(r"t\.eraseLine\(\.(\w+), (true|false)\);", s):
                n = {"right": "0", "left": "1", "complete": "2"}.get(m[1])
                if n is None:
                    raise Skip("erase line " + m[1])
                c.send(cp(("?" if m[2] == "true" else "") + n + "K"))
            elif re.fullmatch(r"t\.setProtectedMode\(\.off\);", s):
                iso = any(l[0] == "send" and E + "V" in l[1] for l in c.lines)
                c.send(E + "W" if iso else cp('0"q'))
            elif m := re.fullmatch(r"t\.setAttribute\(\.\{ \.direct_color_([fb]g) = \.\{ \.r = " + N + r", \.g = " + N + r", \.b = " + N + r",? \},? \}\);", s):
                c.send(cp(f"{38 if m[1] == 'fg' else 48};2;" + ";".join(str(int(x, 0)) for x in m.groups()[1:]) + "m"))
            elif m := re.fullmatch(r't\.setAttribute\(\.\{ \.@"(8|256)_([fb]g)" = (?:\.(\w+)|' + N + r") \}\);", s):
                i = COLORS.index(m[3]) if m[3] else int(m[4], 0)
                c.send(cp(f"{38 if m[2] == 'fg' else 48};5;{i}m"))
            elif m := re.fullmatch(r"t\.configureCharset\(\.G([0-3]), \.(\w+)\);", s):
                kind = {"dec_special": "0", "ascii": "B", "utf8": "B", "british": "A"}[m[2]]
                c.send(E + "()*+"[int(m[1])] + kind)
            elif m := re.fullmatch(r"t\.invokeCharset\(\.GL, \.G([01]), false\);", s):
                c.send("\x0f\x0e"[int(m[1])])
            elif m := re.fullmatch(r't\.screens\.active\.startHyperlink\("([^"]*)", (null|"([^"]*)")\);', s):
                c.send(f"{E}]8;{'id=' + m[3] if m[3] else ''};{m[1]}{E}\\")
            elif m := re.fullmatch(r"t\.resize\(\w+(?:\.\w+)?, \.\{(.*)\}\);", s):
                f = dict(re.findall(r"\.(\w+) = (\d+)", m[1]))
                if f.keys() != {"cols", "rows"}:
                    raise Skip("resize " + m[1])
                c.do("resize", int(f["rows"]), int(f["cols"]))
            elif re.fullmatch(r"(const|var) \w+ = try t\.plainString\(.*\);", s):
                last = "screen"
            elif re.fullmatch(r"(const|var) \w+ = try t\.plainStringUnwrapped\(.*\);", s):
                last = "joined"
            elif m := re.fullmatch(r'testing\.expectEqualStrings\(\s*"(.*?)",\s*\w+,?\s*\);', s):
                c.check(last, trim(zig(m[1]).split("\n")))
            elif m := re.fullmatch(r"testing\.expectEqual\((?:@as\([\w. ]+, " + N + r"\)|" + N + r"), t\.screens\.active\.cursor\.([xy])\);", s):
                c.check("row" if m[3] == "y" else "col", int(m[1] or m[2], 0))
            elif m := re.fullmatch(r"testing\.expect\((!?)t\.screens\.active\.cursor\.pending_wrap\);", s):
                c.check("pending", not m[1])
            elif m := re.fullmatch(r"const (?:list_cell|cell) = t\.screens\.active\.pages\.getCell\( ?\.\{ \.(screen|active|viewport) = \.\{ \.x = " + N + r", \.y = " + N + r",? \},? \},? ?\)\.\?(?:\.cell)?;", s):
                cell = [m[1] == "screen", int(m[3], 0), int(m[2], 0)]
            elif "getCell" in s and s.startswith("const"):
                cell = None
            elif (m := re.fullmatch(r"testing\.expectEqual\(@as\(u21, ('.*'|" + N + r")\), (?:list_cell\.)?cell\.(?:content\.codepoint(?:\.data)?|codepoint\(\))\);", s)) and cell:
                c.check("char", *cell, char(m[1]).replace("\0", " "))
            elif (m := re.fullmatch(r"testing\.expectEqual\((?:Cell\.Wide)?\.(narrow|wide|spacer_tail|spacer_head), (?:list_cell\.)?cell\.wide\);", s)) and cell:
                c.check("width", *cell, m[1])
            elif (m := re.fullmatch(r"testing\.expect\((!?)(?:list_cell\.)?cell\.hyperlink\);", s)) and cell:
                c.check("linked", *cell, not m[1])
            elif (m := re.fullmatch(r"testing\.expect\((!?)(?:list_cell\.)?row\.wrap\);", s)) and cell:
                c.check("wraps", *cell[:2], not m[1])
            elif (m := re.fullmatch(r"testing\.expect\((!?)(?:list_cell\.)?cell\.hasGrapheme\(\)\);", s)) and cell:
                c.check("marked", *cell, not m[1])
            elif (m := re.fullmatch(r"testing\.expectEqual\(Cell\.RGB\{ \.r = " + N + r", \.g = " + N + r", \.b = " + N + r",? \}, (?:list_cell\.)?cell\.content\.color_rgb\);", s)) and cell:
                c.check("back", *cell, [int(x, 0) for x in m.groups()])
            elif s.startswith("testing.expect"):
                pass  # their insides
            else:
                raise Skip(re.sub(r"\d+", "N", s))


# libvterm: t/*.test is a language of its own; a case runs from one reset to the next.
def libvterm():
    cases, dropped = [], []
    unescape = lambda s: re.sub(r"\\(x\{[0-9A-Fa-f]+\}|x[0-9A-Fa-f]{1,2}|u\{[0-9A-Fa-f]+\}|.)", lambda m: {"n": "\n", "r": "\r", "t": "\t", "e": E, "b": "\b", "a": "\a"}.get(m[1]) or
                                (chr(int(m[1][1:].strip("{}"), 16)) if m[1][0] == "x" and len(m[1]) > 1 else chr(int(m[1][2:-1], 16)) if m[1][:2] == "u{" else m[1]), s)

    def string(s):
        r = ""
        for m in re.finditer(r'"((?:\\.|[^"])*)"(?:\s*x\s*(\d+))?(?:\s*\.\s*)?', s):
            r += unescape(m[1]) * int(m[2] or 1)
        return r

    def push(s, utf8):
        b = string(s)
        if any(ord(ch) > 0x7E for ch in b):
            if not utf8:
                raise Skip("8-bit characters")
            b = b.encode("latin-1").decode("utf-8", "surrogateescape")
            if any(0xDC80 <= ord(ch) <= 0xDCFF or 0x80 <= ord(ch) < 0xA0 for ch in b):
                raise Skip("bytes that are not UTF-8")
        return b

    for f in sorted(os.listdir(src + "/libvterm/t")):
        if not f.endswith(".test"):
            continue
        utf8, size, c, bad, title = False, [25, 80], None, None, ""

        def finish():
            if c and bad:
                dropped.append(bad)
            elif c and c.checks:
                cases.append(c)

        def begin():
            n = Case(f"{f[:-5]}: {title or 'start'}")
            n.do("size", *size, 1000)
            return n, None

        for line in open(f"{src}/libvterm/t/{f}", encoding="utf-8"):
            line = line.rstrip("\n")
            l = line.strip()
            if not l or l.startswith("#"):
                continue
            try:
                if l[0] == "!":
                    title = l[1:]
                    if c and c.checks == 0 and not bad:
                        c.name = f"{f[:-5]}: {title}"
                elif l == "INIT":
                    finish()
                    c, bad = begin()
                elif l == "RESET":
                    finish()
                    c, bad = begin()
                elif l.startswith("UTF8"):
                    utf8 = l.endswith("1")
                elif l.startswith("WANT") or l.startswith("DAMAGE"):
                    pass
                elif bad:
                    pass
                elif l.startswith("PUSH"):
                    c.send(push(l[4:], utf8))
                elif l.startswith("RESIZE"):
                    size = [int(x) for x in l[6:].split(",")]
                    c.do("resize", *size)
                elif m := re.fullmatch(r"\?cursor = (\d+),(\d+)", l):
                    c.check("row", int(m[1])), c.check("col", int(m[2]))
                elif m := re.fullmatch(r"\?screen_row (\d+) =\s*(.*)", l):
                    want = string(m[2]) if '"' in m[2] else "".join(chr(int(x, 16)) for x in re.findall(r"0x(\w+)", m[2]))
                    c.check("line", int(m[1]), want.rstrip(" "))
                elif m := re.fullmatch(r"\?screen_chars (\d+),(\d+),(\d+),(\d+) =\s*(.*)", l):
                    want = string(m[5]) if '"' in m[5] else "".join(chr(int(x, 16)) for x in re.findall(r"0x(\w+)", m[5]))
                    c.check("rect", *[int(m[i]) for i in range(1, 5)], trim(want.split("\n")))
                elif m := re.fullmatch(r"\?screen_cell (\d+),(\d+) = \{(.*?)\} width=(\d) .*", l):
                    where, want = [False, int(m[1]), int(m[2])], "".join(chr(int(x, 16)) for x in m[3].split(",") if x)
                    c.check("cluster", *where, want or " "), c.check("width", *where, "wide" if m[4] == "2" else "narrow")
                elif m := re.fullmatch(r"\?lineinfo (\d+) =\s*(.*)", l):
                    if m[2] not in ("", "cont"):
                        raise Skip("double-size lines")
                    c.check("wraps", False, int(m[1]) - 1, m[2] == "cont")
                elif m := re.fullmatch(r"\?pen (bold|underline|italic|reverse|conceal|strike|dim) = (\w+)", l):
                    c.check("pen", m[1], {"on": 1, "off": 0}.get(m[2]) if m[2] in ("on", "off") else int(m[2]))
                elif m := re.fullmatch(r"\?pen (foreground|background) = (?:idx\((\d+).*|rgb\((\d+),(\d+),(\d+)(,is_default_.g)?\))", l):
                    want = "default" if m[6] else int(m[2]) if m[2] else [int(m[i]) for i in (3, 4, 5)]
                    c.check("pen", m[1], want)
                elif m := re.fullmatch(r"output (.*)", l):
                    c.check("reply", string(m[1]))
                elif l[0] == "?" or l[0].islower():
                    pass  # their callbacks
                else:
                    raise Skip(l.split()[0])
            except Skip as e:
                bad = str(e)
        finish()
    save("libvterm.case", cases, dropped, "# From libvterm, t/*.test. MIT, see LICENSES. Made by import.py.\n")


# Alacritty: recordings of real programs, and the screen they leave behind.
def alacritty():
    d, o = src + "/alacritty/alacritty_terminal/tests/ref/", out + "/alacritty"
    os.makedirs(o, exist_ok=True)
    names = {"Foreground": "-", "Background": "-", **{n: str(i) for i, n in enumerate("Black Red Green Yellow Blue Magenta Cyan White BrightBlack BrightRed BrightGreen BrightYellow BrightBlue BrightMagenta BrightCyan BrightWhite".split())}}

    def color(v):
        if v is None:
            return "-"
        (k, x), = v.items()
        return names[x] if k == "Named" else f"i{x}" if k == "Indexed" else "#%02x%02x%02x" % (x["r"], x["g"], x["b"])

    flags = {"INVERSE": "inverse", "BOLD": "bold", "ITALIC": "italic", "UNDERLINE": "u1", "DOUBLE_UNDERLINE": "u2", "UNDERCURL": "u3", "DOTTED_UNDERLINE": "u4",
             "DASHED_UNDERLINE": "u5", "DIM": "dim", "HIDDEN": "hidden", "STRIKEOUT": "strike", "WIDE_CHAR": "wide", "WIDE_CHAR_SPACER": "spacer", "LEADING_WIDE_CHAR_SPACER": "leading"}
    order = list(flags.values())
    n = 0
    for name in sorted(os.listdir(d)):
        size, grid, conf = (json.load(open(f"{d}{name}/{x}.json")) for x in ("size", "grid", "config"))
        raw = grid["raw"]
        rows, lines = raw["inner"], grid["lines"]
        text = f"{size['screen_lines']} {size['columns']} {conf['history_size']}\n"
        for line in range(-(raw["len"] - lines), lines):
            row = rows[(raw["zero"] + lines - 1 - line) % len(rows)]["inner"]
            runs, wrap = [], False
            for cell in row:
                f = [flags[x] for x in cell["flags"].replace(" ", "").split("|") if x and x != "WRAPLINE"]
                wrap = "WRAPLINE" in cell["flags"]
                e = cell.get("extra") or {}
                link = (e.get("hyperlink") or {}).get("inner", {}).get("uri", "") if e.get("hyperlink") else ""
                style = " ".join([color(cell["fg"]), color(cell["bg"]), "+".join(sorted(f, key=order.index)) or "-", color(e.get("underline_color")), link or "-"])
                ch = cell["c"] + "".join(e.get("zerowidth") or [])
                if runs and runs[-1][0] == style:
                    runs[-1][1] += ch
                else:
                    runs.append([style, ch])
            text += f"line {line}{' wraps' if wrap else ''}\n" + "".join(f"  {s} {J(t)}\n" for s, t in runs)
        rec = open(f"{d}{name}/alacritty.recording", "rb").read()
        open(f"{o}/{name}.in.z", "wb").write(zlib.compress(rec, 9))
        open(f"{o}/{name}.screen.z", "wb").write(zlib.compress(text.encode(), 9))
        n += 1
    print(f"alacritty/: {n} recordings")


for name in ("ghostty", "libvterm", "alacritty"):
    globals()[name]()
