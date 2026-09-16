import { beforeAll, describe, expect, it } from "vitest";
import semver from "semver";
import { api, apiJson, bearer, login, publishPackage, uniqueName } from "../helpers.js";

describe("npm version semantics", () => {
  const name = uniqueName("e2e-semver");
  const versions = ["1.0.0", "1.0.5", "1.9.0", "2.0.0", "2.1.0-beta.1"];
  let token: string;

  beforeAll(async () => {
    token = await login(uniqueName("e2e-semver-user"), "pass1234");
    for (const version of versions) {
      const { res } = await publishPackage(token, name, version);
      expect(res.status).toBe(200);
    }
    for (const [tag, version] of [["latest", "1.9.0"], ["next", "2.1.0-beta.1"], ["release!", "1.9.0"]]) {
      const res = await api(`/npm/-/package/${name}/dist-tags/${tag}`, {
        method: "PUT",
        headers: { ...bearer(token), "content-type": "application/json" },
        body: JSON.stringify(version),
      });
      expect(res.status).toBe(200);
    }
  });

  it.each<[string, string, string[]]>([
    ["1.0.0", "1.0.0", ["1.0.0"]],
    ["1.0", "1.0.5", ["1.0.0", "1.0.5"]],
    ["~1.0.0", "1.0.5", ["1.0.0", "1.0.5"]],
    ["~=1.0.0", "1.0.5", ["1.0.0", "1.0.5"]],
    ["^=1.0.0", "1.9.0", ["1.0.0", "1.0.5", "1.9.0"]],
    ["^1.0.0", "1.9.0", ["1.0.0", "1.0.5", "1.9.0"]],
    [">=1.0.5 <2.0.0", "1.9.0", ["1.0.5", "1.9.0"]],
    ["1.0.0 || 2.0.0", "2.0.0", ["1.0.0", "2.0.0"]],
    ["1.0.0 - 1.0.5", "1.0.5", ["1.0.0", "1.0.5"]],
    ["*", "2.0.0", ["1.0.0", "1.0.5", "1.9.0", "2.0.0"]],
    ["* || 2.1.0-beta.1", "2.0.0", ["1.0.0", "1.0.5", "1.9.0", "2.0.0"]],
    ["2.1.0-beta.1 || *", "2.0.0", ["1.0.0", "1.0.5", "1.9.0", "2.0.0"]],
    ["^2.1.0-beta.0", "2.1.0-beta.1", ["2.1.0-beta.1"]],
    ["next", "2.1.0-beta.1", ["2.1.0-beta.1"]],
    ["release!", "1.9.0", ["1.9.0"]],
  ])("resolves and filters %s", async (spec, expected, matches) => {
    const pkg = `${name}@${encodeURIComponent(spec)}`;
    const resolved = await apiJson(`/fast/resolve/${pkg}`);
    expect(resolved.res.status).toBe(200);
    expect(resolved.body.version).toBe(expected);
    const filtered = await apiJson(`/fast/versions/${pkg}`);
    expect(filtered.res.status).toBe(200);
    expect(filtered.body.versions.sort()).toEqual([...matches].sort());
  });

  it.each([
    "1.1.0", "missing-tag", ">=broken", "^18446744073709551615.0.0", "~1.18446744073709551615.0",
    "~ = v 1.0.0", "^=v= 1.0.0", "* || garbage",
  ])("does not resolve %s", async (spec) => {
    const pkg = `${name}@${encodeURIComponent(spec)}`;
    expect((await api(`/fast/resolve/${pkg}`)).status).toBe(404);
    const { body } = await apiJson(`/fast/versions/${pkg}`);
    expect(body.versions).toEqual([]);
  });

  it("keeps latest resolution and the default full version listing", async () => {
    const resolved = await apiJson(`/fast/resolve/${name}@latest`);
    expect(resolved.body.version).toBe("1.9.0");
    const listed = await apiJson(`/fast/versions/${name}`);
    expect(listed.body.versions.sort()).toEqual([...versions].sort());
  });

  describe.each([
    ["/jsdelivr/npm", "/index.js"],
    ["/jsdelivr/api/npm", ""],
  ])("%s", (prefix, suffix) => {
    it("serves the exact version without redirecting to a newer version", async () => {
      const res = await api(`${prefix}/${name}@1.0.0${suffix}`, { redirect: "manual" });
      expect(res.status).toBe(200);
      expect(res.headers.get("location")).toBeNull();
    });

    it("returns 404 for a missing exact version", async () => {
      const res = await api(`${prefix}/${name}@1.1.0${suffix}`, { redirect: "manual" });
      expect(res.status).toBe(404);
    });

    it.each([
      ["1.0", "1.0.5"], [">=1.0.5 <2.0.0", "1.9.0"], ["next", "2.1.0-beta.1"], ["release!", "1.9.0"],
      ["~=1.0.0", "1.0.5"], ["^=1.0.0", "1.9.0"], ["* || 2.1.0-beta.1", "2.0.0"],
    ])(
      "redirects %s to the matching version",
      async (spec, expected) => {
        const res = await api(`${prefix}/${name}@${encodeURIComponent(spec)}${suffix}`, { redirect: "manual" });
        expect(res.status).toBe(307);
        expect(res.headers.get("location")).toBe(`${prefix}/${name}@${expected}${suffix}`);
      },
    );
  });

  it.each(["1.0.0 || 2.0.0", "1.0.0 - 2.0.0", ">=1.0.0 <2.0.0"])(
    "rejects npm range %s as a dist-tag",
    async (tag) => {
      const res = await api(`/npm/-/package/${name}/dist-tags/${encodeURIComponent(tag)}`, {
        method: "PUT",
        headers: { ...bearer(token), "content-type": "application/json" },
        body: JSON.stringify("1.0.0"),
      });
      expect(res.status).toBe(400);
    },
  );

  it.each([
    "v1.0.0", "01.0.0", "1.0.0-01", "1.0", "^1.0.0",
    "9007199254740992.0.0", "1.9007199254740992.0", "1.0.9007199254740992",
    "1.18446744073709551615.0",
  ])(
    "rejects non-canonical version %s when publishing or setting a tag",
    async (version) => {
      const published = await publishPackage(token, name, version);
      expect(published.res.status).toBe(400);
      const tagged = await api(`/npm/-/package/${name}/dist-tags/beta`, {
        method: "PUT",
        headers: { ...bearer(token), "content-type": "application/json" },
        body: JSON.stringify(version),
      });
      expect(tagged.status).toBe(400);
    },
  );
});

