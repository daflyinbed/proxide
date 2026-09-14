import { describe, expect, it } from "vitest";
import { apiJson, packagePath, uniqueName } from "../helpers.js";
import {
  createTempPackageDir,
  execNpm,
  npmLogin,
  writeNpmrc,
} from "../npm-cli-helpers.js";

describe("npm publish preserves existing dist-tags", () => {
  it.each(["next", "latest"])("merges a publish with tag %s into existing tags", async (tag) => {
    const name = uniqueName(`e2e-publish-tags-${tag}`);
    const token = await npmLogin(uniqueName(`e2e-tags-publisher-${tag}`), "pass1234");
    const firstDir = await createTempPackageDir(name, "1.0.0");
    await writeNpmrc(firstDir, token);

    const firstPublish = await execNpm(["publish"], { cwd: firstDir });
    expect(firstPublish.exitCode, firstPublish.stderr).toBe(0);

    const addTag = await execNpm(["dist-tag", "add", `${name}@1.0.0`, "beta"], {
      cwd: firstDir,
    });
    expect(addTag.exitCode, addTag.stderr).toBe(0);

    const tagsPath = `/npm/-/package/${name}/dist-tags`;
    const before = await apiJson(tagsPath);
    expect(before.res.status).toBe(200);
    expect(before.body).toEqual({ latest: "1.0.0", beta: "1.0.0" });

    const secondDir = await createTempPackageDir(name, "2.0.0");
    await writeNpmrc(secondDir, token);
    const secondPublish = await execNpm(["publish", "--tag", tag], { cwd: secondDir });
    expect(secondPublish.exitCode, secondPublish.stderr).toBe(0);

    const expectedTags = { latest: "1.0.0", beta: "1.0.0", [tag]: "2.0.0" };
    const tags = await apiJson(tagsPath);
    expect(tags.res.status).toBe(200);
    expect.soft(tags.body).toEqual(expectedTags);

    for (const accept of ["application/json", "application/vnd.npm.install-v1+json"]) {
      const packument = await apiJson(packagePath(name), { headers: { accept } });
      expect(packument.res.status).toBe(200);
      expect.soft(packument.body["dist-tags"]).toEqual(expectedTags);
      expect(Object.keys(packument.body.versions).sort()).toEqual(["1.0.0", "2.0.0"]);
    }
  });
});
