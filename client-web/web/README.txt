DeskPane for browsers

Preview. Open a paired Host in a browser, without installing DeskPane.

1. Unpack the ZIP. Opening index.html directly does not work.
2. Run in this folder:  python3 serve.py
   On Windows:          py serve.py
3. Open http://127.0.0.1:8788/ in Chrome, Edge, Safari or Firefox.
4. On the Host, turn on remote access and copy the pairing info. Paste it, pair
   and connect.

The server listens on this computer only. To use a phone, put the folder on any
static web server with HTTPS. Browsers do not decode video on plain HTTP pages
of other computers.

The identity of this browser stays in its storage. "Clear this browser's
identity" deletes it. Remove the old device on the Host as well.

test-pattern.html is a synthetic picture for tests of the connection.

SHA256SUMS lists all files. Instructions and limits:
https://github.com/spacedragon/DeskPane/blob/main/docs/web-client.md
