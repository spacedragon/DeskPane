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
- **Zone TLS and clean HTML delivery**: `always_use_https: on`, `min_tls_version: 1.2`, `automatic_https_rewrites: off`, `email_obfuscation: off`, and Cloudflare Web Analytics (RUM) disabled on `deskpane.app` so Cloudflare serves `index.html` byte-for-byte without injecting third-party scripts that would violate DeskPane's CSP.

## Automated CI/CD

[`.github/workflows/deploy-web.yml`](../.github/workflows/deploy-web.yml) runs with minimal permissions (`permissions: {}` at workflow scope, `contents: read` on jobs) and never uses `pull_request_target`:

1. **Pull requests** touching web client, shared protocol/i18n crates, brand assets, or deployment files run the `build-and-verify` job only: Rust clippy, Rust tests, JS unit tests, production packaging, Chrome browser tests, deployment script self-tests, staging validation, and `npx cf workers versions create ../../dist/deskpane-web-site --dry-run`. Pull requests never receive deployment credentials.
2. **Pushes to `main`** (including future merges such as WebRTC updates) run `build-and-verify` on that exact commit SHA first. Only after `build-and-verify` succeeds (`needs: [build-and-verify]`) does the `deploy` job run inside the `deskpane-web-production` GitHub Environment (restricted to `main`), uploading the exact artifact built by `build-and-verify` (`cf workers versions create`), shifting 100% traffic to it (`cf workers deployments create`) without touching zone/domain bindings, archiving the `(version_id, commit_sha, SHA256SUMS)` rollback record (`deskpane-web-release-<sha>`, 90-day retention), and verifying the live site with `scripts/verify-web-deploy.sh --expected-version ... --wait-seconds 60`.
   - Note on workflow boundaries: `deploy-web.yml` is independent of `.github/workflows/ci.yml`. Before deploying a commit on `main`, `deploy-web.yml` guarantees that the browser client's own Rust, JS unit, packaging, Playwright Chrome, staging, and dry-run checks passed for that exact `github.sha`, while desktop/Host jobs in `ci.yml` run separately and do not block or trigger `deploy-web.yml`.
3. **Manual runs** (`workflow_dispatch`) can trigger a dry run on any branch (in a separate `dry-run` concurrency group so it can never replace a queued `main` production deployment) or a production deploy from `main`.

### One-time GitHub Environment credential setup

Cloudflare does not currently support native GitHub Actions OIDC / Workload Identity Federation for Workers API deployments. The tightest official credential supported by Cloudflare is a **single-Worker-scoped Account API token** stored strictly inside the `main`-only **`deskpane-web-production`** GitHub Environment (**Settings -> Environments -> deskpane-web-production**), never as a repository-wide secret:

- `CLOUDFLARE_ACCOUNT_ID`: the Cloudflare Account ID that owns `deskpane.app` (already set in the environment).
- `CLOUDFLARE_API_TOKEN`: a dedicated **Account-owned API token** with **only one single-resource permission**:
  - **Worker `deskpane-web` (single-Worker resource scope)**: **Workers `Editor`**

Because CI deploys via `cf workers versions create` + `cf workers deployments create` after the `deskpane.app` Custom Domain is already attached, the CI token needs **no zone permissions, no `Workers Routes: Write`, no DNS permissions, no `Workers Admin` (cannot create or delete Workers), and no access to any other Worker or Cloudflare product**.

Never export or reuse a personal `cf auth login` OAuth credential in CI, and never grant account-wide Admin, zone/DNS, or billing permissions to the deployment token.

## Manual build, deploy, and verification

From the repository root, with `cf` authenticated locally (`cf auth whoami`) or `CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ACCOUNT_ID` exported:

```bash
scripts/package-web.sh
scripts/stage-web-cloudflare.sh
(cd deploy/cloudflare && npm ci && npx cf workers versions create ../../dist/deskpane-web-site --dry-run)
```

For routine versioned deploys (requiring only single-Worker `Editor` permission):

```bash
(cd deploy/cloudflare && npx cf workers versions create ../../dist/deskpane-web-site)
(cd deploy/cloudflare && npx cf workers deployments create \
  --worker deskpane-web \
  --strategy percentage \
  --versions '[{"version_id":"<NEW_VERSION_ID>","percentage":100}]')
scripts/verify-web-deploy.sh https://deskpane.app dist/deskpane-web-site/SHA256SUMS
```

Only initial bootstrap or changes to `domains` / triggers in `cloudflare.config.ts` require `npx cf deploy ../../dist/deskpane-web-site` (which also requires zone `Workers Routes: Write`).

