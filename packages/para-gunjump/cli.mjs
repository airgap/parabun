#!/usr/bin/env node
import { parseArgs } from "node:util";
import { build } from "./index.mjs";

const { values, positionals } = parseArgs({
  options: {
    emit: { type: "string" },
    outfile: { type: "string", short: "o" },
    kernel: { type: "string" },
    buffer: { type: "string", multiple: true },
    help: { type: "boolean", short: "h" },
  },
  allowPositionals: true,
});
if (values.help || positionals.length !== 1 || !values.outfile) {
  console.log("Usage: para-gunjump <entry> -o <file> [--emit exe|wasm|shared|object|cpp] [--kernel module.pts] [--buffer export.parameter]");
  process.exitCode = values.help ? 0 : 2;
} else {
  build(positionals[0], { outfile: values.outfile, emit: values.emit, kernel: values.kernel, buffers: values.buffer });
}
