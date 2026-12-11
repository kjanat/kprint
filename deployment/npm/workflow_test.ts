import { deepStrictEqual, match } from "node:assert/strict";
import { createHash } from "node:crypto";
import { parse } from "@std/yaml";
import matrix from "../../.github/build-matrix.json" with { type: "json" };
import targets from "./targets.json" with { type: "json" };

interface Workflow {
  jobs: Record<string, { needs?: string[]; steps: { id?: string; name?: string; uses?: string; run?: string; env?: Record<string, string> }[] }>;
}
const workflow = parse(await Deno.readTextFile(new URL("../../.github/workflows/publish.yml", import.meta.url))) as Workflow;
const plan = workflow.jobs.plan.steps.find((step) => step.id === "plan")!.run!;
const sha = "a".repeat(40);
const context = JSON.stringify({ operation: "release", version: "1.2.3", sourceSha: sha, draftRelease: { tag: "1.2.3" } });
// version manager shims put the real npm ahead of the mocks on node's PATH
const node = new TextDecoder().decode((await new Deno.Command("bash", { args: ["-c", "exec node -p process.execPath"], stdout: "piped" }).output()).stdout)
  .trim();
const nodeMock = `exec '${node}' "$@"`;

async function runPlan(env: Record<string, string>) {
  const directory = await Deno.makeTempDir({ prefix: "kprint-plan-test-" });
  try {
    await Deno.mkdir(`${directory}/bin`);
    await Deno.mkdir(`${directory}/crates/kprint`, { recursive: true });
    await Deno.mkdir(`${directory}/.github`);
    await Deno.mkdir(`${directory}/deployment/npm`, { recursive: true });
    for (const file of ["nightly.ts", "names.ts", "targets.json"]) {
      await Deno.copyFile(new URL(`./${file}`, import.meta.url), `${directory}/deployment/npm/${file}`);
    }
    await Deno.writeTextFile(`${directory}/crates/kprint/Cargo.toml`, "version = \"1.2.3\"\n");
    await Deno.writeTextFile(`${directory}/.github/build-matrix.json`, JSON.stringify(matrix));
    for (
      const [name, script] of Object.entries({
        node: nodeMock,
        git: `printf '%s\\n' '${sha}'`,
        gh: "printf \"%s\\n\" \"${TEST_VERIFIED:-true}\"",
        npm: `if [[ -n "\${TEST_LOOKUP_ERROR:-}" ]]; then echo '{"error":{"code":"'"$TEST_LOOKUP_ERROR"'"}}'; exit 1; fi
if [[ -n "\${TEST_LAST_NIGHTLY:-}" ]]; then printf '"%s"\\n' "$TEST_LAST_NIGHTLY"; else echo '{"error":{"code":"E404"}}'; exit 1; fi`,
      })
    ) {
      await Deno.writeTextFile(`${directory}/bin/${name}`, `#!/bin/bash\n${script}\n`);
      await Deno.chmod(`${directory}/bin/${name}`, 0o755);
    }
    await Deno.writeTextFile(`${directory}/output`, "");
    const result = await new Deno.Command("bash", {
      args: ["-c", plan],
      cwd: directory,
      clearEnv: true,
      env: {
        PATH: `${directory}/bin:${Deno.env.get("PATH")}`,
        GITHUB_OUTPUT: `${directory}/output`,
        GITHUB_REPOSITORY: "kjanat/kprint",
        GITHUB_EVENT_NAME: "workflow_dispatch",
        RELEASE_CONTEXT: "",
        NIGHTLY: "false",
        DRY_RUN: "false",
        RELEASE_TAG: "",
        PRERELEASE: "false",
        ...env,
      },
      stdout: "piped",
      stderr: "piped",
    }).output();
    return { code: result.code, output: await Deno.readTextFile(`${directory}/output`), error: new TextDecoder().decode(result.stderr) };
  } finally {
    await Deno.remove(directory, { recursive: true });
  }
}

Deno.test("managed publication plans the complete matrix at the approved signed commit", async () => {
  const result = await runPlan({ RELEASE_CONTEXT: context });
  deepStrictEqual(result.code, 0, result.error);
  match(result.output, /channel=managed\npublish=true\nversion=1.2.3\nnpm_tag=latest/);
  match(result.output, new RegExp(`ref=${sha}`));
  deepStrictEqual(JSON.parse(result.output.split("targets=")[1]), matrix);
});

