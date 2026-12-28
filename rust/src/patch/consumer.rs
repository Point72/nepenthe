//! Patching at install time: picking the patch set an install applies,
//! applying it to the lock being installed, and recording the result in the
//! prefix.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::backend::SpecStore;
use crate::registry::{content_address, Registry};

use super::{
    apply_patches, BaseInfo, CandidateSource, FailedPatch, PatchError, PatchFile, PatchReport,
    Policy,
};

const RECORD_FILE: &str = "nepenthe-patches.yaml";

const UNRESOLVED_WARNING: &str =
    "patch set is not resolved; candidates come from live channels and can differ between machines";

/// Which patch set an install applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchChoice {
    /// The registry's default patch set, when it has one.
    RegistryDefault,
    /// The patch file at this local path or spec URL, instead of the default.
    File(String),
    /// No patches.
    Off,
}

/// The `patches` key of a `[tool.nepenthe]` or run config: a patch file's
/// path or spec URL, or `true`/`false` to turn the registry default on or off.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum PatchesKey {
    Url(String),
    Enabled(bool),
}

impl PatchesKey {
    /// The choice a config's key makes. An absent key means the registry
    /// default.
    pub fn choice(key: Option<&Self>) -> PatchChoice {
        match key {
            None | Some(PatchesKey::Enabled(true)) => PatchChoice::RegistryDefault,
            Some(PatchesKey::Enabled(false)) => PatchChoice::Off,
            Some(PatchesKey::Url(location)) => PatchChoice::File(location.clone()),
        }
    }

    /// Like [`choice`](Self::choice), for a key read from a config file in
    /// `dir`: a relative patch-file path is taken relative to `dir`.
    pub fn choice_in(key: Option<&Self>, dir: &Path) -> PatchChoice {
        match Self::choice(key) {
            PatchChoice::File(location)
                if !crate::producer::is_spec_url(&location)
                    && Path::new(&location).is_relative() =>
            {
                PatchChoice::File(dir.join(location).display().to_string())
            }
            choice => choice,
        }
    }
}

/// A patch set ready to apply, with its content address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedPatchSet {
    pub address: String,
    pub file: PatchFile,
}

/// Load and check the patch set `choice` names, as the set to apply (`None`
/// when patches are off, `RegistryDefault` has no registry, or the registry
/// has no default) and a warning. A registry default that can't be read or
/// applied is skipped with that warning, so the install goes on unpatched;
/// an explicit patch file a consumer can't apply is an error.
pub fn load_patch_choice(
    choice: &PatchChoice,
    registry: Option<&Registry>,
) -> Result<(Option<LoadedPatchSet>, Option<String>), PatchError> {
    match choice {
        PatchChoice::Off => Ok((None, None)),
        PatchChoice::RegistryDefault => {
            let Some(registry) = registry else {
                return Ok((None, None));
            };
            let loaded = registry
                .default_patch_set()
                .map_err(PatchError::from)
                .and_then(|set| {
                    set.map(|(address, bytes)| parse_set(address, &bytes))
                        .transpose()
                });
            Ok(match loaded {
                Ok(loaded) => (loaded, None),
                Err(e) => (
                    None,
                    Some(format!("registry default patch set unavailable: {e}")),
                ),
            })
        }
        PatchChoice::File(location) => {
            let bytes = crate::producer::fetch_spec(&SpecStore::new(), location)
                .map_err(|e| PatchError::Fetch(format!("{location}: {e}")))?;
            Ok((Some(parse_set(content_address(&bytes), &bytes)?), None))
        }
    }
}

/// Parse and check a patch set for a consumer.
fn parse_set(address: String, bytes: &[u8]) -> Result<LoadedPatchSet, PatchError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| PatchError::Parse(format!("patch set is not UTF-8: {e}")))?;
    let file = PatchFile::from_yaml_str(text)?;
    file.validate()?;
    file.validate_for_consumer()?;
    Ok(LoadedPatchSet { address, file })
}

/// The patches an install applied, stored in the prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct PrefixPatchRecord {
    /// Content address of the patch set.
    pub patch_set: String,
    /// Ids applied, in file order.
    pub applied: Vec<String>,
    pub failed: Vec<FailedPatch>,
}

