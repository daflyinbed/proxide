import semver from "semver";
import { createRequire } from "node:module";
import { writeFileSync } from "node:fs";

const require = createRequire(import.meta.url);
const cores = ["0.0.0", "0.1.0", "1.0.0", "1.1.0", "1.2.0", "2.0.0"];
const ordinary = cores.flatMap((v) => ["-0", "-alpha", "-beta.1", "", "+build"].map((s) => v + s));
const big = [
  "1.0.0-9007199254740991", "1.0.0-9007199254740992", "1.0.0-9007199254740993",
  "1.0.0-18446744073709551615", "1.0.0-18446744073709551616",
  "1.0.0-90000000000000000000", "1.0.0-99999999999999999999", "1.0.0-100000000000000000000",
  "9007199254740990.0.0", "9007199254740991.0.0",
];
const versions = [...ordinary, ...big];
const partials = ["*", "x", "0", "1", "1.0", "1.x", "0.0", "0.1", "1.1", "2", "2.0", ...ordinary];
const base = partials.flatMap((v) => ["", "<", "<=", ">", ">=", "^", "~"].map((op) => op + v));
const specs = [
  ...base,
  ...["", "*", "x", ">=0", ">=0.0.0"].flatMap((any) =>
    ["1.0.0-alpha", "^2.0.0-beta.1", "garbage"].flatMap((other) =>
      [`${any} || ${other}`, `${other} || ${any}`],
    ),
  ),
  ...["~", "~>", "^"].flatMap((op) =>
    ["=", "= ", "=v", "= v", " = v ", "==", "v=", "v ", "v =", "=v= ", "== ", "= = ", "= =v"].flatMap((prefix) =>
      ["1.0.0", "0.0.0", "1.0.0-alpha", "1.0", "1.x", "x", "01.0.0", "1.0.0-01", "garbage"]
        .map((version) => `${op}${prefix}${version}`),
    ),
  ),
  ...partials.flatMap((a) => partials.map((b) => `${a} - ${b}`)),
  ...big.flatMap((v) => ["", "<", "<=", ">", ">=", "^", "~"].map((op) => op + v)),
  "", " ", "||", "1 ||", "|| 2", "1 || || 2", "* || garbage", "1 || garbage",
  "1.2.3 foo", "foo 1.2.3", "~1.y 1.2.3", "1.2.3 ~1.y", ">01.02.03", "~1.2.3beta",
  ">= 1.0.0\t< 2.0.0", "1.0.0, <2", "1 && <2", "=v1.0.0", "v 1.0.0", "~>1.0",
  "x.1.2", "1.x.2", "x.1.2-beta", "^x.1.2", "~1.x.2", "<=x.1.2", "<x.1.2",
  "1.x.2-beta", "1.2.x-beta", "9007199254740992", ">=0 <9007199254740992.0.0",
  "^18446744073709551615.0.0", "9007199254740992 || 1",
  "1.0.0-01", ">=1.0.0-01", "1.0.0+001", "1.0.0-" + "a".repeat(250),
  "1.0.0-" + "a".repeat(251), "^1.0.0-" + "a".repeat(251),
];
for (let i = 0; i < 12000; i++) {
  specs.push(`${base[(i * 17 + 3) % base.length]} ${base[(i * 53 + 7 + Math.floor(i / base.length)) % base.length]}`);
}
const cases = [...new Set(specs)].map((spec) => [
  spec,
  semver.validRange(spec) !== null,
  versions.map((v) => semver.satisfies(v, spec) ? "1" : "0").join(""),
]);
const parseInputs = [
  ...versions, "v1.0.0", "V1.0.0", "=1.0.0", " 1.0.0 ", "v 1.0.0", "01.0.0", "1.01.0",
  "1.0.0-01", "1.0.0alpha", "1.0.0+001", "1.0.0-01a", "1.0.0-α", "1.0.0-Ł",
  "9007199254740992.0.0", "1.9007199254740992.0", "1.0.9007199254740992",
  "1.0.0-" + "a".repeat(250), "1.0.0-" + "a".repeat(251), "", "1.0", "*",
];
const parsing = parseInputs.map((input) => {
  const parsed = semver.parse(input);
  return [input, parsed !== null, parsed ? `${parsed.version}${parsed.build.length ? "+" + parsed.build.join(".") : ""}` : null];
});
const comparisons = versions.flatMap((a) => versions.map((b) => [a, b, semver.compare(a, b)]));
const path = new URL("../crates/semver/tests/fixtures/npm.json", import.meta.url);
const header = { source: `npm semver ${require("semver/package.json").version}`, versions, parsing, comparisons };
writeFileSync(path, JSON.stringify(header, null, 2).slice(0, -2) + ',\n  "ranges": [\n' + cases.map((c) => "    " + JSON.stringify(c)).join(",\n") + "\n  ]\n}\n");
console.log(`Generated ${cases.length} ranges, ${parsing.length} version parses, and ${comparisons.length} comparisons.`);
