import { parse } from "acorn";

const math = new Map([
  ["Math.abs", "__builtin_fabs"], ["Math.floor", "__builtin_floor"], ["Math.ceil", "__builtin_ceil"],
  ["Math.trunc", "__builtin_trunc"], ["Math.sqrt", "__builtin_sqrt"], ["Math.sign", "signum"],
  ["Math.max", "upper"], ["Math.min", "lower"], ["Math.atan2", "atan2"], ["Math.round", "gunjump_round"],
  ["Boolean", "bool"], ["Number", "double"],
]);
const binary = new Set(["===", "!==", "=", "+=", "-=", "*=", "/=", "+", "-", "*", "/", "<", ">", "<=", ">=", "&&", "||"]);
const aliases = new Map([["===", "=="], ["!==", "!="]]);

// Adapters describe the native ABI. They are trusted compiler inputs, separate from the source being parsed.
export function lower(source, abi, file = "module.js") {
  const ast = parse(source, { ecmaVersion: 2025, sourceType: "module", locations: true });
  const functions = new Map(), constants = new Map(), exports = new Map();
  const used = new Set(abi.roots), data = new Set();
  const text = n => source.slice(n.start, n.end);
  function fail(n, reason = "unsupported " + n.type) {
    throw new SyntaxError(file + ":" + n.loc.start.line + ":" + (n.loc.start.column + 1) +
      " " + reason + " " + text(n).slice(0, 100));
  }
  for (const item of ast.body) {
    const exposed = item.type === "ExportNamedDeclaration";
    const decl = exposed ? item.declaration : item;
    if (exposed) {
      if (item.source) fail(item);
      for (const s of item.specifiers) exports.set(s.exported.name, s.local.name);
      if (!decl) continue;
    }
    if (decl.type === "FunctionDeclaration" && decl.id) {
      functions.set(decl.id.name, decl);
      if (exposed) exports.set(decl.id.name, decl.id.name);
    } else if (decl.type === "VariableDeclaration") {
      for (const d of decl.declarations) {
        if (d.id.type !== "Identifier" || !d.init) fail(d);
        const v = d.init;
        if (v.type === "ArrowFunctionExpression" || v.type === "FunctionExpression") functions.set(d.id.name, v);
        else constants.set(d.id.name, v);
        if (exposed) exports.set(d.id.name, d.id.name);
      }
    } else if (decl.type !== "EmptyStatement" && !abi.external?.(decl)) fail(decl);
  }
  let dependencies;
  const context = { functions, constants, exports, text, fail, expr, statement, used, data, name: null };
  const nameOf = n => abi.symbol ? abi.symbol(n, context) : n.name;
  function expr(n) {
    const custom = abi.expression?.(n, context);
    if (custom !== undefined) return custom;
    const x = expr;
    switch (n.type) {
      case "Identifier":
        if (n.name === "Infinity") return "__builtin_huge_val()";
        if (n.name === "NaN") return '__builtin_nan("")';
        if (constants.has(n.name)) (dependencies ?? data).add(n.name);
        return nameOf(n);
      case "Literal":
        if (typeof n.value === "number" && Number.isFinite(n.value)) {
          const v = String(n.value);
          return /^[0-9]+$/.test(v) ? v + ".0" : v;
        }
        if (typeof n.value === "boolean") return String(n.value);
        return fail(n);
      case "UnaryExpression":
        if (!["-", "!", "+"].includes(n.operator)) fail(n);
        return "(" + n.operator + x(n.argument) + ")";
      case "UpdateExpression":
        return n.prefix ? n.operator + x(n.argument) : x(n.argument) + n.operator;
      case "AssignmentExpression":
      case "LogicalExpression":
      case "BinaryExpression": {
        const op = n.operator, a = x(n.left), b = x(n.right);
        if (op === "%") return "fmod(" + a + "," + b + ")";
        if (op === "/") return "(double(" + a + ") / (" + b + "))";
        if (!binary.has(op)) fail(n);
        return "(" + a + " " + (aliases.get(op) ?? op) + " " + b + ")";
      }
      case "ConditionalExpression": return "(" + x(n.test) + " ? " + x(n.consequent) + " : " + x(n.alternate) + ")";
      case "MemberExpression":
        if (text(n) === "Math.PI") return "pi";
        if (n.optional || !abi.members) fail(n);
        return x(n.object) + (n.computed ? "[int(" + x(n.property) + ")]" : "." + n.property.name);
      case "CallExpression": {
        if (n.optional) fail(n);
        const op = text(n.callee);
        let callee;
        if (functions.has(op)) {
          used.add(op);
          callee = nameOf(n.callee);
        } else if (math.has(op)) {
          const count = ["Math.min", "Math.max", "Math.atan2"].includes(op) ? 2 : 1;
          if (n.arguments.length !== count) fail(n, "expected " + count + " arguments for");
          callee = math.get(op);
        } else if (abi.methods?.includes(n.callee.property?.name)) {
          callee = x(n.callee);
        } else return fail(n, "unknown native call");
        return callee + "(" + n.arguments.map(x).join(",") + ")";
      }
      default: return fail(n);
    }
  }
  function variable(d) {
    if (d.id.type !== "Identifier" || !d.init) fail(d);
    const custom = abi.local?.(d, context);
    if (custom !== undefined) return custom;
    const type = d.init.type === "Literal" && typeof d.init.value === "number" ||
      d.init.type === "UnaryExpression" && d.init.operator === "-" ? "double" : "auto";
    return type + " " + nameOf(d.id) + "=" + expr(d.init) + ";";
  }
  function condition(node) {
    return abi.condition ? abi.condition(node, context) : expr(node);
  }
  function statement(n) {
    const custom = abi.statement?.(n, context);
    if (custom !== undefined) return custom;
    const body = ns => ns.map(statement).join("\n");
    switch (n.type) {
      case "BlockStatement": return "{\n" + body(n.body) + "\n}";
      case "VariableDeclaration": return n.declarations.map(variable).join("\n");
      case "IfStatement": return "if(" + condition(n.test) + ")" + statement(n.consequent) + (n.alternate ? " else " + statement(n.alternate) : "");
      case "BreakStatement":
      case "ContinueStatement":
        if (n.label) fail(n);
        return n.type === "BreakStatement" ? "break;" : "continue;";
      case "ThrowStatement":
        if (abi.trap) return "__builtin_trap();";
        return fail(n);
      case "WhileStatement": return "while(" + condition(n.test) + ")" + statement(n.body);
      case "DoWhileStatement": return "do " + statement(n.body) + "while(" + condition(n.test) + ");";
      case "ReturnStatement": return n.argument ? "return " + expr(n.argument) + ";" : "return;";
      case "ExpressionStatement": return expr(n.expression) + ";";
      case "EmptyStatement": return ";";
      case "ForStatement": {
        let init = "";
        if (n.init?.type === "VariableDeclaration") {
          const type = abi.counter ?? "double";
          init = type + " " + n.init.declarations.map(d => {
            if (!d.init || d.id.type !== "Identifier") fail(d);
            return nameOf(d.id) + "=" + type + "(" + expr(d.init) + ")";
          });
        } else if (n.init) init = expr(n.init);
        return "for(" + init + ";" + (n.test ? condition(n.test) : "") + ";" +
          (n.update ? expr(n.update) : "") + ")" + statement(n.body);
      }
      case "ForOfStatement": {
        const id = n.left.declarations?.[0]?.id;
        if (!id || id.type !== "Identifier" || n.await) fail(n);
        return "for(auto&& " + nameOf(id) + ":" + expr(n.right) + ")" + statement(n.body);
      }
      case "SwitchStatement":
        if (!abi.integerSwitch) fail(n);
        return "switch(int(" + expr(n.discriminant) + ")){" +
          n.cases.map(c => (c.test ? "case " + expr(c.test) : "default") + ":\n" + body(c.consequent)).join("\n") + "}";
      default: return fail(n);
    }
  }
  const prologue = abi.prepare?.(context);
  const headers = [], definitions = [];
  // The set grows during traversal. Emit declarations first so mutually recursive exports are legal.
  for (const name of used) {
    context.name = name;
    const f = functions.get(name);
    if (!f) throw new Error(file + ": missing function " + name);
    if (f.async || f.generator) fail(f);
    const { result, args, defaults = true } = abi.signature(name, f, context);
    if (args.length !== f.params.length) fail(f, "signature mismatch");
    const sig = initial => "static " + result + " " + nameOf({ name }) + "(" + f.params.map((p, i) => {
      const id = p.left ?? p;
      if (id.type !== "Identifier") fail(id);
      return args[i] + " " + nameOf(id) + (initial && defaults && p.right ? "=" + expr(p.right) : "");
    }).join(",") + ")";
    headers.push(sig(true) + ";");
    const body = f.expression ? "{return " + expr(f.body) + ";}" : statement(f.body);
    definitions.push(sig(false) + (abi.optimize ? abi.optimize(f, body, context) : body));
  }
  context.name = null;
  const declarations = [], seen = new Set(), visiting = new Set();
  function constant(name) {
    if (seen.has(name)) return;
    if (visiting.has(name)) fail(constants.get(name), "cyclic constant");
    visiting.add(name);
    dependencies = new Set();
    const value = expr(constants.get(name));
    const deps = dependencies;
    dependencies = undefined;
    for (const dep of deps) {
      data.add(dep);
      constant(dep);
    }
    visiting.delete(name);
    seen.add(name);
    declarations.push("constexpr double " + nameOf({ name }) + "=" + value + ";");
  }
  for (const name of data) constant(name);
  return { prologue, headers, definitions, declarations, functions: [...used], constants: [...data], exports };
}
