#!/usr/bin/env python3
"""Interactive & automated test lab for rsh terminal extensions (Issue #12, Phases 1-5).

Zero external dependencies (Python 3 stdlib only).

Usage inside an `rsh` session (Ghostty, Kitty, WezTerm, iTerm2, Alacritty, nested tmux):
    python3 scripts/ext_lab.py                 # interactive menu / full guided tour
    python3 scripts/ext_lab.py --all           # run every phase non-interactively
    python3 scripts/ext_lab.py --phase queries # run a single phase
    python3 scripts/ext_lab.py --reattach      # set active state, pause for `~.` detach & reattach check
    python3 scripts/ext_lab.py --self-test     # headless sanity test of all generated sequences

Phases:
    state       Phase 1: OSC 9;4 progress bar, OSC 7/9;9 CWD, OSC 22 pointer, OSC 4/10/11/12,
                         OSC 1337 badge/user-vars, notifications, large OSC 52
    queries     Phase 2: Live raw-mode capability probes (DA1/DA2/DA3, XTVERSION, XTGETTCAP,
                         DECRQSS, DECRQM, CSI ?996n theme, Mode 2048 resize, Kitty a=q, DCS tmux;)
    split       Phase 2: 50:50 split-pane scroll demo (pair with `~i` to verify DECLRMM)
    prompts     Phase 3: Position-anchored OSC 133 / OSC 633 prompt marks (test Cmd+Up/Down jump)
    graphics    Phase 4: Kitty Graphics (chunked a=T, z=-1 overlay, U=1 placeholders), Sixel, iTerm2
    sizing      Phase 5: Kitty Text Sizing (OSC 66 s=1/2/3)
    reattach    Detach/reattach & cleanup verification harness
"""

from __future__ import annotations

import argparse
import base64
import os
import re
import select
import socket
import struct
import sys
import termios
import time
import tty
import urllib.parse
import zlib

ESC = "\x1b"
ST = "\x1b\\"
BEL = "\x07"

# Kitty Unicode Placeholder base character and row/column diacritics (first 16).
KITTY_PLACEHOLDER = "\U0010EEEE"
KITTY_DIACRITICS = [
    "\u0305", "\u030D", "\u030E", "\u0310", "\u0312", "\u033D", "\u033E", "\u033F",
    "\u0346", "\u034A", "\u034B", "\u034C", "\u0350", "\u0351", "\u0352", "\u0357",
]


def write(s: str) -> None:
    sys.stdout.write(s)
    sys.stdout.flush()


def heading(title: str) -> None:
    write(f"\r\n\x1b[1;36m=== {title} ===\x1b[0m\r\n")


def note(msg: str) -> None:
    write(f"\x1b[2m{msg}\x1b[0m\r\n")


def ok(label: str, detail: str) -> None:
    write(f"  \x1b[32mPASS\x1b[0m  {label:<24} {detail}\r\n")


def warn(label: str, detail: str) -> None:
    write(f"  \x1b[33mINFO\x1b[0m  {label:<24} {detail}\r\n")


def fail(label: str, detail: str) -> None:
    write(f"  \x1b[31mFAIL\x1b[0m  {label:<24} {detail}\r\n")


# ---------------------------------------------------------------------------
# Pure-stdlib image generators (PNG & Sixel)
# ---------------------------------------------------------------------------

def make_png(width: int = 96, height: int = 48, style: str = "gradient") -> bytes:
    """Generates a valid RGBA PNG using only stdlib zlib + struct."""
    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    rows = bytearray()
    for y in range(height):
        rows.append(0)  # PNG filter type 0 (None)
        for x in range(width):
            border = x < 2 or x >= width - 2 or y < 2 or y >= height - 2
            if border:
                r, g, b, a = 255, 255, 255, 255
            elif style == "checker":
                dark = ((x // 8) + (y // 8)) % 2 == 0
                r, g, b, a = (40, 180, 240, 255) if dark else (25, 45, 70, 255)
            elif style == "warm":
                r = 255
                g = int(80 + 160 * x / max(1, width - 1))
                b = int(40 + 140 * y / max(1, height - 1))
                a = 255
            else:
                r = int(40 + 200 * x / max(1, width - 1))
                g = int(80 + 160 * (1.0 - y / max(1, height - 1)))
                b = int(200 - 120 * x / max(1, width - 1))
                a = 255
            rows.extend((r, g, b, a))

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(rows), 6))
        + chunk(b"IEND", b"")
    )


