# emoji-picker-rs

A fast emoji picker for Wayland, written in Rust. A rewrite of
[emoji.py](https://github.com/adelmonte/emoji.py).

No GTK, Qt or GPU stack: the window is a plain `xdg_toplevel` drawn in software
with [gui-toolkit](https://github.com/adelmonte/gui-toolkit), with color emoji rendered by
[cosmic-text](https://github.com/pop-os/cosmic-text).

![screenshot](demo.png)

## Installation

On Arch:

```bash
cd packaging && makepkg -si
```

From source:

```bash
sudo pacman -S rust libxkbcommon fontconfig noto-fonts-emoji curl wtype wl-clipboard
cargo build --release
```

The binary is `target/release/emoji`.

Runtime requirements:

- A Wayland compositor with `xdg-shell` (any modern one: niri, sway, Hyprland,
  river, KDE, GNOME, …)
- `libxkbcommon`
- A color emoji font, e.g. Noto Color Emoji
- `fc-match` (fontconfig), used to find your default sans-serif and emoji fonts
- `wtype` to type the emoji and/or `wl-copy` to copy it
- `curl`, once, to download the emoji list

## Usage

```bash
./target/release/emoji
```

Start typing to search. Clicking an emoji, or pressing Enter, picks it.

| Key                        | Action                                   |
| -------------------------- | ---------------------------------------- |
| typing                     | filter by name, alias or tag             |
| Backspace                  | delete a character                       |
| Ctrl+Backspace             | delete a word                            |
| Ctrl+U                     | clear the search                         |
| Arrow keys                 | move the selection                       |
| Page Up / Page Down        | move the selection a page                |
| Home / End                 | jump to the first / last emoji           |
| Enter                      | pick the selected emoji                  |
| Escape                     | close                                    |

The status line shows the name of the hovered (or selected) emoji and the number
of matches. The window also closes when it loses keyboard focus.

### Example keybind (niri)

```kdl
Ctrl+Shift+E { spawn "/path/to/emoji-picker-rs/target/release/emoji"; }
```

The window reports the app-id `emoji`, so you can target it in window rules:

```kdl
window-rule {
    match app-id="emoji"
    open-floating true
}
```

## How It Works

Downloads emoji data from GitHub's gemoji database on first run and caches it at
`~/.cache/emojis.json`. Searches match each emoji's description, aliases and
tags.

When an emoji is picked the window is destroyed, and after focus has returned to
the previous window the emoji is typed with `wtype` and copied to the clipboard
with `wl-copy`.

The UI is built on gui-toolkit, which talks to the compositor directly:

- **Rendering:** each frame is drawn on the CPU into a `wl_shm` buffer. Emoji
  are shaped and rasterized with cosmic-text/swash (so ZWJ sequences, skin
  tones and flags work) and cached as bitmaps; only visible rows are drawn.
  Redraws are paced by frame callbacks.
- **HiDPI:** uses `wp_fractional_scale_v1` + `wp_viewporter` when available for
  crisp output at fractional scales, and integer buffer scale otherwise.
- **Input:** keyboard via xkbcommon with key repeat; the cursor is set through
  `wp_cursor_shape_v1` (falling back to the cursor theme).
- **Focus:** honors `XDG_ACTIVATION_TOKEN` so launchers can hand focus to the
  window.

Colors and font follow your GTK theme and can be overridden in
`~/.config/gui-toolkit/theme.toml`.

### Benchmarking

Set `EMOJI_BENCH=1` to print startup timings to stderr and exit once the first
frame has been presented:

```text
$ EMOJI_BENCH=1 ./target/release/emoji
[bench] window created @ 0 ms
[bench] emojis loaded (1870) @ 8 ms
[bench] first frame committed (1050x750 @ 1.5) @ 44 ms
[bench] first frame presented @ 50 ms
```
