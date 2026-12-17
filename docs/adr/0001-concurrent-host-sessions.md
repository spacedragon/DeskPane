# Several clients connect at the same time, graphical input control is exclusive per remote desktop

The existing [Host session handling](../../host/crates/deskpane-host/src/session.rs) allows only one active control session.
The goal of [P0](../roadmap.md#p0-design-and-target-experience) is to let several clients connect to the same Host at the same time.
While client A controls the desktop, client B can still open its own [independent terminal session](../../CONTEXT.md) if it is paired, authenticated by the Host and has terminal permission.
Several independent terminal sessions can also run at the same time.

## Application Access and Graphical Input

All clients that are paired and authenticated by the Host are equal. They can access all remote applications on that Host without authorizing each other.
Choosing a window only decides what is viewed or streamed. Being able to access all applications does not mean that all windows are transmitted automatically, nor that the client holds graphical input control.

The full screen and single applications on the same remote desktop share keyboard and mouse focus.
To prevent one client's input from landing in the wrong window after another client has switched focus, at most one remote client holds graphical input control of that desktop at any time.

## When Graphical Input Control Is Obtained

The following rules apply to clients that are paired and authenticated by the Host. First entry means that a new client opens this remote desktop, or a single-application window on it, for the first time.
When the former controller reconnects automatically to the same desktop, it must still be paired with the Host and authenticate again.

| Scenario | Control of the desktop | Result |
| --- | --- | --- |
| A new client enters for the first time | Free | Obtains control automatically. |
| Several new clients enter for the first time at once | Free | At most one client obtains control, the others start read-only. |
| A new client enters for the first time | Held by another client | Starts by viewing audio and video read-only and obtains control only by clicking takeover. |
| A read-only viewer that is already online | Free after the former controller's last graphical session disconnected | Stays read-only even if it is the only viewer left, and must click takeover. |
| The former controller reconnects automatically | Free | Control is restored automatically. |
| The former controller reconnects automatically | Held by another client | Does not take control back automatically and must click takeover to control again. |

## Manual Takeover

While A holds control, B does not take it by opening a window or by ordinary keyboard and mouse actions. B obtains control by explicitly clicking takeover, without A's consent.
When the takeover takes effect, B becomes the only holder of graphical input control of that desktop, and A is told that control was taken over.

All full-screen and single-application sessions that A has open on that desktop become read-only and keep playing video and audio.
A can no longer send keyboard and mouse input to that desktop but can still take control back by hand. Independent terminal sessions are not affected and keep running at the same time.

Within one desktop the Host switches in a fixed order and does not rely on A receiving the notification in time: first it stops accepting old input from A, then it releases the keys and mouse buttons that A left pressed, and only then does it allow input from B.
Input that A sent before the takeover but that arrives late is always discarded. It does not become valid again if A takes control back later. Switching control does not rebuild audio or video streams.
If the platform cannot release the keys, the affected input is paused and an error is reported.

## Disconnecting Graphical Sessions and Releasing Control

[Every session has its own connection](0002-connection-per-session.md), while graphical input control belongs to the client.
Full-screen and single-application sessions of the same client on that desktop share this control.
When a graphical session disconnects, the Host releases the keys and mouse buttons that it left pressed. Releasing keys and buttons does not itself change who holds control.

If A holds control, A keeps it as long as A has another graphical session online on that desktop, unless another client takes over.
When A's last graphical session on that desktop closes or the Host confirms that it was lost, the Host releases A's control immediately, without an additional grace period.
Independent terminals do not count as graphical sessions. The time needed to detect a lost connection is not a grace period, and this decision does not define the detection timeout.
If B has taken over, a later disconnect of A's old connection must not release B's control either.

## Trade-offs

Giving one client exclusive use of the whole computer would simplify permission checks and input dispatch, but it would keep B from reading a build log in an independent terminal while A controls the desktop.
With concurrency, the Host has to check terminal permission for each client, keep input and output of the terminals apart and manage graphical input control per remote desktop.

Allowing direct takeover makes it easy for a user to continue on another computer, but it may also interrupt the person currently in control.
Automatic reconnects restore control only when it is free, so that network jitter on A's side does not interrupt B.
