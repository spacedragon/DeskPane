# Linux keyboard dispatch

This is gpui_platform_linux 0.3.0 from crates.io, licensed under Apache-2.0.
DeskPane exposes the current XKB keycode during synchronous Wayland and X11
key dispatch, including Wayland repeats. The previous value is restored on
return. GPUI text composition and shortcut matching use the current XKB map.

On Wayland, removing the keyboard or replacing its keymap clears repeat and
composition state. A `NoKeymap` or unreadable map leaves the keyboard inactive
until a usable XKB map arrives. Events from a released keyboard are ignored.
When a focused keyboard loses its map, a synchronous modifiers reset identifies
the loss to the session. The session releases keys while preserving pointer drags.
The window also discards marked text.

To check hot-plug behavior, hold a repeating key, remove the keyboard capability
and reattach with `NoKeymap`. Send modifiers and key events before installing an
XKB map. The client should stay open without repeating or forwarding stale keys.
After the map arrives, check that presses, releases and repeats work again.

On X11 the window requests the KeymapNotify snapshot paired with FocusIn.
Keys already down at that boundary are marked held until their own release.
The session ignores repeats without a matching press in the focused window.
XKB detectable repeat is requested for this connection only, so synthetic
releases cannot clear the snapshot between event batches. On legacy servers,
a matching release and press have the same window, keycode and X timestamp.
If an inherited key's release was already dispatched before the next poll,
the matching press restores its held status. A different timestamp starts
a fresh press. Focus changes discard the pairing state.
