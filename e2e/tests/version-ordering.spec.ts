import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { beforeAll, describe, expect, it } from "vitest";
import { apiJson, login, publishPackage, uniqueName, unpublishVersion, waitForSearch } from "../helpers.js";

const groups = [
  ["1.9.0"],
  ["1.10.0-alpha"],
  ["1.10.0-alpha.1"],
  ["1.10.0-alpha.beta"],
  ["1.10.0-beta"],
  ["1.10.0-beta.2"],
  ["1.10.0-beta.10"],
  ["1.10.0-beta.90000000000000000000"],
  ["1.10.0-beta.100000000000000000000"],
  ["1.10.0-rc.1"],
  ["1.10.0+build.2", "1.10.0", "1.10.0+linux-x86"],
  ["2.0.0-alpha"],
  ["2.0.0"],
  ["9007199254740990.0.0"],
  ["9007199254740991.0.0"],
];
const versions = groups.flat();

function expectVersionGroups(actual: string[], expectedGroups = groups) {
  expect(actual).toHaveLength(expectedGroups.flat().length);
  let offset = 0;
  for (const group of expectedGroups) {
    expect(actual.slice(offset, offset + group.length).sort()).toEqual([...group].sort());
    offset += group.length;
  }
}

function mysql(sql: string): string {
  return execFileSync("docker", [
    "exec", "-i", "proxide-mysql", "mysql", "-uroot", "-proot", "--batch", "--skip-column-names",
  ], { input: sql, encoding: "utf8", stdio: ["pipe", "pipe", "pipe"] }).trim();
}

describe("version list ordering", () => {
  const name = uniqueName("e2e-version-order");

  beforeAll(async () => {
    const token = await login(uniqueName("e2e-version-order-user"), "pass1234");
    for (const version of [...versions].reverse()) {
      const { res } = await publishPackage(token, name, version);
      expect(res.status).toBe(200);
    }
  });

  it("orders the default fast-meta list by core version, with prereleases first", async () => {
    const { res, body } = await apiJson(`/fast/versions/${name}`);
    expect(res.status).toBe(200);
    expectVersionGroups(body.versions);
  });

  it("orders filtered fast-meta lists without changing npm range matching", async () => {
    const { res, body } = await apiJson(`/fast/versions/${name}@${encodeURIComponent("^1")}`);
    expect(res.status).toBe(200);
    expectVersionGroups(body.versions, [groups[0], groups[10]]);
  });

  it("compares large numeric prerelease identifiers in compound ranges", async () => {
    const spec = encodeURIComponent(">=1.10.0-beta.90000000000000000000 <=1.10.0-beta.100000000000000000000");
    const listed = await apiJson(`/fast/versions/${name}@${spec}`);
    expect(listed.res.status).toBe(200);
    expectVersionGroups(listed.body.versions, [groups[7], groups[8]]);
    const resolved = await apiJson(`/fast/resolve/${name}@${spec}`);
    expect(resolved.res.status).toBe(200);
    expect(resolved.body.version).toBe(groups[8][0]);
  });

  it("stores ordered version arrays in Meilisearch and keeps the latest tag", async () => {
    const body = await waitForSearch(name, (result) =>
      result.objects.some((hit: any) =>
        hit.package.name === name && hit.package.versions.length === versions.length,
      ),
    );
    const pkg = body.objects.find((hit: any) => hit.package.name === name).package;
    expectVersionGroups(pkg.versions);
    expect(pkg.version).toBe("1.9.0");
    expect(pkg["dist-tags"].latest).toBe("1.9.0");
  });

  it("writes 20-digit numeric components and classifies build metadata correctly", () => {
    const rows = mysql(`
      USE proxide_e2e;
      SELECT version, padding_version, is_pre_release
      FROM package_versions
      WHERE package_id = (SELECT id FROM packages WHERE name = '${name}');
    `).split("\n").map((line) => line.split("\t"));
    expect(rows).toHaveLength(versions.length);
    for (const [version, padding, pre] of rows) {
      const core = version.split(/[+-]/)[0];
      expect(padding).toBe(core.split(".").map((part) => part.padStart(20, "0")).join(""));
      expect(pre).toBe(version.split("+")[0].includes("-") ? "1" : "0");
    }
  });

  it("orders versions directly in MySQL using the persisted prerelease ranks", () => {
    const rows = mysql(`
      USE proxide_e2e;
      SELECT version, prerelease_rank FROM package_versions
      WHERE package_id = (SELECT id FROM packages WHERE name = '${name}')
      ORDER BY padding_version ASC, is_pre_release DESC, prerelease_rank ASC, id ASC;
    `).split("\n").map((line) => line.split("\t"));
    expectVersionGroups(rows.map(([version]) => version));
    for (let i = 1; i <= 9; i++) {
      expect(rows.find(([version]) => version === groups[i][0])?.[1]).toBe(String(i - 1));
    }
    expect(rows.find(([version]) => version === "2.0.0-alpha")?.[1]).toBe("0");
  });
});

