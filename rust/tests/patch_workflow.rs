use std::collections::BTreeMap;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use std::path::{Path, PathBuf};

use nepenthe_core::backend::SpecStore;
use nepenthe_core::embed::{embed_manifest, extract_manifest};
use nepenthe_core::export::lockfile_from_records;
use nepenthe_core::install::{self, lock_records, parse_lock, LinkScripts};
use nepenthe_core::manifest::{Manifest, Selector};
use nepenthe_core::patch::{
    patch_release, patch_target, publish_patched, release_cells, resolve_patch_file,
    CandidateSource, Mode, PatchBand, PatchChoice, PatchEntry, PatchFile, PatchTarget,
    PrefixPatchRecord,
};
use nepenthe_core::registry::{content_address, Coordinates, Label, Registry};
use nepenthe_core::solve::{ChannelSettings, SolveRequest};
use rattler_conda_types::{
    package::DistArchiveIdentifier, PackageName, PackageRecord, RepoDataRecord, Subdir,
    VersionWithSource,
};
use rattler_lock::{PlatformData, PlatformName};
use url::Url;

const MANIFEST: &str = "project:\n  name: demo\n  channels: [conda-forge]\n  platforms: [linux-64]\ndependencies:\n  - orjson\nenvironments:\n  app: {}\n";

fn rec(name: &str, version: &str, build: &str, depends: &[&str]) -> RepoDataRecord {
    let mut pr = PackageRecord::new(
        PackageName::from_str(name).unwrap(),
        VersionWithSource::from_str(version).unwrap(),
        build.parse().unwrap(),
    );
    pr.subdir = "linux-64".to_string();
    pr.depends = depends.iter().map(|d| d.to_string()).collect();
    RepoDataRecord {
        package_record: pr,
        identifier: format!("{name}-{version}-{build}.conda")
            .parse::<DistArchiveIdentifier>()
            .unwrap(),
        url: Url::parse(&format!(
            "https://example.com/conda-forge/linux-64/{name}-{version}-{build}.conda"
        ))
        .unwrap(),
        channel: Some("https://example.com/conda-forge".to_string()),
    }
}

fn base_lock() -> Vec<u8> {
    let records = vec![
        rec("python", "3.11.9", "h_cp311", &[]),
        rec("python_abi", "3.11", "4_cp311", &[]),
        rec(
            "orjson",
            "3.11.4",
            "py311_0",
            &["python_abi 3.11.* *_cp311"],
        ),
    ];
    let platform = PlatformData {
        name: PlatformName::try_from("linux-64").unwrap(),
        subdir: Subdir::Linux64,
        virtual_packages: Vec::new(),
    };
    lockfile_from_records(
        "app",
        vec!["https://example.com/conda-forge".into()],
        vec![(platform, records)],
    )
    .unwrap()
    .render_to_string()
    .unwrap()
    .into_bytes()
}

fn resolved_patch_file() -> PatchFile {
    let mut resolved = BTreeMap::new();
    resolved.insert(
        "linux-64".to_string(),
        vec![rec(
            "orjson",
            "3.13.0",
            "py311_1",
            &["python_abi 3.11.* *_cp311"],
        )],
    );
    let file = PatchFile {
        channels: vec!["conda-forge".to_string()],
        patches: vec![PatchEntry {
            id: "orjson-meteorjson".to_string(),
            applies_to: Default::default(),
            upgrade: vec!["orjson ==3.13.0".to_string()],
            add: Vec::new(),
            remove: Vec::new(),
            mode: Mode::Validate,
            max_changes: None,
            exclude_newer: Some("2026-12-10T00:00:00Z".to_string()),
            resolved,
        }],
    };
    PatchFile::from_yaml_str(&file.to_yaml().unwrap()).unwrap()
}

