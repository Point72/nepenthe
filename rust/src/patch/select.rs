//! Pick the conda records that replace locked ones, and check that the
//! resulting package set's dependencies are still satisfied, without a solver.

use rattler_conda_types::{
    package::BuildString, MatchSpec, Matches, PackageName, PackageRecord, ParseStrictness,
    RepoDataRecord, VersionWithSource,
};
use std::str::FromStr;

use super::{Mode, PatchEntry};

/// A dependency or constraint of a package that the set does not satisfy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unmet {
    /// The package with the unmet requirement, as `name=version=build`.
    pub package: String,
    /// The requirement as written in the package's metadata.
    pub requirement: String,
    /// What the set has for it: a version, or `nothing`.
    pub found: String,
}

/// What applying one entry to one platform's records did.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum EntryResult {
    /// The records already satisfy the entry.
    NoOp,
    Applied {
        records: Vec<RepoDataRecord>,
        warnings: Vec<String>,
    },
    Failed {
        reason: String,
    },
}

/// Parse the lock's `name=version=build` virtual-package strings, skipping
/// any that do not parse.
pub(crate) fn parse_virtual_packages(lock_vpkgs: &[String]) -> Vec<PackageRecord> {
    lock_vpkgs
        .iter()
        .filter_map(|s| {
            let mut parts = s.splitn(3, '=');
            let name = PackageName::from_str(parts.next()?).ok()?;
            let version = VersionWithSource::from_str(parts.next()?).ok()?;
            // Preserve build strings from existing locks, including pre-CEP 26 values.
            let build = BuildString::new_unchecked(parts.next().unwrap_or("0"));
            Some(PackageRecord::new(name, version, build))
        })
        .collect()
}

fn parse_spec(text: &str) -> Result<MatchSpec, String> {
    MatchSpec::from_str(text, ParseStrictness::Lenient).map_err(|e| e.to_string())
}

fn normalized(name: &str) -> String {
    PackageName::from_str(name).map_or_else(|_| name.to_string(), |n| n.as_normalized().to_string())
}

fn record_name(record: &RepoDataRecord) -> &str {
    record.package_record.name.as_normalized()
}

fn lookup<'a>(
    name: &PackageName,
    set: &'a [RepoDataRecord],
    vpkgs: &'a [PackageRecord],
) -> Option<&'a PackageRecord> {
    set.iter()
        .map(|r| &r.package_record)
        .chain(vpkgs)
        .find(|r| r.name == *name)
}

/// Requirements of `record` not satisfied by `set` or `vpkgs`: `depends` with
/// no matching same-name record, and `constrains` violated by a same-name
/// record that is present. A `__*` dependency absent from `vpkgs` counts as
/// satisfied, since locks may not list their virtual packages.
pub(crate) fn unmet_requirements(
    record: &PackageRecord,
    set: &[RepoDataRecord],
    vpkgs: &[PackageRecord],
) -> Vec<String> {
    unmet_details(record, set, vpkgs)
        .into_iter()
        .map(|(requirement, found)| describe(&requirement, &found))
        .collect()
}

fn describe(requirement: &str, found: &str) -> String {
    format!("{requirement} (lock has {found})")
}

/// Unmet requirements as `(requirement, found)` pairs.
fn unmet_details(
    record: &PackageRecord,
    set: &[RepoDataRecord],
    vpkgs: &[PackageRecord],
) -> Vec<(String, String)> {
    let mut unmet = Vec::new();
    for dep in &record.depends {
        let Ok(spec) = parse_spec(dep) else {
            unmet.push((dep.clone(), "unparseable".to_string()));
            continue;
        };
        let Some(name) = spec.name.as_exact() else {
            continue;
        };
        match lookup(name, set, vpkgs) {
            Some(have) if spec.matches(have) => {}
            Some(have) => unmet.push((dep.clone(), have.version.to_string())),
            None if name.as_normalized().starts_with("__") => {}
            None => unmet.push((dep.clone(), "nothing".to_string())),
        }
    }
    for constraint in &record.constrains {
        let Ok(spec) = parse_spec(constraint) else {
            continue;
        };
        let Some(name) = spec.name.as_exact() else {
            continue;
        };
        if let Some(have) = lookup(name, set, vpkgs) {
            if !spec.matches(have) {
                unmet.push((format!("constrains {constraint}"), have.version.to_string()));
            }
        }
    }
    unmet
}

