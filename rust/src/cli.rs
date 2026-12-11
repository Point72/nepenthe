//! `nepenthe` command-line interface.
//!
//! Covers the full producer → consumer lifecycle:
//!
//! - **Producer**: `build` solves a manifest into lock(s) and (optionally)
//!   publishes them to a registry.
//! - **Consumer**: `create` / `pull` / `publish` / `show` / `diff` / `status` /
//!   `remove` / `activate` / `cache` operate on published locks and prefixes.
//!
//! A single multicall binary is installed as `nepenthe`, with `np` and `npb`
//! symlinks pointing at it. [`run_multicall`] reads the invoked name (argv[0]):
//! `npb` runs `nepenthe build`, any other name runs the full CLI. See also
//! [`run`] and [`run_build`].

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use rattler_conda_types::Platform;

use crate::backend::SpecStore;
use crate::install;
use crate::registry::{Coordinates, Label, Registry};

/// nepenthe — forget your environment sorrows.
#[derive(Parser)]
#[command(name = "nepenthe", version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

/// Argument parser for the `npb` personality, equivalent to `nepenthe build`.
///
/// The auto `--version` flag is disabled so `--version` carries the publish
/// version (as on `nepenthe build`); use `nepenthe --version` for the binary
/// version.
#[derive(Parser)]
#[command(name = "npb", about = "Shortcut for `nepenthe build`.", long_about = None)]
struct NpbCli {
    #[command(flatten)]
    args: BuildArgs,
}

#[derive(Subcommand)]
enum Command {
    /// Solve a manifest into lock(s) and optionally publish them.
    Build(BuildArgs),
    /// Create an environment from a local lock file or a published registry release (no conda required).
    Create(CreateArgs),
    /// Download a lock from a registry without installing it.
    Pull(PullArgs),
    /// Render a lock as a `conda create --file` (`@EXPLICIT`) spec.
    Export(ExportArgs),
    /// Recover the manifest embedded in a lock or published alongside it.
    Manifest(ManifestArgs),
    /// Publish a lock file to a registry under a version.
    Publish(PublishArgs),
    /// Show the release a label resolves to.
    Show(ShowArgs),
    /// Compare an installed prefix against a lock file.
    Diff(DiffArgs),
    /// Report what is installed in a prefix.
    Status(StatusArgs),
    /// Remove an environment prefix.
    Remove(RemoveArgs),
    /// Print an activation script for a prefix.
    Activate(ActivateArgs),
    /// Pack a lock's packages into a self-contained offline bundle.
    Pack(PackArgs),
    /// Install an environment from a packed bundle (offline, no conda).
    Unpack(UnpackArgs),
    /// Install the environment a `pyproject.toml` references (`[tool.nepenthe]`).
    Sync(SyncArgs),
    /// Check a project's dependencies against its referenced environment.
    Check(CheckArgs),
    /// Run a command in a base environment plus an optional conda/PyPI overlay.
    Run(RunArgs),
    /// Trial-solve an environment with extra requirements, before publishing.
    Try(TryArgs),
    /// Open an activated subshell in a published environment.
    Shell(ShellArgs),
    /// List the environments and releases in a registry.
    List(ListArgs),
    /// Compare the package sets of two published releases of an environment.
    DiffVersions(DiffVersionsArgs),
    /// Compose several published environments into one lock.
    Compose(ComposeArgs),
    /// Report the licenses of a lock's packages and flag denied ones.
    License(LicenseArgs),
    /// Generate a CycloneDX SBOM (JSON) from a lock or a published environment.
    Sbom(SbomArgs),
    /// Re-derive a lock's content address to verify its integrity.
    Verify(VerifyArgs),
    /// Patch a published release or a lock file, and write or publish the result.
    Patch(PatchArgs),
    /// Resolve patch files and manage the registry's default patch set.
    #[command(subcommand)]
    Patches(PatchesCommand),
    /// Build a container image (SIF or OCI) from a published environment.
    #[command(subcommand)]
    Image(ImageCommand),
    /// Manage the shared package cache.
    #[command(subcommand)]
    Cache(CacheCommand),
}

/// Registry coordinates shared by registry-backed commands.
#[derive(Args)]
struct Coords {
    /// Environment name.
    env: String,
    /// Registry root URL (e.g. `file:///srv/nepenthe`, `s3://bucket/envs`).
    #[arg(long)]
    registry: String,
    /// Target platform (defaults to the current platform).
    #[arg(long)]
    platform: Option<String>,
    /// Python axis value (e.g. `3.11`), if the environment fans out over python.
    #[arg(long)]
    python: Option<String>,
    /// Variant axis value (e.g. `cpu`/`gpu`), if any.
    #[arg(long)]
    variant: Option<String>,
}

impl Coords {
    fn platform(&self) -> String {
        self.platform
            .clone()
            .unwrap_or_else(|| Platform::current().to_string())
    }

    fn coordinates(&self) -> Coordinates {
        let mut c = Coordinates::new(self.env.clone(), self.platform());
        if let Some(py) = &self.python {
            c = c.with_python(py.clone());
        }
        if let Some(v) = &self.variant {
            c = c.with_variant(v.clone());
        }
        c
    }

    fn build_registry(&self) -> Registry {
        Registry::new(SpecStore::new(), self.registry.clone())
    }
}

#[derive(Args)]
struct BuildArgs {
    /// Environment manifest to solve: a local YAML path, or a spec-backend URL
    /// (`file://`, `s3://`, `https://`). A remote manifest must be
    /// self-contained (no `imports`).
    #[arg(long)]
    manifest: String,
    /// Optional override layer applied before solving: a local YAML path or a
    /// spec-backend URL, same as `--manifest`.
    #[arg(long)]
    overrides: Option<String>,
    /// Environment name within the manifest to build.
    #[arg(long)]
    env: String,
    /// Directory to write one lock file per build cell.
    #[arg(long)]
    output_dir: Option<PathBuf>,
    /// Registry root URL to publish to (requires `--version`).
    #[arg(long, requires = "version")]
    registry: Option<String>,
    /// Semver version to publish the solved locks under (requires `--registry`).
    #[arg(long, requires = "registry")]
    version: Option<String>,
    /// Channel-priority policy: `strict` (default) or `disabled`.
    #[arg(long, default_value = "strict")]
    channel_priority: String,
    /// Repodata cutoff (RFC3339) pinning the solve for reproducibility.
    #[arg(long)]
    exclude_newer: Option<String>,
    /// Build only this Python axis value (e.g. `3.11`). Omit to build every
    /// Python in the environment's axis.
    #[arg(long)]
    python: Option<String>,
    /// Build only this variant axis value (e.g. `cpu`/`gpu`). Omit to build
    /// every variant in the environment's axis.
    #[arg(long)]
    variant: Option<String>,
}

#[derive(Args)]
struct CreateArgs {
    /// Environment name. With `--registry` it selects the release to resolve;
    /// with `--lock` it defaults to the lock's only environment (required when
    /// the lock declares several).
    env: Option<String>,
    /// Install directly from a local lock file — no registry, no solve. The
    /// lock's own package URLs drive the fetch.
    #[arg(long, conflicts_with = "registry")]
    lock: Option<PathBuf>,
    /// Registry root URL to resolve and pull the lock from.
    #[arg(long, conflicts_with = "lock")]
    registry: Option<String>,
    /// Target platform (defaults to the current platform).
    #[arg(long)]
    platform: Option<String>,
    /// Python axis value (e.g. `3.11`), when resolving from a registry.
    #[arg(long)]
    python: Option<String>,
    /// Variant axis value (e.g. `cpu`/`gpu`), when resolving from a registry.
    #[arg(long)]
    variant: Option<String>,
    /// Version label to resolve (`latest`, `latest-but-one`, an exact version, or a semver range),
    /// when resolving from a registry.
    #[arg(long, default_value = "latest")]
    label: String,
    /// Directory to install the environment into.
    #[arg(long)]
    prefix: PathBuf,
    /// Run each package's `post-link` script (off by default — link scripts are
    /// arbitrary code and make the install non-hermetic).
    #[arg(long)]
    link_scripts: bool,
    /// Write nepenthe's environment identity activation script (on by default).
    #[arg(long, default_value = "on", value_parser = clap::builder::BoolishValueParser::new(), action = clap::ArgAction::Set)]
    activation_script: bool,
    #[command(flatten)]
    patch_flags: PatchFlags,
}

/// The `--patches` / `--no-patches` flags of the install commands.
#[derive(Args)]
struct PatchFlags {
    /// Patch file to apply instead of the registry's default patch set: a
    /// local path or a spec URL.
    #[arg(long, conflicts_with = "no_patches")]
    patches: Option<String>,
    /// Apply no patches, not even the registry's default patch set.
    #[arg(long)]
    no_patches: bool,
}

impl PatchFlags {
    /// The patch set to apply: the flags' choice, else `config`'s.
    fn choice(&self, config: crate::patch::PatchChoice) -> crate::patch::PatchChoice {
        use crate::patch::PatchChoice;

        match (&self.patches, self.no_patches) {
            (_, true) => PatchChoice::Off,
            (Some(location), false) => PatchChoice::File(location.clone()),
            (None, false) => config,
        }
    }
}

#[derive(Args)]
struct PullArgs {
    #[command(flatten)]
    coords: Coords,
    /// Version label to resolve.
    #[arg(long, default_value = "latest")]
    label: String,
    /// File to write the lock to.
    #[arg(short, long)]
    output: PathBuf,
}

#[derive(Args)]
struct ExportArgs {
    /// Environment name (within the lock, or to resolve from a registry).
    #[arg(long)]
    env: String,
    /// Read packages from a local lock file (no registry needed).
    #[arg(long, conflicts_with = "registry")]
    lock: Option<PathBuf>,
    /// Registry root URL to resolve and pull the lock from.
    #[arg(long, conflicts_with = "lock")]
    registry: Option<String>,
    /// Target platform (defaults to the current platform).
    #[arg(long)]
    platform: Option<String>,
    /// Python axis value, when resolving from a registry.
    #[arg(long)]
    python: Option<String>,
    /// Variant axis value, when resolving from a registry.
    #[arg(long)]
    variant: Option<String>,
    /// Version label to resolve from a registry.
    #[arg(long, default_value = "latest")]
    label: String,
    /// File to write the spec to (defaults to stdout).
    #[arg(short, long)]
    output: Option<PathBuf>,
}

#[derive(Args)]
struct ManifestArgs {
    /// Recover from a lock file's embedded comment band (no registry needed).
    #[arg(long, conflicts_with_all = ["env", "registry"])]
    lock: Option<PathBuf>,
    /// Environment name to resolve from a registry (with `--registry`).
    #[arg(long, requires = "registry")]
    env: Option<String>,
    /// Registry root URL to resolve from (with `--env`).
    #[arg(long, requires = "env")]
    registry: Option<String>,
    /// Target platform (defaults to the current platform).
    #[arg(long)]
    platform: Option<String>,
    /// Python axis value, if the environment fans out over python.
    #[arg(long)]
    python: Option<String>,
    /// Variant axis value (e.g. `cpu`/`gpu`), if any.
    #[arg(long)]
    variant: Option<String>,
    /// Version label to resolve.
    #[arg(long, default_value = "latest")]
    label: String,
    /// File to write the manifest to (defaults to stdout).
    #[arg(short, long)]
    output: Option<PathBuf>,
}

