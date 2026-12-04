<p align="center">
  <img src="docs/assets/rsh-icon.png" alt="rsh terminal icon" width="128" height="128">
</p>

<h1 align="center">rsh</h1>

<p align="center">
  <a href="https://github.com/enif-lee/rsh/releases/latest"><img src="https://img.shields.io/github/v/release/enif-lee/rsh" alt="Release"></a>
  <a href="#installation"><img src="https://img.shields.io/badge/platforms-linux%20%7C%20macOS-lightgrey" alt="Platforms"></a>
  <a href="#how-it-works"><img src="https://img.shields.io/badge/transport-UDP%20%2B%20TCP%20fallback-blue" alt="Transport"></a>
</p>

<p align="center"><strong>The most efficient and reliable remote shell.</strong></p>

rsh keeps your shell on the server so you can detach, reconnect, or change
networks and return to the same session. It predicts keystrokes locally,
adapts output to the available link, and sends the current screen when
sending every byte would leave you behind.

rsh supports Linux and macOS on x86_64 and arm64. It uses UDP with TCP
fallback on the same port.

<!-- benchmark-summary:start -->
### Performance at a glance

**A 256 kbit/s link at RTT 100 ms**, requesting 60 FPS in a 100×30 terminal
(coding agent KiB/frame row on LAN where every stream transport delivers full
rate; memory row with ten simultaneous idle LAN sessions). Four jobs run in
parallel; each case has two evaluations. Buffered catch-up bursts are excluded
and FPS is capped at the requested 60 FPS ceiling.

<p align="center">
<img src="docs/bench/v0.4.0/glance-dashboard.webp" alt="rsh and OpenSSH drawing the same dashboard on a 256 kbit/s, RTT 100 ms link"><br>
<sub><em>rsh ~60 FPS · OpenSSH seconds behind</em></sub>
</p>

| Measurement | **rsh (UDP)** | **vs SSH** | mosh | OpenSSH | Eternal Terminal |
| --- | --- | --- | --- | --- | --- |
| Dashboard observed FPS (average) | **59.2** | **9.79×** | 15.8 | 6.0 | 6.1 |
| 1% / 5% low FPS | **36.5 / 49.0** | **10.37× / 9.99×** | 13.7 / 14.8 | 3.5 / 4.9 | 4.0 / 4.2 |
| Frame age, ms | **63** | **-98%** | 82 | 3831 | 3820 |
| Received network, kbit/s | **168** | **-32%** | 88 | 250 | 250 |
| Packets per frame (in + out) | **2.03** | **-55%** | 1.59 | 4.51 | 3.97 |
| Coding agent TUI RX, KiB/frame (LAN) | **0.17** | **-96%** | 0.36 | 3.81 | 3.75 |
| Key echo, ms | **6** | **-95%** | 8 | 119 | 110 |
| Bulk output to prompt, s | **0.15** | **-99%** | 0.27 | 22.85 | 22.73 |
| Ten idle LAN sessions, client + server MiB | **35.2** | **-84%** | 242.5 | 222.4 | 207.3 |

For FPS, **vs SSH** is the multiple rsh/SSH (higher favors rsh). For age, RX,
packets, echo, bulk time and RSS it is the percentage change `(rsh - SSH) / SSH`
(negative favors rsh). The 1%/5% factors are separate. Resource ratios describe
usage, not speed; ratios use unrounded statistics. Packets per frame is the
median of each run's client inbound plus outbound packet rate divided by observed
FPS. [Full results and methodology](BENCHMARK.md)
include both rsh transports, every profile, coding-agent efficiency, CPU/RSS and collection failures.
<!-- benchmark-summary:end -->

## Installation

```sh
curl -fsSL https://raw.githubusercontent.com/enif-lee/rsh/main/install.sh | sh
```

The installer verifies the release's SHA-256 checksum, installs
`~/.rsh/bin/rsh`, and creates `~/.local/bin/rsh`. Add `~/.local/bin` to
`PATH` if needed.

On the first connection, rsh uses your SSH access to install the matching
server binary and save an authentication token. Allow UDP port **2222**
for the normal transport, or TCP port **2222** for fallback. SSH is needed
for initial setup and server installation or upgrades.

