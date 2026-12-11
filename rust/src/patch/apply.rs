//! Apply a patch file to a lock: the one lock-in, lock-out transform used by
//! both the producer command and consumer installs.

use std::collections::{BTreeMap, BTreeSet};

use rattler_conda_types::{MatchSpec, PackageRecord, ParseStrictness, RepoDataRecord};
use rattler_lock::PlatformData;

use crate::embed::{embed_manifest, embed_patches, extract_manifest, manifest_band_line};
use crate::export::lockfile_from_records;
use crate::install::{
    diff_packages, lock_packages, lock_platforms, parse_lock, InstallDiff, PackageId,
};
use crate::manifest::{Manifest, Selector};
use crate::producer::cell_stem;
use crate::registry::{content_address, Coordinates, Index, Label, Registry, Release};
use crate::solve::{query_records, solve_with_locked, ChannelSettings, SolveRequest};

use super::{
    apply_entry, lock_python, parse_virtual_packages, AxisMatch, BaseInfo, EntryResult, Mode,
    PatchBand, PatchEntry, PatchError, PatchFile, PatchedFrom,
};

/// Who is applying the patches, which decides how failures are handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// Install commands: failures are reported and the rest still apply.
    Consumer,
    /// `nepenthe patch`: any failure is an error.
    Producer,
}

/// Where an entry's candidate records come from.
#[derive(Debug, Clone)]
pub enum CandidateSource {
    /// The records embedded in each entry by `patches resolve`.
    Resolved,
    /// Records queried from `channels` with the entry's `exclude-newer`.
    Channels {
        channels: Vec<String>,
        settings: ChannelSettings,
    },
}

/// An entry that changed one platform's records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedPatch {
    pub id: String,
    pub mode: Mode,
    pub platform: String,
}

/// An entry that failed on one platform.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailedPatch {
    pub id: String,
    pub platform: String,
    pub reason: String,
}

/// What applying a patch file did, per entry and platform.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PatchReport {
    pub applied: Vec<AppliedPatch>,
    pub failed: Vec<FailedPatch>,
    pub warnings: Vec<String>,
}

impl PatchReport {
    /// The `applied patches: <id> (<mode>), …` line, each id once in order;
    /// `None` when nothing was applied.
    pub fn summary_line(&self) -> Option<String> {
        let mut seen = std::collections::BTreeSet::new();
        let parts: Vec<String> = self
            .applied
            .iter()
            .filter(|a| seen.insert(a.id.as_str()))
            .map(|a| format!("{} ({})", a.id, a.mode))
            .collect();
        (!parts.is_empty()).then(|| format!("applied patches: {}", parts.join(", ")))
    }

    /// The lines an install prints to stderr: the summary line, then
    /// `warning: …` lines, then `patch <id> failed on <platform>: <reason>`.
    pub fn stderr_lines(&self) -> Vec<String> {
        let warnings = self.warnings.iter().map(|w| format!("warning: {w}"));
        let failed = self
            .failed
            .iter()
            .map(|f| format!("patch {} failed on {}: {}", f.id, f.platform, f.reason));
        self.summary_line()
            .into_iter()
            .chain(warnings)
            .chain(failed)
            .collect()
    }
}

/// The patched lock bytes and what was done to them.
#[derive(Debug, Clone)]
pub struct PatchedLock {
    pub bytes: Vec<u8>,
    pub report: PatchReport,
}

/// One platform of the environment being patched.
struct PlatformRecords {
    data: PlatformData,
    records: Vec<RepoDataRecord>,
    vpkgs: Vec<PackageRecord>,
    /// The base's python `major.minor`, for `applies-to.python`.
    python: Option<String>,
}

/// Apply `file` to `environment` in a lock, entry by entry in file order and
/// platform by platform. An entry the lock's patches band records for a
/// platform is skipped on that platform. When nothing is applied the input
/// bytes are returned unchanged; otherwise the lock is rebuilt with the
/// manifest band kept and the patches band extended. `only_platform` limits
/// the work to one platform and carries the others over as they are.
pub async fn apply_patches(
    lock_bytes: &[u8],
    environment: &str,
    base: &BaseInfo,
    file: &PatchFile,
    policy: Policy,
    source: &CandidateSource,
    only_platform: Option<&str>,
) -> Result<PatchedLock, PatchError> {
    let lock = parse_lock(lock_bytes).map_err(|e| PatchError::Lock(e.to_string()))?;
    if lock.environments().len() > 1 {
        let mut names: Vec<&str> = lock.environments().map(|(name, _)| name).collect();
        names.sort();
        return Err(PatchError::Lock(format!(
            "can't patch a lock with several environments ({})",
            names.join(", ")
        )));
    }
    let env = lock
        .environment(environment)
        .ok_or_else(|| PatchError::Lock(format!("lock has no environment '{environment}'")))?;
    let base_band = PatchBand::read(lock_bytes)?.unwrap_or_default();
    // Only a solve entry needs the manifest, so a band that doesn't decode
    // fails nothing else.
    let manifest = extract_manifest(lock_bytes);
    let mut band = base_band.clone();

    let mut cells = Vec::new();
    for handle in lock
        .platforms()
        .filter(|p| env.platforms().any(|q| q == *p))
    {
        let records = env
            .conda_repodata_records(handle)
            .map_err(|e| PatchError::Lock(format!("converting lock records: {e}")))?
            .unwrap_or_default();
        cells.push(PlatformRecords {
            data: PlatformData {
                name: handle.name().clone(),
                subdir: handle.subdir(),
                virtual_packages: handle.virtual_packages().to_vec(),
            },
            vpkgs: parse_virtual_packages(handle.virtual_packages()),
            python: lock_python(&records),
            records,
        });
    }

    let mut report = PatchReport::default();
    let mut changed = false;
    for entry in &file.patches {
        let pending = |platform: &str| {
            only_platform.is_none_or(|p| p == platform)
                && !base_band.is_applied(&entry.id, platform)
        };
        if !cells.iter().any(|c| pending(c.data.subdir.as_str())) {
            continue;
        }
        if entry.mode == Mode::Solve && policy == Policy::Consumer {
            return Err(PatchError::Invalid(format!(
                "patch {} uses solve, which install commands can't run",
                entry.id
            )));
        }
        for cell in &mut cells {
            let platform = cell.data.subdir.as_str();
            if !pending(platform) {
                continue;
            }
            let result = match entry
                .applies_to
                .matches(base, platform, cell.python.as_deref())
            {
                AxisMatch::NoMatch => continue,
                AxisMatch::Unknown(axis) => EntryResult::Failed {
                    reason: format!("applies-to.{axis} is set but the base's {axis} is unknown"),
                },
                AxisMatch::Match if entry.mode == Mode::Solve => {
                    let manifest = manifest.as_ref().map_err(|e| {
                        PatchError::Lock(format!("reading the base lock's manifest: {e}"))
                    })?;
                    solve_entry(
                        &cell.records,
                        entry,
                        manifest.as_deref(),
                        base,
                        cell.python.as_deref(),
                        platform,
                        &cell.data.virtual_packages,
                        source,
                    )
                    .await?
                }
                AxisMatch::Match => run_entry(entry, platform, cell, policy, source).await?,
            };
            match result {
                EntryResult::NoOp => {}
                EntryResult::Applied { records, warnings } => {
                    cell.records = records;
                    report.warnings.extend(
                        warnings
                            .into_iter()
                            .map(|w| format!("patch {} on {platform}: {w}", entry.id)),
                    );
                    report.applied.push(AppliedPatch {
                        id: entry.id.clone(),
                        mode: entry.mode,
                        platform: platform.to_string(),
                    });
                    band.record_applied(entry, platform);
                    changed = true;
                }
                EntryResult::Failed { reason } => match policy {
                    Policy::Consumer => report.failed.push(FailedPatch {
                        id: entry.id.clone(),
                        platform: platform.to_string(),
                        reason,
                    }),
                    Policy::Producer => {
                        return Err(PatchError::Entry {
                            id: entry.id.clone(),
                            platform: platform.to_string(),
                            reason,
                        })
                    }
                },
            }
        }
    }

    if !changed {
        return Ok(PatchedLock {
            bytes: lock_bytes.to_vec(),
            report,
        });
    }

    let platforms = cells.into_iter().map(|c| (c.data, c.records)).collect();
    let mut text = lockfile_from_records(environment, env.channels().to_vec(), platforms)
        .map_err(|e| PatchError::Lock(e.to_string()))?
        .render_to_string()
        .map_err(|e| PatchError::Lock(format!("rendering lock: {e}")))?;
    match (&manifest, manifest_band_line(lock_bytes)) {
        (Ok(Some(manifest)), _) => text = embed_manifest(&text, manifest)?,
        // Keep a band this version can't decode as it was.
        (Err(_), Some(line)) => text = format!("{line}\n{text}"),
        _ => {}
    }
    band.patched_from = Some(PatchedFrom {
        version: base.version.clone(),
        lock: content_address(lock_bytes),
    });
    text = embed_patches(&text, &band.to_yaml()?)?;
    Ok(PatchedLock {
        bytes: text.into_bytes(),
        report,
    })
}

