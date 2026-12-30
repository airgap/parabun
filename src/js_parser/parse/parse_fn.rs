use bun_alloc::ArenaVecExt as _;
use bun_collections::VecExt as _;

use crate::js_lexer;
use crate::js_lexer::T;
use crate::p::P;
use crate::parser::{
    ARGUMENTS_STR as arguments_str, AwaitOrYield, FnOrArrowDataParse, LexicalDecl,
    ParseStatementOptions, TypeParameterFlag,
};
use bun_ast as js_ast;
use bun_ast::op::Level;
use bun_ast::{E, Expr, Flags, G, S, Stmt};

type Error = crate::Error;

impl<'a, const TYPESCRIPT: bool> P<'a, '_, TYPESCRIPT> {
    /// This assumes the "function" token has already been parsed
    pub(crate) fn parse_fn_stmt(
        &mut self,
        loc: bun_ast::Loc,
        opts: &mut ParseStatementOptions,
        async_range: Option<bun_ast::Range>,
    ) -> Result<Stmt, Error> {
        let p = self;
        let is_generator = p.lexer.token == T::TAsterisk;
        let is_async = async_range.is_some();

        if is_generator {
            // p.markSyntaxFeature(compat.Generator, p.lexer.Range())
            p.lexer.next()?;
        } else if is_async {
            // p.markLoweredSyntaxFeature(compat.AsyncAwait, asyncRange, compat.Generator)
        }

        match opts.lexical_decl {
            LexicalDecl::Forbid => {
                p.forbid_lexical_decl(loc);
            }

            // Allow certain function statements in certain single-statement contexts
            LexicalDecl::AllowFnInsideIf | LexicalDecl::AllowFnInsideLabel => {
                if opts.is_typescript_declare || is_generator || is_async {
                    p.forbid_lexical_decl(loc);
                }
            }
            _ => {}
        }

        let mut name: Option<js_ast::LocRef> = None;
        let mut name_text: &'a [u8] = b"";

        // The name is optional for "export default function() {}" pseudo-statements
        if !opts.is_name_optional() || p.lexer.token == T::TIdentifier {
            let name_loc = p.lexer.loc();
            name_text = p.lexer.identifier;
            p.forbid_await_or_yield_as_name(name_text, name_loc);
            p.record_await_binding(name_text);
            p.lexer.expect(T::TIdentifier)?;
            // Difference
            let ref_ = p.new_symbol(js_ast::symbol::Kind::Other, name_text);
            name = Some(js_ast::LocRef {
                loc: name_loc,
                ref_,
            });
        }

        // Even anonymous functions can have TypeScript type parameters
        if Self::IS_TYPESCRIPT_ENABLED {
            let _ = p.skip_type_script_type_parameters(TypeParameterFlag::ALLOW_CONST_MODIFIER)?;
        }

        // Introduce a fake block scope for function declarations inside if statements
        let has_if_scope = opts.lexical_decl == LexicalDecl::AllowFnInsideIf;
        if has_if_scope {
            p.push_scope_for_parse_pass(js_ast::scope::Kind::Block, loc);
        }

        p.push_scope_for_parse_pass(js_ast::scope::Kind::FunctionArgs, p.lexer.loc());

        let mut func = p.parse_fn(
            name,
            FnOrArrowDataParse {
                needs_async_loc: loc,
                allow_await: if is_async {
                    AwaitOrYield::AllowExpr
                } else {
                    AwaitOrYield::AllowIdent
                },
                allow_yield: if is_generator {
                    AwaitOrYield::AllowExpr
                } else {
                    AwaitOrYield::AllowIdent
                },
                is_typescript_declare: opts.is_typescript_declare,

                // Only allow omitting the body if we're parsing TypeScript
                allow_missing_body_for_type_script: Self::IS_TYPESCRIPT_ENABLED,
                ..Default::default()
            },
        )?;
        p.fn_or_arrow_data_parse.has_argument_decorators = false;

        if Self::IS_TYPESCRIPT_ENABLED {
            // Don't output anything if it's just a forward declaration of a function
            if opts.is_typescript_declare
                || func.flags.contains(Flags::Function::IsForwardDeclaration)
            {
                p.pop_and_discard_scope();

                // Discard the fake block scope introduced above too.
                if has_if_scope {
                    p.pop_and_discard_scope();
                }

                if opts.is_typescript_declare && opts.scope.is_namespace() && opts.is_export() {
                    p.has_non_local_export_declare_inside_namespace = true;
                }

                return Ok(p.s(S::TypeScript {}, loc));
            }
        }

        p.pop_scope();

        // Only declare the function after we know if it had a body or not. Otherwise
        // TypeScript code such as this will double-declare the symbol:
        //
        //     function foo(): void;
        //     function foo(): void {}
        //
        if let Some(n) = name.as_mut() {
            let kind = if is_generator || is_async {
                js_ast::symbol::Kind::GeneratorOrAsyncFunction
            } else {
                js_ast::symbol::Kind::HoistedFunction
            };

            n.ref_ = p.declare_symbol(kind, n.loc, name_text);
        }
        func.name = name;

        // flags is freshly built so unset → only insert when true
        if has_if_scope {
            func.flags.insert(Flags::Function::HasIfScope);
        }
        if opts.is_export() {
            func.flags.insert(Flags::Function::IsExport);
        }

        // Balance the fake block scope introduced above
        if has_if_scope {
            p.pop_scope();
        }

        Ok(p.s(S::Function { func }, loc))
    }

    /// They are evaluated with the class, so they see its names and its `await`, not the method's.
    #[cold]
    fn parse_parameter_decorators(
        &mut self,
        class_data: &FnOrArrowDataParse,
    ) -> Result<&'a mut [Expr], Error> {
        let method_data = core::mem::replace(&mut self.fn_or_arrow_data_parse, class_data.clone());
        self.fn_or_arrow_data_parse.allow_yield = AwaitOrYield::ForbidAll;
        let decorators = self.parse_outside_parameters(Self::parse_type_script_decorators);
        self.fn_or_arrow_data_parse = method_data;
        decorators
    }

    /// What decorators and their metadata name is looked up where the class is, not among the parameters.
    #[cold]
    fn parse_outside_parameters<T>(&mut self, parse: impl FnOnce(&mut Self) -> T) -> T {
        let args_scope = self.leave_scope();
        let result = parse(self);
        if let Some(scope) = args_scope {
            self.enter_scope(scope);
        }
        result
    }

    pub(crate) fn parse_fn(
        &mut self,
        name: Option<js_ast::LocRef>,
        opts: FnOrArrowDataParse,
    ) -> Result<G::Fn, Error> {
        let p = self;

        let mut initial_flags = Flags::FunctionSet::empty();
        if opts.allow_await == AwaitOrYield::AllowExpr {
            initial_flags.insert(Flags::Function::IsAsync);
        }
        if opts.allow_yield == AwaitOrYield::AllowExpr {
            initial_flags.insert(Flags::Function::IsGenerator);
        }

        let mut func = G::Fn {
            name,
            flags: initial_flags,
            arguments_ref: js_ast::Ref::NONE,
            open_parens_loc: p.lexer.loc(),
            ..Default::default()
        };
        p.lexer.expect(T::TOpenParen)?;

        // Await and yield are not allowed in function arguments
        // `FnOrArrowDataParse` is `Clone`, so save/restore is a clone.
        let old_fn_or_arrow_data = p.fn_or_arrow_data_parse.clone();
        let had_await_binding = p.has_await_binding;

        p.fn_or_arrow_data_parse.await_is_undecided = false;
        p.fn_or_arrow_data_parse.allow_await = if opts.allow_await == AwaitOrYield::AllowExpr {
            AwaitOrYield::ForbidAll
        } else {
            AwaitOrYield::AllowIdent
        };

        p.fn_or_arrow_data_parse.allow_yield = if opts.allow_yield == AwaitOrYield::AllowExpr {
            AwaitOrYield::ForbidAll
        } else {
            AwaitOrYield::AllowIdent
        };

        // Don't suggest inserting "async" before anything if "await" is found
        p.fn_or_arrow_data_parse.needs_async_loc = bun_ast::Loc::EMPTY;

        // If "this" or "super()" is allowed in the body, it's allowed in the arguments
        p.fn_or_arrow_data_parse.allow_super_call = opts.allow_super_call;
        p.fn_or_arrow_data_parse.allow_super_property = opts.allow_super_property;
        p.fn_or_arrow_data_parse.is_this_disallowed = opts.is_this_disallowed;

        let mut rest_arg: bool = false;
        let mut arg_has_decorators: bool = false;
        let mut args = bun_alloc::ArenaVec::<G::Arg>::new_in(p.arena);
        while p.lexer.token != T::TCloseParen {
            // Skip over "this" type annotations
            if Self::IS_TYPESCRIPT_ENABLED && p.lexer.token == T::TThis {
                p.lexer.next()?;
                if p.lexer.token == T::TColon {
                    p.lexer.next()?;
                    p.skip_type_script_type(Level::Lowest)?;
                }
                if p.lexer.token != T::TComma {
                    break;
                }

                p.lexer.next()?;
                continue;
            }

            let mut ts_decorators = js_ast::StoreSlice::EMPTY;
            if opts.allow_ts_decorators && p.lexer.token == T::TAt {
                ts_decorators = p.parse_parameter_decorators(&old_fn_or_arrow_data)?.into();
                arg_has_decorators = true;
            }

            if !func.flags.contains(Flags::Function::HasRestArg) && p.lexer.token == T::TDotDotDot {
                // p.markSyntaxFeature
                p.lexer.next()?;
                rest_arg = true;
                func.flags.insert(Flags::Function::HasRestArg);
            }

            let mut is_typescript_ctor_field = false;
            let is_identifier = p.lexer.token == T::TIdentifier;
            let mut text = p.lexer.identifier;
            let mut arg = p.parse_binding(Default::default())?;
            let mut ts_metadata = bun_ast::ts::Metadata::default();

            if Self::IS_TYPESCRIPT_ENABLED {
                if is_identifier && opts.is_constructor {
                    // Skip over TypeScript accessibility modifiers, which turn this argument
                    // into a class field when used inside a class constructor. This is known
                    // as a "parameter property" in TypeScript.
                    loop {
                        match p.lexer.token {
                            T::TIdentifier | T::TOpenBrace | T::TOpenBracket => {
                                if !js_lexer::is_type_script_accessibility_modifier(text) {
                                    break;
                                }

                                is_typescript_ctor_field = true;

                                // TypeScript requires an identifier binding
                                if p.lexer.token != T::TIdentifier {
                                    p.lexer.expect(T::TIdentifier)?;
                                }
                                text = p.lexer.identifier;

                                // Re-parse the binding (the current binding is the TypeScript keyword)
                                arg = p.parse_binding(Default::default())?;
                            }
                            _ => {
                                break;
                            }
                        }
                    }
                }

                // "function foo(a?) {}"
                if p.lexer.token == T::TQuestion {
                    p.lexer.next()?;
                }

                // "function foo(a: any) {}"
                if p.lexer.token == T::TColon {
                    p.lexer.next()?;
                    // Parabun (LYK-814): `::` marks the arg for runtime
                    // validation against a Para model — `(req:: User)` runs
                    // `User.parse(req)` (and throws on Err) at fn entry. The
                    // type after `::` is still skip-typed below as a normal
                    // annotation.
                    if !rest_arg && p.lexer.token == T::TColon && p.lexer.is_para {
                        p.lexer.next()?;
                        if p.lexer.token == T::TIdentifier {
                            let vtype = p.lexer.identifier;
                            let vloc = p.lexer.loc();
                            if vtype.first().is_some_and(|c| c.is_ascii_uppercase())
                                && !Self::is_js_builtin_type_name(vtype)
                            {
                                if let js_ast::b::B::BIdentifier(id) = &arg.data {
                                    p.para_arg_validations.push((id.r#ref, text, vtype, vloc));
                                }
                            }
                        }
                    }
                    if !rest_arg {
                        if p.options.features.emit_decorator_metadata
                            && opts.allow_ts_decorators
                            && (opts.has_argument_decorators
                                || opts.has_decorators
                                || arg_has_decorators)
                        {
                            ts_metadata = p.parse_outside_parameters(|p| {
                                p.skip_type_script_type_with_metadata(Level::Lowest)
                            })?;
                        } else {
                            p.skip_parameter_type(arg.loc)?;
                        }
                    } else {
                        // rest parameter is always object, leave metadata as m_none
                        p.skip_type_script_type(Level::Lowest)?;
                    }
                }
            }

            let parse_stmt_opts = ParseStatementOptions::default();
            p.declare_binding(js_ast::symbol::Kind::Hoisted, &mut arg, &parse_stmt_opts);

            let mut default_value: Option<Expr> = None;
            if !func.flags.contains(Flags::Function::HasRestArg) && p.lexer.token == T::TEquals {
                // p.markSyntaxFeature
                p.lexer.next()?;
                default_value = Some(p.parse_expr(Level::Comma)?);
            }

            args.push(G::Arg {
                ts_decorators,
                binding: arg,
                default: default_value,

                // We need to track this because it affects code generation
                is_typescript_ctor_field,
                ts_metadata,
            });

            if p.lexer.token != T::TComma {
                break;
            }

            if func.flags.contains(Flags::Function::HasRestArg) {
                // JavaScript does not allow a comma after a rest argument
                if opts.is_typescript_declare {
                    // TypeScript does allow a comma after a rest argument in a "declare" context
                    p.lexer.next()?;
                } else {
                    p.lexer.expect(T::TCloseParen)?;
                }

                break;
            }

            p.lexer.next()?;
            rest_arg = false;
        }
        if !args.is_empty() {
            func.args = bun_ast::StoreSlice::new_mut(args.into_bump_slice_mut());
        }

        // Reserve the special name "arguments" in this scope. This ensures that it
        // shadows any variable called "arguments" in any parent scopes. But only do
        // this if it wasn't already declared above because arguments are allowed to
        // be called "arguments", in which case the real "arguments" is inaccessible.
        if !p.current_scope.members.contains_key(arguments_str) {
            func.arguments_ref = p.declare_symbol(
                js_ast::symbol::Kind::Arguments,
                func.open_parens_loc,
                arguments_str,
            );
            p.symbols[func.arguments_ref.inner_index() as usize].set_must_not_be_renamed(true);
        }

        p.lexer.expect(T::TCloseParen)?;
        p.fn_or_arrow_data_parse = old_fn_or_arrow_data;
        p.has_await_binding = had_await_binding;

        p.fn_or_arrow_data_parse.has_argument_decorators = arg_has_decorators;

        // "function foo(): any {}"
        if Self::IS_TYPESCRIPT_ENABLED {
            if p.lexer.token == T::TColon {
                p.lexer.next()?;

                if p.options.features.emit_decorator_metadata
                    && opts.allow_ts_decorators
                    && (opts.has_argument_decorators || opts.has_decorators)
                {
                    func.return_ts_metadata = p.parse_outside_parameters(
                        Self::skip_typescript_return_type_with_metadata,
                    )?;
                } else {
                    p.skip_typescript_return_type()?;
                }
            } else if p.options.features.emit_decorator_metadata
                && opts.allow_ts_decorators
                && (opts.has_argument_decorators || opts.has_decorators)
            {
                if func.flags.contains(Flags::Function::IsAsync) {
                    func.return_ts_metadata = bun_ast::ts::Metadata::MPromise;
                } else {
                    func.return_ts_metadata = bun_ast::ts::Metadata::MUndefined;
                }
            }
        }

        // "function foo(): any;"
        if opts.allow_missing_body_for_type_script && p.lexer.token != T::TOpenBrace {
            p.lexer.expect_or_insert_semicolon()?;
            func.flags.insert(Flags::Function::IsForwardDeclaration);
            return Ok(func);
        }
        // Capture this fn's `::` validations before parsing the body (nested
        // fn parses reuse the same list).
        let my_validations = core::mem::take(&mut p.para_arg_validations);

        let mut temp_opts = opts;
        func.body = p.parse_fn_body(&mut temp_opts)?;
        if p.lexer.has_react_hooks_suppression_before || p.lexer.has_react_hooks_block_suppression {
            func.flags.insert(Flags::Function::HasReactHooksSuppression);
            // next-line semantics: a suppression marks the enclosing top-level
            // function and is consumed; it never reaches that function's siblings.
            if p.fn_or_arrow_data_parse.is_top_level {
                p.lexer.has_react_hooks_suppression_before = false;
            }
        }

        // Prepend the validation prelude for any `::`-marked args:
        //   const __paraCheck_<arg> = <Type>.parse(<arg>);
        //   if (__paraCheck_<arg>.tag === "Err") throw new Error(__paraCheck_<arg>.error);
        if !my_validations.is_empty() {
            let mut prelude: std::vec::Vec<Stmt> = std::vec::Vec::new();
            for (arg_ref, arg_name, type_name, vloc) in my_validations {
                // Path 2: the type is a captured TS interface/alias → emit
                // inline typeof checks instead of `Type.parse(arg)`.
                let ts_fields = p.para_ts_type_registry.get(type_name).and_then(|s| {
                    if !s.unsupported && !s.fields.is_empty() {
                        Some(s.fields.clone())
                    } else {
                        None
                    }
                });
                if let Some(fields) = ts_fields {
                    Self::append_ts_shape_validator(
                        p,
                        &mut prelude,
                        arg_ref,
                        arg_name,
                        type_name,
                        &fields,
                        vloc,
                    );
                    continue;
                }
                // Path 1: Para model → Type.parse(arg) + throw on Err.
                let check_name: &'a [u8] = bun_alloc::arena_format!(in p.arena, "__paraCheck_{}", std::str::from_utf8(arg_name).unwrap_or(""))
                    .into_bump_str()
                    .as_bytes();
                let check_ref =
                    p.declare_symbol(js_ast::symbol::Kind::Hoisted, vloc, check_name);
                let type_ref = p.store_name_in_ref(type_name);
                let type_id = p.new_expr(E::Identifier::init(type_ref), vloc);
                let parse_dot = p.new_expr(
                    E::Dot {
                        target: type_id,
                        name: E::Str::new(b"parse"),
                        name_loc: vloc,
                        ..Default::default()
                    },
                    vloc,
                );
                let arg_id = p.new_expr(E::Identifier::init(arg_ref), vloc);
                let parse_call = p.new_expr(
                    E::Call {
                        target: parse_dot,
                        args: js_ast::ExprNodeList::init_one(arg_id),
                        ..Default::default()
                    },
                    vloc,
                );
                let check_binding = p.b(js_ast::b::Identifier { r#ref: check_ref }, vloc);
                let decl = G::Decl {
                    binding: check_binding,
                    value: Some(parse_call),
                };
                prelude.push(p.s(
                    S::Local {
                        kind: js_ast::s::Kind::KConst,
                        decls: G::DeclList::from_arena_slice(&[decl]),
                        ..Default::default()
                    },
                    vloc,
                ));

                let check_id = p.new_expr(E::Identifier::init(check_ref), vloc);
                let tag_dot = p.new_expr(
                    E::Dot {
                        target: check_id,
                        name: E::Str::new(b"tag"),
                        name_loc: vloc,
                        ..Default::default()
                    },
                    vloc,
                );
                let err_str = p.new_expr(E::EString::init(b"Err"), vloc);
                let tag_test = p.new_expr(
                    E::Binary {
                        op: js_ast::OpCode::BinStrictEq,
                        left: tag_dot,
                        right: err_str,
                    },
                    vloc,
                );
                let check_id2 = p.new_expr(E::Identifier::init(check_ref), vloc);
                let err_access = p.new_expr(
                    E::Dot {
                        target: check_id2,
                        name: E::Str::new(b"error"),
                        name_loc: vloc,
                        ..Default::default()
                    },
                    vloc,
                );
                let error_ref = p.store_name_in_ref(b"Error");
                let error_id = p.new_expr(E::Identifier::init(error_ref), vloc);
                let new_err = p.new_expr(
                    E::New {
                        target: error_id,
                        args: js_ast::ExprNodeList::init_one(err_access),
                        close_parens_loc: vloc,
                        ..Default::default()
                    },
                    vloc,
                );
                let throw_stmt = p.s(S::Throw { value: new_err }, vloc);
                prelude.push(p.s(
                    S::If {
                        test: tag_test,
                        yes: throw_stmt,
                        no: None,
                        else_loc: bun_ast::Loc::EMPTY,
                    },
                    vloc,
                ));
            }
            // prelude ++ original body.
            for s in func.body.stmts.slice() {
                prelude.push(*s);
            }
            let combined: &'a mut [Stmt] = p.arena.alloc_slice_copy(&prelude);
            func.body.stmts = bun_ast::StoreSlice::new_mut(combined);
        }

        Ok(func)
    }

    /// Capitalized JS/TS builtin type names — `(s:: String)` must not try to
    /// call `String.parse(s)`, so they're excluded from `::`-marker validation.
    fn is_js_builtin_type_name(tn: &[u8]) -> bool {
        matches!(
            tn,
            b"String"
                | b"Number"
                | b"Boolean"
                | b"Object"
                | b"Array"
                | b"Function"
                | b"Date"
                | b"RegExp"
                | b"Error"
                | b"Map"
                | b"Set"
                | b"WeakMap"
                | b"WeakSet"
                | b"Promise"
                | b"Symbol"
                | b"BigInt"
                | b"Buffer"
                | b"ArrayBuffer"
                | b"Uint8Array"
                | b"Int8Array"
                | b"Uint16Array"
                | b"Int16Array"
                | b"Uint32Array"
                | b"Int32Array"
                | b"Float32Array"
                | b"Float64Array"
                | b"DataView"
                | b"Iterator"
                | b"AsyncIterator"
                | b"Generator"
                | b"AsyncGenerator"
                | b"JSON"
                | b"Math"
                | b"Reflect"
                | b"Proxy"
        )
    }

    fn primitive_typeof_string(tn: &[u8]) -> Option<&'static [u8]> {
        match tn {
            b"number" => Some(b"number"),
            b"string" => Some(b"string"),
            b"boolean" => Some(b"boolean"),
            b"bigint" => Some(b"bigint"),
            _ => None,
        }
    }

    fn make_new_error(p: &mut Self, msg: &'a [u8], loc: js_ast::Loc) -> Expr {
        let error_ref = p.store_name_in_ref(b"Error");
        let error_id = p.new_expr(E::Identifier::init(error_ref), loc);
        let msg_str = p.new_expr(E::EString::init(msg), loc);
        p.new_expr(
            E::New {
                target: error_id,
                args: js_ast::ExprNodeList::init_one(msg_str),
                close_parens_loc: loc,
                ..Default::default()
            },
            loc,
        )
    }

    /// Inline typeof validator for a `::`-marked arg whose type is a captured
    /// TS interface/alias: an object check plus per-primitive-field typeof
    /// checks, each throwing on mismatch.
    fn append_ts_shape_validator(
        p: &mut Self,
        prelude: &mut std::vec::Vec<Stmt>,
        arg_ref: js_ast::base::Ref,
        arg_name: &'a [u8],
        type_name: &'a [u8],
        fields: &[crate::p::ParaTsTypeField<'a>],
        loc: js_ast::Loc,
    ) {
        // typeof arg !== "object" || arg === null → throw.
        let arg0 = p.new_expr(E::Identifier::init(arg_ref), loc);
        let typeof_arg = p.new_expr(
            E::Unary {
                op: js_ast::OpCode::UnTypeof,
                value: arg0,
                flags: Default::default(),
            },
            loc,
        );
        let obj_str = p.new_expr(E::EString::init(b"object"), loc);
        let not_object = p.new_expr(
            E::Binary {
                op: js_ast::OpCode::BinStrictNe,
                left: typeof_arg,
                right: obj_str,
            },
            loc,
        );
        let arg1 = p.new_expr(E::Identifier::init(arg_ref), loc);
        let null_e = p.new_expr(E::Null {}, loc);
        let arg_null = p.new_expr(
            E::Binary {
                op: js_ast::OpCode::BinStrictEq,
                left: arg1,
                right: null_e,
            },
            loc,
        );
        let obj_test = p.new_expr(
            E::Binary {
                op: js_ast::OpCode::BinLogicalOr,
                left: not_object,
                right: arg_null,
            },
            loc,
        );
        let obj_msg: &'a [u8] = bun_alloc::arena_format!(in p.arena, "{}: expected {}", std::str::from_utf8(arg_name).unwrap_or(""), std::str::from_utf8(type_name).unwrap_or(""))
            .into_bump_str()
            .as_bytes();
        let obj_err = Self::make_new_error(p, obj_msg, loc);
        let obj_throw = p.s(S::Throw { value: obj_err }, loc);
        prelude.push(p.s(
            S::If {
                test: obj_test,
                yes: obj_throw,
                no: None,
                else_loc: bun_ast::Loc::EMPTY,
            },
            loc,
        ));

        for f in fields {
            let Some(expected) = Self::primitive_typeof_string(f.type_name) else {
                continue;
            };
            let arg = p.new_expr(E::Identifier::init(arg_ref), loc);
            let field_access = p.new_expr(
                E::Dot {
                    target: arg,
                    name: E::Str::new(f.name),
                    name_loc: loc,
                    ..Default::default()
                },
                loc,
            );
            let typeof_field = p.new_expr(
                E::Unary {
                    op: js_ast::OpCode::UnTypeof,
                    value: field_access,
                    flags: Default::default(),
                },
                loc,
            );
            let exp_str = p.new_expr(E::EString::init(expected), loc);
            let mut test = p.new_expr(
                E::Binary {
                    op: js_ast::OpCode::BinStrictNe,
                    left: typeof_field,
                    right: exp_str,
                },
                loc,
            );
            if f.optional {
                let undef = p.new_expr(E::Undefined {}, loc);
                let not_undef = p.new_expr(
                    E::Binary {
                        op: js_ast::OpCode::BinStrictNe,
                        left: field_access,
                        right: undef,
                    },
                    loc,
                );
                let null_e = p.new_expr(E::Null {}, loc);
                let not_null = p.new_expr(
                    E::Binary {
                        op: js_ast::OpCode::BinStrictNe,
                        left: field_access,
                        right: null_e,
                    },
                    loc,
                );
                let present = p.new_expr(
                    E::Binary {
                        op: js_ast::OpCode::BinLogicalAnd,
                        left: not_undef,
                        right: not_null,
                    },
                    loc,
                );
                test = p.new_expr(
                    E::Binary {
                        op: js_ast::OpCode::BinLogicalAnd,
                        left: present,
                        right: test,
                    },
                    loc,
                );
            }
            let msg: &'a [u8] = bun_alloc::arena_format!(in p.arena, "{}.{}: expected {}", std::str::from_utf8(arg_name).unwrap_or(""), std::str::from_utf8(f.name).unwrap_or(""), std::str::from_utf8(f.type_name).unwrap_or(""))
                .into_bump_str()
                .as_bytes();
            let err = Self::make_new_error(p, msg, loc);
            let throw = p.s(S::Throw { value: err }, loc);
            prelude.push(p.s(
                S::If {
                    test: test,
                    yes: throw,
                    no: None,
                    else_loc: bun_ast::Loc::EMPTY,
                },
                loc,
            ));
        }
    }

    pub(crate) fn parse_fn_expr(
        &mut self,
        loc: bun_ast::Loc,
        is_async: bool,
    ) -> Result<Expr, Error> {
        let p = self;
        p.lexer.next()?;
        let is_generator = p.lexer.token == T::TAsterisk;
        if is_generator {
            // p.markSyntaxFeature()
            p.lexer.next()?;
        } else if is_async {
            // p.markLoweredSyntaxFeature(compat.AsyncAwait, asyncRange, compat.Generator)
        }

        let mut name: Option<js_ast::LocRef> = None;

        p.push_scope_for_parse_pass(js_ast::scope::Kind::FunctionArgs, loc);

        // The name is optional
        if p.lexer.token == T::TIdentifier {
            let text = p.lexer.identifier;

            // Don't declare the name "arguments" since it's shadowed and inaccessible
            let name_loc = p.lexer.loc();
            let ref_ = if !text.is_empty() && text != arguments_str {
                p.declare_symbol(js_ast::symbol::Kind::HoistedFunction, name_loc, text)
            } else {
                p.new_symbol(js_ast::symbol::Kind::HoistedFunction, text)
            };
            name = Some(js_ast::LocRef {
                loc: name_loc,
                ref_,
            });

            p.lexer.next()?;
        }

        // Even anonymous functions can have TypeScript type parameters
        if Self::IS_TYPESCRIPT_ENABLED {
            let _ = p.skip_type_script_type_parameters(TypeParameterFlag::ALLOW_CONST_MODIFIER)?;
        }

        let func = p.parse_fn(
            name,
            FnOrArrowDataParse {
                needs_async_loc: loc,
                allow_await: if is_async {
                    AwaitOrYield::AllowExpr
                } else {
                    AwaitOrYield::AllowIdent
                },
                allow_yield: if is_generator {
                    AwaitOrYield::AllowExpr
                } else {
                    AwaitOrYield::AllowIdent
                },
                ..Default::default()
            },
        )?;
        p.fn_or_arrow_data_parse.has_argument_decorators = false;

        p.validate_function_name(&func);
        p.pop_scope();

        Ok(p.new_expr(E::Function { func }, loc))
    }

    // Parabun: `memo NAME(params) { … }` (statement form) →
    //   `const NAME = __parabunMemo(function (params) { … }, arity)`.
    // The function expression is anonymous so recursion resolves through the
    // `const NAME` binding (matching the canonical lowering). The lexer is
    // positioned at the optional `async` / the function name.
    pub fn t_memo(
        &mut self,
        loc: bun_ast::Loc,
        is_async: bool,
        is_export: bool,
    ) -> Result<Stmt, Error> {
        let p = self;
        if is_async {
            p.lexer.next()?;
        }
        if p.lexer.token != T::TIdentifier {
            p.lexer.expect(T::TIdentifier)?;
        }
        let name_loc = p.lexer.loc();
        let name = p.lexer.identifier;
        let binding_ref = p.declare_symbol(js_ast::symbol::Kind::Constant, name_loc, name);
        p.lexer.next()?;
        // Parabun: a `memo` statement can carry TS type parameters —
        // `memo NAME<T extends U>(...)`. Skip them (type-erased) before parsing the
        // function signature, mirroring the normal function-statement path. Without
        // this, `<` is lexed as a less-than operator and the generic list fails
        // ("Expected ; but found extends").
        if Self::IS_TYPESCRIPT_ENABLED {
            let _ = p.skip_type_script_type_parameters(TypeParameterFlag::ALLOW_CONST_MODIFIER)?;
        }
        let fn_loc = name_loc;
        p.push_scope_for_parse_pass(js_ast::scope::Kind::FunctionArgs, fn_loc);
        let func = p.parse_fn(
            None,
            FnOrArrowDataParse {
                needs_async_loc: fn_loc,
                allow_await: if is_async {
                    AwaitOrYield::AllowExpr
                } else {
                    AwaitOrYield::AllowIdent
                },
                allow_yield: AwaitOrYield::AllowIdent,
                ..Default::default()
            },
        )?;
        p.pop_scope();
        // Rest args always route through the nested-map (arity 2) path.
        let arity: f64 = if func.flags.contains(js_ast::flags::Function::HasRestArg) {
            2.0
        } else {
            match func.args.slice().len() {
                0 => 0.0,
                1 => 1.0,
                _ => 2.0,
            }
        };
        let fn_expr = p.new_expr(E::Function { func }, fn_loc);
        let arity_expr = p.new_expr(E::Number::new(arity), loc);
        let memo_call = p.call_runtime(
            loc,
            b"__parabunMemo",
            js_ast::ExprNodeList::from_slice(&[fn_expr, arity_expr]),
        );
        let binding = p.b(js_ast::B::Identifier { r#ref: binding_ref }, name_loc);
        let decl = G::Decl {
            binding,
            value: Some(memo_call),
        };
        p.lexer.expect_or_insert_semicolon()?;
        Ok(p.s(
            S::Local {
                kind: js_ast::s::Kind::KConst,
                decls: G::DeclList::from_arena_slice(&[decl]),
                is_export,
                ..Default::default()
            },
            loc,
        ))
    }

    pub(crate) fn parse_fn_body(
        &mut self,
        data: &mut FnOrArrowDataParse,
    ) -> Result<G::FnBody, Error> {
        let p = self;
        let old_fn_or_arrow_data = p.fn_or_arrow_data_parse.clone();
        let old_allow_in = p.allow_in;
        p.fn_or_arrow_data_parse = data.clone();
        p.allow_in = true;

        let loc = p.lexer.loc();
        let mut pushed_scope_for_function_body = false;
        if p.lexer.token == T::TOpenBrace {
            p.push_scope_for_parse_pass(js_ast::scope::Kind::FunctionBody, p.lexer.loc());
            pushed_scope_for_function_body = true;
        }

        p.lexer.expect(T::TOpenBrace)?;
        let mut opts = ParseStatementOptions {
            allow_directive_prologue: true,
            ..Default::default()
        };
        let stmts = p.parse_stmts_up_to(T::TCloseBrace, &mut opts)?;
        p.save_close_brace_loc(loc);
        p.lexer.next()?;

        if pushed_scope_for_function_body {
            p.pop_scope();
        }

        p.allow_in = old_allow_in;
        p.fn_or_arrow_data_parse = old_fn_or_arrow_data;
        Ok(G::FnBody {
            loc,
            stmts: bun_ast::StoreSlice::new_mut(stmts.into_bump_slice_mut()),
        })
    }

    #[inline]
    fn take_arrow_flags(&mut self) -> Flags::ArrowSet {
        if !self.lexer.has_react_hooks_suppression_before
            && !self.lexer.has_react_hooks_block_suppression
        {
            return Flags::ArrowSet::empty();
        }
        if self.fn_or_arrow_data_parse.is_top_level {
            self.lexer.has_react_hooks_suppression_before = false;
        }
        Flags::Arrow::HasReactHooksSuppression.into()
    }

    pub(crate) fn parse_arrow_body(
        &mut self,
        args: &'a mut [G::Arg],
        data: &mut FnOrArrowDataParse,
        flags: js_ast::expr::EFlags,
    ) -> Result<E::Arrow, Error> {
        let p = self;
        let arrow_loc = p.lexer.loc();

        // Newlines are not allowed before "=>"
        if p.lexer.has_newline_before {
            p.log().add_range_error(
                Some(p.source),
                p.lexer.range(),
                b"Unexpected newline before \"=>\"",
            );
            return Err(crate::Error::SyntaxError);
        }

        p.lexer.expect(T::TEqualsGreaterThan)?;

        for arg in args.iter_mut() {
            let opts = ParseStatementOptions::default();
            p.declare_binding(js_ast::symbol::Kind::Hoisted, &mut arg.binding, &opts);
        }

        // The ability to use "this" and "super()" is inherited by arrow functions
        data.allow_super_call = p.fn_or_arrow_data_parse.allow_super_call;
        data.allow_super_property = p.fn_or_arrow_data_parse.allow_super_property;
        data.is_this_disallowed = p.fn_or_arrow_data_parse.is_this_disallowed;

        let args_slice = bun_ast::StoreSlice::<G::Arg>::new_mut(args);

        if p.lexer.token == T::TOpenBrace {
            let body = p.parse_fn_body(data)?;
            p.after_arrow_body_loc = p.lexer.loc();
            let flags = p.take_arrow_flags();
            return Ok(E::Arrow {
                args: args_slice,
                body,
                flags,
                ..Default::default()
            });
        }

        if let Some(starts) = &mut p.starts_for_parse_only {
            starts
                .arrow_expression_bodies
                .insert(arrow_loc.start, p.lexer.loc().start);
        }
        p.push_scope_for_parse_pass(js_ast::scope::Kind::FunctionBody, arrow_loc);
        // `pop_scope` is called explicitly before each return below.

        let old_fn_or_arrow_data = p.fn_or_arrow_data_parse.clone();

        p.fn_or_arrow_data_parse = data.clone();
        let mut expr = Expr::EMPTY;
        // The body of an arrow function between "?" and ":" is still between them.
        let flags = Self::carried_flags(flags);
        let expr = match p.parse_expr_with_flags(Level::Comma, flags, &mut expr) {
            Ok(()) => expr,
            Err(err) => {
                // The error path returns without restoring fn_or_arrow_data_parse;
                // only the scope pop runs.
                p.pop_scope();
                return Err(err);
            }
        };
        p.fn_or_arrow_data_parse = old_fn_or_arrow_data;

        let ret_stmt = p.s(S::Return { value: Some(expr) }, expr.loc);
        let stmts: &'a mut [Stmt] = p.arena.alloc_slice_copy(&[ret_stmt]);

        p.pop_scope();
        let flags = p.take_arrow_flags();
        Ok(E::Arrow {
            args: args_slice,
            prefer_expr: true,
            body: G::FnBody {
                loc: arrow_loc,
                stmts: bun_ast::StoreSlice::new_mut(stmts),
            },
            flags,
            ..Default::default()
        })
    }
}
