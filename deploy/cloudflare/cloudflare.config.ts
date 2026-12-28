import { defineConfig } from "cf/config";

export default defineConfig({
  worker: {
    name: "deskpane-web",
    compatibilityDate: "2026-12-01",
    domains: ["deskpane.app"],
    workersDev: false,
    previewUrls: false,
    assets: {
      htmlHandling: "auto-trailing-slash",
      notFoundHandling: "none",
    },
  },
});