#[derive(Args)]
struct SbomArgs {
    /// Generate from a local lock file (no registry needed).
    #[arg(long, conflicts_with_all = ["env", "registry"])]
    lock: Option<PathBuf>,
    /// Environment name to resolve from a registry (with `--registry`).
    #[arg(long, requires = "registry")]
    env: Option<String>,
    /// Registry root URL to resolve from (with `--env`).
    #[arg(long, requires = "env")]
    registry: Option<String>,
    /// Target platform (defaults to the current platform).
    #[arg(long)]
    platform: Option<String>,
    /// Python axis value, if the environment fans out over python.
    #[arg(long)]
    python: Option<String>,
    /// Variant axis value (e.g. `cpu`/`gpu`), if any.
    #[arg(long)]
    variant: Option<String>,
    /// Version label to resolve.
    #[arg(long, default_value = "latest")]
    label: String,
    /// File to write the SBOM to (defaults to stdout).
    #[arg(short, long)]
    output: Option<PathBuf>,
}

#[derive(Args)]
struct VerifyArgs {
    /// Verify a local lock file's content address (optionally against `--expect`).
    #[arg(long, conflicts_with_all = ["env", "registry"])]
    lock: Option<PathBuf>,
    /// Environment name to resolve from a registry (with `--registry`).
    #[arg(long, requires = "registry")]
    env: Option<String>,
    /// Registry root URL to resolve from (with `--env`).
    #[arg(long, requires = "env")]
    registry: Option<String>,
    /// Target platform (defaults to the current platform).
    #[arg(long)]
    platform: Option<String>,
    /// Python axis value, if the environment fans out over python.
    #[arg(long)]
    python: Option<String>,
    /// Variant axis value (e.g. `cpu`/`gpu`), if any.
    #[arg(long)]
    variant: Option<String>,
    /// Version label to resolve.
    #[arg(long, default_value = "latest")]
    label: String,
    /// For `--lock`: the expected `sha256-<hex>` content address to check.
    #[arg(long)]
    expect: Option<String>,
}

#[derive(Args)]
struct PublishArgs {
    #[command(flatten)]
    coords: Coords,
    /// Semver version to publish under.
    #[arg(long)]
    version: String,
    /// Lock file to publish.
    #[arg(long)]
    lock: PathBuf,
}

#[derive(Args)]
struct LicenseArgs {
    /// Report from a local lock file (no registry needed).
    #[arg(long, conflicts_with_all = ["env", "registry"])]
    lock: Option<PathBuf>,
    /// Environment name to resolve from a registry (with `--registry`).
    #[arg(long, requires = "registry")]
    env: Option<String>,
    /// Registry root URL to resolve from (with `--env`).
    #[arg(long, requires = "env")]
    registry: Option<String>,
    /// Target platform (defaults to the current platform).
    #[arg(long)]
    platform: Option<String>,
    /// Python axis value, if the environment fans out over python.
    #[arg(long)]
    python: Option<String>,
    /// Variant axis value (e.g. `cpu`/`gpu`), if any.
    #[arg(long)]
    variant: Option<String>,
    /// Version label to resolve.
    #[arg(long, default_value = "latest")]
    label: String,
    /// License to flag (repeatable); any matching package fails the report.
    /// Matched case-insensitively and exactly against the conda license string.
    #[arg(long)]
    deny: Vec<String>,
}

#[derive(Args)]
struct ShowArgs {
    #[command(flatten)]
    coords: Coords,
    /// Version label to resolve.
    #[arg(long, default_value = "latest")]
    label: String,
}

#[derive(Args)]
struct DiffArgs {
    /// Lock file to compare against.
    #[arg(long)]
    lock: PathBuf,
    /// Environment name within the lock.
    #[arg(long)]
    env: String,
    /// Platform within the lock (defaults to the current platform).
    #[arg(long)]
    platform: Option<String>,
    /// Installed prefix to compare.
    #[arg(long)]
    prefix: PathBuf,
}

#[derive(Args)]
struct StatusArgs {
    /// Prefix to inspect.
    #[arg(long)]
    prefix: PathBuf,
}

#[derive(Args)]
struct RemoveArgs {
    /// Prefix to remove.
    #[arg(long)]
    prefix: PathBuf,
    /// Remove even if the prefix has no `conda-meta` marker. Protected paths
    /// (filesystem root, home, current directory) are still refused.
    #[arg(long)]
    force: bool,
}

#[derive(Args)]
struct ActivateArgs {
    /// Prefix to activate.
    #[arg(long)]
    prefix: PathBuf,
    /// Target platform (defaults to the current platform).
    #[arg(long)]
    platform: Option<String>,
    /// Shell to target (`bash`, `zsh`, `fish`, `xonsh`, `cmd`, `powershell`, `nu`). Defaults to the current shell.
    #[arg(long)]
    shell: Option<String>,
}

#[derive(Args)]
struct PackArgs {
    /// Lock file whose packages to bundle.
    #[arg(long)]
    lock: PathBuf,
    /// Environment name within the lock.
    #[arg(long)]
    env: String,
    /// Platform(s) to include (repeat for several; defaults to all in the lock).
    #[arg(long)]
    platform: Vec<String>,
    /// Bundle file to write (a `.tar` archive).
    #[arg(long)]
    output: PathBuf,
}

#[derive(Args)]
struct UnpackArgs {
    /// Bundle file to install from.
    #[arg(long)]
    pack: PathBuf,
    /// Directory to install the environment into.
    #[arg(long)]
    prefix: PathBuf,
    /// Environment within the bundle (defaults to the bundle's environment).
    #[arg(long)]
    env: Option<String>,
    /// Platform to install (defaults to the current platform).
    #[arg(long)]
    platform: Option<String>,
    /// Directory to extract the bundle into (defaults to a temporary directory).
    #[arg(long)]
    stage_dir: Option<PathBuf>,
    /// Run each package's `post-link` script (off by default — link scripts are
    /// arbitrary code and make the install non-hermetic).
    #[arg(long)]
    link_scripts: bool,
    /// Write nepenthe's environment identity activation script (on by default).
    #[arg(long, default_value = "on", value_parser = clap::builder::BoolishValueParser::new(), action = clap::ArgAction::Set)]
    activation_script: bool,
}

#[derive(Args)]
struct SyncArgs {
    /// Path to the `pyproject.toml` to read (defaults to `./pyproject.toml`).
    #[arg(long, default_value = "pyproject.toml")]
    project: PathBuf,
    /// Run each package's `post-link` script (off by default — link scripts are
    /// arbitrary code and make the install non-hermetic).
    #[arg(long)]
    link_scripts: bool,
    /// Write nepenthe's environment identity activation script (on by default).
    #[arg(long, default_value = "on", value_parser = clap::builder::BoolishValueParser::new(), action = clap::ArgAction::Set)]
    activation_script: bool,
    #[command(flatten)]
    patch_flags: PatchFlags,
}

#[derive(Args)]
struct CheckArgs {
    /// Path to the `pyproject.toml` to read (defaults to `./pyproject.toml`).
    #[arg(long, default_value = "pyproject.toml")]
    project: PathBuf,
    /// Platform to check against (defaults to the project's, then the current).
    #[arg(long)]
    platform: Option<String>,
}

