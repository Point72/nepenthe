//! Producer-side patching of a lock file or a published release: the
//! composition behind `nepenthe patch` and the Python `patch` function.

use std::path::{Path, PathBuf};

use crate::backend::SpecStore;
use crate::install::{parse_lock, sole_environment};
use crate::producer::{cell_stem, fetch_spec, is_safe_stem};
use crate::registry::{Label, Registry, Release};

use super::{
    apply_patches, patch_release, publish_patched, release_cells, release_channels, BaseInfo,
    CandidateSource, PatchError, PatchFile, PatchReport, PatchedLock, Policy, ReleaseCell,
};

/// Read and validate a patch file from a local path or a spec URL.
pub fn load_patch_file(location: &str) -> Result<PatchFile, PatchError> {
    let bytes =
        fetch_spec(&SpecStore::new(), location).map_err(|e| PatchError::Message(e.to_string()))?;
    let text = std::str::from_utf8(&bytes).map_err(|e| PatchError::Message(e.to_string()))?;
    let file = PatchFile::from_yaml_str(text)?;
    file.validate()?;
    Ok(file)
}

/// What to patch.
#[derive(Debug, Clone)]
pub enum PatchTarget {
    /// A local lock file's bytes. `environment` defaults to the lock's only one.
    Lock {
        bytes: Vec<u8>,
        environment: Option<String>,
    },
    /// The release `label` resolves to on `platform`, every platform of it,
    /// narrowed to `python` and `variant` when given.
    Release {
        registry: Registry,
        environment: String,
        label: Label,
        platform: String,
        python: Option<String>,
        variant: Option<String>,
    },
}

/// Where the base locks of a [`PatchedTarget`] came from.
#[derive(Debug, Clone)]
enum PatchBase {
    File(Vec<u8>),
    Registry {
        registry: Registry,
        cells: Vec<ReleaseCell>,
        version: String,
    },
}

/// The patched cells of a [`PatchTarget`], not yet written or published.
#[derive(Debug, Clone)]
pub struct PatchedTarget {
    pub environment: String,
    /// The lock file's environment, or `<environment>@<version>`.
    pub target: String,
    /// Each cell's stem and patched lock.
    pub cells: Vec<(String, PatchedLock)>,
    base: PatchBase,
}

/// Patch every cell of `target` with `file`, as a producer: any failed entry
/// is an error. Candidates come from the file's resolved records when it has
/// them, else from the channels of the base's manifest.
pub async fn patch_target(
    target: PatchTarget,
    file: &PatchFile,
) -> Result<PatchedTarget, PatchError> {
    match target {
        PatchTarget::Lock { bytes, environment } => {
            let environment = match environment {
                Some(environment) => environment,
                None => sole_environment(
                    &parse_lock(&bytes).map_err(|e| PatchError::Message(e.to_string()))?,
                )
                .map_err(|e| PatchError::Message(e.to_string()))?,
            };
            let info = BaseInfo {
                environment: environment.clone(),
                version: None,
                variant: None,
            };
            let source = if file.is_resolved() {
                CandidateSource::Resolved
            } else {
                let (channels, settings) = crate::run::lock_channels(&bytes)
                    .unwrap_or_else(|| (file.channels.clone(), Default::default()));
                CandidateSource::Channels { channels, settings }
            };
            let patched = apply_patches(
                &bytes,
                &environment,
                &info,
                file,
                Policy::Producer,
                &source,
                None,
            )
            .await?;
            let stem = cell_stem(&environment, &Default::default());
            Ok(PatchedTarget {
                target: environment.clone(),
                environment,
                cells: vec![(stem, patched)],
                base: PatchBase::File(bytes),
            })
        }
        PatchTarget::Release {
            registry,
            environment,
            label,
            platform,
            python,
            variant,
        } => {
            let (python, variant) = (python.as_deref(), variant.as_deref());
            let (version, base_cells) =
                release_cells(&registry, &environment, &label, &platform, python, variant)?;
            let exact = Label::Exact(version.clone());
            let source = if file.is_resolved() {
                CandidateSource::Resolved
            } else {
                release_channels(&registry, &base_cells[0].coords[0], &exact)?
            };
            let cells = patch_release(
                &registry,
                &environment,
                &exact,
                &platform,
                python,
                variant,
                file,
                &source,
            )
            .await?;
            Ok(PatchedTarget {
                target: format!("{environment}@{version}"),
                environment,
                cells,
                base: PatchBase::Registry {
                    registry,
                    cells: base_cells,
                    version,
                },
            })
        }
    }
}

impl PatchedTarget {
    /// Every cell's applied entries and warnings together.
    pub fn report(&self) -> PatchReport {
        let mut report = PatchReport::default();
        for (_, lock) in &self.cells {
            report.applied.extend(lock.report.applied.iter().cloned());
            report.warnings.extend(lock.report.warnings.iter().cloned());
        }
        report
    }

    /// Fail when no entry changed any cell.
    pub fn ensure_applied(&self) -> Result<(), PatchError> {
        if self.report().applied.is_empty() {
            return Err(PatchError::Message(format!(
                "no patch entry applied to {}",
                self.target
            )));
        }
        Ok(())
    }

    /// The unpatched lock bytes of the cell named `stem`.
    pub fn base_lock(&self, stem: &str) -> Result<Vec<u8>, PatchError> {
        match &self.base {
            PatchBase::File(bytes) => Ok(bytes.clone()),
            PatchBase::Registry {
                registry,
                cells,
                version,
            } => {
                let cell = cells
                    .iter()
                    .find(|c| c.stem == stem)
                    .ok_or_else(|| PatchError::Message(format!("no cell {stem}")))?;
                Ok(registry.pull(&cell.coords[0], &Label::Exact(version.clone()))?)
            }
        }
    }

    /// Write the patched lock to `path`. Fails unless there is exactly one cell.
    pub fn write_output(&self, path: &Path) -> Result<(), PatchError> {
        let [(_, lock)] = self.cells.as_slice() else {
            return Err(PatchError::Message(format!(
                "an output file needs exactly one cell, but {} has {}; use an output directory",
                self.target,
                self.cells.len()
            )));
        };
        std::fs::write(path, &lock.bytes).map_err(|e| PatchError::Message(e.to_string()))
    }

    /// Write one `<cell>.lock` per cell into `dir`, returning the paths.
    pub fn write_output_dir(&self, dir: &Path) -> Result<Vec<PathBuf>, PatchError> {
        std::fs::create_dir_all(dir).map_err(|e| PatchError::Message(e.to_string()))?;
        let mut paths = Vec::with_capacity(self.cells.len());
        for (stem, lock) in &self.cells {
            if !is_safe_stem(stem) {
                return Err(PatchError::Message(format!("unsafe cell name `{stem}`")));
            }
            let path = dir.join(format!("{stem}.lock"));
            std::fs::write(&path, &lock.bytes).map_err(|e| PatchError::Message(e.to_string()))?;
            paths.push(path);
        }
        Ok(paths)
    }

    /// Publish each patched cell as `version`. Needs a registry base.
    pub fn publish(&self, version: &str) -> Result<Vec<Release>, PatchError> {
        match &self.base {
            PatchBase::File(_) => Err(PatchError::Message(
                "publishing needs a registry release as the base".to_string(),
            )),
            PatchBase::Registry {
                registry,
                cells,
                version: base_version,
            } => publish_patched(registry, cells, base_version, &self.cells, version),
        }
    }
}
