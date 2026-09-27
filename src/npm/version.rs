use proxide_semver::{MAX_SAFE_INTEGER, Range, Version};
use std::cmp::Ordering;
#[cfg(test)]
use std::collections::HashMap;

pub(crate) fn parse_version(version: &str) -> Option<Version> {
    Version::parse(version).ok()
}

pub(crate) fn is_canonical_version(version: &str) -> bool {
    parse_version(version).is_some_and(|parsed| parsed.to_string() == version)
}

pub(crate) fn compare_versions(a: &Version, b: &Version) -> Ordering {
    a.cmp(b)
}

#[cfg(test)]
pub(crate) fn sort_version_items<T>(items: &mut [T], version: impl Fn(&T) -> &str) {
    items.sort_by_cached_key(|item| parse_version(version(item)));
}

#[cfg(test)]
pub(crate) fn sort_versions(versions: &mut [String]) {
    sort_version_items(versions, String::as_str);
}

pub(crate) fn prerelease_ranks(versions: &[&str]) -> Vec<u64> {
    let mut parsed: Vec<_> = versions
        .iter()
        .enumerate()
        .filter_map(|(index, version)| {
            Version::parse(version)
                .ok()
                .filter(|version| !version.pre_release.is_empty())
                .map(|version| (index, version))
        })
        .collect();
    parsed.sort_by(|(_, a), (_, b)| compare_versions(a, b));
    let mut ranks = vec![0; versions.len()];
    let mut rank = 0;
    let mut previous: Option<&Version> = None;
    for (index, version) in &parsed {
        if let Some(previous) = previous {
            if (previous.major, previous.minor, previous.patch)
                != (version.major, version.minor, version.patch)
            {
                rank = 0;
            } else if compare_versions(previous, version) != Ordering::Equal {
                rank += 1;
            }
        }
        ranks[*index] = rank;
        previous = Some(version);
    }
    ranks
}

pub(crate) fn parse_range(specifier: &str) -> Option<Range> {
    Range::parse(specifier).ok()
}

pub(crate) fn core_ranges(ranges: &Range) -> Vec<(String, String)> {
    let padding = |version: &Version| {
        format!(
            "{:020}{:020}{:020}",
            version.major, version.minor, version.patch
        )
    };
    let mut intervals: Vec<_> = ranges
        .core_bounds()
        .map(|(lower, upper)| {
            (
                lower.map_or_else(|| "0".repeat(60), &padding),
                upper.map_or_else(|| format!("{MAX_SAFE_INTEGER:020}").repeat(3), &padding),
            )
        })
        .collect();
    intervals.sort();
    let mut merged: Vec<(String, String)> = Vec::new();
    for (lower, upper) in intervals {
        if let Some(previous) = merged.last_mut()
            && lower <= previous.1
        {
            if upper > previous.1 {
                previous.1 = upper;
            }
        } else {
            merged.push((lower, upper));
        }
    }
    merged
}

pub(crate) fn satisfies(range: &Range, version: &Version) -> bool {
    range.satisfies(version)
}

#[cfg(test)]
pub(crate) fn resolve_specifier(
    specifier: &str,
    dist_tags: &HashMap<String, String>,
    versions: &[String],
) -> Option<String> {
    if let Some(version) = dist_tags.get(specifier) {
        return versions.contains(version).then(|| version.clone());
    }
    if let Some(version) = versions.iter().find(|v| v.as_str() == specifier) {
        return parse_version(version).map(|_| version.clone());
    }
    let range = parse_range(specifier)?;
    versions
        .iter()
        .filter_map(|v| parse_version(v).map(|parsed| (v, parsed)))
        .filter(|(_, parsed)| satisfies(&range, parsed))
        .max_by(|(a_key, a), (b_key, b)| compare_versions(a, b).then_with(|| a_key.cmp(b_key)))
        .map(|(v, _)| v.clone())
}

