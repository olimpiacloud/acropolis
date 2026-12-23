# Layerpack

![Layerpack: source code in, a small image out](docs/assets/layerpack-banner.png)

[![CI](https://github.com/olimpiacloud/layerpack/actions/workflows/ci.yml/badge.svg)](https://github.com/olimpiacloud/layerpack/actions/workflows/ci.yml)
[![Suites](https://github.com/olimpiacloud/layerpack/actions/workflows/suites.yml/badge.svg)](https://github.com/olimpiacloud/layerpack/actions/workflows/suites.yml)
[![Release](https://img.shields.io/github/v/release/olimpiacloud/layerpack)](https://github.com/olimpiacloud/layerpack/releases/latest)
[![License: Apache-2.0 or MIT](https://img.shields.io/badge/license-Apache--2.0%20or%20MIT-blue)](#license)

Layerpack turns the source code of an app into a container image. It recognizes the language and the framework, downloads what the build needs, compiles, and leaves out of the image everything that is not used at runtime. There is no Dockerfile to write and no daemon to run: it is a single Linux program.

```bash
layerpack plan ./my-app                                      # what it would do
layerpack build ./my-app --oci image.tar                     # build to a file
layerpack build ./my-app -t registry.example.com/my-app:v1   # build and push
```

**[Documentation](https://layerpack.olimpia.dev)** · [Install](https://layerpack.olimpia.dev/install) · [Changelog](CHANGELOG.md)

It is made by [Olimpia](https://olimpia.dev), where you can choose it as the builder of an app. It is at `0.x`: pin the version in production.

## What it builds

Node and Bun (npm, pnpm, yarn, bun, workspaces, Next, Nuxt, Astro, SvelteKit, Remix, React Router, TanStack Start, Angular, Vite, Nx, Turborepo), Python, Go, Rust, PHP (Laravel, Symfony), Ruby, Java, .NET, Elixir, Gleam, Deno, C/C++ and static sites. It reads `layerpack.json`, and `railpack.json` if you already have one.

## How we know it works

Our own test apps would only show the mistakes we already thought of, so every change builds and runs the tests that other builders publish: Railpack's examples, Nixpacks' tests, Next.js' deploy tests with Turbopack and webpack, Heroku's and Paketo's samples, and TechEmpower's frameworks. The results, and what fails today and why, are in [Compatibility](https://layerpack.olimpia.dev/compatibility).

## How it compares

Builds on a clean GitHub machine with 2 CPUs, median of three runs, December 2026. Docker uses a multi-stage Dockerfile written for each app. More in [Benchmarks](https://layerpack.olimpia.dev/benchmarks).

**First build**

| app | Docker | Railpack | **Layerpack** |
| --- | --- | --- | --- |
| Express | 7.1 s | 35 s | **1.1 s** |
| Go | 44 s | 57 s | **26 s** |
| Rust | 43 s | 53 s | **22 s** |
| Vite + React | 12.5 s | 32 s | **3.2 s** |
| Vite + MUI | 17.7 s | 34 s | **3.6 s** |
| TanStack Start | 13.3 s | 47 s | **3.8 s** |
| Next 15 | 61 s | 100 s | **37 s** |

**After changing one file**

| app | Docker | Railpack | **Layerpack** |
| --- | --- | --- | --- |
| Express | 0.3 s | 1.3 s | **0.1 s** |
| Go | 26 s | 2.5 s | **0.5 s** |
| Rust | 29 s | 4.9 s | **2.9 s** |
| Vite + React | 4.5 s | 4.9 s | **1.8 s** |
| Vite + MUI | 5.5 s | 5.8 s | **2.1 s** |
| TanStack Start | 2.9 s | 4.5 s | **2.0 s** |
| Next 15 | 41 s | 39 s | **14.9 s** |

**Image size**

| app | Docker | Railpack | **Layerpack** |
| --- | --- | --- | --- |
| Express | 82 MB | 166 MB | **55 MB** |
| Go | 4.3 MB | 41 MB | **4.2 MB** |
| Rust | 10.0 MB | 38 MB | **11.4 MB** |
| Vite + React | 29 MB | 56 MB | **25 MB** |
| Vite + MUI | 29 MB | 56 MB | **25 MB** |
| TanStack Start | 80 MB | 204 MB | **54 MB** |
| Next 15 | 106 MB | 317 MB | **70 MB** |

Why it is built this way, with each measurement and what was discarded, is in [`docs/decisions.md`](docs/decisions.md).

## Security

What Layerpack downloads is checked against a checksum, a lockfile hash or a digest. When Layerpack runs as root, build steps run isolated, without access to registry credentials; without root they are not isolated. It is not a virtual machine: to build code from different owners, use a separate container or machine for each build. [Security](https://layerpack.olimpia.dev/security) explains the limits, and [`SECURITY.md`](SECURITY.md) how to report a problem in private.

## Contributing

[`CONTRIBUTING.md`](CONTRIBUTING.md) explains how to build, test and send a change.

## License

[Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option. Contributions are published under both.
