# Terminal Extensions & Compatibility Matrix

In addition to text cells, colors, styled underlines, and `OSC 8` hyperlinks,
`rsh` tracks and restores modern terminal extensions across reattach and live
server upgrades (`RSHUP5`), and cleans them up on detach or exit so remote state
never leaks into the local terminal.

## Supported extensions

- **Stateful OSCs**: progress bar (`OSC 9;4`), working directory (`OSC 7`, `OSC 9;9`, `OSC 1337;CurrentDir`), pointer shape (`OSC 22`), dynamic palette & colors (`OSC 4/10/11/12` & `104/110/111/112`), and iTerm2 badges/user vars (`OSC 1337;SetBadgeFormat` / `SetUserVar`).
- **Large clipboard & notifications**: `OSC 52` payloads up to 4 MiB (decoupled from the 256 KiB control-sequence cap) with `clipboard_read` read guarding, and configurable desktop notifications (`OSC 9`, `OSC 777;notify`, `OSC 99`, `OSC 1337;RequestAttention`) via `notifications` in `~/.rsh/config.yaml` (or `~,` settings) without blocking `OSC 9;4` or `OSC 9;9`.
- **Capability queries & modern modes**: forwards `DCS` queries (`XTGETTCAP`, `DECRQSS`), `XTVERSION`, `DA2`/`DA3`, `CSI ? 996 n` theme queries, and nested `DCS tmux;` / GNU `screen` passthrough; answers `DECRQM` (`CSI ? <m> $ p`) accurately for `?2026`, `?2027`, `?2031`, `?2048`, `?1007`, and `?1016`; tracks `?2027` (grapheme cluster width), `?2031` (color scheme updates), and `?2048` (in-band pixel resize `CSI 48 t`).
- **Position-anchored shell integration & text sizing**: preserves `OSC 133` / `OSC 633` semantic prompt marks (including scrollback history) and `OSC 66` Kitty text sizing spans at their exact `(row, col)` coordinates across diffs, scrolls, and alternate-screen transitions.
- **Inline graphics**: bounded per-session LRU store (32 MiB) for **Kitty Graphics** (`APC \x1b_G...`, chunked transfers, queries `a=q`, direct placements, deletions, `U=1` Unicode Placeholders, and silent `q=2` restore), **Sixel** (`DCS ... q`, preserving `;4` in `DA1` when the host terminal advertises it), and **iTerm2** (`OSC 1337;File=...`) with cell-size tracking (`CSI 16t`), scroll shifting, overwrite invalidation, reattach restore, and detach cleanup.
- **Split-pane hardware scrolling & `--tmux --inspect`**: probes local `DECLRMM` (`CSI ? 69 $ p`) support to accelerate vertical split-pane scrolling via `DECSLRM` on the client output path, and supports passthrough `Viewport` inspect mode (`--tmux --inspect` / `~i`) without hijacking tmux mouse or copy-mode.

### Inline images in ordinary sessions

New interactive shells keep `TERM=xterm-256color` and pass through a recognized
`TERM_PROGRAM` (Ghostty, Kitty, WezTerm or iTerm.app) so applications can select
their image protocol. With no program name, `xterm-ghostty` and `xterm-kitty`
also identify the terminal. Unknown terminals, dumb terminals and local
tmux/screen wrappers use `TERM_PROGRAM=rsh`. Reattaching keeps the existing
shell environment.

Direct Kitty images follow the text into primary screen history within the
existing image cache limits. When the terminal height changes, the image
anchors move with the rows pushed into or pulled out of history.
PNG placements are cropped at the viewport edges.
The v6 server handoff retains live placements only. An image already in
scrollback can disappear during a server upgrade.

## Remote shell comparison (rsh vs. OpenSSH, Eternal Terminal, mosh)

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

## Host terminal emulator compatibility

Whether a forwarded extension renders visibly depends on your local terminal
emulator. Unsupported sequences are safely ignored by the host terminal.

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

*(Host terminal support varies by release version and user configuration; `⚠️` indicates partial, version-gated, or opt-in support.)*

## Verification script

Run [`scripts/ext_lab.py`](scripts/ext_lab.py) (zero external dependencies,
Python 3 stdlib only) inside an `rsh` session to probe live terminal replies
and visually verify every phase on your installed terminal:

```sh
python3 scripts/ext_lab.py                  # guided tour across Phases 1–5
python3 scripts/ext_lab.py --phase queries  # live DA1/DA2/XTVERSION/XTGETTCAP/DECRQM/Kitty a=q probes
python3 scripts/ext_lab.py --reattach       # set active state, test `~.` detach cleanup & reattach restore
python3 scripts/ext_lab.py --all            # run all phases non-interactively
python3 scripts/ext_lab.py --self-test      # headless payload sanity check
```
