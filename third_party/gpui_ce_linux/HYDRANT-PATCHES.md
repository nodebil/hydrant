# Hydrant's patch to gpui_ce_linux 0.3.0

Base: gpui_ce_linux 0.3.0 from crates.io, unchanged except for what is listed
here. The root `Cargo.toml` points `[patch.crates-io]` at this folder and
excludes it from the workspace.

When Hydra moves to another version, Cargo skips this folder with only a
warning, and the release workflow stops. Then look at `set_visible` in the new
version:

- It destroys the xdg role when hiding: delete this folder, its two entries in
  `Cargo.toml` and its note in `NOTICE`.
- It doesn't: copy the new version here and put the patch below back.

Either way, test on GNOME: close Hydrant to the tray, check that the dock shows
nothing running, and open it again from the tray.

## src/linux/wayland/window.rs

Hiding a window only emptied it and kept its xdg role. GNOME answers that with
a new blank window, with two results: the dock showed an "Unknown" app while
Hydrant was in the tray, and the window never drew again when it came back,
because the configure event it waits for had already been sent.

Hiding now destroys the role (decoration, dialog, toplevel and xdg surface),
and showing makes a new one, as Qt and GTK do. A window created hidden gives
its role up right away.
