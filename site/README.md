# Layerpack docs

Source of [layerpack.olimpia.dev](https://layerpack.olimpia.dev), built with [Blume](https://useblume.dev). Content is in `docs/` (MDX, ordered by `docs/meta.ts`); `blume.config.ts`, `theme.css` and `components/Logo.astro` hold the configuration, the Olimpia palette and the header with the Experimental badge.

```bash
bun install
bun run dev        # http://localhost:4321
bun run build      # static site in dist/
bun run validate   # broken links
```

## Deploy

A static-assets Cloudflare Worker named `layerpack-docs` serves `dist/` on the custom domain `layerpack.olimpia.dev` (`cloudflare.config.ts`, `wrangler.config.ts`). With the `cf` CLI (it needs Node.js on the `PATH`) logged in to the Olimpia account:

```bash
bun run deploy     # blume build && cf deploy
```
