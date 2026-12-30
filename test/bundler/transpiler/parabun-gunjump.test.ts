import { expect, test } from "bun:test";
import { bunEnv, bunExe, tempDir } from "harness";
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { build, kernels } from "@lyku/gunjump";

test("Gunjump bundles Para modules and emits only reachable functions", () => {
  using dir = tempDir("gunjump-exports", {
    "helpers.pts": "export pure function square(x: number): number { return x*x; }",
    "main.pts": `import { square } from "./helpers.pts";
      function unused() { return "unused"; }
      export function energy(input: Float64Array) {
        let sum = 0;
        for (let i = 0; i < input.length; i++) sum += square(input[i]);
        return sum;
      }`,
  });
  const outfile = join(String(dir), "module.cpp");
  const result = build(join(String(dir), "main.pts"), {
    compiler: bunExe(),
    emit: "cpp",
    outfile,
    buffers: ["energy.input"],
  });
  expect(result.exports).toEqual(["energy"]);
  const cpp = readFileSync(outfile, "utf8");
  expect(cpp).toContain("double energy(double *p0,unsigned n0)");
  expect(cpp).toContain("struct gunjump_slice");
  expect(cpp).not.toContain("unused");
});

test("Gunjump preserves public aliases and declares mutually recursive functions before use", () => {
  const result = kernels(`function odd(n) { return n ? even(n - 1) : 0; }
    const even = n => n ? odd(n - 1) : 1;
    export { even as parity };`);
  expect(result.exports).toEqual(["parity"]);
  expect(result.cpp).toContain("double parity(double p0)");
  expect(result.cpp.match(/static double gunjump_[a-f0-9]+\([^)]*\);/g)).toHaveLength(2);
});

test("Gunjump rejects unknown ABI parameters, cycles and unsupported native syntax", () => {
  expect(() => kernels("export function f(x){return x;}", { buffers: ["f.y"] })).toThrow("Unknown buffer");
  expect(() => kernels("const a=b,b=a; export const f=()=>a;")).toThrow("cyclic constant");
  expect(() => kernels("export function f(x){return x.name;}", { file: "entry.js" })).toThrow("entry.js:1:");
  expect(() => kernels("export function f(x){return fetch(x);}")).toThrow("unknown native call");
  expect(() => kernels("export function f(x){return Math.min(x++, x);}")).toThrow("separate statement");
  expect(() => kernels("export async function f(){return 1;}")).toThrow("unsupported");
  expect(() => kernels("export const f=()=>Math.sqrt(1,2);")).toThrow("expected 1 arguments");
});

test("Gunjump numeric exports run in WebAssembly with checked bounds and signed zero", () => {
  using dir = tempDir("gunjump-wasm", {
    "scale.pts": `export function scale(a: Float64Array, factor: number) {
        let sum = 0;
        for (let i = 0; i < a.length; i++) {
          a[i] *= factor;
          sum += a[i];
        }
        return sum;
      }
      export const get = (a: Float64Array, i: number) => a[i];
      export function rounded(x: number) { return Math.round(x); }
      export function truth(x: number) { for (; x;) { return 1; } return 0; }`,
  });
  const outfile = join(String(dir), "scale.wasm");
  build(join(String(dir), "scale.pts"), {
    compiler: bunExe(),
    emit: "wasm",
    outfile,
    buffers: ["scale.a", "get.a"],
  });
  const instance = new WebAssembly.Instance(new WebAssembly.Module(readFileSync(outfile)));
  const { memory, __heap_base, scale, get, rounded, truth } = instance.exports as {
    memory: WebAssembly.Memory;
    __heap_base: WebAssembly.Global;
    scale(address: number, length: number, factor: number): number;
    get(address: number, length: number, index: number): number;
    rounded(x: number): number;
    truth(x: number): number;
  };
  memory.grow(1);
  const data = new Float64Array(memory.buffer, Number(__heap_base), 3);
  data.set([2, 3, 7]);
  expect(scale(data.byteOffset, data.length, 0.5)).toBe(6);
  expect(Array.from(data)).toEqual([1, 1.5, 3.5]);
  for (const i of [-1, 0.5, 3, NaN]) {
    expect(() => get(data.byteOffset, data.length, i)).toThrow(WebAssembly.RuntimeError);
  }
  for (const x of [-Infinity, -1.5, -0.5, -0, 0, 0.49999999999999994, 0.5, Infinity, NaN]) {
    expect(rounded(x)).toBe(Math.round(x));
    expect(truth(x)).toBe(Number(Boolean(x)));
  }
});

test("the Gunjump workspace command resolves Para imports from a TypeScript entry", () => {
  using dir = tempDir("gunjump-mixed", {
    "square.pts": "export pure function square(n: number) { return n * n; }",
    "app.ts": 'import { square } from "./square.pts"; console.log(square(Number(process.argv[2])));',
  });
  const outfile = join(String(dir), "app.mjs");
  execFileSync(bunExe(), ["run", "gunjump", join(String(dir), "app.ts"), "--emit", "js", "-o", outfile], {
    cwd: join(import.meta.dir, "../../.."),
    env: { ...bunEnv, PARABUN: bunExe() },
  });
  for (const n of [0, 3, -8.5]) {
    expect(execFileSync(bunExe(), [outfile, String(n)], { env: bunEnv, encoding: "utf8" }).trim()).toBe(String(n * n));
  }
});
