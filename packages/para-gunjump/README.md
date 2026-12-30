# Gunjump

With the ParaBun workspace dependencies installed, build a Para program from the repository root with `parabun run gunjump app.pts -o app`.
Use the path to your ParaBun binary in place of `parabun` if your build is named `bun`.
The workspace command uses the invoking ParaBun. For the standalone `para-gunjump` command
set `PARABUN` to the compiler path. Both commands use Node for the build driver.

## Program and kernel compilation

The default executable path bundles the Para module graph, then uses ParaBun's
`--compile --aot` for the resulting JavaScript. The application retains the runtime
for objects, strings, modules, I/O and async code. ParaBun's AOT restrictions apply.

For numeric exports, Gunjump lowers the bundled AST to C++20. `--emit cpp` produces a
self-contained translation unit. `object` and `shared` build native libraries with
C linkage. `wasm` uses the freestanding wasm32 target. Set `CXX` to Clang with a
matching linker on PATH. WebAssembly builds require wasm-ld.

For example, save this module as `math.pts`.

```ts
pure function square(x: number): number { return x * x; }
export function energy(values: Float64Array) {
  let sum = 0;
  for (let i = 0; i < values.length; i++) sum += square(values[i]);
  return sum;
}
```

```sh
parabun run gunjump math.pts --emit shared --buffer energy.values -o math.so
parabun run gunjump math.pts --emit wasm --buffer energy.values -o math.wasm
```

To bundle a kernel in an application, save this as `app.pts` and run
`parabun run gunjump app.pts --kernel math.pts --buffer energy.values -o app`.
The executable contains the WebAssembly bytes and creates one instance.

```ts
import numeric from "gunjump-kernel";
numeric.memory.grow(1);
const data = new Float64Array(numeric.memory.buffer, Number(numeric.__heap_base), 4);
data.set([1, 2, 3, 4]);
console.log(numeric.energy(data.byteOffset, data.length));
```

## Native contract

Use named exports with numeric parameters and numeric returns. Each scalar is an
IEEE 754 double. Comparisons used as numeric values become 0 or 1. Declare each
slice with `--buffer export.parameter` because bundling removes type annotations.
A slice expands to a double pointer and a 32-bit unsigned element count. Pass
a byte offset for WebAssembly. Callers provide valid aligned backing memory.
Fractional and out-of-range indices trap. Refresh typed views after memory growth.
For standalone Wasm supply math imports from `Math` under `env` and implement
`env.fmod` as `(a, b) => a % b` when remainder is used.

The numeric path supports statically resolved functions, recursion, arithmetic,
branches, loops, indexed reads and writes, and selected Math intrinsics. Keep
side effects in separate statements. Leave dynamic dispatch, mutable object
graphs and async functions in the application. Native compilation reports
unsupported syntax against the bundled source and propagates linker errors.

## Embedding

`build(entry, { outfile, emit, compiler, cxx, buffers, kernel })` uses the same
driver as the CLI. `kernels(source, { file, buffers })` returns C++ and export
names from a bundled module. `lower(source, abi, file)` exposes the shared
traversal for hosts with their own layouts. A host supplies `roots` and a
`signature(name, functionNode, context)` returning `{result, args}`. The result
contains declarations, headers and definitions in dependency order. Only use
trusted host adapters because their callbacks can emit native code.
