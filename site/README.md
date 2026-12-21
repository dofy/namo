# namo.phpz.org

Source of the Namo website, built with [VitePress](https://vitepress.dev) and served by Cloudflare Workers Static Assets.

```bash
cd site
npm ci
npm run dev           # convert images, then start the dev server
npm run build         # convert images, then build to docs/.vitepress/dist
npm run check:links   # check internal links, images, and anchors in the build
npm run deploy        # wrangler deploy (needs Cloudflare access to phpz.org)
```

- English pages live in `docs/`, Simplified Chinese in `docs/zh/` with the same file names. Change both together.
- `scripts/images.mjs` converts the PNGs in `../assets/` to WebP in `docs/public/images/` (git-ignored). Edit the PNGs, not the WebP files.
- The version comes from `../Cargo.toml`. Write `%NAMO_VERSION%` in Markdown to insert it.
- `.github/workflows/site.yml` builds every PR that touches the site, and deploys on `main` and on each published release.