/// One cell of a published release: the platform releases of one
/// `(python, variant)` that share a lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseCell {
    /// The lock filename stem, as `build` names it.
    pub stem: String,
    /// One set of coordinates per platform.
    pub coords: Vec<Coordinates>,
}

/// Resolve `label` to a version of `environment` and list that version's
/// cells, narrowed by `python` and `variant` when given. The label resolves
/// over every cell's versions on `platform`, so an unnarrowed run covers the
/// whole matrix. Fails when a cell's platforms carry different locks.
pub fn release_cells(
    registry: &Registry,
    environment: &str,
    label: &Label,
    platform: &str,
    python: Option<&str>,
    variant: Option<&str>,
) -> Result<(String, Vec<ReleaseCell>), PatchError> {
    let index = registry.load_index()?;
    let wanted = |r: &Release| {
        r.environment == environment
            && python.is_none_or(|p| r.python.as_deref() == Some(p))
            && variant.is_none_or(|v| r.variant.as_deref() == Some(v))
    };
    let mut seen = BTreeSet::new();
    let versions = Index {
        releases: index
            .releases
            .iter()
            .filter(|r| wanted(r) && r.platform == platform && seen.insert(r.version.clone()))
            .map(|r| Release {
                python: None,
                variant: None,
                ..r.clone()
            })
            .collect(),
    };
    let version = versions
        .resolve(&Coordinates::new(environment, platform), label)?
        .version
        .clone();

    let mut cells: Vec<(ReleaseCell, &Release)> = Vec::new();
    for release in index
        .releases_of(environment)
        .into_iter()
        .filter(|r| r.version == version && wanted(r))
    {
        let mut coords = Coordinates::new(environment, &release.platform);
        coords.python = release.python.clone();
        coords.variant = release.variant.clone();
        let same_cell =
            |first: &Release| first.python == release.python && first.variant == release.variant;
        match cells.iter_mut().find(|(_, first)| same_cell(first)) {
            Some((cell, first)) if first.lock == release.lock => cell.coords.push(coords),
            Some((cell, _)) => {
                return Err(PatchError::Lock(format!(
                    "cell {} has different locks per platform",
                    cell.stem
                )))
            }
            None => {
                let selector = Selector {
                    variant: release.variant.clone(),
                    python: release.python.clone(),
                };
                let stem = cell_stem(environment, &selector);
                cells.push((
                    ReleaseCell {
                        stem,
                        coords: vec![coords],
                    },
                    release,
                ));
            }
        }
    }
    Ok((version, cells.into_iter().map(|(cell, _)| cell).collect()))
}

/// The producer's candidate source for a release: the channels and settings
/// of the manifest it was built from.
pub fn release_channels(
    registry: &Registry,
    coords: &Coordinates,
    label: &Label,
) -> Result<CandidateSource, PatchError> {
    let bytes = registry.pull(coords, label)?;
    let (channels, settings) = crate::run::base_channels(registry, coords, label, &bytes);
    Ok(CandidateSource::Channels { channels, settings })
}

