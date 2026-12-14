import { rejects, strictEqual } from "node:assert/strict";
import { test } from "node:test";

test("exact CLI pins select the matching release assets", async (t) => {
  const request = t.mock.method(globalThis, "fetch", () => new Response(null, { status: 404 }));
  async function install(version) {
    process.env.INPUT_VERSION = version;
    return await import(`../../.action-smoke/install/install.mjs?version=${encodeURIComponent(version)}`);
  }

  for (const version of ["1.2.3", "v1.2.3-rc.1", "1.2.3-beta.2+build.5"]) {
    await rejects(install(version), /HTTP 404/);
    strictEqual(request.mock.calls.at(-1).arguments[0], `https://github.com/kjanat/kprint/releases/download/${version.replace(/^v/, "")}/SHASUMS256.txt`);
  }
  for (const version of ["1.2", "1.2.3-", "1.2.3-rc.01", "1.2.3-a..b", "1.2.3-rc/other"]) {
    await rejects(install(version), /Expected latest or an exact kprint version/);
  }
  strictEqual(request.mock.callCount(), 3);
});
