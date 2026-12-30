#!/usr/bin/env node
import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { runInstall } from "./install_api.ts";

try {
  runDprintExe(runInstall());
} catch (err) {
  console.error(err instanceof Error ? err.message : err);
  process.exit(1);
}

function runDprintExe(exePath: string): void {
  const result = spawnSync(exePath, process.argv.slice(2), {
    stdio: "inherit",
  });
  if (result.error) {
    if (!existsSync(exePath)) {
      throw new Error(
        "Could not find exe at path '"
          + exePath
          + "'. Maybe try installing kprint again.",
      );
    }
    throw result.error;
  }

  process.exit(result.status ?? 1);
}
