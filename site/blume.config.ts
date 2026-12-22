import { defineConfig } from "blume";
import { family } from "./family";

export default defineConfig({
  ...family("layerpack"),
  title: "Layerpack by Olimpia",
  description:
    "Layerpack by Olimpia: an experimental, daemonless builder that turns an app's source code into an OCI image with no Dockerfile. A single Rust binary.",
  logo: {
    image: "/logo.svg",
    text: "Layerpack",
    href: "/",
  },
  github: {
    owner: "olimpiacloud",
    repo: "layerpack",
  },
  agents: {
    llmsTxt: {
      details:
        "Layerpack is an experimental app-to-OCI-image builder by Olimpia (https://olimpia.dev): a single Rust binary (`layerpack`) for Linux x86_64 and arm64 that detects the language and framework, downloads verified toolchains and dependencies, compiles, and assembles the image with no Dockerfile and no daemon. `layerpack build ./app -t registry/app:tag` pushes to a registry, `--oci image.tar` writes a tar for `docker load`, `layerpack plan ./app` prints the build plan (`--json` for machines, `--events json` for machine-readable progress events). Source: https://github.com/olimpiacloud/layerpack (Apache-2.0 or MIT).",
    },
  },
});