#[derive(Args)]
struct RunArgs {
    /// A script with an inline `# /// nepenthe` block, or a `pyproject.toml`.
    /// Defaults to `./pyproject.toml`.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Extra conda match-specs to overlay (repeat; adds to the config's overlay).
    #[arg(long = "with")]
    with: Vec<String>,
    /// Extra PyPI requirements to overlay with uv (repeat; adds to the config's
    /// `overlay.pip`).
    #[arg(long = "with-pip")]
    with_pip: Vec<String>,
    /// Run inside an Apptainer/SIF image of the environment instead of a prefix.
    #[arg(long)]
    image: bool,
    /// Write nepenthe's environment identity activation script (on by default).
    #[arg(long, default_value = "on", value_parser = clap::builder::BoolishValueParser::new(), action = clap::ArgAction::Set)]
    activation_script: bool,
    /// Base OS image for `--image` (must provide glibc + `/bin/sh`).
    #[arg(long)]
    base: Option<String>,
    /// Lazy `--image`: bind the env at run time instead of baking it into the SIF.
    #[arg(long)]
    lazy: bool,
    /// Give the `--image` container an ephemeral in-memory writable layer.
    #[arg(long)]
    writable: bool,
    /// Persistent EXT3 overlay image for `--image` writes over a read-only base.
    #[arg(long)]
    overlay_image: Option<PathBuf>,
    /// Write the run's standalone overlay lock (conda + PyPI) to this path.
    #[arg(long)]
    emit_overlay_lock: Option<PathBuf>,
    /// Materialize via a copy-on-write clone of the base prefix (reflink FS).
    #[arg(long)]
    clone: bool,
    #[command(flatten)]
    patch_flags: PatchFlags,
    /// The command (and arguments) to run, after `--`. Overrides the config's
    /// command when given.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

#[derive(Args)]
struct TryArgs {
    /// Recover the environment manifest from a lock file's embedded band.
    #[arg(long, conflicts_with_all = ["env", "registry"])]
    lock: Option<PathBuf>,
    /// Environment to trial-solve, resolved from a registry (with `--registry`).
    #[arg(long, requires = "registry")]
    env: Option<String>,
    /// Registry root URL to resolve the manifest from (with `--env`).
    #[arg(long, requires = "env")]
    registry: Option<String>,
    /// Version label to resolve the manifest from.
    #[arg(long, default_value = "latest")]
    label: String,
    /// Environment name within the manifest (defaults to `--env`).
    #[arg(long = "environment")]
    environment: Option<String>,
    /// Target platform (defaults to the environment's first platform).
    #[arg(long)]
    platform: Option<String>,
    /// Python axis value to select.
    #[arg(long)]
    python: Option<String>,
    /// Variant axis value to select.
    #[arg(long)]
    variant: Option<String>,
    /// Extra conda match-specs to inject (repeat).
    #[arg(long = "with")]
    with: Vec<String>,
    /// Inject a `pyproject.toml`'s `[project.dependencies]` (PyPI → conda).
    #[arg(long)]
    project: Option<PathBuf>,
    /// Channel-priority policy: `strict` (default) or `disabled`.
    #[arg(long, default_value = "strict")]
    channel_priority: String,
    /// Repodata cutoff (RFC3339) pinning the solve for reproducibility.
    #[arg(long)]
    exclude_newer: Option<String>,
}

#[derive(Args)]
struct ShellArgs {
    #[command(flatten)]
    coords: Coords,
    /// Version label to resolve.
    #[arg(long, default_value = "latest")]
    label: String,
    /// Directory to materialize the environment into (defaults to a cache dir).
    #[arg(long)]
    prefix: Option<PathBuf>,
    /// Shell to launch (defaults to `$SHELL`, then `bash`).
    #[arg(long)]
    shell: Option<String>,
    /// Write nepenthe's environment identity activation script (on by default).
    #[arg(long, default_value = "on", value_parser = clap::builder::BoolishValueParser::new(), action = clap::ArgAction::Set)]
    activation_script: bool,
    #[command(flatten)]
    patch_flags: PatchFlags,
}

#[derive(Args)]
struct ListArgs {
    /// Registry root URL to list.
    #[arg(long)]
    registry: String,
    /// Limit to one environment's releases.
    #[arg(long)]
    env: Option<String>,
}

#[derive(Args)]
struct DiffVersionsArgs {
    #[command(flatten)]
    coords: Coords,
    /// The older version label (e.g. `1.2.0`).
    #[arg(long)]
    from: String,
    /// The newer version label (e.g. `1.3.0`).
    #[arg(long)]
    to: String,
}

#[derive(Args)]
struct ComposeArgs {
    /// Registry root URL the environments are published to.
    #[arg(long)]
    registry: String,
    /// An environment to include, as `name` or `name@version` (repeat, ≥2).
    #[arg(long = "env", required = true)]
    envs: Vec<String>,
    /// Target platform shared by all inputs (defaults to the current platform).
    #[arg(long)]
    platform: Option<String>,
    /// Python axis value shared by all inputs.
    #[arg(long)]
    python: Option<String>,
    /// Variant axis value shared by all inputs.
    #[arg(long)]
    variant: Option<String>,
    /// Environment name for the composed lock.
    #[arg(long, default_value = "composed")]
    name: String,
    /// Output path for the composed lock file.
    #[arg(long)]
    output: PathBuf,
}

#[derive(Args)]
struct PatchArgs {
    /// Environment name (with `--lock`, defaults to the lock's only environment).
    #[arg(required_unless_present = "lock")]
    env: Option<String>,
    /// Registry root URL holding the base release.
    #[arg(long, conflicts_with = "lock", required_unless_present = "lock")]
    registry: Option<String>,
    /// Patch a local lock file instead of a published release.
    #[arg(long)]
    lock: Option<PathBuf>,
    /// Platform the label resolves on (defaults to the current platform).
    /// Every platform of the resolved version is patched.
    #[arg(long, conflicts_with = "lock")]
    platform: Option<String>,
    /// Patch only this python's cells.
    #[arg(long, conflicts_with = "lock")]
    python: Option<String>,
    /// Patch only this variant's cells.
    #[arg(long, conflicts_with = "lock")]
    variant: Option<String>,
    /// Version label of the base release.
    #[arg(long, default_value = "latest", conflicts_with = "lock")]
    label: String,
    /// Patch file to apply: a local path or a spec URL.
    #[arg(long)]
    patches: String,
    /// Write the patched lock here (the base must have exactly one cell).
    #[arg(long)]
    output: Option<PathBuf>,
    /// Write one `<cell>.lock` per cell into this directory.
    #[arg(long)]
    output_dir: Option<PathBuf>,
    /// Publish the patched release under this version (registry base only).
    #[arg(long, conflicts_with = "lock")]
    version: Option<String>,
    /// Print each cell's changes and applied entries without writing anything.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Subcommand)]
enum PatchesCommand {
    /// Embed candidate records in a patch file so consumers can apply it offline.
    Resolve {
        /// Patch file: a local path or a spec URL.
        file: String,
        /// Platform to resolve entries without `applies-to.platform` for (repeatable).
        #[arg(long = "platform")]
        platforms: Vec<String>,
        /// Where to write the resolved patch file.
        #[arg(long)]
        output: PathBuf,
    },
    /// Resolve a patch file and publish it as the registry's default patch set.
    Publish {
        /// Patch file: a local path or a spec URL.
        file: String,
        /// Registry root URL.
        #[arg(long)]
        registry: String,
        /// Platform to resolve entries without `applies-to.platform` for (repeatable).
        #[arg(long = "platform")]
        platforms: Vec<String>,
    },
    /// List the registry's published patch sets; `*` marks the default.
    Show {
        /// Registry root URL.
        #[arg(long)]
        registry: String,
    },
}

#[derive(Subcommand)]
enum ImageCommand {
    /// Build a self-contained Apptainer/SIF or OCI image from a published
    /// environment or a local lock file.
    Build(ImageBuildArgs),
}

/// The image format `image build` produces.
#[derive(Clone, Copy, ValueEnum)]
enum ImageFormat {
    /// Apptainer/SIF image file (default).
    Sif,
    /// OCI image loaded into the local podman/docker store.
    Oci,
}

#[derive(Args)]
struct ImageBuildArgs {
    /// Environment name. With `--registry` it selects the release to resolve;
    /// with `--lock` it defaults to the lock's only environment (required when
    /// the lock declares several).
    env: Option<String>,
    /// Registry root URL to resolve and pull the lock from.
    #[arg(long, conflicts_with = "lock")]
    registry: Option<String>,
    /// Build from a local lock file instead of a registry release. The image's
    /// `org.nepenthe.label` is the file's stem.
    #[arg(long, conflicts_with = "registry")]
    lock: Option<PathBuf>,
    /// Target platform (defaults to the current platform).
    #[arg(long)]
    platform: Option<String>,
    /// Python axis value (e.g. `3.11`), if the environment fans out over python.
    #[arg(long)]
    python: Option<String>,
    /// Variant axis value (e.g. `cpu`/`gpu`), if any.
    #[arg(long)]
    variant: Option<String>,
    /// Version label to resolve, when resolving from a registry.
    #[arg(long, default_value = "latest", conflicts_with = "lock")]
    label: String,
    #[command(flatten)]
    patch_flags: PatchFlags,
    /// Image format to build.
    #[arg(long, value_enum, default_value_t = ImageFormat::Sif)]
    format: ImageFormat,
    /// Output SIF path (required for `--format sif`), e.g. `app.sif`.
    #[arg(long)]
    output: Option<PathBuf>,
    /// Image tag (required for `--format oci`), e.g. `app:1.0.0`.
    #[arg(long)]
    tag: Option<String>,
    /// Base to bootstrap from: a Docker/OCI ref (default), or
    /// `localimage:<path.sif>` to layer on an existing SIF (SIF format only).
    /// Must provide glibc + `/bin/sh`.
    #[arg(long, default_value_t = crate::image::DEFAULT_BASE_IMAGE.to_string())]
    base: String,
    /// Lazy image (SIF only): don't bake the env in; bind it at run time.
    #[arg(long)]
    lazy: bool,
    /// Host prefix to materialize into (defaults to a temporary directory, or a
    /// cache dir with `--lazy`).
    #[arg(long)]
    prefix: Option<PathBuf>,
    /// The environment's path inside the image. Defaults to
    /// `/opt/nepenthe/<env>`; with `--prefix` or `--lazy`, to the host prefix.
    #[arg(long)]
    image_prefix: Option<PathBuf>,
    /// Write nepenthe's environment identity activation script (on by default).
    /// The image also exports its variables unless this is off.
    #[arg(long, default_value = "on", value_parser = clap::builder::BoolishValueParser::new(), action = clap::ArgAction::Set)]
    activation_script: bool,
    /// Set an environment variable in the image (repeatable). Overrides the
    /// environment's own activation variables.
    #[arg(long = "env", id = "image_env", value_name = "KEY=VALUE", value_parser = parse_env_assignment)]
    image_env: Vec<(String, String)>,
    /// Run the image as this user (OCI only), who also owns the environment. Use
    /// `user:group` to set the group. The base image must provide it.
    #[arg(long)]
    user: Option<String>,
}

/// Parse a `KEY=VALUE` assignment.
fn parse_env_assignment(value: &str) -> Result<(String, String), String> {
    match value.split_once('=') {
        Some((key, val)) if !key.is_empty() => Ok((key.to_string(), val.to_string())),
        _ => Err(format!("expected KEY=VALUE, got `{value}`")),
    }
}

#[derive(Subcommand)]
enum CacheCommand {
    /// Show the package cache location, or remove it with `--all`.
    Clean {
        /// Delete the entire package cache.
        #[arg(long)]
        all: bool,
    },
}

type CliResult = Result<(), Box<dyn std::error::Error>>;

/// Run the full `nepenthe` CLI (also used for the `np` alias). Parses arguments
/// from the process, dispatches the chosen command, and returns a process exit
/// code.
pub fn run() -> ExitCode {
    dispatch(Cli::parse())
}

/// Run the `npb` shortcut binary, equivalent to `nepenthe build`.
pub fn run_build() -> ExitCode {
    let runtime = match build_runtime() {
        Ok(rt) => rt,
        Err(code) => return code,
    };
    finish(runtime.block_on(build(NpbCli::parse().args)))
}

/// Entry point for the single multicall binary. Chooses behaviour from the
/// invoked program name (argv[0]): a name of `npb` runs [`run_build`], every
/// other name (`nepenthe`, `np`, or anything else) runs the full [`run`] CLI.
pub fn run_multicall() -> ExitCode {
    let arg0 = std::env::args().next().unwrap_or_default();
    if selects_build(&arg0) {
        run_build()
    } else {
        run()
    }
}

/// Whether an invoked program name (argv[0], possibly a full path) selects the
/// `nepenthe build` shortcut — i.e. its file stem is `npb`.
fn selects_build(arg0: &str) -> bool {
    std::path::Path::new(arg0)
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| stem == "npb")
}

fn dispatch(cli: Cli) -> ExitCode {
    let runtime = match build_runtime() {
        Ok(rt) => rt,
        Err(code) => return code,
    };
    runtime.block_on(async {
        let result = match cli.command {
            None => {
                println!(
                    "nepenthe {} (core {})",
                    env!("CARGO_PKG_VERSION"),
                    crate::version()
                );
                Ok(())
            }
            Some(command) => run_command(command).await,
        };
        finish(result)
    })
}

fn build_runtime() -> Result<tokio::runtime::Runtime, ExitCode> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| {
            eprintln!("error: failed to start async runtime: {e}");
            ExitCode::FAILURE
        })
}

fn finish(result: CliResult) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run_command(command: Command) -> CliResult {
    match command {
        Command::Build(args) => build(args).await,
        Command::Create(args) => create(args).await,
        Command::Pull(args) => pull(args),
        Command::Export(args) => export(args),
        Command::Manifest(args) => manifest(args),
        Command::Publish(args) => publish(args),
        Command::Show(args) => show(args),
        Command::Diff(args) => diff(args),
        Command::Status(args) => status(args),
        Command::Remove(args) => remove(args),
        Command::Activate(args) => activate(args),
        Command::Pack(args) => pack(args).await,
        Command::Unpack(args) => unpack(args).await,
        Command::Sync(args) => sync(args).await,
        Command::Check(args) => check(args).await,
        Command::Run(args) => run_env(args).await,
        Command::Try(args) => try_solve(args).await,
        Command::Shell(args) => shell(args).await,
        Command::List(args) => list(args),
        Command::DiffVersions(args) => diff_versions(args),
        Command::Compose(args) => compose(args).await,
        Command::License(args) => license(args),
        Command::Sbom(args) => sbom(args),
        Command::Verify(args) => verify(args),
        Command::Patch(args) => patch(args).await,
        Command::Patches(command) => patches(command).await,
        Command::Image(ImageCommand::Build(args)) => image_build(args).await,
        Command::Cache(CacheCommand::Clean { all }) => cache_clean(all),
    }
}

