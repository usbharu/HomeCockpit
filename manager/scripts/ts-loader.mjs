import { statSync } from "node:fs";
import { registerHooks } from "node:module";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const managerRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const srcRoot = path.join(managerRoot, "src");

function isExistingFile(candidate) {
  try {
    return statSync(candidate).isFile();
  } catch {
    return false;
  }
}

function resolveTsFile(candidate) {
  if (isExistingFile(candidate)) {
    return candidate;
  }
  if (isExistingFile(`${candidate}.ts`)) {
    return `${candidate}.ts`;
  }
  const indexFile = path.join(candidate, "index.ts");
  if (isExistingFile(indexFile)) {
    return indexFile;
  }
  return null;
}

registerHooks({
  resolve(specifier, context, nextResolve) {
    let candidate = null;

    if (specifier.startsWith("@/")) {
      candidate = path.join(srcRoot, specifier.slice(2));
    } else if (
      (specifier.startsWith("./") || specifier.startsWith("../")) &&
      context.parentURL?.startsWith("file:")
    ) {
      const parentDir = path.dirname(fileURLToPath(context.parentURL));
      candidate = path.resolve(parentDir, specifier);
    }

    if (candidate) {
      const resolved = resolveTsFile(candidate);
      if (resolved) {
        return {
          url: pathToFileURL(resolved).href,
          shortCircuit: true,
        };
      }
    }

    return nextResolve(specifier, context);
  },
});
