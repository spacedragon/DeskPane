import { bindings, defineConfig, exports } from "cf/config";

export default defineConfig({
  worker: {
    name: "deskpane-directory",
    entrypoint: "src/index.js",
    compatibilityDate: "2026-12-01",
    domains: ["id.deskpane.app"],
    workersDev: false,
    previewUrls: false,
    // Invocation logs would contain addresses and request headers.
    observability: {
      enabled: false,
      logs: { enabled: false, invocationLogs: false },
      traces: { enabled: false },
    },
    env: {
      // "readonly" refuses reports and keeps lookups working.
      MODE: bindings.text("normal"),
      // Web pages that may read answers, separated by spaces.
      ALLOWED_ORIGINS: bindings.text("https://deskpane.app http://127.0.0.1:8788"),
      // Raise this for a while when Hosts have to register again after data loss.
      NEW_NUMBERS_PER_DAY: bindings.text("2000"),
      VERSION: bindings.versionMetadata(),
    },
    // Adding, renaming or deleting a class needs a full `cf deploy` by the owner.
    exports: {
      Directory: exports.durableObject({ storage: "sqlite" }),
    },
  },
});