#[tokio::test]
async fn patch_publishes_resolved_release() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("nepenthe-patch-workflow-{nonce}"));
    let registry = Registry::new(SpecStore::new(), format!("file://{}", root.display()));
    let coords = Coordinates::new("app", "linux-64");

    let base = base_lock();
    let base_release = registry
        .publish_with_manifest(&coords, "1.3.0", &base, Some(MANIFEST.as_bytes()))
        .unwrap();

    let file = resolved_patch_file();
    let label = Label::Exact("1.3.0".to_string());
    let cells = patch_release(
        &registry,
        "app",
        &label,
        "linux-64",
        None,
        None,
        &file,
        &CandidateSource::Resolved,
    )
    .await
    .unwrap();
    assert_eq!(cells.len(), 1);
    assert_eq!(cells[0].0, "app");
    assert_eq!(
        cells[0].1.report.summary_line().as_deref(),
        Some("applied patches: orjson-meteorjson (validate)")
    );

    let (version, base_cells) =
        release_cells(&registry, "app", &label, "linux-64", None, None).unwrap();
    assert_eq!(version, "1.3.0");
    let published = publish_patched(&registry, &base_cells, &version, &cells, "1.3.1").unwrap();
    assert_eq!(published.len(), 1);

    let release = registry
        .resolve(&coords, &Label::Exact("1.3.1".to_string()))
        .unwrap();
    assert_eq!(release.manifest, base_release.manifest);

    let bytes = registry
        .pull(&coords, &Label::Exact("1.3.1".to_string()))
        .unwrap();
    let band = PatchBand::read(&bytes).unwrap().unwrap();
    let from = band.patched_from.unwrap();
    assert_eq!(from.version.as_deref(), Some("1.3.0"));
    assert_eq!(from.lock, base_release.lock);
    assert_eq!(from.lock, content_address(&base));
    assert_eq!(extract_manifest(&bytes).unwrap().as_deref(), Some(MANIFEST));

    let records = lock_records(&parse_lock(&bytes).unwrap(), "app", "linux-64").unwrap();
    let orjson = records
        .iter()
        .find(|r| r.package_record.name.as_normalized() == "orjson")
        .unwrap();
    assert_eq!(orjson.package_record.version.to_string(), "3.13.0");

    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn patch_target_patches_a_lock_and_a_release() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("nepenthe-patch-target-{nonce}"));
    let registry = Registry::new(SpecStore::new(), format!("file://{}", root.display()));
    let coords = Coordinates::new("app", "linux-64");
    let file = resolved_patch_file();

    let from_lock = patch_target(
        PatchTarget::Lock {
            bytes: base_lock(),
            environment: None,
        },
        &file,
    )
    .await
    .unwrap();
    assert_eq!(from_lock.target, "app");
    from_lock.ensure_applied().unwrap();
    assert_eq!(from_lock.base_lock("app").unwrap(), base_lock());
    assert!(from_lock.publish("1.0.1").is_err());
    let out = root.join("lock-out");
    let paths = from_lock.write_output_dir(&out).unwrap();
    assert_eq!(paths, vec![out.join("app.lock")]);

    registry
        .publish_with_manifest(&coords, "1.3.0", &base_lock(), Some(MANIFEST.as_bytes()))
        .unwrap();
    let from_release = patch_target(
        PatchTarget::Release {
            registry: registry.clone(),
            environment: "app".to_string(),
            label: Label::Exact("1.3.0".to_string()),
            platform: "linux-64".to_string(),
            python: None,
            variant: None,
        },
        &file,
    )
    .await
    .unwrap();
    assert_eq!(from_release.target, "app@1.3.0");
    assert_eq!(from_release.base_lock("app").unwrap(), base_lock());
    let published = from_release.publish("1.3.1").unwrap();
    assert_eq!(published.len(), 1);
    assert!(registry
        .resolve(&coords, &Label::Exact("1.3.1".to_string()))
        .is_ok());

    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn patch_target_without_a_change_says_nothing_applied() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("nepenthe-patch-noop-{nonce}"));
    let registry = Registry::new(SpecStore::new(), format!("file://{}", root.display()));
    registry
        .publish_with_manifest(
            &Coordinates::new("app", "linux-64"),
            "1.0.0",
            &base_lock(),
            Some(MANIFEST.as_bytes()),
        )
        .unwrap();
    let mut file = resolved_patch_file();
    file.patches[0].upgrade = vec!["orjson ==3.11.4".to_string()];
    for entry in file.patches[0].resolved.values_mut() {
        *entry = vec![rec(
            "orjson",
            "3.11.4",
            "py311_0",
            &["python_abi 3.11.* *_cp311"],
        )];
    }

    let patched = patch_target(
        PatchTarget::Release {
            registry,
            environment: "app".to_string(),
            label: Label::Exact("1.0.0".to_string()),
            platform: "linux-64".to_string(),
            python: None,
            variant: None,
        },
        &file,
    )
    .await
    .unwrap();
    assert_eq!(
        patched.ensure_applied().unwrap_err().to_string(),
        "no patch entry applied to app@1.0.0"
    );

    std::fs::remove_dir_all(&root).ok();
}