def make_sixel(width: int = 120, bands: int = 8) -> str:
    """Generates a colorful Sixel color-bar graphic with raster attributes."""
    height = bands * 6
    # 6 color registers: red, orange, yellow, green, cyan, violet
    palette = (
        "#0;2;90;20;30"
        "#1;2;95;55;15"
        "#2;2;95;85;20"
        "#3;2;20;80;40"
        "#4;2;15;70;90"
        "#5;2;60;35;90"
    )
    bar_w = max(1, width // 6)
    band_row = "".join(f"#{i}!{bar_w}~" for i in range(6))
    body = "-".join([band_row] * bands)
    return f"{ESC}Pq\"1;1;{width};{height}{palette}{body}{ST}"


def kitty_transmit_chunked(
    png_bytes: bytes,
    *,
    action: str = "T",
    image_id: int = 1,
    cols: int = 12,
    rows: int = 4,
    z: int = 0,
    no_cursor: bool = False,
    unicode_placeholder: bool = False,
    quiet: int = 2,
    chunk_size: int = 4096,
) -> str:
    b64 = base64.b64encode(png_bytes).decode("ascii")
    hdr = [f"a={action}", "f=100", f"i={image_id}", f"c={cols}", f"r={rows}", f"q={quiet}"]
    if z != 0:
        hdr.append(f"z={z}")
    if no_cursor:
        hdr.append("C=1")
    if unicode_placeholder:
        hdr.append("U=1")
    parts: list[str] = []
    if len(b64) <= chunk_size:
        return f"{ESC}_G{','.join(hdr)};{b64}{ST}"
    for offset in range(0, len(b64), chunk_size):
        piece = b64[offset : offset + chunk_size]
        more = 1 if offset + chunk_size < len(b64) else 0
        if offset == 0:
            parts.append(f"{ESC}_G{','.join(hdr)},m={more};{piece}{ST}")
        else:
            parts.append(f"{ESC}_Gm={more};{piece}{ST}")
    return "".join(parts)


def kitty_unicode_grid(image_id: int, cols: int, rows: int) -> str:
    """Builds a Kitty Unicode Placeholder (U=1) cell grid referencing `image_id` via fg color."""
    r = (image_id >> 16) & 0xFF
    g = (image_id >> 8) & 0xFF
    b = image_id & 0xFF
    color = f"{ESC}[38;2;{r};{g};{b}m" if image_id > 255 else f"{ESC}[38;5;{image_id}m"
    lines: list[str] = []
    for row in range(rows):
        line = [color]
        for col in range(cols):
            if col == 0:
                line.append(KITTY_PLACEHOLDER + KITTY_DIACRITICS[row % len(KITTY_DIACRITICS)] + KITTY_DIACRITICS[0])
            else:
                line.append(KITTY_PLACEHOLDER)
        line.append(f"{ESC}[39m")
        lines.append("".join(line))
    return "\r\n".join(lines)


def iterm2_inline_image(png_bytes: bytes, cols: int = 12, rows: int = 4, name: str = "rsh.png") -> str:
    b64 = base64.b64encode(png_bytes).decode("ascii")
    b64_name = base64.b64encode(name.encode()).decode("ascii")
    return f"{ESC}]1337;File=name={b64_name};size={len(png_bytes)};width={cols};height={rows};inline=1:{b64}{BEL}"


# ---------------------------------------------------------------------------
# Raw-mode terminal query helper
# ---------------------------------------------------------------------------

def is_tty() -> bool:
    return sys.stdin.isatty() and sys.stdout.isatty()


def osc7_uri(host: str, cwd: str) -> str:
    return f"file://{host}{urllib.parse.quote(cwd, safe='/')}"


def query_terminal(seq: str, timeout: float = 0.35, idle: float = 0.08) -> bytes:
    """Sends `seq` to stdout and reads any reply from stdin in raw mode."""
    if not is_tty():
        return b""
    fd = sys.stdin.fileno()
    old = termios.tcgetattr(fd)
    try:
        tty.setraw(fd)
        # Drain any stale bytes first (guarding against EOF on closed PTYs).
        while select.select([fd], [], [], 0.01)[0]:
            if not os.read(fd, 4096):
                break
        os.write(sys.stdout.fileno(), seq.encode("utf-8"))
        out = bytearray()
        deadline = time.monotonic() + timeout
        while True:
            rem = deadline - time.monotonic()
            if rem <= 0:
                break
            wait = min(rem, idle if out else rem)
            if not select.select([fd], [], [], wait)[0]:
                if out:
                    break
                continue
            chunk = os.read(fd, 4096)
            if not chunk:
                break
            out.extend(chunk)
        return bytes(out)
    finally:
        termios.tcsetattr(fd, termios.TCSADRAIN, old)


def fmt_reply(raw: bytes) -> str:
    if not raw:
        return "<no reply>"
    return repr(raw.decode("utf-8", errors="replace"))


def wait_key(prompt: str, interactive: bool) -> str:
    if not interactive or not is_tty():
        return ""
    write(f"\x1b[2m{prompt}\x1b[0m")
    fd = sys.stdin.fileno()
    old = termios.tcgetattr(fd)
    try:
        tty.setraw(fd)
        raw = os.read(fd, 1)
        # Drain any trailing bytes of multi-byte keys (arrows, F-keys) so they
        # do not leak into the user's shell prompt after exit.
        while select.select([fd], [], [], 0.01)[0]:
            if not os.read(fd, 64):
                break
        ch = raw.decode("utf-8", errors="ignore")
    finally:
        termios.tcsetattr(fd, termios.TCSADRAIN, old)
    write("\r\n")
    if ch == "\x03":
        raise KeyboardInterrupt
    return ch


# ---------------------------------------------------------------------------
# Phase runners
# ---------------------------------------------------------------------------

def run_phase_state(interactive: bool, clipboard: bool = False) -> None:
    heading("Phase 1: Stateful OSCs, Notifications & Large OSC 52")

    # 1. OSC 9;4 Progress Bar
    note("1. OSC 9;4 Progress Bar (watch tab/window progress indicator)...")
    for pct in (15, 45, 75, 100):
        write(f"{ESC}]9;4;1;{pct}{BEL}")
        time.sleep(0.18 if interactive else 0.02)
    write(f"{ESC}]9;4;3;0{BEL}")  # indeterminate
    time.sleep(0.25 if interactive else 0.02)
    write(f"{ESC}]9;4;4;60{BEL}")  # warning/paused
    time.sleep(0.25 if interactive else 0.02)
    write(f"{ESC}]9;4;2;90{BEL}")  # error
    time.sleep(0.25 if interactive else 0.02)
    write(f"{ESC}]9;4;0{BEL}")  # clear
    ok("OSC 9;4 progress", "cycled normal -> indeterminate -> warning -> error -> clear")

    # 2. OSC 7 / 9;9 CWD
    cwd = os.getcwd()
    host = socket.gethostname()
    uri = osc7_uri(host, cwd)
    write(f"{ESC}]7;{uri}{ST}")
    ok("OSC 7 CWD", uri)

    # 3. OSC 22 pointer shape
    note("2. OSC 22 Pointer Shape (hover mouse over terminal window)...")
    for shape in ("pointer", "wait", "crosshair"):
        write(f"{ESC}]22;{shape}{ST}")
        time.sleep(0.25 if interactive else 0.02)
    write(f"{ESC}]22;{ST}")
    ok("OSC 22 pointer", "cycled pointer -> wait -> crosshair -> reset")

    # 4. Dynamic color query & palette override
    fg_reply = query_terminal(f"{ESC}]10;?{BEL}")
    bg_reply = query_terminal(f"{ESC}]11;?{BEL}")
    if fg_reply or bg_reply:
        ok("OSC 10/11 query", f"fg={fmt_reply(fg_reply)} bg={fmt_reply(bg_reply)}")
    else:
        warn("OSC 10/11 query", "no reply (headless or unsupported terminal)")

    write(f"{ESC}]4;1;rgb:ff/55/33{ST}")
    write("  Palette index 1 temporarily tinted: \x1b[31m■ RED-ORANGE ■\x1b[0m\r\n")
    time.sleep(0.25 if interactive else 0.02)
    write(f"{ESC}]104;1{ST}")
    ok("OSC 4/104 palette", "set index 1 and restored via OSC 104;1")

    # 5. iTerm2 badge & user var
    badge = base64.b64encode(b"rsh-ext-lab").decode("ascii")
    val = base64.b64encode(b"phase1-ok").decode("ascii")
    write(f"{ESC}]1337;SetBadgeFormat={badge}{BEL}")
    write(f"{ESC}]1337;SetUserVar=rsh_lab={val}{BEL}")
    time.sleep(0.2 if interactive else 0.02)
    write(f"{ESC}]1337;SetBadgeFormat={BEL}")
    write(f"{ESC}]1337;SetUserVar=rsh_lab={BEL}")
    ok("OSC 1337 badge/var", "set & cleared SetBadgeFormat / SetUserVar")

    # 6. Desktop notifications (toggle `notifications` in `~,` to test filtering!)
    write(f"{ESC}]9;rsh ext_lab: OSC 9 notification test{BEL}")
    write(f"{ESC}]777;notify;rsh ext_lab;OSC 777 notification test{BEL}")
    write(f"{ESC}]99;i=1:d=0:p=title;rsh ext_lab{ST}{ESC}]99;i=1:d=1:p=body;OSC 99 chunked notification{ST}")
    ok("Notifications", "emitted OSC 9, OSC 777, OSC 99 (toggle in `~,` settings to test blocking)")

    # 7. Large OSC 52 (> 256 KiB old cap)
    if clipboard:
        raw_text = ("rsh-large-osc52-" + "X" * 240 + "\n") * 1000  # ~256 KiB raw -> ~342 KiB base64
        b64_clip = base64.b64encode(raw_text.encode()).decode("ascii")
        write(f"{ESC}]52;c;{b64_clip}{BEL}")
        ok("OSC 52 large write", f"sent {len(b64_clip) // 1024} KiB base64 (> 256 KiB old limit)")
    else:
        warn("OSC 52 large write", "skipped to preserve clipboard (pass --clipboard to send ~342 KiB)")


def run_phase_queries() -> None:
    heading("Phase 2: Live Capability Queries, DECRQM, Modern Modes & DCS Passthrough")
    if not is_tty():
        warn("TTY queries", "stdin/stdout is not a tty; skipping interactive reply reads")
        return

    probes = [
        ("DA1 (CSI c)", f"{ESC}[c"),
        ("DA2 (CSI > c)", f"{ESC}[>c"),
        ("DA3 (CSI = c)", f"{ESC}[=c"),
        ("XTVERSION (CSI > 0 q)", f"{ESC}[>0q"),
        ("XTGETTCAP TN", f"{ESC}P+q544e{ST}"),
        ("XTGETTCAP RGB", f"{ESC}P+q524742{ST}"),
        ("DECRQSS SGR", f"{ESC}P$qm{ST}"),
        ("Theme query (?996n)", f"{ESC}[?996n"),
        ("Kitty query (a=q)", f"{ESC}_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA{ST}"),
    ]
    for label, seq in probes:
        rep = query_terminal(seq)
        if rep:
            extra = ""
            if label.startswith("DA1") and re.search(rb"\x1b\[\?[^c]*;4(?:;|c)", rep):
                extra = " [Sixel ;4 advertised!]"
            ok(label, fmt_reply(rep) + extra)
        else:
            warn(label, "<no reply from host terminal>")

    # DECRQM round-trip for rsh-managed modes (preserving pre-existing enabled states)
    mode_2048_was_set = False
    for mode in (2026, 2027, 2031, 2048, 1007, 1016, 69):
        before = query_terminal(f"{ESC}[?{mode}$p", timeout=0.2)
        was_set = f"\x1b[?{mode};1$y".encode() in before
        if mode == 2048:
            mode_2048_was_set = was_set
        if mode in (2027, 2031, 2048):
            restore = "" if was_set else f"{ESC}[?{mode}l"
            try:
                during = query_terminal(f"{ESC}[?{mode}h{ESC}[?{mode}$p{restore}", timeout=0.25)
            finally:
                if restore:
                    write(restore)
            has_set = f"\x1b[?{mode};1$y".encode() in during
            detail = f"before={fmt_reply(before)} on={fmt_reply(during)}"
            if has_set:
                ok(f"DECRQM ?{mode}", detail)
            else:
                fail(f"DECRQM ?{mode}", detail)
        else:
            if before:
                ok(f"DECRQM ?{mode}", fmt_reply(before))
            else:
                warn(f"DECRQM ?{mode}", "<no reply>")

    # Mode 2048 in-band resize notification
    try:
        rep_2048 = query_terminal(f"{ESC}[?2048h", timeout=0.25)
    finally:
        if not mode_2048_was_set:
            write(f"{ESC}[?2048l")
    if b"\x1b[48;" in rep_2048:
        ok("Mode 2048 CSI 48 t", fmt_reply(rep_2048))
    else:
        warn("Mode 2048 CSI 48 t", fmt_reply(rep_2048))

    # Nested DCS tmux; passthrough (sets progress bar to 42% then clears)
    write(f"{ESC}Ptmux;{ESC}{ESC}]9;4;1;42{BEL}{ST}")
    time.sleep(0.15)
    write(f"{ESC}Ptmux;{ESC}{ESC}]9;4;0{BEL}{ST}")
    ok("DCS tmux; passthrough", "unwrapped OSC 9;4;1;42 -> OSC 9;4;0 via DCS tmux;")


def run_phase_split(interactive: bool) -> None:
    heading("Phase 2b: 50:50 Split-Pane Scroll (DECLRMM / `~i` Inspect Demo)")
    note("Tip: press `~i` before or during this demo to see green reused rows inside the left split pane.")
    cols, lines = 80, 24
    if sys.stdout.isatty():
        try:
            sz = os.get_terminal_size()
            cols, lines = sz.columns, sz.lines
        except OSError:
            pass
    if cols < 7 or lines < 4:
        warn("Split-pane scroll", f"terminal too small ({cols}x{lines}); skipping")
        return
    left_w = max(1, (cols - 3) // 2)
    right_w = max(0, cols - left_w - 3)
    rows = max(2, min(12, lines - 2))
    steps = 20 if interactive else 5

    # Reserve block
    write("\r\n" * rows + f"{ESC}[{rows}A")
    for step in range(steps):
        buf = [f"{ESC}[?2026h"]
        for r in range(rows):
            n = step + r
            tag = ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel"][n % 8]
            left = f"L{n:03d} {tag:<7} {(n * 7919) & 0xffff:04x}".ljust(left_w)[:left_w]
            right = f"STATIC RIGHT PANE ROW {r:02d}".ljust(right_w)[:right_w]
            buf.append(f"\x1b[36m{left}\x1b[0m │ \x1b[33m{right}\x1b[0m")
            if r + 1 < rows:
                buf.append("\r\n")
        if step + 1 < steps:
            buf.append(f"\r{ESC}[{rows - 1}A")
        buf.append(f"{ESC}[?2026l")
        write("".join(buf))
        time.sleep(0.08 if interactive else 0.01)
    write("\r\n")
    ok("Split-pane scroll", f"scrolled {steps} frames across {left_w}-col left pane with static right pane")


def run_phase_prompts() -> None:
    heading("Phase 3: Position-Anchored Shell Integration (OSC 133 / OSC 633)")
    note("Test terminal prompt-jump shortcut (e.g. Ghostty/iTerm2 Cmd+Up/Down, Kitty Ctrl+Shift+Z/X).")
    for idx in range(1, 5):
        write(
            f"{ESC}]133;A{BEL}\x1b[1;32m[prompt #{idx}]$ \x1b[0m"
            f"{ESC}]133;B{BEL}echo 'anchored row {idx}'"
            f"{ESC}]133;C{BEL}\r\n"
            f"  output for command #{idx} (exit=0)\r\n"
            f"{ESC}]133;D;0{BEL}"
        )
    write(f"{ESC}]633;A{BEL}\x1b[1;35m[vscode-633]$ \x1b[0m{ESC}]633;B{BEL}true{ESC}]633;C{BEL}\r\n{ESC}]633;D;0{BEL}")
    ok("OSC 133 / 633", "emitted 4 OSC 133 prompts + 1 OSC 633 prompt at exact line coordinates")


def run_phase_graphics(interactive: bool) -> None:
    heading("Phase 4: Inline Graphics (Kitty Graphics, Sixel, iTerm2)")
    png_grad = make_png(96, 48, "gradient")
    png_chk = make_png(96, 48, "checker")
    png_warm = make_png(96, 48, "warm")

    # 4a. Kitty Direct Transmit + Place (chunked)
    note("1. Kitty Graphics — chunked direct transmit+place (a=T, i=101):")
    write("  ")
    write(kitty_transmit_chunked(png_grad, action="T", image_id=101, cols=14, rows=4))
    write("\r\n")

    # 4b. Kitty background (z=-1, C=1) with text drawn on top
    note("2. Kitty Graphics — background z=-1 (C=1) with text overlay (i=102):")
    write("  ")
    write(kitty_transmit_chunked(png_chk, action="T", image_id=102, cols=14, rows=3, z=-1, no_cursor=True))
    write("\x1b[1;37m OVERLAY TEXT ON z=-1 \x1b[0m\r\n\r\n\r\n")

    # 4c. Kitty Unicode Placeholder mode (U=1)
    note("3. Kitty Graphics — Unicode Placeholders (U=1, U+10EEEE grid, i=103):")
    write(kitty_transmit_chunked(png_warm, action="T", image_id=103, cols=10, rows=3, unicode_placeholder=True))
    write(kitty_unicode_grid(103, cols=10, rows=3) + "\r\n")

    # 4d. Sixel
    note("4. Sixel Graphics — 6-bar raster image (DCS q ... ST):")
    write("  " + make_sixel(144, 6) + "\r\n")

    # 4e. iTerm2 Inline Image
    note("5. iTerm2 Inline Image — OSC 1337;File=inline=1:")
    write("  " + iterm2_inline_image(png_warm, cols=14, rows=4) + "\r\n")

    ok("Inline graphics", "emitted Kitty (a=T, z=-1, U=1), Sixel, and iTerm2 images")
    if interactive:
        wait_key("Press any key to continue (images remain active until cleared)...", interactive)


def run_phase_sizing() -> None:
    heading("Phase 5: Kitty Text Sizing Protocol (OSC 66)")
    note("Supported on Kitty 0.40+ / Ghostty (other terminals safely ignore OSC 66):")
    write(f"  s=1: {ESC}]66;s=1;Normal 1x{ST}\r\n")
    write(f"  s=2: {ESC}]66;s=2;Double 2x{ST}\r\n\r\n")
    write(f"  s=3: {ESC}]66;s=3;Triple 3x{ST}\r\n\r\n\r\n")
    ok("OSC 66 sizing", "emitted s=1, s=2, s=3 anchored text spans")


def run_reattach_harness() -> None:
    heading("Detach / Reattach / Live-Upgrade Verification Harness")
    png = make_png(96, 48, "gradient")
    cwd = os.getcwd()
    host = socket.gethostname()

    try:
        write(f"{ESC}]9;4;1;65{BEL}")
        write(f"{ESC}]7;{osc7_uri(host, cwd)}{ST}")
        write(f"{ESC}]22;pointer{ST}")
        write(f"{ESC}]4;2;rgb:33/dd/aa{ST}")
        write(f"{ESC}]133;A{BEL}\x1b[1;32m[reattach-prompt]$ \x1b[0m{ESC}]133;B{BEL}check{ESC}]133;C{BEL}\r\n{ESC}]133;D;0{BEL}")
        write("  Kitty (i=201): " + kitty_transmit_chunked(png, action="T", image_id=201, cols=12, rows=3) + "\r\n")
        write("  Sixel:         " + make_sixel(120, 4) + "\r\n")
        write(f"  OSC 66 (s=2):  {ESC}]66;s=2;PERSIST{ST}\r\n\r\n")
        write("\x1b[1;33mActive state is now set:\x1b[0m\r\n")
        write("  1. Progress bar = 65%, pointer = 'pointer', palette #2 = teal, Kitty + Sixel + OSC 66 + OSC 133\r\n")
        write("  2. Detach with `~.` -> verify local terminal resets (progress bar gone, pointer normal, Kitty cleared)\r\n")
        write("  3. Reattach to this session -> verify progress bar (65%), pointer, Kitty, Sixel, OSC 66, OSC 133 restore!\r\n")
        write("  4. Optional: send SIGUSR2 to `rsh serve` to verify RSHUP5 live upgrade preserves all state.\r\n")
        wait_key("Press any key AFTER testing reattach to clean up all active state...", True)
    finally:
        write(f"{ESC}]9;4;0{BEL}{ESC}]22;{ST}{ESC}]104;2{ST}{ESC}_Ga=d,d=A,q=2{ST}")
    ok("Cleanup", "reset progress bar, pointer, palette #2, and Kitty images")


def run_self_test() -> int:
    """Headless validation of all generated payloads."""
    png = make_png(64, 32, "gradient")
    assert png.startswith(b"\x89PNG\r\n\x1a\n"), "invalid PNG signature"
    w, h = struct.unpack(">II", png[16:24])
    assert (w, h) == (64, 32), f"unexpected PNG dims {(w, h)}"

    sixel = make_sixel(120, 6)
    assert sixel.startswith("\x1bPq\"1;1;120;36") and sixel.endswith("\x1b\\"), "invalid Sixel"

    kitty = kitty_transmit_chunked(png, action="T", image_id=7, cols=8, rows=2, chunk_size=128)
    assert kitty.startswith("\x1b_Ga=T,f=100,i=7,c=8,r=2,q=2,m=1;") and kitty.endswith("\x1b\\")
    assert "\x1b_Gm=0;" in kitty, "chunked Kitty missing final m=0"

    u1_grid = kitty_unicode_grid(7, 4, 2)
    assert KITTY_PLACEHOLDER in u1_grid and "\x1b[38;5;7m" in u1_grid

    iterm = iterm2_inline_image(png, cols=8, rows=2)
    assert iterm.startswith("\x1b]1337;File=") and ";inline=1:" in iterm and iterm.endswith("\x07")

    print("ext_lab.py self-test OK: PNG, Sixel, chunked Kitty, U=1 placeholders, iTerm2 verified.")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="Interactive & automated test lab for rsh terminal extensions (Issue #12)")
    ap.add_argument(
        "--phase",
        choices=("state", "queries", "split", "prompts", "graphics", "sizing", "reattach"),
        help="Run a single phase",
    )
    ap.add_argument("--all", action="store_true", help="Run Phases 1-5 sequentially without pausing")
    ap.add_argument("--reattach", action="store_true", help="Shortcut for --phase reattach")
    ap.add_argument("--clipboard", action="store_true", help="Include ~342 KiB OSC 52 clipboard write in Phase 1")
    ap.add_argument("--self-test", action="store_true", help="Run headless payload self-test and exit")
    args = ap.parse_args()

    if args.self_test:
        return run_self_test()
    if args.reattach or args.phase == "reattach":
        run_reattach_harness()
        return 0
    interactive = not args.all and is_tty()
    if args.phase:
        if args.phase == "state":
            run_phase_state(interactive=interactive, clipboard=args.clipboard)
        elif args.phase == "queries":
            run_phase_queries()
        elif args.phase == "split":
            run_phase_split(interactive=interactive)
        elif args.phase == "prompts":
            run_phase_prompts()
        elif args.phase == "graphics":
            run_phase_graphics(interactive=interactive)
        elif args.phase == "sizing":
            run_phase_sizing()
        return 0

    run_phase_state(interactive=interactive, clipboard=args.clipboard)
    run_phase_queries()
    run_phase_split(interactive=interactive)
    run_phase_prompts()
    run_phase_graphics(interactive=interactive)
    run_phase_sizing()
    write("\r\n\x1b[1;32mAll phases complete.\x1b[0m Tip: run `python3 scripts/ext_lab.py --reattach` to test `~.` detach cleanup & reattach restore.\r\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
