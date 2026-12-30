#![allow(clippy::single_match)]
#![warn(unused_must_use)]
use bun_collections::VecExt;
use bun_core;

use crate::lexer as js_lexer;
use crate::p::P;
use bun_ast as js_ast;

use js_ast::op::Level;
use js_ast::{B, E, Expr, ExprData, ExprNodeList, G, LocRef, OpCode, S, Stmt, scope, symbol};
use js_lexer::T;

use crate::parser::fs;
use crate::parser::{
    AwaitOrYield, DeferredTsDecorators, Export, LexicalDecl, ParseStatementOptions, ParsedPath,
    Ref, StatementScope, StmtList,
};
use crate::typescript;
use bun_ast::{ImportPhase, ImportRecordFlags, ImportRecordTag};
use js_ast::expr::EFlags;

type Result<T> = crate::CrateResult<T>;

// The 25+ per-token `t_*` helpers are private; only `parse_stmt` is surfaced.

/// The basename of `path` as an identifier, for the namespace of an `export * from`.
fn export_star_name<'a>(arena: &'a bun_alloc::Arena, path: &[u8]) -> &'a [u8] {
    use std::io::Write as _;
    let base = fs::PathName::init(path).non_unique_name_string_base();
    let mut buf: Vec<u8> = Vec::new();
    write!(&mut buf, "{}", bun_core::fmt::fmt_identifier(base)).expect("unreachable");
    // Strict code cannot declare these. esbuild has this suffix on every such name.
    if crate::parser::is_eval_or_arguments(&buf) {
        buf.extend_from_slice(b"_star");
    }
    arena.alloc_slice_copy(&buf)
}