async fn build(args: BuildArgs) -> CliResult {
    let channel_priority: crate::solve::ChannelPriorityMode = args.channel_priority.parse()?;
    let request = crate::producer::BuildRequest {
        manifest: args.manifest,
        overrides: args.overrides,
        environment: args.env,
        output_dir: args.output_dir,
        registry: args.registry,
        version: args.version,
        channel_priority,
        exclude_newer: args.exclude_newer,
        python: args.python,
        variant: args.variant,
    };

    let cells = crate::producer::build(&request).await?;
    for cell in &cells {
        if let Some(path) = &cell.lock_path {
            println!(
                "wrote {} ({} platforms)",
                path.display(),
                cell.platforms.len()
            );
        }
        for release in &cell.releases {
            println!(
                "published {} {} on {} → {}",
                release.environment, release.version, release.platform, release.lock
            );
        }
    }

    Ok(())
}

async fn create(args: CreateArgs) -> CliResult {
    let platform = args
        .platform
        .clone()
        .unwrap_or_else(|| Platform::current().to_string());
    let link_scripts = install::LinkScripts::from(args.link_scripts);
    let patches = args
        .patch_flags
        .choice(crate::patch::PatchChoice::RegistryDefault);

    let summary = if let Some(lock_path) = &args.lock {
        // No registry, no solve: install exactly the packages the lock pins,
        // fetched from their own channel URLs.
        let bytes = std::fs::read(lock_path)?;
        let environment = match &args.env {
            Some(env) => env.clone(),
            None => install::sole_environment(&install::parse_lock(&bytes)?)?,
        };
        install::create_from_lock(
            bytes,
            &environment,
            &platform,
            args.python.as_deref(),
            args.variant.as_deref(),
            &args.prefix,
            None,
            link_scripts,
            args.activation_script,
            &patches,
        )
        .await?
    } else {
        let registry_url = args
            .registry
            .clone()
            .ok_or("pass --lock <file>, or --registry <url> with an environment name")?;
        let env = args
            .env
            .clone()
            .ok_or("pass an environment name to resolve from --registry")?;
        let registry = Registry::new(SpecStore::new(), registry_url);
        let mut coords = Coordinates::new(env, platform.clone());
        if let Some(py) = &args.python {
            coords = coords.with_python(py.clone());
        }
        if let Some(v) = &args.variant {
            coords = coords.with_variant(v.clone());
        }
        let label = Label::parse(&args.label);
        install::create_with_activation_script(
            &registry,
            &coords,
            &label,
            &args.prefix,
            link_scripts,
            args.activation_script,
            &patches,
        )
        .await?
    };

    print_patch_report(summary.patches.as_ref());
    println!(
        "created {} ({}) at {} — {} packages",
        summary.environment,
        summary.platform,
        summary.prefix.display(),
        summary.packages.len()
    );
    Ok(())
}

/// Print what applying a patch set did to stderr: the applied entries,
/// warnings, and failed entries.
fn print_patch_report(report: Option<&crate::patch::PatchReport>) {
    for line in report
        .into_iter()
        .flat_map(crate::patch::PatchReport::stderr_lines)
    {
        eprintln!("{line}");
    }
}

fn pull(args: PullArgs) -> CliResult {
    let registry = args.coords.build_registry();
    let coords = args.coords.coordinates();
    let label = Label::parse(&args.label);
    let bytes = registry.pull(&coords, &label)?;
    note_unpatched(&registry);
    std::fs::write(&args.output, &bytes)?;
    println!("pulled {} bytes to {}", bytes.len(), args.output.display());
    Ok(())
}

/// Tell the user a lock handed out as published misses the registry's
/// default patch set.
fn note_unpatched(registry: &Registry) {
    if let Some(note) = unpatched_note(registry) {
        eprintln!("{note}");
    }
}

/// The note for [`note_unpatched`]. Best-effort: a registry whose default set
/// can't be used, or is empty, gets no note.
fn unpatched_note(registry: &Registry) -> Option<String> {
    let (set, _) = crate::patch::load_patch_choice(
        &crate::patch::PatchChoice::RegistryDefault,
        Some(registry),
    )
    .ok()?;
    let set = set.filter(|set| !set.file.patches.is_empty())?;
    Some(format!(
        "note: registry has a default patch set ({}); this lock is unpatched — install commands apply it",
        set.address
    ))
}

fn export(args: ExportArgs) -> CliResult {
    let platform = args
        .platform
        .clone()
        .unwrap_or_else(|| Platform::current().to_string());

    // Source the lock from a local file or a registry release.
    let bytes = if let Some(lock_path) = &args.lock {
        std::fs::read(lock_path)?
    } else if let Some(registry_url) = &args.registry {
        let registry = Registry::new(SpecStore::new(), registry_url.clone());
        let mut coords = Coordinates::new(args.env.clone(), platform.clone());
        if let Some(py) = &args.python {
            coords = coords.with_python(py.clone());
        }
        if let Some(v) = &args.variant {
            coords = coords.with_variant(v.clone());
        }
        let label = Label::parse(&args.label);
        let bytes = registry.pull(&coords, &label)?;
        note_unpatched(&registry);
        bytes
    } else {
        return Err("pass --lock <file>, or --registry <url>".into());
    };

    let lock = install::parse_lock(&bytes)?;
    let records = install::lock_records(&lock, &args.env, &platform)?;
    let spec = crate::export::to_explicit_records(&records);

    match &args.output {
        Some(path) => {
            std::fs::write(path, spec.as_bytes())?;
            eprintln!(
                "wrote @EXPLICIT spec ({} packages) → {}",
                records.len(),
                path.display()
            );
        }
        None => print!("{spec}"),
    }
    Ok(())
}

fn manifest(args: ManifestArgs) -> CliResult {
    // Recover the manifest from either source: a lock file's embedded band
    // (portable, no registry) or a registry release's sidecar.
    let (yaml, source) = if let Some(lock_path) = &args.lock {
        let bytes = std::fs::read(lock_path)?;
        let yaml =
            crate::embed::extract_manifest(&bytes)?.ok_or("lock has no embedded manifest band")?;
        (yaml, format!("embedded band in {}", lock_path.display()))
    } else if let (Some(env), Some(registry_url)) = (&args.env, &args.registry) {
        let registry = Registry::new(SpecStore::new(), registry_url.clone());
        let platform = args
            .platform
            .clone()
            .unwrap_or_else(|| Platform::current().to_string());
        let mut coords = Coordinates::new(env.clone(), platform);
        if let Some(py) = &args.python {
            coords = coords.with_python(py.clone());
        }
        if let Some(v) = &args.variant {
            coords = coords.with_variant(v.clone());
        }
        let label = Label::parse(&args.label);
        // Prefer the lock's embedded band, fall back to the registry sidecar.
        let lock_bytes = registry.pull(&coords, &label)?;
        match crate::embed::extract_manifest(&lock_bytes)? {
            Some(yaml) => (yaml, "embedded band in the published lock".to_string()),
            None => {
                let bytes = registry
                    .pull_manifest(&coords, &label)?
                    .ok_or("release has no manifest (no embedded band and no sidecar)")?;
                let yaml = String::from_utf8(bytes)
                    .map_err(|e| format!("manifest is not valid UTF-8: {e}"))?;
                (yaml, "registry sidecar".to_string())
            }
        }
    } else {
        return Err("pass --lock <file>, or --env <name> --registry <url>".into());
    };

    match &args.output {
        Some(path) => {
            std::fs::write(path, yaml.as_bytes())?;
            eprintln!("recovered manifest ({source}) → {}", path.display());
        }
        None => print!("{yaml}"),
    }
    Ok(())
}

fn sbom(args: SbomArgs) -> CliResult {
    // Load the lock bytes from either source: a local file, or a registry
    // release resolved by coordinates + label.
    let lock_bytes = if let Some(lock_path) = &args.lock {
        std::fs::read(lock_path)?
    } else if let (Some(env), Some(registry_url)) = (&args.env, &args.registry) {
        let registry = Registry::new(SpecStore::new(), registry_url.clone());
        let platform = args
            .platform
            .clone()
            .unwrap_or_else(|| Platform::current().to_string());
        let mut coords = Coordinates::new(env.clone(), platform);
        if let Some(py) = &args.python {
            coords = coords.with_python(py.clone());
        }
        if let Some(v) = &args.variant {
            coords = coords.with_variant(v.clone());
        }
        let label = Label::parse(&args.label);
        registry.pull(&coords, &label)?
    } else {
        return Err("pass --lock <file>, or --env <name> --registry <url>".into());
    };

    let lock = install::parse_lock(&lock_bytes)?;
    let json = crate::sbom::to_cyclonedx(&lock)?;

    match &args.output {
        Some(path) => {
            std::fs::write(path, json.as_bytes())?;
            eprintln!("wrote SBOM → {}", path.display());
        }
        None => println!("{json}"),
    }
    Ok(())
}

fn license(args: LicenseArgs) -> CliResult {
    // Load the lock bytes from either source: a local file, or a registry
    // release resolved by coordinates + label.
    let lock_bytes = if let Some(lock_path) = &args.lock {
        std::fs::read(lock_path)?
    } else if let (Some(env), Some(registry_url)) = (&args.env, &args.registry) {
        let registry = Registry::new(SpecStore::new(), registry_url.clone());
        let platform = args
            .platform
            .clone()
            .unwrap_or_else(|| Platform::current().to_string());
        let mut coords = Coordinates::new(env.clone(), platform);
        if let Some(py) = &args.python {
            coords = coords.with_python(py.clone());
        }
        if let Some(v) = &args.variant {
            coords = coords.with_variant(v.clone());
        }
        let label = Label::parse(&args.label);
        registry.pull(&coords, &label)?
    } else {
        return Err("pass --lock <file>, or --env <name> --registry <url>".into());
    };

    let lock = install::parse_lock(&lock_bytes)?;
    let by_license = crate::license::collect(&lock)?;
    print!("{}", crate::license::render_text(&by_license));

    let flagged = crate::license::flagged(&by_license, &args.deny);
    if !flagged.is_empty() {
        eprintln!("\ndenied licenses found:");
        for (license, pkg) in &flagged {
            eprintln!("  {pkg} ({license})");
        }
        return Err(format!(
            "{} package(s) violate the license deny policy",
            flagged.len()
        )
        .into());
    }
    Ok(())
}

