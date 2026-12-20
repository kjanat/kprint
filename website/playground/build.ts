import { createRequire } from "node:module";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = new URL("./", import.meta.url);
const dist = new URL("dist/", root);

try {
  await Deno.remove(dist, { recursive: true });
} catch (error) {
  if (!(error instanceof Deno.errors.NotFound)) throw error;
}
await bundle(["src/main.tsx"], ["--code-splitting", "--external=./codicon.ttf"]);
await bundle([
  "src/formatter.worker.ts",
  "src/editor.worker.ts",
  "src/css.worker.ts",
  "src/html.worker.ts",
  "src/json.worker.ts",
  "src/ts.worker.ts",
]);
// Deno's bundler leaves the font URL in the CSS, so ship the font alongside it.
const monacoWorker = createRequire(import.meta.url).resolve("monaco-editor/editor/editor.worker.js");
const codiconFont = new URL("../base/browser/ui/codicons/codicon/codicon.ttf", pathToFileURL(monacoWorker));
await Deno.copyFile(codiconFont, new URL("codicon.ttf", dist));
await Deno.copyFile(new URL("index.html", root), new URL("index.html", dist));

async function bundle(entries: string[], options: string[] = []) {
  const args = [
    "bundle",
    "--platform=browser",
    "--format=esm",
    "--minify",
    `--outdir=${fileURLToPath(dist)}`,
    "--frozen-lockfile",
    ...options,
    ...entries,
  ];
  const { success, code } = await new Deno.Command(Deno.execPath(), { args, cwd: fileURLToPath(root), stdout: "inherit", stderr: "inherit" }).output();
  if (!success) throw new Error(`deno bundle ${entries.join(" ")} exited with ${code}`);
}
