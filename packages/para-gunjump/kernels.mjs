import { lower } from "./lower.mjs";

const nativeName = id => "gunjump_" + Buffer.from(id.name).toString("hex");
const abiName = /^[a-zA-Z][a-zA-Z0-9_]*$/;
const reserved = new Set(["main", "memory", "memcpy", "memset", "atan2", "fmod", "signum", "require", "pi", "lower", "upper"]);
const intrinsics = new Map([
  ["Math.min","gunjump_min"], ["Math.max","gunjump_max"], ["Math.sign","gunjump_sign"], ["Boolean","gunjump_truth"],
]);
const unary = ["sin","cos","tan","asin","acos","atan","exp","log","log2","log10","cbrt"];
const binary = ["pow","hypot"];
const prelude = `
#ifdef __wasm__
${unary.map(op => `extern "C" double ${op}(double);`).join("\n")}
${binary.map(op => `extern "C" double ${op}(double, double);`).join("\n")}
#endif
struct gunjump_slice {
    double *ptr;
    unsigned length;
    double &operator[](double i) const {
        require(i>=0 && i<length && i==unsigned(i));
        return ptr[unsigned(i)];
    }
};
static bool gunjump_truth(double x) { return x!=0 && !__builtin_isnan(x); }
static double gunjump_round(double x) {
    if (!__builtin_isfinite(x) || x == 0) return x;
    if (x >= -0.5 && x < 0) return -0.0;
    const double f = __builtin_floor(x);
    return x-f < 0.5 ? f : f+1;
}
static double gunjump_min(double x, double y) {
    if (__builtin_isnan(x) || __builtin_isnan(y)) return __builtin_nan("");
    if (x==y) return __builtin_signbit(x) ? x : y;
    return x<y ? x : y;
}
static double gunjump_max(double x, double y) { return -gunjump_min(-x, -y); }
static double gunjump_sign(double x) { return x==0 || __builtin_isnan(x) ? x : signum(x); }
`;

