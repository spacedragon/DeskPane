# DeskPane directory protocol, version 1

The directory maps a nine-digit **short number** to the public key and the home relay of a Host. It is an address book. It knows no codes, names or device lists, and knowing a number gives no access.

The public instance is `https://id.deskpane.app`. The source is in [`deploy/directory/`](../deploy/directory/), and [directory-cloudflare-deploy.md](../docs/directory-cloudflare-deploy.md) describes how it is run. Test vectors for every implementation are in [`test-vectors/directory-v1.json`](test-vectors/directory-v1.json).

## Short number

Nine digits. The first is 1 to 9, the last is a [Damm](https://en.wikipedia.org/wiki/Damm_algorithm) check digit, which catches every single wrong digit and every swap of neighbors. `482913053` is valid, `482913057` is not. It is shown as `482 913 053`. Clients remove spaces and hyphens and check the digit before they ask. Treat the number as text: ten digits may come later.

## Signed record

Binary, in this order, integers in big-endian. The whole record is at most 384 bytes.

| Field | Bytes |
| --- | --- |
| `deskpane-directory-v1` in ASCII and one zero byte | 22 |
| Operation: 1 put, 2 change number, 3 remove | 1 |
| Ed25519 public key of the Host, the same as its EndpointId | 32 |
| Time in milliseconds since 1970 (UTC) | 8 |
| Length of the relay address | 2 |
| Relay address in UTF-8 | 0 to 255 |
| Ed25519 signature over everything before it | 64 |

- For put and change, the relay is an `https` URL without user, query or fragment. It must be spelled as the [URL standard](https://url.spec.whatwg.org/) writes it, for example `https://relay.example.org/` with the final slash. For remove, it must be empty.
- In JSON, a record is base64url without padding. Unused bits at the end must be zero.

## Requests

| Request | Answer |
| --- | --- |
| `PUT /v1/host` with `{ "record": "…" }` | `{ "number": "482913053" }`, or `{}` for remove |
| `GET /v1/numbers/482913053` | `{ "record": "…" }` |
| `GET /v1/keys/<64 lowercase hex digits>` | `{ "record": "…" }`, without the number |

`PUT` accepts an additional `"number"`: the number that the Host has saved. It only matters for a put when the directory has no number for the key, for example after data loss. If that number is free, the Host gets it back. Otherwise it gets a new one, so always save the number from the answer.

**Check a record from an answer** before using it: the signature, operation 1 or 2, a valid relay, and for a lookup by key that it contains the requested key. A record found by number only proves that it belongs to *some* key. The code exchange proves the right one.

Errors are `{ "error": "…" }`:

| `error` | HTTP | Meaning |
| --- | --- | --- |
| `bad_request` | 400 | Wrong format, check digit, signature or method. Do not repeat it |
| `clock` | 400 | The time in the record is more than 10 minutes off. Contains `time` |
| `not_found` | 404 | Unknown, expired, changed and removed numbers look the same |
| `conflict` | 409 | The time in the record is not later than in the last one. Contains `time` |
| `limited` | 429 | Too many requests. The header `Retry-After` says how many seconds to wait. Allowed pages can read it |
| `unavailable` | 503 | Read-only mode or an internal error |

- `time` is a suggestion for the next record, in milliseconds: the time of the server, or one millisecond after the last record if that is later. For an ordinary put that receives `clock` or `conflict`, **wait one second, then sign once more with the suggested time.** The wait matters if the last record was almost 10 minutes ahead of the server. The suggested time can then be just outside the 10 minutes, and an immediate request would get `clock`. Later records add the time that has passed since.
- **Send at most one change per click.** Never automatically sign and resend a change, even after `clock` or `conflict`. Report a rejection and ask the user to click again after any required wait.
- **If the answer to a change is lost, send a put.** It returns the current number. Repeating the change would replace the number again. A put is refused with `limited` for one minute after any accepted put or change of the key, so this put normally gets a 429 first. Wait for `Retry-After`, sign a new record and send the put again. The same applies if the answer to the first registration is lost.
- The number is never part of an error. Records are public, so whoever repeats the record of a Host must not learn its number.

### Answers that do not come from the directory

Cloudflare answers some requests itself, before they reach the directory: when an address sends too many requests in a short time (429, error 1015), when the free daily limit is used up (error 1027), or when something is wrong. Their format is not fixed. [Cloudflare documents](https://developers.cloudflare.com/fundamentals/reference/error-responses/) HTML, Markdown and **also JSON**, depending on the `Accept` header and the settings of the zone. **Therefore decide by the content, not by the status or the content type:**

- An answer comes from the directory only if its body is a JSON object in the format above: `record`, `number` or `{}` with 200, or an `error` from the table with the status next to it.
- **Only a 429 with `"error": "limited"` is a limit of the directory.** Treat every other 429 as `unavailable`.
- Treat everything else that is not in this format as `unavailable` too, and never as `not_found`. The JSON of Cloudflare has fields such as `error_code` and `status`, but no `error`.

| | Limit of the directory | Any other 429 |
| --- | --- | --- |
| Reason | A limit in the table below | Normally more than about 20 requests in 10 seconds from one address |
| App or Host | Wait for `Retry-After` | Treat as `unavailable`: wait for `Retry-After` if there is one, otherwise 15 seconds, and double the wait with each further failure |
| Web page | Can read status, body and `Retry-After` | Can read nothing if the CORS header is missing. `fetch` then fails with a `TypeError`, as without a network. Wait 15 seconds and double as well |

A page often cannot tell such a 429 from a missing connection. It should say that the directory cannot be reached, not that the number is wrong.

Seen on `id.deskpane.app` on 2026-12-28, with `Accept: application/json` and an allowed `Origin`: a 429 with `text/plain`, the body `error code: 1015`, `Retry-After: 7` and no CORS header. This is an example, not a promise. Cloudflare can change it at any time.

## Lifetime and limits

| | |
| --- | --- |
| Not found any more | Exactly 180 days after the last accepted report, by the clock of the server |
| Number kept for the same key | Until exactly 365 days after the last accepted report. Then it is free |
| Changed or removed numbers | Blocked for 365 days and then until the next 00:00 UTC, so between 365 and 366 days |
| Reports for one key | One put a minute, counted from the last accepted put or change. Three changes a day, without a wait between them. Registering again on the same UTC day as a remove counts as a change |
| Per IPv4 address or IPv6 /64 | 30 lookups a minute and 10 assigned numbers a day |
| All together | 2,000 newly registered Hosts a day |

Days start at 00:00 UTC.
