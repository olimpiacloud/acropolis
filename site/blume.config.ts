import { defineConfig } from "blume";

const moved = [
  ["/faq", "/introduction"],
  ["/agents/connect", "/agents"],
  ["/agents/tools", "/agents"],
  ["/agents/workflows", "/agents"],
  ["/agents/prompts", "/agents#prompts"],
  ["/agents/security", "/security"],
];

export default defineConfig({
  title: "Layerpack",
  description: "Turns an app's source code into a container image, with no Dockerfile and no daemon.",
  logo: { image: "/logo.svg", text: "Layerpack", href: "/" },
  i18n: {
    defaultLocale: "en",
    locales: [
      { code: "en", label: "English" },
      { code: "es", label: "Español" },
    ],
    routeByBrowserLanguage: true,
  },
  theme: {
    accent: { light: "#1457e0", dark: "#6ea8ff" },
    background: { light: "#ffffff", dark: "#0a1226" },
    radius: "md",
    mode: "system",
    fonts: {
      display: { name: "Hanken Grotesk", weights: ["100..900"] },
      body: { name: "Hanken Grotesk", weights: ["100..900"] },
      mono: "geist-mono",
    },
  },
  github: { owner: "olimpiacloud", repo: "layerpack" },
  navigation: {
    cta: { href: "https://github.com/olimpiacloud/layerpack", label: "GitHub" },
    repo: false,
  },
  ai: { openInChat: false },
  feedback: false,
  markdown: { code: { theme: { light: "github-light", dark: "vesper" } } },
  footer: {
    links: [
      { label: "Olimpia", href: "https://olimpia.dev" },
      { label: "GitHub", href: "https://github.com/olimpiacloud/layerpack" },
      { label: "hola@olimpia.dev", href: "mailto:hola@olimpia.dev" },
    ],
  },
  seo: {
    og: { logo: "/logo.svg", palette: { background: "#ffffff", foreground: "#071638", accent: "#1457e0" } },
  },
  lastModified: "git",
  deployment: { site: "https://layerpack.olimpia.dev" },
  redirects: moved.flatMap(([from, to]) => [
    { from, to },
    { from: `/es${from}`, to: `/es${to}` },
  ]),
  agents: {
    llmsTxt: {
      details:
        "Layerpack turns an app's source code into an OCI image with no Dockerfile and no daemon. It is a single Rust binary for Linux x86_64 and arm64, made by Olimpia (https://olimpia.dev). `layerpack plan ./app --json` prints what it would do (no root). `layerpack build ./app -t registry/app:tag` pushes to a registry and `--oci image.tar` writes a tar for `docker load` (root). `--events json` gives one JSON event per line. Exit codes: 1 the app's build failed, 75 infrastructure (retry once), 78 the app cannot be built as configured, 70 a Layerpack bug.",
    },
  },
});