// The public ABI accepts doubles and explicit slices. A slice expands into (address, element count).
export function kernels(source, { file, buffers = [] } = {}) {
  const requested = new Set(buffers);
  if (requested.size !== buffers.length) throw new SyntaxError("Duplicate buffer parameter");
  const slices = new Map(), wrappers = [], external = [];
  const writes = new WeakSet();
  const result = lower(source, {
    symbol: nativeName,
    prepare({ functions, exports, used, fail }) {
      if (!exports.size) throw new SyntaxError("A numeric module must export at least one function");
      for (const [name, local] of exports) {
        if (!abiName.test(name) || reserved.has(name) || unary.includes(name) || binary.includes(name)) throw new SyntaxError("Invalid native export: " + name);
        const f = functions.get(local);
        if (!f) throw new SyntaxError("Expected an exported function: " + name);
        used.add(local);
        external.push(name);
        const args = [], params = [];
        const marked = new Set();
        f.params.forEach((p, i) => {
          if (p.type !== "Identifier") fail(p);
          if (requested.delete(name + "." + p.name)) {
            marked.add(p.name);
            params.push(`double *p${i},unsigned n${i}`);
            args.push(`gunjump_slice{p${i},n${i}}`);
          } else {
            params.push("double p" + i);
            args.push("p" + i);
          }
        });
        if (slices.has(local)) fail(f, "duplicate native function export");
        slices.set(local, marked);
        wrappers.push(`extern "C" __attribute__((visibility("default"))) double ${name}(${params}) { return ${nativeName({name:local})}(${args}); }`);
      }
      if (requested.size) throw new SyntaxError("Unknown buffer parameter: " + [...requested].join(", "));
    },
    signature(name, f, { fail }) {
      for (const p of f.params) {
        if (p.type !== "Identifier") fail(p);
      }
      return { result: "double", args: f.params.map(p => slices.get(name)?.has(p.name) ? "gunjump_slice" : "double") };
    },
    condition(node, ctx) {
      return "gunjump_truth(" + ctx.expr(node) + ")";
    },
    local(d, ctx) {
      return "double " + nativeName(d.id) + "=" + ctx.expr(d.init) + ";";
    },
    expression(n, ctx) {
      const { text, fail, name } = ctx;
      if (n.type === "AssignmentExpression" || n.type === "UpdateExpression") {
        // C++ may evaluate function arguments in a different order.
        if (!writes.has(n)) fail(n, "use a separate statement for writes in a numeric kernel");
        const target = n.left ?? n.argument;
        if (target.type === "MemberExpression" && !target.computed) fail(target, "read-only member");
      }
      if (n.type === "MemberExpression") {
        if (n.optional) fail(n);
        if (n.object.name === "Math" && !n.computed && typeof Math[n.property.name] === "number")
          return String(Math[n.property.name]);
        if (!slices.get(name)?.has(n.object.name)) fail(n, "expected a buffer");
        const s = nativeName(n.object);
        if (n.computed) return s + "[" + ctx.expr(n.property) + "]";
        if (n.property.name === "length") return "double(" + s + ".length)";
        fail(n);
      }
      if (n.type === "CallExpression") {
        const op = text(n.callee);
        if (n.optional) fail(n);
        const callee = ctx.functions.get(op);
        if (callee && n.arguments.length !== callee.params.length) fail(n, "wrong number of arguments");
        const builtin = op.startsWith("Math.") ? op.slice(5) : "";
        if (unary.includes(builtin) || binary.includes(builtin)) {
          if (n.arguments.length !== (binary.includes(builtin) ? 2 : 1)) fail(n, "wrong number of arguments");
          return builtin + "(" + n.arguments.map(a => ctx.expr(a)) + ")";
        }
        const intrinsic = intrinsics.get(op);
        if (intrinsic) {
          if (n.arguments.length !== (op==="Math.min" || op==="Math.max" ? 2 : 1)) fail(n);
          return intrinsic + "(" + n.arguments.map(a => ctx.expr(a)) + ")";
        }
      }
      if (n.type === "UnaryExpression") {
        const value = ctx.expr(n.argument);
        if (n.operator === "!") return "!gunjump_truth(" + value + ")";
        if (n.operator === "-" || n.operator === "+") return "(" + n.operator + "double(" + value + "))";
        fail(n);
      }
      if (n.type === "LogicalExpression") {
        if (n.operator !== "&&" && n.operator !== "||") fail(n);
        const first = ctx.expr(n.left), other = ctx.expr(n.right);
        const result = n.operator === "&&" ? other + ":v" : "v:" + other;
        return "([&](){double v=" + first + ";return gunjump_truth(v)?" + result + ";}())";
      }
      if (n.type === "ConditionalExpression")
        return "(gunjump_truth(" + ctx.expr(n.test) + ")?double(" + ctx.expr(n.consequent) + "):double(" + ctx.expr(n.alternate) + "))";
      if (n.type === "BinaryExpression") {
        const a = ctx.expr(n.left), b = ctx.expr(n.right);
        if (n.operator === "===" || n.operator === "!==") {
          const bool = x => x.type === "CallExpression" && text(x.callee) === "Boolean" ||
            x.type === "Literal" && typeof x.value === "boolean" ||
            x.type === "UnaryExpression" && x.operator === "!" ||
            x.type === "BinaryExpression" && ["===","!==","<","<=",">",">="].includes(x.operator);
          if (bool(n.left) !== bool(n.right)) fail(n, "ambiguous mixed numeric comparison");
        }
        if (n.operator === "**") return "pow(" + a + "," + b + ")";
        if (n.operator === "%") return "fmod(" + a + "," + b + ")";
        if (!["===","!==","<",">","<=",">=","+","-","*","/"].includes(n.operator)) fail(n);
        return "(double(" + a + ")" + n.operator.replace("===","==").replace("!==","!=") + "double(" + b + "))";
      }
    },
    statement(n, ctx) {
      const { statement, fail } = ctx;
      if (n.type === "ExpressionStatement") writes.add(n.expression);
      if (n.type === "ForStatement") {
        if (n.init) writes.add(n.init);
        if (n.update) writes.add(n.update);
      }
      if (n.type === "ReturnStatement" && !n.argument) fail(n);
      if (n.type === "IfStatement")
        return "if(gunjump_truth(" + ctx.expr(n.test) + ")){" + statement(n.consequent) + "}" + (n.alternate ? "else{" + statement(n.alternate) + "}" : "");
      if (n.type === "ForOfStatement") fail(n);
    },
  }, file);
  return {
    exports: external,
    cpp: ['#include "runtime.hpp"', prelude, ...result.declarations, ...result.headers, ...result.definitions, ...wrappers, ""].join("\n"),
  };
}