/// Patch every cell of the release `label` resolves to (see
/// [`release_cells`]), returning each cell's stem and patched lock. Any failed
/// entry is an error. A base lock without a manifest band gets the registry's
/// manifest sidecar banded in first; a cell no entry touched keeps the base
/// bytes. Nothing is published; see [`publish_patched`].
#[allow(clippy::too_many_arguments)]
pub async fn patch_release(
    registry: &Registry,
    environment: &str,
    label: &Label,
    platform: &str,
    python: Option<&str>,
    variant: Option<&str>,
    file: &PatchFile,
    source: &CandidateSource,
) -> Result<Vec<(String, PatchedLock)>, PatchError> {
    let (version, cells) = release_cells(registry, environment, label, platform, python, variant)?;
    let label = Label::Exact(version.clone());
    let mut out = Vec::with_capacity(cells.len());
    for cell in cells {
        let coords = &cell.coords[0];
        let base = registry.pull(coords, &label)?;
        let text = String::from_utf8(base.clone())
            .map_err(|e| PatchError::Lock(format!("lock is not valid UTF-8: {e}")))?;
        let sidecar = match extract_manifest(&base)? {
            Some(_) => None,
            None => registry.pull_manifest(coords, &label)?,
        };
        let input = match &sidecar {
            Some(manifest) => {
                let manifest = std::str::from_utf8(manifest)
                    .map_err(|e| PatchError::Lock(format!("manifest is not valid UTF-8: {e}")))?;
                embed_manifest(&text, manifest)?.into_bytes()
            }
            None => base.clone(),
        };
        let info = BaseInfo {
            environment: environment.to_string(),
            version: Some(version.clone()),
            variant: coords.variant.clone(),
        };
        let mut patched = apply_patches(
            &input,
            environment,
            &info,
            file,
            Policy::Producer,
            source,
            None,
        )
        .await?;
        if patched.report.applied.is_empty() {
            patched.bytes = base;
        } else if sidecar.is_some() {
            let mut band = PatchBand::read(&patched.bytes)?.unwrap_or_default();
            if let Some(from) = &mut band.patched_from {
                from.lock = content_address(&base);
            }
            let text = String::from_utf8(patched.bytes)
                .map_err(|e| PatchError::Lock(format!("lock is not valid UTF-8: {e}")))?;
            patched.bytes = embed_patches(&text, &band.to_yaml()?)?.into_bytes();
        }
        out.push((cell.stem, patched));
    }
    Ok(out)
}