/// Every unmet requirement of every record in `set`.
pub(crate) fn check_set(set: &[RepoDataRecord], vpkgs: &[PackageRecord]) -> Vec<Unmet> {
    set.iter()
        .flat_map(|r| {
            let pr = &r.package_record;
            let package = format!("{}={}={}", pr.name.as_normalized(), pr.version, pr.build);
            unmet_details(pr, set, vpkgs)
                .into_iter()
                .map(move |(requirement, found)| Unmet {
                    package: package.clone(),
                    requirement,
                    found,
                })
        })
        .collect()
}

/// One upgrade or add spec: its text, parsed form, and package name.
struct Target {
    text: String,
    spec: MatchSpec,
    name: String,
}

fn parse_target(text: &str) -> Result<Target, String> {
    let spec = parse_spec(text).map_err(|e| format!("invalid spec `{text}`: {e}"))?;
    let name = spec
        .name
        .as_exact()
        .map(|n| n.as_normalized().to_string())
        .ok_or_else(|| format!("spec `{text}` does not name a package"))?;
    Ok(Target {
        text: text.to_string(),
        spec,
        name,
    })
}

/// A candidate record and the requirements it would leave unmet.
struct Scored<'a> {
    record: &'a RepoDataRecord,
    unmet: Vec<String>,
}

/// The working set without the target's package, and each matching candidate
/// scored against it.
fn score<'a>(
    target: &Target,
    work: &[RepoDataRecord],
    candidates: &'a [RepoDataRecord],
    vpkgs: &[PackageRecord],
) -> (Vec<RepoDataRecord>, Vec<Scored<'a>>) {
    let rest: Vec<RepoDataRecord> = work
        .iter()
        .filter(|r| record_name(r) != target.name)
        .cloned()
        .collect();
    let scored = candidates
        .iter()
        .filter(|c| target.spec.matches(*c))
        .map(|record| Scored {
            record,
            unmet: unmet_requirements(&record.package_record, &rest, vpkgs),
        })
        .collect();
    (rest, scored)
}

/// The highest version, then build number, then build string.
fn newest<'a, 'b>(pool: impl Iterator<Item = &'b Scored<'a>>) -> Option<&'b Scored<'a>>
where
    'a: 'b,
{
    pool.max_by(|a, b| {
        let (a, b) = (&a.record.package_record, &b.record.package_record);
        (&a.version, a.build_number, &a.build).cmp(&(&b.version, b.build_number, &b.build))
    })
}

