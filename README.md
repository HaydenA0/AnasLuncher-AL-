# anaslauncher (`al`)

A small, keyboard-driven application launcher for Wayland, in the spirit of
Raycast, Alfred, Ulauncher or Vicinae. Press a key, type a few letters, hit
Enter, and the app opens. It also keeps a searchable clipboard history with
image and text previews.

It's built with Rust, GTK4 and gtk4-layer-shell, and made for Sway/SwayFX
(any wlroots compositor with layer-shell should work).

## What it does

- **App launcher**: lists your installed apps, most-used first, and filters as you type.
- **Clipboard history**: press `vv` to browse what you've copied (via [cliphist](https://github.com/sentriz/cliphist)), with a preview pane for images and long text. Pick one or several entries to copy back.
- **Settings**: choose the launcher's font and font size, with a live preview.
- **Instant**: runs in the background, so opening it just shows a window that's already built.

## Install

Needs GTK4 and gtk4-layer-shell; cliphist is optional, for the clipboard view.

```sh
sudo pacman -S gtk4 gtk4-layer-shell cliphist   # Arch; adjust for your distro
make install                                    # builds and installs `al` to ~/.cargo/bin
```

Then in your sway config:

```
# Start al in the background and open/close it with Super+D
exec al --daemon
bindsym $mod+d exec al

# Record clipboard history for the vv view
exec wl-paste --watch cliphist store

# SwayFX only: blur what's behind the launcher
layer_effects "anaslauncher" "blur enable; blur_ignore_transparent enable; corner_radius 12"
```

`make uninstall` removes it.

## Usage

Run `al` (or press your keybinding) to open the launcher, and again to close it.

| Key | Does |
|---|---|
| typing | search (case-insensitive) |
| `↓` `↑` or `Shift+J` `Shift+K` | move the selection |
| `Enter` | open the app / copy the clipboard entry / pick the setting |
| `Esc` | go back a step, or close |
| `vv` (quick double tap) | open the clipboard history |
| `Shift+↓` `Shift+↑` | in the clipboard: select several entries (Enter copies them joined, oldest first) |
| `←` `→` | in Settings: change the font size |

Search for **Settings** in the app list to change the font.

## Commands

| Command | Does |
|---|---|
| `al` | toggle the launcher (starts the background instance if needed) |
| `al --daemon` | run the background instance (put this in your sway config) |
| `al --quit` | stop the background instance |

## Files

- `~/.config/anaslauncher/config`: font settings (`font = …`, `font_size = …`)
- `~/.local/share/anaslauncher/history`: launch counts used to sort apps