fn verify(args: VerifyArgs) -> CliResult {
    use crate::registry::content_address;

    // Local mode: re-derive a lock file's content address, optionally checking
    // it against an expected `sha256-<hex>`.
    if let Some(lock_path) = &args.lock {
        let bytes = std::fs::read(lock_path)?;
        let address = content_address(&bytes);
        println!("lock {} → {address}", lock_path.display());
        if crate::embed::extract_manifest(&bytes)?.is_some() {
            println!("  embedded manifest band: present");
        }
        if let Some(expected) = &args.expect {
            if expected == &address {
                println!("  content address: OK (matches --expect)");
            } else {
                return Err(format!(
                    "content address mismatch: expected {expected}, computed {address}"
                )
                .into());
            }
        }
        return Ok(());
    }

    // Registry mode: resolve the release, then re-derive and check the content
    // address of its lock (and manifest) against what the index records.
    let (Some(env), Some(registry_url)) = (&args.env, &args.registry) else {
        return Err("pass --lock <file>, or --env <name> --registry <url>".into());
    };
    let registry = Registry::new(SpecStore::new(), registry_url.clone());
    let platform = args
        .platform
        .clone()
        .unwrap_or_else(|| Platform::current().to_string());
    let mut coords = Coordinates::new(env.clone(), platform);
    if let Some(py) = &args.python {
        coords = coords.with_python(py.clone());
    }
    if let Some(v) = &args.variant {
        coords = coords.with_variant(v.clone());
    }
    let label = Label::parse(&args.label);

    let release = registry.resolve(&coords, &label)?;
    println!(
        "release {} {} on {}",
        release.environment, release.version, release.platform
    );

    // `pull` re-derives the lock's content address and rejects a mismatch, so a
    // successful pull is a verified lock.
    registry.pull(&coords, &label)?;
    println!("  lock {}: OK", release.lock);

    // A published lock relies on a manifest sidecar (the embedded band is
    // stripped on publish); verify the sidecar's content address too.
    if let Some(manifest_addr) = &release.manifest {
        registry.pull_manifest(&coords, &label)?;
        println!("  manifest {manifest_addr}: OK");
    }

    println!("verified");
    Ok(())
}

fn publish(args: PublishArgs) -> CliResult {
    let registry = args.coords.build_registry();
    let coords = args.coords.coordinates();
    let bytes = std::fs::read(&args.lock)?;
    // Validate the lock parses and actually contains the target
    // environment/platform before creating an immutable release.
    let lock = install::parse_lock(&bytes)?;
    install::lock_records(&lock, &coords.environment, &coords.platform)?;
    let release = registry.publish(&coords, &args.version, &bytes)?;
    println!(
        "published {} {} on {} → {}",
        release.environment, release.version, release.platform, release.lock
    );
    Ok(())
}

fn show(args: ShowArgs) -> CliResult {
    let registry = args.coords.build_registry();
    let coords = args.coords.coordinates();
    let label = Label::parse(&args.label);
    let release = registry.resolve(&coords, &label)?;
    println!("environment: {}", release.environment);
    println!("platform:    {}", release.platform);
    if let Some(py) = &release.python {
        println!("python:      {py}");
    }
    if let Some(v) = &release.variant {
        println!("variant:     {v}");
    }
    println!("version:     {}", release.version);
    println!("lock:        {}", release.lock);
    println!("created:     {}", release.created);
    Ok(())
}

fn diff(args: DiffArgs) -> CliResult {
    let platform = args
        .platform
        .unwrap_or_else(|| Platform::current().to_string());
    let bytes = std::fs::read(&args.lock)?;
    let lock = install::parse_lock(&bytes)?;
    let d = install::diff(&lock, &args.env, &platform, &args.prefix)?;
    if d.is_empty() {
        println!("up to date — prefix matches the lock");
        return Ok(());
    }
    for p in &d.added {
        println!("+ {p}");
    }
    for p in &d.removed {
        println!("- {p}");
    }
    for (have, want) in &d.changed {
        println!("~ {have} -> {want}");
    }
    Ok(())
}

fn status(args: StatusArgs) -> CliResult {
    let st = install::status(&args.prefix)?;
    if !st.exists {
        println!("{} — not an environment", st.prefix.display());
        return Ok(());
    }
    println!("{} — {} packages", st.prefix.display(), st.packages.len());
    for p in &st.packages {
        println!("  {p}");
    }
    if let Some(record) = &st.patches {
        println!("patches: {}", record.patch_set);
        let applied = if record.applied.is_empty() {
            "none".to_string()
        } else {
            record.applied.join(", ")
        };
        println!("  applied: {applied}");
        if record.failed.is_empty() {
            println!("  failed: none");
        }
        for failed in &record.failed {
            println!(
                "  failed: {} on {}: {}",
                failed.id, failed.platform, failed.reason
            );
        }
    }
    Ok(())
}

fn remove(args: RemoveArgs) -> CliResult {
    install::remove_prefix(&args.prefix, args.force)?;
    println!("removed {}", args.prefix.display());
    Ok(())
}

fn activate(args: ActivateArgs) -> CliResult {
    let platform = args
        .platform
        .unwrap_or_else(|| Platform::current().to_string());
    let script = install::activation_script_for(&args.prefix, args.shell.as_deref(), &platform)?;
    print!("{script}");
    Ok(())
}

async fn pack(args: PackArgs) -> CliResult {
    let lock_bytes = std::fs::read(&args.lock)?;
    let summary = crate::pack::pack(&lock_bytes, &args.env, &args.platform, &args.output).await?;
    println!(
        "packed {} ({}) — {} packages, {:.1} MiB → {}",
        summary.environment,
        summary.platforms.join(", "),
        summary.packages,
        summary.bytes as f64 / (1024.0 * 1024.0),
        summary.output.display()
    );
    Ok(())
}

async fn unpack(args: UnpackArgs) -> CliResult {
    let summary = crate::pack::install_pack_with_activation_script(
        &args.pack,
        args.env.as_deref(),
        args.platform.as_deref(),
        &args.prefix,
        args.stage_dir.as_deref(),
        install::LinkScripts::from(args.link_scripts),
        args.activation_script,
    )
    .await?;
    println!(
        "installed {} ({}) at {} — {} packages",
        summary.environment,
        summary.platform,
        summary.prefix.display(),
        summary.packages.len()
    );
    Ok(())
}

async fn sync(args: SyncArgs) -> CliResult {
    let project = crate::project::read(&args.project)?;
    let summary = crate::project::sync_with_activation_script(
        &project,
        install::LinkScripts::from(args.link_scripts),
        args.activation_script,
        &args.patch_flags.choice(project.patch_choice()),
    )
    .await?;
    print_patch_report(summary.patches.as_ref());
    println!(
        "synced {} ({}) at {} — {} packages",
        summary.environment,
        summary.platform,
        summary.prefix.display(),
        summary.packages.len()
    );
    Ok(())
}

async fn check(args: CheckArgs) -> CliResult {
    use crate::project::DependencyStatus;

    let project = crate::project::read(&args.project)?;
    let report = crate::project::check(&project, args.platform.as_deref()).await?;

    if report.dependencies.is_empty() {
        println!("no [project.dependencies] to check");
        return Ok(());
    }

    for dep in &report.dependencies {
        match &dep.status {
            DependencyStatus::Satisfied { found, .. } => {
                println!("  [ok]       {} (env pins {found})", dep.requirement)
            }
            DependencyStatus::Conflict {
                specifier, found, ..
            } => println!(
                "  [conflict] {} — env pins {found} (needs {specifier})",
                dep.requirement
            ),
            DependencyStatus::Missing { .. } => {
                println!("  [missing]  {} — not in env", dep.requirement)
            }
            DependencyStatus::Skipped { reason } => {
                println!("  [skip]     {} — {reason}", dep.requirement)
            }
        }
    }

    println!(
        "{} ok, {} conflict, {} missing, {} skipped",
        report.satisfied(),
        report.conflicts(),
        report.missing(),
        report.skipped()
    );

    if report.has_conflicts() {
        return Err(format!(
            "{} dependency conflict(s) with the environment",
            report.conflicts()
        )
        .into());
    }
    Ok(())
}

async fn run_env(args: RunArgs) -> CliResult {
    use crate::run::RunConfig;

    let config_path = args
        .config
        .unwrap_or_else(|| PathBuf::from("pyproject.toml"));
    let mut config = if config_path.extension().and_then(|e| e.to_str()) == Some("toml") {
        RunConfig::from_pyproject(&config_path)?
    } else {
        RunConfig::from_inline_script(&config_path)?
            .ok_or("script has no inline `# /// nepenthe` block")?
    };

    config.overlay_conda.extend(args.with);
    config.overlay_pip.extend(args.with_pip);
    if args.image {
        config.use_image = true;
    }
    if let Some(base) = args.base {
        config.image_base = Some(base);
    }
    if args.lazy {
        config.image_lazy = true;
    }
    if args.writable {
        config.image_writable = true;
    }
    if let Some(overlay) = args.overlay_image {
        config.image_overlay = Some(overlay);
    }
    if args.clone {
        config.use_clone = true;
    }
    config.patches = args.patch_flags.choice(config.patches);
    // A trailing command (after `--`) fully overrides the config's command.
    if !args.command.is_empty() {
        config.command = args.command;
    }

    let summary =
        crate::run::run_with_activation_script(&config, &[], args.activation_script).await?;
    if let Some(dest) = args.emit_overlay_lock {
        match &summary.overlay_lock {
            Some(src) => {
                std::fs::copy(src, &dest)?;
                eprintln!("wrote overlay lock to {}", dest.display());
            }
            None => {
                return Err(
                    "no overlay to lock (add --with / --with-pip or a config overlay)".into(),
                )
            }
        }
    }
    let location = summary
        .image
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| summary.prefix.display().to_string());
    eprintln!(
        "ran {} ({}, {} conda + {} pip overlay) in {}",
        config.environment,
        summary.platform,
        summary.overlay_packages,
        summary.pip_overlay,
        location
    );
    if !summary.status.success() {
        std::process::exit(summary.status.code().unwrap_or(1));
    }
    Ok(())
}

async fn try_solve(args: TryArgs) -> CliResult {
    use crate::manifest::{Manifest, Selector};
    use crate::solve::ChannelSettings;

    let yaml = recover_manifest_yaml(
        args.lock.as_deref(),
        args.env.as_deref(),
        args.registry.as_deref(),
        args.platform.as_deref(),
        args.python.as_deref(),
        args.variant.as_deref(),
        &args.label,
    )?;
    let manifest = Manifest::from_yaml_str(&yaml)?;
    let environment = args
        .environment
        .clone()
        .or_else(|| args.env.clone())
        .ok_or("pass --environment (the env name within the manifest)")?;

    let mut specs = args.with.clone();
    if let Some(project) = &args.project {
        let deps = crate::project::read_dependencies(project)?;
        let overrides = crate::project::read_name_overrides(project)?;
        specs.extend(crate::project::requirements_to_conda_specs(
            &deps, &overrides,
        ));
    }
    if specs.is_empty() {
        return Err("nothing to try: pass --with <spec> and/or --project <pyproject.toml>".into());
    }

    let selector = Selector {
        variant: args.variant.clone(),
        python: args.python.clone(),
    };
    let settings = ChannelSettings::from_manifest(&manifest);
    let priority: crate::solve::ChannelPriorityMode = args.channel_priority.parse()?;

    println!("trial-solving '{environment}' with: {}", specs.join(", "));
    match crate::producer::trial_solve(
        &manifest,
        &environment,
        &selector,
        &specs,
        &settings,
        priority,
        args.platform.as_deref(),
        args.exclude_newer.clone(),
    )
    .await
    {
        Ok(outcome) => {
            println!(
                "ok — '{environment}' solves on {} with the added requirements",
                outcome.platform
            );
            let wanted: std::collections::BTreeSet<&str> = specs
                .iter()
                .map(|s| s.split_whitespace().next().unwrap_or(s))
                .collect();
            for package in &outcome.packages {
                if wanted.contains(package.name.as_str()) {
                    println!("  {} {}", package.name, package.version);
                }
            }
            Ok(())
        }
        Err(e) => Err(format!("unsatisfiable: {e}").into()),
    }
}