Deno.test("managed publication rejects other operations before writing the plan", async () => {
  const result = await runPlan({ RELEASE_CONTEXT: context.replace("\"release\"", "\"prepare\"") });
  deepStrictEqual(result.code, 1);
  deepStrictEqual(result.output, "");
  match(result.error, /Expected Beepboop operation release, got prepare/);
});

Deno.test("managed publication rejects unsigned commits, mismatched drafts and incompatible dispatch inputs", async () => {
  const invalidInputs: Record<string, string>[] = [
    { TEST_VERIFIED: "false" },
    { RELEASE_CONTEXT: context.replace("\"tag\":\"1.2.3\"", "\"tag\":\"9.9.9\"") },
    { NIGHTLY: "true" },
    { DRY_RUN: "true" },
  ];
  for (const env of invalidInputs) {
    const result = await runPlan({ RELEASE_CONTEXT: context, ...env });
    deepStrictEqual(result.code, 1);
    deepStrictEqual(result.output, "");
  }
});

Deno.test("published releases only plan downstream distribution", async () => {
  const result = await runPlan({ GITHUB_EVENT_NAME: "release", RELEASE_TAG: "1.2.3" });
  deepStrictEqual(result.code, 0, result.error);
  match(result.output, /channel=distribution/);
  match(result.output, /docker_tags<<EOF\n1.2.3\n1.2\nlatest\nEOF/);
  match(result.output, /targets=\[\]/);
});

Deno.test("nightlies retain their own tag and skip commits already published", async () => {
  const result = await runPlan({ GITHUB_EVENT_NAME: "schedule" });
  deepStrictEqual(result.code, 0, result.error);
  match(result.output, /channel=nightly\npublish=true\nversion=1.2.3-nightly\.[0-9]{8}\.gaaaaaaa\nnpm_tag=nightly/);
  const repeated = await runPlan({ NIGHTLY: "true", TEST_LAST_NIGHTLY: "1.2.3-nightly.20261112.gaaaaaaa" });
  deepStrictEqual(repeated.code, 0, repeated.error);
  match(repeated.output, /publish=false/);
});

Deno.test("stable manual dispatch requires a Beepboop execution", async () => {
  const result = await runPlan({});
  deepStrictEqual(result.code, 1);
  match(result.error, /Start stable releases through Beepboop/);
  deepStrictEqual(result.output, "");
});

function stepOf(job: string, name: string) {
  const step = workflow.jobs[job]?.steps.find((step) => step.name === name);
  if (step === undefined) throw new Error(`${job} has no step ${name}`);
  return step;
}

const nightlyTarballs = [
  ...targets.targets.map((target, index) => [`${String(index).padStart(2, "0")}-kprint-kprint-${target.pkg}-1.2.3.tgz`, `@kprint/kprint-${target.pkg}`]),
  ["16-kprint-kprint-1.2.3.tgz", "@kprint/kprint"],
  ["17-kjanat-fmt-1.2.3.tgz", "@kjanat/fmt"],
];

