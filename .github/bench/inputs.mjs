// Hyperfine runs these hooks outside the timed interval.
import { createHash } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";

const [, , action, manifest] = process.argv;
const { files, edits, expected } = JSON.parse(readFileSync(manifest, "utf8"));
if (action === "edit") {
  for (const [file, bytes] of Object.entries(edits)) writeFileSync(file, Buffer.from(bytes, "base64"));
} else if (action === "verify") {
  const hash = createHash("sha256");
  for (const file of files) hash.update(createHash("sha256").update(readFileSync(file)).digest());
  if (hash.digest("hex") !== expected) throw new Error("Formatted output differs from the upstream reference");
} else {
  throw new Error("Expected edit or verify");
}