describe("database range candidates", () => {
  const name = uniqueName("e2e-range-candidates");
  const builds = ["1.0.0", "1.0.0+build.1", "1.0.0+build.2"];

  beforeAll(async () => {
    const token = await login(uniqueName("e2e-range-owner"), "pass1234");
    for (const version of [
      "0.9.0", "1.0.0-beta.2", "1.0.0-beta.11", ...builds,
      "1.0.5", "1.1.0-beta.2", "1.9.0", "2.0.0-beta.2", "2.0.0", "3.0.0",
    ]) {
      expect((await publishPackage(token, name, version)).res.status).toBe(200);
    }
  });

  it.each<[string, string, string[]]>([
    [">=1.0.0-beta.5 <1.0.0", "1.0.0-beta.11", ["1.0.0-beta.11"]],
    [">=1.0.0-beta.2 <1.0.0-beta.11", "1.0.0-beta.2", ["1.0.0-beta.2"]],
    [">1.0.0 <1.1.0", "1.0.5", ["1.0.5"]],
    ["1.0.0+build.1", "1.0.0+build.1", builds],
    ["=1.0.0+build.1", "1.0.0+build.2", builds],
    ["^1 || >=1.0.5 <2", "1.9.0", [...builds, "1.0.5", "1.9.0"]],
    [">=2.0.0-beta.1 <2.0.0", "2.0.0-beta.2", ["2.0.0-beta.2"]],
    ["3 || 1.0.5", "3.0.0", ["1.0.5", "3.0.0"]],
  ])("refines SQL candidates for %s", async (spec, expected, matches) => {
    const pkg = `${name}@${encodeURIComponent(spec)}`;
    const listed = await apiJson(`/fast/versions/${pkg}`);
    expect(listed.res.status).toBe(200);
    expect(listed.body.versions).toEqual(matches);
    const resolved = await apiJson(`/fast/resolve/${pkg}`);
    expect(resolved.res.status).toBe(200);
    expect(resolved.body.version).toBe(expected);
    for (const [prefix, suffix] of [["/jsdelivr/npm", "/index.js"], ["/jsdelivr/api/npm", ""]]) {
      const res = await api(`${prefix}/${pkg}${suffix}`, { redirect: "manual" });
      if (spec === expected) {
        expect(res.status).toBe(200);
        expect(res.headers.get("location")).toBeNull();
      } else {
        expect(res.status).toBe(307);
        expect(res.headers.get("location")).toBe(`${prefix}/${name}@${expected}${suffix}`);
      }
    }
  });

  it.each([
    "^1.0.0 >=2.0.0-beta.1", "~1.0.0 >=1.1.0-beta.1", "1.x >=2.0.0-beta.1",
    ">2 <1", ">=1.0.0-beta.5 <1.0.0-beta.10",
  ])("returns no match for %s", async (spec) => {
    const pkg = `${name}@${encodeURIComponent(spec)}`;
    const listed = await apiJson(`/fast/versions/${pkg}`);
    expect(listed.res.status).toBe(200);
    expect(listed.body.versions).toEqual([]);
    for (const path of [
      `/fast/resolve/${pkg}`, `/jsdelivr/npm/${pkg}/index.js`, `/jsdelivr/api/npm/${pkg}`,
    ]) {
      expect((await api(path, { redirect: "manual" })).status).toBe(404);
    }
  });
});