async function runNightly(listed: (directory: string) => Promise<Record<string, string>>, lookupError?: string, failSecond = false) {
  const step = stepOf("publish-npm", "Publish the nightly to npm").run;
  if (step === undefined) throw new Error("The nightly step runs no script");
  const directory = await Deno.makeTempDir({ prefix: "kprint-nightly-test-" });
  try {
    const tarballs = `${directory}/deployment/npm/tarballs`;
    await Deno.mkdir(`${directory}/bin`);
    await Deno.mkdir(`${directory}/listed/@kprint`, { recursive: true });
    await Deno.mkdir(`${directory}/listed/@kjanat`);
    await Deno.mkdir(tarballs, { recursive: true });
    for (const file of ["nightly.ts", "names.ts", "targets.json"]) {
      await Deno.copyFile(new URL(`./${file}`, import.meta.url), `${directory}/deployment/npm/${file}`);
    }
    for (const [file, name] of nightlyTarballs.toReversed()) {
      const source = `${directory}/source/${file}/package`;
      await Deno.mkdir(source, { recursive: true });
      await Deno.writeTextFile(`${source}/package.json`, JSON.stringify({ name, version: "1.2.3" }));
      const packed = await new Deno.Command("bash", {
        args: ["-c", "tar -czf \"$1\" -C \"$2\" package", "pack", `${tarballs}/${file}`, `${directory}/source/${file}`],
      }).output();
      deepStrictEqual(packed.code, 0);
    }
    for (const [spec, integrity] of Object.entries(await listed(tarballs))) {
      await Deno.writeTextFile(`${directory}/listed/${spec}`, integrity);
    }
    await Deno.writeTextFile(
      `${directory}/bin/npm`,
      `#!/bin/bash
if [[ "$1" == view ]]; then
  ${lookupError ? `echo '{"error":{"code":"${lookupError}"}}'; exit 1` : ""}
  ${failSecond ? `if [[ "$2" == "@kprint/kprint-win32-x64@1.2.3" && -f "${directory}/failed" ]]; then echo '{"error":{"code":"E503"}}'; exit 1; fi` : ""}
  [[ -f "${directory}/listed/$2" ]] || { echo '{"error":{"code":"E404"}}'; exit 1; }
  printf '"%s"\\n' "$(cat "${directory}/listed/$2")"
  exit 0
fi
printf '%s\\n' "$*" >> "${directory}/calls"
${failSecond ? `if [[ "$2" == *01-* ]]; then touch "${directory}/failed"; echo "npm subprocess failed" >&2; exit 7; fi` : ""}
`,
    );
    await Deno.chmod(`${directory}/bin/npm`, 0o755);
    await Deno.writeTextFile(`${directory}/bin/node`, `#!/bin/bash\n${nodeMock}\n`);
    await Deno.chmod(`${directory}/bin/node`, 0o755);
    const result = await new Deno.Command("bash", {
      args: ["-e", "-c", step],
      cwd: directory,
      clearEnv: true,
      env: { PATH: `${directory}/bin:${Deno.env.get("PATH")}`, NPM_TAG: "nightly" },
      stdout: "piped",
      stderr: "piped",
    }).output();
    const calls = await Deno.readTextFile(`${directory}/calls`).catch(() => "");
    return {
      code: result.code,
      receipts: JSON.parse(await Deno.readTextFile(`${directory}/deployment/npm/publication-receipts.json`).catch(() => "null")),
      stdout: new TextDecoder().decode(result.stdout),
      stderr: new TextDecoder().decode(result.stderr),
      calls: calls.trim().split("\n").filter(Boolean),
    };
  } finally {
    await Deno.remove(directory, { recursive: true });
  }
}

async function integrity(path: string) {
  const digest = await crypto.subtle.digest("SHA-512", await Deno.readFile(path));
  return `sha512-${btoa(String.fromCharCode(...new Uint8Array(digest)))}`;
}

const published = (file: string) => `publish deployment/npm/tarballs/${file} --provenance --access public --tag nightly`;

Deno.test("a nightly uploads its tarballs in their numbered order, platform packages first", async () => {
  const result = await runNightly(() => Promise.resolve({}));
  deepStrictEqual(result.code, 0, result.stderr);
  deepStrictEqual(result.calls, nightlyTarballs.map(([file]) => published(file)));
});

Deno.test("a retried nightly skips the tarballs npm already lists and uploads the rest", async () => {
  const result = await runNightly(async (tarballs) => ({
    "@kprint/kprint-freebsd-x64@1.2.3": await integrity(`${tarballs}/00-kprint-kprint-freebsd-x64-1.2.3.tgz`),
  }));
  deepStrictEqual(result.code, 0, result.stderr);
  match(result.stdout, /npm already has @kprint\/kprint-freebsd-x64@1\.2\.3/);
  deepStrictEqual(result.calls, [
    "dist-tag add @kprint/kprint-freebsd-x64@1.2.3 nightly",
    ...nightlyTarballs.slice(1).map(([file]) => published(file)),
  ]);
});

Deno.test("a nightly stops when npm lists a different tarball under the same version", async () => {
  const result = await runNightly(() => Promise.resolve({ "@kprint/kprint-freebsd-x64@1.2.3": "sha512-different" }));
  deepStrictEqual(result.code, 1);
  match(result.stderr, /npm has a different @kprint\/kprint-freebsd-x64@1\.2\.3/);
  deepStrictEqual(result.calls, []);
});

Deno.test("a release publishes its npm tarballs through Beepboop's ledger", () => {
  const publish = stepOf("publish-npm", "Publish to npm");
  match(JSON.stringify(publish), /kjanat\/beepboop\/actions\/publish@[0-9a-f]{40}/);
  match(JSON.stringify(publish), /"npm-tarballs":"deployment\/npm\/tarballs"/);
});

