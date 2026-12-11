# Installing Environments

Once a lock is [published to a registry](Registry), nepenthe installs it into a
prefix without conda. Rattler's installer fetches packages into a shared cache
and links them into the target directory. These operations are available
through the `nepenthe` CLI and the Rust library.

## The CLI

```
nepenthe <command> [options]

  build     Solve a manifest into lock(s) and optionally publish them
  create    Create an environment from a published lock (no conda required)
  pull      Download a lock from a registry without installing it
  export    Render a lock as a conda `--file` (`@EXPLICIT`) spec
  manifest  Recover the manifest a lock was solved from
  publish   Publish a lock file to a registry under a version
  show      Show the release a label resolves to
  diff      Compare an installed prefix against a lock file
  status    Report what is installed in a prefix
  remove    Remove an environment prefix
  activate  Print an activation script for a prefix
  pack      Pack a lock's packages into a self-contained offline bundle
  unpack    Install an environment from a packed bundle (offline, no conda)
  sync      Install the environment a pyproject.toml references
  check     Check a project's dependencies against its referenced environment
  run       Run a command in a base environment plus an optional conda/PyPI overlay
  try       Trial-solve an environment with extra requirements, before publishing
  shell     Open an activated subshell in a published environment
  list      List the environments and releases in a registry
  diff-versions  Compare the package sets of two published releases
  compose   Compose several published environments into one lock
  patch     Patch a published release or a lock file, and write or publish the result
  patches   Resolve patch files and manage the registry's default patch set
  image     Build a SIF or OCI image from a published environment or a lock file
  cache     Manage the shared package cache
```

Two aliases ship with the CLI: `np` is a drop-in shortcut for `nepenthe`, and
`npb` is a shortcut for `nepenthe build` (so `npb --manifest … --env …` is the
same as `nepenthe build --manifest … --env …`). These are **symlinks** to a
single multicall `nepenthe` binary, which selects its behavior from the invoked
name. `pip install` ships the `nepenthe` binary; the `np`/`npb` symlinks are
created post-build (the `aliases` make target), since wheel archives don't
preserve symlinks.

Registry-backed commands take a `--registry <root-url>` plus coordinates
(`--platform`, `--python`, `--variant`) and a `--label` (default `latest`).

### Build (producer)

`build` loads a manifest, applies any override
layer, solves every cell of the requested environment (its variant × python
matrix), and writes and/or publishes one lock per cell.

```bash
# write one lock per cell to a directory
nepenthe build --manifest environment.yaml --env app --output-dir ./locks
# wrote ./locks/app-cpu-py3.11.lock (1 platforms)
# wrote ./locks/app-gpu-py3.11.lock (1 platforms)

# …or publish them straight to a registry under a version (needs --version)
nepenthe build --manifest environment.yaml --env app \
  --registry file:///srv/nepenthe --version 1.0.0
# published app 1.0.0 on linux-64 → sha256-4b4d4e3d…

# apply an override layer and pin the repodata for a reproducible solve
nepenthe build --manifest environment.yaml --overrides prod.yaml --env app \
  --output-dir ./locks --channel-priority strict --exclude-newer 2025-01-01T00:00:00Z
```

Pass `--output-dir`, `--registry --version`, or both; at least one is required.
Lock filenames encode the cell as `<env>[-<variant>][-py<python>].lock`. When
publishing a multi-platform cell, the lock is registered under each platform
coordinate (content-addressed, so the same lock is stored once).

By default `build` solves the environment's whole matrix. Pass `--python` and/or
`--variant` to select cells. This lets independent CI jobs build different cells
so one unsolvable cell doesn't fail the rest:

```bash
# build only the Python 3.11 cell(s) of app
nepenthe build --manifest environment.yaml --env app --python 3.11 --output-dir ./locks
# build exactly the gpu / 3.12 cell
nepenthe build --manifest environment.yaml --env app --variant gpu --python 3.12 --output-dir ./locks
```

A `--python` (or `--variant`) that selects no cell is reported as "produced no
build cells" so a caller can treat it as skipped. This includes cells removed by
the override layer's `exclude` table.

### Create

Resolve a label, pull the lock, and install its packages:

```bash
nepenthe create app \
  --registry file:///srv/nepenthe \
  --platform linux-64 --python 3.11 \
  --label latest \
  --prefix ./envs/app
# created app (linux-64) at ./envs/app — 42 packages
```

No conda, mamba, or micromamba is required on the machine.

To install a local lock file without a registry or solve, pass `--lock`.
Packages are downloaded from the URLs recorded in the lock:

```bash
nepenthe create --lock app.lock --prefix ./envs/app
# the environment name is taken from the lock (pass it explicitly if the
# lock declares more than one); --platform defaults to the current platform.
```