it("reranks after inserting and removing prereleases while keeping build variants tied", async () => {
  const name = uniqueName("e2e-rerank");
  const token = await login(uniqueName("e2e-rerank-owner"), "pass1234");
  const readRanks = () => mysql(`
    USE proxide_e2e;
    SELECT version, prerelease_rank FROM package_versions
    WHERE package_id = (SELECT id FROM packages WHERE name = '${name}')
    ORDER BY padding_version ASC, is_pre_release DESC, prerelease_rank ASC, id ASC;
  `).split("\n").map((line) => line.split("\t"));
  for (const version of ["1.0.0-beta.11", "1.0.0-beta.2", "2.0.0-alpha"]) {
    expect((await publishPackage(token, name, version)).res.status).toBe(200);
  }
  expect(readRanks()).toEqual([["1.0.0-beta.2", "0"], ["1.0.0-beta.11", "1"], ["2.0.0-alpha", "0"]]);
  for (const version of ["1.0.0-alpha", "1.0.0-beta.2+build"]) {
    expect((await publishPackage(token, name, version)).res.status).toBe(200);
  }
  expect(readRanks()).toEqual([
    ["1.0.0-alpha", "0"], ["1.0.0-beta.2", "1"], ["1.0.0-beta.2+build", "1"],
    ["1.0.0-beta.11", "2"], ["2.0.0-alpha", "0"],
  ]);
  expect((await unpublishVersion(token, name, "1.0.0-beta.2")).status).toBe(200);
  expect((await unpublishVersion(token, name, "1.0.0-beta.2+build")).status).toBe(200);
  expect(readRanks()).toEqual([["1.0.0-alpha", "0"], ["1.0.0-beta.11", "1"], ["2.0.0-alpha", "0"]]);
});

it("repairs latest using numeric prerelease precedence after unpublish", async () => {
  const name = uniqueName("e2e-prerelease-latest");
  const token = await login(uniqueName("e2e-prerelease-owner"), "pass1234");
  for (const version of ["1.0.0-100000000000000000000", "1.0.0-90000000000000000000", "1.0.0"]) {
    expect((await publishPackage(token, name, version)).res.status).toBe(200);
  }
  expect((await unpublishVersion(token, name, "1.0.0")).status).toBe(200);
  const { res, body } = await apiJson(`/fast/resolve/${name}`);
  expect(res.status).toBe(200);
  expect(body.version).toBe("1.0.0-100000000000000000000");
});