/// Apply a force or validate entry to one platform's records, choosing
/// replacements from `candidates`. Never called with [`Mode::Solve`].
pub(crate) fn apply_entry(
    records: &[RepoDataRecord],
    entry: &PatchEntry,
    candidates: &[RepoDataRecord],
    vpkgs: &[PackageRecord],
) -> EntryResult {
    debug_assert!(
        entry.mode != Mode::Solve,
        "solve entries are not applied here"
    );

    let mut targets = Vec::new();
    for text in &entry.upgrade {
        match parse_target(text) {
            Ok(t) if records.iter().any(|r| record_name(r) == t.name) => targets.push(t),
            Ok(_) => {}
            Err(reason) => return EntryResult::Failed { reason },
        }
    }
    for text in &entry.add {
        match parse_target(text) {
            Ok(t) => targets.push(t),
            Err(reason) => return EntryResult::Failed { reason },
        }
    }
    let remove: Vec<String> = entry.remove.iter().map(|n| normalized(n)).collect();

    let satisfied = |t: &Target, set: &[RepoDataRecord]| {
        set.iter()
            .any(|r| record_name(r) == t.name && t.spec.matches(r))
    };
    let removes_something = records
        .iter()
        .any(|r| remove.iter().any(|n| n == record_name(r)));
    if !removes_something && targets.iter().all(|t| satisfied(t, records)) {
        return EntryResult::NoOp;
    }

    let mut work: Vec<RepoDataRecord> = records
        .iter()
        .filter(|r| !remove.iter().any(|n| n == record_name(r)))
        .cloned()
        .collect();
    let mut warnings = Vec::new();

    let mut remaining: Vec<&Target> = targets.iter().filter(|t| !satisfied(t, &work)).collect();
    for target in &remaining {
        if !candidates.iter().any(|c| target.spec.matches(c)) {
            return EntryResult::Failed {
                reason: format!("no candidates for {}", target.text),
            };
        }
    }

    // A target's candidates are checked against the working set, so one
    // target can unblock another regardless of file order: repeat until no
    // target with a fully satisfied candidate is left.
    loop {
        let mut progress = false;
        let mut i = 0;
        while i < remaining.len() {
            let target = remaining[i];
            let (rest, scored) = score(target, &work, candidates, vpkgs);
            let ok = scored.iter().filter(|s| s.unmet.is_empty());
            if let Some(chosen) = newest(ok) {
                work = rest;
                work.push(chosen.record.clone());
                remaining.remove(i);
                progress = true;
            } else {
                i += 1;
            }
        }
        if !progress || remaining.is_empty() {
            break;
        }
    }

    if entry.mode == Mode::Validate && !remaining.is_empty() {
        let reasons: Vec<String> = remaining
            .iter()
            .map(|target| {
                let (_, scored) = score(target, &work, candidates, vpkgs);
                let details: Vec<String> = scored
                    .iter()
                    .flat_map(|s| {
                        let pr = &s.record.package_record;
                        s.unmet.iter().map(move |u| {
                            format!("{} {} needs {u}", pr.name.as_normalized(), pr.version)
                        })
                    })
                    .collect();
                format!("{}: {}", target.text, details.join("; "))
            })
            .collect();
        return EntryResult::Failed {
            reason: reasons.join("; "),
        };
    }
    for target in remaining {
        let (rest, scored) = score(target, &work, candidates, vpkgs);
        let fewest = scored.iter().map(|s| s.unmet.len()).min().unwrap_or(0);
        let chosen = newest(scored.iter().filter(|s| s.unmet.len() == fewest))
            .expect("candidates are non-empty");
        if !chosen.unmet.is_empty() {
            let pr = &chosen.record.package_record;
            warnings.push(format!(
                "{} {} {} has unmet requirements: {}",
                pr.name.as_normalized(),
                pr.version,
                pr.build,
                chosen.unmet.join("; ")
            ));
        }
        work = rest;
        work.push(chosen.record.clone());
    }

    if entry.mode == Mode::Validate {
        let before = check_set(records, vpkgs);
        let unmet: Vec<Unmet> = check_set(&work, vpkgs)
            .into_iter()
            .filter(|u| {
                !before
                    .iter()
                    .any(|b| b.package == u.package && b.requirement == u.requirement)
            })
            .collect();
        if !unmet.is_empty() {
            let details: Vec<String> = unmet
                .iter()
                .map(|u| format!("{} needs {}", u.package, describe(&u.requirement, &u.found)))
                .collect();
            return EntryResult::Failed {
                reason: format!("patched set has unmet requirements: {}", details.join("; ")),
            };
        }
    }
    EntryResult::Applied {
        records: work,
        warnings,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rattler_conda_types::package::DistArchiveIdentifier;
    use url::Url;

    pub(crate) fn rec(
        name: &str,
        version: &str,
        build: &str,
        build_number: u64,
        depends: &[&str],
    ) -> RepoDataRecord {
        let mut pr = PackageRecord::new(
            PackageName::from_str(name).unwrap(),
            VersionWithSource::from_str(version).unwrap(),
            build.parse().unwrap(),
        );
        pr.subdir = "linux-64".to_string();
        pr.build_number = build_number;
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

    fn entry(mode: Mode, upgrade: &[&str], add: &[&str], remove: &[&str]) -> PatchEntry {
        PatchEntry {
            id: "p".to_string(),
            applies_to: Default::default(),
            upgrade: upgrade.iter().map(|s| s.to_string()).collect(),
            add: add.iter().map(|s| s.to_string()).collect(),
            remove: remove.iter().map(|s| s.to_string()).collect(),
            mode,
            max_changes: None,
            exclude_newer: None,
            resolved: Default::default(),
        }
    }

    fn orjson_lock() -> Vec<RepoDataRecord> {
        vec![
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
    }

    fn version_of(records: &[RepoDataRecord], name: &str) -> String {
        records
            .iter()
            .find(|r| r.package_record.name.as_normalized() == name)
            .map(|r| r.package_record.version.to_string())
            .unwrap_or_default()
    }

    fn applied(result: EntryResult) -> (Vec<RepoDataRecord>, Vec<String>) {
        match result {
            EntryResult::Applied { records, warnings } => (records, warnings),
            other => panic!("expected Applied, got {other:?}"),
        }
    }

    fn failed(result: EntryResult) -> String {
        match result {
            EntryResult::Failed { reason } => reason,
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn validate_upgrades_when_deps_satisfied() {
        let candidates = vec![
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
        ];
        let e = entry(Mode::Validate, &["orjson ==3.13.0"], &[], &[]);
        let (records, warnings) = applied(apply_entry(&orjson_lock(), &e, &candidates, &[]));
        assert!(warnings.is_empty());
        assert_eq!(records.len(), 3);
        let orjson = records
            .iter()
            .find(|r| r.package_record.name.as_normalized() == "orjson")
            .unwrap();
        assert_eq!(orjson.package_record.version.to_string(), "3.13.0");
        assert_eq!(
            orjson.package_record.depends,
            vec!["python_abi 3.11.* *_cp311"]
        );
    }

    fn libgcc_case(mode: Mode) -> EntryResult {
        let lock = vec![
            rec("libgcc", "14.2.0", "h0_1", 1, &[]),
            rec("orjson", "3.11.4", "py311_0", 0, &[]),
        ];
        let candidates = vec![rec("orjson", "3.13.0", "py311_0", 0, &["libgcc >=15"])];
        let e = entry(mode, &["orjson ==3.13.0"], &[], &[]);
        apply_entry(&lock, &e, &candidates, &[])
    }

    #[test]
    fn validate_fails_on_libgcc() {
        let reason = failed(libgcc_case(Mode::Validate));
        assert!(reason.contains("libgcc >=15"), "{reason}");
        assert!(reason.contains("14.2.0"), "{reason}");
    }

    #[test]
    fn force_takes_fewest_unmet_and_warns() {
        let (records, warnings) = applied(libgcc_case(Mode::Force));
        assert_eq!(version_of(&records, "orjson"), "3.13.0");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("libgcc >=15"), "{warnings:?}");
    }

    #[test]
    fn validate_ignores_preexisting_unmet() {
        let mut lock = orjson_lock();
        lock.push(rec("broken", "1.0", "h0_0", 0, &["missing >=1"]));
        let candidates = vec![rec(
            "orjson",
            "3.13.0",
            "py311_0",
            0,
            &["python_abi 3.11.* *_cp311"],
        )];
        let e = entry(Mode::Validate, &["orjson ==3.13.0"], &[], &[]);
        let (records, _) = applied(apply_entry(&lock, &e, &candidates, &[]));
        assert_eq!(version_of(&records, "orjson"), "3.13.0");

        // A requirement that is new still fails.
        let bad = vec![rec("orjson", "3.13.0", "py311_0", 0, &["libgcc >=15"])];
        let reason = failed(apply_entry(&lock, &e, &bad, &[]));
        assert!(reason.contains("libgcc >=15"), "{reason}");
        assert!(!reason.contains("missing"), "{reason}");
    }

    fn libgcc_chain_lock() -> Vec<RepoDataRecord> {
        vec![
            rec("libgcc", "14.2.0", "h0_1", 1, &[]),
            rec("orjson", "3.11.4", "py311_0", 0, &[]),
        ]
    }

    fn libgcc_chain_candidates() -> Vec<RepoDataRecord> {
        vec![
            rec("orjson", "3.13.0", "py311_0", 0, &["libgcc >=15"]),
            rec("libgcc", "15.1.0", "h0_0", 0, &[]),
        ]
    }

    #[test]
    fn validate_resolves_dependency_listed_second() {
        let e = entry(
            Mode::Validate,
            &["orjson ==3.13.0", "libgcc >=15"],
            &[],
            &[],
        );
        let (records, warnings) = applied(apply_entry(
            &libgcc_chain_lock(),
            &e,
            &libgcc_chain_candidates(),
            &[],
        ));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(version_of(&records, "orjson"), "3.13.0");
        assert_eq!(version_of(&records, "libgcc"), "15.1.0");
    }

    #[test]
    fn force_resolves_dependency_listed_second_without_warning() {
        let e = entry(Mode::Force, &["orjson ==3.13.0", "libgcc >=15"], &[], &[]);
        let (records, warnings) = applied(apply_entry(
            &libgcc_chain_lock(),
            &e,
            &libgcc_chain_candidates(),
            &[],
        ));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(version_of(&records, "orjson"), "3.13.0");
        assert_eq!(version_of(&records, "libgcc"), "15.1.0");
    }

    #[test]
    fn validate_preexisting_unmet_with_changed_found_version_is_not_new() {
        let mut lock = orjson_lock();
        lock.push(rec("broken", "1.0", "h0_0", 0, &["orjson >=4"]));
        let candidates = vec![rec(
            "orjson",
            "3.13.0",
            "py311_0",
            0,
            &["python_abi 3.11.* *_cp311"],
        )];
        let e = entry(Mode::Validate, &["orjson ==3.13.0"], &[], &[]);
        let (records, _) = applied(apply_entry(&lock, &e, &candidates, &[]));
        assert_eq!(version_of(&records, "orjson"), "3.13.0");
    }

    #[test]
    fn force_prefers_candidate_with_fewer_unmet() {
        let lock = vec![rec("orjson", "3.11.4", "py311_0", 0, &[])];
        let candidates = vec![
            rec("orjson", "3.14.0", "a_0", 0, &["libfoo", "libbar"]),
            rec("orjson", "3.13.0", "b_0", 0, &["libfoo"]),
        ];
        let e = entry(Mode::Force, &["orjson >=3.12"], &[], &[]);
        let (records, warnings) = applied(apply_entry(&lock, &e, &candidates, &[]));
        assert_eq!(version_of(&records, "orjson"), "3.13.0");
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn upgrade_absent_package_is_noop() {
        let lock = vec![rec("python", "3.11.9", "h_cp311", 0, &[])];
        let candidates = vec![rec("orjson", "3.13.0", "py311_0", 0, &[])];
        let e = entry(Mode::Validate, &["orjson ==3.13.0"], &[], &[]);
        assert_eq!(apply_entry(&lock, &e, &candidates, &[]), EntryResult::NoOp);
    }

    #[test]
    fn add_absent_package_adds_it() {
        let lock = vec![rec("python", "3.11.9", "h_cp311", 0, &[])];
        let candidates = vec![rec("orjson", "3.13.0", "py311_0", 0, &[])];
        let e = entry(Mode::Validate, &[], &["orjson ==3.13.0"], &[]);
        let (records, _) = applied(apply_entry(&lock, &e, &candidates, &[]));
        assert_eq!(records.len(), 2);
        assert_eq!(version_of(&records, "orjson"), "3.13.0");
    }

    #[test]
    fn already_satisfied_is_noop() {
        let lock = vec![rec("orjson", "3.13.0", "py311_0", 0, &[])];
        let candidates = vec![rec("orjson", "3.13.0", "py311_1", 1, &[])];
        let e = entry(Mode::Validate, &["orjson ==3.13.0"], &[], &[]);
        assert_eq!(apply_entry(&lock, &e, &candidates, &[]), EntryResult::NoOp);
    }

    #[test]
    fn remove_drops_package() {
        let lock = orjson_lock();
        let e = entry(Mode::Validate, &[], &[], &["orjson"]);
        let (records, _) = applied(apply_entry(&lock, &e, &[], &[]));
        assert_eq!(records.len(), 2);
        assert_eq!(version_of(&records, "orjson"), "");
    }

    #[test]
    fn remove_absent_package_is_noop() {
        let e = entry(Mode::Validate, &[], &[], &["nothere"]);
        assert_eq!(apply_entry(&orjson_lock(), &e, &[], &[]), EntryResult::NoOp);
    }

    #[test]
    fn validate_remove_breaks_dependent_fails() {
        let e = entry(Mode::Validate, &[], &[], &["python_abi"]);
        let reason = failed(apply_entry(&orjson_lock(), &e, &[], &[]));
        assert!(reason.contains("python_abi"), "{reason}");
        assert!(reason.contains("orjson"), "{reason}");
    }

    #[test]
    fn force_remove_breaking_dependent_still_applies() {
        let e = entry(Mode::Force, &[], &[], &["python_abi"]);
        let (records, _) = applied(apply_entry(&orjson_lock(), &e, &[], &[]));
        assert_eq!(records.len(), 2);
    }

    #[test]
    fn virtual_dep_absent_from_lock_is_satisfied() {
        let lock = vec![rec("orjson", "3.11.4", "py311_0", 0, &[])];
        let candidates = vec![rec("orjson", "3.13.0", "py311_0", 0, &["__glibc >=2.17"])];
        let e = entry(Mode::Validate, &["orjson ==3.13.0"], &[], &[]);
        let (records, _) = applied(apply_entry(&lock, &e, &candidates, &[]));
        assert_eq!(version_of(&records, "orjson"), "3.13.0");
    }

    #[test]
    fn virtual_dep_present_is_checked() {
        let lock = vec![rec("orjson", "3.11.4", "py311_0", 0, &[])];
        let candidates = vec![rec("orjson", "3.13.0", "py311_0", 0, &["__glibc >=2.17"])];
        let vpkgs = parse_virtual_packages(&["__glibc=2.12=0".to_string()]);
        let e = entry(Mode::Validate, &["orjson ==3.13.0"], &[], &[]);
        let reason = failed(apply_entry(&lock, &e, &candidates, &vpkgs));
        assert!(reason.contains("__glibc >=2.17"), "{reason}");
        assert!(reason.contains("2.12"), "{reason}");

        let vpkgs = parse_virtual_packages(&["__glibc=2.28=0".to_string()]);
        applied(apply_entry(&lock, &e, &candidates, &vpkgs));
    }

    #[test]
    fn no_candidates_fails_in_force_and_validate() {
        for mode in [Mode::Force, Mode::Validate] {
            let e = entry(mode, &["orjson ==3.13.0"], &[], &[]);
            let reason = failed(apply_entry(&orjson_lock(), &e, &[], &[]));
            assert!(
                reason.contains("no candidates for orjson ==3.13.0"),
                "{reason}"
            );
        }
    }

    #[test]
    fn nameless_spec_fails() {
        let e = entry(Mode::Validate, &[], &["==3.13.0"], &[]);
        let reason = failed(apply_entry(&orjson_lock(), &e, &[], &[]));
        assert!(reason.contains("==3.13.0"), "{reason}");
    }

    #[test]
    fn picks_highest_version_then_build_number() {
        let lock = vec![rec("orjson", "3.11.4", "py311_0", 0, &[])];
        let candidates = vec![
            rec("orjson", "3.12.0", "py311_9", 9, &[]),
            rec("orjson", "3.13.0", "py311_1", 1, &[]),
            rec("orjson", "3.13.0", "py311_2", 2, &[]),
        ];
        let e = entry(Mode::Validate, &["orjson >=3.12"], &[], &[]);
        let (records, _) = applied(apply_entry(&lock, &e, &candidates, &[]));
        let orjson = &records
            .iter()
            .find(|r| r.package_record.name.as_normalized() == "orjson")
            .unwrap()
            .package_record;
        assert_eq!(orjson.version.to_string(), "3.13.0");
        assert_eq!(orjson.build_number, 2);
    }

    #[test]
    fn parse_virtual_packages_skips_garbage() {
        let parsed = parse_virtual_packages(&[
            "__glibc=2.28=0".to_string(),
            "__unix=0=0".to_string(),
            "".to_string(),
            "not a package".to_string(),
        ]);
        let names: Vec<_> = parsed.iter().map(|p| p.name.as_normalized()).collect();
        assert_eq!(names, vec!["__glibc", "__unix"]);
        assert_eq!(parsed[0].version.to_string(), "2.28");
        assert_eq!(parsed[0].build, "0");
    }

    #[test]
    fn constrains_violation_is_unmet() {
        let mut r = rec("a", "1.0", "0", 0, &[]);
        r.package_record.constrains = vec!["b <2".to_string()];
        let set = vec![r.clone(), rec("b", "3.0", "0", 0, &[])];
        let unmet = unmet_requirements(&r.package_record, &set, &[]);
        assert_eq!(unmet.len(), 1);
        assert!(unmet[0].contains("b <2"), "{unmet:?}");
        // A constraint on an absent package is not a violation.
        assert!(unmet_requirements(&r.package_record, &set[..1], &[]).is_empty());
    }

    #[test]
    fn check_set_names_the_package() {
        let set = vec![rec("a", "1.0", "h0_0", 0, &["missing >=1"])];
        let unmet = check_set(&set, &[]);
        assert_eq!(
            unmet,
            vec![Unmet {
                package: "a=1.0=h0_0".to_string(),
                requirement: "missing >=1".to_string(),
                found: "nothing".to_string(),
            }]
        );
    }
}