Deno.test("the GitHub release waits only for the binaries", () => {
  deepStrictEqual(workflow.jobs["finalize-release"]?.needs, ["plan", "release-binaries"]);
});

Deno.test("finalization reads the draft release with the Beepboop token", () => {
  const steps = workflow.jobs["finalize-release"]?.steps ?? [];
  const token = steps.findIndex((step) => step.id === "bot");
  const verify = steps.findIndex((step) => step.name === "Verify draft assets before publishing");
  deepStrictEqual(token >= 0 && token < verify, true);
  deepStrictEqual(steps[verify]?.env?.GH_TOKEN, "${{ steps.bot.outputs.token }}");
});

Deno.test("nightly planning stops on registry and authentication failures", async () => {
  for (const error of ["E503", "E401", "E403"]) {
    const result = await runPlan({ NIGHTLY: "true", TEST_LOOKUP_ERROR: error });
    deepStrictEqual(result.code, 1);
    deepStrictEqual(result.output, "");
    match(result.error, /npm lookup failed/);
  }
});

Deno.test("nightly publication never uploads after a failed registry lookup", async () => {
  for (const error of ["E503", "E401", "E403"]) {
    const result = await runNightly(() => Promise.resolve({}), error);
    deepStrictEqual(result.code, 1);
    deepStrictEqual(result.calls, []);
    match(result.stderr, /npm lookup failed/);
  }
});

Deno.test("a failed npm subprocess preserves earlier receipts and fails the job", async () => {
  const result = await runNightly(() => Promise.resolve({}), undefined, true);
  deepStrictEqual(result.code, 1);
  deepStrictEqual(result.calls.length, 2);
  deepStrictEqual(result.receipts.packages.length, 1);
  deepStrictEqual(result.receipts.packages[0].spec, "@kprint/kprint-freebsd-x64@1.2.3");
  deepStrictEqual(result.receipts.packages[0].outcome, "accepted");
});

Deno.test("tested tarballs and partial nightly receipts retain the documented recovery window", () => {
  const artifact = JSON.stringify(stepOf("build-npm", "Upload the npm tarballs"));
  match(artifact, /"retention-days":30/);
  match(JSON.stringify(stepOf("publish-npm", "Publish the nightly to npm")), /"timeout-minutes":12/);
  const receipts = JSON.stringify(stepOf("publish-npm", "Preserve nightly publication receipts"));
  match(receipts, /always\(\)/);
  match(receipts, /"retention-days":30/);
  match(receipts, /github.run_attempt/);
});

Deno.test("finalization publishes refs with an empty identity when Beepboop returns none", () => {
  const step = workflow.jobs["finalize-release"]?.steps.find((step) => step.uses?.startsWith("kjanat/beepboop/actions/publish-refs@"));
  deepStrictEqual(step?.env, { "${{ insert }}": "${{ fromJSON(steps.bot.outputs.gitId || '{}') }}" });
});

Deno.test("a reused draft release loses the archives this build doesn't upload", async () => {
  const binaries = parse(await Deno.readTextFile(new URL("../../.github/workflows/binaries.yml", import.meta.url))) as Workflow;
  const step = binaries.jobs.upload.steps.find((step) => step.name === "Upload binaries")?.run;
  if (step === undefined) throw new Error("binaries.yml uploads no binaries");
  const directory = await Deno.makeTempDir({ prefix: "kprint-binaries-test-" });
  try {
    await Deno.mkdir(`${directory}/bin`);
    await Deno.mkdir(`${directory}/release-assets`);
    for (const name of ["kprint-a.zip", "kprint-b.zip"]) await Deno.writeTextFile(`${directory}/release-assets/${name}`, name);
    await Deno.writeTextFile(
      `${directory}/bin/gh`,
      `#!/bin/bash
printf '%s\\n' "$*" >> "${directory}/calls"
if [[ "$2" == view ]]; then printf '%s\\n' kprint-a.zip dprint-a.zip dprint-b.zip; fi
`,
    );
    await Deno.chmod(`${directory}/bin/gh`, 0o755);
    const result = await new Deno.Command("bash", {
      args: ["-e", "-c", step],
      cwd: directory,
      clearEnv: true,
      env: { PATH: `${directory}/bin:${Deno.env.get("PATH")}`, RELEASE_TAG: "1.2.3" },
      stderr: "piped",
    }).output();
    deepStrictEqual(result.code, 0, new TextDecoder().decode(result.stderr));
    deepStrictEqual((await Deno.readTextFile(`${directory}/calls`)).trim().split("\n"), [
      "release view 1.2.3 --json assets --jq .assets[].name | select(endswith(\".zip\"))",
      "release delete-asset 1.2.3 dprint-a.zip --yes",
      "release delete-asset 1.2.3 dprint-b.zip --yes",
      "release upload 1.2.3 release-assets/kprint-a.zip release-assets/kprint-b.zip --clobber",
    ]);
  } finally {
    await Deno.remove(directory, { recursive: true });
  }
});

