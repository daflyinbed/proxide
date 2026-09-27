use super::store::PublicPackage;
use crate::namespace::{NamespacePolicy, Origin, package_scope};
use crate::npm::types::Packument;
use crate::repository::{PackageDownloadRow, UpstreamPackageDownloadRow};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PublicSearchDocument {
    pub id: String,
    pub search_schema_version: u8,
    pub origin: String,
    pub has_scope: bool,
    pub scope: String,
    pub access: String,
    pub package: SearchSummary,
    pub downloads: DownloadsDoc,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DownloadsDoc {
    pub upstream: u64,
    pub local: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SearchSummary {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SearchResult {
    pub package: SearchPackage,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SearchPackage {
    pub name: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub keywords: Vec<String>,
    pub maintainers: Vec<SearchMaintainer>,
    pub date: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SearchMaintainer {
    pub username: String,
}

pub fn build_public_search_document(
    package: &PublicPackage,
    policy: &NamespacePolicy,
    packument: &Packument,
    upstream: u64,
    local: u64,
) -> Result<PublicSearchDocument> {
    ensure!(package.eligible(policy)?, "package is not public");
    ensure!(packument.name == package.name, "manifest name mismatch");
    let scope = package_scope(&package.name)?;
    Ok(PublicSearchDocument {
        id: package.id.to_string(),
        search_schema_version: 1,
        origin: if package.source.is_none() {
            "local"
        } else {
            "upstream"
        }
        .into(),
        has_scope: scope.is_some(),
        scope: scope.unwrap_or("").into(),
        access: "public".into(),
        package: SearchSummary {
            name: package.name.clone(),
            description: packument.description.clone(),
            keywords: packument
                .keywords
                .as_ref()
                .map(|k| k.to_vec())
                .unwrap_or_default(),
        },
        downloads: DownloadsDoc { upstream, local },
    })
}

pub fn public_filter(policy: &NamespacePolicy) -> String {
    let scopes = policy.json();
    let origins = if scopes == "[]" {
        "origin = upstream".to_string()
    } else {
        format!(
            "((origin = upstream AND (has_scope = false OR scope NOT IN {scopes})) OR (origin = local AND has_scope = true AND scope IN {scopes}))"
        )
    };
    format!("search_schema_version = 1 AND access = public AND {origins}")
}

pub fn parse_hit(
    value: serde_json::Value,
    policy: &NamespacePolicy,
) -> Result<PublicSearchDocument> {
    let doc: PublicSearchDocument = serde_json::from_value(value)?;
    let id: i64 = doc.id.parse()?;
    ensure!(id > 0 && id.to_string() == doc.id, "invalid package ID");
    let scope = package_scope(&doc.package.name)?;
    ensure!(
        doc.search_schema_version == 1 && doc.access == "public",
        "incompatible document"
    );
    ensure!(
        doc.has_scope == scope.is_some() && doc.scope == scope.unwrap_or(""),
        "invalid scope"
    );
    let origin = match policy.classify(&doc.package.name)? {
        Origin::Local => "local",
        Origin::Upstream => "upstream",
    };
    ensure!(doc.origin == origin, "origin mismatch");
    Ok(doc)
}

pub fn sum_downloads(
    rows: &[UpstreamPackageDownloadRow],
    start: chrono::NaiveDate,
    end: chrono::NaiveDate,
) -> u64 {
    rows.iter()
        .map(|r| {
            window_sum(
                r.year,
                r.month,
                &[
                    r.d01, r.d02, r.d03, r.d04, r.d05, r.d06, r.d07, r.d08, r.d09, r.d10, r.d11,
                    r.d12, r.d13, r.d14, r.d15, r.d16, r.d17, r.d18, r.d19, r.d20, r.d21, r.d22,
                    r.d23, r.d24, r.d25, r.d26, r.d27, r.d28, r.d29, r.d30, r.d31,
                ],
                start,
                end,
            )
        })
        .sum()
}

pub fn sum_local_downloads(
    rows: &[(i64, String, PackageDownloadRow)],
    start: chrono::NaiveDate,
    end: chrono::NaiveDate,
) -> u64 {
    rows.iter()
        .map(|(_, _, r)| {
            window_sum(
                r.year,
                r.month,
                &[
                    r.d01, r.d02, r.d03, r.d04, r.d05, r.d06, r.d07, r.d08, r.d09, r.d10, r.d11,
                    r.d12, r.d13, r.d14, r.d15, r.d16, r.d17, r.d18, r.d19, r.d20, r.d21, r.d22,
                    r.d23, r.d24, r.d25, r.d26, r.d27, r.d28, r.d29, r.d30, r.d31,
                ],
                start,
                end,
            )
        })
        .sum()
}

fn window_sum(
    year: u16,
    month: u8,
    days: &[u32; 31],
    start: chrono::NaiveDate,
    end: chrono::NaiveDate,
) -> u64 {
    days.iter()
        .enumerate()
        .filter_map(|(day, count)| {
            chrono::NaiveDate::from_ymd_opt(year.into(), month.into(), day as u32 + 1)
                .filter(|date| *date >= start && *date <= end)
                .map(|_| u64::from(*count))
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranking_window_excludes_old_future_and_nonexistent_days() {
        let start = chrono::NaiveDate::from_ymd_opt(2024, 2, 28).unwrap();
        let end = chrono::NaiveDate::from_ymd_opt(2024, 3, 1).unwrap();
        assert_eq!(window_sum(2024, 2, &[1; 31], start, end), 2);
        assert_eq!(window_sum(2024, 3, &[1; 31], start, end), 1);
        assert_eq!(window_sum(2023, 2, &[1; 31], start, end), 0);
    }
}