By default, `create` writes Nepenthe's `nepenthe-activate.sh` or
`nepenthe-activate.bat` into `etc/conda/activate.d/`. The script exports
`NEPENTHE_ENVIRONMENT` and `NEPENTHE_PLATFORM`, plus `NEPENTHE_VERSION` for a
resolved registry release. When the lock's manifest can be recovered, its
[`activation`](Manifests#activation) environment variables and scripts are also
included.

`create`, `unpack`, `sync`, `run`, `shell`, and `image build` accept
`--activation-script on|off` (default `on`). `off` skips Nepenthe's generated
script and removes a previous Nepenthe-generated script from the prefix. For
`image build`, `off` also leaves the identity and manifest variables out of the
image.
Package-provided activation scripts are left untouched.
Unmarked legacy files at Nepenthe's reserved script paths are preserved;
enabling generation reports a conflict, while disabling leaves them untouched.

`create`, `sync`, `run`, `shell`, and `image build` apply the registry's
default [patch set](Patching) when it has one. Pass `--patches <path-or-url>`
to apply another patch file instead, or `--no-patches` to apply none:

```bash
nepenthe create app --registry file:///srv/nepenthe --python 3.11 \
  --prefix ./envs/app --no-patches
```

A `--lock` install has no registry default, but accepts `--patches`. Applied
and failed entries are printed to stderr. See
[Opt in or out as a consumer](Patching#opt-in-or-out-as-a-consumer).

Packages' `post-link` scripts are not run by default because they execute
arbitrary package code during installation. For trusted channels and packages
that require these scripts, pass `--link-scripts` to `create`, `unpack`, or `sync`.

### Publish, show, pull

```bash
# publish a lock you exported earlier
nepenthe publish app --registry file:///srv/nepenthe \
  --platform linux-64 --python 3.11 --version 1.2.0 --lock app.lock

# see what a label resolves to
nepenthe show app --registry file:///srv/nepenthe --platform linux-64 --python 3.11
# version: 1.2.0 …

# download a lock without installing
nepenthe pull app --registry file:///srv/nepenthe \
  --platform linux-64 --python 3.11 -o app.lock
```

`pull` writes the lock as published. When the registry has a default
[patch set](Patching), `pull` and `export --registry` print a note to stderr
that the lock is unpatched.

### Export a conda `@EXPLICIT` spec

Export a lock as a `conda create --file` spec for conda or mamba. The spec
contains an `@EXPLICIT` header and topologically sorted package URLs. Read the
lock from a local file or the registry:

```bash
# from a local lock file
nepenthe export --env app --lock app.lock --platform linux-64 -o app.txt

# or resolve it from the registry
nepenthe export --env app --registry file:///srv/nepenthe \
  --platform linux-64 --python 3.11 --label 1.2.0 -o app.txt

# then install with conda/mamba (no nepenthe required)
conda create -n app --file app.txt
```

Omit `-o` to write the spec to stdout. The exported URLs contain no embedded
credentials; private channels are authenticated at download time the same way
as `nepenthe create`. See [Channels](Channels#authentication).

### Inspect: status and diff

```bash
# what is installed in a prefix?
nepenthe status --prefix ./envs/app

# how does a prefix differ from a lock?
nepenthe diff --lock app.lock --env app --platform linux-64 --prefix ./envs/app
# + ruff=0.6.0=h2          (in the lock, not installed)
# - pip=24.0=h3            (installed, not in the lock)
# ~ numpy=2.1.0=OLD -> numpy=2.1.0=h0   (changed)
```

`diff` and `status` work offline. They read the prefix's
`conda-meta` directory and compare against the lock. For a prefix installed
with a patch set, `status` also prints the set's address and the entries that
applied and failed.

### Activate

Generate a cross-platform activation script (sets `PATH`, exports the
environment's variables, runs its `activate.d` hooks):

```bash
nepenthe activate --prefix ./envs/app          # current shell
nepenthe activate --prefix ./envs/app --shell fish
eval "$(nepenthe activate --prefix ./envs/app)"  # activate in the current shell
```

### Cache

```bash
nepenthe cache clean          # show the shared package-cache location
nepenthe cache clean --all    # remove it
```

## From the library

The same operations are available as functions in `nepenthe_core::install`:

```rust
use std::path::Path;
use nepenthe_core::backend::SpecStore;
use nepenthe_core::install;
use nepenthe_core::registry::{Coordinates, Label, Registry};

let registry = Registry::new(SpecStore::new(), "file:///srv/nepenthe");
let coords = Coordinates::new("app", "linux-64").with_python("3.11");

// resolve latest → pull → install (async; needs a tokio runtime)
let summary = install::create(&registry, &coords, &Label::Latest, Path::new("./envs/app")).await?;

// inspect
let st = install::status(Path::new("./envs/app"))?;
let lock = install::parse_lock(&registry.pull(&coords, &Label::Latest)?)?;
let d = install::diff(&lock, "app", "linux-64", Path::new("./envs/app"))?;

// remove
install::remove_prefix(Path::new("./envs/app"))?;
```

`install_lock(&lock, env, platform, prefix)` installs a lock you already have in
memory; `create` pulls the lock from a registry before installing it.

## How it works

- **No conda dependency.** Packages are linked into the prefix by rattler's
  installer, which fetches into a shared package cache (parallel downloads,
  hardlink deduplication). It does not call conda, mamba, or micromamba.
- **Locked package versions.** Installs use the packages recorded for the target
  platform without re-solving dependencies.
- **Cross-platform activation.** `rattler_shell` renders activation for bash,
  zsh, fish, xonsh, cmd, PowerShell, and nushell, so there are no bash-only
  hooks.