async fn shell(args: ShellArgs) -> CliResult {
    let registry = args.coords.build_registry();
    let coords = args.coords.coordinates();
    let label = Label::parse(&args.label);

    let patches = args
        .patch_flags
        .choice(crate::patch::PatchChoice::RegistryDefault);

    let prefix = match args.prefix {
        Some(p) => p,
        None => {
            let (loaded, _) = crate::patch::load_patch_choice(&patches, Some(&registry))?;
            cache_env_prefix(&coords, loaded.as_ref().map(|l| l.address.as_str()))?
        }
    };
    if !prefix.join("conda-meta").is_dir() {
        let summary = install::create_with_activation_script(
            &registry,
            &coords,
            &label,
            &prefix,
            install::LinkScripts::Skip,
            args.activation_script,
            &patches,
        )
        .await?;
        print_patch_report(summary.patches.as_ref());
    } else {
        install::ensure_activation_script(
            &prefix,
            &coords.environment,
            &coords.platform,
            args.activation_script,
        )?;
    }

    let shell_program = args
        .shell
        .or_else(|| std::env::var("SHELL").ok())
        .unwrap_or_else(|| "bash".to_string());
    eprintln!(
        "entering {} ({}) at {} — exit the shell to leave",
        coords.environment,
        coords.platform,
        prefix.display()
    );
    let status = install::exec_in_prefix(
        &prefix,
        &coords.platform,
        std::ffi::OsStr::new(&shell_program),
        &[],
        &[],
    )?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

/// Where `image build` takes its environment from.
enum ImageSource {
    Registry(Registry),
    /// A local lock's bytes, and the text of its `org.nepenthe.label`.
    Lock(Vec<u8>, String),
}

async fn image_build(args: ImageBuildArgs) -> CliResult {
    let patches = args
        .patch_flags
        .choice(crate::patch::PatchChoice::RegistryDefault);
    let (source, environment) = if let Some(lock_path) = &args.lock {
        let bytes = std::fs::read(lock_path)?;
        let environment = match &args.env {
            Some(env) => env.clone(),
            None => install::sole_environment(&install::parse_lock(&bytes)?)?,
        };
        let label_text = lock_path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "lock".to_string());
        (ImageSource::Lock(bytes, label_text), environment)
    } else {
        let registry_url = args
            .registry
            .clone()
            .ok_or("pass --lock <file>, or --registry <url> with an environment name")?;
        let environment = args
            .env
            .clone()
            .ok_or("pass an environment name to resolve from --registry")?;
        let registry = Registry::new(SpecStore::new(), registry_url);
        (ImageSource::Registry(registry), environment)
    };
    let platform = args
        .platform
        .clone()
        .unwrap_or_else(|| Platform::current().to_string());
    let mut coords = Coordinates::new(environment, platform);
    if let Some(py) = &args.python {
        coords = coords.with_python(py.clone());
    }
    if let Some(v) = &args.variant {
        coords = coords.with_variant(v.clone());
    }
    let mut staging = None;
    let (prefix, image_prefix) = match (args.prefix, args.image_prefix) {
        (Some(prefix), image_prefix) => (prefix, image_prefix),
        (None, None) if args.lazy => match &source {
            // The lazy cache is keyed by registry coordinates, which a lock lacks.
            ImageSource::Lock(..) => return Err("`--lazy --lock` needs `--prefix`".into()),
            ImageSource::Registry(registry) => {
                let (loaded, _) = crate::patch::load_patch_choice(&patches, Some(registry))?;
                let address = loaded.as_ref().map(|l| l.address.as_str());
                (cache_env_prefix(&coords, address)?, None)
            }
        },
        (None, image_prefix) => {
            let dir = StagingDir::new(&coords)?;
            let prefix = dir.0.clone();
            staging = Some(dir);
            let image_prefix = image_prefix
                .unwrap_or_else(|| crate::image::default_image_prefix(&coords.environment));
            (prefix, Some(image_prefix))
        }
    };
    let target = match args.format {
        ImageFormat::Sif => {
            if args.user.is_some() {
                return Err("--user is only supported for --format oci".into());
            }
            let output = args
                .output
                .ok_or("`--output <file>` is required for --format sif")?;
            crate::image::ImageTarget::Sif {
                output,
                lazy: args.lazy,
            }
        }
        ImageFormat::Oci => {
            if args.lazy {
                return Err("--lazy is only supported for --format sif".into());
            }
            if args.base.starts_with("localimage:") {
                return Err(
                    "`localimage:` bases are only supported for --format sif; for OCI, pass an image tag as --base".into(),
                );
            }
            let tag = args
                .tag
                .ok_or("`--tag <name:tag>` is required for --format oci")?;
            crate::image::ImageTarget::Oci { tag }
        }
    };
    let extra = crate::image::ImageConfig {
        env: args.image_env,
        activate: true,
        user: args.user,
        prefix: image_prefix,
        patches: None,
    };
    let summary = match &source {
        ImageSource::Registry(registry) => {
            crate::image::build_with_activation_script(
                registry,
                &coords,
                &Label::parse(&args.label),
                &args.base,
                &prefix,
                &target,
                &args.label,
                args.activation_script,
                &extra,
                &patches,
            )
            .await?
        }
        ImageSource::Lock(bytes, label_text) => {
            crate::image::build_from_lock(
                bytes,
                &coords.environment,
                &coords.platform,
                coords.python.as_deref(),
                coords.variant.as_deref(),
                &args.base,
                &prefix,
                &target,
                label_text,
                args.activation_script,
                &extra,
                &patches,
            )
            .await?
        }
    };
    drop(staging);
    print_patch_report(summary.patches.as_ref());
    eprintln!(
        "built image for {} ({}) at {} → {}",
        coords.environment,
        summary.platform,
        summary.image_prefix.display(),
        summary.artifact
    );
    Ok(())
}

/// A fresh host prefix for one image build, removed afterwards.
struct StagingDir(PathBuf);

impl StagingDir {
    fn new(coords: &Coordinates) -> Result<Self, Box<dyn std::error::Error>> {
        let cached = cache_env_prefix(coords, None)?;
        let name = cached
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| coords.environment.clone());
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let root = cached
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(std::env::temp_dir)
            .join("nepenthe-image");
        Ok(Self(
            root.join(format!("{name}-{}-{nonce}", std::process::id())),
        ))
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn list(args: ListArgs) -> CliResult {
    let registry = Registry::new(SpecStore::new(), args.registry);
    let index = registry.load_index()?;
    let environments = match &args.env {
        Some(env) => vec![env.clone()],
        None => index.environments(),
    };
    if environments.is_empty() {
        println!("registry is empty");
        return Ok(());
    }
    for environment in environments {
        let releases = index.releases_of(&environment);
        if releases.is_empty() {
            continue;
        }
        println!("{environment}");
        for release in releases {
            let mut axes = vec![release.platform.clone()];
            if let Some(py) = &release.python {
                axes.push(format!("py{py}"));
            }
            if let Some(variant) = &release.variant {
                axes.push(variant.clone());
            }
            println!("  {} [{}]", release.version, axes.join(", "));
        }
    }
    Ok(())
}

fn diff_versions(args: DiffVersionsArgs) -> CliResult {
    let registry = args.coords.build_registry();
    let coords = args.coords.coordinates();
    let env = &coords.environment;
    let platform = &coords.platform;

    let from_bytes = registry.pull(&coords, &Label::parse(&args.from))?;
    let to_bytes = registry.pull(&coords, &Label::parse(&args.to))?;
    let from_lock = install::parse_lock(&from_bytes)?;
    let to_lock = install::parse_lock(&to_bytes)?;
    let from_pkgs = install::lock_packages(&from_lock, env, platform)?;
    let to_pkgs = install::lock_packages(&to_lock, env, platform)?;

    // `diff_packages(desired, installed)`: desired = the newer (`to`) set,
    // installed = the older (`from`) set — so `added` are packages new in `to`.
    let d = install::diff_packages(&to_pkgs, &from_pkgs);
    if d.is_empty() {
        println!(
            "{env}: {} and {} are identical on {platform}",
            args.from, args.to
        );
        return Ok(());
    }
    println!("{env}: {} → {} ({platform})", args.from, args.to);
    for line in d.version_lines() {
        println!("{line}");
    }
    Ok(())
}

async fn compose(args: ComposeArgs) -> CliResult {
    if args.envs.len() < 2 {
        return Err("compose needs at least two --env inputs".into());
    }
    let registry = Registry::new(SpecStore::new(), args.registry);
    let platform = args
        .platform
        .clone()
        .unwrap_or_else(|| Platform::current().to_string());

    // Pull and parse each input's lock, paired with its environment name.
    let mut inputs: Vec<(rattler_lock::LockFile, String)> = Vec::with_capacity(args.envs.len());
    for spec in &args.envs {
        let (env, version) = match spec.split_once('@') {
            Some((env, version)) => (env.to_string(), version.to_string()),
            None => (spec.clone(), "latest".to_string()),
        };
        let mut coords = Coordinates::new(env.clone(), platform.clone());
        if let Some(py) = &args.python {
            coords = coords.with_python(py.clone());
        }
        if let Some(variant) = &args.variant {
            coords = coords.with_variant(variant.clone());
        }
        let bytes = registry.pull(&coords, &Label::parse(&version))?;
        let lock = install::parse_lock(&bytes)?;
        inputs.push((lock, env));
    }

    let composed = crate::export::compose_lockfiles(&inputs, &args.name)?;
    let rendered = composed.render_to_string()?;
    std::fs::write(&args.output, rendered)?;
    eprintln!(
        "composed {} into '{}' ({}) → {}",
        args.envs.join(" + "),
        args.name,
        platform,
        args.output.display()
    );
    Ok(())
}

async fn patch(args: PatchArgs) -> CliResult {
    use crate::patch::{self, PatchTarget};

    if !args.dry_run && args.output.is_none() && args.output_dir.is_none() && args.version.is_none()
    {
        return Err("pass --output, --output-dir, --version, or --dry-run".into());
    }
    let file = patch::load_patch_file(&args.patches)?;

    let target = match (&args.lock, &args.registry) {
        (Some(path), _) => PatchTarget::Lock {
            bytes: std::fs::read(path)?,
            environment: args.env.clone(),
        },
        (None, Some(url)) => PatchTarget::Release {
            registry: Registry::new(SpecStore::new(), url.clone()),
            environment: args.env.clone().ok_or("pass an environment")?,
            label: Label::parse(&args.label),
            platform: args
                .platform
                .clone()
                .unwrap_or_else(|| Platform::current().to_string()),
            python: args.python.clone(),
            variant: args.variant.clone(),
        },
        (None, None) => return Err("pass --registry or --lock".into()),
    };
    let patched = patch::patch_target(target, &file).await?;

    let report = patched.report();
    if let Some(line) = report.summary_line() {
        eprintln!("{line}");
    }
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }

    if args.dry_run {
        for (stem, lock) in &patched.cells {
            println!("{stem}");
            let base = patched.base_lock(stem)?;
            for (platform, diff) in patch::lock_diff(&patched.environment, &base, &lock.bytes)? {
                println!("  {platform}");
                if diff.is_empty() {
                    println!("    no changes");
                }
                for line in diff.version_lines() {
                    println!("    {line}");
                }
                for applied in lock
                    .report
                    .applied
                    .iter()
                    .filter(|a| a.platform == platform)
                {
                    println!("    applied {} ({})", applied.id, applied.mode);
                }
            }
        }
        return Ok(());
    }
    patched.ensure_applied()?;

    if let Some(path) = &args.output {
        if patched.cells.len() != 1 {
            return Err(format!(
                "--output needs exactly one cell, but {} has {}; use --output-dir",
                patched.target,
                patched.cells.len()
            )
            .into());
        }
        patched.write_output(path)?;
        println!("wrote {}", path.display());
    }
    if let Some(dir) = &args.output_dir {
        for path in patched.write_output_dir(dir)? {
            println!("wrote {}", path.display());
        }
    }
    if let Some(new_version) = &args.version {
        for release in patched.publish(new_version)? {
            println!(
                "published {} {} on {} → {}",
                release.environment, release.version, release.platform, release.lock
            );
        }
    }
    Ok(())
}

async fn patches(command: PatchesCommand) -> CliResult {
    use crate::patch::resolve_patch_file;
    use crate::solve::ChannelSettings;

    match command {
        PatchesCommand::Resolve {
            file,
            platforms,
            output,
        } => {
            let file = crate::patch::load_patch_file(&file)?;
            let resolved =
                resolve_patch_file(&file, &ChannelSettings::default(), &platforms).await?;
            std::fs::write(&output, resolved.to_yaml()?)?;
            println!("wrote {}", output.display());
        }
        PatchesCommand::Publish {
            file,
            registry,
            platforms,
        } => {
            let file = crate::patch::load_patch_file(&file)?;
            let resolved =
                resolve_patch_file(&file, &ChannelSettings::default(), &platforms).await?;
            resolved.validate_for_consumer()?;
            let registry = Registry::new(SpecStore::new(), registry);
            let entry = registry.publish_patch_set(resolved.to_yaml()?.as_bytes())?;
            println!("{}", entry.address);
        }
        PatchesCommand::Show { registry } => {
            let history = Registry::new(SpecStore::new(), registry).patch_set_history()?;
            if history.is_empty() {
                println!("no patch sets published");
            }
            let default = history.len().saturating_sub(1);
            for (i, entry) in history.iter().enumerate() {
                let mark = if i == default { '*' } else { ' ' };
                println!("{mark} {} {}", entry.address, entry.created);
            }
        }
    }
    Ok(())
}

/// Recover an environment's manifest YAML from a lock file's embedded band, or
/// from a registry release (band then sidecar). Shared by `manifest` and `try`.
fn recover_manifest_yaml(
    lock: Option<&std::path::Path>,
    env: Option<&str>,
    registry_url: Option<&str>,
    platform: Option<&str>,
    python: Option<&str>,
    variant: Option<&str>,
    label: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    if let Some(lock_path) = lock {
        let bytes = std::fs::read(lock_path)?;
        return crate::embed::extract_manifest(&bytes)?
            .ok_or_else(|| "lock has no embedded manifest band".into());
    }
    let (Some(env), Some(registry_url)) = (env, registry_url) else {
        return Err("pass --lock <file>, or --env <name> --registry <url>".into());
    };
    let registry = Registry::new(SpecStore::new(), registry_url.to_string());
    let platform = platform
        .map(str::to_string)
        .unwrap_or_else(|| Platform::current().to_string());
    let mut coords = Coordinates::new(env.to_string(), platform);
    if let Some(py) = python {
        coords = coords.with_python(py.to_string());
    }
    if let Some(v) = variant {
        coords = coords.with_variant(v.to_string());
    }
    let label = Label::parse(label);
    let lock_bytes = registry.pull(&coords, &label)?;
    if let Some(yaml) = crate::embed::extract_manifest(&lock_bytes)? {
        return Ok(yaml);
    }
    let bytes = registry
        .pull_manifest(&coords, &label)?
        .ok_or("release has no manifest (no embedded band and no sidecar)")?;
    String::from_utf8(bytes).map_err(|e| format!("manifest is not valid UTF-8: {e}").into())
}

/// A cache prefix for a published environment, keyed by its coordinates and
/// the address of the patch set it is installed with.
fn cache_env_prefix(
    coords: &Coordinates,
    patch_set: Option<&str>,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let cache = rattler_cache::default_cache_dir().map_err(|e| e.to_string())?;
    let mut name = format!("{}-{}", coords.environment, coords.platform);
    if let Some(py) = &coords.python {
        name.push_str(&format!("-py{py}"));
    }
    if let Some(variant) = &coords.variant {
        name.push('-');
        name.push_str(variant);
    }
    if let Some(address) = patch_set {
        let hex = address.strip_prefix("sha256-").unwrap_or(address);
        name.push_str("-p");
        name.push_str(hex.get(..12).unwrap_or(hex));
    }
    Ok(cache.join("nepenthe-env").join(name))
}

