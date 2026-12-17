# Every remote session uses its own connection

[P0](../roadmap.md#p0-design-and-target-experience) decides to establish a separate connection for every desktop, terminal or remote application session.
Different sessions never share a connection, even if client, [paired identity](../../CONTEXT.md), Host and transport are the same.
Audio and video streams of one session may be carried by that session's connection. The number of media streams does not determine the number of connections.

## Session Boundaries

Every remote terminal tab corresponds to one independent terminal session and one connection. Several tabs can send and receive at the same time, and their input and output never mix.

In single-application mode, every attached independent main window has its own session and connection, even if the windows belong to the same application.
Menus and dialogs follow their main window and do not create another session or connection. Windows within a full-screen stream do not get a connection of their own just because they are visible in the picture.

## Protocol Compatibility

P0 requires client and Host to be upgraded together, so that both sides follow the same session and connection rules.
If either side uses an incompatible old protocol, the sides must not establish a session or fall back to the old protocol. The newer side should say that the other side needs an upgrade.
When the protocols are compatible, both sides still negotiate transport and Host backend capabilities.

## Identity, Targets and Cleanup

- Every new connection and every automatic reconnect verifies the identity again. Before verification succeeds, no session is registered, no control is granted and no capture is started.
- iroh and TLS have separate paired identities. An equal device name does not make them the same device.
- If the chosen window or display is unavailable, report a failure. Never stream something larger instead, such as the whole desktop.
- Session state is recorded per connection instance. A late or repeated disconnect notification may only clean up its own session and must not affect a new connection of the same client.
- A connection that blocks on writing must not hold up other sessions, revocation or the detection of lost connections.
- Logs do not record credentials, key content or terminal text.

## Trade-offs

Separate connections isolate the failure of a single connection. When one session is closed normally or only its connection breaks, other sessions keep sending and receiving without reconnecting.
The price is that every session has to establish its own connection and uses its own connection resources.
