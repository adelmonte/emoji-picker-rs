# emoji-picker-rs

A simple Rust GTK4 emoji picker for Wayland. A rewrite of
[emoji.py](https://github.com/adelmonte/emoji.py) that opens noticeably faster.

![screenshot](demo.png)

## Installation

```bash
sudo pacman -S rust gtk4 curl wtype wl-clipboard
cargo build --release
```

The binary is `target/release/emoji`.

## Usage

```bash
./target/release/emoji
```

Press ESC to close. Search by typing. Click an emoji to insert it.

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
`~/.cache/emojis.json`. Selected emojis are typed using `wtype` and copied with
`wl-copy` as a fallback.

Startup is tuned for a keybind-launched workflow (first frame in ~120 ms): it
skips `GtkApplication`'s D-Bus registration, skips GTK's synchronous
system-settings read at first realize (`GDK_DEBUG=default-settings`), uses the
cairo renderer, and populates the emoji grid incrementally so the window appears
immediately. Because the system-settings read is skipped, the picker uses
default theming; set `GTK_THEME` to choose a theme.
