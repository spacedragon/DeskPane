DeskPane for browsers

Preview. Open a Host in a browser, without installing or pairing anything.

1. Unpack the ZIP. Opening index.html directly does not work.
2. Run in this folder:  python3 serve.py
   On Windows:          py serve.py
3. Open http://127.0.0.1:8788/ in Chrome, Edge, Safari or Firefox.
4. On the Host, turn on remote access. Under "Open in a browser", select
   "Create and copy session key". Paste it into the page and connect.

The key works once and for 5 minutes. The session ends when you disconnect,
close or reload the page, or end it on the Host.

The server listens on this computer only. To use a phone, put the folder on any
static web server with HTTPS. Browsers do not decode video on plain HTTP pages
of other computers.

The browser stores neither the key nor an identity.

Keep the relay connection open. On the same private IPv4 subnet the browser
also tries WebRTC for the picture, sound and controls. The session details
show the selected path. If direct UDP is unavailable the relay carries the
session. No additional pairing or firewall changes are required.

test-pattern.html is a synthetic picture for tests of the connection.

SHA256SUMS lists all files. Instructions and limits:
https://github.com/spacedragon/DeskPane/blob/main/docs/web-client.md
