DeskPane for browsers

Preview. Open a Host in a browser, without installing an app.

1. Unpack the ZIP. Opening index.html directly does not work.
2. Run in this folder:  python3 serve.py
   On Windows:          py serve.py
3. Open http://127.0.0.1:8788/ in Chrome, Edge, Safari or Firefox.
4. Enter the Host's short number and six-character code, or
   open a temporary link. Select "Connect". The Host console commands
   are "number" and "code" for a temporary visit or "code long-term"
   for pairing. Never enter a pairing code on a shared device.

A link fills in the form without using the code. Keep it private. The lookup
service receives the short number. The tab keeps visit credentials in session
storage. Reloading can resume the visit. After disconnecting you have up to
5 minutes to reconnect. A copied tab cannot share the original visit. If a
paired device takes over, reconnect manually when the desktop is free.
On shared computers, select "End visit" before you leave.

For a paired Host, choose "Connect" under "My Hosts" next time. Select
"Take over" only if you want to disconnect the current guest. To stop
access, choose "Unpair". If the Host does not confirm, remove this browser
from the Host's device list. For an interrupted pairing, choose "Retry last
connection" within 15 minutes and enter the same code.

The browser encrypts saved pairings in IndexedDB with a non-exportable
AES-GCM key in the same database. Scripts from the same origin and people
with access to your browser profile can still use them. Clearing site data
or closing a private window can erase pairings. On iPhone, add the page to
your Home Screen before pairing.

For older Hosts, choose "Create and copy session key" under "Open in a
browser". Expand "Use a legacy session key" on the page, paste it and connect.
A session key works once within 5 minutes and stays in memory only.
Disconnecting, closing or reloading the page ends this kind of session.

The server listens on this computer only. To use a phone, put the folder on any
static web server with HTTPS. Browsers do not decode video on plain HTTP pages
of other computers.

Keep the relay open for authorization and signalling. The browser tries
direct WebRTC for picture, sound and controls, preferring the LAN. With a
compatible Host, the peers can exchange public addresses after authentication.
By default Cloudflare's public STUN service (stun.cloudflare.com, UDP 3478)
sees the source IP and port of discovery requests (configurable at build time
with --stun and in Host iroh.json, or disabled with off). It receives no key
or desktop data. Session details separate Media path from Signalling and STUN
mode. Note that transparent proxy tunnels can still carry public-IP UDP, so a
Direct label alone does not prove physical egress. If direct UDP is unavailable,
the relay carries the desktop. No port forwarding or additional pairing is needed.

test-pattern.html is a synthetic picture for tests of the connection.

SHA256SUMS lists all files. Instructions and limits:
https://github.com/spacedragon/DeskPane/blob/main/docs/web-client.md
