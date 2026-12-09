.PHONY: install uninstall

# Builds `al` and installs it to ~/.cargo/bin, which is on PATH (sway's too).
# Uses already-downloaded crates when it can, and only fetches if some are missing.
install:
	@pkg-config --exists gtk4 gtk4-layer-shell-0 || { \
		echo "Missing GTK4 or gtk4-layer-shell. Install them with:"; \
		echo "  sudo pacman -S gtk4 gtk4-layer-shell"; \
		exit 1; }
	@command -v cliphist >/dev/null || \
		echo "Note: cliphist isn't installed, so the vv clipboard view will be empty (sudo pacman -S cliphist)."
	cargo install --path . --locked --offline || cargo install --path . --locked

uninstall:
	cargo uninstall anaslauncher
