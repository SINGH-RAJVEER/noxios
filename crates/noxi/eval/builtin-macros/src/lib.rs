extern crate proc_macro;

use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::{ToTokens, format_ident, quote, quote_spanned};
use syn::parse::Parse;
use syn::spanned::Spanned;
use syn::{
	Attribute, FnArg, Ident, Item, ItemMod, LitStr, Meta, Pat, PatIdent, PatType, Token, Type,
	parse_macro_input, parse_quote, parse_quote_spanned, parse2,
};

/// Description of a single argument passed to a builtin
struct BuiltinArgument {
	/// The name of the argument, to be used in docstrings and error messages
	name: Ident,

	/// Type of the argument.
	ty: Box<Type>,

	/// Whether the argument should be forced before the underlying builtin
	/// function is called.
	strict: bool,

	/// Propagate catchable values as values to the function, rather than short-circuit returning
	/// them if encountered
	catch: bool,

	/// Span at which the argument was defined.
	span: Span,
}

fn extract_docstring(attrs: &[Attribute]) -> Option<String> {
	// Rust docstrings are transparently written pre-macro expansion into an attribute that looks
	// like:
	//
	// #[doc = "docstring here"]
	//
	// Multi-line docstrings yield multiple attributes in order, which we assemble into a single
	// string below.

	#[allow(dead_code)]
	#[derive(Debug)]
	struct Docstring {
		eq: Token![=],
		doc: LitStr,
	}

	impl Parse for Docstring {
		fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
			Ok(Self {
				eq: input.parse()?,
				doc: input.parse()?,
			})
		}
	}

	attrs
		.iter()
		.filter(|attr| attr.path.get_ident().into_iter().any(|id| id == "doc"))
		.filter_map(|attr| parse2::<Docstring>(attr.tokens.clone()).ok())
		.map(|docstring| docstring.doc.value())
		.reduce(|mut fst, snd| {
			if snd.is_empty() {
				// An empty string represents a spacing newline that was added in the
				// original doc comment.
				fst.push_str("\n\n");
			} else {
				fst.push_str(&snd);
			}

			fst
		})
}

/// Parse arguments to the `builtins` macro itself, such as `#[builtins(state = Rc<State>)]`.
fn parse_module_args(args: TokenStream) -> Option<Type> {
	if args.is_empty() {
		return None;
	}

	let meta: Meta = syn::parse(args).expect("could not parse arguments to `builtins`-attribute");
	let name_value = match meta {
		Meta::NameValue(nv) => nv,
		_ => panic!("arguments to `builtins`-attribute must be of the form `name = value`"),
	};

	if *name_value.path.get_ident().unwrap() != "state" {
		return None;
	}

	if let syn::Lit::Str(type_name) = name_value.lit {
		let state_type: Type =
			syn::parse_str(&type_name.value()).expect("failed to parse builtins state type");
		return Some(state_type);
	}

	panic!("state attribute must be a quoted Rust type");
}