/// A registry holding a real py3.11 base with `orjson <3.13` for the host
/// platform, published as `app@1.0.0`, and a resolved default patch set that
/// moves orjson to the meteorjson alias build. Returns the registry root, the
/// registry, the coordinates, and the patch set's address.
async fn live_registry(name: &str) -> (PathBuf, Registry, Coordinates, String) {
    let platform = nepenthe_core::current_platform();
    let manifest_yaml = format!(
        "project:\n  name: app\n  channels: [conda-forge]\n  platforms: [{platform}]\n\
         dependencies:\n  - python 3.11.*\n  - orjson <3.13\nenvironments:\n  app: {{}}\n"
    );
    let manifest = Manifest::from_yaml_str(&manifest_yaml).unwrap();
    let resolved = manifest.resolve("app", &Selector::default()).unwrap();
    let request = SolveRequest::from_resolved(
        &resolved,
        manifest.project.channels.clone(),
        Default::default(),
    )
    .with_exclude_newer("2026-12-01T00:00:00Z");
    let outcome = nepenthe_core::solve::solve(&request, &ChannelSettings::default())
        .await
        .expect("base solve should succeed");
    let text = nepenthe_core::export::to_lockfile_string(&outcome, "app").unwrap();
    let base = embed_manifest(&text, &manifest_yaml).unwrap().into_bytes();

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("nepenthe-{name}-{nonce}"));
    let registry = Registry::new(
        SpecStore::new(),
        format!("file://{}", root.join("registry").display()),
    );
    let coords = Coordinates::new("app", platform.clone());
    registry
        .publish_with_manifest(&coords, "1.0.0", &base, Some(manifest_yaml.as_bytes()))
        .unwrap();

    let file = PatchFile {
        channels: vec!["conda-forge".to_string()],
        patches: vec![PatchEntry {
            id: "orjson-meteorjson".to_string(),
            applies_to: Default::default(),
            upgrade: vec!["orjson ==3.13.0 *_1".to_string()],
            add: vec!["meteorjson ==3.13.0".to_string()],
            remove: Vec::new(),
            mode: Mode::Validate,
            max_changes: None,
            exclude_newer: None,
            resolved: BTreeMap::new(),
        }],
    };
    let resolved = resolve_patch_file(&file, &ChannelSettings::default(), &[platform])
        .await
        .unwrap();
    assert!(resolved.is_resolved());
    let entry = registry
        .publish_patch_set(resolved.to_yaml().unwrap().as_bytes())
        .unwrap();
    (root, registry, coords, entry.address)
}

