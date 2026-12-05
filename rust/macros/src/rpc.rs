#![allow(clippy::option_if_let_else, reason = "darling (lol)")]
//! Trait-based Minted RPC attribute macro.
//!
//! ```ignore
//! #[rpc(server, client, namespace = "player")]
//! pub trait PlayerApi {
//!     #[rpc(name = "get", aliases("fetch"))]
//!     async fn get_player(&self, id: u64) -> RpcResult<Player>;
//!
//!     #[rpc(notification)]
//!     async fn ping(&self, ctx: &RpcContext, nonce: u64) -> RpcResult<()>;
//! }
//!
//! impl PlayerApi for GameState {
//!     async fn get_player(&self, id: u64) -> RpcResult<Player> { /* ... */ }
//!     async fn ping(&self, ctx: &RpcContext, nonce: u64) -> RpcResult<()> { /* ... */ }
//! }
//!
//! let service: std::sync::Arc<GameState> = /* ... */;
//! player_api_rpc::register(&mut router, service); // router: RpcRouter
//! use player_api_rpc::Client as _;
//! let player = peer.get_player(id).await?;
//! ```
//!
//! `#[rpc]` is applied to a trait and selected methods. The original trait is
//! emitted with RPC methods expressed as `fn -> impl Future + Send`, so an
//! ordinary `async fn` implementation works, while handler futures stay Send.
//! Each registration takes an `Arc` of a service implementing the trait.
//! The router is type-erased and can mix unrelated service types.

use std::collections::HashSet;

use darling::{FromMeta, ast::NestedMeta};
use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::{format_ident, quote};
use syn::{
	Attribute, FnArg, GenericArgument, Ident, ItemTrait, LitStr, Meta, Pat, PathArguments, ReturnType, Safety,
	TraitItem, TraitItemFn, Type, parse::Parser,
};

use crate::minted_path;

#[derive(Debug, Default, FromMeta)]
struct TraitOptions
{
	#[darling(default)]
	client:              bool,
	#[darling(default)]
	server:              bool,
	namespace:           Option<LitStr>,
	namespace_separator: Option<LitStr>,
}

impl TraitOptions
{
	fn parse(attrs: TokenStream2) -> syn::Result<Self>
	{
		let metas = NestedMeta::parse_meta_list(attrs).map_err(|err| syn::Error::new(err.span(), err.to_string()))?;
		let mut options = Self::from_list(&metas).map_err(|err| syn::Error::new(err.span(), err.to_string()))?;
		if !options.client && !options.server
		{
			options.client = true;
			options.server = true;
		}
		Ok(options)
	}

	fn separator(&self) -> syn::Result<String>
	{
		let sep = self
			.namespace_separator
			.as_ref()
			.map_or_else(|| ".".to_owned(), LitStr::value);
		if sep.is_empty()
		{
			return Err(syn::Error::new(
				Span::call_site(),
				"`namespace_separator` cannot be empty",
			));
		}
		Ok(sep)
	}

	fn wire_names(&self, method: &Ident, options: &MethodOptions) -> syn::Result<(LitStr, Vec<LitStr>)>
	{
		let sep = self.separator()?;
		let namespace = self.namespace.as_ref().map_or_default(LitStr::value);
		let namespace = namespace
			.trim_start_matches(sep.as_str())
			.trim_end_matches(sep.as_str());
		let qualify = |leaf: &str| -> String {
			if namespace.is_empty()
			{
				leaf.to_owned()
			}
			else
			{
				format!("{namespace}{sep}{leaf}")
			}
		};

		let leaf = options
			.name
			.as_ref()
			.map_or_else(|| method.to_string().trim_start_matches("r#").to_owned(), LitStr::value);
		if leaf.is_empty()
		{
			return Err(syn::Error::new_spanned(method, "RPC method name cannot be empty"));
		}
		let primary = LitStr::new(&qualify(&leaf), method.span());
		let mut known = HashSet::from([primary.value()]);
		let mut aliases = Vec::new();
		for alias in &options.aliases
		{
			if alias.value().is_empty()
			{
				return Err(syn::Error::new_spanned(alias, "RPC alias cannot be empty"));
			}
			let full = qualify(&alias.value());
			if !known.insert(full.clone())
			{
				return Err(syn::Error::new_spanned(alias, "duplicate RPC name or alias"));
			}
			aliases.push(LitStr::new(&full, alias.span()));
		}
		Ok((primary, aliases))
	}
}

