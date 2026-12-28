//! Patch file model and `applies-to` matching.
//!
//! A patch file lists small package changes to apply to frozen conda locks.
//! This module holds the file model, its validation, and the matching of an
//! entry's `applies-to` filter against a base release.

use std::collections::BTreeMap;
use std::fmt;

use rattler_conda_types::RepoDataRecord;
use serde::{Deserialize, Serialize};

use crate::embed::EmbedError;
use crate::registry::RegistryError;
use crate::solve::SolveError;

mod apply;
mod consumer;
mod produce;
mod resolve;
mod select;

pub use apply::{
    apply_patches, lock_diff, patch_release, publish_patched, release_cells, release_channels,
    AppliedPatch, CandidateSource, FailedPatch, PatchReport, PatchedLock, Policy, ReleaseCell,
};
pub use consumer::{
    load_patch_choice, patch_for_install, LoadedPatchSet, PatchChoice, PatchesKey,
    PrefixPatchRecord,
};
pub use produce::{load_patch_file, patch_target, PatchTarget, PatchedTarget};
pub use resolve::resolve_patch_file;
pub(crate) use select::{apply_entry, parse_virtual_packages, EntryResult};

/// Errors raised while reading, validating, or applying a patch file.
#[derive(Debug)]
pub enum PatchError {
    /// The patch file YAML could not be parsed or serialized.
    Parse(String),
    /// The patch file is well-formed YAML but violates a rule.
    Invalid(String),
    /// An entry failed to apply on a platform.
    Entry {
        id: String,
        platform: String,
        reason: String,
    },
    /// Reading or rewriting the lock failed.
    Lock(String),
    /// Solving failed.
    Solve(SolveError),
    /// Resolving or pulling from the registry failed.
    Registry(RegistryError),
    /// Embedding or extracting a lock band failed.
    Embed(EmbedError),
    /// Fetching a patch file or repodata failed.
    Fetch(String),
    /// A producer-level failure, shown as is.
    Message(String),
}

impl fmt::Display for PatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PatchError::Parse(msg) => write!(f, "invalid patch file: {msg}"),
            PatchError::Invalid(msg) => write!(f, "invalid patch file: {msg}"),
            PatchError::Entry {
                id,
                platform,
                reason,
            } => write!(f, "patch {id} failed on {platform}: {reason}"),
            PatchError::Lock(msg) => write!(f, "patching lock failed: {msg}"),
            PatchError::Solve(e) => write!(f, "{e}"),
            PatchError::Registry(e) => write!(f, "{e}"),
            PatchError::Embed(e) => write!(f, "{e}"),
            PatchError::Fetch(msg) => write!(f, "fetching patches failed: {msg}"),
            PatchError::Message(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for PatchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            PatchError::Solve(e) => Some(e),
            PatchError::Registry(e) => Some(e),
            PatchError::Embed(e) => Some(e),
            _ => None,
        }
    }
}

impl From<SolveError> for PatchError {
    fn from(e: SolveError) -> Self {
        PatchError::Solve(e)
    }
}

impl From<RegistryError> for PatchError {
    fn from(e: RegistryError) -> Self {
        PatchError::Registry(e)
    }
}

impl From<EmbedError> for PatchError {
    fn from(e: EmbedError) -> Self {
        PatchError::Embed(e)
    }
}

/// How an entry picks and applies records.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Override with the best candidate even if its dependencies are unmet.
    Force,
    /// Require every dependency of the patched set to be satisfied.
    #[default]
    Validate,
    /// Re-solve against the base's root specs (producer side only).
    Solve,
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Mode::Force => "force",
            Mode::Validate => "validate",
            Mode::Solve => "solve",
        })
    }
}

/// Filter selecting the bases, platforms, and pythons an entry applies to.
/// An omitted axis matches everything.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields, default)]
pub struct AppliesTo {
    /// Glob over the environment name; only `*` is special.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// Semver range over the base release's own version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Conda subdirs, e.g. `linux-64`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub platform: Vec<String>,
    /// Python `major.minor` strings, e.g. `3.11`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub python: Vec<String>,
    /// Release variants, e.g. `cpu`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub variant: Vec<String>,
}

