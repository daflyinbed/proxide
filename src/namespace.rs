use crate::error::WebError;
use anyhow::Result;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Local,
    Upstream,
}

#[derive(Debug, Clone, Default)]
pub struct NamespacePolicy {
    scopes: BTreeSet<String>,
}

impl NamespacePolicy {
    pub fn new(scopes: &[String]) -> Result<Self> {
        for scope in scopes {
            if !valid_component(scope) || scope.bytes().any(|c| c.is_ascii_uppercase()) {
                return Err(
                    WebError::BadRequest(format!("invalid allowScopes entry: {scope}")).into(),
                );
            }
        }
        Ok(Self {
            scopes: scopes.iter().cloned().collect(),
        })
    }

    pub fn classify(&self, fullname: &str) -> Result<Origin> {
        let scope = package_scope(fullname)?;
        Ok(if scope.is_some_and(|scope| self.scopes.contains(scope)) {
            Origin::Local
        } else {
            Origin::Upstream
        })
    }

    pub fn require_local_scope(&self, scope: &str) -> Result<()> {
        if !self.scopes.contains(scope) {
            return Err(
                WebError::Forbidden(format!("scope {scope} is not a local namespace")).into(),
            );
        }
        Ok(())
    }

    pub fn json(&self) -> String {
        serde_json::to_string(&self.scopes).unwrap()
    }

    pub fn digest(&self) -> String {
        hex::encode(Sha256::digest(self.json().as_bytes()))
    }
}

pub fn package_scope(fullname: &str) -> Result<Option<&str>> {
    let parsed = if let Some(scoped) = fullname.strip_prefix('@') {
        scoped
            .split_once('/')
            .filter(|(scope, name)| valid_component(scope) && valid_scoped_package_name(name))
            .map(|(scope, _)| Some(scope))
    } else if valid_component(fullname) {
        Some(None)
    } else {
        None
    };
    if fullname.len() > 214 {
        return Err(WebError::BadRequest("package name exceeds 214 bytes".into()).into());
    }
    parsed.ok_or_else(|| WebError::BadRequest(format!("invalid package name: {fullname}")).into())
}

fn valid_component(value: &str) -> bool {
    valid_scoped_package_name(value)
        && !value.starts_with('_')
        && !matches!(value, "node_modules" | "favicon.ico")
}

fn valid_scoped_package_name(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('.')
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'~'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_is_exact_and_unscoped_always_upstream() {
        let policy = NamespacePolicy::new(&["company".into(), "unscoped".into()]).unwrap();
        assert_eq!(policy.classify("@company/a").unwrap(), Origin::Local);
        for name in [
            "@company-other/a",
            "@other/a",
            "lodash",
            "JSONStream",
            "unscoped",
        ] {
            assert_eq!(policy.classify(name).unwrap(), Origin::Upstream);
        }
        for name in [
            "@company",
            "@company/a/b",
            "@company%2fa",
            "../a",
            " a",
            "@company//a",
        ] {
            assert!(policy.classify(name).is_err());
        }
    }

    #[test]
    fn policy_digest_is_order_independent() {
        let a = NamespacePolicy::new(&["b".into(), "a".into(), "a".into()]).unwrap();
        let b = NamespacePolicy::new(&["a".into(), "b".into()]).unwrap();
        assert_eq!(a.digest(), b.digest());
    }

    #[test]
    fn scoped_package_names_allow_leading_underscore_and_unscoped_reserved_names() {
        let policy = NamespacePolicy::new(&["acme".into()]).unwrap();
        for name in ["_internal", "node_modules", "favicon.ico"] {
            assert_eq!(
                policy.classify(&format!("@acme/{name}")).unwrap(),
                Origin::Local
            );
            assert_eq!(
                policy.classify(&format!("@other/{name}")).unwrap(),
                Origin::Upstream
            );
            assert!(policy.classify(name).is_err());
        }
    }

    #[test]
    fn scoped_package_names_reject_invalid_components() {
        let policy = NamespacePolicy::new(&["acme".into()]).unwrap();
        for name in [
            "@acme/",
            "@acme/.internal",
            "@acme/..",
            "@acme/_internal/nested",
            "@acme/_internal%2fnested",
            "@acme/_internal name",
            "@/name",
        ] {
            assert!(policy.classify(name).is_err(), "{name}");
        }
    }
}