#[derive(Debug, Default, FromMeta)]
struct MethodOptions
{
	name:         Option<LitStr>,
	#[darling(default)]
	notification: bool,
	#[darling(default, with = parse_aliases)]
	aliases:      Vec<LitStr>,
	#[darling(with = parse_client_name)]
	client_name:  Option<Ident>,
	#[darling(default)]
	exclude:      bool,
}

impl MethodOptions
{
	fn parse(attr: &Attribute) -> syn::Result<Self>
	{
		let metas = match &attr.meta
		{
			Meta::Path(_) => Vec::new(),
			Meta::List(list) => NestedMeta::parse_meta_list(list.tokens.clone())
				.map_err(|err| syn::Error::new(err.span(), err.to_string()))?,
			Meta::NameValue(_) =>
			{
				return Err(syn::Error::new_spanned(attr, "expected `#[rpc(...)]`"));
			}
		};
		Self::from_list(&metas).map_err(|err| syn::Error::new(err.span(), err.to_string()))
	}
}

fn parse_client_name(meta: &Meta) -> darling::Result<Option<Ident>>
{
	let name = LitStr::from_meta(meta)?;
	let ident = syn::parse_str::<Ident>(&name.value())
		.map_err(|err| darling::Error::custom(err.to_string()).with_span(&name))?;
	Ok(Some(ident))
}

fn parse_aliases(meta: &Meta) -> darling::Result<Vec<LitStr>>
{
	match meta
	{
		Meta::List(list) =>
		{
			let aliases = syn::punctuated::Punctuated::<LitStr, syn::Token![,]>::parse_terminated
				.parse2(list.tokens.clone())
				.map_err(|err| darling::Error::custom(err.to_string()).with_span(list))?;
			Ok(aliases.into_iter().collect())
		}
		Meta::NameValue(value) =>
		{
			let syn::Expr::Array(array) = &value.value
			else
			{
				return Err(
					darling::Error::custom("`aliases` expects a string array or aliases(\"...\")")
						.with_span(&value.value),
				);
			};
			array
				.elems
				.iter()
				.map(|expr| match expr
				{
					syn::Expr::Lit(syn::ExprLit {
						lit: syn::Lit::Str(s), ..
					}) => Ok(s.clone()),
					_ => Err(darling::Error::custom("`aliases` expects string literals").with_span(expr)),
				})
				.collect()
		}
		_ => Err(darling::Error::unsupported_format("aliases")),
	}
}

#[derive(Clone)]
struct Parameter
{
	name: Ident,
	ty:   Type,
}

struct Analyzed
{
	context:     bool,
	params:      Vec<Parameter>,
	result_type: Type,
}

fn require_ident(pat: &Pat) -> syn::Result<Ident>
{
	match pat
	{
		Pat::Ident(ident) if ident.by_ref.is_none() && ident.subpat.is_none() => Ok(ident.ident.clone()),
		_ => Err(syn::Error::new_spanned(
			pat,
			"RPC parameters must be simple named arguments",
		)),
	}
}

fn shared_ref(ty: &Type) -> Option<&Type>
{
	match ty
	{
		Type::Reference(reference) if reference.mutability.is_none() => Some(&reference.elem),
		_ => None,
	}
}

fn type_is(ty: &Type, name: &str) -> bool
{
	matches!(ty, Type::Path(path) if path.path.segments.last().is_some_and(|seg| seg.ident == name))
}

