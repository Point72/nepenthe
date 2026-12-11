//! Embedding candidate records into a patch file.
//!
//! Resolving turns each entry's specs into concrete candidate records per
//! platform, so a consumer can apply the file without querying any channel.

use super::{PatchError, PatchFile};
use crate::solve::{query_records, ChannelSettings};

/// Resolve every entry of `file` into embedded candidates.
///
/// For each platform of an entry (its `applies-to.platform`, or `platforms`
/// when that is empty) the candidates for its `upgrade` and `add` specs are
/// stored in `resolved[platform]`, `noarch` records included. A platform with
/// no candidates gets an empty list, so a consumer reports "no candidates"
/// rather than "not resolved". Remove-only entries get no candidates. Entries
/// without `exclude-newer` are stamped with the current time, once for the
/// whole file. This performs network I/O, so it must be awaited inside a tokio
/// runtime.
pub async fn resolve_patch_file(
    file: &PatchFile,
    settings: &ChannelSettings,
    platforms: &[String],
) -> Result<PatchFile, PatchError> {
    let now = jiff::Timestamp::now().to_string();
    let mut resolved = file.clone();

    for entry in &mut resolved.patches {
        let cutoff = entry
            .exclude_newer
            .get_or_insert_with(|| now.clone())
            .clone();
        entry.resolved.clear();

        let specs: Vec<String> = entry.upgrade.iter().chain(&entry.add).cloned().collect();
        if specs.is_empty() {
            continue;
        }
        let entry_platforms = if entry.applies_to.platform.is_empty() {
            platforms
        } else {
            &entry.applies_to.platform
        };
        if entry_platforms.is_empty() {
            return Err(PatchError::Invalid(format!(
                "patch `{}` names no platform to resolve for",
                entry.id
            )));
        }

        for platform in entry_platforms {
            let records =
                query_records(&file.channels, settings, platform, &specs, Some(&cutoff)).await?;
            entry.resolved.insert(platform.clone(), records);
        }
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(yaml: &str) -> PatchFile {
        PatchFile::from_yaml_str(yaml).unwrap()
    }

    fn platforms() -> Vec<String> {
        vec!["linux-64".to_string(), "osx-arm64".to_string()]
    }

    #[tokio::test]
    async fn entry_without_platforms_is_invalid() {
        let f = file("patches:\n  - id: a\n    add: [tzdata]\n");
        let err = resolve_patch_file(&f, &ChannelSettings::default(), &[])
            .await
            .unwrap_err();
        assert!(matches!(err, PatchError::Invalid(m) if m.contains("`a`")));
    }

    #[tokio::test]
    async fn remove_only_entries_are_stamped_but_not_resolved() {
        let f = file("patches:\n  - id: a\n    remove: [tzdata]\n");
        let out = resolve_patch_file(&f, &ChannelSettings::default(), &platforms())
            .await
            .unwrap();
        assert!(out.patches[0].resolved.is_empty());
        assert!(out.patches[0].exclude_newer.is_some());
    }

    #[ignore = "requires network access to conda channels"]
    #[tokio::test]
    async fn resolve_stamps_exclude_newer() {
        let f = file(
            "patches:\n  - id: a\n    add: [tzdata]\n  - id: b\n    add: [tzdata]\n    exclude-newer: 2024-01-01T00:00:00Z\n",
        );
        let out = resolve_patch_file(&f, &ChannelSettings::default(), &["linux-64".to_string()])
            .await
            .expect("resolve should succeed");
        let stamped = out.patches[0].exclude_newer.as_deref().expect("stamped");
        stamped.parse::<jiff::Timestamp>().expect("RFC3339");
        assert_eq!(
            out.patches[1].exclude_newer.as_deref(),
            Some("2024-01-01T00:00:00Z"),
            "an explicit cutoff is kept"
        );
        assert!(!out.patches[0].resolved["linux-64"].is_empty());
        assert!(!out.patches[1].resolved["linux-64"].is_empty());
    }

    #[ignore = "requires network access to conda channels"]
    #[tokio::test]
    async fn resolve_keys_noarch_under_each_platform() {
        let f = file("patches:\n  - id: a\n    add: [tzdata]\n");
        let out = resolve_patch_file(&f, &ChannelSettings::default(), &platforms())
            .await
            .expect("resolve should succeed");
        for platform in platforms() {
            let records = &out.patches[0].resolved[&platform];
            assert!(
                records.iter().any(|r| r.package_record.subdir == "noarch"),
                "{platform} should hold noarch tzdata records"
            );
        }
    }
}
