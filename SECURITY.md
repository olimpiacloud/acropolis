# Security policy

## How to report a vulnerability

Don't open a public issue. Use GitHub private reporting: **Security** tab → **Report a vulnerability** ([direct link](https://github.com/olimpiacloud/layerpack/security/advisories/new)). The report is not public: only the maintainers and the reporter can see it.

Include, if you can:

- version (`layerpack --version`) and how you run it (container, privileges, `LAYERPACK_*` variables);
- a minimal repo or lockfile that reproduces it, or the steps;
- what an attacker gains (reading or writing outside the app tree, escaping a step's sandbox, poisoning another app's cache, forging a verified download, etc.).

We acknowledge receipt in the advisory thread, coordinate the disclosure date with the reporter, and credit them in the advisory unless they prefer otherwise.

## Supported versions

Layerpack is at 0.x: only the latest published version receives security fixes. There are no backports to earlier versions.

| version | supported |
|---|---|
| latest `0.x` | yes |
| earlier | no |

## Threat model

Layerpack is designed to build third-party repos inside a PaaS (see [Production](https://layerpack.olimpia.dev/production) and decisions D18, D19, D22 and D28 in [`docs/decisions.md`](docs/decisions.md)):

- **Untrusted:** all content of the app repo (code, lockfiles, `railpack.json`/`layerpack.json`, patches, build scripts) and the app variables (`-e`).
- **Trusted:** whoever operates the builder and the environment of the `layerpack` process (operator `LAYERPACK_*` variables, registry credentials).
- **Semi-trusted:** registries, CDNs and mirrors. Everything downloaded is verified by digest or checksum. The exception is the digest a tag stands for: whichever of the registry or its mirror answers decides it.

Within that model we are especially interested in: writes or reads outside the app tree or the app cache while processing lockfiles, layers or config paths; escapes from the build step sandbox to the store, the toolchains or the host; bypassing checksum verification; one app using or poisoning another app's cache; an app's config changing operator settings.

### What a build step sees and writes

A build step is the app's code. As root, and unless `--hermetic off` is passed, Layerpack runs it in its own mount and PID namespaces (and its own network namespace when the step needs no network), under a supervisor that dies with Layerpack, with a reduced capability set and a seccomp filter. Steps of Node, Go, Rust and other relocatable toolchains run on the builder's own filesystem ("host steps"):

- **Read-only:** the whole filesystem of the builder. A step can read what is not hidden: `/etc`, `/usr`, `/root`, `/home` and anything else the builder container holds. Don't keep secrets there, or list them in `LAYERPACK_MASK_PATHS`.
- **Hidden:**
  - the builder's `/tmp` and `/var/tmp`: a step gets a `/tmp` and a `/var/tmp` that belong to its build;
  - `/run` and `/var/run`, where the sockets of Docker and other daemons live. The file `/etc/resolv.conf` points to stays readable. `LAYERPACK_ALLOW_HOST_RUN=1` in the environment of `layerpack` shows them again. A unix socket anywhere else is not hidden: see below;
  - `$DOCKER_CONFIG`, `$HOME/.docker` and `/root/.docker`;
  - every path in `LAYERPACK_MASK_PATHS` (absolute paths separated by `:`, read from the environment of `layerpack` only). A path that does not exist is skipped, and the build says so once in a warning. Prefer directories: a file is covered as it is when the step starts, and a directory hides whatever appears in it later;
  - the Layerpack home (`LAYERPACK_HOME`) and `LAYERPACK_ROOTFS`, except what the step is given below. Layerpack creates the `LAYERPACK_ROOTFS` folder when a build starts, before any step, so it is hidden from the first build on.
- **Given back, read-only:** the toolchains, the work directory of its own build, the app directory, and the Go module cache and vendored crates of its app.
- **Writable:** only the directories of the step: the copy of the source when the step runs in it, the `HOME` of the app's cache, the caches of its toolchain (Go build cache, Cargo home and target, Node compile cache), the `tmp`, `out`, `home` and `gopath` directories of its build, and its `/tmp`. Never the root of the app's cache, the root of the work directory, the store or the toolchains.
- A step whose working directory resolves into a hidden place does not start.

Steps of Python, Ruby, PHP, Java, .NET, Elixir and apt, and the steps a config adds, run inside the root filesystem of an official image, entered with `pivot_root`: they see that image and, read-only under `/opt/layerpack`, the toolchains their step uses. A build step of a provider also sees the copy of the app and its own caches. A step that a config adds sees neither, and gets the files of the app it declares in `inputs` and what the steps it names left; the exception is a step that takes the build as input (`{ "step": "build" }`), which sees the copy of the app and the caches of the app as a build step does. They see nothing else of the builder besides its DNS configuration and a read-only `/sys`.

What the sandbox does not do:

- Without root there is no sandbox. All of the above needs Layerpack to run as root; as another user, a step with network is a plain child process that reads the home, `~/.docker`, the store and Layerpack's own environment, and connects to every socket that user can.
- A unix socket in a directory a step can see answers `connect()`, although the directory is read-only and also when the step has no network: a socket file is not part of the network namespace. Only `/run` and `/var/run` are hidden by default. A daemon that keeps its socket elsewhere (LXD and Incus do, under `/var/snap` and `/var/lib`) needs that directory in `LAYERPACK_MASK_PATHS`.
- A step with network shares the network of the builder: it reaches loopback services, abstract unix sockets and everything the builder can route to. Names that resolve to private addresses are not filtered. The network policy of the builder is the control.
- CPU, memory and disk are not limited per step.
- Hardened steps need `mount_setattr` (Linux 5.12). Without it the build fails instead of running with a weaker view.

### A home shared by several apps

With one `LAYERPACK_HOME` for several apps, a step of one app cannot read or write the cache of another app, the store, the layer cache, the unpacked image layers, the image cache or the work directory of another build. The toolchains are shared read-only.

That holds for builds in one container and for containers that share the home or only its `work` volume. Each build creates its work directory under a random name with an exclusive `mkdir`, never takes one that exists, and holds a lock inside it until it ends. A build that starts and the garbage collector remove a work directory in two cases: its lock file is there and nobody holds it, or it has no lock file (a link, a pipe or a folder in its place counts as none) and its top level has not changed for six hours (ten minutes when the collector has the home to itself). A build of this version always has its lock file, so the second case is for directories left by 0.5.0 or kept with `--keep-work`. A directory whose lock is held, or whose lock file cannot be opened, is left alone. The locks are `flock` locks, so the volume has to be a local filesystem that every container sees as the same one, and every container on it has to run 0.5.1 or later: 0.5.0 does not look at the lock. Where `flock` itself fails, the build stops with an error that names it, and leaves no directory behind.

An image named by the repo (`deploy.inputs[].image`) is pulled without credentials, and it reuses an unpacked layer only when a pull without credentials downloaded that layer before and its digest matched. The record of that pull does not say which registry served it: any pull without credentials of that digest counts. A layer that only a pull with the operator's credentials unpacked is downloaded again from the registry the repo named, and it is never taken from the store. Layers that such images pulled are shared between them: knowing a digest is enough to get one.

That is all a shared home promises. Builds still share the kernel, the builder's filesystem outside the home, its network and its resources, and they all run as root: one kernel bug or one readable secret reaches every app. Apps that use the same `LAYERPACK_CACHE_KEY` share everything in that cache, and a cache tarball given to `layerpack cache import` is trusted as the app's own. Layerpack is not a VM boundary: **run one build per throwaway container.**

### The cache of an app

The cache of an app holds what its build steps left: compiled code, package caches, system packages, and the results of the steps of its config, which the next build reuses without running them. Some of those results are layers of the next image, and others are the files that later steps run over.

**A cache is as trusted as the code of the app it belongs to.** Whoever can write an app's cache, in the home or in the archive that `layerpack cache import` reads, can choose what its next image contains. Layerpack checks that an imported archive brings no link that leaves it, and that each kept result is the content its own record describes. That catches damage. It does not tell a result that a build wrote from one that somebody wrote in its place: the record travels in the same archive. So:

- never import a cache written by someone whose code you would not build;
- keep one cache per app: one `LAYERPACK_CACHE_KEY`, one archive, one place to store it that only that app's builds can write.

What a step writes into its own files stays in the cache and in its exports, as in a Docker layer: a step that writes a token to a file keeps the token there. Layerpack itself never writes the value of a variable. It writes a SHA-256 that covers the values together with everything else a step reads, so whoever holds an app's cache and knows the other inputs can test guesses of a value with little entropy. Store a cache where you would store the secrets of the app.

Out of scope: what a build script can do *inside* its own step (it is the customer's code and runs as such), and isolating builds from different customers that share a container.