/// Publish each patched cell as `version` under every platform coordinate of
/// its base cell, with the base release's manifest sidecar.
pub fn publish_patched(
    registry: &Registry,
    cells: &[ReleaseCell],
    base_version: &str,
    patched: &[(String, PatchedLock)],
    version: &str,
) -> Result<Vec<Release>, PatchError> {
    let base = Label::Exact(base_version.to_string());
    let targets = patched
        .iter()
        .map(|(stem, lock)| {
            cells
                .iter()
                .find(|cell| &cell.stem == stem)
                .map(|cell| (cell, lock))
                .ok_or_else(|| PatchError::Lock(format!("no cell {stem} in {base_version}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut releases = Vec::new();
    for (cell, lock) in targets {
        for coords in &cell.coords {
            let manifest = registry.pull_manifest(coords, &base)?;
            releases.push(registry.publish_with_manifest(
                coords,
                version,
                &lock.bytes,
                manifest.as_deref(),
            )?);
        }
    }
    Ok(releases)
}

/// The package changes from `base` to `patched`, per platform of `patched`.
pub fn lock_diff(
    environment: &str,
    base: &[u8],
    patched: &[u8],
) -> Result<Vec<(String, InstallDiff)>, PatchError> {
    let lock_err = |e: crate::install::InstallError| PatchError::Lock(e.to_string());
    let base = parse_lock(base).map_err(lock_err)?;
    let patched = parse_lock(patched).map_err(lock_err)?;
    lock_platforms(&patched, environment)
        .map_err(lock_err)?
        .into_iter()
        .map(|platform| {
            let after = lock_packages(&patched, environment, &platform).map_err(lock_err)?;
            let before = lock_packages(&base, environment, &platform).map_err(lock_err)?;
            Ok((platform, diff_packages(&after, &before)))
        })
        .collect()
}

/// Pick candidates for a matching entry on one platform and apply it. An
/// entry not resolved for the platform still applies when no spec needs a
/// candidate; otherwise it fails as not resolved. A platform resolved to no
/// records fails as having no candidates.
async fn run_entry(
    entry: &PatchEntry,
    platform: &str,
    cell: &PlatformRecords,
    policy: Policy,
    source: &CandidateSource,
) -> Result<EntryResult, PatchError> {
    let specs: Vec<String> = entry.upgrade.iter().chain(&entry.add).cloned().collect();
    let candidates = match source {
        _ if specs.is_empty() => Vec::new(),
        CandidateSource::Resolved => match entry.resolved.get(platform) {
            Some(records) => records.clone(),
            None => {
                return Ok(match apply_entry(&cell.records, entry, &[], &cell.vpkgs) {
                    EntryResult::Failed { reason } => EntryResult::Failed {
                        reason: format!("not resolved for {platform} ({reason})"),
                    },
                    other => other,
                })
            }
        },
        CandidateSource::Channels { channels, settings } => {
            match query_records(
                channels,
                settings,
                platform,
                &specs,
                entry.exclude_newer.as_deref(),
            )
            .await
            {
                Ok(records) => records,
                Err(e) if policy == Policy::Consumer => {
                    return Ok(EntryResult::Failed {
                        reason: e.to_string(),
                    })
                }
                Err(e) => return Err(e.into()),
            }
        }
    };
    Ok(apply_entry(&cell.records, entry, &candidates, &cell.vpkgs))
}

/// Re-solve one platform from the base's root specs with the entry's specs
/// laid over them, preferring the current records. An `upgrade` or `add` spec
/// replaces the root spec for the same package, and `upgrade` applies only to
/// packages the lock has. Fails when more than `max-changes` packages move.
#[allow(clippy::too_many_arguments)]
async fn solve_entry(
    records: &[RepoDataRecord],
    entry: &PatchEntry,
    manifest_yaml: Option<&str>,
    base: &BaseInfo,
    python: Option<&str>,
    platform: &str,
    vpkgs: &[String],
    source: &CandidateSource,
) -> Result<EntryResult, PatchError> {
    let CandidateSource::Channels { channels, settings } = source else {
        return Err(PatchError::Invalid(format!(
            "patch {} uses solve, which needs channels to solve against",
            entry.id
        )));
    };
    let mut warnings = Vec::new();
    let mut request = match manifest_yaml {
        Some(yaml) => {
            let selector = Selector {
                variant: base.variant.clone(),
                python: python.map(str::to_string),
            };
            let resolved = match Manifest::from_yaml_str(yaml)
                .and_then(|m| m.resolve(&base.environment, &selector))
            {
                Ok(resolved) => resolved,
                Err(e) => {
                    return Ok(EntryResult::Failed {
                        reason: format!("reading the base lock's manifest: {e}"),
                    })
                }
            };
            SolveRequest::from_resolved(&resolved, channels.clone(), BTreeMap::new())
        }
        None => {
            warnings
                .push("no manifest in base lock; re-solving from its package names".to_string());
            SolveRequest {
                channels: channels.clone(),
                specs: records
                    .iter()
                    .map(|r| r.package_record.name.as_normalized())
                    .filter(|name| !name.starts_with("__"))
                    .map(str::to_string)
                    .collect(),
                ..Default::default()
            }
        }
    };
    request.platform = platform.to_string();
    request.virtual_packages = vpkg_overrides(vpkgs);
    request.exclude_newer = entry.exclude_newer.clone();

    let present: BTreeSet<&str> = records
        .iter()
        .map(|r| r.package_record.name.as_normalized())
        .collect();
    let patched: Vec<String> = entry
        .upgrade
        .iter()
        .filter(|s| spec_name(s).is_none_or(|n| present.contains(n.as_str())))
        .chain(&entry.add)
        .cloned()
        .collect();
    let removed: BTreeSet<String> = entry.remove.iter().filter_map(|n| spec_name(n)).collect();
    let replaced: BTreeSet<String> = patched.iter().filter_map(|s| spec_name(s)).collect();
    request
        .specs
        .retain(|s| spec_name(s).is_none_or(|n| !removed.contains(&n) && !replaced.contains(&n)));
    request.specs.extend(patched);

    let locked: Vec<RepoDataRecord> = records
        .iter()
        .filter(|r| !removed.contains(r.package_record.name.as_normalized()))
        .cloned()
        .collect();
    let outcome = match solve_with_locked(&request, settings, &locked).await {
        Ok(outcome) => outcome,
        Err(e) => {
            return Ok(EntryResult::Failed {
                reason: e.to_string(),
            })
        }
    };

    let ids = |set: &[RepoDataRecord]| set.iter().map(PackageId::from_record).collect::<Vec<_>>();
    let diff = diff_packages(&ids(&outcome.records), &ids(records));
    if diff.is_empty() {
        return Ok(EntryResult::NoOp);
    }
    let moved = diff.added.len() + diff.removed.len() + diff.changed.len();
    if let Some(max) = entry.max_changes.filter(|max| moved > *max) {
        return Ok(EntryResult::Failed {
            reason: format!(
                "solve moved {moved} packages (max-changes {max}):\n{}",
                diff.version_lines().join("\n")
            ),
        });
    }
    Ok(EntryResult::Applied {
        records: outcome.records,
        warnings,
    })
}

/// The normalized package name a match spec (or bare name) names.
fn spec_name(text: &str) -> Option<String> {
    MatchSpec::from_str(text, ParseStrictness::Lenient)
        .ok()?
        .name
        .as_exact()
        .map(|n| n.as_normalized().to_string())
}

/// The lock's `name=version=build` virtual packages as solve overrides:
/// `__archspec` by its build string, the rest by version.
fn vpkg_overrides(vpkgs: &[String]) -> BTreeMap<String, String> {
    vpkgs
        .iter()
        .filter_map(|s| {
            let mut parts = s.splitn(3, '=');
            let name = parts.next()?;
            let version = parts.next()?;
            let value = match (name, parts.next()) {
                ("__archspec", Some(build)) => build,
                _ => version,
            };
            Some((name.to_string(), value.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embed::{embed_manifest, extract_manifest};
    use crate::export::lockfile_from_records;
    use crate::install::{lock_records, parse_lock};
    use crate::patch::select::tests::rec;
    use crate::patch::{AppliedEntry, PatchBand, PatchEntry};
    use crate::registry::content_address;
    use rattler_conda_types::{Platform, RepoDataRecord};
    use rattler_lock::{PlatformData, PlatformName};
    use std::str::FromStr;
    use url::Url;

    const ENV: &str = "default";

    fn platform_data(subdir: &str) -> PlatformData {
        PlatformData {
            name: PlatformName::try_from(subdir).unwrap(),
            subdir: Platform::from_str(subdir).unwrap(),
            virtual_packages: Vec::new(),
        }
    }

    fn on(platform: &str, mut record: RepoDataRecord) -> RepoDataRecord {
        record.package_record.subdir = platform.to_string();
        record.url = Url::parse(&record.url.as_str().replace("linux-64", platform)).unwrap();
        record
    }

    fn base_records(platform: &str) -> Vec<RepoDataRecord> {
        [
            rec("python", "3.11.9", "h_cp311", 0, &[]),
            rec("python_abi", "3.11", "4_cp311", 0, &[]),
            rec(
                "orjson",
                "3.11.4",
                "py311_0",
                0,
                &["python_abi 3.11.* *_cp311"],
            ),
        ]
        .into_iter()
        .map(|r| on(platform, r))
        .collect()
    }

    fn orjson_candidates(platform: &str) -> Vec<RepoDataRecord> {
        [
            rec(
                "orjson",
                "3.13.0",
                "py311_0",
                0,
                &["python_abi 3.11.* *_cp311"],
            ),
            rec(
                "orjson",
                "3.13.0",
                "py312_0",
                0,
                &["python_abi 3.12.* *_cp312"],
            ),
        ]
        .into_iter()
        .map(|r| on(platform, r))
        .collect()
    }

    fn lock_bytes(platforms: &[(&str, Vec<RepoDataRecord>)]) -> Vec<u8> {
        let platforms = platforms
            .iter()
            .map(|(p, records)| (platform_data(p), records.clone()))
            .collect();
        lockfile_from_records(
            ENV,
            vec!["https://example.com/conda-forge".into()],
            platforms,
        )
        .unwrap()
        .render_to_string()
        .unwrap()
        .into_bytes()
    }

    fn linux_lock() -> Vec<u8> {
        lock_bytes(&[("linux-64", base_records("linux-64"))])
    }

    fn entry(id: &str, mode: Mode, upgrade: &[&str], add: &[&str]) -> PatchEntry {
        PatchEntry {
            id: id.to_string(),
            applies_to: Default::default(),
            upgrade: upgrade.iter().map(|s| s.to_string()).collect(),
            add: add.iter().map(|s| s.to_string()).collect(),
            remove: Vec::new(),
            mode,
            max_changes: None,
            exclude_newer: None,
            resolved: Default::default(),
        }
    }

    fn orjson_entry(platforms: &[&str]) -> PatchEntry {
        let mut e = entry(
            "orjson-meteorjson",
            Mode::Validate,
            &["orjson ==3.13.0"],
            &[],
        );
        for p in platforms {
            e.resolved.insert(p.to_string(), orjson_candidates(p));
        }
        e
    }

    fn patch_file(patches: Vec<PatchEntry>) -> PatchFile {
        PatchFile {
            channels: vec!["conda-forge".to_string()],
            patches,
        }
    }

    fn base() -> BaseInfo {
        BaseInfo {
            environment: "app".to_string(),
            version: Some("1.3.0".to_string()),
            variant: None,
        }
    }

    async fn apply(
        lock: &[u8],
        file: &PatchFile,
        policy: Policy,
        only_platform: Option<&str>,
    ) -> Result<PatchedLock, PatchError> {
        apply_patches(
            lock,
            ENV,
            &base(),
            file,
            policy,
            &CandidateSource::Resolved,
            only_platform,
        )
        .await
    }

    fn records(lock: &[u8], platform: &str) -> Vec<RepoDataRecord> {
        lock_records(&parse_lock(lock).unwrap(), ENV, platform).unwrap()
    }

    fn version_of(lock: &[u8], platform: &str, name: &str) -> Option<String> {
        records(lock, platform)
            .iter()
            .find(|r| r.package_record.name.as_normalized() == name)
            .map(|r| r.package_record.version.to_string())
    }

    fn band_ids(lock: &[u8]) -> Vec<String> {
        PatchBand::read(lock)
            .unwrap()
            .unwrap()
            .applied
            .into_iter()
            .map(|a| a.entry.id)
            .collect()
    }

    fn band_platforms(lock: &[u8], id: &str) -> Vec<String> {
        PatchBand::read(lock)
            .unwrap()
            .unwrap()
            .applied
            .into_iter()
            .find(|a| a.entry.id == id)
            .map(|a| a.platforms)
            .unwrap_or_default()
    }

    fn two_platform_lock() -> Vec<u8> {
        lock_bytes(&[
            ("linux-64", base_records("linux-64")),
            ("osx-arm64", base_records("osx-arm64")),
        ])
    }

    #[tokio::test]
    async fn applies_resolved_entry_and_bands_it() {
        let lock = linux_lock();
        let file = patch_file(vec![orjson_entry(&["linux-64"])]);
        let out = apply(&lock, &file, Policy::Consumer, None).await.unwrap();

        assert_eq!(
            version_of(&out.bytes, "linux-64", "orjson").as_deref(),
            Some("3.13.0")
        );
        let band = PatchBand::read(&out.bytes).unwrap().unwrap();
        assert_eq!(
            band.applied,
            vec![AppliedEntry {
                platforms: vec!["linux-64".to_string()],
                entry: file.patches[0].clone(),
            }]
        );
        let from = band.patched_from.unwrap();
        assert_eq!(from.lock, content_address(&lock));
        assert_eq!(from.version.as_deref(), Some("1.3.0"));
        assert_eq!(
            out.report.applied,
            vec![AppliedPatch {
                id: "orjson-meteorjson".to_string(),
                mode: Mode::Validate,
                platform: "linux-64".to_string(),
            }]
        );
        assert!(out.report.failed.is_empty());
    }

    #[tokio::test]
    async fn noop_patch_returns_identical_bytes() {
        let mut records = base_records("linux-64");
        records[2] = orjson_candidates("linux-64").remove(0);
        let lock = lock_bytes(&[("linux-64", records)]);
        let file = patch_file(vec![orjson_entry(&["linux-64"])]);
        let out = apply(&lock, &file, Policy::Consumer, None).await.unwrap();
        assert_eq!(out.bytes, lock);
        assert_eq!(out.report, PatchReport::default());
    }

    #[tokio::test]
    async fn repatch_skips_applied_ids() {
        let file = patch_file(vec![orjson_entry(&["linux-64"])]);
        let once = apply(&linux_lock(), &file, Policy::Consumer, None)
            .await
            .unwrap();
        let twice = apply(&once.bytes, &file, Policy::Consumer, None)
            .await
            .unwrap();
        assert_eq!(twice.bytes, once.bytes);
        assert!(twice.report.applied.is_empty());

        let mut add = entry("add-meteorjson", Mode::Validate, &[], &["meteorjson"]);
        add.resolved.insert(
            "linux-64".to_string(),
            vec![rec("meteorjson", "3.13.0", "h0_0", 0, &[])],
        );
        let more = patch_file(vec![orjson_entry(&["linux-64"]), add]);
        let thrice = apply(&once.bytes, &more, Policy::Consumer, None)
            .await
            .unwrap();
        assert_eq!(
            band_ids(&thrice.bytes),
            vec!["orjson-meteorjson", "add-meteorjson"]
        );
        let band = PatchBand::read(&thrice.bytes).unwrap().unwrap();
        assert_eq!(
            band.patched_from.unwrap().lock,
            content_address(&once.bytes)
        );
        assert_eq!(
            version_of(&thrice.bytes, "linux-64", "meteorjson").as_deref(),
            Some("3.13.0")
        );
    }

    #[tokio::test]
    async fn manifest_band_survives() {
        let manifest = "project:\n  name: app\n";
        let text = String::from_utf8(linux_lock()).unwrap();
        let lock = embed_manifest(&text, manifest).unwrap().into_bytes();
        let file = patch_file(vec![orjson_entry(&["linux-64"])]);
        let out = apply(&lock, &file, Policy::Consumer, None).await.unwrap();
        assert_eq!(
            extract_manifest(&out.bytes).unwrap().as_deref(),
            Some(manifest)
        );
        assert_eq!(band_ids(&out.bytes), vec!["orjson-meteorjson"]);
    }

    #[tokio::test]
    async fn undecodable_manifest_band_is_kept_and_only_fails_solve() {
        let band = "# nepenthe:manifest+gzip+b64://not-base64!";
        let text = String::from_utf8(linux_lock()).unwrap();
        let lock = format!("{band}\n{text}").into_bytes();
        assert!(extract_manifest(&lock).is_err());

        let file = patch_file(vec![orjson_entry(&["linux-64"])]);
        let out = apply(&lock, &file, Policy::Consumer, None).await.unwrap();
        assert_eq!(band_ids(&out.bytes), vec!["orjson-meteorjson"]);
        let out_text = String::from_utf8(out.bytes).unwrap();
        assert_eq!(out_text.lines().next(), Some(band));

        let solve = patch_file(vec![entry("re-solve", Mode::Solve, &["orjson"], &[])]);
        let err = apply(&lock, &solve, Policy::Producer, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("manifest"), "{err}");
    }

    fn failing_then_passing() -> PatchFile {
        let mut bad = entry("needs-libgcc", Mode::Validate, &["orjson ==3.13.0"], &[]);
        bad.resolved.insert(
            "linux-64".to_string(),
            vec![rec("orjson", "3.13.0", "py311_0", 0, &["libgcc >=15"])],
        );
        let mut good = entry("add-meteorjson", Mode::Validate, &[], &["meteorjson"]);
        good.resolved.insert(
            "linux-64".to_string(),
            vec![rec("meteorjson", "3.13.0", "h0_0", 0, &[])],
        );
        patch_file(vec![bad, good])
    }

    #[tokio::test]
    async fn consumer_failure_recorded_and_continues() {
        let out = apply(
            &linux_lock(),
            &failing_then_passing(),
            Policy::Consumer,
            None,
        )
        .await
        .unwrap();
        assert_eq!(out.report.failed.len(), 1, "{:?}", out.report);
        let failed = &out.report.failed[0];
        assert_eq!(failed.id, "needs-libgcc");
        assert_eq!(failed.platform, "linux-64");
        assert!(failed.reason.contains("libgcc >=15"), "{}", failed.reason);
        assert_eq!(out.report.applied.len(), 1);
        assert_eq!(out.report.applied[0].id, "add-meteorjson");
        assert_eq!(band_ids(&out.bytes), vec!["add-meteorjson"]);
        assert_eq!(
            version_of(&out.bytes, "linux-64", "orjson").as_deref(),
            Some("3.11.4")
        );
    }

    #[tokio::test]
    async fn producer_failure_is_error() {
        let err = apply(
            &linux_lock(),
            &failing_then_passing(),
            Policy::Producer,
            None,
        )
        .await
        .unwrap_err();
        match err {
            PatchError::Entry {
                id,
                platform,
                reason,
            } => {
                assert_eq!(id, "needs-libgcc");
                assert_eq!(platform, "linux-64");
                assert!(reason.contains("libgcc >=15"), "{reason}");
            }
            other => panic!("expected Entry, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn unknown_axis_fails_entry() {
        let mut e = orjson_entry(&["linux-64"]);
        e.applies_to.variant = vec!["cpu".to_string()];
        let file = patch_file(vec![e]);
        let lock = linux_lock();

        let out = apply(&lock, &file, Policy::Consumer, None).await.unwrap();
        assert_eq!(out.bytes, lock);
        assert_eq!(
            out.report.failed,
            vec![FailedPatch {
                id: "orjson-meteorjson".to_string(),
                platform: "linux-64".to_string(),
                reason: "applies-to.variant is set but the base's variant is unknown".to_string(),
            }]
        );

        let err = apply(&lock, &file, Policy::Producer, None)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, PatchError::Entry { id, .. } if id == "orjson-meteorjson"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn no_match_entry_is_skipped() {
        let mut e = orjson_entry(&["linux-64"]);
        e.applies_to.platform = vec!["osx-arm64".to_string()];
        let lock = linux_lock();
        let out = apply(&lock, &patch_file(vec![e]), Policy::Producer, None)
            .await
            .unwrap();
        assert_eq!(out.bytes, lock);
        assert_eq!(out.report, PatchReport::default());
    }

    #[tokio::test]
    async fn resolved_missing_platform_fails() {
        let file = patch_file(vec![orjson_entry(&["osx-arm64"])]);
        let out = apply(&linux_lock(), &file, Policy::Consumer, None)
            .await
            .unwrap();
        assert_eq!(out.report.failed.len(), 1, "{:?}", out.report);
        let reason = &out.report.failed[0].reason;
        assert!(reason.contains("not resolved for linux-64"), "{reason}");
        assert!(
            reason.contains("no candidates for orjson ==3.13.0"),
            "{reason}"
        );
    }

    #[tokio::test]
    async fn resolved_empty_platform_has_no_candidates() {
        let mut e = orjson_entry(&[]);
        e.resolved.insert("linux-64".to_string(), Vec::new());
        let out = apply(&linux_lock(), &patch_file(vec![e]), Policy::Consumer, None)
            .await
            .unwrap();
        assert_eq!(out.report.failed.len(), 1, "{:?}", out.report);
        let reason = &out.report.failed[0].reason;
        assert!(
            reason.starts_with("no candidates for orjson ==3.13.0"),
            "{reason}"
        );
        assert!(!reason.contains("not resolved"), "{reason}");
    }

    #[tokio::test]
    async fn only_platform_bands_only_that_platform() {
        let file = patch_file(vec![orjson_entry(&["linux-64", "osx-arm64"])]);
        let linux = apply(
            &two_platform_lock(),
            &file,
            Policy::Consumer,
            Some("linux-64"),
        )
        .await
        .unwrap();
        assert_eq!(
            band_platforms(&linux.bytes, "orjson-meteorjson"),
            vec!["linux-64"]
        );

        let both = apply(&linux.bytes, &file, Policy::Consumer, Some("osx-arm64"))
            .await
            .unwrap();
        assert_eq!(both.report.applied.len(), 1, "{:?}", both.report);
        assert_eq!(both.report.applied[0].platform, "osx-arm64");
        assert_eq!(
            version_of(&both.bytes, "osx-arm64", "orjson").as_deref(),
            Some("3.13.0")
        );
        assert_eq!(
            band_platforms(&both.bytes, "orjson-meteorjson"),
            vec!["linux-64", "osx-arm64"]
        );
        assert_eq!(band_ids(&both.bytes), vec!["orjson-meteorjson"]);

        let again = apply(&both.bytes, &file, Policy::Consumer, None)
            .await
            .unwrap();
        assert_eq!(again.bytes, both.bytes);
    }

    #[tokio::test]
    async fn consumer_partial_failure_bands_only_applied_platforms() {
        let mut e = orjson_entry(&["linux-64"]);
        e.resolved.insert(
            "osx-arm64".to_string(),
            vec![on(
                "osx-arm64",
                rec("orjson", "3.13.0", "py311_0", 0, &["libgcc >=15"]),
            )],
        );
        let file = patch_file(vec![e]);
        let out = apply(&two_platform_lock(), &file, Policy::Consumer, None)
            .await
            .unwrap();
        assert_eq!(out.report.applied.len(), 1, "{:?}", out.report);
        assert_eq!(out.report.applied[0].platform, "linux-64");
        assert_eq!(out.report.failed.len(), 1, "{:?}", out.report);
        assert_eq!(out.report.failed[0].platform, "osx-arm64");
        assert_eq!(
            band_platforms(&out.bytes, "orjson-meteorjson"),
            vec!["linux-64"]
        );
    }

    #[tokio::test]
    async fn multi_environment_lock_rejected() {
        let mut builder = rattler_lock::LockFileBuilder::new()
            .with_platforms(vec![platform_data("linux-64")])
            .unwrap();
        for env in ["default", "other"] {
            builder = builder
                .with_channels(env, ["https://example.com/conda-forge"])
                .with_conda_package(env, "linux-64", base_records("linux-64")[0].clone().into())
                .unwrap();
        }
        let lock = builder.finish().render_to_string().unwrap().into_bytes();
        let file = patch_file(vec![orjson_entry(&["linux-64"])]);
        let err = apply(&lock, &file, Policy::Consumer, None)
            .await
            .unwrap_err();
        assert!(matches!(err, PatchError::Lock(_)), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("default") && msg.contains("other"), "{msg}");
    }

    #[tokio::test]
    async fn consumer_rejects_solve_entry() {
        let file = patch_file(vec![entry("big-bump", Mode::Solve, &["orjson"], &[])]);
        let err = apply(&linux_lock(), &file, Policy::Consumer, None)
            .await
            .unwrap_err();
        assert!(matches!(err, PatchError::Invalid(_)), "{err:?}");
        assert!(
            err.to_string()
                .contains("patch big-bump uses solve, which install commands can't run"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn only_platform_leaves_others_untouched() {
        let lock = lock_bytes(&[
            ("linux-64", base_records("linux-64")),
            ("osx-arm64", base_records("osx-arm64")),
        ]);
        let file = patch_file(vec![orjson_entry(&["linux-64", "osx-arm64"])]);
        let out = apply(&lock, &file, Policy::Consumer, Some("linux-64"))
            .await
            .unwrap();
        assert_eq!(
            version_of(&out.bytes, "linux-64", "orjson").as_deref(),
            Some("3.13.0")
        );
        assert_eq!(
            records(&out.bytes, "osx-arm64"),
            records(&lock, "osx-arm64")
        );
        assert_eq!(out.report.applied.len(), 1);
        assert_eq!(out.report.applied[0].platform, "linux-64");

        let all = apply(&lock, &file, Policy::Consumer, None).await.unwrap();
        assert_eq!(all.report.applied.len(), 2);
        assert_eq!(band_ids(&all.bytes), vec!["orjson-meteorjson"]);
    }

    #[tokio::test]
    async fn summary_line_format() {
        let file = patch_file(vec![orjson_entry(&["linux-64"])]);
        let out = apply(&linux_lock(), &file, Policy::Consumer, None)
            .await
            .unwrap();
        assert_eq!(
            out.report.summary_line().as_deref(),
            Some("applied patches: orjson-meteorjson (validate)")
        );

        let applied = |id: &str, mode, platform: &str| AppliedPatch {
            id: id.to_string(),
            mode,
            platform: platform.to_string(),
        };
        let report = PatchReport {
            applied: vec![
                applied("a", Mode::Validate, "linux-64"),
                applied("a", Mode::Validate, "osx-arm64"),
                applied("b", Mode::Force, "linux-64"),
            ],
            ..Default::default()
        };
        assert_eq!(
            report.summary_line().as_deref(),
            Some("applied patches: a (validate), b (force)")
        );
        assert_eq!(PatchReport::default().summary_line(), None);
    }

    #[test]
    fn stderr_lines_lists_summary_warnings_and_failures() {
        let report = PatchReport {
            applied: vec![AppliedPatch {
                id: "a".to_string(),
                mode: Mode::Validate,
                platform: "linux-64".to_string(),
            }],
            failed: vec![FailedPatch {
                id: "b".to_string(),
                platform: "linux-64".to_string(),
                reason: "no candidates for b ==2 on linux-64".to_string(),
            }],
            warnings: vec!["c left unmet requirements".to_string()],
        };
        assert_eq!(
            report.stderr_lines(),
            [
                "applied patches: a (validate)",
                "warning: c left unmet requirements",
                "patch b failed on linux-64: no candidates for b ==2 on linux-64",
            ]
        );
        assert!(PatchReport::default().stderr_lines().is_empty());
    }

    const SOLVE_MANIFEST: &str = r#"project:
  name: app
  channels: [conda-forge]
  platforms: [linux-64]
  python: ["3.11"]
dependencies:
  - python 3.11.*
  - orjson <3.13
environments:
  app: {}
"#;

    /// A linux-64 lock solved from [`SOLVE_MANIFEST`] at a fixed cutoff,
    /// optionally with the manifest band embedded.
    async fn solved_base_lock(with_manifest: bool) -> Vec<u8> {
        let manifest = Manifest::from_yaml_str(SOLVE_MANIFEST).unwrap();
        let resolved = manifest.resolve("app", &Selector::default()).unwrap();
        let request = SolveRequest::from_resolved(
            &resolved,
            manifest.project.channels.clone(),
            Default::default(),
        )
        .with_exclude_newer("2026-12-01T00:00:00Z");
        let outcome = crate::solve::solve(&request, &ChannelSettings::default())
            .await
            .expect("base solve should succeed");
        let text = crate::export::to_lockfile_string(&outcome, ENV).unwrap();
        if with_manifest {
            embed_manifest(&text, SOLVE_MANIFEST).unwrap().into_bytes()
        } else {
            text.into_bytes()
        }
    }

    async fn solve_orjson(lock: &[u8], max_changes: usize) -> Result<PatchedLock, PatchError> {
        let mut e = entry("orjson-solve", Mode::Solve, &["orjson ==3.13.0"], &[]);
        e.max_changes = Some(max_changes);
        let source = CandidateSource::Channels {
            channels: vec!["conda-forge".to_string()],
            settings: ChannelSettings::default(),
        };
        apply_patches(
            lock,
            ENV,
            &base(),
            &patch_file(vec![e]),
            Policy::Producer,
            &source,
            None,
        )
        .await
    }

    #[ignore = "requires network access to conda channels"]
    #[tokio::test]
    async fn solve_mode_upgrades_orjson_within_cap() {
        let lock = solved_base_lock(true).await;
        let before = version_of(&lock, "linux-64", "orjson").expect("base has orjson");
        assert_ne!(before, "3.13.0");

        let out = solve_orjson(&lock, 10).await.unwrap();
        assert_eq!(
            version_of(&out.bytes, "linux-64", "orjson").as_deref(),
            Some("3.13.0")
        );
        assert_eq!(
            version_of(&out.bytes, "linux-64", "python"),
            version_of(&lock, "linux-64", "python")
        );
        assert_eq!(band_platforms(&out.bytes, "orjson-solve"), vec!["linux-64"]);
        assert_eq!(
            extract_manifest(&out.bytes).unwrap().as_deref(),
            Some(SOLVE_MANIFEST)
        );
        assert_eq!(out.report.applied.len(), 1, "{:?}", out.report);
        assert_eq!(out.report.applied[0].mode, Mode::Solve);
    }

    #[ignore = "requires network access to conda channels"]
    #[tokio::test]
    async fn solve_mode_over_cap_fails_with_diff() {
        let lock = solved_base_lock(true).await;
        match solve_orjson(&lock, 0).await.unwrap_err() {
            PatchError::Entry {
                id,
                platform,
                reason,
            } => {
                assert_eq!(id, "orjson-solve");
                assert_eq!(platform, "linux-64");
                assert!(reason.starts_with("solve moved "), "{reason}");
                assert!(reason.contains("(max-changes 0):\n"), "{reason}");
                assert!(reason.contains("~ orjson "), "{reason}");
            }
            other => panic!("expected Entry, got {other:?}"),
        }
    }

    #[ignore = "requires network access to conda channels"]
    #[tokio::test]
    async fn solve_mode_without_manifest_warns() {
        let lock = solved_base_lock(false).await;
        let out = solve_orjson(&lock, 10).await.unwrap();
        assert_eq!(
            version_of(&out.bytes, "linux-64", "orjson").as_deref(),
            Some("3.13.0")
        );
        assert_eq!(
            out.report.warnings,
            vec!["patch orjson-solve on linux-64: no manifest in base lock; re-solving from its package names"]
        );
    }

    #[tokio::test]
    async fn solve_mode_needs_channels() {
        let mut e = entry("orjson-solve", Mode::Solve, &["orjson ==3.13.0"], &[]);
        e.max_changes = Some(1);
        let err = apply(&linux_lock(), &patch_file(vec![e]), Policy::Producer, None)
            .await
            .unwrap_err();
        assert!(matches!(err, PatchError::Invalid(_)), "{err:?}");
        assert!(err.to_string().contains("orjson-solve"), "{err}");
    }

    #[test]
    fn vpkg_overrides_use_archspec_build() {
        let overrides = vpkg_overrides(&[
            "__glibc=2.28=0".to_string(),
            "__archspec=1=x86_64_v3".to_string(),
            "garbage".to_string(),
        ]);
        assert_eq!(
            overrides.into_iter().collect::<Vec<_>>(),
            vec![
                ("__archspec".to_string(), "x86_64_v3".to_string()),
                ("__glibc".to_string(), "2.28".to_string()),
            ]
        );
    }

    fn temp_registry(name: &str) -> (Registry, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("nepenthe-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let url = format!("file://{}", root.display());
        (Registry::new(crate::backend::SpecStore::new(), url), root)
    }

    fn py312_records(platform: &str) -> Vec<RepoDataRecord> {
        [
            rec("python", "3.12.4", "h_cp312", 0, &[]),
            rec("python_abi", "3.12", "4_cp312", 0, &[]),
            rec(
                "orjson",
                "3.11.4",
                "py312_0",
                0,
                &["python_abi 3.12.* *_cp312"],
            ),
        ]
        .into_iter()
        .map(|r| on(platform, r))
        .collect()
    }

    fn py_coords(platform: &str, python: &str) -> Coordinates {
        Coordinates::new(ENV, platform).with_python(python)
    }

    #[test]
    fn release_cells_rejects_cell_with_different_locks() {
        let (registry, root) = temp_registry("cells-different-locks");
        let linux = lock_bytes(&[("linux-64", base_records("linux-64"))]);
        let osx = lock_bytes(&[("osx-arm64", base_records("osx-arm64"))]);
        registry
            .publish(&Coordinates::new(ENV, "linux-64"), "1.3.0", &linux)
            .unwrap();
        registry
            .publish(&Coordinates::new(ENV, "osx-arm64"), "1.3.0", &osx)
            .unwrap();

        let err =
            release_cells(&registry, ENV, &Label::Latest, "linux-64", None, None).unwrap_err();
        assert!(
            err.to_string()
                .contains("cell default has different locks per platform"),
            "{err}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn release_cells_resolve_label_across_python_cells() {
        let (registry, root) = temp_registry("cells-python");
        let py311 = two_platform_lock();
        let py312 = lock_bytes(&[
            ("linux-64", py312_records("linux-64")),
            ("osx-arm64", py312_records("osx-arm64")),
        ]);
        let old = lock_bytes(&[("linux-64", base_records("linux-64"))]);
        registry
            .publish(&py_coords("linux-64", "3.11"), "1.2.0", &old)
            .unwrap();
        for platform in ["linux-64", "osx-arm64"] {
            registry
                .publish(&py_coords(platform, "3.11"), "1.3.0", &py311)
                .unwrap();
            registry
                .publish(&py_coords(platform, "3.12"), "1.3.0", &py312)
                .unwrap();
        }

        let (version, cells) =
            release_cells(&registry, ENV, &Label::Latest, "linux-64", None, None).unwrap();
        assert_eq!(version, "1.3.0");
        let stems: Vec<&str> = cells.iter().map(|c| c.stem.as_str()).collect();
        assert_eq!(stems, ["default-py3.11", "default-py3.12"]);
        assert_eq!(
            cells[0].coords,
            [
                py_coords("linux-64", "3.11"),
                py_coords("osx-arm64", "3.11")
            ]
        );

        let (version, cells) =
            release_cells(&registry, ENV, &Label::LatestButOne, "linux-64", None, None).unwrap();
        assert_eq!(version, "1.2.0");
        assert_eq!(cells.len(), 1);

        let (_, cells) = release_cells(
            &registry,
            ENV,
            &Label::Latest,
            "linux-64",
            Some("3.12"),
            None,
        )
        .unwrap();
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].stem, "default-py3.12");
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn patch_release_keeps_untouched_cells_and_bands_sidecar() {
        let (registry, root) = temp_registry("patch-release-cells");
        let py311 = lock_bytes(&[("linux-64", base_records("linux-64"))]);
        let py312 = lock_bytes(&[("linux-64", py312_records("linux-64"))]);
        let manifest = "project:\n  name: demo\n";
        registry
            .publish_with_manifest(
                &py_coords("linux-64", "3.11"),
                "1.3.0",
                &py311,
                Some(manifest.as_bytes()),
            )
            .unwrap();
        registry
            .publish_with_manifest(
                &py_coords("linux-64", "3.12"),
                "1.3.0",
                &py312,
                Some(manifest.as_bytes()),
            )
            .unwrap();

        let mut e = orjson_entry(&["linux-64"]);
        e.applies_to.python = vec!["3.11".to_string()];
        let cells = patch_release(
            &registry,
            ENV,
            &Label::Latest,
            "linux-64",
            None,
            None,
            &patch_file(vec![e]),
            &CandidateSource::Resolved,
        )
        .await
        .unwrap();

        assert_eq!(cells.len(), 2);
        let (stem, patched) = &cells[0];
        assert_eq!(stem, "default-py3.11");
        assert_eq!(
            version_of(&patched.bytes, "linux-64", "orjson").as_deref(),
            Some("3.13.0")
        );
        assert_eq!(
            extract_manifest(&patched.bytes).unwrap().as_deref(),
            Some(manifest)
        );
        let from = PatchBand::read(&patched.bytes)
            .unwrap()
            .unwrap()
            .patched_from
            .unwrap();
        assert_eq!(from.lock, content_address(&py311));
        assert_eq!(from.version.as_deref(), Some("1.3.0"));

        assert_eq!(cells[1].0, "default-py3.12");
        assert_eq!(cells[1].1.bytes, py312);
        assert!(cells[1].1.report.applied.is_empty());
        std::fs::remove_dir_all(&root).ok();
    }
}
