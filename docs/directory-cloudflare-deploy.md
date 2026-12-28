# Running the directory on Cloudflare

The directory finds a Host by its short number. [directory.md](../protocol/directory.md) describes the protocol. It is a Worker named `deskpane-directory` on `https://id.deskpane.app` with one SQLite Durable Object that holds all numbers. It is separate from `deskpane-web`, so a mistake here does not affect the page, and the page keeps its simple rollback.

Labels: **[docs]** was read in the official documentation on 2026-12-28, **[measured]** was measured locally, **[live]** was seen on the real service after the first deployment, **[not verified]** is still open.

## Source and tests

| | |
| --- | --- |
| `deploy/directory/src/index.js` | Worker: format, check digit, signature, CORS |
| `deploy/directory/src/directory.js` | Durable Object: numbers, replay protection, expiry, limits, daily cleanup |
| `deploy/directory/cloudflare.config.ts` | Name, domain, settings, logs off |
| `deploy/directory/scripts/smoke.mjs` | Checks a running directory from outside |

```bash
cd deploy/directory
npm ci --ignore-scripts
npm test                 # workerd on this computer, no account needed
npm run measure          # CPU time for each kind of request
npm run vectors          # writes protocol/test-vectors/directory-v1.json again
npx cf workers versions create --dry-run
```

Settings in `cloudflare.config.ts`:

| Variable | Meaning |
| --- | --- |
| `MODE` | `normal`, or `readonly` to refuse reports while lookups keep working |
| `ALLOWED_ORIGINS` | Pages that may read answers |
| `NEW_NUMBERS_PER_DAY` | Newly registered Hosts a day, all together |

## First deployment

Done for `id.deskpane.app`. The steps stay here for an instance of your own.

Needs an account login with the right to create Workers and to change `deskpane.app`. Run it from a clean checkout of `main`, from your own computer. Use a login, not the token for CI.

1. **Check the account.** `cf auth whoami` must show the account that owns `deskpane.app`. `id.deskpane.app` must not have a DNS record yet.

   ```bash
   cd deploy/directory
   npm ci --ignore-scripts
   npm test
   npx cf auth whoami
   npx cf deploy --dry-run
   ```

2. **Deploy.** This creates the Worker, the Durable Object class, the DNS record and the certificate.

   ```bash
   npx cf deploy
   ```

   Note the version ID. No rollback can go back before this version, because it creates the class **[docs]**.

3. **Check it.** The certificate can take some minutes. Until certificate and route work everywhere, the first requests can get HTTP 500 with an HTML page. This was over after a few seconds **[live]**, and `--wait-seconds` rides it out. The object is created near the place of the first request that reaches it and stays in that region **[docs]**. Make this request from where most users are.

   ```bash
   node scripts/smoke.mjs https://id.deskpane.app --expected-version <VERSION_ID> --wait-seconds 300
   node scripts/smoke.mjs https://id.deskpane.app --write
   ```

   The second command registers a key that exists only for this run, finds it and removes it.

4. **Add the rate limit.** In the dashboard, open `deskpane.app`, then **Security → Security rules → Create rule → Rate limiting rules**. The free plan has one rule for the whole zone, so first check that it is not in use.

   | Field | Value |
   | --- | --- |
   | If | URI Path starts with `/v1/` |
   | Counting | IP |
   | Requests | 20 in 10 seconds |
   | Then | Block for 10 seconds |

   **On the free plan a rule can match the path, but not the hostname [docs].** So this rule also covers `deskpane.app/v1/`, which does not exist. Check it with two bursts, because the rule reacts with a delay: some requests, mostly in the second burst, must get HTTP 429.

   ```bash
   for burst in 60 20; do
     for i in $(seq $burst); do
       curl -s -o /dev/null -H 'Origin: https://deskpane.app' -H 'Accept: application/json' \
         -w '%{http_code} | %{content_type} | CORS: %header{access-control-allow-origin} | Retry-After: %header{retry-after}\n' \
         https://id.deskpane.app/v1/numbers/1 &
     done | sort | uniq -c
   done
   ```

   This needs curl 7.84 or later. The number `1` is wrong on purpose. The Worker refuses it with 400 before any limit of its own, so every 429 here comes from the rule. The two kinds of lines look like this:

   ```text
   400 | application/json | CORS: https://deskpane.app | Retry-After:
   429 | text/plain | CORS: | Retry-After: 7
   ```

   The second line is what was seen on 2026-12-28 **[live]**, not a promise: the format of Cloudflare's own errors can change, and can also be [JSON](https://developers.cloudflare.com/fundamentals/reference/error-responses/) **[docs]**. If it does, compare it with [the protocol](../protocol/directory.md#answers-that-do-not-come-from-the-directory).

   **[live]** Of 60 requests at the same time, about 4 got 429. Of 20 requests right after them, 10 did. About 13 seconds later, requests were answered again. So the rule slows down a flood, but lets a large part of a short burst through.

