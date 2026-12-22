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

First build of each app with 2 CPUs, median of two runs, October 2026. Docker uses a multi-stage Dockerfile written for each app.

| app | cold time (Docker / Railpack / **Layerpack**) | image (Docker / Railpack / **Layerpack**) | peak RAM (Docker / Railpack / **Layerpack**) |
|---|---|---|---|
| Express | 16.1 s / 53.7 s / **6.6 s** | 81.2 / 147.5 / **54.6 MB** | 562 / 2955 / **83 MB** |
| Go | 77.9 s / 85.3 s / **41.7 s** | 4.3 / 40.8 / **4.2 MB** | 2221 / 2944 / **1088 MB** |
| Rust | 75.3 s / 112.4 s / **48.2 s** | 10.0 / 38.0 / **11.4 MB** | 2910 / 4523 / **1509 MB** |
| Vite + React | 23.0 s / 55.3 s / **5.2 s** | 26.4 / 54.7 / **25.0 MB** | 933 / 2863 / **594 MB** |
| Vite + MUI | 48.3 s / 77.8 s / **8.4 s** | 26.5 / 54.7 / **25.0 MB** | 1329 / 3262 / **898 MB** |
| TanStack Start | 26.8 s / 78.1 s / **8.1 s** | 80.1 / 203.0 / **53.6 MB** | 1242 / 3575 / **960 MB** |
| Next 15 | 118.1 s / 170.5 s / **47.5 s** | 105.4 / 345.6 / **69.8 MB** | 3075 / 4560 / **1936 MB** |

The conditions, the rebuilds and a real monorepo are in [Benchmarks](https://layerpack.olimpia.dev/benchmarks). Why it is built this way, with each measurement and what was discarded, is in [`docs/decisions.md`](docs/decisions.md).

## Security

What Layerpack downloads is checked against a checksum, a lockfile hash or a digest. Build steps run isolated, without access to credentials. It is not a virtual machine: to build code from different owners, use a separate container or machine for each build. [Security](https://layerpack.olimpia.dev/security) explains the limits, and [`SECURITY.md`](SECURITY.md) how to report a problem in private.

## Contributing

[`CONTRIBUTING.md`](CONTRIBUTING.md) explains how to build, test and send a change.

## License

[Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option. Contributions are published under both.
