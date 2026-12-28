# Hosting the browser client on Cloudflare

The official DeskPane browser client is published as an assets-only Cloudflare Worker on `https://deskpane.app/` using the Cloudflare CLI (`cf`).

No server-side Worker entrypoint, Host API, database, or secret configuration is deployed. Every request is served directly from Cloudflare static assets.

## What is deployed

`scripts/package-web.sh` builds the official production bundle in `dist/DeskPane-Web`. `scripts/stage-web-cloudflare.sh` then prepares `dist/deskpane-web-site` with only public web assets:

- `index.html` (with its built-in Content Security Policy and content-hashed asset paths)
- `manifest.webmanifest`
- `assets-<hash>/` (JavaScript modules, CSS, SVG/PNG icons, and the compiled WebAssembly module)
- `LICENSE`, `THIRD-PARTY-NOTICES.txt`, and `NOTICE` (when present)
- `SHA256SUMS` (SHA-256 digests of the published public files)
- `_headers` (consumed by Cloudflare to attach HTTP response headers; not served publicly)

Local-only and test files from the offline ZIP — `serve.py`, `README.txt`, `test-pattern.html`, and `test-pattern.js` — are excluded, along with any logs, keys, or environment files. Unknown paths return HTTP `404` (`notFoundHandling: "none"`).

## Domain, HTTPS, and headers

Configuration lives in [`deploy/cloudflare/cloudflare.config.ts`](../deploy/cloudflare/cloudflare.config.ts) and [`deploy/cloudflare/_headers`](../deploy/cloudflare/_headers):

- **Worker name**: `deskpane-web` (assets-only, no entrypoint)
- **Custom domain**: `deskpane.app` (managed DNS and HTTPS certificate via Cloudflare Workers Custom Domains)
- **Default subdomains disabled**: `workersDev: false` and `previewUrls: false`
- **Caching**:
  - Unversioned entry files (`/`, `/index.html`, `/manifest.webmanifest`, `/SHA256SUMS`) use `Cache-Control: no-cache`, so browsers revalidate on each load and immediately pick up new deployments.
  - Content-hashed assets (`/assets-<hash>/*`) use `Cache-Control: public, max-age=31536000, immutable`.
- **Security headers**:
  - `X-Content-Type-Options: nosniff`
  - `X-Frame-Options: DENY`
  - `Content-Security-Policy: frame-ancestors 'none'` (complements the `<meta>` CSP in `index.html` without overriding its `connect-src` relay list)
  - `Referrer-Policy: no-referrer`
  - `Permissions-Policy: camera=(), geolocation=(), microphone=()`
- **Zone TLS and clean HTML delivery**: `always_use_https: on`, `min_tls_version: 1.2`, `email_obfuscation: off`, and Cloudflare Web Analytics (RUM) disabled on `deskpane.app` so Cloudflare serves `index.html` byte-for-byte without injecting third-party scripts that would violate DeskPane's CSP.

## Automated CI/CD

[`.github/workflows/deploy-web.yml`](../.github/workflows/deploy-web.yml) runs with minimal permissions (`permissions: {}` at workflow scope, `contents: read` on jobs) and never uses `pull_request_target`:

1. **Pull requests** touching web client, shared protocol/i18n crates, brand assets, or deployment files run the `build-and-verify` job only: Rust clippy, Rust tests, JS unit tests, production packaging, Chrome browser tests, staging validation, and `npx cf deploy ../../dist/deskpane-web-site --dry-run`. Pull requests never receive deployment credentials.
2. **Pushes to `main`** (including future merges such as WebRTC updates) run the same `build-and-verify` job first. Only after every check passes does the `deploy` job run inside the `deskpane-web-production` GitHub Environment (restricted to `main`), uploading the verified artifact and running `scripts/verify-web-deploy.sh` against `https://deskpane.app/`.
3. **Manual runs** (`workflow_dispatch`) can trigger a dry run on any branch or a production deploy from `main`.

### One-time GitHub Environment credential setup

Configure these two secrets in the **`deskpane-web-production`** GitHub Environment (**Settings -> Environments -> deskpane-web-production**), never as repository-wide secrets:

- `CLOUDFLARE_ACCOUNT_ID`: the Cloudflare Account ID that owns `deskpane.app`.
- `CLOUDFLARE_API_TOKEN`: a dedicated **Account-owned API token** with least-privilege permissions:
  - **Worker `deskpane-web` (single-resource scope)**: **Workers Scripts: Edit** (or **Workers Editor** scoped to `deskpane-web`)
  - **Zone `deskpane.app` (single-zone scope)**: **Workers Routes: Write** (required so `cf deploy` can reconcile the `deskpane.app` custom domain)

Never export or reuse a personal `cf auth login` OAuth credential in CI, and never grant account-wide Admin, DNS, or billing permissions to the deployment token.

## Manual build, deploy, and verification

From the repository root, with `cf` authenticated locally (`cf auth whoami`) or `CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ACCOUNT_ID` exported:

```bash
scripts/package-web.sh
scripts/stage-web-cloudflare.sh
(cd deploy/cloudflare && npm ci && npx cf deploy ../../dist/deskpane-web-site --dry-run)
(cd deploy/cloudflare && npx cf deploy ../../dist/deskpane-web-site)
scripts/verify-web-deploy.sh https://deskpane.app dist/deskpane-web-site/SHA256SUMS
```

`scripts/verify-web-deploy.sh` checks HTTP-to-HTTPS redirection, security headers, `Cache-Control` rules, `application/wasm` MIME type, SHA-256 checksums for every published file, and `404` responses for excluded paths.

## Rollback

Cloudflare keeps previous Worker versions, so rollback does not require rebuilding:

1. List deployed versions and find the previous known-good `version_id`:

   ```bash
   (cd deploy/cloudflare && npx cf workers versions list --worker deskpane-web)
   (cd deploy/cloudflare && npx cf workers deployments list --worker deskpane-web)
   ```

2. Shift 100% of traffic back to that version immediately:

   ```bash
   (cd deploy/cloudflare && npx cf workers deployments create \
     --worker deskpane-web \
     --strategy percentage \
     --versions '[{"version_id":"<PREVIOUS_VERSION_ID>","percentage":100}]')
   ```

3. Confirm the rolled-back site serves cleanly:

   ```bash
   scripts/verify-web-deploy.sh https://deskpane.app
   ```

4. To keep Git and Cloudflare in sync, revert the offending commit on `main` (which triggers a clean forward deployment through CI).
