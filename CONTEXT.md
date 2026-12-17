# DeskPane Remote Access

DeskPane uses the following terms for the connections, sessions and control of several clients that access the same controlled computer.

## Language

### Connections and Sessions

**Host**:
A computer that accepts remote access from DeskPane clients.
_Avoid_: server

**Paired identity**:
The identity by which a Host recognizes a client after the two have been paired. The same paired identity can be used for several sessions.
_Avoid_: connection, session

**Connection**:
The communication channel over which client and Host send and receive the data of one remote session.
_Avoid_: pairing, media stream

**Session**:
One desktop, terminal or remote application interaction that a client carries out independently on a Host.
_Avoid_: connection, media stream

**Graphical session**:
A full-screen or single-application session of a client on a remote desktop. Independent terminal sessions are not graphical sessions.
_Avoid_: controller

**Single-application session**:
A remote application session whose target is one independent main window, including the menus and dialogs that belong to it.
When several independent main windows of the same application are attached, each main window has its own session.
_Avoid_: application process

**Media stream**:
One continuous transmission of video or audio within a session. A session can contain several media streams or none.
_Avoid_: connection, session

### Terminal

**Terminal permission**:
Permission for a paired client to open independent terminal sessions on a given Host.
_Avoid_: control of the whole computer

**Independent terminal session**:
A command line session that belongs to one remote terminal tab, has its own input and output and does not need the keyboard and mouse focus of the desktop.
Independent sessions do not mean isolation of operating system accounts.
_Avoid_: desktop terminal window, separate account

### Application Access and Graphical Input

**Application access**:
The equal right of all clients that are paired and authenticated by the Host to access all remote applications on that Host.
_Avoid_: graphical input control

**Stream target**:
The remote desktop or application window that a client has chosen to view.
_Avoid_: scope of application access

**Read-only state**:
A state in which a full-screen or single-application session can play video and audio while the client cannot send keyboard and mouse input to that desktop.
_Avoid_: shared control

**Graphical input control**:
A remote client's current control of keyboard and mouse on a remote desktop, covering the full screen and single applications on that desktop.
At most one remote client holds graphical input control of a desktop at any time. That client can have several graphical sessions.
_Avoid_: exclusive use of the whole computer, control of a single window, control of a connection

**Takeover**:
The action by which a client that is paired and authenticated by the Host obtains graphical input control of a desktop by hand.
If there is a holder, takeover does not need its consent. When it takes effect, the former holder loses control.
_Avoid_: shared control