impl<'a, const TYPESCRIPT: bool> P<'a, '_, TYPESCRIPT> {
    // Note on `#[inline]` / `#[inline(never)]` / `#[cold]` annotations across the `t_*` arms:
    // `parse_stmt` is invoked once per leading statement token; profiling showed its
    // stack-adjust prologue/epilogue dominating because LLVM was hoisting the larger
    // (and rarely-taken) `t_*` bodies inline, ballooning `parse_stmt`'s frame. Keep the
    // rare / heavy arms out-of-line so `parse_stmt` stays a thin dispatcher, and fold the
    // trivial forwarders in so the `parse_stmts_up_to → parse_stmt → t_* → parse_*` chain
    // loses a hop on the hot statements (`;`, `function`, `var`, `const`, `return`, …).
    //
    // `P` is monomorphized over `TYPESCRIPT` (JSX is a runtime field, not a
    // type parameter — see `parser.rs`), so every `#[inline(never)]`
    // `t_*` becomes 2 sibling symbols that the linker would otherwise interleave with the
    // hot ones. Anything that can't fire on a plain `bun run` of a `.js`/`.ts` script — the
    // TS-only keyword forms (`enum`, `@decorator`, `type`/`namespace`/`module`/`declare`),
    // `with` (illegal in strict/module code), `do … while`, `debugger`, and `label:` — is
    // additionally `#[cold]` so LLVM parks all of those instantiations together in
    // `.text.unlikely`, leaving the bytes that actually execute on startup dense instead of
    // spread across sibling monomorphizations that fault-around drags in.

    #[inline]
    fn t_semicolon(p: &mut Self) -> Result<Stmt> {
        p.lexer.next()?;
        Ok(Stmt::empty())
    }

    #[inline]
    fn t_function(
        p: &mut Self,
        opts: &mut ParseStatementOptions<'a>,
        loc: bun_ast::Loc,
    ) -> Result<Stmt> {
        p.lexer.next()?;
        p.parse_fn_stmt(loc, opts, None)
    }

    #[cold]
    #[inline(never)]
    fn t_enum(
        p: &mut Self,
        opts: &mut ParseStatementOptions<'a>,
        loc: bun_ast::Loc,
    ) -> Result<Stmt> {
        if !Self::IS_TYPESCRIPT_ENABLED {
            p.lexer.unexpected()?;
            return Err(crate::Error::SyntaxError);
        }
        p.parse_typescript_enum_stmt(loc, opts)
    }

    #[cold]
    #[inline(never)]
    fn t_at(p: &mut Self, opts: &mut ParseStatementOptions<'a>) -> Result<Stmt> {
        // Parse decorators before class statements, which are potentially exported
        if Self::IS_TYPESCRIPT_ENABLED || p.options.features.standard_decorators {
            let scope_index = p.current_scope.children.len();
            let ts_decorators = p.parse_type_script_decorators()?;

            // If this turns out to be a "declare class" statement, we need to undo the
            // scopes that were potentially pushed while parsing the decorator arguments.
            // That can look like any one of the following:
            //
            //   "@decorator declare class Foo {}"
            //   "@decorator declare abstract class Foo {}"
            //   "@decorator export declare class Foo {}"
            //   "@decorator export declare abstract class Foo {}"
            opts.ts_decorators = Some(DeferredTsDecorators {
                values: ts_decorators,
                scope_index,
            });

            // "@decorator class Foo {}"
            // "@decorator abstract class Foo {}"
            // "@decorator declare class Foo {}"
            // "@decorator declare abstract class Foo {}"
            // "@decorator export class Foo {}"
            // "@decorator export abstract class Foo {}"
            // "@decorator export declare class Foo {}"
            // "@decorator export declare abstract class Foo {}"
            // "@decorator export default class Foo {}"
            // "@decorator export default abstract class Foo {}"
            // (but reject "export @decorator export class Foo {}")
            if p.lexer.token != T::TClass
                && !(p.lexer.token == T::TExport && !opts.is_export())
                && !(Self::IS_TYPESCRIPT_ENABLED && p.lexer.is_contextual_keyword(b"abstract"))
                && !(Self::IS_TYPESCRIPT_ENABLED && p.lexer.is_contextual_keyword(b"declare"))
            {
                p.lexer.expected(T::TClass)?;
            }

            return p.parse_stmt(opts);
        }
        // notimpl();

        p.lexer.unexpected()?;
        Err(crate::Error::SyntaxError)
    }

    #[inline(never)]
    fn t_class(
        p: &mut Self,
        opts: &mut ParseStatementOptions<'a>,
        loc: bun_ast::Loc,
    ) -> Result<Stmt> {
        if opts.lexical_decl != LexicalDecl::AllowAll {
            p.forbid_lexical_decl(loc);
        }

        p.parse_class_stmt(loc, opts)
    }

    #[inline]
    fn t_var(
        p: &mut Self,
        opts: &mut ParseStatementOptions<'a>,
        loc: bun_ast::Loc,
    ) -> Result<Stmt> {
        p.lexer.next()?;
        let decls = p.parse_and_declare_decls(js_ast::symbol::Kind::Hoisted, opts)?;
        p.lexer.expect_or_insert_semicolon()?;
        Ok(p.s(
            S::Local {
                kind: js_ast::s::Kind::KVar,
                decls,
                is_export: opts.is_export(),
                ..Default::default()
            },
            loc,
        ))
    }

    #[inline]
    fn t_const(
        p: &mut Self,
        opts: &mut ParseStatementOptions<'a>,
        loc: bun_ast::Loc,
    ) -> Result<Stmt> {
        if opts.lexical_decl != LexicalDecl::AllowAll {
            p.forbid_lexical_decl(loc);
        }
        // p.markSyntaxFeature(compat.Const, p.lexer.Range())

        p.lexer.next()?;

        if Self::IS_TYPESCRIPT_ENABLED && p.lexer.token == T::TEnum {
            return p.parse_typescript_enum_stmt(loc, opts);
        }

        let decls = p.parse_and_declare_decls(js_ast::symbol::Kind::Constant, opts)?;
        p.lexer.expect_or_insert_semicolon()?;

        if !opts.is_typescript_declare {
            p.require_initializers(js_ast::s::Kind::KConst, decls.slice());
        }

        // Parabun: register `const NAME = pure (x) => expr` arrows as
        // pipeline-fusable, mirroring the `pure function NAME(x){return expr}`
        // path. let/var are excluded — inlining is only sound when the binding
        // can't be reassigned. Zig: parse_stmt.zig:575-597.
        for decl in decls.slice() {
            let js_ast::b::B::BIdentifier(bind) = &decl.binding.data else {
                continue;
            };
            let Some(value) = decl.value else { continue };
            let ExprData::EArrow(arrow) = &value.data else {
                continue;
            };
            if !arrow.flags.contains(bun_ast::flags::Arrow::IsPure) {
                continue;
            }
            if arrow.args.len() != 1 {
                continue;
            }
            let arg = &arrow.args.slice()[0];
            if arg.default.is_some() {
                continue;
            }
            let js_ast::b::B::BIdentifier(param) = &arg.binding.data else {
                continue;
            };
            let body_stmts = arrow.body.stmts.slice();
            if body_stmts.len() != 1 {
                continue;
            }
            let js_ast::StmtData::SReturn(ret) = &body_stmts[0].data else {
                continue;
            };
            let Some(body_expr) = ret.value else { continue };
            let fn_name = p.load_name_from_ref(bind.r#ref);
            let param_name = p.load_name_from_ref(param.r#ref);
            p.pure_inline_fns.push(crate::PureInlineInfo {
                fn_name,
                param_name,
                body_expr,
            });
        }

        Ok(p.s(
            S::Local {
                kind: js_ast::s::Kind::KConst,
                decls,
                is_export: opts.is_export(),
                ..Default::default()
            },
            loc,
        ))
    }

    // Parabun: build `require("@lyku/para-signals").<method>(args…)`.
    fn para_signals_call(
        p: &mut Self,
        method: &'static [u8],
        args: ExprNodeList,
        loc: bun_ast::Loc,
    ) -> Result<Expr> {
        let require_ref = p.store_name_in_ref(b"require");
        let require_ident = p.new_expr(E::Identifier::init(require_ref), loc);
        let pkg = p.new_expr(E::EString::init(b"@lyku/para-signals"), loc);
        let require_call = p.new_expr(
            E::Call {
                target: require_ident,
                args: ExprNodeList::init_one(pkg),
                ..Default::default()
            },
            loc,
        );
        let dot = p.new_expr(
            E::Dot {
                target: require_call,
                name: E::Str::new(method),
                name_loc: loc,
                ..Default::default()
            },
            loc,
        );
        Ok(p.new_expr(
            E::Call {
                target: dot,
                args,
                close_paren_loc: p.lexer.loc(),
                ..Default::default()
            },
            loc,
        ))
    }

    // Zero-arg expr-body thunk `() => body`. The FunctionArgs@arrow_loc /
    // FunctionBody@body_loc scopes must already be pushed (and popped) by the
    // caller *around* the body parse so they precede any scope the body pushes.
    fn zero_arg_thunk_expr(
        p: &mut Self,
        arrow_loc: bun_ast::Loc,
        body_loc: bun_ast::Loc,
        body: Expr,
        is_async: bool,
    ) -> Expr {
        let ret = p.s(S::Return { value: Some(body) }, body_loc);
        let stmts: &'a mut [Stmt] = p.arena.alloc_slice_copy(&[ret]);
        let no_args: &'a mut [G::Arg] = p.arena.alloc_slice_fill_with(0, |_| G::Arg::default());
        p.new_expr(
            E::Arrow {
                args: bun_ast::StoreSlice::new_mut(no_args),
                prefer_expr: true,
                is_async,
                body: G::FnBody {
                    loc: body_loc,
                    stmts: bun_ast::StoreSlice::new_mut(stmts),
                },
                ..Default::default()
            },
            arrow_loc,
        )
    }

    // Zero-arg block-body thunk `() => { stmts }`.
    fn zero_arg_thunk_block(
        p: &mut Self,
        arrow_loc: bun_ast::Loc,
        body_loc: bun_ast::Loc,
        stmts: bun_ast::StoreSlice<Stmt>,
    ) -> Expr {
        let no_args: &'a mut [G::Arg] = p.arena.alloc_slice_fill_with(0, |_| G::Arg::default());
        p.new_expr(
            E::Arrow {
                args: bun_ast::StoreSlice::new_mut(no_args),
                prefer_expr: false,
                body: G::FnBody {
                    loc: body_loc,
                    stmts,
                },
                ..Default::default()
            },
            arrow_loc,
        )
    }

    // Does `e` read a name currently registered as a signal? Drives the
    // `signal NAME = RHS` → `derived(() => RHS)` promotion.
    fn expr_uses_signal(p: &Self, e: &Expr) -> bool {
        match &e.data {
            ExprData::EIdentifier(id) => {
                p.signal_bound_names.contains(p.load_name_from_ref(id.ref_))
            }
            ExprData::EBinary(b) => {
                Self::expr_uses_signal(p, &b.left) || Self::expr_uses_signal(p, &b.right)
            }
            ExprData::EUnary(u) => Self::expr_uses_signal(p, &u.value),
            ExprData::EDot(d) => Self::expr_uses_signal(p, &d.target),
            ExprData::EIndex(ix) => {
                Self::expr_uses_signal(p, &ix.target) || Self::expr_uses_signal(p, &ix.index)
            }
            ExprData::ECall(c) => {
                Self::expr_uses_signal(p, &c.target)
                    || c.args.iter().any(|a| Self::expr_uses_signal(p, a))
            }
            ExprData::EIf(f) => {
                Self::expr_uses_signal(p, &f.test)
                    || Self::expr_uses_signal(p, &f.yes)
                    || Self::expr_uses_signal(p, &f.no)
            }
            ExprData::ETemplate(t) => t
                .parts
                .slice()
                .iter()
                .any(|part| Self::expr_uses_signal(p, &part.value)),
            ExprData::EArray(a) => a.items.iter().any(|it| Self::expr_uses_signal(p, it)),
            ExprData::ENew(n) => {
                Self::expr_uses_signal(p, &n.target)
                    || n.args.iter().any(|a| Self::expr_uses_signal(p, a))
            }
            ExprData::ESpread(s) => Self::expr_uses_signal(p, &s.value),
            ExprData::EAwait(a) => Self::expr_uses_signal(p, &a.value),
            _ => false,
        }
    }

    // Parabun: `signal NAME = RHS [, …]` → `const NAME = require(
    // "@lyku/para-signals").signal(RHS)`, recording each binding so the visit
    // pass rewrites reads (`x` → `x.get()`) and assignments (`x = v` →
    // `x.set(v)`). An initializer that reads another signal is promoted to
    // `derived(() => RHS)` (auto-derive). The `derived`/`effect`/`when`
    // keywords share these builders.
    /// `// @parabun-strict-signals` pragma — scanned once per source, cached.
    fn strict_signals(p: &mut Self) -> bool {
        if let Some(v) = p.strict_signals_pragma {
            return v;
        }
        const NEEDLE: &[u8] = b"@parabun-strict-signals";
        let found = p.source.contents.windows(NEEDLE.len()).any(|w| w == NEEDLE);
        p.strict_signals_pragma = Some(found);
        found
    }

    fn t_signal(
        p: &mut Self,
        opts: &mut ParseStatementOptions<'a>,
        loc: bun_ast::Loc,
    ) -> Result<Stmt> {
        let mut decls = p.parse_and_declare_decls(js_ast::symbol::Kind::Constant, opts)?;

        // `signal X = EXPR every MS` → `signalEvery(() => EXPR, MS)`. Applies to
        // the final declarator; `every` is only valid for a single decl.
        let every_ms: Option<Expr> = if p.lexer.is_contextual_keyword(b"every") {
            p.lexer.next()?;
            Some(p.parse_expr(Level::Comma)?)
        } else {
            None
        };

        let strict = Self::strict_signals(p);
        let last = decls.len().saturating_sub(1);
        for (i, decl) in decls.slice_mut().iter_mut().enumerate() {
            if let Some(value) = decl.value {
                let vloc = value.loc;
                // `every` wraps the RHS in an interval-driven cell.
                if i == last {
                    if let Some(ms) = every_ms {
                        let body_loc = bun_ast::Loc {
                            start: vloc.start + 1,
                        };
                        p.push_scope_for_parse_pass(scope::Kind::FunctionArgs, vloc);
                        p.push_scope_for_parse_pass(scope::Kind::FunctionBody, body_loc);
                        let thunk = Self::zero_arg_thunk_expr(p, vloc, body_loc, value, false);
                        p.pop_scope();
                        p.pop_scope();
                        decl.value = Some(Self::para_signals_call(
                            p,
                            b"signalEvery",
                            ExprNodeList::from_slice(&[thunk, ms]),
                            vloc,
                        )?);
                        if let js_ast::b::B::BIdentifier(ident) = decl.binding.data {
                            p.signal_bound_refs.insert(ident.r#ref, ());
                            p.signal_bound_names
                                .insert(p.load_name_from_ref(ident.r#ref));
                        }
                        continue;
                    }
                }
                let derived = !strict && Self::expr_uses_signal(p, &value);
                decl.value = Some(if derived {
                    // Post-hoc wrap: the RHS was already parsed (no wrapper
                    // scopes), so this is only sound when the RHS introduced no
                    // nested scope of its own — true for the signal-reading
                    // expressions auto-derive targets (a + b, `…${x}…`, etc.).
                    let body_loc = bun_ast::Loc {
                        start: vloc.start + 1,
                    };
                    p.push_scope_for_parse_pass(scope::Kind::FunctionArgs, vloc);
                    p.push_scope_for_parse_pass(scope::Kind::FunctionBody, body_loc);
                    let thunk = Self::zero_arg_thunk_expr(p, vloc, body_loc, value, false);
                    p.pop_scope();
                    p.pop_scope();
                    Self::para_signals_call(p, b"derived", ExprNodeList::init_one(thunk), vloc)?
                } else {
                    Self::para_signals_call(p, b"signal", ExprNodeList::init_one(value), vloc)?
                });
            }
            if let js_ast::b::B::BIdentifier(ident) = decl.binding.data {
                p.signal_bound_refs.insert(ident.r#ref, ());
                p.signal_bound_names
                    .insert(p.load_name_from_ref(ident.r#ref));
            }
        }
        p.lexer.expect_or_insert_semicolon()?;
        Ok(p.s(
            S::Local {
                kind: js_ast::s::Kind::KConst,
                decls,
                ..Default::default()
            },
            loc,
        ))
    }

    // Parabun: `derived NAME = RHS [, …]` → `const NAME = require(
    // "@lyku/para-signals").derived(() => RHS)`. The thunk scopes bracket the
    // RHS parse so an arrow RHS (`derived f = () => 7`) nests correctly.
    fn t_derived(
        p: &mut Self,
        _opts: &mut ParseStatementOptions<'a>,
        loc: bun_ast::Loc,
    ) -> Result<Stmt> {
        let mut decls: smallvec::SmallVec<[G::Decl; 4]> = smallvec::SmallVec::new();
        loop {
            if p.lexer.token != T::TIdentifier {
                p.lexer.expect(T::TIdentifier)?;
            }
            let name_loc = p.lexer.loc();
            let name = p.lexer.identifier;
            let binding_ref = p.declare_symbol(symbol::Kind::Constant, name_loc, name);
            p.lexer.next()?;
            // `derived NAME: Type = …` — skip the TS annotation.
            if Self::IS_TYPESCRIPT_ENABLED && p.lexer.token == T::TColon {
                p.lexer.expect(T::TColon)?;
                p.skip_type_script_type(Level::Lowest)?;
            }
            p.lexer.expect(T::TEquals)?;
            let body_loc = bun_ast::Loc {
                start: name_loc.start + 1,
            };
            p.push_scope_for_parse_pass(scope::Kind::FunctionArgs, name_loc);
            p.push_scope_for_parse_pass(scope::Kind::FunctionBody, body_loc);
            let rhs = p.parse_expr(Level::Comma)?;
            p.pop_scope();
            p.pop_scope();
            let thunk = Self::zero_arg_thunk_expr(p, name_loc, body_loc, rhs, false);
            let value =
                Self::para_signals_call(p, b"derived", ExprNodeList::init_one(thunk), name_loc)?;
            p.signal_bound_refs.insert(binding_ref, ());
            p.signal_bound_names.insert(name);
            let binding = p.b(B::Identifier { r#ref: binding_ref }, name_loc);
            decls.push(G::Decl {
                binding,
                value: Some(value),
            });
            if p.lexer.token != T::TComma {
                break;
            }
            p.lexer.next()?;
        }
        p.lexer.expect_or_insert_semicolon()?;
        Ok(p.s(
            S::Local {
                kind: js_ast::s::Kind::KConst,
                decls: G::DeclList::from_arena_slice(&decls),
                ..Default::default()
            },
            loc,
        ))
    }

    // Parse a `{ … }` block as a bare statement list (no extra Block scope) for
    // a reactive thunk body. The FunctionBody scope is already on the stack.
    fn parse_thunk_block_stmts(p: &mut Self) -> Result<bun_ast::StoreSlice<Stmt>> {
        p.lexer.expect(T::TOpenBrace)?;
        let mut stmts = StmtList::new_in(p.arena);
        while p.lexer.token != T::TCloseBrace {
            let mut so = ParseStatementOptions {
                lexical_decl: LexicalDecl::AllowAll,
                ..Default::default()
            };
            stmts.push(p.parse_stmt(&mut so)?);
        }
        p.lexer.expect(T::TCloseBrace)?;
        Ok(bun_ast::StoreSlice::from_bump(stmts))
    }

    // Parabun: `effect { … }` / `effect EXPR;` → `require(
    // "@lyku/para-signals").effect(() => …)`. Signal reads inside become
    // `.get()` / `.set()` via the visit pass.
    fn t_effect(
        p: &mut Self,
        _opts: &mut ParseStatementOptions<'a>,
        loc: bun_ast::Loc,
    ) -> Result<Stmt> {
        let body_loc = bun_ast::Loc {
            start: loc.start + 1,
        };
        p.push_scope_for_parse_pass(scope::Kind::FunctionArgs, loc);
        p.push_scope_for_parse_pass(scope::Kind::FunctionBody, body_loc);
        let thunk = if p.lexer.token == T::TOpenBrace {
            let stmts = Self::parse_thunk_block_stmts(p)?;
            Self::zero_arg_thunk_block(p, loc, body_loc, stmts)
        } else {
            let e = p.parse_expr(Level::Lowest)?;
            Self::zero_arg_thunk_expr(p, loc, body_loc, e, false)
        };
        p.pop_scope();
        p.pop_scope();
        let call = Self::para_signals_call(p, b"effect", ExprNodeList::init_one(thunk), loc)?;
        p.lexer.expect_or_insert_semicolon()?;
        Ok(p.s(
            S::SExpr {
                value: call,
                ..Default::default()
            },
            loc,
        ))
    }

    // Parabun: `when COND { … }` / `when not COND { … }` → `require(
    // "@lyku/para-signals").when(() => COND, () => { … })`.
    fn t_when(
        p: &mut Self,
        _opts: &mut ParseStatementOptions<'a>,
        loc: bun_ast::Loc,
    ) -> Result<Stmt> {
        let negate = p.lexer.token == T::TIdentifier && p.lexer.raw() == b"not";
        if negate {
            p.lexer.next()?;
        }
        // Condition thunk: () => COND. Keep the raw (pre-negation) predicate so
        // a paired `when stop { … }` arm can clone + flip it.
        let cond_body_loc = bun_ast::Loc {
            start: loc.start + 1,
        };
        p.push_scope_for_parse_pass(scope::Kind::FunctionArgs, loc);
        p.push_scope_for_parse_pass(scope::Kind::FunctionBody, cond_body_loc);
        let raw_cond = p.parse_expr(Level::Lowest)?;
        p.pop_scope();
        p.pop_scope();
        let cond = if negate {
            p.new_expr(
                E::Unary {
                    op: OpCode::UnNot,
                    value: raw_cond,
                    flags: bun_ast::e::UnaryFlags::default(),
                },
                raw_cond.loc,
            )
        } else {
            raw_cond
        };
        let cond_thunk = Self::zero_arg_thunk_expr(p, loc, cond_body_loc, cond, false);

        // Body thunk: () => { … }.
        let brace_loc = p.lexer.loc();
        let body_fnbody_loc = bun_ast::Loc {
            start: brace_loc.start + 1,
        };
        p.push_scope_for_parse_pass(scope::Kind::FunctionArgs, brace_loc);
        p.push_scope_for_parse_pass(scope::Kind::FunctionBody, body_fnbody_loc);
        let stmts = Self::parse_thunk_block_stmts(p)?;
        p.pop_scope();
        p.pop_scope();
        let body_thunk = Self::zero_arg_thunk_block(p, brace_loc, body_fnbody_loc, stmts);

        let first_call = Self::para_signals_call(
            p,
            b"when",
            ExprNodeList::from_slice(&[cond_thunk, body_thunk]),
            loc,
        )?;

        // Parabun: paired-edge form — `when X { … } when stop { … }`. The
        // bare `when stop { … }` arm shares the inverse of X. Adjacency only:
        // any intervening statement breaks the pairing.
        if p.lexer.token == T::TIdentifier && p.lexer.raw() == b"when" {
            let saved = p.lexer.snapshot();
            let second_loc = p.lexer.loc();
            p.lexer.next()?;
            if p.lexer.token == T::TIdentifier && p.lexer.raw() == b"stop" {
                p.lexer.next()?;
                if p.lexer.token == T::TOpenBrace {
                    // Second predicate = inverse of this arm's effective one:
                    //   first `when X`      → second `!X`
                    //   first `when not X`  → second `X`
                    let cloned_raw = raw_cond.deep_clone(p.arena).expect("oom");
                    let second_pred = if !negate {
                        p.new_expr(
                            E::Unary {
                                op: OpCode::UnNot,
                                value: cloned_raw,
                                flags: bun_ast::e::UnaryFlags::default(),
                            },
                            second_loc,
                        )
                    } else {
                        cloned_raw
                    };
                    let second_cond_body_loc = bun_ast::Loc {
                        start: second_loc.start + 1,
                    };
                    p.push_scope_for_parse_pass(scope::Kind::FunctionArgs, second_loc);
                    p.push_scope_for_parse_pass(scope::Kind::FunctionBody, second_cond_body_loc);
                    p.pop_scope();
                    p.pop_scope();
                    let second_cond_thunk = Self::zero_arg_thunk_expr(
                        p,
                        second_loc,
                        second_cond_body_loc,
                        second_pred,
                        false,
                    );

                    let second_brace_loc = p.lexer.loc();
                    let second_body_fnbody_loc = bun_ast::Loc {
                        start: second_brace_loc.start + 1,
                    };
                    p.push_scope_for_parse_pass(scope::Kind::FunctionArgs, second_brace_loc);
                    p.push_scope_for_parse_pass(scope::Kind::FunctionBody, second_body_fnbody_loc);
                    let second_stmts = Self::parse_thunk_block_stmts(p)?;
                    p.pop_scope();
                    p.pop_scope();
                    let second_body_thunk = Self::zero_arg_thunk_block(
                        p,
                        second_brace_loc,
                        second_body_fnbody_loc,
                        second_stmts,
                    );

                    let second_call = Self::para_signals_call(
                        p,
                        b"when",
                        ExprNodeList::from_slice(&[second_cond_thunk, second_body_thunk]),
                        second_loc,
                    )?;
                    // `first, second` — the printer splits a statement-level
                    // comma back into two expression statements.
                    let combined = p.new_expr(
                        E::Binary {
                            op: OpCode::BinComma,
                            left: first_call,
                            right: second_call,
                        },
                        loc,
                    );
                    p.lexer.expect_or_insert_semicolon()?;
                    return Ok(p.s(
                        S::SExpr {
                            value: combined,
                            ..Default::default()
                        },
                        loc,
                    ));
                }
            }
            p.lexer.restore(&saved);
        }

        p.lexer.expect_or_insert_semicolon()?;
        Ok(p.s(
            S::SExpr {
                value: first_call,
                ..Default::default()
            },
            loc,
        ))
    }

    // Parabun: `arena { … }` → `require("@lyku/para-arena").scope(() => { … })`.
    fn t_arena(
        p: &mut Self,
        _opts: &mut ParseStatementOptions<'a>,
        loc: bun_ast::Loc,
    ) -> Result<Stmt> {
        let body_loc = bun_ast::Loc {
            start: loc.start + 1,
        };
        p.push_scope_for_parse_pass(scope::Kind::FunctionArgs, loc);
        p.push_scope_for_parse_pass(scope::Kind::FunctionBody, body_loc);
        let stmts = Self::parse_thunk_block_stmts(p)?;
        p.pop_scope();
        p.pop_scope();
        let thunk = Self::zero_arg_thunk_block(p, loc, body_loc, stmts);

        let require_ref = p.store_name_in_ref(b"require");
        let require_ident = p.new_expr(E::Identifier::init(require_ref), loc);
        let pkg = p.new_expr(E::EString::init(b"@lyku/para-arena"), loc);
        let require_call = p.new_expr(
            E::Call {
                target: require_ident,
                args: ExprNodeList::init_one(pkg),
                ..Default::default()
            },
            loc,
        );
        let scope_dot = p.new_expr(
            E::Dot {
                target: require_call,
                name: E::Str::new(b"scope"),
                name_loc: loc,
                ..Default::default()
            },
            loc,
        );
        let call = p.new_expr(
            E::Call {
                target: scope_dot,
                args: ExprNodeList::init_one(thunk),
                close_paren_loc: p.lexer.loc(),
                ..Default::default()
            },
            loc,
        );
        p.lexer.expect_or_insert_semicolon()?;
        Ok(p.s(
            S::SExpr {
                value: call,
                ..Default::default()
            },
            loc,
        ))
    }

    // Parabun: `defer EXPR;` → `using <g> = __parabunDefer0(() => EXPR);` and
    // `defer await EXPR;` → `await using <g> = __parabunAsyncDefer0(async () =>
    // EXPR);`. The disposer fires at scope exit via the ES `using` protocol.
    // The binding name `__paraDefer<n>` matches the parity gensym pattern so it
    // renames structurally; the helper call names are bare globals.
    fn t_defer(
        p: &mut Self,
        _opts: &mut ParseStatementOptions<'a>,
        loc: bun_ast::Loc,
    ) -> Result<Stmt> {
        let is_async = p.lexer.is_contextual_keyword(b"await");
        if is_async {
            // `defer await` is only valid inside an async function.
            if p.fn_or_arrow_data_parse.allow_await != AwaitOrYield::AllowExpr {
                p.log().add_error(
                    Some(p.source),
                    loc,
                    b"`defer await` is only allowed inside an async function" as &[u8],
                );
                return Err(crate::Error::SyntaxError);
            }
            p.lexer.next()?;
        }
        let gensym: &'a [u8] =
            bun_alloc::arena_format!(in p.arena, "__parabun_defer_{}$", loc.start)
                .into_bump_str()
                .as_bytes();
        let binding_ref = p.declare_symbol(symbol::Kind::Constant, loc, gensym);

        let body_loc = bun_ast::Loc {
            start: loc.start + 1,
        };
        p.push_scope_for_parse_pass(scope::Kind::FunctionArgs, loc);
        p.push_scope_for_parse_pass(scope::Kind::FunctionBody, body_loc);
        let expr = p.parse_expr(Level::Lowest)?;
        p.pop_scope();
        p.pop_scope();
        let thunk = Self::zero_arg_thunk_expr(p, loc, body_loc, expr, is_async);

        // The disposer helper is imported from bun:wrap (matches the mirror and
        // resolves at runtime) rather than referenced as a bare global.
        let helper_name: &[u8] = if is_async {
            b"__parabunAsyncDefer0"
        } else {
            b"__parabunDefer0"
        };
        let call = p.call_runtime(loc, helper_name, ExprNodeList::init_one(thunk));

        let binding = p.b(B::Identifier { r#ref: binding_ref }, loc);
        let decl = G::Decl {
            binding,
            value: Some(call),
        };
        let kind = if is_async {
            js_ast::s::Kind::KAwaitUsing
        } else {
            js_ast::s::Kind::KUsing
        };
        p.lexer.expect_or_insert_semicolon()?;
        Ok(p.s(
            S::Local {
                kind,
                decls: G::DeclList::from_arena_slice(&[decl]),
                ..Default::default()
            },
            loc,
        ))
    }

    #[inline(never)]
    fn t_if(p: &mut Self, _: &mut ParseStatementOptions, loc: bun_ast::Loc) -> Result<Stmt> {
        let mut current_loc = loc;
        let mut root_if: Option<Stmt> = None;
        // `StoreRef` (arena back-pointer with safe `Deref`/`DerefMut`)
        // into the previous iteration's `S::If` allocation — borrowck cannot
        // express the cross-iteration back-reference, but the arena keeps every
        // node alive for `'a`.
        let mut current_if: Option<js_ast::StoreRef<S::If>> = None;

        loop {
            p.lexer.next()?;
            p.lexer.expect(T::TOpenParen)?;
            let test = p.parse_expr(Level::Lowest)?;
            p.lexer.expect(T::TCloseParen)?;
            let mut stmt_opts = ParseStatementOptions {
                lexical_decl: LexicalDecl::AllowFnInsideIf,
                ..Default::default()
            };
            let yes = p.parse_stmt(&mut stmt_opts)?;

            // Create the if node
            let if_stmt = p.s(
                S::If {
                    test,
                    yes,
                    no: None,
                    else_loc: bun_ast::Loc::EMPTY,
                },
                current_loc,
            );

            // First if statement becomes root
            let root = root_if.get_or_insert(if_stmt);

            // Link to previous if statement's else branch
            if let Some(mut prev_if) = current_if {
                // `StoreRef` `DerefMut` — arena-allocated S::If from prior iteration.
                prev_if.no = Some(if_stmt);
            }

            // Set current if for next iteration. The S::If was just allocated via Stmt::alloc;
            // recover its arena handle through the StmtData payload.
            current_if = match if_stmt.data {
                js_ast::StmtData::SIf(s_if) => Some(s_if),
                _ => unreachable!(),
            };

            if p.lexer.token != T::TElse {
                return Ok(*root);
            }

            current_if.unwrap().else_loc = p.lexer.loc();
            p.lexer.next()?;

            // Handle final else
            if p.lexer.token != T::TIf {
                stmt_opts = ParseStatementOptions {
                    lexical_decl: LexicalDecl::AllowFnInsideIf,
                    ..Default::default()
                };
                // current_if was set just above in this iteration; `StoreRef` `DerefMut`.
                let no = p.parse_stmt(&mut stmt_opts)?;
                let mut cur = current_if.unwrap();
                cur.no = Some(no);
                return Ok(*root);
            }

            // Continue with else if
            current_loc = p.lexer.loc();
        }
    }

    #[cold]
    #[inline(never)]
    fn t_do(p: &mut Self, _: &mut ParseStatementOptions, loc: bun_ast::Loc) -> Result<Stmt> {
        p.lexer.next()?;
        let mut stmt_opts = ParseStatementOptions::default();
        let body = p.parse_stmt(&mut stmt_opts)?;
        p.lexer.expect(T::TWhile)?;
        p.lexer.expect(T::TOpenParen)?;
        let test = p.parse_expr(Level::Lowest)?;
        p.lexer.expect(T::TCloseParen)?;

        // This is a weird corner case where automatic semicolon insertion applies
        // even without a newline present
        if p.lexer.token == T::TSemicolon {
            p.lexer.next()?;
        }
        Ok(p.s(S::DoWhile { body, test }, loc))
    }

    #[inline(never)]
    fn t_while(p: &mut Self, _: &mut ParseStatementOptions, loc: bun_ast::Loc) -> Result<Stmt> {
        p.lexer.next()?;

        p.lexer.expect(T::TOpenParen)?;
        let test = p.parse_expr(Level::Lowest)?;
        p.lexer.expect(T::TCloseParen)?;

        let mut stmt_opts = ParseStatementOptions::default();
        let body = p.parse_stmt(&mut stmt_opts)?;

        Ok(p.s(S::While { body, test }, loc))
    }

    #[cold]
    #[inline(never)]
    fn t_with(p: &mut Self, _: &mut ParseStatementOptions, loc: bun_ast::Loc) -> Result<Stmt> {
        p.lexer.next()?;
        p.lexer.expect(T::TOpenParen)?;
        let test = p.parse_expr(Level::Lowest)?;
        let body_loc = p.lexer.loc();
        p.lexer.expect(T::TCloseParen)?;

        // Push a scope so we make sure to prevent any bare identifiers referenced
        // within the body from being renamed. Renaming them might change the
        // semantics of the code.
        p.push_scope_for_parse_pass(js_ast::scope::Kind::With, body_loc);
        let mut stmt_opts = ParseStatementOptions::default();
        let body = p.parse_stmt(&mut stmt_opts)?;
        p.pop_scope();

        Ok(p.s(
            S::With {
                body,
                body_loc,
                value: test,
            },
            loc,
        ))
    }

    #[inline(never)]
    fn t_switch(p: &mut Self, _: &mut ParseStatementOptions, loc: bun_ast::Loc) -> Result<Stmt> {
        p.lexer.next()?;

        p.lexer.expect(T::TOpenParen)?;
        let test = p.parse_expr(Level::Lowest)?;
        p.lexer.expect(T::TCloseParen)?;

        let body_loc = p.lexer.loc();
        p.push_scope_for_parse_pass(js_ast::scope::Kind::Block, body_loc);
        // Wrap the body in an inner closure so `pop_scope` runs once on
        // its `Result`, covering every `?` early-exit as well as explicit returns.
        let result: Result<Stmt> = (|| {
            p.lexer.expect(T::TOpenBrace)?;
            let mut cases = bun_alloc::ArenaVec::<js_ast::Case>::new_in(p.arena);
            let mut found_default = false;
            while p.lexer.token != T::TCloseBrace {
                let mut body = StmtList::new_in(p.arena);
                // `value`/`stmt_opts` are reinitialized every iteration before any read, so
                // declare per-iteration.
                let mut value: Option<js_ast::Expr> = None;
                let clause_loc = p.lexer.loc();
                if p.lexer.token == T::TDefault {
                    if found_default {
                        p.log().add_range_error(
                            Some(p.source),
                            p.lexer.range(),
                            b"Multiple default clauses are not allowed",
                        );
                        return Err(crate::Error::SyntaxError);
                    }

                    found_default = true;
                    p.lexer.next()?;
                    p.lexer.expect(T::TColon)?;
                } else {
                    p.lexer.expect(T::TCase)?;
                    value = Some(p.parse_expr(Level::Lowest)?);
                    p.lexer.expect(T::TColon)?;
                }

                'case_body: loop {
                    match p.lexer.token {
                        T::TCloseBrace | T::TCase | T::TDefault => {
                            break 'case_body;
                        }
                        _ => {
                            let mut stmt_opts = ParseStatementOptions {
                                lexical_decl: LexicalDecl::AllowAll,
                                ..Default::default()
                            };
                            let stmt = p.parse_stmt(&mut stmt_opts)?;
                            // The proposal used to allow this, and it still works where it is lowered
                            if let js_ast::StmtData::SLocal(local) = stmt.data
                                && local.kind.is_using()
                                && !p.options.features.lower_using
                            {
                                p.log().add_error(Some(p.source), stmt.loc, b"Cannot use a \"using\" declaration directly inside a switch case");
                            }
                            body.push(stmt);
                        }
                    }
                }
                cases.push(js_ast::Case {
                    value,
                    body: bun_ast::StoreSlice::from_bump(body),
                    loc: clause_loc,
                });
            }
            p.save_close_brace_loc(body_loc);
            p.lexer.expect(T::TCloseBrace)?;
            Ok(p.s(
                S::Switch {
                    test,
                    body_loc,
                    cases: bun_ast::StoreSlice::from_bump(cases),
                },
                loc,
            ))
        })();
        p.pop_scope();
        result
    }

    #[inline(never)]
    fn t_try(p: &mut Self, _: &mut ParseStatementOptions, loc: bun_ast::Loc) -> Result<Stmt> {
        p.lexer.next()?;
        let body_loc = p.lexer.loc();
        p.lexer.expect(T::TOpenBrace)?;
        p.push_scope_for_parse_pass(js_ast::scope::Kind::Block, loc);
        let mut stmt_opts = ParseStatementOptions::default();
        let body = p.parse_stmts_up_to(T::TCloseBrace, &mut stmt_opts)?;
        p.save_close_brace_loc(body_loc);
        p.pop_scope();
        p.lexer.next()?;

        let mut catch: Option<js_ast::Catch> = None;
        let mut finally: Option<js_ast::Finally> = None;

        if p.lexer.token == T::TCatch {
            let catch_loc = p.lexer.loc();
            p.push_scope_for_parse_pass(js_ast::scope::Kind::CatchBinding, catch_loc);
            p.lexer.next()?;
            let mut binding: Option<js_ast::Binding> = None;

            // The catch binding is optional, and can be omitted
            if p.lexer.token != T::TOpenBrace {
                p.lexer.expect(T::TOpenParen)?;
                let mut value = p.parse_binding(Default::default())?;

                // Skip over types
                if Self::IS_TYPESCRIPT_ENABLED && p.lexer.token == T::TColon {
                    p.lexer.expect(T::TColon)?;
                    p.skip_type_script_type(Level::Lowest)?;
                }

                p.lexer.expect(T::TCloseParen)?;

                // Bare identifiers are a special case
                let kind = match value.data {
                    js_ast::b::B::BIdentifier(_) => js_ast::symbol::Kind::CatchIdentifier,
                    _ => js_ast::symbol::Kind::Other,
                };
                p.declare_binding(kind, &mut value, &stmt_opts);
                binding = Some(value);
            }

            let catch_body_loc = p.lexer.loc();
            p.lexer.expect(T::TOpenBrace)?;

            p.push_scope_for_parse_pass(js_ast::scope::Kind::Block, catch_body_loc);
            let stmts = p.parse_stmts_up_to(T::TCloseBrace, &mut stmt_opts)?;
            p.save_close_brace_loc(catch_body_loc);
            p.pop_scope();
            p.lexer.next()?;
            catch = Some(js_ast::Catch {
                loc: catch_loc,
                binding,
                body: bun_ast::StoreSlice::from_bump(stmts),
                body_loc: catch_body_loc,
            });
            p.pop_scope();
        }

        if p.lexer.token == T::TFinally || catch.is_none() {
            let finally_loc = p.lexer.loc();
            p.push_scope_for_parse_pass(js_ast::scope::Kind::Block, finally_loc);
            p.lexer.expect(T::TFinally)?;
            let finally_body_loc = p.lexer.loc();
            p.lexer.expect(T::TOpenBrace)?;
            let stmts = p.parse_stmts_up_to(T::TCloseBrace, &mut stmt_opts)?;
            p.save_close_brace_loc(finally_body_loc);
            p.lexer.next()?;
            finally = Some(js_ast::Finally {
                loc: finally_loc,
                stmts: bun_ast::StoreSlice::from_bump(stmts),
                body_loc: finally_body_loc,
            });
            p.pop_scope();
        }

        Ok(p.s(
            S::Try {
                body_loc,
                body: bun_ast::StoreSlice::from_bump(body),
                catch,
                finally,
            },
            loc,
        ))
    }

    #[inline(never)]
    fn t_for(p: &mut Self, _: &mut ParseStatementOptions, loc: bun_ast::Loc) -> Result<Stmt> {
        p.push_scope_for_parse_pass(js_ast::scope::Kind::Block, loc);
        // Wrap the body in an inner closure so `pop_scope` runs once on
        // its `Result`, covering every `?` early-exit as well as explicit returns.
        let result: Result<Stmt> = (|| {
            p.lexer.next()?;

            // "for await (let x of y) {}"
            let mut is_for_await = p.lexer.is_contextual_keyword(b"await");
            if is_for_await {
                let await_range = p.lexer.range();
                if p.fn_or_arrow_data_parse.await_is_undecided {
                    p.decide_top_level_await();
                }
                if p.fn_or_arrow_data_parse.allow_await != AwaitOrYield::AllowExpr {
                    p.log().add_range_error(
                        Some(p.source),
                        await_range,
                        b"Cannot use \"await\" outside an async function",
                    );
                    is_for_await = false;
                } else {
                    // TODO: improve error handling here
                    //                 didGenerateError := p.markSyntaxFeature(compat.ForAwait, awaitRange)
                    if p.fn_or_arrow_data_parse.is_top_level {
                        p.top_level_await_keyword = await_range;
                        // p.markSyntaxFeature(compat.TopLevelAwait, awaitRange)
                    }
                }
                p.lexer.next()?;
            }

            p.lexer.expect(T::TOpenParen)?;

            let mut init_: Option<Stmt> = None;
            let mut test: Option<Expr> = None;
            let mut update: Option<Expr> = None;

            // "in" expressions aren't allowed here
            p.allow_in = false;

            let mut bad_let_range: Option<bun_ast::Range> = None;
            if p.lexer.is_contextual_keyword(b"let") {
                bad_let_range = Some(p.lexer.range());
            }

            // "for (async of" is disallowed by the [lookahead != async of] restriction
            // on for-of; "for await (async of" is allowed. Cleared below when the init
            // parses to anything other than a bare identifier (e.g. "async of => {}").
            let mut bad_async_range: Option<bun_ast::Range> = None;
            if !is_for_await
                && p.lexer.is_contextual_keyword(b"async")
                && p.next_token_matches(|p| p.lexer.is_contextual_keyword(b"of"))
            {
                bad_async_range = Some(p.lexer.range());
            }

            let init_loc = p.lexer.loc();
            let mut is_var = false;
            match p.lexer.token {
                // for (var )
                T::TVar => {
                    is_var = true;
                    p.lexer.next()?;
                    let mut stmt_opts = ParseStatementOptions::default();
                    let decls =
                        p.parse_and_declare_decls(js_ast::symbol::Kind::Hoisted, &mut stmt_opts)?;
                    init_ = Some(p.s(
                        S::Local {
                            kind: js_ast::s::Kind::KVar,
                            decls,
                            ..Default::default()
                        },
                        init_loc,
                    ));
                }
                // for (const )
                T::TConst => {
                    p.lexer.next()?;
                    let mut stmt_opts = ParseStatementOptions::default();
                    let decls =
                        p.parse_and_declare_decls(js_ast::symbol::Kind::Constant, &mut stmt_opts)?;
                    init_ = Some(p.s(
                        S::Local {
                            kind: js_ast::s::Kind::KConst,
                            decls,
                            ..Default::default()
                        },
                        init_loc,
                    ));
                }
                // for (;)
                T::TSemicolon => {}
                _ => {
                    let mut stmt_opts = ParseStatementOptions {
                        lexical_decl: LexicalDecl::AllowAll,
                        is_for_loop_init: true,
                        ..Default::default()
                    };

                    match p.parse_expr_or_let_stmt(&mut stmt_opts)? {
                        js_ast::StmtOrExpr::Stmt(stmt) => {
                            bad_let_range = None;
                            bad_async_range = None;
                            init_ = Some(stmt);
                        }
                        js_ast::StmtOrExpr::Expr(expr) => {
                            if !matches!(expr.data, js_ast::ExprData::EIdentifier(_)) {
                                bad_async_range = None;
                            }
                            p.note_assignment_to(&expr);
                            init_ = Some(p.s(
                                S::SExpr {
                                    value: expr,
                                    ..Default::default()
                                },
                                init_loc,
                            ));
                        }
                    }
                }
            }

            let decls = match init_.as_ref().map(|init| &init.data) {
                Some(js_ast::StmtData::SLocal(local)) => local.decls.slice(),
                _ => &[],
            };

            // "in" expressions are allowed again
            p.allow_in = true;

            // Detect for-of loops
            if p.lexer.is_contextual_keyword(b"of") || is_for_await {
                if let Some(r) = bad_let_range {
                    p.log().add_range_error(
                        Some(p.source),
                        r,
                        b"\"let\" must be wrapped in parentheses to be used as an expression here",
                    );
                    return Err(crate::Error::SyntaxError);
                }

                if let Some(r) = bad_async_range {
                    let full = bun_ast::Range {
                        loc: r.loc,
                        len: p.lexer.range().end().start - r.loc.start,
                    };
                    p.log().add_range_error(
                        Some(p.source),
                        full,
                        b"For loop initializers cannot start with \"async of\"",
                    );
                    return Err(crate::Error::SyntaxError);
                }

                if is_for_await && !p.lexer.is_contextual_keyword(b"of") {
                    if init_.is_some() {
                        p.lexer.expected_string(b"\"of\"")?;
                    } else {
                        p.lexer.unexpected()?;
                        return Err(crate::Error::SyntaxError);
                    }
                }

                p.forbid_initializers(decls, "of", false);
                if is_var {
                    for decl in decls {
                        p.note_value_of_var(&decl.binding);
                    }
                }
                p.lexer.next()?;
                let value = p.parse_expr(Level::Comma)?;
                p.lexer.expect(T::TCloseParen)?;
                let mut stmt_opts = ParseStatementOptions::default();
                let body = p.parse_stmt(&mut stmt_opts)?;
                return Ok(p.s(
                    S::ForOf {
                        is_await: is_for_await,
                        init: init_.unwrap(),
                        value,
                        body,
                    },
                    loc,
                ));
            }

            // Detect for-in loops
            if p.lexer.token == T::TIn {
                p.forbid_initializers(decls, "in", is_var);
                if is_var {
                    for decl in decls {
                        p.note_value_of_var(&decl.binding);
                    }
                }
                if let Some(js_ast::StmtData::SLocal(local)) = init_.map(|init| init.data)
                    && local.kind.is_using()
                {
                    p.log().add_error(
                        Some(p.source),
                        init_loc,
                        b"Cannot use a \"using\" declaration in a for-in loop",
                    );
                }
                p.lexer.next()?;
                let value = p.parse_expr(Level::Lowest)?;
                p.lexer.expect(T::TCloseParen)?;
                let mut stmt_opts = ParseStatementOptions::default();
                let body = p.parse_stmt(&mut stmt_opts)?;
                return Ok(p.s(
                    S::ForIn {
                        init: init_.unwrap(),
                        value,
                        body,
                    },
                    loc,
                ));
            }

            // Only require "const" statement initializers when we know we're a normal for loop
            if let Some(init_stmt) = &init_ {
                match &init_stmt.data {
                    js_ast::StmtData::SLocal(local) => {
                        if local.kind == js_ast::s::Kind::KConst || local.kind.is_using() {
                            p.require_initializers(local.kind, decls);
                        }
                    }
                    _ => {}
                }
            }

            p.lexer.expect(T::TSemicolon)?;
            if p.lexer.token != T::TSemicolon {
                test = Some(p.parse_expr(Level::Lowest)?);
            }

            p.lexer.expect(T::TSemicolon)?;

            if p.lexer.token != T::TCloseParen {
                update = Some(p.parse_expr(Level::Lowest)?);
            }

            p.lexer.expect(T::TCloseParen)?;
            let mut stmt_opts = ParseStatementOptions::default();
            let body = p.parse_stmt(&mut stmt_opts)?;
            Ok(p.s(
                S::For {
                    init: init_,
                    test,
                    update,
                    body,
                },
                loc,
            ))
        })();
        p.pop_scope();
        result
    }

    #[inline]
    fn t_break(p: &mut Self, _: &mut ParseStatementOptions, loc: bun_ast::Loc) -> Result<Stmt> {
        p.lexer.next()?;
        let name = p.parse_label_name()?;
        p.lexer.expect_or_insert_semicolon()?;
        Ok(p.s(S::Break { label: name }, loc))
    }

    #[inline]
    fn t_continue(p: &mut Self, _: &mut ParseStatementOptions, loc: bun_ast::Loc) -> Result<Stmt> {
        p.lexer.next()?;
        let name = p.parse_label_name()?;
        p.lexer.expect_or_insert_semicolon()?;
        Ok(p.s(S::Continue { label: name }, loc))
    }

    #[inline]
    fn t_return(p: &mut Self, _: &mut ParseStatementOptions, loc: bun_ast::Loc) -> Result<Stmt> {
        if p.fn_or_arrow_data_parse.is_return_disallowed {
            p.log().add_range_error(
                Some(p.source),
                p.lexer.range(),
                b"A return statement cannot be used here",
            );
        }
        p.lexer.next()?;
        let mut value: Option<Expr> = None;
        if p.lexer.token != T::TSemicolon
            && !p.lexer.has_newline_before
            && p.lexer.token != T::TCloseBrace
            && p.lexer.token != T::TEndOfFile
        {
            value = Some(p.parse_expr(Level::Lowest)?);
        }
        p.latest_return_had_semicolon = p.lexer.token == T::TSemicolon;
        p.lexer.expect_or_insert_semicolon()?;

        Ok(p.s(S::Return { value }, loc))
    }

    #[inline]
    fn t_throw(p: &mut Self, _: &mut ParseStatementOptions, loc: bun_ast::Loc) -> Result<Stmt> {
        p.lexer.next()?;
        if p.lexer.has_newline_before {
            p.log().add_error(
                Some(p.source),
                bun_ast::Loc {
                    start: loc.start + 5,
                },
                b"Unexpected newline after \"throw\"",
            );
            return Err(crate::Error::SyntaxError);
        }
        let expr = p.parse_expr(Level::Lowest)?;
        p.lexer.expect_or_insert_semicolon()?;
        Ok(p.s(S::Throw { value: expr }, loc))
    }

    #[cold]
    #[inline(never)]
    fn t_debugger(p: &mut Self, _: &mut ParseStatementOptions, loc: bun_ast::Loc) -> Result<Stmt> {
        p.lexer.next()?;
        p.lexer.expect_or_insert_semicolon()?;
        Ok(p.s(S::Debugger {}, loc))
    }

    #[inline(never)]
    fn t_open_brace(
        p: &mut Self,
        _: &mut ParseStatementOptions,
        loc: bun_ast::Loc,
    ) -> Result<Stmt> {
        p.push_scope_for_parse_pass(js_ast::scope::Kind::Block, loc);
        // Wrap the body in an inner closure so `pop_scope` runs once on
        // its `Result`, covering every `?` early-exit.
        let result: Result<Stmt> = (|| {
            p.lexer.next()?;
            let mut stmt_opts = ParseStatementOptions::default();
            let stmts = p.parse_stmts_up_to(T::TCloseBrace, &mut stmt_opts)?;
            let close_brace_loc = p.lexer.loc();
            p.lexer.next()?;
            Ok(p.s(
                S::Block {
                    stmts: bun_ast::StoreSlice::from_bump(stmts),
                    close_brace_loc,
                    is_transparent: false,
                },
                loc,
            ))
        })();
        p.pop_scope();
        result
    }

    // ─── heavy bodies still blocked ──────────────────────────────────────────
    #[inline(never)]
    fn t_export(
        p: &mut Self,
        opts: &mut ParseStatementOptions<'a>,
        loc: bun_ast::Loc,
    ) -> Result<Stmt> {
        let previous_export_keyword = p.esm_export_keyword;
        match opts.scope {
            StatementScope::Module => p.esm_export_keyword = p.lexer.range(),
            StatementScope::Namespace => {}
            StatementScope::Nested => {
                p.lexer.unexpected()?;
                return Err(crate::Error::SyntaxError);
            }
        }
        p.lexer.next()?;

        // TypeScript decorators only work on class declarations
        // "@decorator export class Foo {}"
        // "@decorator export abstract class Foo {}"
        // "@decorator export default class Foo {}"
        // "@decorator export default abstract class Foo {}"
        // "@decorator export declare class Foo {}"
        // "@decorator export declare abstract class Foo {}"
        if opts.ts_decorators.is_some()
            && p.lexer.token != T::TClass
            && p.lexer.token != T::TDefault
            && !p.lexer.is_contextual_keyword(b"abstract")
            && !p.lexer.is_contextual_keyword(b"declare")
        {
            p.lexer.expected(T::TClass)?;
        }

        match p.lexer.token {
            T::TClass | T::TConst | T::TFunction | T::TVar | T::TAt => {
                opts.export = Export::Named;
                p.parse_stmt(opts)
            }

            T::TImport => {
                // "export import foo = bar"
                if Self::IS_TYPESCRIPT_ENABLED && opts.scope != StatementScope::Nested {
                    opts.export = Export::Named;
                    return p.parse_stmt(opts);
                }

                p.lexer.unexpected()?;
                Err(crate::Error::SyntaxError)
            }

            T::TEnum => {
                if !Self::IS_TYPESCRIPT_ENABLED {
                    p.lexer.unexpected()?;
                    return Err(crate::Error::SyntaxError);
                }

                opts.export = Export::Named;
                p.parse_stmt(opts)
            }

            T::TIdentifier => {
                if p.lexer.is_contextual_keyword(b"let") {
                    opts.export = Export::Named;
                    return p.parse_stmt(opts);
                }

                // Parabun: `export schema NAME …` / `export schema(depth: n)
                // NAME …` → exported schema decl.
                if p.lexer.is_para && p.lexer.is_contextual_keyword(b"schema") {
                    let kw_loc = p.lexer.loc();
                    p.lexer.next()?;
                    if !p.lexer.has_newline_before
                        && (p.lexer.token == T::TIdentifier || p.lexer.token == T::TOpenParen)
                    {
                        if let Some(stmt) = Self::parse_schema_decl_after_kw(p, kw_loc, true, None)?
                        {
                            return Ok(stmt);
                        }
                    }
                    // `export schema` not followed by a declaration — error.
                    p.lexer.unexpected()?;
                    return Err(crate::Error::SyntaxError);
                }

                // Parabun: `export cyclic schema NAME …` — re-enter with the
                // export flag; the statement-level `cyclic` dispatch handles
                // the modifier (mirrors the `export memo`/`export pure` path).
                if p.lexer.is_para && p.lexer.is_contextual_keyword(b"cyclic") {
                    opts.export = Export::Named;
                    return p.parse_stmt(opts);
                }

                // Parabun: `export memo NAME(...) { … }` → exported const.
                if p.lexer.is_para && p.lexer.is_contextual_keyword(b"memo") {
                    opts.export = Export::Named;
                    return p.parse_stmt(opts);
                }

                // Parabun: `export pure function …` / `export pure async
                // function …` → exported function declaration.
                if p.lexer.is_para && p.lexer.is_contextual_keyword(b"pure") {
                    opts.export = Export::Named;
                    return p.parse_stmt(opts);
                }

                if Self::IS_TYPESCRIPT_ENABLED {
                    if p.lexer.is_contextual_keyword(b"as") {
                        // "export as namespace ns;"
                        p.lexer.next()?;
                        p.lexer.expect_contextual_keyword(b"namespace")?;
                        p.lexer.expect(T::TIdentifier)?;
                        p.lexer.expect_or_insert_semicolon()?;

                        return Ok(p.s(S::TypeScript {}, loc));
                    }
                }

                if p.lexer.is_contextual_keyword(b"async") {
                    let async_range = p.lexer.range();
                    p.lexer.next()?;
                    if p.lexer.has_newline_before {
                        p.log().add_range_error(
                            Some(p.source),
                            async_range,
                            b"Unexpected newline after \"async\"",
                        );
                    }

                    p.lexer.expect(T::TFunction)?;
                    opts.export = Export::Named;
                    return p.parse_fn_stmt(async_range.loc, opts, Some(async_range));
                }

                if Self::IS_TYPESCRIPT_ENABLED {
                    use typescript::identifier::StmtIdentifier;
                    if let Some(ident) = typescript::identifier::for_str(p.lexer.identifier) {
                        match ident {
                            StmtIdentifier::SType => {
                                // "export type foo = ..."
                                let type_range = p.lexer.range();
                                p.lexer.next()?;
                                // "export type\n{ foo }" and "export type\n* from 'bar'" are fine
                                if p.lexer.has_newline_before
                                    && p.lexer.token != T::TOpenBrace
                                    && p.lexer.token != T::TAsterisk
                                {
                                    p.log().add_error_fmt(
                                        Some(p.source),
                                        type_range.end(),
                                        format_args!("Unexpected newline after \"type\""),
                                    );
                                    return Err(crate::Error::SyntaxError);
                                }
                                let mut skipper = ParseStatementOptions {
                                    scope: opts.scope,
                                    export: Export::Named,
                                    ..Default::default()
                                };
                                p.skip_type_script_type_stmt(&mut skipper)?;
                                return Ok(p.s(S::TypeScript {}, loc));
                            }
                            StmtIdentifier::SNamespace
                            | StmtIdentifier::SAbstract
                            | StmtIdentifier::SModule
                            | StmtIdentifier::SInterface => {
                                // "export namespace Foo {}"
                                // "export abstract class Foo {}"
                                // "export module Foo {}"
                                // "export interface Foo {}"
                                opts.export = Export::Named;
                                return p.parse_stmt(opts);
                            }
                            StmtIdentifier::SDeclare => {
                                // "export declare class Foo {}"
                                opts.export = Export::Named;
                                opts.lexical_decl = LexicalDecl::AllowAll;
                                return p.parse_stmt(opts);
                            }
                        }
                    }
                }

                p.lexer.unexpected()?;
                Err(crate::Error::SyntaxError)
            }

            T::TDefault => {
                if !opts.allows_esm_import_export() {
                    p.lexer.unexpected()?;
                    return Err(crate::Error::SyntaxError);
                }

                let default_loc = p.lexer.loc();
                p.lexer.next()?;

                // "export default @decorator class Foo {}"
                let has_decorators_here = p.lexer.token == T::TAt && opts.ts_decorators.is_none();
                if has_decorators_here {
                    opts.ts_decorators = Some(DeferredTsDecorators {
                        scope_index: p.current_scope.children.len(),
                        values: p.parse_type_script_decorators()?,
                    });
                }

                // TypeScript decorators only work on class declarations
                // "@decorator export default class Foo {}"
                // "@decorator export default abstract class Foo {}"
                if opts.ts_decorators.is_some()
                    && p.lexer.token != T::TClass
                    && !p.lexer.is_contextual_keyword(b"abstract")
                {
                    p.lexer.expected(T::TClass)?;
                }

                if p.lexer.is_contextual_keyword(b"async") {
                    let async_range = p.lexer.range();
                    let has_no_side_effects_comment = p.lexer.has_no_side_effects_comment_before;
                    p.lexer.next()?;
                    if p.lexer.token == T::TFunction && !p.lexer.has_newline_before {
                        p.lexer.next()?;
                        let mut stmt_opts = ParseStatementOptions {
                            export: Export::Default,
                            lexical_decl: LexicalDecl::AllowAll,
                            ..Default::default()
                        };
                        let stmt =
                            p.parse_fn_stmt(async_range.loc, &mut stmt_opts, Some(async_range))?;
                        if has_no_side_effects_comment {
                            p.attach_no_side_effects_comment_to_stmt(stmt);
                        }
                        if matches!(stmt.data, js_ast::StmtData::STypeScript(_)) {
                            // This was just a type annotation
                            return Ok(stmt);
                        }

                        let default_name = if let Some(func) = stmt.data.s_function() {
                            if let Some(name) = func.func.name {
                                LocRef {
                                    loc: name.loc,
                                    ref_: name.ref_,
                                }
                            } else {
                                p.create_default_name(default_loc)
                            }
                        } else {
                            p.create_default_name(default_loc)
                        };

                        let value = js_ast::StmtOrExpr::Stmt(stmt);
                        return Ok(p.s(
                            S::ExportDefault {
                                default_name,
                                value,
                            },
                            loc,
                        ));
                    }

                    let default_name = p.create_default_name(loc);

                    let mut expr =
                        p.parse_async_prefix_expr(async_range, Level::Comma, EFlags::None)?;
                    p.parse_suffix(&mut expr, Level::Comma, None, EFlags::None)?;
                    p.lexer.expect_or_insert_semicolon()?;
                    let value = js_ast::StmtOrExpr::Expr(expr);
                    return Ok(p.s(
                        S::ExportDefault {
                            default_name,
                            value,
                        },
                        loc,
                    ));
                }

                if p.lexer.token == T::TFunction
                    || p.lexer.token == T::TClass
                    || p.lexer.is_contextual_keyword(b"interface")
                {
                    let mut _opts = ParseStatementOptions {
                        ts_decorators: opts.ts_decorators.take(),
                        export: Export::Default,
                        lexical_decl: LexicalDecl::AllowAll,
                        ..Default::default()
                    };
                    let stmt = p.parse_stmt(&mut _opts)?;

                    let default_name: LocRef = 'default_name_getter: {
                        match &stmt.data {
                            // This was just a type annotation
                            js_ast::StmtData::STypeScript(_) => {
                                return Ok(stmt);
                            }

                            js_ast::StmtData::SFunction(func_container) => {
                                if let Some(name) = func_container.func.name {
                                    break 'default_name_getter LocRef {
                                        loc: name.loc,
                                        ref_: name.ref_,
                                    };
                                }
                            }
                            js_ast::StmtData::SClass(class) => {
                                if let Some(name) = class.class.class_name {
                                    break 'default_name_getter LocRef {
                                        loc: name.loc,
                                        ref_: name.ref_,
                                    };
                                }
                            }
                            // "interface" turned out not to start an interface
                            // declaration: the nested statement came back as an
                            // expression statement ("export default interface = 2",
                            // "export default interface => 1") or a labeled statement
                            // ("export default interface: 0"). None of these can be a
                            // default export value, so report a syntax error instead of
                            // building an S.ExportDefault that the visit and print
                            // passes don't support.
                            _ => {
                                let r = js_lexer::range_of_identifier(p.source, stmt.loc);
                                p.log().add_range_error_fmt(
                                    Some(p.source),
                                    r,
                                    format_args!(
                                        "Unexpected \"{}\"",
                                        bstr::BStr::new(p.source.text_for_range(r))
                                    ),
                                );
                                return Err(crate::Error::SyntaxError);
                            }
                        }

                        p.create_default_name(default_loc)
                    };
                    p.has_es_module_syntax = true;
                    let value = match stmt.data {
                        // As a statement it would get `default_name`, as in esbuild, which shows in snapshots and may be taken.
                        js_ast::StmtData::SClass(mut s)
                            if has_decorators_here
                                && s.class.class_name.is_none()
                                && s.class.decorators == G::ClassDecorators::StandardToLower =>
                        {
                            js_ast::StmtOrExpr::Expr(
                                p.new_expr(core::mem::take(&mut s.class), stmt.loc),
                            )
                        }
                        _ => js_ast::StmtOrExpr::Stmt(stmt),
                    };
                    return Ok(p.s(
                        S::ExportDefault {
                            default_name,
                            value,
                        },
                        loc,
                    ));
                }

                let is_identifier = p.lexer.token == T::TIdentifier;
                let name = p.lexer.identifier;
                let expr = p.parse_expr(Level::Comma)?;

                // Handle the default export of an abstract class in TypeScript
                if Self::IS_TYPESCRIPT_ENABLED
                    && is_identifier
                    && (p.lexer.token == T::TClass || opts.ts_decorators.is_some())
                    && name == b"abstract"
                    && !p.lexer.has_newline_before
                    && matches!(expr.data, js_ast::ExprData::EIdentifier(_))
                {
                    let mut stmt_opts = ParseStatementOptions {
                        ts_decorators: opts.ts_decorators.take(),
                        export: Export::Default,
                        ..Default::default()
                    };
                    let stmt: Stmt = p.parse_class_stmt(p.lexer.loc(), &mut stmt_opts)?;

                    // Use the statement name if present, since it's a better name
                    let default_name: LocRef = 'default_name_getter: {
                        match &stmt.data {
                            // This was just a type annotation
                            js_ast::StmtData::STypeScript(_) => {
                                return Ok(stmt);
                            }

                            js_ast::StmtData::SFunction(func_container) => {
                                if let Some(_name) = func_container.func.name {
                                    break 'default_name_getter LocRef {
                                        loc: default_loc,
                                        ref_: _name.ref_,
                                    };
                                }
                            }
                            js_ast::StmtData::SClass(class) => {
                                if let Some(_name) = class.class.class_name {
                                    break 'default_name_getter LocRef {
                                        loc: _name.loc,
                                        ref_: _name.ref_,
                                    };
                                }
                            }
                            _ => {}
                        }

                        p.create_default_name(default_loc)
                    };
                    return Ok(p.s(
                        S::ExportDefault {
                            default_name,
                            value: js_ast::StmtOrExpr::Stmt(stmt),
                        },
                        loc,
                    ));
                }

                // "@decorator export default abstract = 1"
                // "@decorator export default abstract \n class Foo {}"
                if opts.ts_decorators.is_some() {
                    if is_identifier
                        && name == b"abstract"
                        && p.lexer.has_newline_before
                        && matches!(expr.data, js_ast::ExprData::EIdentifier(_))
                    {
                        let r = js_lexer::range_of_identifier(p.source, expr.loc);
                        p.log()
                            .add_range_error(Some(p.source), r, b"Unexpected \"abstract\"");
                        return Err(crate::Error::SyntaxError);
                    }
                    p.lexer.expected(T::TClass)?;
                }

                p.lexer.expect_or_insert_semicolon()?;

                // A function or class expression binds its name in its own scope, so that name
                // can't be the module's binding for the default export.
                let default_name = match expr.data {
                    // Not a symbol yet. The visit pass makes the default name for an identifier.
                    js_ast::ExprData::EIdentifier(ident) => LocRef {
                        loc: default_loc,
                        ref_: ident.ref_,
                    },
                    _ => p.create_default_name(default_loc),
                };
                Ok(p.s(
                    S::ExportDefault {
                        default_name,
                        value: js_ast::StmtOrExpr::Expr(expr),
                    },
                    loc,
                ))
            }
            T::TAsterisk => {
                if !opts.allows_esm_import_export() {
                    p.lexer.unexpected()?;
                    return Err(crate::Error::SyntaxError);
                }

                p.lexer.next()?;
                // Both arms below assign exactly once before any read.
                let namespace_ref: Ref;
                let mut alias: Option<G::ExportStarAlias> = None;
                let path: ParsedPath;

                if p.lexer.is_contextual_keyword(b"as") {
                    // "export * as ns from 'path'"
                    p.lexer.next()?;
                    let name = p.parse_clause_alias(b"export")?;
                    namespace_ref = p.store_name_in_ref(name);
                    alias = Some(G::ExportStarAlias {
                        loc: p.lexer.loc(),
                        original_name: bun_ast::StoreStr::new(name),
                    });
                    p.lexer.next()?;
                    p.lexer.expect_contextual_keyword(b"from")?;
                    path = p.parse_path()?;
                } else {
                    // "export * from 'path'"
                    p.lexer.expect_contextual_keyword(b"from")?;
                    path = p.parse_path()?;
                    let name = export_star_name(p.arena, path.text);
                    namespace_ref = p.store_name_in_ref(name);
                }

                let import_record_index = p.add_re_export_import_record(&path);

                if path.is_macro {
                    p.log().add_error(
                        Some(p.source),
                        path.loc,
                        b"An \"export * from\" statement cannot import a macro",
                    );
                } else if path.import_tag != ImportRecordTag::None {
                    p.log().add_error(
                        Some(p.source),
                        loc,
                        b"An \"export * from\" statement cannot have a \"type\" import attribute",
                    );
                }

                if p.parse_pass_symbol_uses.is_some() {
                    // In the scan pass, we need _some_ way of knowing *not* to mark as unused
                    p.import_records.items_mut()[import_record_index as usize]
                        .flags
                        .insert(ImportRecordFlags::CALLS_RUNTIME_RE_EXPORT_FN);
                }

                p.lexer.expect_or_insert_semicolon()?;
                p.has_es_module_syntax = true;
                Ok(p.s(
                    S::ExportStar {
                        namespace_ref,
                        alias,
                        import_record_index,
                    },
                    loc,
                ))
            }
            T::TOpenBrace => {
                if !opts.allows_esm_import_export() {
                    p.lexer.unexpected()?;
                    return Err(crate::Error::SyntaxError);
                }

                let export_clause = p.parse_export_clause()?;
                if p.lexer.is_contextual_keyword(b"from") {
                    p.lexer.expect_contextual_keyword(b"from")?;
                    let parsed_path = p.parse_path()?;

                    p.lexer.expect_or_insert_semicolon()?;

                    if Self::IS_TYPESCRIPT_ENABLED {
                        // export {type Foo} from 'bar';
                        // ->
                        // nothing
                        // https://www.typescriptlang.org/play?useDefineForClassFields=true&esModuleInterop=false&declaration=false&target=99&isolatedModules=false&ts=4.5.4#code/KYDwDg9gTgLgBDAnmYcDeAxCEC+cBmUEAtnAOQBGAhlGQNwBQQA
                        if export_clause.clauses.is_empty() && export_clause.had_type_only_exports {
                            return Ok(p.s(S::TypeScript {}, loc));
                        }
                    }

                    if parsed_path.is_macro {
                        p.log().add_error(
                            Some(p.source),
                            loc,
                            b"An \"export {...} from\" statement cannot import a macro",
                        );
                    } else if parsed_path.import_tag != ImportRecordTag::None {
                        p.log().add_error(
                            Some(p.source),
                            loc,
                            b"An \"export {...} from\" statement cannot have a \"type\" import attribute",
                        );
                    }

                    let import_record_index = p.add_re_export_import_record(&parsed_path);
                    let path_name = fs::PathName::init(parsed_path.text);
                    let namespace_ref = {
                        use std::io::Write as _;
                        let mut buf: Vec<u8> = Vec::new();
                        write!(
                            &mut buf,
                            "import_{}",
                            bun_core::fmt::fmt_identifier(path_name.non_unique_name_string_base())
                        )
                        .expect("unreachable");
                        p.store_name_in_ref(p.arena.alloc_slice_copy(&buf))
                    };

                    if p.parse_pass_symbol_uses.is_some() {
                        // In the scan pass, we need _some_ way of knowing *not* to mark as unused
                        p.import_records.items_mut()[import_record_index as usize]
                            .flags
                            .insert(ImportRecordFlags::CALLS_RUNTIME_RE_EXPORT_FN);
                    }
                    p.current_scope.is_after_const_local_prefix = true;
                    p.has_es_module_syntax = true;
                    return Ok(p.s(
                        S::ExportFrom {
                            // SAFETY: sole owner — fresh arena slice from parse_export_clause,
                            // moved into the AST node here; no other &mut alias exists.
                            items: export_clause.clauses.into(),
                            is_single_line: export_clause.is_single_line,
                            namespace_ref,
                            import_record_index,
                        },
                        loc,
                    ));
                }
                p.lexer.expect_or_insert_semicolon()?;

                if Self::IS_TYPESCRIPT_ENABLED {
                    // export {type Foo};
                    // ->
                    // nothing
                    // https://www.typescriptlang.org/play?useDefineForClassFields=true&esModuleInterop=false&declaration=false&target=99&isolatedModules=false&ts=4.5.4#code/KYDwDg9gTgLgBDAnmYcDeAxCEC+cBmUEAtnAOQBGAhlGQNwBQQA
                    if export_clause.clauses.is_empty() && export_clause.had_type_only_exports {
                        return Ok(p.s(S::TypeScript {}, loc));
                    }
                }
                p.has_es_module_syntax = true;
                Ok(p.s(
                    S::ExportClause {
                        // SAFETY: sole owner — fresh arena slice from parse_export_clause,
                        // moved into the AST node here; no other &mut alias exists.
                        items: export_clause.clauses.into(),
                        is_single_line: export_clause.is_single_line,
                    },
                    loc,
                ))
            }
            T::TEquals => {
                // "export = value;"

                p.esm_export_keyword = previous_export_keyword; // This wasn't an ESM export statement after all
                if Self::IS_TYPESCRIPT_ENABLED {
                    p.lexer.next()?;
                    let value = p.parse_expr(Level::Lowest)?;
                    p.lexer.expect_or_insert_semicolon()?;
                    p.has_typescript_commonjs_syntax |= !opts.is_typescript_declare;
                    return Ok(p.s(S::ExportEquals { value }, loc));
                }
                p.lexer.unexpected()?;
                Err(crate::Error::SyntaxError)
            }
            _ => {
                p.lexer.unexpected()?;
                Err(crate::Error::SyntaxError)
            }
        }
    }

    #[inline(never)]
    fn t_import(
        p: &mut Self,
        opts: &mut ParseStatementOptions<'a>,
        loc: bun_ast::Loc,
    ) -> Result<Stmt> {
        let previous_import_keyword = p.esm_import_keyword;
        p.esm_import_keyword = p.lexer.range();
        p.lexer.next()?;
        let mut stmt: S::Import = S::Import {
            namespace_ref: Ref::NONE,
            import_record_index: u32::MAX,
            ..Default::default()
        };
        let mut was_originally_bare_import = false;

        // "export import foo = bar"
        if (opts.is_export() || (opts.scope.is_namespace() && !opts.is_typescript_declare))
            && p.lexer.token != T::TIdentifier
        {
            p.lexer.expected(T::TIdentifier)?;
        }

        match p.lexer.token {
            // "import('path')"
            // "import.meta"
            T::TOpenParen | T::TDot => {
                p.esm_import_keyword = previous_import_keyword; // this wasn't an esm import statement after all
                let mut expr = p.parse_import_expr(loc, Level::Lowest)?;
                p.parse_suffix(&mut expr, Level::Lowest, None, EFlags::None)?;
                p.lexer.expect_or_insert_semicolon()?;
                return Ok(p.s(
                    S::SExpr {
                        value: expr,
                        ..Default::default()
                    },
                    loc,
                ));
            }
            T::TStringLiteral | T::TNoSubstitutionTemplateLiteral => {
                // "import 'path'"
                if !opts.allows_esm_import_export() {
                    p.lexer.unexpected()?;
                    return Err(crate::Error::SyntaxError);
                }
                was_originally_bare_import = true;
            }
            T::TAsterisk => {
                // "import * as ns from 'path'"
                if !opts.allows_esm_import_export() {
                    p.lexer.unexpected()?;
                    return Err(crate::Error::SyntaxError);
                }

                p.lexer.next()?;
                p.lexer.expect_contextual_keyword(b"as")?;
                stmt = S::Import {
                    namespace_ref: p.store_name_in_ref(p.lexer.identifier),
                    star_name_loc: p.lexer.loc(),
                    import_record_index: u32::MAX,
                    ..Default::default()
                };
                p.lexer.expect(T::TIdentifier)?;
                p.lexer.expect_contextual_keyword(b"from")?;
            }
            T::TOpenBrace => {
                // "import {item1, item2} from 'path'"
                if !opts.allows_esm_import_export() {
                    p.lexer.unexpected()?;
                    return Err(crate::Error::SyntaxError);
                }
                let import_clause = p.parse_import_clause()?;
                if Self::IS_TYPESCRIPT_ENABLED {
                    if import_clause.had_type_only_imports && import_clause.items.is_empty() {
                        p.lexer.expect_contextual_keyword(b"from")?;
                        let _ = p.parse_path()?;
                        p.lexer.expect_or_insert_semicolon()?;
                        return Ok(p.s(S::TypeScript {}, loc));
                    }
                }

                stmt = S::Import {
                    namespace_ref: Ref::NONE,
                    import_record_index: u32::MAX,
                    // SAFETY: sole owner — fresh arena slice from parse_import_clause,
                    // moved into the AST node here; no other &mut alias exists.
                    items: import_clause.items.into(),
                    is_single_line: import_clause.is_single_line,
                    ..Default::default()
                };
                p.lexer.expect_contextual_keyword(b"from")?;
            }
            T::TIdentifier => {
                // "import defaultItem from 'path'"
                // "import foo = bar"
                if opts.scope == StatementScope::Nested {
                    p.lexer.unexpected()?;
                    return Err(crate::Error::SyntaxError);
                }

                let default_name = p.lexer.identifier;
                let default_name_raw = p.lexer.raw();
                stmt = S::Import {
                    namespace_ref: Ref::NONE,
                    import_record_index: u32::MAX,
                    default_name: Some(LocRef {
                        loc: p.lexer.loc(),
                        ref_: p.store_name_in_ref(default_name),
                    }),
                    ..Default::default()
                };
                p.lexer.next()?;

                // "import defer * as ns from 'path'"
                //
                // https://tc39.es/proposal-defer-import-eval/
                //
                // `defer` is only a phase keyword when followed by `*`; in
                // every other position (`import defer from 'x'`,
                // `import defer, {x} from 'y'`) it is an ordinary default
                // binding named `defer`. Compare the raw token so
                // `def\u0065r` is not treated as the phase keyword.
                //
                // `opts.is_export()` rules out `export import defer * as ...`
                // (only reachable via the TypeScript `export import foo = bar`
                // re-entry) so it falls through to the import-equals handler
                // and errors there.
                if default_name_raw == b"defer"
                    && p.lexer.token == T::TAsterisk
                    && !opts.is_export()
                {
                    // Same scope restriction as `import * as ns from 'path'`:
                    // ESM import declarations are only valid at module scope
                    // (or inside a TypeScript `declare namespace`).
                    if !opts.allows_esm_import_export() {
                        p.lexer.unexpected()?;
                        return Err(crate::Error::SyntaxError);
                    }
                    p.lexer.next()?;
                    p.lexer.expect_contextual_keyword(b"as")?;
                    stmt = S::Import {
                        namespace_ref: p.store_name_in_ref(p.lexer.identifier),
                        star_name_loc: p.lexer.loc(),
                        import_record_index: u32::MAX,
                        ..Default::default()
                    };
                    p.lexer.expect(T::TIdentifier)?;
                    p.lexer.expect_contextual_keyword(b"from")?;

                    let path = p.parse_path()?;
                    p.lexer.expect_or_insert_semicolon()?;
                    return Ok(p.process_import_statement(
                        stmt,
                        path,
                        ImportPhase::Defer,
                        loc,
                        false,
                    ));
                }

                // "import source foo from 'path'", but not "import source from 'path'"
                if default_name_raw == b"source"
                    && p.lexer.token == T::TIdentifier
                    && !opts.is_export()
                    && opts.allows_esm_import_export()
                    && (!p.lexer.is_contextual_keyword(b"from")
                        || p.next_token_matches(|p| p.lexer.is_contextual_keyword(b"from")))
                {
                    // JavaScriptCore rejects a binding that module code cannot declare.
                    if p.lexer.identifier == b"await"
                        || crate::parser::is_eval_or_arguments(p.lexer.identifier)
                        || js_lexer::is_strict_mode_reserved_word(p.lexer.identifier)
                    {
                        p.log().add_range_error_fmt(
                            Some(p.source),
                            p.lexer.range(),
                            format_args!(
                                "Cannot use \"{}\" as an identifier here",
                                bstr::BStr::new(p.lexer.identifier)
                            ),
                        );
                    }
                    stmt.default_name = Some(LocRef {
                        loc: p.lexer.loc(),
                        ref_: p.store_name_in_ref(p.lexer.identifier),
                    });
                    p.lexer.next()?;
                    p.lexer.expect_contextual_keyword(b"from")?;
                    let path = p.parse_path()?;
                    p.lexer.expect_or_insert_semicolon()?;
                    return Ok(p.process_import_statement(
                        stmt,
                        path,
                        ImportPhase::Source,
                        loc,
                        false,
                    ));
                }

                if Self::IS_TYPESCRIPT_ENABLED {
                    // Skip over type-only imports
                    if default_name == b"type" {
                        match p.lexer.token {
                            T::TIdentifier => {
                                // A name of "from" is left to the code below when this is
                                // "import type from 'bar';" (a value import named "type"), or
                                // when only "import foo = bar" is valid here and the guard
                                // below has to reject everything but "import type from = bar".
                                let import_equals_only = opts.is_export()
                                    || (opts.scope.is_namespace() && !opts.is_typescript_declare);
                                let leave_from = p.lexer.identifier == b"from"
                                    && p.next_token_matches(|p| {
                                        if import_equals_only {
                                            p.lexer.token != T::TEquals
                                        } else {
                                            matches!(
                                                p.lexer.token,
                                                T::TStringLiteral
                                                    | T::TNoSubstitutionTemplateLiteral
                                            )
                                        }
                                    });
                                if !leave_from {
                                    let name = p.lexer.identifier;
                                    let name_loc = p.lexer.loc();
                                    p.lexer.next()?;

                                    if p.lexer.token == T::TEquals {
                                        // "import type foo = require('bar');" (foo may be "from")
                                        opts.is_typescript_declare = true;
                                        return p.parse_type_script_import_equals_stmt(
                                            loc, opts, name_loc, name,
                                        );
                                    } else {
                                        // "import type foo from 'bar';" (foo may be "from")
                                        p.lexer.expect_contextual_keyword(b"from")?;
                                        let _ = p.parse_path()?;
                                        p.lexer.expect_or_insert_semicolon()?;
                                        return Ok(p.s(S::TypeScript {}, loc));
                                    }
                                }
                            }
                            T::TAsterisk => {
                                // "import type * as foo from 'bar';"
                                p.lexer.next()?;
                                p.lexer.expect_contextual_keyword(b"as")?;
                                p.lexer.expect(T::TIdentifier)?;
                                p.lexer.expect_contextual_keyword(b"from")?;
                                let _ = p.parse_path()?;
                                p.lexer.expect_or_insert_semicolon()?;
                                return Ok(p.s(S::TypeScript {}, loc));
                            }

                            T::TOpenBrace => {
                                // "import type {foo} from 'bar';"
                                let _ = p.parse_import_clause()?;
                                p.lexer.expect_contextual_keyword(b"from")?;
                                let _ = p.parse_path()?;
                                p.lexer.expect_or_insert_semicolon()?;
                                return Ok(p.s(S::TypeScript {}, loc));
                            }
                            _ => {}
                        }
                    }

                    // Parse TypeScript import assignment statements
                    if p.lexer.token == T::TEquals
                        || opts.is_export()
                        || (opts.scope.is_namespace() && !opts.is_typescript_declare)
                    {
                        p.esm_import_keyword = previous_import_keyword; // This wasn't an ESM import statement after all;
                        return p.parse_type_script_import_equals_stmt(
                            loc,
                            opts,
                            bun_ast::Loc::EMPTY,
                            default_name,
                        );
                    }
                }

                if p.lexer.token == T::TComma {
                    p.lexer.next()?;

                    match p.lexer.token {
                        // "import defaultItem, * as ns from 'path'"
                        T::TAsterisk => {
                            p.lexer.next()?;
                            p.lexer.expect_contextual_keyword(b"as")?;
                            stmt.namespace_ref = p.store_name_in_ref(p.lexer.identifier);
                            stmt.star_name_loc = p.lexer.loc();
                            p.lexer.expect(T::TIdentifier)?;
                        }
                        // "import defaultItem, {item1, item2} from 'path'"
                        T::TOpenBrace => {
                            let import_clause = p.parse_import_clause()?;

                            // SAFETY: sole owner — fresh arena slice from parse_import_clause,
                            // moved into the AST node here; no other &mut alias exists.
                            stmt.items = import_clause.items.into();
                            stmt.is_single_line = import_clause.is_single_line;
                        }
                        _ => {
                            p.lexer.unexpected()?;
                            return Err(crate::Error::SyntaxError);
                        }
                    }
                }

                p.lexer.expect_contextual_keyword(b"from")?;
            }
            _ => {
                p.lexer.unexpected()?;
                return Err(crate::Error::SyntaxError);
            }
        }

        let path = p.parse_path()?;
        p.lexer.expect_or_insert_semicolon()?;

        Ok(p.process_import_statement(
            stmt,
            path,
            ImportPhase::Evaluation,
            loc,
            was_originally_bare_import,
        ))
    }

    /// Out-of-line tail for the (uncommon) `label: stmt` form reached from
    /// `parse_stmt_fallthrough`. Keeping the nested `ParseStatementOptions` and the
    /// recursive `parse_stmt` call here keeps `parse_stmt_fallthrough`'s frame small.
    #[cold]
    #[inline(never)]
    fn parse_labeled_stmt(
        p: &mut Self,
        opts: &mut ParseStatementOptions<'a>,
        loc: bun_ast::Loc,
        label_loc: bun_ast::Loc,
        label_ref: Ref,
    ) -> Result<Stmt> {
        p.push_scope_for_parse_pass(js_ast::scope::Kind::Label, loc);
        // Pop after parsing the labeled body; done explicitly so we can keep
        // `p` exclusively borrowed.

        // Parse a labeled statement
        p.lexer.next()?;

        let _name = LocRef {
            loc: label_loc,
            ref_: label_ref,
        };
        let mut nested_opts = ParseStatementOptions::default();

        match opts.lexical_decl {
            LexicalDecl::AllowAll | LexicalDecl::AllowFnInsideLabel => {
                nested_opts.lexical_decl = LexicalDecl::AllowFnInsideLabel;
            }
            _ => {}
        }
        let stmt_result = p.parse_stmt(&mut nested_opts);

        // Sloppy mode declares a function in the scope around its label, which nothing can jump to
        if let Ok(stmt) = stmt_result
            && let js_ast::StmtData::SFunction(mut function) = stmt.data
            && let Some(name) = &mut function.func.name
            && !p.is_strict_mode()
            && !p.has_es_module_syntax
            && !p
                .open_scopes()
                .any(|it| it.kind == js_ast::scope::Kind::ClassName)
        {
            p.pop_and_flatten_scope();
            let text = p.load_name_from_ref(name.ref_);
            name.ref_ = p.declare_symbol(js_ast::symbol::Kind::HoistedFunction, name.loc, text);
            if p.outer_scopes.is_empty() {
                p.labeled_functions.push(name.ref_);
            }
            return Ok(stmt);
        }

        p.pop_scope();
        let stmt = stmt_result?;
        Ok(p.s(S::Label { name: _name, stmt }, loc))
    }

    fn parse_stmt_fallthrough(
        p: &mut Self,
        opts: &mut ParseStatementOptions<'a>,
        loc: bun_ast::Loc,
    ) -> Result<Stmt> {
        let is_identifier = p.lexer.token == T::TIdentifier;
        let name = p.lexer.identifier;
        // Parabun contextual keywords only fire in para files.
        let is_para_kw = is_identifier && p.lexer.is_para;

        // Parabun: "pure function NAME(...) { ... }" statement → function
        // declaration. Peek past `pure`; restore if it isn't `pure function`
        // so `pure` stays usable as a plain identifier. Purity *enforcement*
        // (rejecting impure ops) is not yet ported.
        if is_para_kw && p.lexer.raw() == b"pure" {
            let snapshot = p.lexer.snapshot();
            let pure_loc = p.lexer.loc();
            p.lexer.next()?;
            if p.lexer.token == T::TFunction && !p.lexer.has_newline_before {
                p.lexer.next()?;
                let stmt = p.parse_fn_stmt(pure_loc, opts, None)?;
                return p.enforce_purity_on_stmt(stmt);
            }
            // `pure async function NAME(...) { ... }` → `async function …`.
            if p.lexer.token == T::TIdentifier
                && p.lexer.raw() == b"async"
                && !p.lexer.has_newline_before
            {
                let async_range = p.lexer.range();
                p.lexer.next()?;
                if p.lexer.token == T::TFunction && !p.lexer.has_newline_before {
                    p.lexer.next()?;
                    let stmt = p.parse_fn_stmt(async_range.loc, opts, Some(async_range))?;
                    return p.enforce_purity_on_stmt(stmt);
                }
            }
            p.lexer.restore(&snapshot);
        }

        // Parabun: `signal NAME = RHS` reactive declaration. `signal x` (a name
        // follows) is a declaration; `signal = …` / `signal(…)` / `signal.x`
        // keep `signal` as a plain identifier.
        if is_para_kw && p.lexer.raw() == b"signal" {
            let snapshot = p.lexer.snapshot();
            let signal_loc = p.lexer.loc();
            p.lexer.next()?;
            if p.lexer.token == T::TIdentifier && !p.lexer.has_newline_before {
                return Self::t_signal(p, opts, signal_loc);
            }
            p.lexer.restore(&snapshot);
        }

        // Parabun: `derived NAME = RHS` reactive declaration.
        if is_para_kw && p.lexer.raw() == b"derived" {
            let snapshot = p.lexer.snapshot();
            let kw_loc = p.lexer.loc();
            p.lexer.next()?;
            if p.lexer.token == T::TIdentifier && !p.lexer.has_newline_before {
                return Self::t_derived(p, opts, kw_loc);
            }
            p.lexer.restore(&snapshot);
        }

        // Parabun: `effect { … }` / `effect EXPR;`. `effect(…)` / `effect.x` /
        // `effect = …` keep `effect` as a plain identifier.
        if is_para_kw && p.lexer.raw() == b"effect" {
            let snapshot = p.lexer.snapshot();
            let kw_loc = p.lexer.loc();
            p.lexer.next()?;
            if !p.lexer.has_newline_before
                && (p.lexer.token == T::TOpenBrace || p.lexer.token == T::TIdentifier)
            {
                return Self::t_effect(p, opts, kw_loc);
            }
            p.lexer.restore(&snapshot);
        }

        // Parabun: `when COND { … }` / `when not COND { … }`. `when(…)` /
        // `when.x` / `when = …` keep `when` as a plain identifier.
        if is_para_kw && p.lexer.raw() == b"when" {
            let snapshot = p.lexer.snapshot();
            let kw_loc = p.lexer.loc();
            p.lexer.next()?;
            if p.lexer.token == T::TIdentifier && !p.lexer.has_newline_before {
                return Self::t_when(p, opts, kw_loc);
            }
            p.lexer.restore(&snapshot);
        }

        // Parabun: `memo NAME(params) { … }` statement-form memoized function.
        // `memo (x) => …` / `memo x => …` stay expression-form (handled in the
        // prefix parser), so only the named-function shape triggers here.
        if is_para_kw && p.lexer.raw() == b"memo" {
            let snapshot = p.lexer.snapshot();
            let kw_loc = p.lexer.loc();
            p.lexer.next()?;
            let same_line = !p.lexer.has_newline_before;
            // Reject the legacy spellings with a migration hint. `memo` is a
            // standalone declarator — it implies both purity and function-ness.
            if same_line {
                if p.lexer.token == T::TFunction
                    || (p.lexer.token == T::TIdentifier && p.lexer.raw() == b"fun")
                {
                    p.log().add_error(
                        Some(p.source),
                        kw_loc,
                        b"`memo` already declares a function - drop the `function` keyword"
                            as &[u8],
                    );
                    return Err(crate::Error::SyntaxError);
                }
                if p.lexer.token == T::TIdentifier && p.lexer.raw() == b"pure" {
                    p.log().add_error(
                        Some(p.source),
                        kw_loc,
                        b"`memo` already implies pure - drop the `pure` keyword" as &[u8],
                    );
                    return Err(crate::Error::SyntaxError);
                }
            }
            let after_memo = p.lexer.snapshot();
            let is_async = p.lexer.token == T::TIdentifier
                && p.lexer.raw() == b"async"
                && !p.lexer.has_newline_before;
            if is_async {
                p.lexer.next()?;
            }
            let looks_like_fn = p.lexer.token == T::TIdentifier && {
                p.lexer.next()?;
                // `memo NAME(...)` or, with TS generics, `memo NAME<T extends U>(...)`.
                p.lexer.token == T::TOpenParen || p.lexer.token == T::TLessThan
            };
            p.lexer.restore(&after_memo);
            if same_line && looks_like_fn {
                return p.t_memo(kw_loc, is_async, opts.is_export());
            }
            p.lexer.restore(&snapshot);
        }

        // Parabun: `parallel let …` / `para let …` → destructured
        // `const [..] = await Promise.all([..])`. The `parallel { … }`
        // expression forms are handled in the prefix parser.
        if is_para_kw && (p.lexer.raw() == b"parallel" || p.lexer.raw() == b"para") {
            let snapshot = p.lexer.snapshot();
            let kw_loc = p.lexer.loc();
            p.lexer.next()?;
            if !p.lexer.has_newline_before
                && (p.lexer.is_contextual_keyword(b"let") || p.lexer.token == T::TConst)
            {
                return Self::t_parallel_let(p, kw_loc);
            }
            // `parallel using …` / `para using …`.
            if !p.lexer.has_newline_before && p.lexer.is_contextual_keyword(b"using") {
                return Self::parse_parallel_using_stmt(p, kw_loc, opts.is_export(), false);
            }
            // `parallel await using …` / `para await using …`.
            if !p.lexer.has_newline_before
                && p.lexer.token == T::TIdentifier
                && p.lexer.raw() == b"await"
            {
                p.lexer.next()?;
                if !p.lexer.has_newline_before && p.lexer.is_contextual_keyword(b"using") {
                    return Self::parse_parallel_using_stmt(p, kw_loc, opts.is_export(), true);
                }
            }
            p.lexer.restore(&snapshot);
        }

        // Parabun: `arena { … }` scoped-allocation block.
        if is_para_kw && p.lexer.raw() == b"arena" {
            let snapshot = p.lexer.snapshot();
            let kw_loc = p.lexer.loc();
            p.lexer.next()?;
            if p.lexer.token == T::TOpenBrace && !p.lexer.has_newline_before {
                return Self::t_arena(p, opts, kw_loc);
            }
            p.lexer.restore(&snapshot);
        }

        // Parabun: `schema NAME = <expr>` / `schema NAME from <expr>` /
        // `schema(depth: 8) NAME = <expr>` / `schema NAME { field: type, … }`
        // — schema-DSL declaration. The `schema { … }` expression literal
        // (no name) stays in the prefix parser; this only fires when an
        // identifier name (optionally after a config paren group) follows —
        // `schema(foo)` with no trailing name stays a plain call.
        if is_para_kw && p.lexer.raw() == b"schema" {
            let snapshot = p.lexer.snapshot();
            let kw_loc = p.lexer.loc();
            p.lexer.next()?;
            if !p.lexer.has_newline_before
                && (p.lexer.token == T::TIdentifier || p.lexer.token == T::TOpenParen)
            {
                if let Some(stmt) =
                    Self::parse_schema_decl_after_kw(p, kw_loc, opts.is_export(), None)?
                {
                    return Ok(stmt);
                }
            }
            p.lexer.restore(&snapshot);
        }

        // Parabun: `cyclic schema NAME …` / `cyclic(x) schema(depth: n) NAME …`
        // — cycle-capability modifier on a schema declaration (plan §1.1).
        // `cyclic` NOT followed by (an optional int-literal paren group and)
        // `schema` stays a plain identifier — `cyclic(1)` alone is a call.
        if is_para_kw && p.lexer.raw() == b"cyclic" {
            let snapshot = p.lexer.snapshot();
            p.lexer.next()?;
            let mut cyclic_param: Option<f64> = None;
            let mut param_range = p.lexer.range();
            let mut shape_ok = true;
            if p.lexer.token == T::TOpenParen {
                p.lexer.next()?;
                if p.lexer.token == T::TNumericLiteral {
                    cyclic_param = Some(p.lexer.number);
                    param_range = p.lexer.range();
                    p.lexer.next()?;
                    if p.lexer.token == T::TCloseParen {
                        p.lexer.next()?;
                    } else {
                        shape_ok = false;
                    }
                } else {
                    shape_ok = false;
                }
            }
            if shape_ok
                && p.lexer.token == T::TIdentifier
                && !p.lexer.has_newline_before
                && p.lexer.raw() == b"schema"
            {
                let kw_loc = p.lexer.loc();
                p.lexer.next()?;
                if !p.lexer.has_newline_before
                    && (p.lexer.token == T::TIdentifier || p.lexer.token == T::TOpenParen)
                {
                    // Definitely the modifier form — validate the parameter
                    // (plan §1.2: cyclic(0) and non-integers are errors).
                    if let Some(x) = cyclic_param {
                        if x == 0.0 {
                            p.log().add_range_error(
                                Some(p.source),
                                param_range,
                                b"cyclic(0): if you don't want cycles, omit the cyclic modifier",
                            );
                            return Err(crate::Error::SyntaxError);
                        }
                        if x < 0.0 || x.fract() != 0.0 {
                            p.log().add_range_error(
                                Some(p.source),
                                param_range,
                                b"cyclic length must be a positive integer literal",
                            );
                            return Err(crate::Error::SyntaxError);
                        }
                    }
                    if let Some(stmt) = Self::parse_schema_decl_after_kw(
                        p,
                        kw_loc,
                        opts.is_export(),
                        Some(cyclic_param),
                    )? {
                        return Ok(stmt);
                    }
                }
            }
            p.lexer.restore(&snapshot);
        }

        // Parabun: `defer EXPR;` / `defer await EXPR;`. `defer(…)` / `defer.x` /
        // `defer = …` keep `defer` as a plain identifier.
        if is_para_kw && p.lexer.raw() == b"defer" {
            let snapshot = p.lexer.snapshot();
            let kw_loc = p.lexer.loc();
            p.lexer.next()?;
            // `defer EXPR` triggers when the next token starts a statement-level
            // expression (`defer cleanup()`, `defer throw e`, `defer await x`, …);
            // otherwise `defer` stays a plain identifier.
            let starts_expr = matches!(
                p.lexer.token,
                T::TIdentifier
                    | T::TOpenParen
                    | T::TOpenBracket
                    | T::TOpenBrace
                    | T::TNew
                    | T::TFunction
                    | T::TThrow
                    | T::TClass
                    | T::TThis
                    | T::TNull
                    | T::TTrue
                    | T::TFalse
                    | T::TVoid
                    | T::TTypeof
                    | T::TDelete
                    | T::TPlus
                    | T::TMinus
                    | T::TTilde
                    | T::TExclamation
                    | T::TPlusPlus
                    | T::TMinusMinus
                    | T::TNumericLiteral
                    | T::TBigIntegerLiteral
                    | T::TStringLiteral
                    | T::TNoSubstitutionTemplateLiteral
                    | T::TTemplateHead
                    | T::TSuper
                    | T::TImport
            );
            if starts_expr && !p.lexer.has_newline_before {
                return Self::t_defer(p, opts, kw_loc);
            }
            p.lexer.restore(&snapshot);
        }

        // Parse either an async function, an async expression, or a normal expression.
        // Every branch below either assigns `expr` or `return`s.
        let mut expr: Expr;
        if is_identifier && p.lexer.raw() == b"async" {
            let async_range = p.lexer.range();
            p.lexer.next()?;
            if p.lexer.token == T::TFunction && !p.lexer.has_newline_before {
                p.lexer.next()?;

                return p.parse_fn_stmt(async_range.loc, opts, Some(async_range));
            }

            expr = p.parse_async_prefix_expr(async_range, Level::Lowest, EFlags::None)?;
            p.parse_suffix(&mut expr, Level::Lowest, None, EFlags::None)?;
        } else {
            match p.parse_expr_or_let_stmt(opts)? {
                js_ast::StmtOrExpr::Stmt(stmt) => {
                    p.lexer.expect_or_insert_semicolon()?;
                    return Ok(stmt);
                }
                js_ast::StmtOrExpr::Expr(_expr) => {
                    expr = _expr;
                }
            }
        }
        if is_identifier {
            if let js_ast::ExprData::EIdentifier(ident) = &expr.data {
                if p.lexer.token == T::TColon && !opts.has_decorators() {
                    return Self::parse_labeled_stmt(p, opts, loc, expr.loc, ident.ref_);
                }

                if Self::IS_TYPESCRIPT_ENABLED {
                    if let Some(ts_stmt) = js_lexer::TypescriptStmtKeyword::from_bytes(name) {
                        // Hand the cold TS-keyword statement forms (`type`/`interface`/`namespace`/
                        // `module`/`abstract`/`global`/`declare`) to an out-of-line helper so the
                        // common `SExpr` fall-through keeps a small stack frame.
                        if let Some(stmt) =
                            Self::parse_stmt_fallthrough_ts_keyword(p, opts, loc, ts_stmt)?
                        {
                            return Ok(stmt);
                        }
                    }
                }
            }
        }
        // Output.print("\n\nmVALUE {s}:{s}\n", .{ expr, name });
        p.lexer.expect_or_insert_semicolon()?;
        Ok(p.s(
            S::SExpr {
                value: expr,
                ..Default::default()
            },
            loc,
        ))
    }

    /// Cold TS-only statement keywords reached from `parse_stmt_fallthrough` once the
    /// leading identifier has been recognised as one of the contextual statement keywords.
    /// Returns `Some(stmt)` when the keyword form was consumed; `None` means the caller
    /// should fall through to treating the already-parsed expression as an `SExpr`.
    #[cold]
    #[inline(never)]
    fn parse_stmt_fallthrough_ts_keyword(
        p: &mut Self,
        opts: &mut ParseStatementOptions<'a>,
        loc: bun_ast::Loc,
        ts_stmt: js_lexer::TypescriptStmtKeyword,
    ) -> Result<Option<Stmt>> {
        match ts_stmt {
            js_lexer::TypescriptStmtKeyword::TsStmtType => {
                if p.lexer.token == T::TIdentifier && !p.lexer.has_newline_before {
                    // "type Foo = any"
                    let mut stmt_opts = ParseStatementOptions {
                        scope: opts.scope,
                        ..Default::default()
                    };
                    p.skip_type_script_type_stmt(&mut stmt_opts)?;
                    return Ok(Some(p.s(S::TypeScript {}, loc)));
                }
            }
            js_lexer::TypescriptStmtKeyword::TsStmtNamespace
            | js_lexer::TypescriptStmtKeyword::TsStmtModule => {
                // "namespace Foo {}"
                // "module Foo {}"
                // "declare module 'fs' {}"
                // "declare module 'fs';"
                if !p.lexer.has_newline_before
                    && opts.scope != StatementScope::Nested
                    && (p.lexer.token == T::TIdentifier
                        || (p.lexer.token == T::TStringLiteral && opts.is_typescript_declare))
                {
                    return Ok(Some(p.parse_type_script_namespace_stmt(loc, opts)?));
                }
            }
            js_lexer::TypescriptStmtKeyword::TsStmtInterface => {
                // "interface Foo {}"
                // "export default interface Foo {}"
                // "export default interface \n Foo {}"
                if !p.lexer.has_newline_before || opts.is_name_optional() {
                    let mut stmt_opts = ParseStatementOptions {
                        scope: opts.scope,
                        ..Default::default()
                    };

                    p.skip_type_script_interface_stmt(&mut stmt_opts)?;
                    return Ok(Some(p.s(S::TypeScript {}, loc)));
                }
                // "interface \n Foo {}"
                // "export interface \n Foo {}"
                if opts.is_export() {
                    let r = js_lexer::range_of_identifier(p.source, loc);
                    p.log()
                        .add_range_error(Some(p.source), r, b"Unexpected \"interface\"");
                    return Err(crate::Error::SyntaxError);
                }
            }
            js_lexer::TypescriptStmtKeyword::TsStmtAbstract => {
                if !p.lexer.has_newline_before
                    && (p.lexer.token == T::TClass || opts.ts_decorators.is_some())
                {
                    return Ok(Some(p.parse_class_stmt(p.lexer.loc(), opts)?));
                }
                if opts.ts_decorators.is_some() {
                    let r = js_lexer::range_of_identifier(p.source, loc);
                    p.log()
                        .add_range_error(Some(p.source), r, b"Unexpected \"abstract\"");
                    return Err(crate::Error::SyntaxError);
                }
            }
            js_lexer::TypescriptStmtKeyword::TsStmtGlobal => {
                // "declare module 'fs' { global { namespace NodeJS {} } }"
                if opts.scope.is_namespace()
                    && opts.is_typescript_declare
                    && p.lexer.token == T::TOpenBrace
                {
                    p.lexer.next()?;
                    opts.ts_decorators = None;
                    let _ = p.parse_stmts_up_to(T::TCloseBrace, opts)?;
                    p.lexer.next()?;
                    return Ok(Some(p.s(S::TypeScript {}, loc)));
                }
            }
            js_lexer::TypescriptStmtKeyword::TsStmtDeclare => {
                if p.lexer.has_newline_before {
                    if opts.ts_decorators.is_some() {
                        let r = js_lexer::range_of_identifier(p.source, loc);
                        p.log()
                            .add_range_error(Some(p.source), r, b"Unexpected \"declare\"");
                        return Err(crate::Error::SyntaxError);
                    }
                    return Ok(None);
                }
                opts.lexical_decl = LexicalDecl::AllowAll;
                opts.is_typescript_declare = true;
                let had_await_binding = p.has_await_binding;

                // "@decorator declare class Foo {}"
                // "@decorator declare abstract class Foo {}"
                if opts.ts_decorators.is_some()
                    && p.lexer.token != T::TClass
                    && !p.lexer.is_contextual_keyword(b"abstract")
                {
                    p.lexer.expected(T::TClass)?;
                }

                // "declare global { ... }"
                if p.lexer.is_contextual_keyword(b"global") {
                    p.lexer.next()?;
                    p.lexer.expect(T::TOpenBrace)?;
                    let scope_index = p.current_scope.children.len();
                    // The decorators belong to this statement, not to the statements in its body.
                    opts.ts_decorators = None;
                    let _ = p.parse_stmts_up_to(T::TCloseBrace, opts)?;
                    p.has_await_binding = had_await_binding;
                    p.lexer.next()?;
                    // The statements inside are dropped, so discard any scopes they recorded.
                    p.discard_scopes_up_to(scope_index);
                    return Ok(Some(p.s(S::TypeScript {}, loc)));
                }

                // "declare const x: any"
                let after_declare_range = p.lexer.range();
                let scope_index = p.current_scope.children.len();
                let stmt = p.parse_stmt(opts)?;
                p.has_await_binding = had_await_binding;
                // Anything unexpected is a syntax error ("declare foo", "declare type \n Foo").
                // esbuild rewinds its lexer here; we point at the range captured above instead.
                if !matches!(
                    &stmt.data,
                    js_ast::StmtData::STypeScript(_)
                        | js_ast::StmtData::SLocal(_)
                        | js_ast::StmtData::SEmpty(_)
                ) {
                    p.log().add_range_error_fmt(
                        Some(p.source),
                        after_declare_range,
                        format_args!(
                            "Unexpected {}",
                            bun_core::fmt::quote(p.source.text_for_range(after_declare_range))
                        ),
                    );
                    return Err(crate::Error::SyntaxError);
                }
                if let Some(decs) = &opts.ts_decorators {
                    p.discard_scopes_up_to(decs.scope_index);
                } else {
                    // The statement is dropped below (or reduced to just its bindings
                    // for "export declare var" inside a namespace), so discard any
                    // scopes it recorded (e.g. "declare foo: bar" parses a labeled statement
                    // that records a Label scope).
                    p.discard_scopes_up_to(scope_index);
                }

                // Unlike almost all uses of "declare", statements that use
                // "export declare" with "var/let/const" inside a namespace affect
                // code generation. They cause any declared bindings to be
                // considered exports of the namespace. Identifier references to
                // those names must be converted into property accesses off the
                // namespace object:
                //
                //   namespace ns {
                //     export declare const x
                //     export function y() { return x }
                //   }
                //
                //   (ns as any).x = 1
                //   console.log(ns.y())
                //
                // In this example, "return x" must be replaced with "return ns.x".
                // This is handled by replacing each "export declare" statement
                // inside a namespace with an "export var" statement containing all
                // of the declared bindings. That "export var" statement will later
                // cause identifiers to be transformed into property accesses.
                if opts.scope.is_namespace() && opts.is_export() {
                    let mut decls: G::DeclList = bun_alloc::AstAlloc::vec();
                    match &stmt.data {
                        js_ast::StmtData::SLocal(local) => {
                            let mut _decls = bun_alloc::ArenaVec::<G::Decl>::with_capacity_in(
                                local.decls.len_u32() as usize,
                                p.arena,
                            );
                            for decl in local.decls.slice() {
                                Self::extract_decls_for_binding(decl.binding, &mut _decls);
                            }
                            decls = G::DeclList::from_bump_vec(_decls);
                        }
                        _ => {}
                    }

                    if decls.len_u32() > 0 {
                        return Ok(Some(p.s(
                            S::Local {
                                kind: js_ast::LocalKind::KVar,
                                is_export: true,
                                decls,
                                ..Default::default()
                            },
                            loc,
                        )));
                    }
                }

                return Ok(Some(p.s(S::TypeScript {}, loc)));
            }
        }
        Ok(None)
    }

    pub(crate) fn parse_stmt(&mut self, opts: &mut ParseStatementOptions<'a>) -> Result<Stmt> {
        if !self.stack_check.is_safe_to_recurse() {
            // Sentinel error; mapped to a "Maximum call stack size exceeded"
            // syntax error at the catch site in parse_entry.rs.
            return Err(crate::Error::StackOverflow);
        }

        if self.lexer.has_no_side_effects_comment_before {
            return self.parse_stmt_after_no_side_effects_comment(opts);
        }

        let loc = self.lexer.loc();
        match self.lexer.token {
            T::TSemicolon => Self::t_semicolon(self),
            T::TAt => Self::t_at(self, opts),

            T::TExport => Self::t_export(self, opts, loc),
            T::TFunction => Self::t_function(self, opts, loc),
            T::TEnum => Self::t_enum(self, opts, loc),
            T::TClass => Self::t_class(self, opts, loc),
            T::TVar => Self::t_var(self, opts, loc),
            T::TConst => Self::t_const(self, opts, loc),
            T::TIf => Self::t_if(self, opts, loc),
            T::TDo => Self::t_do(self, opts, loc),
            T::TWhile => Self::t_while(self, opts, loc),
            T::TWith => Self::t_with(self, opts, loc),
            T::TSwitch => Self::t_switch(self, opts, loc),
            T::TTry => Self::t_try(self, opts, loc),
            T::TFor => Self::t_for(self, opts, loc),
            T::TImport => Self::t_import(self, opts, loc),
            T::TBreak => Self::t_break(self, opts, loc),
            T::TContinue => Self::t_continue(self, opts, loc),
            T::TReturn => Self::t_return(self, opts, loc),
            T::TThrow => Self::t_throw(self, opts, loc),
            T::TDebugger => Self::t_debugger(self, opts, loc),
            T::TOpenBrace => Self::t_open_brace(self, opts, loc),

            _ => Self::parse_stmt_fallthrough(self, opts, loc),
        }
    }
}