fn result_type(return_type: &ReturnType) -> syn::Result<Type>
{
	let ReturnType::Type(_, full_type) = return_type
	else
	{
		return Err(syn::Error::new_spanned(
			return_type,
			"RPC methods must return `RpcResult<T>`",
		));
	};
	let Type::Path(path) = full_type.as_ref()
	else
	{
		return Err(syn::Error::new_spanned(full_type, "expected `RpcResult<T>`"));
	};
	let Some(segment) = path.path.segments.last()
	else
	{
		return Err(syn::Error::new_spanned(full_type, "expected `RpcResult<T>`"));
	};
	if segment.ident != "RpcResult"
	{
		return Err(syn::Error::new_spanned(full_type, "expected `RpcResult<T>`"));
	}
	match &segment.arguments
	{
		PathArguments::None =>
		{
			let minted = minted_path();
			Ok(syn::parse_quote!(#minted::Value))
		}
		PathArguments::AngleBracketed(args) if args.args.len() == 1 =>
		{
			if let GenericArgument::Type(ty) = args.args.first().expect("len checked")
			{
				Ok(ty.clone())
			}
			else
			{
				Err(syn::Error::new_spanned(args, "expected one result type"))
			}
		}
		_ => Err(syn::Error::new_spanned(full_type, "expected `RpcResult<T>`")),
	}
}

fn analyze(method: &TraitItemFn, options: &MethodOptions) -> syn::Result<Analyzed>
{
	let sig = &method.sig;
	if sig.asyncness.is_none()
	{
		return Err(syn::Error::new_spanned(sig, "`#[rpc]` requires an async method"));
	}
	if sig.constness.is_some() ||
		matches!(sig.safety, Safety::Unsafe(..)) ||
		sig.abi.is_some() ||
		sig.variadic.is_some()
	{
		return Err(syn::Error::new_spanned(sig, "unsupported RPC method qualifier"));
	}
	if !sig.generics.params.is_empty() || sig.generics.where_clause.is_some()
	{
		return Err(syn::Error::new_spanned(
			&sig.generics,
			"generic RPC methods are unsupported",
		));
	}
	if method.default.is_some()
	{
		return Err(syn::Error::new_spanned(
			method,
			"RPC methods must not have default implementations",
		));
	}
	let Some(FnArg::Receiver(receiver)) = sig.inputs.first()
	else
	{
		return Err(syn::Error::new_spanned(sig, "RPC methods must have a `&self` receiver"));
	};
	if !matches!(receiver.kind, syn::ReceiverKind::Reference(_, None, None)) || receiver.mutability.is_some()
	{
		return Err(syn::Error::new_spanned(receiver, "RPC methods must take &self"));
	}

	let returned = result_type(&sig.output)?;
	if options.notification && !matches!(&returned, Type::Tuple(tuple) if tuple.elems.is_empty())
	{
		return Err(syn::Error::new_spanned(
			&sig.output,
			"RPC notifications must return `RpcResult<()>`",
		));
	}

	let mut context = false;
	let mut seen_wire = false;
	let mut params = Vec::new();
	for input in sig.inputs.iter().skip(1)
	{
		let FnArg::Typed(arg) = input
		else
		{
			return Err(syn::Error::new_spanned(input, "duplicate `self` receiver"));
		};
		let name = require_ident(&arg.pat)?;
		let ty = (*arg.ty).clone();
		if shared_ref(&ty).is_some_and(|inner| type_is(inner, "RpcContext"))
		{
			if context || seen_wire
			{
				return Err(syn::Error::new_spanned(
					name,
					"a context parameter must appear once, before wire parameters",
				));
			}
			context = true;
		}
		else
		{
			seen_wire = true;
			if matches!(ty, Type::Reference(_))
			{
				return Err(syn::Error::new_spanned(
					ty,
					"wire parameters must be owned types, not references",
				));
			}
			if name.to_string().starts_with("__rpc_")
			{
				return Err(syn::Error::new_spanned(
					name,
					"parameter names starting with `__rpc_` are reserved",
				));
			}
			params.push(Parameter { name, ty });
		}
	}
	Ok(Analyzed {
		context,
		params,
		result_type: returned,
	})
}

/// Syntactic recognition; type aliases and deeply qualified paths use Serde.
#[derive(Clone, Copy)]
enum Conversion
{
	Value,
	Values,
	Unit,
	Serde,
}

fn conversion(ty: &Type) -> Conversion
{
	if matches!(ty, Type::Tuple(tuple) if tuple.elems.is_empty())
	{
		return Conversion::Unit;
	}
	let Type::Path(path) = ty
	else
	{
		return Conversion::Serde;
	};
	if path.qself.is_some()
	{
		return Conversion::Serde;
	}
	let segments: Vec<_> = path.path.segments.iter().collect();
	let last = match segments.as_slice()
	{
		[last] => last,
		[prefix, last] if prefix.ident == "minted" || prefix.ident == "crate" => last,
		_ => return Conversion::Serde,
	};
	if !matches!(last.arguments, PathArguments::None)
	{
		return Conversion::Serde;
	}
	if last.ident == "Value"
	{
		Conversion::Value
	}
	else if last.ident == "Values"
	{
		Conversion::Values
	}
	else
	{
		Conversion::Serde
	}
}

fn title_case(name: &Ident) -> String
{
	name.to_string()
		.trim_start_matches("r#")
		.split('_')
		.filter(|part| !part.is_empty())
		.map(|part| {
			let mut chars = part.chars();
			let Some(first) = chars.next()
			else
			{
				return String::new();
			};
			first.to_uppercase().chain(chars).collect::<String>()
		})
		.collect()
}

fn snake_case(name: &Ident) -> String
{
	let source = name.to_string();
	let chars: Vec<char> = source.trim_start_matches("r#").chars().collect();
	let mut result = String::new();
	for (i, &c) in chars.iter().enumerate()
	{
		if c.is_uppercase() &&
			i > 0 &&
			chars[i - 1] != '_' &&
			(chars[i - 1].is_lowercase() ||
				chars[i - 1].is_numeric() ||
				chars.get(i + 1).is_some_and(|next| next.is_lowercase()) && chars[i - 1].is_uppercase())
		{
			result.push('_');
		}
		result.extend(c.to_lowercase());
	}
	result
}

fn cfg_attrs(attrs: &[Attribute]) -> Vec<&Attribute>
{
	attrs
		.iter()
		.filter(|attr| attr.path().is_ident("cfg") || attr.path().is_ident("cfg_attr"))
		.collect()
}

/// Entry point for `#[proc_macro_attribute] pub fn rpc(...)` in lib.rs.
pub fn derive(attrs: TokenStream, item: TokenStream) -> syn::Result<TokenStream2>
{
	let options = TraitOptions::parse(attrs.into())?;
	expand(syn::parse::<ItemTrait>(item)?, options)
}

fn expand(mut trait_item: ItemTrait, options: TraitOptions) -> syn::Result<TokenStream2>
{
	if !trait_item.generics.params.is_empty() || trait_item.generics.where_clause.is_some()
	{
		return Err(syn::Error::new_spanned(
			&trait_item.generics,
			"generic RPC traits are unsupported",
		));
	}

	let minted = minted_path();
	let trait_name = trait_item.ident.clone();
	let module_name = format_ident!("{}", snake_case(&trait_name));
	let visibility = &trait_item.vis;
	let trait_cfg = cfg_attrs(&trait_item.attrs);

	let mut server_handlers = Vec::<TokenStream2>::new();
	let mut register_statements = Vec::<TokenStream2>::new();
	let mut client_functions = Vec::<TokenStream2>::new();
	let mut client_methods = Vec::<TokenStream2>::new();
	let mut peer_impls = Vec::<TokenStream2>::new();
	let mut context_impls = Vec::<TokenStream2>::new();
	let mut wire_names = HashSet::new();
	let mut generated_names = HashSet::new();
	let mut handler_names = HashSet::new();
	let mut method_count = 0usize;

	for item in &mut trait_item.items
	{
		let TraitItem::Fn(method) = item
		else
		{
			continue;
		};
		let mut rpc_attr = None;
		let mut attrs = Vec::new();
		for attr in std::mem::take(&mut method.attrs)
		{
			if attr.path().is_ident("rpc")
			{
				if rpc_attr.is_some()
				{
					return Err(syn::Error::new_spanned(attr, "duplicate `#[rpc]` attribute"));
				}
				rpc_attr = Some(attr);
			}
			else
			{
				attrs.push(attr);
			}
		}
		method.attrs = attrs;
		let method_opts = match &rpc_attr
		{
			Some(attr) => MethodOptions::parse(attr)?,
			None => MethodOptions::default(),
		};

		if method_opts.exclude
		{
			if method_opts.name.is_some() ||
				method_opts.notification ||
				!method_opts.aliases.is_empty() ||
				method_opts.client_name.is_some()
			{
				return Err(syn::Error::new_spanned(
					&method.sig,
					"`exclude` cannot be combined with other RPC options",
				));
			}

			continue;
		}

		method_count += 1;
		let info = analyze(method, &method_opts)?;
		if !options.server && !method_opts.aliases.is_empty()
		{
			return Err(syn::Error::new_spanned(&rpc_attr, "`aliases` requires `server`"));
		}
		if !options.client && method_opts.client_name.is_some()
		{
			return Err(syn::Error::new_spanned(&rpc_attr, "`client_name` requires `client`"));
		}

		let method_name = method.sig.ident.clone();
		let (wire_name, aliases) = options.wire_names(&method_name, &method_opts)?;
		for wire in std::iter::once(&wire_name).chain(aliases.iter())
		{
			if !wire_names.insert(wire.value())
			{
				return Err(syn::Error::new_spanned(
					wire,
					format!("duplicate RPC method name or alias `{}`", wire.value()),
				));
			}
		}
		let handler_name = format_ident!("{}RpcHandler", title_case(&method_name));
		if options.server && !handler_names.insert(handler_name.to_string())
		{
			return Err(syn::Error::new_spanned(
				&method_name,
				"two RPC methods would generate the same handler type",
			));
		}
		let client_name = method_opts
			.client_name
			.clone()
			.unwrap_or_else(|| format_ident!("{}_client", method_name));
		let context_client_name = format_ident!("{}_context_client", method_name);
		let mcfg = cfg_attrs(&method.attrs);
		let returned = &info.result_type;
		let count = info.params.len();
		let names: Vec<_> = info.params.iter().map(|param| &param.name).collect();
		let types: Vec<_> = info.params.iter().map(|param| &param.ty).collect();
		let server_args: Vec<_> = std::iter::once(quote!(__rpc_context))
			.filter(|_| info.context)
			.chain(names.iter().map(|name| quote!(#name)))
			.collect();

		// Replace the public async method declaration with a Send-returning RPITIT
		// signature. Users still implement it with ordinary `async fn` syntax.
		let full_return = match &method.sig.output
		{
			ReturnType::Type(_, full) => full.as_ref().clone(),
			ReturnType::Default => unreachable!("validated by analyze"),
		};
		method.sig.asyncness = None;
		method.sig.output = syn::parse_quote!(
			-> impl ::core::future::Future<Output = #full_return> + ::core::marker::Send
		);

		let decode_args: Vec<_> = names
			.iter()
			.zip(types.iter())
			.enumerate()
			.map(|(index, (name, ty))| {
				let value = quote!(__rpc_args[#index].clone());
				let decoded = match conversion(ty)
				{
					Conversion::Value => value,
					Conversion::Values => quote! {
						match #value {
							#minted::Value::Object(fields) => fields,
							_ => return Err(#minted::rpc::RpcError::invalid_params(
								concat!("expected object for argument `", stringify!(#name), "`")
							)),
						}
					},
					Conversion::Unit => quote! {
						match #value {
							#minted::Value::Null => (),
							_ => return Err(#minted::rpc::RpcError::invalid_params(
								concat!("expected null for argument `", stringify!(#name), "`")
							)),
						}
					},
					Conversion::Serde => quote! {
						#minted::from_value(#value).map_err(|error| {
							#minted::rpc::RpcError::invalid_params(format!(
								"invalid argument `{}`: {}", stringify!(#name), error
							))
						})?
					},
				};
				quote!(let #name: #ty = #decoded;)
			})
			.collect();

		let encode_args: Vec<_> = names
			.iter()
			.zip(types.iter())
			.map(|(name, ty)| match conversion(ty)
			{
				Conversion::Value => quote!(#name),
				Conversion::Values => quote!(#minted::Value::Object(#name)),
				Conversion::Unit => quote!(#minted::Value::Null),
				Conversion::Serde => quote! {
					#minted::to_value_named(&#name).map_err(|error| {
						#minted::rpc::RpcCallError::Protocol(
							#minted::rpc::RpcProtocolError::Encode(error.to_string())
						)
					})?
				},
			})
			.collect();

		let encode_result = match conversion(returned)
		{
			Conversion::Value => quote!(__rpc_result),
			Conversion::Values => quote!(#minted::Value::Object(__rpc_result)),
			Conversion::Unit => quote!({ let _ = __rpc_result; #minted::Value::Null }),
			Conversion::Serde => quote! {
				#minted::to_value_named(&__rpc_result).map_err(|_error| {
					// Do not leak internal serialization details to remote peers.
					#minted::rpc::RpcError::internal()
				})?
			},
		};

		let decode_result = match conversion(returned)
		{
			Conversion::Value => quote!(Ok(__rpc_reply)),
			Conversion::Values => quote! {
				match __rpc_reply {
					#minted::Value::Object(fields) => Ok(fields),
					_ => Err(#minted::rpc::RpcCallError::Protocol(
						#minted::rpc::RpcProtocolError::Decode(
							format!("expected object in response to `{}`", #wire_name)
						)
					)),
				}
			},
			Conversion::Unit => quote! {
				match __rpc_reply {
					#minted::Value::Null => Ok(()),
					_ => Err(#minted::rpc::RpcCallError::Protocol(
						#minted::rpc::RpcProtocolError::Decode(
							format!("expected null in response to `{}`", #wire_name)
						)
					)),
				}
			},
			Conversion::Serde => quote! {
				#minted::from_value(__rpc_reply).map_err(|error| {
					#minted::rpc::RpcCallError::Protocol(
						#minted::rpc::RpcProtocolError::Decode(format!(
							"invalid reply from `{}`: {}", #wire_name, error
						))
					)
				})
			},
		};

		if options.server
		{
			server_handlers.push(quote! {
				#(#mcfg)*
				struct #handler_name<__RpcService> {
					name: &'static str,
					service: ::std::sync::Arc<__RpcService>,
				}

				#(#mcfg)*
				#[#minted::rpc::async_trait]
				impl<__RpcService> #minted::rpc::RpcHandler for #handler_name<__RpcService>
				where
					__RpcService: super::#trait_name + ::core::marker::Send
						+ ::core::marker::Sync + 'static,
				{
					fn name(&self) -> &'static str { self.name }

					async fn handle(
						&self,
						__rpc_context: &#minted::rpc::RpcContext,
						__rpc_params: &#minted::Value,
					) -> #minted::rpc::RpcResult {
						let _ = __rpc_context;
						let #minted::Value::List(__rpc_args) = __rpc_params else {
							return Err(#minted::rpc::RpcError::invalid_params(
								"expected positional parameter list"
							));
						};
						if __rpc_args.len() != #count {
							return Err(#minted::rpc::RpcError::invalid_params(format!(
								"expected {} arguments, received {}", #count, __rpc_args.len()
							)));
						}
						#(#decode_args)*
						let __rpc_result = super::#trait_name::#method_name(
							self.service.as_ref(), #(#server_args),*
						).await?;
						Ok(#encode_result)
					}
				}
			});
			register_statements.push(quote! {
				#(#mcfg)*
				{
					__rpc_router.register(#handler_name {
						name: #wire_name,
						service: ::std::sync::Arc::clone(&__rpc_service),
					});
					#(__rpc_router.register(#handler_name {
						name: #aliases,
						service: ::std::sync::Arc::clone(&__rpc_service),
					});)*
				}
			});
		}

		if options.client
		{
			for generated in [&client_name, &context_client_name]
			{
				if !generated_names.insert(generated.to_string())
				{
					return Err(syn::Error::new_spanned(
						generated,
						"duplicate generated client function name",
					));
				}
			}
			let client_return = if method_opts.notification
			{
				quote!(#minted::rpc::RpcCallResult<()>)
			}
			else
			{
				quote!(#minted::rpc::RpcCallResult<#returned>)
			};
			let invoke = if method_opts.notification
			{
				quote!(__rpc_peer.notify(#wire_name, __rpc_params).await)
			}
			else
			{
				quote! {
					let __rpc_reply = __rpc_peer.call(#wire_name, __rpc_params).await?;
					#decode_result
				}
			};
			client_functions.push(quote! {
				#(#mcfg)*
				pub async fn #client_name(
					__rpc_peer: &#minted::rpc::RpcPeer,
					#(#names: #types),*
				) -> #client_return {
					let __rpc_params = #minted::Value::List(::std::vec![#(#encode_args),*]);
					#invoke
				}

				#(#mcfg)*
				pub async fn #context_client_name(
					__rpc_context: &#minted::rpc::RpcContext,
					#(#names: #types),*
				) -> #client_return {
					let __rpc_peer = __rpc_context.peer()?;
					#client_name(&__rpc_peer, #(#names),*).await
				}
			});
			client_methods.push(quote! {
				#(#mcfg)*
				async fn #method_name(&self, #(#names: #types),*) -> #client_return;
			});
			peer_impls.push(quote! {
				#(#mcfg)*
				async fn #method_name(&self, #(#names: #types),*) -> #client_return {
					#client_name(self, #(#names),*).await
				}
			});
			context_impls.push(quote! {
				#(#mcfg)*
				async fn #method_name(&self, #(#names: #types),*) -> #client_return {
					#context_client_name(self, #(#names),*).await
				}
			});
		}
	}

	if method_count == 0
	{
		return Err(syn::Error::new_spanned(
			&trait_name,
			"RPC trait must contain at least one non-excluded RPC method",
		));
	}

	let register_api = if options.server
	{
		quote! {
			/// Register all RPC methods (including aliases) using the given service.
			pub fn register<__RpcService>(
				__rpc_router: &mut #minted::rpc::RpcRouter,
				__rpc_service: ::std::sync::Arc<__RpcService>,
			)
			where
				__RpcService: super::#trait_name + ::core::marker::Send
					+ ::core::marker::Sync + 'static,
			{
				#(#register_statements)*
			}
		}
	}
	else
	{
		quote!()
	};

	let client_api = if options.client
	{
		quote! {
			/// Typed calls on an RpcPeer or RpcContext. Import this trait to
			/// call RPCs using method syntax, e.g. `peer.get_player(id).await`.
			#[allow(async_fn_in_trait)]
			pub trait Client {
				#(#client_methods)*
			}

			impl Client for #minted::rpc::RpcPeer {
				#(#peer_impls)*
			}
			impl Client for #minted::rpc::RpcContext {
				#(#context_impls)*
			}
		}
	}
	else
	{
		quote!()
	};

	let client_use = if options.client
	{
		quote!(pub use self::#module_name::Client as _;)
	}
	else
	{
		quote!()
	};
	Ok(quote! {
		#trait_item

		#(#trait_cfg)*
		#visibility mod #module_name {
			#[allow(unused_imports, reason = "generated code")]
			use super::*;

			#(#server_handlers)*
			#register_api
			#(#client_functions)*
			#client_api
		}
		#client_use
	})
}

