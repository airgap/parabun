import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { kernels } from "./kernels.mjs";

export { kernels };
export { lower } from "./lower.mjs";

const runtime = fileURLToPath(new URL("./runtime.hpp", import.meta.url));
export function build(entry, {
  outfile, emit = "exe", kernel, buffers = [],
  compiler = process.env.PARABUN ?? (process.versions.bun ? process.execPath :
    process.env.npm_config_user_agent?.startsWith("bun/") ? process.env.npm_execpath : "parabun"),
  cxx = process.env.CXX ?? "clang++",
} = {}) {
  if (!outfile) throw new TypeError("Gunjump requires an output path");
  if (!["exe","wasm","object","shared","cpp"].includes(emit)) throw new TypeError("Unknown Gunjump output: " + emit);
  if (kernel && emit !== "exe") throw new TypeError("--kernel requires executable output");
  if (emit === "exe" && !kernel && buffers.length) throw new TypeError("Buffer parameters require native exports");
  const input = resolve(entry), output = resolve(outfile);
  if (output === input || (kernel && output === resolve(kernel))) throw new Error("Output would overwrite source");
  const dir = mkdtempSync(join(tmpdir(), "para-gunjump-"));
  const js = join(dir, "module.mjs");
  try {
    const imports = [];
    if (kernel) {
      const wasm = join(dir, "kernel.wasm");
      build(kernel, { outfile: wasm, emit: "wasm", compiler, cxx, buffers });
      const pkg = join(dir, "node_modules", "gunjump-kernel");
      mkdirSync(pkg, { recursive: true });
      const bytes = JSON.stringify(readFileSync(wasm).toString("base64"));
      writeFileSync(join(pkg, "index.js"), `
const mod = new WebAssembly.Module(Buffer.from(${bytes}, "base64"));
const env = Object.create(Math);
env.fmod = (a,b) => a%b;
const instance = new WebAssembly.Instance(mod, { env });
export default instance.exports;
`);
      imports.push("--external", "gunjump-kernel");
    }
    // The AOT checker accepts standard JavaScript. Para syntax must be lowered before it sees the module.
    execFileSync(compiler, ["build", input, "--target", emit === "exe" ? "bun" : "browser",
      "--format", "esm", ...imports, "--outfile", js], { stdio: "inherit" });
    if (emit === "exe") {
      execFileSync(compiler, ["build", js, "--compile", "--aot", "--outfile", output], { stdio: "inherit" });
      return { output, emit };
    }
    const { cpp, exports } = kernels(readFileSync(js, "utf8"), { file: input, buffers });
    const combined = cpp.replace('#include "runtime.hpp"', () => readFileSync(runtime, "utf8").replace("#pragma once", ""));
    if (emit === "cpp") {
      writeFileSync(output, combined);
    } else {
      const path = join(dir, "module.cpp");
      writeFileSync(path, combined);
      const flags = ["-std=c++20","-O3","-ffp-contract=off","-fno-exceptions","-fno-rtti","-fno-math-errno",
        "-Werror=return-type","-Werror=unsequenced","-Werror=uninitialized","-Werror=sometimes-uninitialized"];
      if (emit === "wasm") {
        flags.push("--target=wasm32-unknown-unknown", "-nostdlib", "-mbulk-memory",
          "-Wl,--no-entry", "-Wl,--export-memory", "-Wl,--export=__heap_base", "-Wl,--import-undefined",
          ...exports.map(name => "-Wl,--export=" + name));
      } else {
        flags.push("-fPIC", "-fvisibility=hidden", emit === "shared" ? "-shared" : "-c");
        if (emit === "shared") flags.push("-nostdlib++", "-lm");
      }
      execFileSync(cxx, [...flags, path, "-o", output], { stdio: "inherit" });
    }
    return { output, emit, exports };
  } finally {
    rmSync(dir, { recursive: true });
  }
}
