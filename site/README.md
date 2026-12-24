# Layerpack docs

Source of [layerpack.olimpia.dev](https://layerpack.olimpia.dev), built with [Blume](https://useblume.dev). Content is in `docs/` (MDX, ordered by `docs/meta.ts`); `blume.config.ts`, `theme.css` and `components/Logo.astro` hold the configuration, Olimpia's palette and the logo. The site looks like docs.olimpia.dev: `components/Header.astro` and `components/Footer.astro` are the header and the footer of olimpia.dev, with Olimpia's menu and logo (their texts and links are in `components/site.ts`, copied from the docs of Olimpia), the home page has the same silk and index, and `code-theme.ts` has the colours of the code blocks. `components/Bars.astro` draws a Markdown table as bars (`<Bars>` in MDX).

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