#[cfg(test)]
pub(crate) fn filter_versions(
    specifier: &str,
    dist_tags: &HashMap<String, String>,
    versions: &[String],
) -> Vec<String> {
    if let Some(version) = dist_tags.get(specifier) {
        return versions
            .contains(version)
            .then(|| version.clone())
            .into_iter()
            .collect();
    }
    let Some(range) = parse_range(specifier) else {
        return Vec::new();
    };
    versions
        .iter()
        .filter(|v| parse_version(v).is_some_and(|parsed| satisfies(&range, &parsed)))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compound_ranges_preserve_npm_prerelease_upper_bounds() {
        let versions = ["1.0.0", "1.1.0-beta.2", "2.0.0-beta.2", "2.0.0"].map(String::from);
        for spec in [
            "^1.0.0 >=2.0.0-beta.1",
            "~1.0.0 >=1.1.0-beta.1",
            "1.x >=2.0.0-beta.1",
            "<2 >=2.0.0-beta.1",
        ] {
            let range = parse_range(spec).unwrap();
            assert!(core_ranges(&range).is_empty(), "{spec}");
            assert!(
                filter_versions(spec, &HashMap::new(), &versions).is_empty(),
                "{spec}"
            );
        }
        assert_eq!(
            filter_versions(">=2.0.0-beta.1 <2.0.0", &HashMap::new(), &versions),
            ["2.0.0-beta.2"]
        );
    }

    #[test]
    fn query_intervals_merge_overlaps_and_keep_prerelease_boundary_cores() {
        let range = parse_range("^1 || >=1.5 <3 || >=4.0.0-beta.2 <4.0.0-beta.11").unwrap();
        assert_eq!(
            core_ranges(&range),
            [
                (
                    crate::npm::pad_version("1.0.0"),
                    crate::npm::pad_version("3.0.0")
                ),
                (
                    crate::npm::pad_version("4.0.0"),
                    crate::npm::pad_version("4.0.0")
                ),
            ]
        );
        for spec in ["1.0.0+build.1", "1.0.0-beta.5", ">1.0.0-beta.5 <1.0.0"] {
            assert_eq!(
                core_ranges(&parse_range(spec).unwrap()),
                [(
                    crate::npm::pad_version("1.0.0"),
                    crate::npm::pad_version("1.0.0")
                )]
            );
        }
        assert!(core_ranges(&parse_range(">2 <1").unwrap()).is_empty());
    }

    #[test]
    fn version_lists_order_prereleases_and_ignore_build_metadata() {
        let mut versions = [
            "1.10.0+build.2",
            "1.10.0-beta.10",
            "2.0.0",
            "1.9.0",
            "1.10.0-alpha",
            "1.10.0+build.1",
            "1.10.0",
            "2.0.0-alpha",
            "9007199254740991.0.0",
            "9007199254740990.0.0",
        ]
        .map(String::from);
        sort_versions(&mut versions);
        assert_eq!(
            versions,
            [
                "1.9.0",
                "1.10.0-alpha",
                "1.10.0-beta.10",
                "1.10.0+build.2",
                "1.10.0+build.1",
                "1.10.0",
                "2.0.0-alpha",
                "2.0.0",
                "9007199254740990.0.0",
                "9007199254740991.0.0",
            ]
        );
    }

    #[test]
    fn padding_handles_the_full_numeric_range_and_ignores_suffixes() {
        use crate::npm::pad_version;

        for (smaller, larger) in [
            ("1.9.0", "1.10.0"),
            ("9999999999999999.0.0", "10000000000000000.0.0"),
            ("1.9999999999999999.0", "1.10000000000000000.0"),
            ("1.0.9999999999999999", "1.0.18446744073709551615"),
        ] {
            assert!(pad_version(smaller) < pad_version(larger));
            assert_eq!(pad_version(larger).len(), 60);
        }
        assert_eq!(pad_version("1.2.3-beta.1"), pad_version("1.2.3+linux-x86"));
        assert_eq!(pad_version("invalid"), "0".repeat(60));
    }

    #[test]
    fn writing_versions_requires_canonical_keys() {
        for version in ["1.0.0", "0.0.0", "1.0.0-beta.1", "1.0.0+build.001"] {
            assert!(is_canonical_version(version), "{version}");
        }
        for version in [
            "v1.0.0", "=1.0.0", " 1.0.0 ", "01.0.0", "1.0.0-01", "1.0", "^1.0.0", "latest",
        ] {
            assert!(!is_canonical_version(version), "{version}");
        }
    }

    #[test]
    fn versions_follow_npm_numeric_and_length_limits() {
        for version in [
            "9007199254740991.0.0",
            "0.9007199254740991.0",
            "0.0.9007199254740991",
            "1.0.0-100000000000000000000",
        ] {
            assert!(is_canonical_version(version), "{version}");
        }
        for version in [
            "9007199254740992.0.0",
            "1.9007199254740992.0",
            "1.0.9007199254740992",
            "1.18446744073709551615.0",
            "18446744073709551616.0.0",
        ] {
            assert!(parse_version(version).is_none(), "{version}");
        }
        assert!(is_canonical_version(&format!("1.0.0-{}", "a".repeat(250))));
        assert!(!is_canonical_version(&format!("1.0.0-{}", "a".repeat(251))));
    }

    #[test]
    fn prerelease_ranks_are_dense_per_core_and_ignore_build_metadata() {
        let versions = [
            "1.0.0-beta.11",
            "1.0.0-beta.2",
            "2.0.0-beta.11",
            "1.0.0-alpha",
            "1.0.0-beta.2+build.1",
            "1.0.0",
            "1.0.0-90000000000000000000",
            "1.0.0-100000000000000000000",
            "1.1.0-alpha",
            "1.0.1-alpha",
        ];
        assert_eq!(prerelease_ranks(&versions), [4, 3, 0, 2, 3, 0, 0, 1, 0, 0]);
        assert_eq!(prerelease_ranks(&[versions[0], versions[1]]), [1, 0]);
        assert_eq!(
            prerelease_ranks(&[versions[0], versions[1], versions[3]]),
            [2, 1, 0]
        );
    }

    #[test]
    fn prerelease_precedence_follows_semver() {
        let expected = [
            "1.0.0-1",
            "1.0.0-90000000000000000000",
            "1.0.0-100000000000000000000",
            "1.0.0--",
            "1.0.0-A",
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
        ]
        .map(String::from);
        let mut versions = expected.clone();
        versions.reverse();
        sort_versions(&mut versions);
        assert_eq!(versions, expected);
        let tags = HashMap::new();
        for (i, version) in expected.iter().enumerate().take(expected.len() - 1) {
            let spec = format!(">{version}");
            assert_eq!(filter_versions(&spec, &tags, &versions), expected[i + 1..]);
        }
        let numeric = expected[1..3].to_vec();
        assert_eq!(
            resolve_specifier(">=1.0.0-0", &tags, &numeric),
            Some(expected[2].clone())
        );
        for spec in [
            ">=1.0.0-90000000000000000000 <=1.0.0-100000000000000000000",
            "<=1.0.0-100000000000000000000 >=1.0.0-90000000000000000000",
            ">= 1.0.0-90000000000000000000 <= 1.0.0-100000000000000000000",
            "1.0.0-90000000000000000000 - 1.0.0-100000000000000000000",
            ">=1.0.0-90000000000000000000 <=1.0.0-100000000000000000000 || 2",
        ] {
            assert_eq!(filter_versions(spec, &tags, &numeric), numeric, "{spec}");
        }
        let empty = ">1.0.0-100000000000000000000 <1.0.0-90000000000000000000";
        assert!(filter_versions(empty, &tags, &numeric).is_empty());
        let with_empty_branch = ">=1.0.0-alpha <0 || >=1.0.0-0";
        assert_eq!(filter_versions(with_empty_branch, &tags, &numeric), numeric);
    }

    #[test]
    fn npm_tags_resolve_before_range_parsing() {
        let versions = ["1.0.0".to_string()];
        for tag in [
            "release!",
            "release'()",
            "next",
            "release*",
            "9007199254740992",
        ] {
            let tags = HashMap::from([(tag.to_string(), versions[0].clone())]);
            assert!(crate::handlers::dist_tags::validate_dist_tag(tag).is_ok());
            assert_eq!(
                resolve_specifier(tag, &tags, &versions),
                Some(versions[0].clone())
            );
            assert_eq!(filter_versions(tag, &tags, &versions), versions);
        }
        for tag in ["release+foo", "release foo", "中文", "1.0", "*"] {
            assert!(
                crate::handlers::dist_tags::validate_dist_tag(tag).is_err(),
                "{tag}"
            );
        }
    }

    #[test]
    fn oversized_range_components_do_not_panic() {
        let versions = ["1.0.0".to_string()];
        let tags = HashMap::new();
        for spec in [
            "^18446744073709551615.0.0",
            "~1.18446744073709551615.0",
            "^0.0.18446744073709551615",
            "18446744073709551615",
            "^1,~0.18446744073709551615.0",
            ">=0 <9007199254740992.0.0",
        ] {
            assert_eq!(resolve_specifier(spec, &tags, &versions), None, "{spec}");
            assert!(filter_versions(spec, &tags, &versions).is_empty(), "{spec}");
        }
    }

    #[test]
    fn resolving_preserves_original_version_keys() {
        let versions = ["v1.0.0", "1.0.1+build.2", "1.0.1+build.1"].map(String::from);
        let tags = HashMap::new();
        assert_eq!(
            resolve_specifier("1.0.0", &tags, &versions).as_deref(),
            Some("v1.0.0")
        );
        assert_eq!(
            resolve_specifier("^1", &tags, &versions).as_deref(),
            Some("1.0.1+build.2")
        );
        assert_eq!(
            resolve_specifier("1.0.1+build.1", &tags, &versions).as_deref(),
            Some("1.0.1+build.1")
        );
    }

    #[test]
    fn unresolved_tags_and_invalid_ranges_do_not_match_versions() {
        let versions = ["1.0.0".to_string()];
        let tags = HashMap::from([("dangling".to_string(), "2.0.0".to_string())]);
        for spec in ["latest", "missing", "dangling", ">=broken"] {
            assert_eq!(resolve_specifier(spec, &tags, &versions), None);
            assert!(filter_versions(spec, &tags, &versions).is_empty());
        }
    }
}
