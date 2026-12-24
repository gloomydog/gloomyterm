<p align="center"><img src="gloomyterm.svg" width="128" alt="gloomyterm icon: a winking shiba"></p>

# gloomyterm

A lightweight, Wayland-only terminal written in Rust, with tiling built in.

I built gloomyterm to replace my foot + tmux setup with a single process. It uses less memory and no more CPU time than [foot](https://codeberg.org/dnkl/foot) in the tests below, and covers the everyday essentials (splits, tabs, copy mode, search, a status bar) without needing tmux.

It does not support X11, and it does not detach and reattach sessions: closing the window ends the programs inside it. If you rely on that, keep using tmux.

![gloomyterm with three panes: Vim on the left, a Sixel image at the top right and a shell at the bottom right](assets/screenshot.png)

## Memory usage

Memory in MiB (PSS), lower is better:

| Scenario | gloomyterm | foot | foot + tmux |
|---|---:|---:|---:|
| After a little output (40 short lines) | **19.3** | 22.5 | 25.7 |
| After 50,000 lines, all kept in scrollback | **24.7** | 104.2 | 49.5 |

With foot's default scrollback of 1,000 lines, foot uses 25.8 MiB in the second test, but keeps only those last 1,000 lines.

<details>
<summary>How this was measured</summary>

- gloomyterm 0.1.0, foot 1.29.0 and tmux 3.8a on Arch Linux (Linux 7.3.9), measured on 2026-12-23.
- One maximized window with one pane at 1920x1080, scale 1, `monospace:size=18`, background alpha 0.85, in headless sway with the pixman renderer.
- Scrollback was set to 50,000 lines: in gloomyterm, in foot when used alone, and in tmux for foot + tmux.
- The 50,000 lines were 3.3 MiB of generated, log-like text with some color. Compression results depend on the content.
- Values are the median PSS from `/proc/PID/smaps_rollup` over 3 runs (first row) or 5 runs (second row). foot + tmux is the sum of foot, the tmux client and the tmux server. The program running inside the terminal is not counted.
- About 16 MiB of gloomyterm's total is its two 1080p window buffers, so usage grows with window size.
- Another foot + tmux session was running on the machine. PSS splits shared pages between processes, which slightly favors foot and tmux here.

</details>

## CPU usage

CPU time in seconds, summed over all threads, lower is better. The percentage is the average load, where 100% is one core:

| Scenario | gloomyterm | foot | foot + tmux |
|---|---:|---:|---:|
| Idle for 8 s | 0.001 (0%) | 0.001 (0%) | 0.001 (0%) |
| One character at a time, 20 per second for 8 s | **0.08** (1%) | 0.14 (2%) | 0.19 (2%) |
| Scrolling, 30 lines per second for 8 s | **0.73** (9%) | 1.16 (15%) | 1.42 (18%) |
| Redrawing the whole screen in color, 30 times per second for 8 s | **3.13** (39%) | 8.20 (103%) | 13.73 (172%) |
| Printing 88 MB at once | **2.92** (99%) | 6.93 (237%) | 56.62 (270%) |

Printing the 88 MB took about as long in gloomyterm (3.0 s) as in foot (2.9 s), which spreads the work over several threads. foot + tmux took 21.0 s.

<details>
<summary>How this was measured</summary>

- gloomyterm 0.1.1, foot 1.29.0 and tmux 3.8a on Arch Linux (Linux 7.3.9), on an Intel Core i5-1035G1 with the `powersave` governor, measured on 2026-12-24.
- The same window, font, scrollback and headless sway as in the memory test. The window did not have keyboard focus.
- Values are the median of 3 runs, read from `/proc/PID/task/*/schedstat`. foot + tmux is the sum of foot, the tmux client and the tmux server. The compositor and the program running inside the terminal are not counted.
- The output was generated, log-like text with some color, except for the whole screen test, where every cell got a random character and one of 240 colors.
- Real keyboard input, input methods and scrolling back through the history were not measured.

</details>

## Features

- Splits, tabs, zoom, vi-style copy mode, search and a status bar
- One process, one thread; only changed rows are redrawn, on the CPU through `wl_shm`, and scrolling moves the rows already drawn
- Compressed scrollback, 50,000 lines by default
- IME input through text-input-v3, switched off automatically after the prefix key and in copy mode
- Sixel images (`chafa`, `img2sixel`, `yazi` and others)
- OSC 8 hyperlinks, opening URLs from the keyboard, and drag and drop of files to insert their paths
- Fractional scaling, clipboard and primary selection, OSC 52 (write only), synchronized updates, and the kitty keyboard protocol (flag 1)

## Install

You need a Rust toolchain with edition 2024 support (1.85 or later), freetype2, fontconfig and libxkbcommon.

```sh
cargo build --release
install -Dm755 target/release/gloomyterm ~/.local/bin/gloomyterm
install -Dm644 gloomyterm.desktop ~/.local/share/applications/gloomyterm.desktop
install -Dm644 gloomyterm.svg ~/.local/share/icons/hicolor/scalable/apps/gloomyterm.svg
```

For development, `cargo build --profile quick` gives faster incremental builds.

## Configuration

gloomyterm works without a config file. To change the defaults, copy the sample and edit it:

```sh
install -Dm644 gloomyterm.ini ~/.config/gloomyterm/gloomyterm.ini
```

Press `Ctrl+a` then `r` to reload it.

## Key bindings

The prefix is `Ctrl+a`.

| Action | Direct | After the prefix |
|---|---|---|
| Split left/right | `Alt+Enter` `Alt+\` | `Enter` `\` `\|` `%` |
| Split top/bottom | `Alt+-` | `-` `"` |
| Move between panes | `Alt+h/j/k/l` | `h/j/k/l`, arrows, `o` `;` |
| Resize pane | Drag the border | `H/J/K/L` (repeatable), `Ctrl+arrows` |
| Close pane | `Alt+x` | `x` |
| Toggle zoom | `Alt+z` | `z` |
| New tab | `Alt+t` | `c` `t` |
| Switch tab | `Alt+1` to `Alt+5` | `1` to `9`, `n` `p` `Tab` |
| Rename / close tab | | `,` / `&` |
| Swap panes / move pane to a new tab / next layout | | `{` `}` / `!` / `Space` |
| Copy mode | | `[` |
| Search | `Ctrl+Shift+r` | `/` |
| Copy | `Ctrl+Shift+c` | |
| Paste | `Ctrl+Shift+v` | `]` |
| Label links and open one (hold `Shift` to copy it) | `Ctrl+Shift+o` | `u` |
| Previous / next prompt | `Ctrl+Shift+z` / `Ctrl+Shift+x` | |
| Scroll by page | `Shift+PageUp/PageDown` | |
| Font size: larger / smaller / reset | `Ctrl+plus` / `Ctrl+minus` / `Ctrl+0` | |
| New window | `Ctrl+Shift+n` | |
| Open a URL | `Ctrl+click` | |
| Reload config | | `r` |

To select text over an application that uses the mouse, hold `Shift` while dragging.

Copy mode keys: `h j k l w b e 0 ^ $ gg G H M L`, `Ctrl+u/d/b/f`, `v` `V` `Ctrl+v`, `o`, `y`/`Enter`, `/ ? n N`, `q`.

### Jumping between prompts

Your shell has to mark its prompts with OSC 133. For bash, add this to the end of `~/.bashrc` (after `starship init`, if you use starship):

```sh
PROMPT_COMMAND="${PROMPT_COMMAND:+$PROMPT_COMMAND;}printf '\\e]133;A\\e\\\\'"
```

## Not supported

- Detaching and reattaching sessions
- kitty and iTerm2 image protocols
- Ligatures
- Title bars on compositors without server-side decorations, such as GNOME

## Source layout

| File | Contents |
|---|---|
| `term.rs` | VT emulation, screen, compressed scrollback, reflow |
| `layout.rs` | Tiling tree |
| `app.rs` | Tabs, panes, input, frame composition |
| `wl.rs` | Wayland protocols, buffers, main loop |
| `sixel.rs` | Sixel decoding and image storage |
| `font.rs` `boxdraw.rs` `render.rs` | Glyphs and drawing |
| `copy.rs` `keys.rs` `config.rs` `pty.rs` | Copy mode, key encoding, configuration, child processes |

## License

[MIT](LICENSE)