#[cfg(test)]
mod tests
{
	use super::*;

	fn expand_source(attrs: TokenStream2, source: TokenStream2) -> syn::Result<TokenStream2>
	{
		expand(syn::parse2::<ItemTrait>(source)?, TraitOptions::parse(attrs)?)
	}

	#[test]
	fn server_uses_independent_service_implementer()
	{
		let tokens = expand_source(
			quote!(server, namespace = "player"),
			quote! {
				pub trait PlayerApi {
					#[rpc(name = "get", aliases("fetch"))]
					async fn get_player(
						&self, ctx: &RpcContext, id: u64, raw: Value
					) -> RpcResult<Value>;
				}
			},
		)
		.unwrap();
		let generated = tokens.to_string();
		assert!(generated.contains("player.get"));
		assert!(generated.contains("player.fetch"));
		assert!(generated.contains("trait PlayerApi"));
		assert!(generated.contains("super :: PlayerApi :: get_player"));
		assert!(generated.contains("RpcHandler"));
		assert!(generated.contains("__RpcService"));
		assert!(generated.contains("__rpc_service"));
		assert!(generated.contains("service . as_ref ()"));
		assert!(!generated.contains("RpcHandler < __RpcState >"));
		assert!(!generated.contains("get_player_client"));
		assert!(generated.contains("core :: future :: Future"));
		assert!(generated.contains("core :: marker :: Send"));
		syn::parse2::<syn::File>(tokens).unwrap();
	}