describe("local semver library regressions", () => {
  const name = uniqueName("e2e-semver-regressions");
  const versions = [
    "0.0.0-alpha", "0.0.0-beta", "0.0.0", "1.0.0-90000000000000000000",
    "1.0.0-99999999999999999999", "1.0.0-100000000000000000000",
    "1.0.0", "2.0.0-beta.2", "2.0.0", "3.0.0",
  ];

  beforeAll(async () => {
    const token = await login(uniqueName("e2e-semver-regressions-owner"), "pass1234");
    for (const version of versions) {
      expect((await publishPackage(token, name, version)).res.status).toBe(200);
    }
  });

  it.each([
    "<0.0.0-beta", "<=0.0.0-beta", ">0.0.0-alpha <1", "0.0.0 <=0.0.0-beta",
    "^1.0.0 >=2.0.0-beta.1", ">2 <1", "~*", "^*", "<=*", ">*",
    ">1.0.0-90000000000000000000", "=1.0.0-100000000000000000000",
    ">1.0.0-99999999999999999999 <1.0.0", "^1 || 3", "1 ||", "|| 2",
  ])("matches npm for %s through fast-meta and CDN", async (spec) => {
    const matches = versions.filter((version) => semver.satisfies(version, spec)).sort(semver.compare);
    const target = `${name}@${encodeURIComponent(spec)}`;
    const listed = await apiJson(`/fast/versions/${target}`);
    expect(listed.res.status).toBe(200);
    expect(listed.body.versions).toEqual(matches);
    const expected = [...matches].sort((a, b) => semver.compare(a, b) || (a < b ? -1 : a > b ? 1 : 0)).at(-1);
    const resolved = await apiJson(`/fast/resolve/${target}`);
    expect(resolved.res.status).toBe(expected ? 200 : 404);
    if (expected) expect(resolved.body.version).toBe(expected);
    for (const [prefix, suffix] of [["/jsdelivr/npm", "/index.js"], ["/jsdelivr/api/npm", ""]]) {
      const res = await api(`${prefix}/${target}${suffix}`, { redirect: "manual" });
      expect(res.status).toBe(expected ? 307 : 404);
      if (expected) expect(res.headers.get("location")).toBe(`${prefix}/${name}@${expected}${suffix}`);
    }
  });
});
