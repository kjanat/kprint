import type { Environment } from "monaco-editor";

globalThis.MonacoEnvironment = {
  getWorker(_workerId, label) {
    return new Worker(new URL(workerPath(label), import.meta.url), { type: "module", name: label });
  },
} satisfies Environment;

function workerPath(label: string) {
  switch (label) {
    case "typescript":
    case "javascript":
      return "./ts.worker.js";
    case "json":
      return "./json.worker.js";
    case "css":
    case "scss":
    case "less":
      return "./css.worker.js";
    case "html":
    case "handlebars":
    case "razor":
      return "./html.worker.js";
    default:
      return "./editor.worker.js";
  }
}