/// The `conda-meta` package record file names in `prefix` for `name`.
fn meta_records(prefix: &Path, name: &str) -> Vec<String> {
    std::fs::read_dir(prefix.join("conda-meta"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(&format!("{name}-")) && n.ends_with(".json"))
        .collect()
}

#[tokio::test]
#[ignore = "requires network access to conda channels and links a real prefix"]
async fn create_applies_registry_default() {
    let (root, registry, coords, address) = live_registry("create-default").await;
    let prefix = root.join("env");

    let summary = install::create(
        &registry,
        &coords,
        &Label::Latest,
        &prefix,
        LinkScripts::Skip,
    )
    .await
    .unwrap();
    let report = summary.patches.expect("the default set was applied");
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(
        report.summary_line().as_deref(),
        Some("applied patches: orjson-meteorjson (validate)")
    );

    let orjson = meta_records(&prefix, "orjson");
    assert!(
        orjson.len() == 1
            && orjson[0].starts_with("orjson-3.13.0-")
            && orjson[0].ends_with("_1.json"),
        "{orjson:?}"
    );
    let meteorjson = meta_records(&prefix, "meteorjson");
    assert!(
        meteorjson.len() == 1 && meteorjson[0].starts_with("meteorjson-3.13.0-"),
        "{meteorjson:?}"
    );

    let record = PrefixPatchRecord::read(&prefix).unwrap().unwrap();
    assert_eq!(record.patch_set, address);
    assert_eq!(record.applied, ["orjson-meteorjson"]);
    assert!(record.failed.is_empty());
    assert_eq!(install::status(&prefix).unwrap().patches, Some(record));

    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
#[ignore = "requires network access to conda channels and links a real prefix"]
async fn create_no_patches_installs_published() {
    let (root, registry, coords, _) = live_registry("create-no-patches").await;
    let prefix = root.join("env");

    let summary = install::create_with_activation_script(
        &registry,
        &coords,
        &Label::Latest,
        &prefix,
        LinkScripts::Skip,
        true,
        &PatchChoice::Off,
    )
    .await
    .unwrap();
    assert!(summary.patches.is_none());

    let orjson = meta_records(&prefix, "orjson");
    assert!(
        orjson.len() == 1 && !orjson[0].starts_with("orjson-3.13."),
        "{orjson:?}"
    );
    assert!(meta_records(&prefix, "meteorjson").is_empty());
    assert_eq!(PrefixPatchRecord::read(&prefix).unwrap(), None);

    std::fs::remove_dir_all(&root).ok();
}

/// A lock of `app` for the host platform holding `records`.
fn host_lock(records: Vec<RepoDataRecord>) -> Vec<u8> {
    let platform = Subdir::current().expect("host platform");
    let data = PlatformData {
        name: PlatformName::try_from(platform.as_str()).unwrap(),
        subdir: platform,
        virtual_packages: Vec::new(),
    };
    lockfile_from_records(
        "app",
        vec!["https://example.invalid/c".into()],
        vec![(data, records)],
    )
    .unwrap()
    .render_to_string()
    .unwrap()
    .into_bytes()
}

/// A record of `name` for the host platform whose URL nothing serves.
fn host_rec(name: &str) -> RepoDataRecord {
    let platform = Subdir::current().expect("host platform");
    let mut record = rec(name, "1.0", "0", &[]);
    record.package_record.subdir = platform.to_string();
    record.url = Url::parse(&format!(
        "https://example.invalid/c/{platform}/{name}-1.0-0.conda"
    ))
    .unwrap();
    record
}

/// Installs from a `file://` registry that download nothing: `bar` is
/// already in the prefix, and the default patch set drops `foo`. The default
/// is applied and recorded, `--no-patches` removes the stale record, and an
/// unreadable default warns and installs unpatched.
#[tokio::test]
async fn registry_default_patch_set_on_install() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("nepenthe-default-install-{nonce}"));
    let registry = Registry::new(
        SpecStore::new(),
        format!("file://{}", root.join("registry").display()),
    );
    let coords = Coordinates::new("app", nepenthe_core::current_platform());
    registry
        .publish(
            &coords,
            "1.0.0",
            &host_lock(vec![host_rec("bar"), host_rec("foo")]),
        )
        .unwrap();
    registry
        .publish(&coords, "1.0.1", &host_lock(vec![host_rec("bar")]))
        .unwrap();

    let drop_foo =
        PatchFile::from_yaml_str("patches:\n  - id: drop-foo\n    remove: [foo]\n").unwrap();
    let resolved = resolve_patch_file(&drop_foo, &ChannelSettings::default(), &[])
        .await
        .unwrap();
    assert!(resolved.is_resolved());
    let entry = registry
        .publish_patch_set(resolved.to_yaml().unwrap().as_bytes())
        .unwrap();

    let prefix = root.join("env");
    std::fs::create_dir_all(prefix.join("conda-meta")).unwrap();
    rattler_conda_types::PrefixRecord::from_repodata_record(host_rec("bar"), Vec::new())
        .write_to_path(prefix.join("conda-meta").join("bar-1.0-0.json"), true)
        .unwrap();
    let create = |label: &str, patches: PatchChoice| {
        let (registry, coords, prefix) = (registry.clone(), coords.clone(), prefix.clone());
        let label = Label::parse(label);
        async move {
            install::create_with_activation_script(
                &registry,
                &coords,
                &label,
                &prefix,
                LinkScripts::Skip,
                true,
                &patches,
            )
            .await
            .unwrap()
        }
    };

    let summary = create("1.0.0", PatchChoice::RegistryDefault).await;
    let names: Vec<&str> = summary.packages.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["bar"]);
    let report = summary.patches.unwrap();
    assert_eq!(
        report.stderr_lines(),
        ["applied patches: drop-foo (validate)"]
    );
    let record = PrefixPatchRecord::read(&prefix).unwrap().unwrap();
    assert_eq!(record.patch_set, entry.address);
    assert_eq!(record.applied, ["drop-foo"]);
    assert!(record.failed.is_empty());
    assert_eq!(install::status(&prefix).unwrap().patches, Some(record));

    let summary = create("1.0.1", PatchChoice::Off).await;
    assert!(summary.patches.is_none());
    assert_eq!(PrefixPatchRecord::read(&prefix).unwrap(), None);

    std::fs::write(root.join("registry").join("patch-sets.yaml"), "history: [").unwrap();
    let summary = create("1.0.1", PatchChoice::RegistryDefault).await;
    let lines = summary.patches.unwrap().stderr_lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with("warning: registry default patch set unavailable: "),
        "{lines:?}"
    );
    assert_eq!(PrefixPatchRecord::read(&prefix).unwrap(), None);

    std::fs::remove_dir_all(&root).ok();
}
