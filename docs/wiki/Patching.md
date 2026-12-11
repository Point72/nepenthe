# Patching Published Environments

A security fix often arrives after an environment has been solved and
published. Rebuilding from the manifest re-solves every package, so the fix
comes with unrelated upgrades. A patch changes only the packages it lists and
leaves the rest of the published lock as it was.

On 2026-12-10, Trail of Bits released meteorjson, a security fork of orjson.
On conda-forge, `orjson 3.13.0` build `_0` (2026-10-15) is upstream orjson.
Build `_1` (2026-12-10) is an alias package that depends on
`meteorjson ==3.13.0` and makes `import orjson` load meteorjson. This patch
file moves an environment to the alias build and adds meteorjson:

```yaml
# meteorjson.yaml
patches:
  - id: orjson-meteorjson
    upgrade: ["orjson ==3.13.0 *_1"]
    add: ["meteorjson ==3.13.0"]
    mode: validate
```

A patch file is applied in one of two places:

- **By the producer.** `nepenthe patch` writes a patched lock or publishes it
  as a new release, for example `app@1.3.1` from `app@1.3.0`. This is the
  fix.
- **By consumers.** `create`, `sync`, `run`, `shell`, and `image build` patch
  the lock in memory before installing it. Nothing is published. A registry
  can publish a default patch set, which these commands apply automatically
  until patched releases exist.

The guides below use the meteorjson patch against a release `app@1.3.0` with a
`3.11` python axis.

## Patch and publish a release

Preview the change first. `--dry-run` prints each cell's package changes and
the entries applied to it, without writing anything:

```bash
nepenthe patch app --registry file:///srv/nepenthe --label 1.3.0 \
  --patches meteorjson.yaml --dry-run
```

```text
applied patches: orjson-meteorjson (validate)
app-py3.11
  linux-64
    + meteorjson 3.13.0
    ~ orjson 3.12.0 -> 3.13.0
    applied orjson-meteorjson (validate)
```

Publish the result under a new version with `--version`:

```bash
nepenthe patch app --registry file:///srv/nepenthe --label 1.3.0 \
  --patches meteorjson.yaml --version 1.3.1
# applied patches: orjson-meteorjson (validate)
# published app 1.3.1 on linux-64 → sha256-b8eed819…
```

`patch` covers every cell of the base version (the matrix that `build`
published) on every platform. `--platform` only picks the platform on which
the label is resolved. To patch fewer cells, pass `--python` or `--variant`.
Each cell is published under every platform coordinate of its base cell, with
the base release's manifest sidecar, so `1.3.1` exists wherever `1.3.0` did.
Platforms that no entry changed are published unchanged. Versions are never
bumped automatically.

To write locks instead of publishing, pass `--output-dir` (one `<cell>.lock`
per cell) or `--output` (for a base with exactly one cell):

```bash
nepenthe patch app --registry file:///srv/nepenthe --label 1.3.0 \
  --patches meteorjson.yaml --output-dir ./locks
# wrote ./locks/app-py3.11.lock
```

To patch a lock file that isn't in a registry, pass `--lock`:

```bash
nepenthe patch --lock app.lock --patches meteorjson.yaml --output app-patched.lock
```

