import { defineComponents } from "blume";

export default defineComponents({
  mdx: {
    Bars: "./components/Bars.astro",
  },
  layout: {
    Logo: "./components/Logo.astro",
    Header: "./components/Header.astro",
    Footer: "./components/Footer.astro",
  },
});