impl AppliesTo {
    fn is_default(&self) -> bool {
        *self == AppliesTo::default()
    }
}

/// One patch: what to change, where it applies, and how.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct PatchEntry {
    /// Unique within the file; recorded in the lock once applied.
    pub id: String,
    #[serde(default, skip_serializing_if = "AppliesTo::is_default")]
    pub applies_to: AppliesTo,
    /// Specs changed only where the lock already has the package.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upgrade: Vec<String>,
    /// Specs added, or changed if present.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add: Vec<String>,
    /// Package names to drop.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove: Vec<String>,
    #[serde(default)]
    pub mode: Mode,
    /// Solve only: cap on added + removed + changed records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_changes: Option<usize>,
    /// Repodata cutoff (RFC 3339) for picking records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_newer: Option<String>,
    /// Candidate records embedded by `patches resolve`, keyed by platform.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub resolved: BTreeMap<String, Vec<RepoDataRecord>>,
}

fn default_channels() -> Vec<String> {
    vec!["conda-forge".to_string()]
}

/// A one-off patch or a published set of patches, applied in file order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchFile {
    /// Channels queried when resolving candidates.
    #[serde(default = "default_channels")]
    pub channels: Vec<String>,
    pub patches: Vec<PatchEntry>,
}

impl PatchFile {
    /// Parse a patch file from YAML. Rule checks are left to [`validate`](Self::validate).
    pub fn from_yaml_str(text: &str) -> Result<Self, PatchError> {
        serde_yaml::from_str(text).map_err(|e| PatchError::Parse(e.to_string()))
    }

    pub fn to_yaml(&self) -> Result<String, PatchError> {
        serde_yaml::to_string(self).map_err(|e| PatchError::Parse(e.to_string()))
    }

    /// Check rules that hold wherever the file is used.
    pub fn validate(&self) -> Result<(), PatchError> {
        let mut seen = std::collections::BTreeSet::new();
        for entry in &self.patches {
            if entry.id.trim().is_empty() {
                return Err(PatchError::Invalid("patch id must not be empty".into()));
            }
            if !seen.insert(entry.id.as_str()) {
                return Err(PatchError::Invalid(format!(
                    "duplicate patch id `{}`",
                    entry.id
                )));
            }
            if entry.max_changes.is_some() && entry.mode != Mode::Solve {
                return Err(PatchError::Invalid(format!(
                    "patch `{}`: max-changes only applies to mode solve",
                    entry.id
                )));
            }
            if let Some(range) = &entry.applies_to.version {
                semver::VersionReq::parse(range).map_err(|e| {
                    PatchError::Invalid(format!(
                        "patch `{}`: bad version range `{range}`: {e}",
                        entry.id
                    ))
                })?;
            }
        }
        Ok(())
    }

    /// Whether the file can be applied from its embedded candidates alone:
    /// no entry solves, and every entry with `upgrade` or `add` specs is
    /// resolved.
    pub fn is_resolved(&self) -> bool {
        self.patches.iter().all(|e| {
            e.mode != Mode::Solve
                && (e.upgrade.is_empty() && e.add.is_empty() || !e.resolved.is_empty())
        })
    }

    /// Check what a consumer needs on top of [`validate`](Self::validate):
    /// consumers never solve, and need frozen candidates or a repodata cutoff.
    pub fn validate_for_consumer(&self) -> Result<(), PatchError> {
        for entry in &self.patches {
            if entry.mode == Mode::Solve {
                return Err(PatchError::Invalid(format!(
                    "patch `{}` uses mode solve, which only runs on the producer side",
                    entry.id
                )));
            }
            if entry.resolved.is_empty() && entry.exclude_newer.is_none() {
                return Err(PatchError::Invalid(format!(
                    "patch `{}` is neither resolved nor has exclude-newer; run \
                     `nepenthe patches resolve` or set exclude-newer",
                    entry.id
                )));
            }
        }
        Ok(())
    }
}

/// The base lock a patched lock came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct PatchedFrom {
    /// The base release's version, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Registry address or path of the base lock.
    pub lock: String,
}