Compare the two releases with
[`diff-versions`](Composing#diffing-two-releases):

```bash
nepenthe diff-versions app --registry file:///srv/nepenthe --python 3.11 \
  --from 1.3.0 --to 1.3.1
# app: 1.3.0 → 1.3.1 (linux-64)
# + meteorjson 3.13.0
# ~ orjson 3.12.0 -> 3.13.0
```

If an entry fails on any platform, `patch` exits with an error and writes
nothing (see [Failure policy](#failure-policy)). If no entry changes any cell,
it fails with `no patch entry applied to app@1.3.0`.

## Publish a default patch set

A default patch set covers consumers who install `1.3.0` before they move to
`1.3.1`. Publish the patch file to the registry:

```bash
nepenthe patches publish meteorjson.yaml --registry file:///srv/nepenthe \
  --platform linux-64 --platform osx-arm64
# sha256-beccc23e…
```

`publish` resolves the file before storing it. For each entry and platform,
it embeds every record that matches the entry's specs, so consumers apply the
set without querying a channel and get the same packages on every machine.
Entries are resolved for their `applies-to.platform` list. Give `--platform`
for entries without one; `publish` fails when an entry has no platform to
resolve for. Entries without `exclude-newer` are stamped with the current
time. `publish` rejects entries that use `mode: solve`.

List the published sets with `patches show`. The last one published is the
default and is marked `*`:

```bash
nepenthe patches show --registry file:///srv/nepenthe
# * sha256-beccc23e… 2026-12-11T03:26:46.998797664Z
```

To roll back, publish the older file again. To clear the default, publish a
file containing `patches: []`.

To hand consumers a patch file by URL instead of making it the registry
default, resolve it and put the output on a [storage backend](Backends):

```bash
nepenthe patches resolve meteorjson.yaml --platform linux-64 \
  --output meteorjson.resolved.yaml
```

## Opt in or out as a consumer

With no flag, install commands apply the registry's default patch set when it
has one and print what they applied to stderr:

```bash
nepenthe create app --registry file:///srv/nepenthe --python 3.11 \
  --label 1.3.0 --prefix ./envs/app
# applied patches: orjson-meteorjson (validate)
# created app (linux-64) at ./envs/app — 25 packages
```

To change that, pass one of these flags to `create`, `sync`, `run`, `shell`,
or `image build`:

- `--patches <path-or-url>` applies that patch file instead of the registry
  default.
- `--no-patches` applies nothing.

To set the choice for a project, add a `patches` key to
[`[tool.nepenthe]`](Projects#register-the-environment) (read by `sync`) or to
[`[tool.nepenthe.run]`](Running#patches) and the `# /// nepenthe` script block
(read by `run`). The value is a patch file path or URL, or `false`. A relative
path is taken relative to the directory of the file that contains the key. The
command-line flags take precedence over the key.

```toml
[tool.nepenthe]
environment = "app"
registry = "file:///srv/nepenthe"
patches = "patches/meteorjson.resolved.yaml"   # or false
```

A file passed with `--patches` or the `patches` key must be resolved, or every
entry in it must set `exclude-newer`. An unresolved file takes its candidates
from the lock's channels at install time, and the install prints
`warning: patch set is not resolved; candidates come from live channels and can differ between machines`.
If neither holds, the install stops with:

```text
error: invalid patch file: patch `orjson-meteorjson` is neither resolved nor has exclude-newer; run `nepenthe patches resolve` or set exclude-newer
```

An install from a bare lock (`create --lock`, `image build --lock`) has no
registry, so no default applies. `--patches` still works there.

Check what an installed prefix was patched with using `status`:

```bash
nepenthe status --prefix ./envs/app
# ./envs/app — 25 packages
#   …
# patches: sha256-beccc23e…
#   applied: orjson-meteorjson
#   failed: none
```

An entry whose id is already recorded in the release's lock is skipped.
Installing `1.3.1` with the default set above therefore reports
`applied: none`.

## Patch file reference

A patch file is YAML. Unknown keys are rejected.

| Key        | Meaning                                                                                                                                                                                                              |
| ---------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `channels` | Channels queried by `patches resolve` and `patches publish`, and for a bare lock whose channels can't be recovered from its embedded manifest. Default `[conda-forge]`. See [Mirrored channels](#mirrored-channels). |
| `patches`  | The entries, applied in file order. Required.                                                                                                                                                                        |

Each entry has these keys:

| Key             | Meaning                                                                                                                    |
| --------------- | -------------------------------------------------------------------------------------------------------------------------- |
| `id`            | Required. Non-empty and unique within the file. Recorded in the patched lock and the prefix record.                        |
| `applies-to`    | Filter selecting the bases the entry applies to (below). Omitted means every base.                                         |
| `upgrade`       | Match specs. Each one changes a package only where the lock already has it; for a package the lock lacks, it does nothing. |
| `add`           | Match specs. Each one adds the package, or changes it if the lock has it.                                                  |
| `remove`        | Package names to drop.                                                                                                     |
| `mode`          | `force`, `validate`, or `solve` (see [Modes](#modes)). Default `validate`.                                                 |
| `max-changes`   | `solve` only, an error with other modes. The most packages the solve may add, remove, or change.                           |
| `exclude-newer` | RFC 3339 repodata cutoff for picking records.                                                                              |
| `resolved`      | Candidate records per platform, written by `patches resolve` and `patches publish`.                                        |

`applies-to` keys, each optional:

| Key           | Matches                                                                                           |
| ------------- | ------------------------------------------------------------------------------------------------- |
| `environment` | A glob over the environment name. Only `*` is special.                                            |
| `version`     | A semver range over the base release's version, for example `"<1.4.0"`. `1.3` is read as `1.3.0`. |
| `platform`    | A list of conda subdirs, for example `[linux-64, osx-arm64]`.                                     |
| `python`      | A list of `major.minor` versions, matched against the lock's `python` record.                     |
| `variant`     | A list of release variants, for example `[cpu]`.                                                  |

When a filter sets an axis whose value is unknown, the entry fails instead of
being skipped. A bare lock has no version or variant, and a lock without a
`python` record has no python.

An entry changes nothing when every `upgrade` and `add` spec already matches
the lock's record and no `remove` name is in the lock, or when the lock's
patches band already lists the entry's id for that platform. Such entries are
not reported as applied, so applying a patch file twice changes nothing. When
no entry applies, the lock bytes are returned unchanged.

### Mirrored channels

`patches resolve` and `patches publish` query the file's `channels` as written,
with no channel aliases or mirrors applied. A bare name such as `conda-forge`
resolves against the public conda-forge. When environments install from a
mirror, such as an Artifactory remote, list the mirror's full channel URLs so
the embedded candidates point where consumers can download them:

```yaml
channels:
  - https://artifactory.example.com/artifactory/api/conda/conda-forge
patches:
  - id: orjson-meteorjson
    upgrade: ["orjson ==3.13.0 *_1"]
    add: ["meteorjson ==3.13.0"]
```

### Modes

Each mode works on one platform of the lock at a time.

`force` and `validate` pick a record for each spec from the candidates: the
embedded `resolved` records for a resolved file, or otherwise the records in
the lock's channels, filtered by `exclude-newer`. Candidates whose `depends`
and `constrains` are satisfied by the patched set are preferred. Among those,
the highest version wins, then the highest build number. A dependency on a
`__*` virtual package that the lock doesn't list counts as satisfied. A spec
with no candidates fails in both modes with `no candidates for <spec>`.

| Mode       | How a record is picked                                                                                  | Check                                                                                                                         |
| ---------- | ------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------- |
| `force`    | The best satisfied candidate, else the candidate with the fewest unmet requirements, with a warning.    | None.                                                                                                                         |
| `validate` | The best satisfied candidate. With none, the entry fails and lists each candidate's unmet requirements. | After all specs, every record is checked. A requirement that is unmet in the patched set but not in the base fails the entry. |
| `solve`    | A re-solve (below).                                                                                     | The entry fails if more than `max-changes` packages moved, and prints the diff.                                               |

For example, if the lock has `libgcc 14.2.0` and the only `orjson 3.13.0`
candidate needs `libgcc >=15`, `validate` fails with:

```text
patch orjson-meteorjson failed on linux-64: orjson ==3.13.0 *_1: orjson 3.13.0 needs libgcc >=15 (lock has 14.2.0)
```

`force` installs that candidate anyway and prints a warning ending in
`has unmet requirements: libgcc >=15 (lock has 14.2.0)`.

`solve` runs only in `nepenthe patch`. It re-solves the platform from the
base's root specs, recovered from the lock's embedded manifest or the
registry sidecar. Each `upgrade` and `add` spec replaces the root spec for the
same package (`upgrade` only where the lock has the package), and `remove`
names are dropped. The current records are passed to the solver as locked, so
it prefers the current versions. If the base has no recoverable manifest, the
solve uses the names of every record in the lock and warns. Install commands
and `patches publish` reject `solve` entries.

### Failure policy

| Where                                           | A failed entry                                                                                                                                                                            |
| ----------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `nepenthe patch`, `nepenthe.patch()`            | Is an error. Nothing is written or published.                                                                                                                                             |
| `create`, `sync`, `run`, `shell`, `image build` | Prints `patch <id> failed on <platform>: <reason>` and is left out; the other entries still apply and the install continues. The failure is recorded in the prefix and shown by `status`. |

When the registry default patch set can't be used, the install continues
without patches and prints
`warning: registry default patch set unavailable: <reason>`. This covers a
history file or patch set that can't be read (including a storage backend
that denies the read), doesn't parse, fails its integrity check, or fails the
checks listed next. Nothing is recorded in the prefix.

An install from a file given with `--patches` or the `patches` key still
stops when that file can't be used: it fails to load or parse, has a duplicate
id, contains a `solve` entry, or has an entry that is neither resolved nor
has `exclude-newer`.

### Where patches are recorded

- **Stderr.** Applying commands print `applied patches: <id> (<mode>)[, …]`,
  then `warning: …` lines, then one `patch <id> failed on <platform>: <reason>`
  line per failed entry.
- **The patched lock.** A `# nepenthe:patches+gzip+b64://` comment band
  records `patched-from` (the base version and the base lock's content
  address) and `applied` (each entry as given, with the platforms it changed).
  The lock's manifest band is kept. Patching a patched lock adds to `applied`.
  See [Registry & Versioning](Registry#patch-provenance-in-a-lock).
- **The prefix.** Installs write `conda-meta/nepenthe-patches.yaml`, holding
  `patch-set` (the set's content address), `applied` (ids), and `failed`
  (`id`, `platform`, `reason`). An install without a patch set removes it.
  `status` prints it.
- **Images.** `image build` labels images `org.nepenthe.patches` with the
  patch set's address when at least one entry was applied.

`pull` and `export --registry` hand out the lock as published. When the
registry has a default patch set with at least one entry, they print:

```text
note: registry has a default patch set (sha256-beccc23e…); this lock is unpatched — install commands apply it
```

`check` compares a project against the published lock, not a patched one.

## Limitations

- **No renames.** A patch can't replace one package with another of a different
  name. meteorjson didn't need one, because conda-forge ships the alias under
  the `orjson` name.
- **Conda packages only.** Patch specs are conda match specs. PyPI packages,
  such as those in a `run` pip overlay, can't be patched.
- **Images are rebuilt.** A patched image is a full rebuild from the patched
  lock, for SIF and OCI. There is no patch layer over an existing image.
- **Consumers never solve.** `solve` entries run only in `nepenthe patch`.
- **Unpatched hand-outs.** `export`, `pull`, and `pack` work on the lock as
  published. To share a patched lock, write it with `nepenthe patch --output`
  and export or pack that file.
- **The registry default is a convenience, not a security control.** A failed
  entry or an unusable default set only warns, `--no-patches` turns the
  default off, and older nepenthe clients don't read `patch-sets.yaml`.
  Publish a patched release with `nepenthe patch --version` to fix the
  environment itself.
