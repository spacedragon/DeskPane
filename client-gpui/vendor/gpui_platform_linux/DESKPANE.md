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

## External xdg-activation token

DeskPane adds `with_activation_token(Option<String>, impl FnOnce() -> R)` so a
one-shot token received over D-Bus (from `StatusNotifierItem.ProvideXdgActivationToken`
or a second-instance launch carrying `XDG_ACTIVATION_TOKEN`) is passed directly to
`xdg_activation_v1.activate` inside `WaylandWindow::activate` instead of requesting
a fresh token without a recent input serial. When no external token is set, the
original behavior is unchanged.