/// An entry in a patches band and the platforms it was applied on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct AppliedEntry {
    /// Sorted subdirs the entry changed.
    pub platforms: Vec<String>,
    /// The entry as given in the patch file, including `resolved`.
    pub entry: PatchEntry,
}

/// Provenance recorded in a patched lock's patches band.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct PatchBand {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patched_from: Option<PatchedFrom>,
    /// Entries applied so far, in order.
    #[serde(default)]
    pub applied: Vec<AppliedEntry>,
}

impl PatchBand {
    /// Read the patches band from lock bytes; `None` when the lock has none.
    pub fn read(lock_bytes: &[u8]) -> Result<Option<Self>, PatchError> {
        match crate::embed::extract_patches(lock_bytes)? {
            Some(yaml) => serde_yaml::from_str(&yaml)
                .map(Some)
                .map_err(|e| PatchError::Parse(e.to_string())),
            None => Ok(None),
        }
    }

    pub fn to_yaml(&self) -> Result<String, PatchError> {
        serde_yaml::to_string(self).map_err(|e| PatchError::Parse(e.to_string()))
    }

    /// Whether the entry `id` was already applied on `platform`.
    pub fn is_applied(&self, id: &str, platform: &str) -> bool {
        self.applied
            .iter()
            .any(|a| a.entry.id == id && a.platforms.iter().any(|p| p == platform))
    }

    /// Record `entry` as applied on `platform`: an id already in the band
    /// gains the platform, a new id is appended.
    pub fn record_applied(&mut self, entry: &PatchEntry, platform: &str) {
        match self.applied.iter_mut().find(|a| a.entry.id == entry.id) {
            Some(applied) => {
                applied.platforms.push(platform.to_string());
                applied.platforms.sort();
                applied.platforms.dedup();
            }
            None => self.applied.push(AppliedEntry {
                platforms: vec![platform.to_string()],
                entry: entry.clone(),
            }),
        }
    }
}

/// The axes of a base release that `applies-to` filters against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseInfo {
    pub environment: String,
    pub version: Option<String>,
    pub variant: Option<String>,
}

/// Result of matching one entry against one base cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AxisMatch {
    Match,
    NoMatch,
    /// The filter names an axis whose value is not known; carries the axis.
    Unknown(&'static str),
}

impl AppliesTo {
    /// Match against a base on one platform. Axes are checked in the order
    /// environment, platform, version, python, variant; the first `NoMatch`
    /// wins over any later `Unknown`.
    pub fn matches(&self, base: &BaseInfo, platform: &str, python: Option<&str>) -> AxisMatch {
        if let Some(pattern) = &self.environment {
            if !glob_match(pattern, &base.environment) {
                return AxisMatch::NoMatch;
            }
        }
        if !self.platform.is_empty() && !self.platform.iter().any(|p| p == platform) {
            return AxisMatch::NoMatch;
        }
        let mut unknown = None;
        if let Some(range) = &self.version {
            match version_in_range(range, base.version.as_deref()) {
                Some(true) => {}
                Some(false) => return AxisMatch::NoMatch,
                None => unknown = unknown.or(Some("version")),
            }
        }
        if !self.python.is_empty() {
            match python {
                Some(py) if self.python.iter().any(|p| p == py) => {}
                Some(_) => return AxisMatch::NoMatch,
                None => unknown = unknown.or(Some("python")),
            }
        }
        if !self.variant.is_empty() {
            match base.variant.as_deref() {
                Some(v) if self.variant.iter().any(|s| s == v) => {}
                Some(_) => return AxisMatch::NoMatch,
                None => unknown = unknown.or(Some("variant")),
            }
        }
        unknown.map_or(AxisMatch::Match, AxisMatch::Unknown)
    }
}

/// `Some(in_range)`, or `None` when the version is absent or either side does
/// not parse. Short versions like `1.3` are padded to `1.3.0`.
fn version_in_range(range: &str, version: Option<&str>) -> Option<bool> {
    let req = semver::VersionReq::parse(range).ok()?;
    let version = version?;
    let mut parts: Vec<&str> = version.split('.').collect();
    while parts.len() < 3 {
        parts.push("0");
    }
    let parsed = semver::Version::parse(&parts.join(".")).ok()?;
    Some(req.matches(&parsed))
}

