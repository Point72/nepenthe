# Building Images

`nepenthe image build` installs a published environment or a local lock file and
packages it into an Apptainer/SIF image by default, or an OCI/Docker image for Kubernetes and
container registries. Installation does not require conda.

## Building a SIF

```bash
nepenthe image build app \
  --registry file:///srv/nepenthe \
  --python 3.11 \
  --output app.sif
```

This resolves `app` (here the `py3.11` cell) at `latest`, installs it, and
writes `app.sif`. Select a release the same way as [`create`](Install#create):
`--platform`, `--python`, `--variant`, and `--label` (default `latest`).

Run it:

```bash
apptainer run app.sif python -c "import numpy; print(numpy.__version__)"
# or exec a binary directly
apptainer exec app.sif python --version
```

### Lazy (cache-mounted) images

Pass `--lazy` to build a SIF without copying packages into it. The environment
prefix is mounted at run time instead, reducing image size and build time but
requiring the host prefix to remain available:

```bash
nepenthe image build app --registry file:///srv/nepenthe --python 3.11 \
  --output app.lazy.sif --lazy
```

Use a self-contained image to transfer the environment between hosts. Use
`--lazy` for local runs that share an installed environment.

### From a lock file

Pass `--lock` instead of `--registry` to build from a local lock file, such as
one written by [`nepenthe patch`](Patching#patch-and-publish-a-release):

```bash
nepenthe image build --lock app-patched.lock --output app.sif
```

The environment name defaults to the lock's only environment. The image's
`org.nepenthe.label` is the file's stem (`app-patched` here). `--python` and
`--variant` select the lock's activation hooks and the patch entries that
apply.

### Patches

`image build` applies the registry's default [patch set](Patching) when it has
one, like [`create`](Install#create). `--patches <path-or-url>` applies another
patch file instead, and `--no-patches` applies none. A `--lock` build has no
registry default. A patched image is a full rebuild from the patched lock, for
both SIF and OCI.

## What "self-contained" means

The image bundles all of the environment's packages, so nothing is fetched at run
time. It is layered on a small base OS image (default `debian:bookworm-slim`)
that supplies two dependencies not included in the conda environment:

- the **glibc dynamic loader** (`/lib64/ld-linux-*`) that conda-forge binaries are
  linked against, and
- a **`/bin/sh`** to interpret the image's runscript.

An empty (`scratch`) image has neither, so it cannot run these conda binaries.
Use `--base` to select another base, such as an internal mirror or an image
matching the target cluster:

```bash
nepenthe image build app --registry file:///srv/nepenthe --python 3.11 \
  --output app.sif --base registry.example.com/debian:bookworm-slim
```

> The base must be a **glibc** distribution. `alpine` (musl) will not run
> conda-forge binaries.

## OCI / Docker images

For Kubernetes and registry workflows, build an OCI image instead with
`--format oci --tag`:

```bash
nepenthe image build app \
  --registry file:///srv/nepenthe --python 3.11 \
  --format oci --tag nepenthe-app:1.0.0
```

This installs the environment, generates a `Containerfile` (`FROM <base>` +
`COPY . <prefix>`), and builds the image into your local engine's store. Run it
with any command; the environment is activated first:

```bash
podman run --rm nepenthe-app:1.0.0 python -c "import numpy; print(numpy.__version__)"
docker run --rm nepenthe-app:1.0.0 python --version
```

The engine is podman if present, else docker; override with
`NEPENTHE_OCI_ENGINE`. The default command is `python`; pass another after the
image tag to run it.

## Activation and runtime settings

Images behave like an activated environment:

- **Variables are baked in.** The image sets `PATH`, `CONDA_PREFIX`, the
  environment's identity (`NEPENTHE_ENVIRONMENT`, `NEPENTHE_PLATFORM`,
  `NEPENTHE_VERSION`), and the manifest's [`activation`](Manifests#activation)
  `env` as OCI `ENV` / SIF `%environment` values. They apply however the
  container starts, including `apptainer exec` and an overridden entrypoint.
- **Activation hooks run first.** The OCI entrypoint and the SIF runscript
  source the prefix's `etc/conda/activate.d/*.sh` scripts (package hooks and
  the manifest's activation `scripts`), then run the command. `apptainer exec`
  and a replaced entrypoint skip this step.
- **Package metadata is readable.** `conda-meta` records are made world-readable,
  since images run as users other than the one who built them.

`--activation-script off` leaves the identity and manifest variables out.

Add variables with `--env KEY=VALUE` (repeatable); they win over the
environment's own. Run an OCI image as a non-root user with `--user`; the base
image must provide that user. The user also owns the environment, so it can
modify it at run time (for example `pip install`). Pass `user:group` to set the
group too; with a bare user, the engine picks the group:

```bash
nepenthe image build app \
  --registry file:///srv/nepenthe --python 3.11 \
  --format oci --tag nepenthe-app:1.0.0 \
  --env APP_MODE=batch --user app:app
```

## Running against an image

[`nepenthe run --image`](Running#running-in-an-image---image) executes a command
inside a SIF of the run environment (base plus overlays), rather than building a
standalone artifact. It caches the image by content for reuse across runs and
supports `--lazy` images and writable layers over a read-only base:

- `--writable`: an ephemeral in-memory writable layer (`--writable-tmpfs`).
- `--overlay-image <file>`: a persistent EXT3 overlay; writes persist across
  runs while the base SIF stays read-only (created on first use via
  `apptainer overlay create`).

Use `image build` when you want a named, shareable image instead.

## Image path

The environment lives at `/opt/nepenthe/<env>` inside the image. nepenthe
installs it into a temporary host directory, linked for that path, and removes
the directory after the build. Choose another path with `--image-prefix`:

```bash
nepenthe image build app --registry file:///srv/nepenthe --python 3.11 \
  --format oci --tag nepenthe-app:1.0.0 --image-prefix /opt/app
```

With `--prefix`, the environment is installed into that host directory and, unless
`--image-prefix` is also given, uses the same path inside the image; an existing
environment there is reused. A prefix being relinked for a different image path
must not already hold an environment. `--lazy` images bind the host prefix at
run time, so their image path is always the host prefix (a cache directory by
default).

## How it works

1. **Install.** The published lock is pulled and installed into a host prefix
   with the same no-conda installer as [`create`](Install#create). Hardcoded
   paths in packages (prefixes, shebangs, `RPATH`s) are patched for the
   environment's [path inside the image](#image-path), so the prefix is staged
   on the host but works only at that path.
1. **Generate a definition.** nepenthe writes an Apptainer definition (or a
   `Containerfile`) that bootstraps from `--base`, copies the host prefix to the
   image path, and sets its [runtime settings](#activation-and-runtime-settings).
1. **Build.** nepenthe calls `apptainer build` to produce the SIF. Set
   `NEPENTHE_APPTAINER` to use a specific binary; otherwise it uses `apptainer`
   on `PATH`.

The image includes provenance labels (`org.nepenthe.environment`,
`org.nepenthe.platform`, `org.nepenthe.label`), inspectable with
`apptainer inspect app.sif`. When at least one patch entry was applied, the
image is also labeled `org.nepenthe.patches` with the patch set's content
address.

## Requirements

- **apptainer** for SIF (`--format sif`), or **podman**/**docker** for OCI
  (`--format oci`), invoked as a subprocess. Install apptainer from
  [apptainer.org](https://apptainer.org/) (or set `NEPENTHE_APPTAINER`); set
  `NEPENTHE_OCI_ENGINE` to pick the OCI engine.
- **Network (once) for the base image**, unless the base is already cached or
  pulled from an internal mirror via `--base`.

## Limitations

- **Image formats.** SIF supports self-contained, `--lazy` (cache-mounted),
  and writable-overlay modes; OCI export is self-contained only. `--user`
  applies to OCI only; SIF images run as the invoking user.
- **Base image and timestamps.** Package contents match the
  lock; the base image tag and build timestamps are the remaining variables. Pin
  a digest in `--base` to fix the base image version.
