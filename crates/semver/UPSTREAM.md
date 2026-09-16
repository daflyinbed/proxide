# Source and maintenance

Copied from https://github.com/pnpm/node-semver-rs at commit
`1ae976a0023b4dec80b1a5411ccee8343f91320e` (node-semver 2.2.0).
The original Apache-2.0 license and attribution are retained in LICENSE.

This is a locally maintained fork, not an unmodified upstream release.
`src/lib.rs` and `src/range.rs` are modified for Proxide. Local changes cover
npm version validation, range parsing and intersection, wildcard bounds,
prerelease comparison, and numeric core intervals for database queries.

Run `cargo test -p proxide-semver` from the repository root.

Numeric prerelease identifiers use JavaScript Number (IEEE-754 binary64)
comparison, including rounding ties above Number.MAX_SAFE_INTEGER. Core
major/minor/patch values are limited to 9007199254740991. Build identifiers
retain their spelling and do not affect version precedence. Range and
version parsing use strict npm grammar (no loose-mode garbage dropping).