/// Mark the annotated module as a module for defining Nix builtins.
///
/// An optional type definition may be specified as an argument (e.g. `#[builtins(Rc<State>)]`),
/// which will add a parameter to the `builtins` function of that type which is passed to each
/// builtin upon instantiation. Using this, builtins that close over some external state can be
/// written.
///
/// The type of each function is rewritten to receive a `Vec<Value>`, containing each `Value`
/// argument that the function receives. The body of functions is accordingly rewritten to "unwrap"
/// values from this vector and bind them to the correct names, so unless a static error occurs this
/// transformation is mostly invisible to users of the macro.
///
/// A function `fn builtins() -> Vec<Builtin>` will be defined within the annotated module,
/// returning a list of `noxi_eval::Builtin` for each function annotated with the `#[builtin]`
/// attribute within the module. If a `state` type is specified, the `builtins` function will take a
/// value of that type.
///
/// Each invocation of the `#[builtin]` annotation within the module should be passed a string
/// literal for the name of the builtin.
/// A non-async builtin omits `GenCo` and registers a synchronous body as well
/// as a generator fallback for forcing its strict arguments.
/// A `span` parameter after the optional state parameter receives the call's
/// source position on both paths.
///
/// # Examples
/// ```ignore
/// # use noxi_eval;
/// # use noxi_eval_builtin_macros::builtins;
///
/// #[builtins]
/// mod builtins {
///     use noxi_eval::{GenCo, ErrorKind, Value};
///
///     #[builtin("identity")]
///     pub async fn builtin_identity(co: GenCo, x: Value) -> Result<Value, ErrorKind> {
///         Ok(x)
///     }
///
///     // Builtins can request their argument not be forced before being called by annotating the
///     // argument with the `#[lazy]` attribute
///
///     #[builtin("tryEval")]
///     pub async fn builtin_try_eval(co: GenCo, #[lazy] x: Value) -> Result<Value, ErrorKind> {
///         todo!()
///     }
/// }
/// ```
#[proc_macro_attribute]
pub fn builtins(args: TokenStream, item: TokenStream) -> TokenStream {
	let mut module = parse_macro_input!(item as ItemMod);

	// parse the optional state type, which users might want to pass to builtins
	let state_type = parse_module_args(args);

	let (_, items) = match &mut module.content {
		Some(content) => content,
		None => {
			return (quote_spanned!(module.span() =>
				compile_error!("Builtin modules must be defined in-line")
			))
			.into();
		}
	};

	let mut builtins = vec![];
	let mut synchronous_functions = vec![];
	for item in items.iter_mut() {
		if let Item::Fn(f) = item
			&& let Some(builtin_attr_pos) = f
				.attrs
				.iter()
				.position(|attr| attr.path.get_ident().iter().any(|id| *id == "builtin"))
		{
			let builtin_attr = f.attrs.remove(builtin_attr_pos);
			let name: LitStr = match builtin_attr.parse_args() {
				Ok(args) => args,
				Err(err) => return err.into_compile_error().into(),
			};

			let synchronous = f.sig.asyncness.is_none();
			if f.sig.inputs.len() < if synchronous { 1 } else { 2 } {
				return (quote_spanned!(
					f.sig.inputs.span() =>
						compile_error!("Builtin functions must take at least one value argument")
				))
				.into();
			}

			// Inspect the first argument to determine if this function is
			// taking the state parameter.
			// TODO(tazjin): add an evaluator test that covers this
			let mut captures_state = false;
			if let FnArg::Typed(PatType { pat, .. }) = &f.sig.inputs[0]
				&& let Pat::Ident(PatIdent { ident, .. }) = pat.as_ref()
				&& *ident == "state"
			{
				if state_type.is_none() {
					panic!("builtin captures a `state` argument, but no state type was defined");
				}

				captures_state = true;
			}

			let mut rewritten_args = std::mem::take(&mut f.sig.inputs)
				.into_iter()
				.collect::<Vec<_>>();
			let span_arg = if synchronous
				&& matches!(
					rewritten_args.get(usize::from(captures_state)),
					Some(FnArg::Typed(PatType { pat, .. }))
						if matches!(pat.as_ref(), Pat::Ident(PatIdent { ident, .. }) if ident == "span")
				) {
				Some(rewritten_args.remove(usize::from(captures_state)))
			} else {
				None
			};
			if synchronous {
				rewritten_args.insert(
					usize::from(captures_state),
					parse_quote!(co: noxi_eval::generators::GenCo),
				);
				f.sig.asyncness = Some(Default::default());
			}

			// Split out the value arguments from the static arguments.
			let split_idx = if captures_state { 2 } else { 1 };
			let value_args = rewritten_args.split_off(split_idx);

			let builtin_arguments = value_args
				.into_iter()
				.map(|arg| {
					let span = arg.span();
					let mut strict = true;
					let mut catch = false;
					let (name, ty) = match arg {
						FnArg::Receiver(_) => {
							return Err(quote_spanned!(span => {
								compile_error!("unexpected receiver argument in builtin")
							}));
						}
						FnArg::Typed(PatType {
							mut attrs, pat, ty, ..
						}) => {
							attrs.retain(|attr| {
								attr.path.get_ident().into_iter().any(|id| {
									if id == "lazy" {
										strict = false;
										false
									} else if id == "catch" {
										catch = true;
										false
									} else {
										true
									}
								})
							});
							match pat.as_ref() {
								Pat::Ident(PatIdent { ident, .. }) => (ident.clone(), ty.clone()),
								_ => panic!(
									"ignored value parameters must be named, e.g. `_x` and not just `_`"
								),
							}
						}
					};

					if catch && !strict {
						return Err(quote_spanned!(span => {
							compile_error!("Cannot mix both lazy and catch on the same argument")
						}));
					}

					Ok(BuiltinArgument {
						strict,
						catch,
						span,
						name,
						ty,
					})
				})
				.collect::<Result<Vec<BuiltinArgument>, _>>();

			let builtin_arguments = match builtin_arguments {
				Err(err) => return err.into(),

				// reverse argument order, as they are popped from the stack
				// slice in opposite order
				Ok(args) => args,
			};

			// Rewrite the argument to the actual function to take a
			// `Vec<Value>`, which is then destructured into the
			// user-defined values in the function header.
			let sig_span = f.sig.span();
			rewritten_args.push(parse_quote_spanned!(sig_span=> mut values: Vec<Value>));
			f.sig.inputs = rewritten_args.into_iter().collect();

			let checks = argument_checks(&name.value());
			let ordered_checks = !checks.is_empty();
			let sync_name = format_ident!("{}_sync", f.sig.ident);
			if synchronous {
				let mut sync = f.clone();
				sync.sig.ident = sync_name.clone();
				sync.sig.asyncness = None;
				sync.sig.inputs = sync
					.sig
					.inputs
					.into_iter()
					.enumerate()
					.filter_map(|(idx, arg)| (idx != usize::from(captures_state)).then_some(arg))
					.collect();
				if let Some(span_arg) = &span_arg {
					sync.sig
						.inputs
						.insert(usize::from(captures_state), span_arg.clone());
				}
				let bindings = argument_bindings(&builtin_arguments, false);
				let steps = argument_steps(&builtin_arguments, &checks, false);
				let block = &sync.block;
				*sync.block = parse_quote! {{ values.reverse(); #(#bindings)* #(#steps)* #block }};
				synchronous_functions.push(Item::Fn(sync));
			}
			let bindings = argument_bindings(&builtin_arguments, true);
			let steps = argument_steps(&builtin_arguments, &checks, true);
			let span = span_arg.as_ref().map(|_| {
				quote! {
					let span = noxi_eval::generators::request_span(&co).await;
				}
			});
			let block = &f.block;
			*f.block = parse_quote! {{ values.reverse(); #(#bindings)* #span #(#steps)* #block }};

			let fn_name = f.sig.ident.clone();
			let arg_count = builtin_arguments.len();
			let docstring = match extract_docstring(&f.attrs) {
				Some(docs) => quote!(Some(#docs)),
				None => quote!(None),
			};
			let strict = builtin_arguments
				.iter()
				.map(|arg| arg.strict)
				.collect::<Vec<_>>();
			let plan = argument_plan(&builtin_arguments, &checks);
			let constructor = if span_arg.is_some() {
				quote!(noxi_eval::Builtin::new_with_sync_span)
			} else if synchronous {
				quote!(noxi_eval::Builtin::new_with_sync)
			} else {
				quote!(noxi_eval::Builtin::new)
			};

			let checked_sync =
				(synchronous && ordered_checks).then(|| quote!(.with_ordered_argument_checks()));
			if captures_state {
				let sync_state = synchronous.then(|| quote!(let sync_state = state.clone();));
				let sync_args = synchronous.then(|| {
					if span_arg.is_some() {
						quote!(, &[#(#strict),*], move |span, values| #sync_name(sync_state.clone(), span, values))
					} else {
						quote!(, &[#(#strict),*], move |values| #sync_name(sync_state.clone(), values))
					}
				});
				builtins.push(quote_spanned! { builtin_attr.span() => {
					let inner_state = state.clone();
					#sync_state
					#constructor(
						#name,
						#docstring,
						#arg_count,
						move |values| Gen::new(|co| noxi_eval::generators::pin_generator(#fn_name(inner_state.clone(), co, values)))
						#sync_args
					)#checked_sync.with_argument_steps(&[#(#plan),*])
				}});
			} else {
				let sync_args = synchronous.then(|| quote!(, &[#(#strict),*], #sync_name));
				builtins.push(quote_spanned! { builtin_attr.span() => {
					#constructor(
						#name,
						#docstring,
						#arg_count,
						|values| Gen::new(|co| noxi_eval::generators::pin_generator(#fn_name(co, values)))
						#sync_args
					)#checked_sync.with_argument_steps(&[#(#plan),*])
				}});
			}
		}
	}
	items.extend(synchronous_functions);

	if let Some(state_type) = state_type {
		items.push(parse_quote! {
			pub fn builtins(state: #state_type) -> Vec<(&'static str, Value)> {
				vec![#(#builtins),*].into_iter().map(|b| (b.name(), Value::Builtin(b))).collect()
			}
		});
	} else {
		items.push(parse_quote! {
			pub fn builtins() -> Vec<(&'static str, Value)> {
				vec![#(#builtins),*].into_iter().map(|b| (b.name(), Value::Builtin(b))).collect()
			}
		});
	}

	module.into_token_stream().into()
}
/// Bind all arguments before forcing any, so CppNix's check order can differ
/// from the function's parameter order and can depend on another list's size.
fn argument_bindings(
	args: &[BuiltinArgument],
	asynchronous: bool,
) -> Vec<proc_macro2::TokenStream> {
	args.iter().map(|arg| {
		let ident = &arg.name;
		let ty = &arg.ty;
		let mutable = (asynchronous && arg.strict).then(|| quote!(mut));
		quote_spanned! { arg.span =>
			let #mutable #ident: #ty = values.pop().expect("noxi bug: builtin called with incorrect number of arguments");
		}
	}).collect()
}

/// The arguments in the order they are forced: those with checks first.
fn argument_order(args: &[BuiltinArgument], checks: &[ArgumentCheck]) -> Vec<usize> {
	let mut order = Vec::new();
	for index in checks.iter().map(|check| check.index).chain(0..args.len()) {
		if !order.contains(&index) {
			order.push(index);
		}
	}
	order
}

/// The context frame CppNix adds while it forces a checked argument.
fn forcing_hint(check: &ArgumentCheck) -> Option<&'static str> {
	(!matches!(check.expected, "List" | "Attrs")).then_some(check.context)
}

/// The steps of [`argument_steps`] as data, for builtins that run without a
/// generator.
fn argument_plan(
	args: &[BuiltinArgument],
	checks: &[ArgumentCheck],
) -> Vec<proc_macro2::TokenStream> {
	argument_order(args, checks)
		.into_iter()
		.filter(|&index| args.get(index).is_some_and(|arg| arg.strict))
		.map(|index| {
			let arg = &args[index];
			let check = checks
				.iter()
				.find(|check| check.index == index)
				.filter(|_| !arg.catch);
			let option = |value: Option<proc_macro2::TokenStream>| match value {
				Some(value) => quote!(Some(#value)),
				None => quote!(None),
			};
			let hint = option(
				check
					.and_then(forcing_hint)
					.map(|hint| hint.to_token_stream()),
			);
			let expected = option(check.map(|check| {
				let expected = Ident::new(check.expected, arg.span);
				quote!(noxi_eval::builtins::ArgumentType::#expected)
			}));
			let unless_empty = option(
				check
					.and_then(|check| check.unless_empty)
					.map(|index| index.to_token_stream()),
			);
			quote! {
				noxi_eval::builtins::ArgumentStep {
					index: #index,
					hint: #hint,
					check: #expected,
					unless_empty: #unless_empty,
				}
			}
		})
		.collect()
}

/// Force and validate one argument at a time. Checking only after all strict
/// arguments are forced can replace a fatal type error with a later throw.
fn argument_steps(
	args: &[BuiltinArgument],
	checks: &[ArgumentCheck],
	asynchronous: bool,
) -> Vec<proc_macro2::TokenStream> {
	argument_order(args, checks).into_iter().filter_map(|index| {
		let arg = args.get(index)?;
		if !arg.strict { return None; }
		let ident = &arg.name;
		let check = checks.iter().find(|check| check.index == index).filter(|_| !arg.catch);
		let catch = (!arg.catch).then(|| quote!(if #ident.is_catchable() { return Ok(#ident); }));
		let hint = check.and_then(forcing_hint);
		let before = (asynchronous).then(|| hint.map(|hint| quote! {
			noxi_eval::generators::request_builtin_context(&co, vec![noxi_eval::Trace::new(None, #hint)]).await;
		}));
		let force = asynchronous.then(|| quote! {
			#ident = noxi_eval::generators::request_force(&co, #ident).await;
		});
		let after = (asynchronous && hint.is_some()).then(|| quote! {
			noxi_eval::generators::request_builtin_context(&co, Vec::new()).await;
		});
		let validate = check.map(|check| {
			let expected = Ident::new(check.expected, arg.span);
			let context = check.context;
			quote! { noxi_eval::builtins::check_argument(&#ident, noxi_eval::builtins::ArgumentType::#expected, #context)?; }
		});
		// Forcing an evaluated, non-catchable argument cannot fail, so its
		// trace context would be set and cleared without being read. A thunk
		// is forced with its context set and cleared in one request.
		let step = if asynchronous && let Some(hint) = hint {
			quote! {
				#ident = noxi_eval::generators::force_argument_in_context(&co, #ident, None, #hint).await;
				#catch
				#validate
			}
		} else {
			quote! { #before #force #catch #after #validate }
		};
		Some(match check.and_then(|check| check.unless_empty).and_then(|idx| args.get(idx)) {
			Some(list) => {
				let list = &list.name;
				quote! { if !matches!(&#list, noxi_eval::Value::List(list) if list.is_empty()) { #step } }
			}
			None => step,
		})
	}).collect()
}

/// CppNix's checks of builtin arguments: the type each primop forces an
/// argument to before using it, and the trace frame of its type error.
const ARGUMENT_CHECKS: &[(&str, usize, &str, &str)] = &[
	(
		"compareVersions",
		0,
		"StringNoCtx",
		"while evaluating the first argument passed to builtins.compareVersions",
	),
	(
		"compareVersions",
		1,
		"StringNoCtx",
		"while evaluating the second argument passed to builtins.compareVersions",
	),
	(
		"attrNames",
		0,
		"Attrs",
		"while evaluating the argument passed to builtins.attrNames",
	),
	(
		"attrValues",
		0,
		"Attrs",
		"while evaluating the argument passed to builtins.attrValues",
	),
	(
		"derivationStrict",
		0,
		"Attrs",
		"while evaluating the argument passed to builtins.derivationStrict",
	),
	(
		"fromTOML",
		0,
		"StringNoCtx",
		"while evaluating the argument passed to builtins.fromTOML",
	),
	(
		"getContext",
		0,
		"String",
		"while evaluating the argument passed to builtins.getContext",
	),
	(
		"hasContext",
		0,
		"String",
		"while evaluating the argument passed to builtins.hasContext",
	),
	(
		"listToAttrs",
		0,
		"List",
		"while evaluating the argument passed to builtins.listToAttrs",
	),
	(
		"path",
		0,
		"Attrs",
		"while evaluating the argument passed to 'builtins.path'",
	),
	(
		"bitAnd",
		0,
		"Int",
		"while evaluating the first argument passed to builtins.bitAnd",
	),
	(
		"bitOr",
		0,
		"Int",
		"while evaluating the first argument passed to builtins.bitOr",
	),
	(
		"bitXor",
		0,
		"Int",
		"while evaluating the first argument passed to builtins.bitXor",
	),
	(
		"catAttrs",
		0,
		"StringNoCtx",
		"while evaluating the first argument passed to builtins.catAttrs",
	),
	(
		"compareVersions",
		0,
		"StringNoCtx",
		"while evaluating the first argument passed to builtins.compareVersions",
	),
	(
		"concatLists",
		0,
		"List",
		"while evaluating the first argument passed to builtins.concatLists",
	),
	(
		"concatMap",
		0,
		"Function",
		"while evaluating the first argument passed to builtins.concatMap",
	),
	(
		"convertHash",
		0,
		"Attrs",
		"while evaluating the first argument passed to builtins.convertHash",
	),
	(
		"elemAt",
		0,
		"List",
		"while evaluating the first argument passed to 'builtins.elemAt'",
	),
	(
		"filter",
		0,
		"Function",
		"while evaluating the first argument passed to builtins.filter",
	),
	(
		"filterSource",
		0,
		"Function",
		"while evaluating the first argument passed to builtins.filterSource",
	),
	(
		"findFile",
		0,
		"List",
		"while evaluating the first argument passed to builtins.findFile",
	),
	(
		"foldl'",
		0,
		"Function",
		"while evaluating the first argument passed to builtins.foldlStrict",
	),
	(
		"fromJSON",
		0,
		"StringNoCtx",
		"while evaluating the first argument passed to builtins.fromJSON",
	),
	(
		"genericClosure",
		0,
		"Attrs",
		"while evaluating the first argument passed to builtins.genericClosure",
	),
	(
		"genList",
		0,
		"Function",
		"while evaluating the first argument passed to builtins.genList",
	),
	(
		"getAttr",
		0,
		"StringNoCtx",
		"while evaluating the first argument passed to builtins.getAttr",
	),
	(
		"getEnv",
		0,
		"StringNoCtx",
		"while evaluating the first argument passed to builtins.getEnv",
	),
	(
		"groupBy",
		0,
		"Function",
		"while evaluating the first argument passed to builtins.groupBy",
	),
	(
		"hasAttr",
		0,
		"StringNoCtx",
		"while evaluating the first argument passed to builtins.hasAttr",
	),
	(
		"hashFile",
		0,
		"String",
		"while evaluating the first argument passed to builtins.hashFile",
	),
	(
		"hashString",
		0,
		"String",
		"while evaluating the first argument passed to builtins.hashString",
	),
	(
		"head",
		0,
		"List",
		"while evaluating the first argument passed to 'builtins.head'",
	),
	(
		"intersectAttrs",
		0,
		"Attrs",
		"while evaluating the first argument passed to builtins.intersectAttrs",
	),
	(
		"length",
		0,
		"List",
		"while evaluating the first argument passed to builtins.length",
	),
	(
		"map",
		0,
		"Function",
		"while evaluating the first argument passed to builtins.map",
	),
	(
		"match",
		0,
		"StringNoCtx",
		"while evaluating the first argument passed to builtins.match",
	),
	(
		"parseDrvName",
		0,
		"StringNoCtx",
		"while evaluating the first argument passed to builtins.parseDrvName",
	),
	(
		"partition",
		0,
		"Function",
		"while evaluating the first argument passed to builtins.partition",
	),
	(
		"removeAttrs",
		0,
		"Attrs",
		"while evaluating the first argument passed to builtins.removeAttrs",
	),
	(
		"replaceStrings",
		0,
		"List",
		"while evaluating the first argument passed to builtins.replaceStrings",
	),
	(
		"replaceStrings",
		2,
		"String",
		"while evaluating the third argument passed to builtins.replaceStrings",
	),
	(
		"sort",
		0,
		"Function",
		"while evaluating the first argument passed to builtins.sort",
	),
	(
		"split",
		0,
		"StringNoCtx",
		"while evaluating the first argument passed to builtins.split",
	),
	(
		"splitVersion",
		0,
		"StringNoCtx",
		"while evaluating the first argument passed to builtins.splitVersion",
	),
	(
		"tail",
		0,
		"List",
		"while evaluating the first argument passed to 'builtins.tail'",
	),
	(
		"toFile",
		0,
		"StringNoCtx",
		"while evaluating the first argument passed to builtins.toFile",
	),
	(
		"zipAttrsWith",
		0,
		"Function",
		"while evaluating the first argument passed to builtins.zipAttrsWith",
	),
	(
		"warn",
		0,
		"String",
		"while evaluating the first argument; the message passed to builtins.warn",
	),
	(
		"appendContext",
		0,
		"String",
		"while evaluating the first argument passed to builtins.appendContext",
	),
	(
		"appendContext",
		1,
		"Attrs",
		"while evaluating the second argument passed to builtins.appendContext",
	),
	(
		"bitAnd",
		1,
		"Int",
		"while evaluating the second argument passed to builtins.bitAnd",
	),
	(
		"bitOr",
		1,
		"Int",
		"while evaluating the second argument passed to builtins.bitOr",
	),
	(
		"bitXor",
		1,
		"Int",
		"while evaluating the second argument passed to builtins.bitXor",
	),
	(
		"catAttrs",
		1,
		"List",
		"while evaluating the second argument passed to builtins.catAttrs",
	),
	(
		"concatMap",
		1,
		"List",
		"while evaluating the second argument passed to builtins.concatMap",
	),
	(
		"elem",
		1,
		"List",
		"while evaluating the second argument passed to builtins.elem",
	),
	(
		"elemAt",
		1,
		"Int",
		"while evaluating the second argument passed to 'builtins.elemAt'",
	),
	(
		"filter",
		1,
		"List",
		"while evaluating the second argument passed to builtins.filter",
	),
	(
		"findFile",
		1,
		"StringNoCtx",
		"while evaluating the second argument passed to builtins.findFile",
	),
	(
		"genList",
		1,
		"Int",
		"while evaluating the second argument passed to builtins.genList",
	),
	(
		"getAttr",
		1,
		"Attrs",
		"while evaluating the second argument passed to builtins.getAttr",
	),
	(
		"groupBy",
		1,
		"List",
		"while evaluating the second argument passed to builtins.groupBy",
	),
	(
		"hasAttr",
		1,
		"Attrs",
		"while evaluating the second argument passed to builtins.hasAttr",
	),
	(
		"hashString",
		1,
		"String",
		"while evaluating the second argument passed to builtins.hashString",
	),
	(
		"intersectAttrs",
		1,
		"Attrs",
		"while evaluating the second argument passed to builtins.intersectAttrs",
	),
	(
		"map",
		1,
		"List",
		"while evaluating the second argument passed to builtins.map",
	),
	(
		"mapAttrs",
		1,
		"Attrs",
		"while evaluating the second argument passed to builtins.mapAttrs",
	),
	(
		"match",
		1,
		"String",
		"while evaluating the second argument passed to builtins.match",
	),
	(
		"partition",
		1,
		"List",
		"while evaluating the second argument passed to builtins.partition",
	),
	(
		"removeAttrs",
		1,
		"List",
		"while evaluating the second argument passed to builtins.removeAttrs",
	),
	(
		"replaceStrings",
		1,
		"List",
		"while evaluating the second argument passed to builtins.replaceStrings",
	),
	(
		"sort",
		1,
		"List",
		"while evaluating the second argument passed to builtins.sort",
	),
	(
		"split",
		1,
		"String",
		"while evaluating the second argument passed to builtins.split",
	),
	(
		"toFile",
		1,
		"String",
		"while evaluating the second argument passed to builtins.toFile",
	),
	(
		"unsafeGetAttrPos",
		0,
		"StringNoCtx",
		"while evaluating the first argument passed to builtins.unsafeGetAttrPos",
	),
	(
		"unsafeGetAttrPos",
		1,
		"Attrs",
		"while evaluating the second argument passed to builtins.unsafeGetAttrPos",
	),
	(
		"zipAttrsWith",
		1,
		"List",
		"while evaluating the second argument passed to builtins.zipAttrsWith",
	),
	(
		"foldl'",
		2,
		"List",
		"while evaluating the third argument passed to builtins.foldlStrict",
	),
	(
		"all",
		0,
		"Function",
		"while evaluating the first argument passed to builtins.all",
	),
	(
		"all",
		1,
		"List",
		"while evaluating the second argument passed to builtins.all",
	),
	(
		"any",
		0,
		"Function",
		"while evaluating the first argument passed to builtins.any",
	),
	(
		"any",
		1,
		"List",
		"while evaluating the second argument passed to builtins.any",
	),
	(
		"ceil",
		0,
		"Float",
		"while evaluating the first argument passed to builtins.ceil",
	),
	(
		"floor",
		0,
		"Float",
		"while evaluating the first argument passed to builtins.floor",
	),
	(
		"concatStringsSep",
		0,
		"String",
		"while evaluating the first argument (the separator string) passed to builtins.concatStringsSep",
	),
	(
		"concatStringsSep",
		1,
		"List",
		"while evaluating the second argument (the list of strings to concat) passed to builtins.concatStringsSep",
	),
	(
		"substring",
		0,
		"Int",
		"while evaluating the first argument (the start offset) passed to builtins.substring",
	),
	(
		"substring",
		1,
		"Int",
		"while evaluating the second argument (the substring length) passed to builtins.substring",
	),
];

/// A check of a builtin argument: its index, the `ArgumentType`, the trace
/// frame, and the index of a list argument whose emptiness skips it.
struct ArgumentCheck {
	index: usize,
	expected: &'static str,
	context: &'static str,
	unless_empty: Option<usize>,
}

/// The checks of `builtin`'s arguments, in the order CppNix makes them.
fn argument_checks(builtin: &str) -> Vec<ArgumentCheck> {
	let mut checks: Vec<ArgumentCheck> = ARGUMENT_CHECKS
		.iter()
		.filter(|(name, ..)| *name == builtin)
		.map(|&(_, index, expected, context)| ArgumentCheck {
			index,
			expected,
			context,
			unless_empty: None,
		})
		.collect();
	checks.sort_by_key(|check| check.index);
	match builtin {
		// The list is checked first, and the function only if it is not
		// empty.
		"map" | "filter" | "sort" => {
			checks.reverse();
			checks[1].unless_empty = Some(1);
		}
		// The second argument is checked first.
		"genList" | "elemAt" => checks.reverse(),
		_ => {}
	}
	checks
}