it("migrates legacy padding, including large components, and supports rollback", () => {
  const database = `proxide_e2e_version_migration_${process.pid}`;
  const migrationDir = resolve(import.meta.dirname, "../../migrations");
  const initial = readFileSync(resolve(migrationDir, "20260701000001_initial_schema.up.sql"), "utf8");
  const up = readFileSync(resolve(migrationDir, "20260915000000_version_ordering.up.sql"), "utf8");
  const down = readFileSync(resolve(migrationDir, "20260915000000_version_ordering.down.sql"), "utf8");
  const fixtures = [
    ["1.9.0", ["1", "9", "0"]],
    ["v1.10.0-beta.1", ["1", "10", "0"]],
    ["1.10.0+linux-x86", ["1", "10", "0"]],
    ["10000000000000000.0.0", ["10000000000000000", "0", "0"]],
    ["1.18446744073709551615.2", ["1", "18446744073709551615", "2"]],
    ["1.2.18446744073709551615", ["1", "2", "18446744073709551615"]],
    ["invalid", ["0", "0", "0"]],
  ] as const;
  const legacy = fixtures.map(([version, parts]) => [version, parts.map((part) => part.padStart(16, "0")).join("")]);
  const expected = fixtures.map(([version, parts]) => [version, parts.map((part) => part.padStart(20, "0")).join("")]);
  const readRows = () => mysql(`USE ${database}; SELECT version, padding_version FROM package_versions ORDER BY id;`)
    .split("\n").map((line) => line.split("\t"));

  try {
    mysql(`CREATE DATABASE ${database}; USE ${database}; ${initial}
      INSERT INTO packages (name) VALUES ('version-migration');
      INSERT INTO package_versions (package_id, version, publish_time, padding_version)
      VALUES ${legacy.map(([version, padding]) => `(1, '${version}', NOW(), '${padding}')`).join(",")};
    `);
    mysql(`USE ${database}; ${up}`);
    expect(readRows()).toEqual(expected);
    mysql(`USE ${database}; ${down}`);
    expect(readRows()).toEqual(legacy);
    mysql(`USE ${database}; ${up}`);
    expect(readRows()).toEqual(expected);
  } finally {
    mysql(`DROP DATABASE IF EXISTS ${database};`);
  }
});

it("backfills prerelease ranks for existing packages and supports rollback", () => {
  const database = `proxide_e2e_rank_migration_${process.pid}`;
  const migrationDir = resolve(import.meta.dirname, "../../migrations");
  const initial = readFileSync(resolve(migrationDir, "20260701000001_initial_schema.up.sql"), "utf8");
  const padding = readFileSync(resolve(migrationDir, "20260915000000_version_ordering.up.sql"), "utf8");
  const up = readFileSync(resolve(migrationDir, "20260915000001_prerelease_rank.up.sql"), "utf8");
  const down = readFileSync(resolve(migrationDir, "20260915000001_prerelease_rank.down.sql"), "utf8");
  const expected = [
    ["1.0.0-0", "0"], ["1.0.0-90000000000000000000", "1"],
    ["1.0.0-100000000000000000000", "2"], ["1.0.0-99999999999999999999", "2"], ["1.0.0--", "3"], ["1.0.0-Z", "4"],
    ["1.0.0-alpha", "5"], ["1.0.0-alpha.1", "6"], ["1.0.0-alpha.beta", "7"],
    ["1.0.0-beta.2", "8"], ["1.0.0-beta.2+build", "8"], ["1.0.0-beta.11", "9"],
    ["1.0.0", "0"], ["2.0.0-alpha", "0"],
  ];
  const fixtures = [...expected].reverse().map(([version]) => {
    const core = version.split(/[+-]/)[0].split(".").map((part) => part.padStart(16, "0")).join("");
    return `(1, '${version}', NOW(), ${version.includes("-") ? 1 : 0}, '${core}')`;
  });
  const readRanks = () => mysql(`USE ${database}; SELECT version, prerelease_rank
    FROM package_versions WHERE package_id = 1
    ORDER BY padding_version, is_pre_release DESC, prerelease_rank, version;`)
    .split("\n").map((line) => line.split("\t"));
  try {
    mysql(`CREATE DATABASE ${database}; USE ${database}; ${initial}
      INSERT INTO packages(name) VALUES ('rank-migration'), ('other-rank-migration');
      INSERT INTO package_versions(package_id, version, publish_time, is_pre_release, padding_version)
      VALUES ${fixtures.join(",")}, (2, '1.0.0-beta.11', NOW(), 1, '${"1".padStart(16, "0")}${"0".repeat(32)}');
      ${padding} ${up}`);
    expect(readRanks()).toEqual(expected);
    expect(mysql(`USE ${database}; SELECT prerelease_rank FROM package_versions WHERE package_id = 2;`)).toBe("0");
    mysql(`USE ${database}; ${down} ${up}`);
    expect(readRanks()).toEqual(expected);
  } finally {
    mysql(`DROP DATABASE IF EXISTS ${database};`);
  }
});