/// Glob match where `*` matches any run of characters and nothing else is
/// special.
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && pattern[p] == '*' {
            backtrack = Some((p, t));
            p += 1;
        } else if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if let Some((bp, bt)) = backtrack {
            backtrack = Some((bp, bt + 1));
            p = bp + 1;
            t = bt + 1;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

/// The `major.minor` of the lock's `python` record, if it has one.
pub fn lock_python(records: &[RepoDataRecord]) -> Option<String> {
    let record = records
        .iter()
        .find(|r| r.package_record.name.as_normalized() == "python")?;
    let (major, minor) = record.package_record.version.as_major_minor()?;
    Some(format!("{major}.{minor}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rattler_conda_types::package::DistArchiveIdentifier;
    use rattler_conda_types::{PackageName, PackageRecord, VersionWithSource};
    use std::str::FromStr;
    use url::Url;

    const SPEC_EXAMPLE: &str = r#"
patches:
  - id: orjson-meteorjson
    applies-to:
      environment: "*"
      version: "<1.4.0"
      platform: [linux-64, osx-arm64]
      python: ["3.11", "3.12"]
      variant: [cpu]
    upgrade: ["orjson ==3.13.0"]
    add: []
    remove: []
    mode: validate
    max-changes: 5
    exclude-newer: "2026-12-11T00:00:00Z"
"#;

    fn file(yaml: &str) -> PatchFile {
        PatchFile::from_yaml_str(yaml).unwrap()
    }

    fn record(name: &str, version: &str) -> RepoDataRecord {
        let pr = PackageRecord::new(
            PackageName::from_str(name).unwrap(),
            VersionWithSource::from_str(version).unwrap(),
            "h0_0".parse().unwrap(),
        );
        RepoDataRecord {
            package_record: pr,
            identifier: format!("{name}-{version}-h0_0.conda")
                .parse::<DistArchiveIdentifier>()
                .unwrap(),
            url: Url::parse(&format!(
                "https://example.com/conda-forge/linux-64/{name}-{version}-h0_0.conda"
            ))
            .unwrap(),
            channel: Some("https://example.com/conda-forge".to_string()),
        }
    }

    fn base(environment: &str, version: Option<&str>, variant: Option<&str>) -> BaseInfo {
        BaseInfo {
            environment: environment.to_string(),
            version: version.map(String::from),
            variant: variant.map(String::from),
        }
    }

    fn applies(yaml: &str) -> AppliesTo {
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn parses_spec_example() {
        let f = file(SPEC_EXAMPLE);
        assert_eq!(f.channels, vec!["conda-forge"]);
        let p = &f.patches[0];
        assert_eq!(p.id, "orjson-meteorjson");
        assert_eq!(p.mode, Mode::Validate);
        assert_eq!(p.upgrade, vec!["orjson ==3.13.0"]);
        assert_eq!(p.max_changes, Some(5));
        assert_eq!(p.exclude_newer.as_deref(), Some("2026-12-11T00:00:00Z"));
        assert_eq!(p.applies_to.platform, vec!["linux-64", "osx-arm64"]);
    }

    #[test]
    fn validate_rejects_duplicate_ids() {
        let f = file("patches:\n  - {id: a, mode: force}\n  - {id: a, mode: force}\n");
        assert!(matches!(f.validate(), Err(PatchError::Invalid(_))));
    }

    #[test]
    fn validate_rejects_empty_id() {
        let f = file("patches:\n  - {id: '', mode: force}\n");
        assert!(matches!(f.validate(), Err(PatchError::Invalid(_))));
    }

    #[test]
    fn validate_rejects_max_changes_without_solve() {
        let f = file("patches:\n  - {id: a, mode: force, max-changes: 3}\n");
        assert!(matches!(f.validate(), Err(PatchError::Invalid(_))));
        let f = file("patches:\n  - {id: a, mode: solve, max-changes: 3}\n");
        f.validate().unwrap();
    }

    #[test]
    fn validate_rejects_bad_version_range() {
        let f = file("patches:\n  - id: a\n    mode: force\n    applies-to: {version: 'nope'}\n");
        assert!(matches!(f.validate(), Err(PatchError::Invalid(_))));
    }

    #[test]
    fn consumer_rejects_solve_entry() {
        let f = file("patches:\n  - {id: big-bump, mode: solve, exclude-newer: '2026-01-01'}\n");
        f.validate().unwrap();
        let err = f.validate_for_consumer().unwrap_err();
        assert!(err.to_string().contains("big-bump"), "{err}");
    }

    #[test]
    fn consumer_requires_resolved_or_exclude_newer() {
        let f = file("patches:\n  - {id: a, mode: force}\n");
        let err = f.validate_for_consumer().unwrap_err();
        assert!(err.to_string().contains('a'), "{err}");

        let f = file("patches:\n  - {id: a, mode: force, exclude-newer: '2026-01-01'}\n");
        f.validate_for_consumer().unwrap();

        let mut f = file("patches:\n  - {id: a, mode: force}\n");
        f.patches[0]
            .resolved
            .insert("linux-64".to_string(), vec![record("orjson", "3.13.0")]);
        f.validate_for_consumer().unwrap();
    }

    #[test]
    fn unknown_key_rejected() {
        let err = PatchFile::from_yaml_str("patches:\n  - {id: a, mode: force, replace: [x]}\n");
        assert!(matches!(err, Err(PatchError::Parse(_))));
    }

    #[test]
    fn unknown_top_level_key_rejected() {
        let err = PatchFile::from_yaml_str("chanels: [conda-forge]\npatches: []\n");
        assert!(
            matches!(&err, Err(PatchError::Parse(m)) if m.contains("chanels")),
            "{err:?}"
        );
    }

    #[test]
    fn yaml_round_trips_with_resolved() {
        let mut f = file(SPEC_EXAMPLE);
        f.patches[0]
            .resolved
            .insert("linux-64".to_string(), vec![record("orjson", "3.13.0")]);
        let again = PatchFile::from_yaml_str(&f.to_yaml().unwrap()).unwrap();
        assert_eq!(again, f);

        let plain = file(SPEC_EXAMPLE);
        assert!(!plain.to_yaml().unwrap().contains("resolved"));
    }

    #[test]
    fn applies_to_matching() {
        let b = base("app", Some("1.3.0"), Some("cpu"));

        let a = applies("environment: 'ap*'");
        assert_eq!(a.matches(&b, "linux-64", None), AxisMatch::Match);
        assert_eq!(
            a.matches(&base("base", None, None), "linux-64", None),
            AxisMatch::NoMatch
        );

        let a = applies("version: '<1.4.0'");
        assert_eq!(a.matches(&b, "linux-64", None), AxisMatch::Match);
        assert_eq!(
            a.matches(&base("app", Some("1.4.0"), None), "linux-64", None),
            AxisMatch::NoMatch
        );
        assert_eq!(
            a.matches(&base("app", None, None), "linux-64", None),
            AxisMatch::Unknown("version")
        );

        let a = applies("variant: [cpu]");
        assert_eq!(a.matches(&b, "linux-64", None), AxisMatch::Match);
        assert_eq!(
            a.matches(&base("app", None, None), "linux-64", None),
            AxisMatch::Unknown("variant")
        );
        assert_eq!(
            a.matches(&base("app", None, Some("gpu")), "linux-64", None),
            AxisMatch::NoMatch
        );

        let a = applies("python: ['3.11']");
        assert_eq!(a.matches(&b, "linux-64", Some("3.11")), AxisMatch::Match);
        assert_eq!(a.matches(&b, "linux-64", Some("3.12")), AxisMatch::NoMatch);
        assert_eq!(
            a.matches(&b, "linux-64", None),
            AxisMatch::Unknown("python")
        );

        let a = applies("platform: [linux-64]");
        assert_eq!(a.matches(&b, "linux-64", None), AxisMatch::Match);
        assert_eq!(a.matches(&b, "osx-arm64", None), AxisMatch::NoMatch);

        assert_eq!(
            AppliesTo::default().matches(&b, "linux-64", None),
            AxisMatch::Match
        );
    }

    #[test]
    fn first_no_match_wins_over_later_unknown() {
        let a = applies("platform: [linux-64]\nversion: '<1.4.0'\nvariant: [cpu]");
        let b = base("app", None, None);
        assert_eq!(a.matches(&b, "osx-arm64", None), AxisMatch::NoMatch);
        assert_eq!(
            a.matches(&b, "linux-64", None),
            AxisMatch::Unknown("version")
        );
    }

    #[test]
    fn glob_supports_star_only() {
        assert!(glob_match("*", ""));
        assert!(glob_match("a*c", "abbbc"));
        assert!(glob_match("*app*", "my-app-x"));
        assert!(!glob_match("a*c", "abd"));
        assert!(!glob_match("app", "apple"));
        assert!(glob_match("a.c", "a.c"));
        assert!(!glob_match("a.c", "abc"));
    }

    #[test]
    fn lock_python_reads_major_minor() {
        let records = vec![record("orjson", "3.13.0"), record("python", "3.11.9")];
        assert_eq!(lock_python(&records).as_deref(), Some("3.11"));
        assert_eq!(lock_python(&[]), None);
    }

    #[test]
    fn patch_band_round_trips() {
        let entry = file(SPEC_EXAMPLE).patches.remove(0);
        let band = PatchBand {
            patched_from: Some(PatchedFrom {
                version: Some("1.2.0".to_string()),
                lock: "sha256-abc".to_string(),
            }),
            applied: vec![AppliedEntry {
                platforms: vec!["linux-64".to_string(), "osx-arm64".to_string()],
                entry,
            }],
        };
        let lock = crate::embed::embed_manifest("version: 7\n", "project: {}\n").unwrap();
        let lock = crate::embed::embed_patches(&lock, &band.to_yaml().unwrap()).unwrap();
        let back = PatchBand::read(lock.as_bytes()).unwrap().unwrap();
        assert_eq!(back, band);
        assert!(back.is_applied("orjson-meteorjson", "osx-arm64"));
        assert!(!back.is_applied("orjson-meteorjson", "win-64"));
        assert!(!back.is_applied("other", "linux-64"));
        assert_eq!(PatchBand::read(b"version: 7\n").unwrap(), None);
    }

    #[test]
    fn patch_band_accepts_unknown_fields() {
        let yaml = "patched-from:\n  version: 1.2.0\n  lock: sha256-abc\n  signed-by: someone\n\
                    applied:\n- platforms: [linux-64]\n  applied-at: 2026-12-10\n  \
                    entry:\n    id: a\n    remove: [foo]\nsignature: xyz\n";
        let lock = crate::embed::embed_patches("version: 7\n", yaml).unwrap();
        let band = PatchBand::read(lock.as_bytes()).unwrap().unwrap();
        assert_eq!(band.patched_from.as_ref().unwrap().lock, "sha256-abc");
        assert!(band.is_applied("a", "linux-64"));
    }

    #[test]
    fn record_applied_merges_platforms() {
        let mut entries = file(SPEC_EXAMPLE).patches;
        let first = entries.remove(0);
        let mut second = first.clone();
        second.id = "second".to_string();
        let mut band = PatchBand::default();
        band.record_applied(&first, "osx-arm64");
        band.record_applied(&second, "linux-64");
        band.record_applied(&first, "linux-64");
        band.record_applied(&first, "osx-arm64");
        let summary: Vec<(&str, Vec<&str>)> = band
            .applied
            .iter()
            .map(|a| {
                let platforms = a.platforms.iter().map(String::as_str).collect();
                (a.entry.id.as_str(), platforms)
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("orjson-meteorjson", vec!["linux-64", "osx-arm64"]),
                ("second", vec!["linux-64"]),
            ]
        );
    }

    #[test]
    fn is_resolved_needs_candidates_for_every_spec_entry() {
        let mut resolved =
            file("patches:\n- id: up\n  upgrade: [orjson]\n- id: drop\n  remove: [xz]\n");
        assert!(!resolved.is_resolved());
        resolved.patches[0]
            .resolved
            .insert("linux-64".to_string(), Vec::new());
        assert!(resolved.is_resolved(), "remove-only entries need nothing");

        let mut solve = resolved.clone();
        solve.patches[0].mode = Mode::Solve;
        assert!(!solve.is_resolved(), "solve needs channels");

        assert!(file("patches:\n- id: drop\n  remove: [xz]\n").is_resolved());
    }
}