Installed clients check for a new release once a day when connecting.
Servers are brought to the client's build on connection, with live session
handoff when supported. Set `auto_update: false` in `~/.rsh/config.yaml`
(see [Configuration](#configuration)) or `RSH_NO_UPDATE=1` to disable client
auto-update.

### Build from source

Requires Rust and Docker with support for the Linux architectures you build.

```sh
git clone https://github.com/enif-lee/rsh.git
cd rsh
scripts/dist.sh
./target/release/rsh user@host
```

`scripts/dist.sh` writes platform binaries and checksums to `~/.rsh/dist`.
Rebuild them after changing the source so the client can install a matching
build on remote hosts. Binaries stored outside `~/.rsh/bin` do not
auto-update themselves.

## Feature matrix

| | OpenSSH (sshd) | Eternal Terminal | mosh | rsh |
| --- | --- | --- | --- | --- |
| Transport | TCP | TCP | UDP | UDP, or TCP on the same port when UDP is blocked |
| Works where only TCP gets through | ✅ | ✅ | ❌ cannot connect | ✅ connects over TCP in 1.96 s |
| Client changes IP address | ❌ connection drops (not back within 8 s) | ⚠️ reconnects over a new TCP connection (not within 8 s) | ✅ 3.12 s | ✅ 2.35 s (UDP); TCP 7.03 s |
| Link down for a few seconds | ⚠️ back 5.04 s after the link | ⚠️ back 2.48 s after the link | ✅ back 1.01 s after the link | ✅ back 0.17 s after the link (UDP); TCP 2.19 s |
| Client killed, started again | ❌ new shell | ❌ new shell | ❌ new shell | ✅ same shell in 0.56 s (UDP); TCP 2.10 s |
| Local echo prediction | ❌ | ❌ | ✅ adaptive | ✅ adaptive |
| Slow link: shows the latest screen, not a backlog | ❌ | ❌ | ✅ | ✅ |
| Program's bytes reach your terminal (scrollback, OSC) | ✅ | ✅ | ❌ screen state only | ✅ byte stream while the link keeps up; screen differences when it falls behind |
| Compression | ⚠️ `-C`, off by default | not checked | ✅ zlib | ✅ deflate stream, on by default |
| Port forwarding | ✅ `-L` `-R` `-D`, X11, agent | ✅ `-t` `-r`, agent | ❌ | ⚠️ `-L` `-R` |
| File transfer | ✅ scp, sftp | ❌ | ❌ | ❌ |
| List and switch sessions across hosts | ❌ | ❌ | ❌ | ✅ `rsh ls`, `~l` |
| tmux | run it yourself | run it yourself | run it yourself | ✅ `--tmux` joins or creates a tmux session |
| Server side | `sshd` | `sshd` + `etserver` daemon | `sshd` + a `mosh-server` per session (UDP 60000–61000) | one `rsh serve` for every session, port 2222, installed and upgraded over SSH by the client |
| Memory, 10 sessions (clients + server) | 222.4 MiB | 207.3 MiB | 242.5 MiB | 35.2 MiB |
| Upgrade the server without dropping sessions | n/a | not checked | n/a | ✅ hands sessions to the new binary |
| Authentication | SSH keys, passwords | via SSH | via SSH | per-client token issued over SSH; X25519 per attach, XChaCha20-Poly1305 |

Times are medians of two runs on an RTT 100 ms link, and memory is client plus server RSS for ten idle LAN sessions, both from the [v0.4.3 benchmark](BENCHMARK.md). A roaming result missing within eight seconds is not a measured recovery time. The other cells follow each project's behavior.

## Usage

```sh
rsh user@host                         # open a shell or choose a live session
rsh user@host work                    # open or resume the session named work
rsh user@host -- make test            # run a command and return its exit status
rsh user@host work --tmux             # join or create a remote tmux session
rsh user@host -L 8080:localhost:80     # forward a local port
rsh user@host -R 8080:localhost:80     # forward a remote port
rsh ls                               # list and switch sessions across hosts
```

Detach with `~.` and reconnect by session name. Sessions remain on the
server until their shell exits or the server is stopped; they are not
saved across host reboots. UDP sessions can follow a client to a new IP
address. TCP fallback provides connectivity on networks that block UDP,
and recovers from IP changes more slowly by reconnecting.

Type these keys at the start of a line:

| Key | Action |
| --- | --- |
| `~.` | Detach and leave the session running |
| `~l` | Open the session list; `m` renames the selected session |
| `~m` | Rename the current rsh or tmux session |
| `~,` | Open settings; arrows navigate and change values, Enter activates |
| `~i` | Toggle frame diff inspect (interactive sessions, including `--tmux`) |
| `~r` | Request a repaint |
| `~h` | Show escape-key help |
| `~~` | Send a literal tilde |

Session rows show their type (`rsh` or `tmux`) followed by the session name.
Both types use `attached`/`detached` for the active **rsh connection**.
For tmux, native tmux clients are excluded: a session attached only through
native tmux still shows `detached` here. It does not change tmux's own
attachment count.
Both kinds of session can keep running while detached.
In `rsh ls`, use Up/Down and Enter to select, type to filter, and press
`m` to rename the selected rsh or tmux session. Up/Down wrap between the first
and last selectable rows, including when filtering. The `~l` session list
also wraps, skipping host headings and unreachable rows. Esc cancels the menu or
name editor; Ctrl+U clears the name field. Names are limited to 64 characters; tmux names also exclude
`.`, `:`, `#` and `;`. Renaming preserves the running session.

After renaming, the list clears its text filter so the renamed row stays visible.
In `~l`, completing or cancelling rename returns to the session list; a
successful rename refreshes it and keeps the renamed row selected. `~m`
returns directly to the session after renaming.

Ordinary interactive sessions use the full terminal size. The header overlays
only the upper-right portion of the first row and hides when the cursor
reaches it. Its underlying text is restored before scrolling or repainting,
so the header never becomes part of the body or server history.
The server keeps the last 1000 body lines. Mouse-wheel scrolling and
Shift+PageUp / Shift+PageDown select a view of that server history; the
client retains only the visible screen and previous frame for rendering.
While viewing history, PageUp / PageDown also work; Esc or typing returns to the live screen. New output keeps the
history view anchored. Hold Shift while dragging to use the terminal app's
text selection. The client uses the alternate screen and restores the local
screen on detach or exit. tmux attachments keep their existing rendering and
tmux copy-mode scrolling.

Consecutive scroll requests are combined at an 8 ms frame interval; only
the latest requested position is rendered, with bounded output in flight.
Ordinary interactive sessions use the same server-side row and cell
comparison for live output: unchanged rows are skipped by hash, moved row
blocks (including non-overlapping regions and rows with fixed edge columns such
as borders or scrollbars) scroll when that saves bytes, screen clears use `ED`
when shorter than row-by-row erasure, and modified rows choose the shortest
encoding among sparse cell jumps, merged spans, interior blank erasure (`ECH`),
character insert/delete (`ICH`/`DCH`), trailing line erase (`EL`) and full-row
rewrite, carrying pen attributes and OSC 8 hyperlinks inline.
Repeated draws of identical rows do not send screen data, including hidden cursor
movement and repeated window titles. Input modes, visible cursor changes,
bell, clipboard and terminal queries still work. Pipes retain the original
output bytes. The server keeps unfinished sequences and hidden drawing state
until they affect a later frame; synchronized frames have a bounded hold.
Scroll responses and TUI wheel output use the same fast cadence in either
direction and wait for whole frames. History scrolling requires a network
round trip.
The client compares consecutive visible frames to detect row movement in
either direction, including a TUI transcript between a fixed title and input
area. When it reduces output bytes, it scrolls only that body region and
updates the remaining changed rows with the same cell-versus-row cost check.
When the local terminal confirms `DECLRMM` (`CSI ? 69 $ p`) support, vertical
splits (side-by-side panes) also use left/right-margin hardware scrolling
(`DECSLRM`) on the client output path.
Detection uses frame contents rather than wheel events or history offsets;
resizing forces a fresh render.

Use `rsh --inspect <host> [name]` (or `rsh --tmux --inspect <host> [name]`) to
enable both header statistics (`fps`, `RTT`, `KB/s`) and the client's body frame
diff overlay, or toggle frame diff inspect via `~,` settings or `~i` at the
start of a line during any interactive session: faint **green** rows moved and
were reused, faint **amber** spans were patched at the cell level, faint **red**
rows were rewritten in full, and faint **gray** cells stayed unchanged.
`[inspect]` marks the mode in the header.
In `--tmux` sessions, the inspect viewport operates in passthrough mode so tmux
keeps its own copy-mode and mouse handling.
The diagnostic backgrounds leave the application and server history intact;
toggling off restores original colors. Diagnostic colors follow reused rows
and repaint only when needed. They still add drawing work, so disable
inspect mode when measuring render time or throughput.
Frame diff inspect is unavailable for noninteractive (piped) output.

In addition to text cells, colors, styled underlines, and `OSC 8` hyperlinks,
`rsh` tracks and restores modern terminal extensions across reattach and live
server upgrades (`RSHUP5`), and cleans them up on detach/exit so remote state
never leaks into the local terminal:

- **Stateful OSCs**: progress bar (`OSC 9;4`), working directory (`OSC 7`, `OSC 9;9`, `OSC 1337;CurrentDir`), pointer shape (`OSC 22`), dynamic palette & colors (`OSC 4/10/11/12` & `104/110/111/112`), and iTerm2 badges/user vars (`OSC 1337;SetBadgeFormat` / `SetUserVar`).
- **Large clipboard & notifications**: `OSC 52` payloads up to 4 MiB (decoupled from the 256 KiB control-sequence cap) and configurable desktop notifications (`OSC 9`, `OSC 777;notify`, `OSC 99`, `OSC 1337;RequestAttention`) via `notifications` without blocking `OSC 9;4` or `OSC 9;9`.
- **Capability queries & modern modes**: forwards `DCS` queries (`XTGETTCAP`, `DECRQSS`), `XTVERSION`, `DA2`/`DA3`, `CSI ? 996 n` theme queries, and nested `DCS tmux;` / GNU `screen` passthrough; answers `DECRQM` (`CSI ? <m> $ p`) accurately for `?2026`, `?2027`, `?2031`, `?2048`, `?1007`, and `?1016`; tracks `?2027` (grapheme width), `?2031` (color scheme updates), and `?2048` (in-band pixel resize `CSI 48 t`).
- **Position-anchored shell integration & text sizing**: preserves `OSC 133` / `OSC 633` semantic prompt marks (including scrollback history) and `OSC 66` Kitty text sizing spans at their exact `(row, col)` coordinates across diffs, scrolls, and alternate-screen transitions.
- **Inline graphics**: bounded per-session LRU store (32 MiB) for **Kitty Graphics** (`APC \x1b_G...`, chunked transfers, queries `a=q`, direct placements, deletions, and `U=1` Unicode Placeholders), **Sixel** (`DCS ... q`, preserving `;4` in `DA1` when the host terminal advertises it), and **iTerm2** (`OSC 1337;File=...`) with cell-size tracking (`CSI 16t`), scroll shifting, overwrite invalidation, reattach restore, and detach cleanup.

New ordinary interactive shells receive `TERM=xterm-256color` and
`TERM_PROGRAM=rsh` to describe this terminal host.

### Terminal extensions compatibility matrix

#### Remote shell support (rsh vs. OpenSSH, Eternal Terminal, mosh)

Raw byte-stream transports (OpenSSH, Eternal Terminal) pass escape sequences
through while connected, but cannot restore stateful extensions on reattach or
clean them up if a session detaches or drops. `mosh` synchronizes its own screen
model and drops most modern OSC/APC/DCS extensions. `rsh` tracks stateful and
position-anchored extensions in the server model, restores them on reattach and
live upgrades (`RSHUP5`), and emits reset sequences on detach/exit.

| Extension | Sequence | rsh | OpenSSH / ET | mosh |
| --- | --- | --- | --- | --- |
| Window / icon title & bell | `OSC 0/1/2`, `BEL` | ✅ deduped + restored | ⚠️ pass-through only | ✅ title/bell |
| Hyperlinks | `OSC 8` | ✅ per-cell + diffs/scrolls | ⚠️ pass-through only | ❌ |
| Clipboard | `OSC 52` | ✅ up to 4 MiB + `clipboard_read` guard | ⚠️ pass-through (no guard) | ⚠️ write only (capped) |
| Progress bar | `OSC 9;4` | ✅ stateful + restore + detach clear (`9;4;0`) | ⚠️ pass-through (can stick) | ❌ |
| Working directory (CWD) | `OSC 7`, `9;9`, `1337;CurrentDir` | ✅ stateful + restore | ⚠️ pass-through only | ❌ |
| Dynamic palette & colors | `OSC 4/10/11/12`, `104/110/111/112` | ✅ stateful + `?` queries + restore + detach reset | ⚠️ pass-through (can leak) | ❌ |
| Mouse pointer shape | `OSC 22` | ✅ stateful + restore + detach reset (`22;`) | ⚠️ pass-through (can stick) | ❌ |
| Desktop notifications | `OSC 9`, `777;notify`, `99`, `1337;RequestAttention` | ✅ pass-through + `notifications` guard | ⚠️ pass-through (no guard) | ❌ |
| iTerm2 badges & user vars | `OSC 1337;SetBadgeFormat` / `SetUserVar` | ✅ stateful + restore + detach reset | ⚠️ pass-through (can leak) | ❌ |
| Shell integration / semantic prompts | `OSC 133`, `OSC 633` | ✅ `(row, col)` anchored + scrollback + alt-screen safe | ⚠️ pass-through only | ❌ |
| Kitty text sizing | `OSC 66` | ✅ `(row, col)` anchored + cursor advance + restore | ⚠️ pass-through only | ❌ |
| Kitty Graphics (`U=1` & direct) | `APC \x1b_G...` | ✅ 32 MiB LRU + chunked + `a=q/t/T/p/d` + restore + detach reset | ⚠️ pass-through (can leak) | ❌ |
| Sixel Graphics | `DCS ... q` | ✅ 32 MiB LRU + `DA1 ;4` preserved + restore | ⚠️ pass-through only | ❌ |
| iTerm2 inline images | `OSC 1337;File=inline=1` | ✅ 32 MiB LRU + restore | ⚠️ pass-through only | ❌ |
| Capability queries & mux passthrough | `XTGETTCAP`, `DECRQSS`, `XTVERSION`, `DA2`/`DA3`, `CSI ?996n`, `DCS tmux;/screen` | ✅ forwarded + tmux/screen unwrapped | ✅ pass-through | ❌ |
| Modern private modes & `DECRQM` | `?2026`, `?2027`, `?2031`, `?2048`, Kitty keyboard | ✅ tracked + accurate `DECRQM` + restore + detach reset | ⚠️ pass-through (can leak) | ❌ |
| Split-pane hardware scroll | `DECLRMM` (`?69`) / `DECSLRM` | ✅ client-side probed via `DECRQM(?69)` | n/a | n/a |

#### Host terminal emulator compatibility

Whether a forwarded extension renders visibly depends on your local terminal
emulator. Run `python3 scripts/ext_lab.py` (or `--phase queries` / `--reattach`)
inside an `rsh` session to probe and visually verify every extension on your
installed terminal.

| Extension | Sequence | Ghostty | Kitty | WezTerm | iTerm2 | Alacritty |
| --- | --- | --- | --- | --- | --- | --- |
| Hyperlinks | `OSC 8` | ✅ | ✅ | ✅ | ✅ | ✅ |
| Clipboard | `OSC 52` | ✅ | ✅ | ✅ | ✅ | ✅ |
| Progress bar | `OSC 9;4` | ✅ | ✅ | ⚠️ Lua event | ✅ | ❌ |
| Working directory | `OSC 7` / `9;9` | ✅ | ✅ | ✅ | ✅ | ❌ |
| Dynamic colors & palette | `OSC 4/10/11/12` | ✅ | ✅ | ✅ | ✅ | ✅ |
| Pointer shape | `OSC 22` | ✅ | ✅ | ❌ | ✅ | ❌ |
| Desktop notifications | `OSC 9` / `777` / `99` | ✅ (`9`/`777`) | ✅ (`99`/`9`) | ✅ (`9`/`777`) | ✅ (`9`) | ❌ |
| iTerm2 badges & user vars | `OSC 1337` | ❌ | ❌ | ✅ | ✅ | ❌ |
| Shell integration | `OSC 133` / `633` | ✅ | ✅ | ✅ | ✅ | ❌ |
| Kitty text sizing | `OSC 66` | ⚠️ parser / recent builds | ✅ (0.40+) | ❌ | ❌ | ❌ |
| Kitty Graphics (`APC G`) | `\x1b_G...` | ✅ | ✅ | ✅ | ❌ | ❌ |
| Sixel Graphics (`DCS q`) | `\x1bP...q` | ❌ | ❌ | ✅ | ✅ | ❌ |
| iTerm2 inline images | `OSC 1337;File=` | ❌ | ❌ | ✅ | ✅ | ❌ |
| Kitty keyboard protocol | `CSI > u` | ✅ | ✅ | ✅ | ✅ | ✅ |
| Synchronized output | `CSI ? 2026` | ✅ | ✅ | ✅ | ✅ | ✅ |
| Grapheme cluster mode | `CSI ? 2027` | ✅ | ✅ | ✅ | ❌ | ❌ |
| Color scheme updates | `CSI ? 2031` / `996n` | ✅ | ✅ | ❌ | ❌ | ❌ |
| In-band pixel resize | `CSI ? 2048` / `48t` | ✅ | ✅ | ❌ | ✅ | ❌ |
| Left/right scroll margins | `DECLRMM` (`?69`) | ✅ | ❌ | ✅ | ✅ | ❌ |

*(Host terminal support varies by release version and user configuration; `⚠️` indicates partial, version-gated, or opt-in support. Unsupported sequences are safely ignored by the host terminal.)*

Terminal output uses cyan for hosts/session names, magenta for session types,
green/yellow for attachment state, and red for failures. The in-session `~l`
list uses the same colors, with dim size/idle metadata and a background
highlight that preserves the selected row's colors. `rsh --help`
colors headings, options and escape shortcuts. These colors are always
enabled, including redirected output and terminals with `NO_COLOR` or `TERM=dumb`.

Lists keep host groups together and sort sessions by **idle time ascending**
(shortest first), regardless of type or attachment state. Host groups are
ordered by their shortest session idle time; empty and unreachable hosts
follow. When idle times are equal, the most recent local access wins.
Successful connections are remembered alongside the auth file
(`~/.rsh/known.recent` by default).

`~` followed by Cmd+, also opens settings when the terminal forwards the
Kitty Super-comma sequence (`CSI 44;9u`). A terminal app that reserves Cmd+,
for its own preferences needs a key mapping to send that sequence; `~,`
works with ordinary terminal input. Escape commands use another key when
`escape_key` (below) or `RSH_ESCAPE_KEY` sets one, and are disabled by
`escape_key: none` or an empty `RSH_ESCAPE_KEY`.

rsh schedules a 150 ms release for synchronized redraws left open by a
remote program, even if no more output arrives or another repaint is waiting.
Release occurs at a complete escape-sequence boundary; network and
application redraw time are separate. Each complete terminal update retains its synchronization marks because a
window resize may reset that state in the terminal.

Use `rsh --help` for connection, server and forwarding options.

## Configuration

`~/.rsh/config.yaml`:

```yaml
compress: always
clipboard_read: false
notifications: true
show_stats: false
inspect: false
escape_key: "~"
auto_update: true
```

`compress` accepts `always` (the default), `adaptive`, or `none`.
`--compress` overrides the file setting. `clipboard_read: false` blocks
remote OSC 52 clipboard reads; the default is `true`. `notifications: false`
blocks desktop notification OSCs (`OSC 9;<msg>`, `OSC 777;notify`, `OSC 99`,
`OSC 1337;RequestAttention`) while keeping `OSC 9;4` progress bars and `OSC 9;9`
CWD updates; the default is `true`.

`auto_update: false` stops the installed client (`~/.rsh/bin/rsh`) from
checking for and installing new releases; the default is `true`.
`RSH_NO_UPDATE` disables updates regardless of this setting. If this build
cannot parse the config file (for example a key from a newer release), it
still updates unless an `auto_update` line says anything other than `true`.

`show_stats: true` adds `[60fps, 30ms, 14KB/s] name:host` to the header;
the default is `false`. Values update once a second: FPS counts terminal
flushes containing remote output (an idle screen shows 0), latency is a
ping round trip (`--ms` until the first reply), and KB/s is combined RX + TX
encrypted packet bytes using decimal KB, excluding transport headers. While
enabled, one ping per second measures latency even without typing. The
overlaid header hides when the terminal is too narrow or when it would
cover the top-row cursor.

`escape_key` is the key before rsh's commands (`~.`, `~,` and the rest): a
printable character, quoted, which counts at the start of a line, or
`ctrl-<key>` (for example `ctrl-^` or `ctrl-]`), which counts anywhere; the
default is `"~"`, and `none` turns the commands off. Command keys
(`. h ? r i l m ,`), space and keys a session needs (Ctrl-C, Ctrl-D,
Backspace, Tab, Enter, Ctrl-Z, Esc, NUL) cannot be the escape key.
`RSH_ESCAPE_KEY` takes precedence.

The `~,` settings window shows the version, host, session, peer and config
path. Its **Session** scope changes clipboard reads, notifications, local echo
prediction, header statistics and frame diff inspect immediately for the current
connection. Its **Global** scope saves clipboard, notifications, compression,
header statistics and frame diff inspect defaults for new attachments, and auto
update, preserving other settings and comments; `--compress` and `--inspect`
still take precedence. Auto update is a global setting only: the Session scope
shows the saved value but does not change it.
“Prefix key” saves a new escape key and uses it at once, in either scope
(unless `RSH_ESCAPE_KEY` sets the key of this rsh process): press Enter
(or Left/Right), then the key (Esc cancels). Switch
scope with Left/Right or Enter, move with Up/Down, and use Left/Right or
Enter to change a value. Select “Rename current session” and press Enter
to edit its name. Esc closes or cancels.

| Environment variable | Purpose |
| --- | --- |
| `RSH_NO_UPDATE=1` | Disable automatic client updates, over `auto_update` |
| `RSH_PREDICTION=never` or `always` | Override adaptive local echo prediction |
| `RSH_ESCAPE_KEY` | Change the escape character over `escape_key`; an empty value disables it |
| `RSH_AUTH` | Use another client token file instead of `~/.rsh/known` |
| `RSH_PEER` | Connect directly to an existing server at `HOST:PORT` |
| `RSH_RELEASE_ALLOWED_SIGNERS` | Path to an OpenSSH `allowed_signers` file (principal/namespace `rsh-release`) to verify `SHA256SUMS.sig` during updates |

## How it works

One `rsh serve` process holds the host's sessions and PTYs. The server
maintains a terminal model, while the client maintains a mirror for local
echo prediction and rendering.

```mermaid
flowchart LR
  Keys[Keyboard] --> Predict[Local echo prediction]
  Keys --> Input[Reliable input stream]
  Input --> Shell[Remote shell / PTY]
  Shell --> Model[Server terminal model]
  Model --> Output[Output bytes or screen differences]
  Output --> Transport[UDP / TCP fallback]
  Transport --> Terminal[Client terminal]
  Predict --> Terminal
  Terminal --> Feedback[Arrival reports]
  Feedback --> Path[Path model]
  Path --> Output
```

- **Output:** by default, while the link keeps up, the program's bytes
  travel as a deflate stream, preserving scrollback and terminal sequences. When the
  link falls behind, screen differences replace intermediate output.
- **Adaptation:** arrival reports measure capacity, delay, queueing and
  loss. The server uses them for its send window, output pacing and
  loss-protection copies. Sparse traffic can use short measurement copies
  when recent packet-pair measurements are unavailable.
- **Rendering:** the client combines output into synchronized terminal
  updates and provides adaptive local echo prediction. Ordinary interactive
  sessions render through a local terminal model with a header overlay and
  a body filling the terminal; tmux attachments and noninteractive output retain the
  byte-stream rendering path.
- **Resources:** UDP sessions share a server process and socket. Quiet
  terminal history and buffers are compacted, and idle keepalives slow
  down after inactivity.
- **Authentication:** SSH bootstraps per-client tokens. Each attachment
  uses X25519 key exchange and XChaCha20-Poly1305 encryption.

The implementation is in [`src/server.rs`](src/server.rs),
[`src/client.rs`](src/client.rs), [`src/path.rs`](src/path.rs),
[`src/proto.rs`](src/proto.rs), and [`src/terminal.rs`](src/terminal.rs).

<!-- benchmark-details:start -->
## Performance

Average FPS is the mean of the two per-run rates with buffered catch-up bursts
excluded (capped at 60 FPS); 1%/5% lows are reciprocals of pooled p99/p95 frame
gaps. Network is client RX including protocol overhead; RSS is a sample, not
peak memory. Frame observers differ across transports. See the
[measurement scope](BENCHMARK.md#measurement-scope).

### Dashboard on slow, distant and lossy links

![Dashboard FPS and lows for all five transports](docs/bench/v0.4.3/fps-dashboard.svg)

| Link | Tool | Avg FPS | 1% low | 5% low | Age ms | RX kbit/s | Client RSS MiB | Server RSS MiB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1 Mbit/s · RTT 100 ms | rsh (UDP) | 59.4 | 39.7 | 49.8 | 55 | 168 | 3.19 | 5.52 |
| 1 Mbit/s · RTT 100 ms | OpenSSH | 15.6 | 6.4 | 6.9 | 1698 | 977 | 7.43 | 19.34 |
| 1 Mbit/s · RTT 100 ms | mosh | 17.9 | 16.7 | 17.1 | 67 | 98 | 14.39 | 10.49 |
| 256 kbit/s · RTT 100 ms | rsh (UDP) | 59.2 | 36.5 | 49.0 | 63 | 168 | 3.17 | 5.64 |
| 256 kbit/s · RTT 100 ms | OpenSSH | 6.0 | 3.5 | 4.9 | 3831 | 250 | 7.37 | 19.43 |
| 256 kbit/s · RTT 100 ms | mosh | 15.8 | 13.7 | 14.8 | 82 | 88 | 14.43 | 10.41 |
| RTT 300 ms | rsh (UDP) | 58.9 | 32.4 | 49.0 | 152 | 166 | 3.17 | 5.50 |
| RTT 300 ms | OpenSSH | 57.8 | 23.3 | 48.3 | 152 | 2504 | 7.44 | 18.51 |
| RTT 300 ms | mosh | 6.6 | 6.3 | 6.4 | 159 | 37 | 14.69 | 10.28 |
| 2% loss · RTT 100 ms | rsh (UDP) | 59.3 | 46.3 | 49.3 | 52 | 308 | 3.18 | 5.96 |
| 2% loss · RTT 100 ms | OpenSSH | 17.9 | 4.2 | 5.0 | 550 | 1484 | 7.52 | 18.86 |
| 2% loss · RTT 100 ms | mosh | 16.7 | 3.7 | 17.6 | 60 | 102 | 14.37 | 10.69 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (UDP) | 30.4 | 1.9 | 33.3 | 216 | 160 | 3.43 | 6.00 |
| 256 kbit/s · RTT 400 ms · 2% loss | OpenSSH | 4.0 | 0.3 | 1.8 | 4851 | 250 | 7.38 | 19.36 |
| 256 kbit/s · RTT 400 ms · 2% loss | mosh | 4.7 | 4.6 | 4.6 | 232 | 26 | 14.43 | 10.30 |

### Coding agent TUI (spinner, RGB token streaming & diff scroll)

Models an Ink-based coding assistant redrawing an active response block,
syntax-highlighted code, scrolling diffs and a bordered prompt/status footer.
Cell-level `CHA` jumps, in-place region scrolling and `zstream` deflate keep wire
traffic ~22× smaller than SSH and ET on unconstrained links while sustaining
60 FPS on constrained links where byte streams saturate and lag.

![Coding agent TUI FPS and lows](docs/bench/v0.4.3/fps-agent.svg)

![Received KiB per displayed coding-agent frame](docs/bench/v0.4.3/network-agent.svg)

| Link | rsh RX kbit/s | SSH RX kbit/s | ET RX kbit/s | mosh RX kbit/s | RX vs SSH | RX vs ET | rsh KiB/frame | KiB/frame vs SSH / ET / mosh |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| LAN | **83** | 1862 | 1841 | 134 | **22.43×** | **22.18×** | **0.17** | 22.48× / 22.14× / 2.10× |
| RTT 100 ms | **82** | 1888 | 1860 | 58 | **22.88×** | **22.55×** | **0.17** | 22.92× / 22.64× / 2.22× |
| 1 Mbit/s · RTT 100 ms | **84** | 979 | 974 | 55 | **11.72×** | **11.66×** | **0.17** | 25.30× / 22.58× / 2.14× |
| 256 kbit/s · RTT 100 ms | **84** | 250 | 250 | 50 | **2.97×** | **2.98×** | **0.17** | 17.78× / 17.85× / 2.04× |
| RTT 300 ms | **82** | 1884 | 1859 | 21 | **22.83×** | **22.53×** | **0.17** | 23.22× / 24.40× / 2.30× |
| 2% loss · RTT 100 ms | **162** | 1069 | 1228 | 56 | **6.62×** | **7.60×** | **0.33** | 26.02× / 25.12× / 1.14× |
| 512 kbit/s · RTT 200 ms · 1% loss | **158** | 494 | 499 | 30 | **3.12×** | **3.15×** | **0.33** | 12.48× / 11.82× / 1.20× |

| Link | Tool | Avg FPS | 1% low | 5% low | Age ms | RX kbit/s | Client RSS MiB | Server RSS MiB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| LAN | rsh (UDP) | 59.9 | 50.3 | 52.9 | 1 | 83 | 3.13 | 5.56 |
| LAN | OpenSSH | 59.7 | 47.8 | 52.4 | 1 | 1862 | 7.37 | 18.51 |
| LAN | ET | 60.0 | 51.3 | 53.5 | 1 | 1841 | 18.07 | 14.29 |
| LAN | mosh | 45.9 | 35.0 | 38.8 | 10 | 134 | 15.25 | 10.44 |
| 1 Mbit/s · RTT 100 ms | rsh (UDP) | 59.5 | 45.7 | 49.5 | 53 | 84 | 3.11 | 5.48 |
| 1 Mbit/s · RTT 100 ms | OpenSSH | 27.6 | 6.8 | 13.8 | 1086 | 979 | 7.38 | 18.80 |
| 1 Mbit/s · RTT 100 ms | ET | 30.8 | 9.2 | 19.6 | 1238 | 974 | 16.77 | 14.38 |
| 1 Mbit/s · RTT 100 ms | mosh | 18.3 | 16.2 | 17.5 | 64 | 55 | 14.74 | 10.38 |
| 256 kbit/s · RTT 100 ms | rsh (UDP) | 59.2 | 40.0 | 50.0 | 57 | 84 | 3.12 | 5.91 |
| 256 kbit/s · RTT 100 ms | OpenSSH | 9.9 | 5.2 | 5.3 | 3089 | 250 | 7.35 | 19.23 |
| 256 kbit/s · RTT 100 ms | ET | 9.9 | 5.3 | 7.0 | 3093 | 250 | 18.06 | 14.40 |
| 256 kbit/s · RTT 100 ms | mosh | 17.1 | 13.7 | 15.1 | 73 | 50 | 14.75 | 10.44 |
| RTT 300 ms | rsh (UDP) | 59.8 | 46.3 | 50.0 | 152 | 82 | 3.13 | 5.58 |
| RTT 300 ms | OpenSSH | 58.8 | 37.3 | 49.5 | 152 | 1884 | 7.48 | 18.45 |
| RTT 300 ms | ET | 55.2 | 20.4 | 49.8 | 152 | 1859 | 16.30 | 14.19 |
| RTT 300 ms | mosh | 6.6 | 6.3 | 6.4 | 160 | 21 | 14.78 | 10.26 |
| 2% loss · RTT 100 ms | rsh (UDP) | 58.9 | 43.9 | 50.0 | 52 | 162 | 3.14 | 6.21 |
| 2% loss · RTT 100 ms | OpenSSH | 15.4 | 2.7 | 4.8 | 193 | 1069 | 7.68 | 18.90 |
| 2% loss · RTT 100 ms | ET | 19.7 | 4.8 | 9.2 | 569 | 1228 | 16.86 | 14.79 |
| 2% loss · RTT 100 ms | mosh | 17.9 | 6.3 | 17.4 | 60 | 56 | 14.76 | 10.66 |

### Random full screen

Every cell changes each frame, exposing bandwidth and frame-gap limits.

![Random-screen FPS and lows](docs/bench/v0.4.3/fps-random.svg)

| Link | Tool | Avg FPS | 1% low | 5% low | Age ms | RX kbit/s | Client RSS MiB | Server RSS MiB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1 Mbit/s · RTT 100 ms | rsh (UDP) | 24.4 | 17.6 | 21.3 | 101 | 942 | 3.16 | 5.70 |
| 1 Mbit/s · RTT 100 ms | OpenSSH | 8.1 | 6.3 | 6.7 | 3004 | 979 | 7.47 | 19.72 |
| 1 Mbit/s · RTT 100 ms | mosh | 16.2 | 14.3 | 15.4 | 106 | 702 | 14.62 | 10.45 |
| RTT 300 ms | rsh (UDP) | 58.5 | 31.4 | 44.2 | 154 | 2720 | 3.19 | 5.78 |
| RTT 300 ms | OpenSSH | 53.6 | 12.3 | 34.2 | 152 | 5794 | 7.71 | 18.64 |
| RTT 300 ms | mosh | 6.6 | 6.4 | 6.4 | 162 | 284 | 14.31 | 10.23 |
| 2% loss · RTT 100 ms | rsh (UDP) | 56.9 | 31.0 | 46.7 | 54 | 5128 | 3.77 | 6.00 |
| 2% loss · RTT 100 ms | OpenSSH | 10.2 | 3.3 | 5.0 | 3218 | 1420 | 7.59 | 20.08 |
| 2% loss · RTT 100 ms | mosh | 16.1 | 3.7 | 6.4 | 62 | 796 | 14.44 | 10.92 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (UDP) | 3.6 | 1.0 | 1.3 | 378 | 201 | 3.46 | 5.79 |
| 256 kbit/s · RTT 400 ms · 2% loss | OpenSSH | 1.8 | 0.4 | 1.2 | 4191 | 238 | 7.58 | 19.51 |
| 256 kbit/s · RTT 400 ms · 2% loss | mosh | 3.8 | 1.1 | 2.2 | 386 | 184 | 14.43 | 10.49 |

### Network and memory

![Received KiB per displayed dashboard frame](docs/bench/v0.4.3/network.svg)

![Client and server RSS for ten idle sessions](docs/bench/v0.4.3/memory-sessions.svg)

The [full benchmark report](BENCHMARK.md) includes CPU/RSS, packets, connection,
echo, bulk output, link changes and recovery, with all attempts retained.

### Moving network

Each evaluation contains two common 30-second impairment cycles over 60 seconds.
Four sessions use 100×30 workload PTYs. These observations are separate from
static tests and from the other rsh-transport cohort.

![Moving-link FPS and lows, each evaluation separate](docs/bench/v0.4.3/moving.svg)

Dashboard rsh averages: **37.53 / 36.65 FPS** across the two evaluations.

Random screen rsh averages: **27.45 / 27.93 FPS** across the two evaluations.

Coding agent TUI rsh averages: **42.48 / 40.93 FPS** across the two evaluations.

Buffered catch-up bursts are excluded from FPS; frame age, gaps and replay
application timestamps remain in the [moving comparison](BENCHMARK.md#11-moving-network).
Moving RSS uses the larger of midpoint/end samples; scene traffic includes
warmup/drain. Synthetic links do not establish performance on every real radio
network or fairness with competing traffic.
<!-- benchmark-details:end -->

## Benchmark lab

The lab compares tools in separate Docker server/client pairs, each with
its own shaped link. Build the test image first:

```sh
scripts/dist.sh
python3 benchmark/harness/run.py build
```

Run render and link-switch tests:

```sh
python3 benchmark/lab/lab.py run --tools ssh,mosh,rsh \
  --tests render,switch --nets lan,wan,lowbw,highlat \
  --switches lan:lowbw,lowbw:highlat \
  --scenes compress,bandwidth,agent --fps 60 --duration 8 --iterations 2 --parallel 4
```

Performance measurements use four parallel jobs and two evaluations per case,
including session memory, in both development and published comparisons.
These defaults reflect the measurement host's four performance cores; they do
not pin processes to physical cores. Historical measurements retain their
recorded concurrency and repeat counts and are kept separate from new runs.
`--session-iterations` overrides the session-memory repeat count.

Run the moving-network demo:

```sh
python3 benchmark/lab/lab.py demo --tools ssh,mosh,rsh --events '' \
  --nets moving --scenes compress,bandwidth,agent --fps 60 --duration 60
```

To compare two Linux builds, pass `--rsh /path/to/baseline` and
`--rsh-b /path/to/candidate`. Select `rsh,rsh-b` for UDP or
`rsh-tcp,rsh-b-tcp` for TCP. Both `run` and `demo` install the requested
builds; the second uses port 2223. For example, a four-pane moving demo:

```sh
python3 benchmark/lab/lab.py demo \
  --rsh /path/to/baseline --rsh-b /path/to/candidate \
  --tools ssh,mosh,rsh-tcp,rsh-b-tcp --events '' \
  --nets moving --scenes compress,bandwidth --fps 60
```

The moving profile repeats a 30-second sequence of congestion, weak
signal, a one-second handover outage and recovery. All sessions use the
same intended delay/rate/outage schedule on the Docker VM clock. Each
session has an isolated link with the same configured capacity. Its loss percentages describe shared intervals
of link outage, not independent per-packet random-loss probabilities.

The top header shows the active profile. Each session header shows the
program, FPS, displayed-frame age and received network traffic. Frame age
is not a network RTT measurement. Actual application timestamps are saved
because OS scheduling can introduce differences between containers.

Results are saved under `benchmark/lab/out/`. Use `lab.py --help` for all
profiles and tests. Stop a demo with **Ctrl-b X**, or from another shell:

```sh
python3 benchmark/lab/lab.py stop
```

## Development

```sh
(ulimit -n 4096 && cargo test --locked --all-targets)
python3 -m unittest discover -s benchmark/lab -p 'test_*.py' -v
```

The Rust suite opens 300 idle TCP connections. The subshell sets its file
descriptor limit for this run.

Container integration tests are available in
[`tests/container`](tests/container); read each script's setup requirements
before running it. CPU profiling tools are in
[`benchmark/profile`](benchmark/profile).

## References

The sender/receiver design draws on work on interactive state delivery,
receiver arrival feedback and congestion estimation. The links below
record those influences and the corresponding mechanisms in this code.
rsh uses its own wire protocol and control rules; the mappings describe
ideas, not protocol compatibility or complete implementations of the
referenced algorithms.

| Reference | Connection to rsh |
| --- | --- |
| Winstein and Balakrishnan, [Mosh: An Interactive Remote Shell for Mobile Clients](https://www.usenix.org/conference/atc12/technical-sessions/presentation/winstein), USENIX ATC 2012 | Predictive local echo and sending current terminal state when intermediate output becomes obsolete. See [client prediction](src/client.rs) and [server screen delivery](src/server.rs). rsh also carries a byte stream while the link keeps up. |
| Smith et al., [SQP: Congestion Control for Low-Latency Interactive Video Streaming](https://research.google/pubs/sqp-congestion-control-for-low-latency-interactive-video-streaming/), 2022 | Measuring an application-limited link with the application's own bursts. [PathModel](src/path.rs) estimates rate from packet-train bytes and receiver arrival spacing, with extra handling for sparse terminal updates. |
| Fouladi et al., [Salsify: Low-Latency Network Video through Tighter Integration between a Video Codec and a Transport Protocol](https://www.usenix.org/conference/nsdi18/presentation/fouladi), NSDI 2018 | Jointly considering content production and transmission budget. The [server](src/server.rs) substitutes current-screen differences for obsolete queued output. rsh does not use Salsify's video codec or per-frame encoding search. |
| [WebRTC transport-wide congestion feedback](https://webrtc.googlesource.com/src/+/refs/heads/main/docs/native-code/rtp-hdrext/transport-wide-cc-02/README.md) and [Google Congestion Control draft](https://datatracker.ietf.org/doc/html/draft-ietf-rmcat-gcc-02) | Packet numbers and receiver-side timing inform sender estimates. See [Feedback](src/proto.rs), [client arrival reports](src/client.rs) and [path estimation](src/path.rs). rsh uses delay above a recent floor and packet trains, rather than implementing GCC's full trendline controller or RTCP format. |
| Cardwell et al., [BBR: Congestion-Based Congestion Control](https://research.google/pubs/bbr-congestion-based-congestion-control/), CACM 2017 | Separating bottleneck rate, propagation delay and standing queue, and accounting for bytes in flight. See [path rate/RTT estimates](src/path.rs) and [server drain_backlog](src/server.rs). The sparse terminal workload uses its own estimator; rsh does not implement BBR's complete state machine. |
| [RFC 6298: Computing TCP's Retransmission Timer](https://datatracker.ietf.org/doc/html/rfc6298), 2011 | [Sender](src/proto.rs) maintains smoothed RTT and RTT variation and avoids ambiguous retransmission samples (Karn's rule). The base RTO estimate is clamped to 50–1000 ms; the effective retransmission timeout can extend to 3 s for path RTT and drain time. These are application-specific bounds. |
| [RFC 5827: Early Retransmit for TCP and SCTP](https://www.rfc-editor.org/info/rfc5827/), 2010 | [Sender::on_ack](src/proto.rs) reduces the duplicate-ACK threshold for thin streams with few outstanding datagrams. |
| [RFC 9002: QUIC Loss Detection and Congestion Control](https://datatracker.ietf.org/doc/html/rfc9002), 2021 | A design reference for receiver hold-time/ACK-delay accounting and packet-based loss evidence. [PathModel::feedback](src/path.rs) subtracts reported receiver hold time. rsh's retransmission timer remains its own RFC-6298-derived timer; it does not implement QUIC recovery. |

Additional work considered during design includes
[Pudica (NSDI 2024)](https://www.usenix.org/conference/nsdi24/presentation/wang-shibo)
on low queueing for interactive frames,
[Copa (NSDI 2018)](https://web.mit.edu/copa/)
on delay-based control and competition, and
[Sprout (NSDI 2013)](https://www.usenix.org/system/files/conference/nsdi13/nsdi13-final113.pdf)
on stochastic cellular delivery forecasts. Their complete controllers are
not implemented here. The [benchmark report](BENCHMARK.md) describes the
independent experiments used to evaluate rsh.