impl PrefixPatchRecord {
    /// Write the record into `prefix`'s `conda-meta`. It is YAML because
    /// conda reads every `*.json` there as a package record.
    pub fn write(&self, prefix: &Path) -> io::Result<()> {
        let yaml = serde_yaml::to_string(self).map_err(io::Error::other)?;
        std::fs::write(prefix.join("conda-meta").join(RECORD_FILE), yaml)
    }

    /// Read the record from `prefix`; `None` when the prefix has none.
    pub fn read(prefix: &Path) -> Result<Option<Self>, PatchError> {
        match std::fs::read_to_string(prefix.join("conda-meta").join(RECORD_FILE)) {
            Ok(text) => serde_yaml::from_str(&text)
                .map(Some)
                .map_err(|e| PatchError::Parse(format!("{RECORD_FILE}: {e}"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(PatchError::Lock(format!("reading {RECORD_FILE}: {e}"))),
        }
    }

    /// Remove a record left by an earlier install, if any.
    pub(crate) fn remove(prefix: &Path) -> io::Result<()> {
        match std::fs::remove_file(prefix.join("conda-meta").join(RECORD_FILE)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }
}

/// Apply `loaded` to the `platform` of a lock about to be installed. Failed
/// entries are reported, not raised. An unresolved set takes candidates from
/// `channels` and is reported with a warning, as its results can drift.
/// Without a patch set the bytes come back unchanged and there is nothing to
/// record.
pub async fn patch_for_install(
    lock_bytes: Vec<u8>,
    environment: &str,
    platform: &str,
    base: &BaseInfo,
    loaded: Option<&LoadedPatchSet>,
    channels: impl FnOnce() -> CandidateSource,
) -> Result<(Vec<u8>, Option<(PrefixPatchRecord, PatchReport)>), PatchError> {
    let Some(loaded) = loaded else {
        return Ok((lock_bytes, None));
    };
    let source = if loaded.file.is_resolved() {
        CandidateSource::Resolved
    } else {
        channels()
    };
    let mut patched = apply_patches(
        &lock_bytes,
        environment,
        base,
        &loaded.file,
        Policy::Consumer,
        &source,
        Some(platform),
    )
    .await?;
    if matches!(source, CandidateSource::Channels { .. }) {
        patched.report.warnings.push(UNRESOLVED_WARNING.to_string());
    }
    let record = PrefixPatchRecord {
        patch_set: loaded.address.clone(),
        applied: patched
            .report
            .applied
            .iter()
            .map(|a| a.id.clone())
            .collect(),
        failed: patched.report.failed.clone(),
    };
    Ok((patched.bytes, Some((record, patched.report))))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::str::FromStr;

    use rattler_conda_types::{
        package::DistArchiveIdentifier, PackageName, PackageRecord, RepoDataRecord, Subdir,
        VersionWithSource,
    };
    use rattler_lock::{PlatformData, PlatformName};

    use super::*;
    use crate::registry::content_address;

    const DROP_FOO: &str = "patches:\n  - id: drop-foo\n    remove: [foo]\n    exclude-newer: \"2026-12-10T00:00:00Z\"\n";

    fn temp_dir(name: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("nepenthe-consumer-{name}-{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn record() -> PrefixPatchRecord {
        PrefixPatchRecord {
            patch_set: "sha256-abc".to_string(),
            applied: vec!["orjson-meteorjson".to_string()],
            failed: vec![FailedPatch {
                id: "numpy-fix".to_string(),
                platform: "linux-64".to_string(),
                reason: "no candidates for numpy ==2.0 on linux-64".to_string(),
            }],
        }
    }

    fn lock_with_foo() -> Vec<u8> {
        let mut pr = PackageRecord::new(
            PackageName::from_str("foo").unwrap(),
            VersionWithSource::from_str("1.0").unwrap(),
            "0".parse().unwrap(),
        );
        pr.subdir = "linux-64".to_string();
        let record = RepoDataRecord {
            package_record: pr,
            identifier: "foo-1.0-0.conda".parse::<DistArchiveIdentifier>().unwrap(),
            url: url::Url::parse("https://example.com/c/linux-64/foo-1.0-0.conda").unwrap(),
            channel: Some("https://example.com/c".to_string()),
        };
        let platform = PlatformData {
            name: PlatformName::try_from("linux-64").unwrap(),
            subdir: Subdir::Linux64,
            virtual_packages: Vec::new(),
        };
        crate::export::lockfile_from_records(
            "app",
            vec!["https://example.com/c".into()],
            vec![(platform, vec![record])],
        )
        .unwrap()
        .render_to_string()
        .unwrap()
        .into_bytes()
    }

    fn base() -> BaseInfo {
        BaseInfo {
            environment: "app".to_string(),
            version: Some("1.0.0".to_string()),
            variant: None,
        }
    }

    #[test]
    fn file_choice_loads_and_addresses() {
        let dir = temp_dir("file");
        let path = dir.join("patches.yaml");
        std::fs::write(&path, DROP_FOO).unwrap();

        let choice = PatchChoice::File(path.display().to_string());
        let (loaded, warning) = load_patch_choice(&choice, None).unwrap();
        let loaded = loaded.unwrap();
        assert_eq!(warning, None);
        assert_eq!(loaded.address, content_address(DROP_FOO.as_bytes()));
        assert_eq!(loaded.file.patches[0].id, "drop-foo");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn file_choice_with_solve_entry_is_error() {
        let dir = temp_dir("solve");
        let path = dir.join("patches.yaml");
        std::fs::write(
            &path,
            "patches:\n  - id: resolve-orjson\n    upgrade: [orjson]\n    mode: solve\n",
        )
        .unwrap();

        let choice = PatchChoice::File(path.display().to_string());
        let err = load_patch_choice(&choice, None).unwrap_err();
        assert!(err.to_string().contains("resolve-orjson"), "{err}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn registry_default_without_registry_is_none() {
        assert_eq!(
            load_patch_choice(&PatchChoice::RegistryDefault, None).unwrap(),
            (None, None)
        );
        assert_eq!(
            load_patch_choice(&PatchChoice::Off, None).unwrap(),
            (None, None)
        );
    }

    fn file_registry(dir: &Path) -> Registry {
        Registry::new(SpecStore::new(), format!("file://{}", dir.display()))
    }

    /// The registry default's load outcome, which must not be an error.
    fn load_default(registry: &Registry) -> (Option<LoadedPatchSet>, Option<String>) {
        load_patch_choice(&PatchChoice::RegistryDefault, Some(registry)).unwrap()
    }

    #[test]
    fn registry_default_loads_published_set() {
        let dir = temp_dir("default");
        let registry = file_registry(&dir);
        assert_eq!(load_default(&registry), (None, None));

        let entry = registry.publish_patch_set(DROP_FOO.as_bytes()).unwrap();
        let (loaded, warning) = load_default(&registry);
        assert_eq!(warning, None);
        assert_eq!(loaded.unwrap().address, entry.address);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unreadable_registry_default_warns() {
        let dir = temp_dir("unreadable");
        // A directory where the history file belongs fails to read with an
        // error other than not-found, as a denied S3 read does.
        std::fs::create_dir_all(dir.join("patch-sets.yaml")).unwrap();
        let (loaded, warning) = load_default(&file_registry(&dir));
        assert!(loaded.is_none());
        let warning = warning.unwrap();
        assert!(
            warning.starts_with("registry default patch set unavailable: "),
            "{warning}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn corrupt_registry_default_warns() {
        let dir = temp_dir("corrupt");
        let registry = file_registry(&dir);
        let entry = registry.publish_patch_set(DROP_FOO.as_bytes()).unwrap();

        std::fs::write(
            dir.join("patches").join(format!("{}.yaml", entry.address)),
            "x",
        )
        .unwrap();
        let (loaded, warning) = load_default(&registry);
        assert!(loaded.is_none());
        assert!(warning.unwrap().contains("integrity"), "integrity mismatch");

        std::fs::write(dir.join("patch-sets.yaml"), "history: [").unwrap();
        let (loaded, warning) = load_default(&registry);
        assert!(loaded.is_none());
        assert!(warning.is_some());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn registry_default_a_consumer_cannot_apply_warns() {
        let dir = temp_dir("default-solve");
        let registry = file_registry(&dir);
        registry
            .publish_patch_set(
                b"patches:\n  - id: resolve-orjson\n    upgrade: [orjson]\n    mode: solve\n",
            )
            .unwrap();
        let (loaded, warning) = load_default(&registry);
        assert!(loaded.is_none());
        assert!(warning.unwrap().contains("resolve-orjson"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn prefix_record_round_trips() {
        let prefix = temp_dir("record");
        std::fs::create_dir_all(prefix.join("conda-meta")).unwrap();
        assert_eq!(PrefixPatchRecord::read(&prefix).unwrap(), None);

        record().write(&prefix).unwrap();
        assert_eq!(PrefixPatchRecord::read(&prefix).unwrap(), Some(record()));

        std::fs::remove_dir_all(&prefix).ok();
    }

    #[test]
    fn prefix_record_accepts_unknown_fields() {
        let prefix = temp_dir("record-unknown");
        std::fs::create_dir_all(prefix.join("conda-meta")).unwrap();
        std::fs::write(
            prefix.join("conda-meta").join(RECORD_FILE),
            "patch-set: sha256-abc\napplied: [a]\nfailed:\n- id: b\n  platform: linux-64\n  \
             reason: no candidates\n  hint: retry\ninstalled-at: 2026-12-10\n",
        )
        .unwrap();
        let record = PrefixPatchRecord::read(&prefix).unwrap().unwrap();
        assert_eq!(record.applied, ["a"]);
        assert_eq!(record.failed[0].id, "b");

        std::fs::remove_dir_all(&prefix).ok();
    }

    #[test]
    fn prefix_record_is_not_json() {
        let prefix = temp_dir("not-json");
        let meta = prefix.join("conda-meta");
        std::fs::create_dir_all(&meta).unwrap();

        record().write(&prefix).unwrap();
        let names: Vec<String> = std::fs::read_dir(&meta)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["nepenthe-patches.yaml"]);

        std::fs::remove_dir_all(&prefix).ok();
    }

    #[tokio::test]
    async fn patch_for_install_applies_resolved_set_and_records_it() {
        let loaded = LoadedPatchSet {
            address: content_address(DROP_FOO.as_bytes()),
            file: PatchFile::from_yaml_str(DROP_FOO).unwrap(),
        };
        let lock = lock_with_foo();
        let (bytes, patched) = patch_for_install(
            lock.clone(),
            "app",
            "linux-64",
            &base(),
            Some(&loaded),
            || panic!("a resolved set needs no channels"),
        )
        .await
        .unwrap();

        assert_ne!(bytes, lock);
        let (record, report) = patched.unwrap();
        assert_eq!(record.patch_set, loaded.address);
        assert_eq!(record.applied, ["drop-foo"]);
        assert!(record.failed.is_empty());
        assert_eq!(
            report.summary_line().as_deref(),
            Some("applied patches: drop-foo (validate)")
        );
        assert!(report.warnings.is_empty());
    }

    #[tokio::test]
    async fn patch_for_install_warns_for_unresolved_set() {
        let yaml = "patches:\n  - id: add-bar\n    add: [bar]\n    \
                    applies-to: {platform: [osx-arm64]}\n    \
                    exclude-newer: \"2026-12-10T00:00:00Z\"\n";
        let loaded = LoadedPatchSet {
            address: content_address(yaml.as_bytes()),
            file: PatchFile::from_yaml_str(yaml).unwrap(),
        };
        assert!(!loaded.file.is_resolved());
        let (_, patched) = patch_for_install(
            lock_with_foo(),
            "app",
            "linux-64",
            &base(),
            Some(&loaded),
            || CandidateSource::Channels {
                channels: Vec::new(),
                settings: Default::default(),
            },
        )
        .await
        .unwrap();
        let (_, report) = patched.unwrap();
        assert_eq!(report.warnings, [UNRESOLVED_WARNING]);
    }

    #[tokio::test]
    async fn patch_for_install_without_set_returns_bytes() {
        let lock = lock_with_foo();
        let (bytes, patched) =
            patch_for_install(lock.clone(), "app", "linux-64", &base(), None, || {
                panic!("nothing to apply")
            })
            .await
            .unwrap();
        assert_eq!(bytes, lock);
        assert!(patched.is_none());
    }
}