Deno.test("finalization accepts the checksum manifest the binaries workflow writes, and no other", async () => {
  const binaries = parse(await Deno.readTextFile(new URL("../../.github/workflows/binaries.yml", import.meta.url))) as Workflow;
  const write = binaries.jobs.upload.steps.find((step) => step.name === "Update checksums for the complete release")?.run;
  const verify = stepOf("finalize-release", "Verify draft assets before publishing").run;
  if (write === undefined || verify === undefined) throw new Error("A checksum step runs no script");
  const directory = await Deno.makeTempDir({ prefix: "kprint-checksums-test-" });
  const hex = (bytes: Uint8Array) => createHash("sha256").update(bytes).digest("hex");
  try {
    await Deno.mkdir(`${directory}/bin`);
    await Deno.mkdir(`${directory}/work`);
    await Deno.writeTextFile(
      `${directory}/bin/gh`,
      `#!/bin/bash
case "$2" in
  view) cat "${directory}/release.json" ;;
  upload) cp "$4" "${directory}/SHASUMS256.txt" ;;
  download) cp "${directory}/SHASUMS256.txt" "$7/" ;;
  *) exit 1 ;;
esac
`,
    );
    await Deno.writeTextFile(`${directory}/bin/deno`, `#!/bin/bash\nexec '${Deno.execPath()}' "$@"\n`);
    for (const name of ["gh", "deno"]) await Deno.chmod(`${directory}/bin/${name}`, 0o755);
    const archives = targets.targets.map(({ zipFileName }) => ({
      name: zipFileName,
      state: "uploaded",
      size: 1,
      digest: `sha256:${hex(new TextEncoder().encode(zipFileName))}`,
    }));
    const release = (checksums: string) => ({
      isDraft: true,
      targetCommitish: sha,
      assets: [...archives, { name: "SHASUMS256.txt", state: "uploaded", size: 1, digest: `sha256:${checksums}` }],
    });
    await Deno.writeTextFile(`${directory}/release.json`, JSON.stringify({ assets: archives }));
    const run = (script: string, cwd: string) =>
      new Deno.Command("bash", {
        args: ["-e", "-c", script],
        cwd,
        clearEnv: true,
        env: {
          PATH: `${directory}/bin:${Deno.env.get("PATH")}`,
          RELEASE_TAG: "1.2.3",
          SOURCE_SHA: sha,
          RUNNER_TEMP: `${directory}/work`,
          DENO_DIR: `${directory}/deno`,
        },
        stdout: "piped",
        stderr: "piped",
      }).output();
    const written = await run(write, `${directory}/work`);
    deepStrictEqual(written.code, 0, new TextDecoder().decode(written.stderr));
    const manifest = await Deno.readFile(`${directory}/SHASUMS256.txt`);
    await Deno.writeTextFile(`${directory}/release.json`, JSON.stringify(release(hex(manifest))));
    const repository = new URL("../..", import.meta.url).pathname;
    const accepted = await run(verify, repository);
    deepStrictEqual(accepted.code, 0, new TextDecoder().decode(accepted.stderr));
    const tampered = new TextEncoder().encode(new TextDecoder().decode(manifest).replace(/^[0-9a-f]/, (digit) => digit === "0" ? "1" : "0"));
    await Deno.writeFile(`${directory}/SHASUMS256.txt`, tampered);
    await Deno.writeTextFile(`${directory}/release.json`, JSON.stringify(release(hex(tampered))));
    const rejected = await run(verify, repository);
    deepStrictEqual(rejected.code, 1);
    match(new TextDecoder().decode(rejected.stderr), /SHASUMS256\.txt doesn't list the digests/);
  } finally {
    await Deno.remove(directory, { recursive: true });
  }
});