`scripts/verify-web-deploy.sh` requires an independent local `SHA256SUMS` manifest (never trusting the live site's own `/SHA256SUMS` as ground truth) and verifies HTTP-to-HTTPS redirection, security headers, `Cache-Control` rules on root/manifest/checksums and versioned assets, `application/wasm` MIME type, exact root `/` bytes and SHA-256 checksums for every published file, active Cloudflare deployment version ID (when `--expected-version` is given), and `404` responses for excluded paths.

Run `scripts/test-web-deploy-scripts.sh` to execute the reproducible positive and counterexample self-tests for staging, verification, rollback mismatch detection, and workflow concurrency isolation.

## Rollback

Cloudflare keeps previous Worker versions, so rollback does not require rebuilding:

1. List deployed versions and identify the previous known-good `version_id` and its Git commit SHA (recorded in the version's tag/message):

   ```bash
   (cd deploy/cloudflare && npx cf workers versions list --worker deskpane-web)
   (cd deploy/cloudflare && npx cf workers deployments list --worker deskpane-web)
   ```

2. Obtain the independent `(version_id, SHA256SUMS)` rollback baseline for the target release (never verify a rollback against the live site's own `/SHA256SUMS`, and never pass the raw offline ZIP's `SHA256SUMS` which includes excluded files such as `serve.py`):
   - **For releases deployed by `.github/workflows/deploy-web.yml`**: download the archived `deskpane-web-release-<COMMIT_SHA>` artifact from that commit's `Deploy Browser Client` workflow run (`SHA256SUMS`, `version_id.txt`, `commit_sha.txt`, and `run_url.txt`, archived immediately after promotion and retained 90 days; note that archiving does not mark verification passed — `Verify live deployment` still fails the job on any mismatch).
   - **Retained committed release baselines** (public SHA-256 digests only, no secrets or account IDs):
     - **Initial pre-CI baseline (`19daba9`)**:
       - Worker version ID: `d8b9d8bc-5a01-412e-8c12-5f48b68f2c78`
       - Manifest: [`deploy/cloudflare/initial-baseline-19daba9.SHA256SUMS`](../deploy/cloudflare/initial-baseline-19daba9.SHA256SUMS)
     - **First automated `main` release (`0f0ae9b126405218e6fcc8954181326381f5fcfb`)**:
       - Worker version ID: `526cc717-429d-4500-95c5-4e7020c8828a`
       - Source run: <https://github.com/spacedragon/DeskPane/actions/runs/52243499404> (preserved from `deskpane-web-site` artifact because post-deploy verification failed on a 2.8s edge propagation race before the archive step ran)
       - Manifest: [`deploy/cloudflare/release-baseline-0f0ae9b.SHA256SUMS`](../deploy/cloudflare/release-baseline-0f0ae9b.SHA256SUMS)
   - **Why retained manifests are required for instant version rollback**: `deskpane_web.wasm` compiles C objects from `ring` with the host `clang`/`llvm` toolchain, so rebuilding an older commit on a different OS, compiler version, or build path can produce different `.wasm` bytes and a different `assets-<hash>` directory name than an already-uploaded Worker version. To verify an instant traffic switch to an existing `<PREVIOUS_VERSION_ID>`, always use the retained manifest captured when that version was uploaded.

3. Shift 100% of traffic back to that target version immediately:

   ```bash
   (cd deploy/cloudflare && npx cf workers deployments create \
     --worker deskpane-web \
     --strategy percentage \
     --versions '[{"version_id":"<PREVIOUS_VERSION_ID>","percentage":100}]')
   ```

4. Confirm the rolled-back deployment routes 100% to `<PREVIOUS_VERSION_ID>` and serves exact bytes matching the independent target manifest:

   ```bash
   scripts/verify-web-deploy.sh \
     https://deskpane.app \
     /path/to/target-release/SHA256SUMS \
     --expected-version "<PREVIOUS_VERSION_ID>"
   ```

   For example, to recover and verify the initial pre-CI `19daba9` baseline:

   ```bash
   (cd deploy/cloudflare && npx cf workers deployments create \
     --worker deskpane-web \
     --strategy percentage \
     --versions '[{"version_id":"d8b9d8bc-5a01-412e-8c12-5f48b68f2c78","percentage":100}]')
   scripts/verify-web-deploy.sh \
     https://deskpane.app \
     deploy/cloudflare/initial-baseline-19daba9.SHA256SUMS \
     --expected-version d8b9d8bc-5a01-412e-8c12-5f48b68f2c78
   ```

5. **Forward recovery without a retained artifact (e.g. older than 90 days)**: check out the target `<COMMIT_SHA>` in a detached worktree, rebuild with its pinned toolchain (`scripts/package-web.sh`), stage with the current `scripts/stage-web-cloudflare.sh`, upload and promote that fresh version (`cf workers versions create` + `cf workers deployments create`), and verify with `scripts/verify-web-deploy.sh` against the newly staged `SHA256SUMS` and newly uploaded `version_id`.

6. To keep Git and Cloudflare in sync, revert the offending commit on `main` (which triggers a clean forward deployment and archives a new rollback record through CI).

5. To keep Git and Cloudflare in sync, revert the offending commit on `main` (which triggers a clean forward deployment through CI).