5. **Read the numbers that could only be estimated**, see [below](#what-was-checked). After a day, look at **Workers & Pages → deskpane-directory → Metrics**: the 99th percentile of the CPU time must stay under 10 ms, and no invocation may end with `exceededCpu`.

6. **Check that logs are off** under **deskpane-directory → Settings → Observability**. Do not leave a live log (`tail`) open: it shows addresses and request headers.

## Automatic deployment

[`deploy-directory.yml`](../.github/workflows/deploy-directory.yml) runs the tests for pull requests and `main`, without credentials. Its `deploy` job is skipped until the repository variable `DIRECTORY_DEPLOY_ENABLED` is `true`. A skipped job does not start, creates no environment and leaves `main` green.

After the first deployment, in this order:

1. Create the GitHub environment `deskpane-directory-production`. Allow only the branch `main`, and add yourself as required reviewer if each deployment should wait for you.
2. In Cloudflare, create an **account-owned** API token with the role Workers **Editor**, limited to the Worker `deskpane-directory`. Editor may upload and deploy versions of an existing Worker, but cannot create or delete one. No zone permission is needed while the domain stays the same. A Worker can only be selected once it exists **[docs]**.
3. Save `CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ACCOUNT_ID` as secrets **of this environment**, not of the repository. Do not reuse the token of the page.
4. Set the repository variable `DIRECTORY_DEPLOY_ENABLED` to `true`.
5. Start the workflow by hand on `main` with **deploy** selected, and look at the result.

From then on, a push to `main` that changes the directory deploys it. The job uploads a version, sends all traffic to it, stores the version ID as artifact for 90 days, and then runs the reading checks for up to 60 seconds, because a new version does not reach every location at once. A failed check fails the job but does not roll back. If the secrets are missing, a push only shows a warning, and a deployment started by hand fails.

To stop automatic deployment, delete the variable.

**Changes to the class** (`exports` in `cloudflare.config.ts`) or to the domain are always made by hand with `npx cf deploy`. An uploaded version cannot contain them **[docs]**.

An active object may keep running the old code for up to 5 minutes after a deployment **[docs]**. The check sees the version of the Worker, not of the object.

## Rollback

```bash
cd deploy/directory
npx cf workers versions list --worker deskpane-directory
npx cf workers deployments create \
  --worker deskpane-directory \
  --strategy percentage \
  --versions '[{"version_id":"<PREVIOUS_VERSION_ID>","percentage":100}]'
node scripts/smoke.mjs https://id.deskpane.app --expected-version <PREVIOUS_VERSION_ID> --wait-seconds 60
```

Then revert the commit on `main`, otherwise the next deployment brings the mistake back. A rollback changes the code, not the data. For that reason a new version may add tables, and columns that may be null or have a default, but never rename or remove them.

**Stop reports without stopping lookups:** set `MODE` to `readonly` in `cloudflare.config.ts` and deploy. The daily cleanup pauses as well, so the data stays as it is. `smoke.mjs` then prints `mode: read-only`.

## Data

The object holds the signed record, number, time of the last report and count of changes for each key. There are no names, addresses, codes or device lists. Addresses are only counted in memory, as an HMAC with a random key that is lost at each restart.

```bash
npx cf durable-objects export --worker deskpane-directory --class Directory --name all --output directory.sqlite
```

This also reads an earlier state from the past 30 days with `--timestamp`, but there is no command to load one **[docs]**. Delete the file after use.

**If the data is lost**, nothing has to be restored. Hosts report again within about a week, or when the user creates a code, and ask for the number they have saved. Raise `NEW_NUMBERS_PER_DAY` for that time. With 2,000 a day, 50,000 Hosts would need 25 days. Blocked numbers are lost too and could be assigned again.

Never delete the Worker or the class to solve a problem. That deletes all numbers for good **[docs]**.

## Monitoring

The free limits start again at 00:00 UTC and count for the whole account:

| Limit per day | Free | Where |
| --- | --- | --- |
| Worker requests | 100,000 | Metrics of the Worker. Above it, Cloudflare answers with error 1027 |
| Requests to Durable Objects | 100,000 | Metrics of the Durable Object |
| Rows written | 100,000 | Same place. **Above it the object cannot start, so lookups fail too [docs]** |
| Rows read | 5 million | Same place |

- Look at the metrics once a week, and act at 50,000 requests a day. The documentation describes usage notifications only for paid accounts, so there is no alert to switch on here.
- For availability, let any uptime service request `https://id.deskpane.app/v1/numbers/1` every few minutes and expect HTTP 400 with `bad_request`. This does not reach the object. Every 5 minutes is 288 requests a day.

If the directory is down, saved devices, discovery and manual IP keep working. Only connecting by number and link does not.

## What was checked

| Assumption of the design | Result |
| --- | --- |
| A request needs less than 10 ms of CPU | **[measured]** At most about 1.0 ms on an Apple computer and 1.3 ms on a GitHub runner, for a whole request in local workerd with HTTP and the object. **[not verified]** on Cloudflare |
| The rate limit stops requests before they count | **[docs]** "Requests blocked by WAF or other security features do not count" as [invocations](https://developers.cloudflare.com/workers/observability/metrics-and-analytics/). That the daily free limit counts the same way follows from this, but is **[not verified]**. The limit reacts with a delay of up to a few seconds and counts for each data center, so it reduces a flood and does not end it. **[live]** The rule blocks with 429, with the delay described in [step 4](#first-deployment) |
| The rule can match the hostname | **[docs]** Wrong for the free plan, which only offers the [path](https://developers.cloudflare.com/waf/rate-limiting-rules/) |
| About 2 rows written for a report | **[measured]** with the counter that the [documentation](https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/) names for billing: 1 for a repeated report, 3 for a new number, 3 for a change, 3 for a remove, 0 for lookups. The daily cleanup writes one row for the next alarm **[docs]** and one or two for each row it deletes. The bill itself is **[not verified]** |
| A token can be limited to one Worker | **[docs]** [Yes](https://developers.cloudflare.com/workers/authorization/workers/), with the role Editor for an account-owned token. **[not verified]** with this Worker |
| A version can be uploaded although the Worker has a Durable Object | **[docs]** Yes, as long as the class does not change. One [page](https://developers.cloudflare.com/durable-objects/reference/durable-objects-migrations/) says that the upload fails as soon as `exports` has entries. The dry run accepts it. **[not verified]** against the real service. If it fails, deploy by hand with `npx cf deploy` |
