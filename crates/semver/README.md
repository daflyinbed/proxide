# proxide-semver

A locally maintained Rust library for npm version and range semantics, derived
from pnpm/node-semver-rs. See [UPSTREAM.md](UPSTREAM.md) for the exact source
commit, local changes, and the retained Apache-2.0 license.

```rust
use proxide_semver::{Range, Version};

let version = Version::parse("1.2.3-beta.2").unwrap();
let range = Range::parse(">=1.2.3-beta.1 <1.2.3").unwrap();
assert!(range.satisfies(&version));
```

- Parsing follows strict npm grammar, including `v` prefixes on versions,
  empty ranges, wildcards, hyphen ranges, and `||` alternatives.
- A whitespace-separated comparator set is an intersection. An impossible
  comparator set matches nothing, while malformed syntax returns an error.
- Prereleases require an explicit comparator with a prerelease of the same
  major/minor/patch. Build metadata does not affect precedence.
- Core numbers are limited to JavaScript's `Number.MAX_SAFE_INTEGER`.
  Numeric prerelease comparisons use binary64, including rounding ties for
  large identifiers. Their original spelling is preserved.
- `Range::core_bounds()` exposes conservative numeric core intervals for
  database candidate selection. Call `satisfies` to check each candidate.

## Validation

`cargo test -p proxide-semver` runs the retained upstream tests and a fixture
corpus generated with the pinned JavaScript `semver` dev dependency. The corpus
checks parsing, matching, ordering, and equality/hash consistency. It is
regression coverage, not a claim of exhaustive npm compatibility.

Regenerate fixtures from the repository root with
`vp node scripts/generate-semver-fixtures.mjs`.