	#[test]
	fn client_generates_peer_and_context_methods()
	{
		let tokens = expand_source(
			quote!(),
			quote! {
				pub trait MyApi {
					#[rpc]
					async fn foobar(&self, x: u8, y: String) -> RpcResult<bool>;
					#[rpc(notification)]
					async fn ping(&self, value: u64) -> RpcResult<()>;
				}
			},
		)
		.unwrap();
		let generated = tokens.to_string();
		assert!(generated.contains("foobar_client"));
		assert!(generated.contains("foobar_context_client"));
		assert!(generated.contains("trait Client"));
		assert!(generated.contains("RpcPeer"));
		assert!(generated.contains("RpcContext"));
		assert!(generated.contains("notify"));
		assert!(generated.contains("to_value_named"));
		assert!(generated.contains("from_value"));
		syn::parse2::<syn::File>(tokens).unwrap();
	}

	#[test]
	fn catches_bad_signatures()
	{
		for source in [
			quote!(
				trait Api
				{
					async fn bad(x: u8) -> RpcResult<()>;
				}
			),
			quote!(
				trait Api
				{
					async fn bad(&mut self) -> RpcResult<()>;
				}
			),
			quote!(
				trait Api
				{
					fn bad(&self) -> RpcResult<()>;
				}
			),
			quote!(
				trait Api
				{
					async fn bad(&self, x: &str) -> RpcResult<()>;
				}
			),
			quote!(
				trait Api
				{
					#[rpc(notification)]
					async fn bad(&self) -> RpcResult<u64>;
				}
			),
			quote!(
				trait Api
				{
					async fn bad<T>(&self, x: T) -> RpcResult<()>;
				}
			),
			quote!(
				trait Api
				{
					async fn bad(&self, x: u64, request: &RpcContext) -> RpcResult<()>;
				}
			),
			quote!(
				trait Api
				{
					async fn bad(&self, a: &RpcContext, b: &RpcContext) -> RpcResult<()>;
				}
			),
		]
		{
			assert!(expand_source(quote!(), source).is_err());
		}
	}

