use crate::npm::version::{compare_versions, core_ranges, parse_range, parse_version, satisfies};
use crate::repository::{PackageVersionRow, Repository};
use anyhow::Result;
use std::collections::HashMap;

pub(crate) async fn matching_versions(
    repo: &dyn Repository,
    package_id: i64,
    specifier: &str,
    tags: &HashMap<String, String>,
) -> Result<Vec<PackageVersionRow>> {
    if let Some(version) = tags.get(specifier) {
        return Ok(repo
            .get_version(package_id, version)
            .await?
            .filter(|row| row.version == *version)
            .into_iter()
            .collect());
    }
    let Some(range) = parse_range(specifier) else {
        return Ok(Vec::new());
    };
    let mut matches = Vec::new();
    for (lower, upper) in core_ranges(&range) {
        let candidates = repo
            .list_version_candidates(package_id, &lower, &upper)
            .await?;
        matches.extend(candidates.into_iter().filter(|row| {
            parse_version(&row.version).is_some_and(|version| satisfies(&range, &version))
        }));
    }
    Ok(matches)
}

pub(crate) async fn resolve_version(
    repo: &dyn Repository,
    package_id: i64,
    specifier: &str,
    tags: &HashMap<String, String>,
) -> Result<Option<PackageVersionRow>> {
    if !tags.contains_key(specifier)
        && parse_version(specifier).is_some()
        && let Some(version) = repo.get_version(package_id, specifier).await?
        && version.version == specifier
    {
        return Ok(Some(version));
    }
    let versions = matching_versions(repo, package_id, specifier, tags).await?;
    if tags.contains_key(specifier) {
        return Ok(versions.into_iter().next());
    }
    Ok(versions
        .into_iter()
        .filter_map(|row| parse_version(&row.version).map(|version| (row, version)))
        .max_by(|(a_row, a), (b_row, b)| {
            compare_versions(a, b).then_with(|| a_row.version.cmp(&b_row.version))
        })
        .map(|(row, _)| row))
}
