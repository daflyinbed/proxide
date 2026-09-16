use proxide_semver::{Range, Version};
use serde::Deserialize;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

#[derive(Deserialize)]
struct Fixtures {
    versions: Vec<String>,
    parsing: Vec<(String, bool, Option<String>)>,
    comparisons: Vec<(String, String, i8)>,
    ranges: Vec<(String, bool, String)>,
}

fn fixtures() -> Fixtures {
    serde_json::from_str(include_str!("fixtures/npm.json")).unwrap()
}

#[test]
fn npm_range_parsing_and_matching() {
    let fixtures = fixtures();
    let versions: Vec<_> = fixtures
        .versions
        .iter()
        .map(|v| Version::parse(v).unwrap())
        .collect();
    for (spec, valid, matches) in fixtures.ranges {
        let range = Range::parse(&spec);
        assert_eq!(range.is_ok(), valid, "validRange({spec:?}): {range:?}");
        for ((name, version), expected) in
            fixtures.versions.iter().zip(&versions).zip(matches.bytes())
        {
            let matched = range.as_ref().is_ok_and(|range| range.satisfies(version));
            assert_eq!(matched, expected == b'1', "satisfies({name:?}, {spec:?})");
            if matched {
                let core = (version.major, version.minor, version.patch);
                assert!(
                    range.as_ref().unwrap().core_bounds().any(|(lower, upper)| {
                        lower.is_none_or(|v| (v.major, v.minor, v.patch) <= core)
                            && upper.is_none_or(|v| core <= (v.major, v.minor, v.patch))
                    }),
                    "candidate bounds exclude {name:?} for {spec:?}"
                );
            }
        }
    }
}

#[test]
fn npm_version_parsing_and_spelling() {
    for (input, valid, formatted) in fixtures().parsing {
        let parsed = Version::parse(&input);
        assert_eq!(parsed.is_ok(), valid, "parse({input:?}): {parsed:?}");
        assert_eq!(
            parsed.ok().map(|v| v.to_string()),
            formatted,
            "format({input:?})"
        );
    }
}

#[test]
fn npm_precedence_and_hash_equality() {
    for (a, b, ordering) in fixtures().comparisons {
        let a = Version::parse(&a).unwrap();
        let b = Version::parse(&b).unwrap();
        assert_eq!(a.cmp(&b) as i8, ordering, "compare({a}, {b})");
        assert_eq!(a == b, ordering == 0);
        if a == b {
            let hash = |v: &Version| {
                let mut h = DefaultHasher::new();
                v.hash(&mut h);
                h.finish()
            };
            assert_eq!(hash(&a), hash(&b));
        }
    }
}

#[test]
fn empty_ranges_remain_empty_after_serialization() {
    for spec in [">2 <1", ">*", "^1.0.0 >=2.0.0-beta.1"] {
        let range = Range::parse(spec).unwrap();
        assert_eq!(range.core_bounds().count(), 0);
        let encoded = serde_json::to_string(&range).unwrap();
        let decoded: Range = serde_json::from_str(&encoded).unwrap();
        for version in [
            "0.0.0-0",
            "0.0.0-alpha",
            "0.0.0",
            "1.0.0",
            "2.0.0-beta.2",
            "3.0.0",
        ] {
            assert!(!decoded.satisfies(&Version::parse(version).unwrap()));
        }
    }
}