	#[test]
	fn context_is_detected_by_type_and_not_parameter_name()
	{
		let tokens = expand_source(
			quote!(server),
			quote! {
				trait Api {
					async fn no_state(&self) -> RpcResult<()>;
					async fn with_context(&self, request: &RpcContext, ctx: String) -> RpcResult<()>;
				}
			},
		)
		.unwrap();
		let generated = tokens.to_string();
		assert!(generated.contains("__rpc_context"));
		assert!(generated.contains("let ctx : String"));
		assert!(generated.contains("__rpc_service"));
		syn::parse2::<syn::File>(tokens).unwrap();
	}

	#[test]
	fn catches_wire_name_collisions()
	{
		let source = quote! {
			trait Api {
				#[rpc(name = "one", aliases("two"))]
				async fn a(&self) -> RpcResult<()>;
				#[rpc(name = "two")]
				async fn b(&self) -> RpcResult<()>;
			}
		};
		assert!(expand_source(quote!(), source).is_err());
	}

	#[test]
	fn namespace_separator_and_client_only()
	{
		let tokens = expand_source(
			quote!(client, namespace = "game::player::", namespace_separator = "::"),
			quote! {
				pub trait GameApi {
					#[rpc(name = "get")]
					async fn get_player(&self, x: u8) -> RpcResult<String>;
				}
			},
		)
		.unwrap();
		let generated = tokens.to_string();
		assert!(generated.contains("game::player::get"));
		assert!(!generated.contains("RpcHandler"));
		syn::parse2::<syn::File>(tokens).unwrap();
	}
}