fn cache_clean(all: bool) -> CliResult {
    let cache_dir = rattler_cache::default_cache_dir().map_err(|e| e.to_string())?;
    let package_cache = cache_dir.join(rattler_cache::PACKAGE_CACHE_DIR);
    if all {
        if package_cache.exists() {
            std::fs::remove_dir_all(&package_cache)?;
            println!("removed package cache at {}", package_cache.display());
        } else {
            println!(
                "package cache is already empty ({})",
                package_cache.display()
            );
        }
    } else {
        println!("package cache: {}", package_cache.display());
        println!("run `nepenthe cache clean --all` to remove it");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATCH_BASE_LOCK: &str = "version: 7\nplatforms:\n- name: linux-64\nenvironments:\n  app:\n    channels:\n    - url: https://example.com/conda-forge\n    packages:\n      linux-64:\n      - conda: https://example.com/conda-forge/linux-64/orjson-3.11.4-py311_0.conda\n      - conda: https://example.com/conda-forge/linux-64/python-3.11.9-h_cp311.conda\n      - conda: https://example.com/conda-forge/linux-64/python_abi-3.11-4_cp311.conda\npackages:\n- conda: https://example.com/conda-forge/linux-64/orjson-3.11.4-py311_0.conda\n  depends:\n  - python_abi 3.11.* *_cp311\n- conda: https://example.com/conda-forge/linux-64/python-3.11.9-h_cp311.conda\n  build_number: 0\n- conda: https://example.com/conda-forge/linux-64/python_abi-3.11-4_cp311.conda\n  build_number: 0\n";

    const PATCH_RESOLVED: &str = "channels:\n- conda-forge\npatches:\n- id: orjson-meteorjson\n  upgrade:\n  - orjson ==3.13.0\n  mode: validate\n  exclude-newer: 2026-12-10T00:00:00Z\n  resolved:\n    linux-64:\n    - build: py311_1\n      build_number: 0\n      depends:\n      - python_abi 3.11.* *_cp311\n      name: orjson\n      subdir: linux-64\n      version: 3.13.0\n      fn: orjson-3.13.0-py311_1.conda\n      url: https://example.com/conda-forge/linux-64/orjson-3.13.0-py311_1.conda\n      channel: https://example.com/conda-forge\n";

    #[test]
    fn unpatched_note_only_for_a_nonempty_default() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("nepenthe-cli-note-{nonce}"));
        let registry = Registry::new(SpecStore::new(), format!("file://{}", root.display()));
        assert_eq!(unpatched_note(&registry), None);

        let entry = registry
            .publish_patch_set(PATCH_RESOLVED.as_bytes())
            .unwrap();
        let note = unpatched_note(&registry).unwrap();
        assert!(note.contains(&entry.address), "{note}");

        registry.publish_patch_set(b"patches: []\n").unwrap();
        assert_eq!(unpatched_note(&registry), None);

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn patch_output_needs_one_cell_with_the_cli_flag_names() {
        use clap::Parser;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("nepenthe-cli-patch-{nonce}"));
        std::fs::create_dir_all(&root).unwrap();
        let registry_url = format!("file://{}", root.join("registry").display());
        let registry = Registry::new(SpecStore::new(), registry_url.clone());
        for variant in ["cpu", "gpu"] {
            let coords = Coordinates::new("app", "linux-64").with_variant(variant);
            registry
                .publish(&coords, "1.0.0", PATCH_BASE_LOCK.as_bytes())
                .unwrap();
        }
        let patches = root.join("patches.yaml");
        std::fs::write(&patches, PATCH_RESOLVED).unwrap();
        let output = root.join("out.lock");

        let argv = [
            "nepenthe",
            "patch",
            "app",
            "--registry",
            &registry_url,
            "--platform",
            "linux-64",
            "--patches",
            patches.to_str().unwrap(),
            "--output",
            output.to_str().unwrap(),
        ];
        let Some(Command::Patch(args)) = Cli::try_parse_from(argv).unwrap().command else {
            panic!("unexpected command");
        };
        let err = patch(args).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "--output needs exactly one cell, but app@1.0.0 has 2; use --output-dir"
        );
        assert!(!output.exists());

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn cli_parses_build_and_aliases() {
        use clap::Parser;

        // `nepenthe build` parses into the Build command.
        let cli = Cli::parse_from([
            "nepenthe",
            "build",
            "--manifest",
            "environment.yaml",
            "--env",
            "app",
            "--output-dir",
            "locks",
        ]);
        assert!(matches!(cli.command, Some(Command::Build(_))));

        // `npb` parses the same BuildArgs directly.
        let npb = NpbCli::parse_from([
            "npb",
            "--manifest",
            "environment.yaml",
            "--env",
            "app",
            "--output-dir",
            "locks",
        ]);
        assert_eq!(npb.args.env, "app");
        assert_eq!(npb.args.manifest, "environment.yaml");
    }

    #[test]
    fn build_publish_requires_version() {
        use clap::Parser;
        // --registry without --version is rejected (and vice versa).
        let result = NpbCli::try_parse_from([
            "npb",
            "--manifest",
            "m.yaml",
            "--env",
            "app",
            "--registry",
            "file:///srv/nepenthe",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn activation_script_flag_defaults_on_and_accepts_off() {
        use clap::Parser;

        fn setting(args: &[&str]) -> bool {
            match Cli::try_parse_from(args).unwrap().command.unwrap() {
                Command::Create(args) => args.activation_script,
                Command::Unpack(args) => args.activation_script,
                Command::Sync(args) => args.activation_script,
                Command::Run(args) => args.activation_script,
                Command::Shell(args) => args.activation_script,
                Command::Image(ImageCommand::Build(args)) => args.activation_script,
                _ => panic!("unexpected command"),
            }
        }

        let commands = [
            &[
                "nepenthe", "create", "--lock", "app.lock", "--prefix", "env",
            ][..],
            &["nepenthe", "unpack", "--pack", "app.tar", "--prefix", "env"][..],
            &["nepenthe", "sync"][..],
            &["nepenthe", "run"][..],
            &["nepenthe", "shell", "app", "--registry", "file:///registry"][..],
            &[
                "nepenthe",
                "image",
                "build",
                "app",
                "--registry",
                "file:///registry",
            ][..],
        ];
        for command in commands {
            assert!(setting(command), "default should be on: {command:?}");
            let mut off = command.to_vec();
            off.extend(["--activation-script", "off"]);
            assert!(!setting(&off), "off should parse: {off:?}");
        }
    }

    #[test]
    fn cli_definition_is_consistent() {
        use clap::CommandFactory;

        Cli::command().debug_assert();
    }

    #[test]
    fn image_build_parses_env_and_user() {
        use clap::Parser;

        let parsed = Cli::try_parse_from([
            "nepenthe",
            "image",
            "build",
            "app",
            "--registry",
            "file:///registry",
            "--env",
            "TEAM=research",
            "--env",
            "EMPTY=",
            "--env",
            "URL=a=b",
            "--user",
            "ray",
            "--image-prefix",
            "/opt/app",
        ])
        .unwrap();
        match parsed.command.unwrap() {
            Command::Image(ImageCommand::Build(args)) => {
                assert_eq!(args.env.as_deref(), Some("app"));
                assert_eq!(args.registry.as_deref(), Some("file:///registry"));
                assert!(args.lock.is_none());
                assert_eq!(
                    args.image_env,
                    [
                        ("TEAM".to_string(), "research".to_string()),
                        ("EMPTY".to_string(), String::new()),
                        ("URL".to_string(), "a=b".to_string()),
                    ]
                );
                assert_eq!(args.user.as_deref(), Some("ray"));
                assert_eq!(args.image_prefix.as_deref(), Some(Path::new("/opt/app")));
            }
            _ => panic!("unexpected command"),
        }
        for bad in ["NOVALUE", "=value"] {
            assert!(Cli::try_parse_from([
                "nepenthe",
                "image",
                "build",
                "app",
                "--registry",
                "file:///registry",
                "--env",
                bad,
            ])
            .is_err());
        }
    }

    #[test]
    fn image_build_accepts_lock() {
        use crate::patch::PatchChoice;
        use clap::Parser;

        let parse = |extra: &[&str]| {
            let mut argv = vec!["nepenthe", "image", "build", "--output", "app.sif"];
            argv.extend(extra);
            match Cli::try_parse_from(argv).map(|cli| cli.command) {
                Ok(Some(Command::Image(ImageCommand::Build(args)))) => Ok(args),
                Ok(_) => panic!("unexpected command"),
                Err(e) => Err(e),
            }
        };
        let args = parse(&["--lock", "app.lock", "--patches", "p.yaml"]).unwrap();
        assert_eq!(args.lock.as_deref(), Some(Path::new("app.lock")));
        assert!(args.env.is_none());
        assert!(args.registry.is_none());
        assert_eq!(
            args.patch_flags.choice(PatchChoice::RegistryDefault),
            PatchChoice::File("p.yaml".to_string())
        );
        let args = parse(&["app", "--lock", "app.lock", "--no-patches"]).unwrap();
        assert_eq!(args.env.as_deref(), Some("app"));
        assert_eq!(
            args.patch_flags.choice(PatchChoice::RegistryDefault),
            PatchChoice::Off
        );
        assert!(parse(&["app", "--lock", "app.lock", "--registry", "file:///r"]).is_err());
        assert!(parse(&["--lock", "app.lock", "--label", "1.0.0"]).is_err());
    }

    #[test]
    fn create_patch_flags_pick_the_choice() {
        use crate::patch::PatchChoice;
        use clap::Parser;

        let choice = |extra: &[&str]| {
            let mut argv = vec!["nepenthe", "create", "app", "--prefix", "/tmp/p"];
            argv.extend(extra);
            match Cli::try_parse_from(argv).map(|cli| cli.command) {
                Ok(Some(Command::Create(args))) => {
                    Ok(args.patch_flags.choice(PatchChoice::RegistryDefault))
                }
                Ok(_) => panic!("unexpected command"),
                Err(e) => Err(e),
            }
        };
        assert_eq!(choice(&[]).unwrap(), PatchChoice::RegistryDefault);
        assert_eq!(
            choice(&["--patches", "p.yaml"]).unwrap(),
            PatchChoice::File("p.yaml".to_string())
        );
        assert_eq!(choice(&["--no-patches"]).unwrap(), PatchChoice::Off);
        assert!(choice(&["--patches", "p.yaml", "--no-patches"]).is_err());
    }

    #[test]
    fn patch_flags_override_the_config_key() {
        use crate::patch::PatchChoice;
        use clap::Parser;

        let flags = |argv: &[&str]| match Cli::try_parse_from(argv).unwrap().command {
            Some(Command::Shell(args)) => args.patch_flags,
            Some(Command::Sync(args)) => args.patch_flags,
            Some(Command::Run(args)) => args.patch_flags,
            _ => panic!("unexpected command"),
        };
        let config = PatchChoice::File("config.yaml".to_string());

        let run = flags(&["nepenthe", "run", "--no-patches", "--", "python"]);
        assert_eq!(run.choice(config.clone()), PatchChoice::Off);
        let run = flags(&["nepenthe", "run", "--", "python"]);
        assert_eq!(run.choice(config.clone()), config);

        let shell = flags(&[
            "nepenthe",
            "shell",
            "app",
            "--registry",
            "file:///r",
            "--patches",
            "p.yaml",
        ]);
        assert_eq!(
            shell.choice(PatchChoice::RegistryDefault),
            PatchChoice::File("p.yaml".to_string())
        );

        let sync = flags(&["nepenthe", "sync", "--no-patches"]);
        assert_eq!(sync.choice(config.clone()), PatchChoice::Off);
        let sync = flags(&["nepenthe", "sync"]);
        assert_eq!(sync.choice(config.clone()), config);
    }

    #[test]
    fn cache_prefix_includes_patch_set() {
        let coords = Coordinates::new("app".to_string(), "linux-64".to_string());
        let plain = cache_env_prefix(&coords, None).unwrap();
        assert_eq!(plain.file_name().unwrap(), "app-linux-64");
        let address = format!("sha256-{}", "0123456789abcdef".repeat(4));
        let patched = cache_env_prefix(&coords, Some(&address)).unwrap();
        assert_eq!(patched.file_name().unwrap(), "app-linux-64-p0123456789ab");
        assert_eq!(patched.parent(), plain.parent());
    }

    #[test]
    fn patch_parses_registry_and_version() {
        use clap::Parser;

        let parsed = Cli::try_parse_from([
            "nepenthe",
            "patch",
            "app",
            "--registry",
            "file:///registry",
            "--label",
            "1.3.0",
            "--patches",
            "meteorjson.yaml",
            "--version",
            "1.3.1",
            "--python",
            "3.11",
        ])
        .unwrap();
        match parsed.command.unwrap() {
            Command::Patch(args) => {
                assert_eq!(args.env.as_deref(), Some("app"));
                assert_eq!(args.registry.as_deref(), Some("file:///registry"));
                assert_eq!(args.label, "1.3.0");
                assert_eq!(args.patches, "meteorjson.yaml");
                assert_eq!(args.version.as_deref(), Some("1.3.1"));
                assert_eq!(args.python.as_deref(), Some("3.11"));
                assert!(args.lock.is_none());
                assert!(!args.dry_run);
            }
            _ => panic!("unexpected command"),
        }

        let lock = Cli::try_parse_from([
            "nepenthe",
            "patch",
            "--lock",
            "app.lock",
            "--patches",
            "p.yaml",
            "--output",
            "out.lock",
        ])
        .unwrap();
        match lock.command.unwrap() {
            Command::Patch(args) => {
                assert!(args.env.is_none());
                assert_eq!(args.label, "latest");
                assert_eq!(args.output.as_deref(), Some(Path::new("out.lock")));
            }
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn patch_rejects_version_with_lock() {
        use clap::Parser;

        let base = ["nepenthe", "patch", "--patches", "p.yaml"];
        let parse = |extra: &[&str]| Cli::try_parse_from(base.iter().chain(extra));
        assert!(parse(&["--lock", "app.lock", "--version", "1.3.1"]).is_err());
        assert!(parse(&[
            "app",
            "--lock",
            "app.lock",
            "--registry",
            "file:///registry"
        ])
        .is_err());
        assert!(parse(&["app"]).is_err(), "needs --registry or --lock");
        assert!(
            parse(&["--registry", "file:///registry"]).is_err(),
            "needs env"
        );
        assert!(Cli::try_parse_from([
            "nepenthe",
            "patch",
            "app",
            "--registry",
            "file:///registry"
        ])
        .is_err());
    }

    #[test]
    fn patch_lock_rejects_registry_axes() {
        use clap::Parser;

        let base = [
            "nepenthe",
            "patch",
            "--lock",
            "app.lock",
            "--patches",
            "p.yaml",
        ];
        let parse = |extra: &[&str]| Cli::try_parse_from(base.iter().chain(extra));
        assert!(parse(&["--output", "out.lock"]).is_ok());
        for flag in ["--platform", "--python", "--variant", "--label"] {
            assert!(parse(&[flag, "x", "--output", "o"]).is_err(), "{flag}");
        }
    }

    #[test]
    fn patches_publish_parses() {
        use clap::Parser;

        let parsed = Cli::try_parse_from([
            "nepenthe",
            "patches",
            "publish",
            "security.yaml",
            "--registry",
            "file:///registry",
            "--platform",
            "linux-64",
            "--platform",
            "osx-arm64",
        ])
        .unwrap();
        match parsed.command.unwrap() {
            Command::Patches(PatchesCommand::Publish {
                file,
                registry,
                platforms,
            }) => {
                assert_eq!(file, "security.yaml");
                assert_eq!(registry, "file:///registry");
                assert_eq!(platforms, ["linux-64", "osx-arm64"]);
            }
            _ => panic!("unexpected command"),
        }
        assert!(matches!(
            Cli::try_parse_from(["nepenthe", "patches", "show", "--registry", "file:///r"])
                .unwrap()
                .command,
            Some(Command::Patches(PatchesCommand::Show { .. }))
        ));
        assert!(Cli::try_parse_from(["nepenthe", "patches", "publish", "p.yaml"]).is_err());
    }

    #[test]
    fn selects_build_only_for_npb_stem() {
        // Only the `npb` name (by file stem, path- and extension-insensitive)
        // picks the build shortcut.
        assert!(selects_build("npb"));
        assert!(selects_build("/usr/local/bin/npb"));
        assert!(selects_build("./target/release/npb"));
        assert!(selects_build("npb.exe"));
        assert!(!selects_build("nepenthe"));
        assert!(!selects_build("np"));
        assert!(!selects_build("/opt/tools/np"));
        assert!(!selects_build(""));
    }
}
