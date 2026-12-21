# namo.phpz.org

Source of the Namo website, built with [VitePress](https://vitepress.dev) and served by Cloudflare Workers Static Assets.

```bash
cd site
npm ci
npm run dev           # convert images, then start the dev server
npm run build         # convert images, then build to docs/.vitepress/dist
npm run check:links   # check internal links, images, and anchors in the build
npm run deploy        # manual wrangler deploy; pushes to main deploy automatically
```

- English pages live in `docs/`, Simplified Chinese in `docs/zh/` with the same file names. Change both together.
- `scripts/images.mjs` converts the PNGs in `../assets/` to WebP in `docs/public/images/` (git-ignored). Edit the PNGs, not the WebP files.
- The version comes from `../Cargo.toml`. Write `%NAMO_VERSION%` in Markdown to insert it.
- Deploys run in Cloudflare Workers Builds, which is connected to `dofy/namo` on the `namo-site` Worker. Each push to `main` that changes `site/`, `assets/`, or `Cargo.toml` runs `npm ci && npm run build && npm run check:links` in `site/`, then `npx wrangler deploy`. See the Worker's **Settings > Build** in the Cloudflare dashboard.
- `.github/workflows/site.yml` only builds and link-checks. It runs on PRs and on `main`, and it does not deploy.
