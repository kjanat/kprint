// @ts-check
import { execFileSync, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { appendFileSync, closeSync, mkdtempSync, openSync, rmSync, writeFileSync } from "node:fs";
import { basename, join } from "node:path";
import { arch, env, platform, report } from "node:process";

const releases = "https://github.com/kjanat/kprint/releases";
const number = "(?:0|[1-9][0-9]*)";
const identifier = `(?:${number}|[0-9]*[A-Za-z-][0-9A-Za-z-]*)`;
const versionPattern = new RegExp(
  `^${number}\\.${number}\\.${number}(?:-${identifier}(?:\\.${identifier})*)?(?:\\+[0-9A-Za-z-]+(?:\\.[0-9A-Za-z-]+)*)?$`,
);
const mode = basename(import.meta.filename, ".mjs");

/** @param {"GITHUB_PATH" | "GITHUB_OUTPUT" | "RUNNER_TEMP"} name */
function required(name) {
  const value = env[name];
  if (!value || /[\r\n]/.test(value)) throw new Error(`Invalid or missing ${name}`);
  return value;
}

/** @param {string} url */
async function download(url) {
  const response = await fetch(url, { signal: AbortSignal.timeout(60_000) });
  if (!response.ok) throw new Error(`${url}: HTTP ${response.status}`);
  return response;
}

/** @param {string} input */
async function resolveVersion(input) {
  if (input === "latest") {
    const response = await fetch(`${releases}/latest`, { method: "HEAD", redirect: "manual", signal: AbortSignal.timeout(15_000) });
    const location = new URL(response.headers.get("location") ?? "", releases);
    const prefix = `${releases}/tag/`;
    if (response.status < 300 || response.status >= 400 || !location.href.startsWith(prefix)) {
      throw new Error(`Cannot resolve the latest kprint release (HTTP ${response.status})`);
    }
    input = location.href.slice(prefix.length);
  }
  const version = input.replace(/^v/, "");
  if (!versionPattern.test(version)) throw new Error(`Expected latest or an exact kprint version, got ${input}`);
  return version;
}

function linuxLibc() {
  const data = report.getReport();
  const header = "header" in data ? data.header : null;
  return header && typeof header === "object" && "glibcVersionRuntime" in header ? "gnu" : "musl";
}

function assetName() {
  const cpu = arch === "x64" ? "x86_64" : arch === "arm64" ? "aarch64" : undefined;
  const target = platform === "win32"
    ? "pc-windows-msvc"
    : platform === "darwin"
    ? "apple-darwin"
    : platform === "linux"
    ? `unknown-linux-${linuxLibc()}`
    : undefined;
  if (!cpu || !target) throw new Error(`Unsupported kprint runner: ${platform}/${arch}`);
  return `kprint-${cpu}-${target}.zip`;
}

/** @param {string} version */
async function install(version) {
  const asset = assetName();
  const base = `${releases}/download/${version}`;
  const manifest = await (await download(`${base}/SHASUMS256.txt`)).text();
  const digest = manifest.split(/\r?\n/).map((line) => /^([a-f0-9]{64})\s+\*?(\S+)$/.exec(line))
    .find((entry) => entry?.[2] === asset)?.[1];
  if (!digest) throw new Error(`No SHA-256 checksum for ${asset}`);
  const zip = Buffer.from(await (await download(`${base}/${asset}`)).arrayBuffer());
  if (createHash("sha256").update(zip).digest("hex") !== digest) throw new Error(`Checksum mismatch for ${asset}`);

  const dir = mkdtempSync(join(required("RUNNER_TEMP"), "kprint-"));
  const archive = join(dir, asset);
  const name = platform === "win32" ? "kprint.exe" : "kprint";
  const bin = join(dir, name);
  try {
    writeFileSync(archive, zip);
    // Older releases contain only the CLI. Extract only recognized names.
    const compiler = name.replace("kprint", "kprint-compiler");
    const entries = platform === "win32"
      ? execFileSync("tar.exe", ["-tf", archive], { encoding: "utf8" })
      : execFileSync("unzip", ["-Z1", archive], { encoding: "utf8" });
    const files = entries.split(/\r?\n/).includes(compiler) ? [name, compiler] : [name];
    for (const file of files) {
      const fd = openSync(join(dir, file), "wx", 0o755);
      try {
        if (platform === "win32") execFileSync("tar.exe", ["-xOf", archive, file], { stdio: ["ignore", fd, "inherit"] });
        else execFileSync("unzip", ["-p", archive, file], { stdio: ["ignore", fd, "inherit"] });
      } finally {
        closeSync(fd);
      }
    }
    rmSync(archive);
    return { dir, bin };
  } catch (error) {
    rmSync(dir, { recursive: true, force: true });
    throw error;
  }
}

/** @param {unknown} args @returns {args is string[]} */
function isArguments(args) {
  return Array.isArray(args) && args.every((value) => typeof value === "string");
}

if (mode !== "install" && mode !== "fmt" && mode !== "check") throw new Error(`Unknown kprint action: ${mode}`);
/** @type {unknown} */
const args = JSON.parse(env.INPUT_ARGS || "[]");
if (!isArguments(args)) throw new Error("args must be a JSON array of strings");
const version = await resolveVersion(env.INPUT_VERSION?.trim() || "latest");
const { dir, bin } = await install(version);
appendFileSync(required("GITHUB_PATH"), `${dir}\n`);
appendFileSync(required("GITHUB_OUTPUT"), `version=${version}\nbin=${bin}\n`);

if (mode !== "install") {
  const result = spawnSync(bin, [mode, ...args], { cwd: env["INPUT_WORKING-DIRECTORY"] || undefined, stdio: "inherit" });
  if (result.error) throw result.error;
  process.exitCode = result.status ?? 1;
}
