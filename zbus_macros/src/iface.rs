use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote, quote_spanned};
use std::collections::BTreeMap;
use syn::{
    AngleBracketedGenericArguments, Attribute, Error, Expr, ExprLit, FnArg, Ident, ImplItem,
    ImplItemFn, ItemImpl,
    Lit::Str,
    Meta, MetaNameValue, PatType, PathArguments, ReturnType, Signature, Token, Type, TypePath,
    TypeReference, Visibility,
    fold::Fold,
    parse::{Parse, ParseStream},
    parse_quote, parse_str,
    punctuated::Punctuated,
    spanned::Spanned,
    token::{Async, Comma},
};
use zbus_utils::{case, def_attrs, names};

use crate::utils::*;

def_attrs! {
    crate zbus;

    pub ImplAttributes("impl block") {
        interface str,
        name str,
        spawn bool,
        introspection_docs bool,
        crate_path str,
        proxy {
            // Keep this in sync with proxy's method attributes.
            // TODO: Find a way to share code with proxy module.
            pub ProxyAttributes("proxy") {
                assume_defaults bool,
                default_path str,
                default_service str,
                async_name str,
                visibility str
            }
        }
    };

    pub MethodAttributes("method") {
        name str,
        signal none,
        save none,
        resume none,
        property {
            pub PropertyAttributes("property") {
                emits_changed_signal str
            }
        },
        out_args [str],
        proxy {
            // Keep this in sync with proxy's method attributes.
            // TODO: Find a way to share code with proxy module.
            pub ProxyMethodAttributes("proxy") {
                object str,
                proxy_type_name str,
                // Accepted as another name for `proxy_type_name`.
                async_object str,
                object_vec none,
                no_reply none,
                no_autostart none,
                allow_interactive_auth none
            }
        }
    };

    pub ArgAttributes("argument") {
        object_server none,
        connection none,
        header none,
        signal_emitter none
    };
}

#[derive(Debug, Default)]
struct Property {
    read: bool,
    write: bool,
    emits_changed_signal: PropertyEmitsChangedSignal,
    ty: Option<Type>,
    doc_comments: TokenStream,
}

#[derive(Debug, PartialEq, Copy, Clone)]
enum MethodType {
    Signal,
    Property(PropertyType),
    Other,
}

#[derive(Debug, PartialEq, Copy, Clone)]
enum PropertyType {
    Setter,
    Getter,
}

#[derive(Debug, Clone)]
struct MethodInfo {
    /// The method identifier
    ident: Ident,
    /// The type of method being parsed
    method_type: MethodType,
    /// Whether the method has inputs
    has_inputs: bool,
    /// Whether the method is async
    is_async: bool,
    /// Doc comments on the methods
    doc_comments: TokenStream,
    /// Whether self is passed as mutable to the method
    is_mut: bool,
    /// The await to append to method calls
    method_await: TokenStream,
    /// The typed inputs passed to the method
    typed_inputs: Vec<PatType>,
    /// The method arguments' introspection
    intro_args: TokenStream,
    /// Whether the output type is a Result
    is_result_output: bool,
    /// Code block to deserialize arguments from zbus message
    args_from_msg: TokenStream,
    /// Names of all arguments to the method
    args_names: TokenStream,
    /// Code stream to match on the reply of the method call
    reply: TokenStream,
    /// The signal context object argument
    signal_emitter_arg: Option<PatType>,
    /// The name of the method (setters are stripped of set_ prefix)
    member_name: String,
    /// The proxy method attributes, if any.
    proxy_attrs: Option<ProxyMethodAttributes>,
    /// The method output type.
    output: ReturnType,
    /// The cfg attributes of the method.
    cfg_attrs: Vec<Attribute>,
    /// The doc attributes of the method.
    doc_attrs: Vec<Attribute>,
}

impl MethodInfo {
    fn new(
        zbus: &TokenStream,
        method: &ImplItemFn,
        attrs: &MethodAttributes,
        cfg_attrs: &[&Attribute],
        doc_attrs: &[&Attribute],
        introspect_docs: bool,
    ) -> syn::Result<MethodInfo> {
        let is_async = method.sig.asyncness.is_some();
        let Signature {
            ident,
            inputs,
            output,
            ..
        } = &method.sig;
        let doc_comments = if introspect_docs {
            let docs = get_doc_attrs(&method.attrs)
                .iter()
                .filter_map(|attr| {
                    if let Ok(MetaNameValue {
                        value: Expr::Lit(ExprLit { lit: Str(s), .. }),
                        ..
                    }) = &attr.meta.require_name_value()
                    {
                        Some(s.value())
                    } else {
                        // non #[doc = "..."] attributes are not our concern
                        // we leave them for rustc to handle
                        None
                    }
                })
                .collect();
            to_xml_docs(docs, zbus)
        } else {
            quote!()
        };
        let is_property = attrs.property.is_some();
        let is_signal = attrs.signal;
        assert!(!is_property || !is_signal);

        let mut typed_inputs = inputs
            .iter()
            .filter_map(typed_arg)
            .cloned()
            .collect::<Vec<_>>();

        let has_inputs = count_regular_args(&typed_inputs) > 0;

        let method_type = if is_signal {
            MethodType::Signal
        } else if is_property {
            if has_inputs {
                MethodType::Property(PropertyType::Setter)
            } else {
                MethodType::Property(PropertyType::Getter)
            }
        } else {
            MethodType::Other
        };

        let is_mut = if let FnArg::Receiver(r) = inputs
            .first()
            .ok_or_else(|| Error::new_spanned(ident, "not &self method"))?
        {
            matches!(r.kind, syn::ReceiverKind::Reference(_, _, Some(_)))
        } else if is_signal {
            false
        } else {
            return Err(Error::new_spanned(method, "missing receiver"));
        };
        if is_signal && !is_async {
            return Err(Error::new_spanned(method, "signals must be async"));
        }
        let method_await = if is_async {
            quote! { .await }
        } else {
            quote! {}
        };

        let signal_emitter_arg: Option<PatType> = if is_signal {
            if typed_inputs.is_empty() {
                return Err(Error::new_spanned(
                    inputs,
                    "Expected a `&zbus::object_server::SignalEmitter<'_> argument",
                ));
            }
            Some(typed_inputs.remove(0))
        } else {
            None
        };

        let mut intro_args = quote!();
        intro_args.extend(introspect_input_args(&typed_inputs, is_signal, cfg_attrs));
        let is_result_output = introspect_add_output_args(
            &mut intro_args,
            output,
            attrs.out_args.as_deref(),
            cfg_attrs,
        )?;

        let (args_from_msg, args_names) = get_args_from_inputs(&typed_inputs, method_type, zbus)?;

        let reply = if is_result_output {
            let ret = quote!(r);

            quote!(match reply {
                ::std::result::Result::Ok(r) => __zbus__connection.reply(&__zbus__hdr, &#ret).await,
                ::std::result::Result::Err(e) => __zbus__connection.reply_dbus_error(&__zbus__hdr, e).await,
            })
        } else {
            quote!(__zbus__connection.reply(&__zbus__hdr, &reply).await)
        };

        let member_name = attrs.name.clone().unwrap_or_else(|| {
            let mut name = ident.to_string();
            if is_property && has_inputs {
                assert!(name.starts_with("set_"));
                name = name[4..].to_string();
            } else if name.starts_with("r#") {
                name = name[2..].to_string();
            }
            pascal_case(&name)
        });

        Ok(MethodInfo {
            ident: ident.clone(),
            method_type,
            has_inputs,
            is_async,
            doc_comments,
            is_mut,
            method_await,
            typed_inputs,
            signal_emitter_arg,
            intro_args,
            is_result_output,
            args_from_msg,
            args_names,
            reply,
            member_name,
            proxy_attrs: attrs.proxy.clone(),
            output: output.clone(),
            cfg_attrs: cfg_attrs.iter().cloned().cloned().collect(),
            doc_attrs: doc_attrs.iter().cloned().cloned().collect(),
        })
    }
}

pub fn expand(args: Punctuated<Meta, Token![,]>, mut input: ItemImpl) -> syn::Result<TokenStream> {
    let impl_attrs = ImplAttributes::parse_nested_metas(args)?;
    let crate_path = parse_crate_path(impl_attrs.crate_path.as_deref())?;
    let zbus = zbus_path(crate_path.as_ref());

    let self_ty = &input.self_ty;
    let mut properties = BTreeMap::new();
    let mut set_dispatch = quote!();
    let mut set_mut_dispatch = quote!();
    let mut get_dispatch = quote!();
    let mut get_all = quote!();
    let mut call_dispatch = quote!();
    let mut call_mut_dispatch = quote!();
    let mut introspect = quote!();
    let mut generated_signals = quote!();
    let mut signals_trait_methods = quote!();
    let mut signals_emitter_impl_methods = quote!();
    let mut signals_interface_ref_impl_methods = quote!();

    // the impl Type
    let ty = match input.self_ty.as_ref() {
        Type::Path(p) => {
            &p.path
                .segments
                .last()
                .ok_or_else(|| Error::new_spanned(p, "Unsupported 'impl' type"))?
                .ident
        }
        _ => return Err(Error::new_spanned(&input.self_ty, "Invalid type")),
    };
    let iface_name = {
        match (impl_attrs.name, impl_attrs.interface) {
            (Some(name), None) | (None, Some(name)) => {
                // Ensure the interface name is valid.
                names::validate_interface_name(name.as_bytes())
                    .map_err(|e| Error::new(input.span(), e))?;

                name
            }
            (None, None) => format!("org.freedesktop.{ty}"),
            (Some(_), Some(_)) => {
                return Err(syn::Error::new(
                    input.span(),
                    "`name` and `interface` attributes should not be specified at the same time",
                ));
            }
        }
    };
    let with_spawn = impl_attrs.spawn.unwrap_or(true);
    let crate_attr = impl_attrs.crate_path.clone();
    // Whether the proxy is actually generated is decided by the `proxy` feature of `zbus`, not by
    // the features of this crate. See `Proxy::gen`.
    let mut proxy = impl_attrs
        .proxy
        .map(|p| Proxy::new(ty, &iface_name, p, &zbus, crate_attr));
    let introspect_docs = impl_attrs.introspection_docs.unwrap_or(true);

    // Store parsed information about each method
    let mut methods = vec![];
    // The methods that `#[zbus(save)]` and `#[zbus(resume)]` mark, if any.
    let mut state_methods = StateMethods::default();
    for item in &mut input.items {
        let (method, is_signal) = match item {
            ImplItem::Fn(m) => (m, false),
            // Since signals do not have a function body, they don't parse as ImplItemFn…
            ImplItem::Verbatim(tokens) => {
                // … thus parse them ourselves and construct an ImplItemFn from that
                let decl = syn::parse2::<ImplItemSignal>(tokens.clone())?;
                let ImplItemSignal { attrs, vis, sig } = decl;
                *item = ImplItem::Fn(ImplItemFn {
                    attrs,
                    vis,
                    modifiers: syn::FnModifiers::default(),
                    sig,
                    // This empty block will be replaced below.
                    block: parse_quote!({}),
                });
                match item {
                    ImplItem::Fn(m) => (m, true),
                    _ => unreachable!(),
                }
            }
            _ => continue,
        };

        let method_attrs = MethodAttributes::parse(&method.attrs)?;

        method.attrs.retain(|attr| !attr.path().is_ident("zbus"));

        if is_signal && !method_attrs.signal {
            return Err(syn::Error::new_spanned(
                item,
                "methods that are not signals must have a body",
            ));
        }

        let cfg_attrs: Vec<_> = method
            .attrs
            .iter()
            .filter(|a| a.path().is_ident("cfg"))
            .collect();
        let doc_attrs: Vec<_> = method
            .attrs
            .iter()
            .filter(|a| a.path().is_ident("doc"))
            .collect();

        // Neither is a D-Bus method, so it is left as it is, with no dispatch, no introspection and
        // no proxy method.
        if method_attrs.save || method_attrs.resume {
            state_methods.add(method, &method_attrs, &cfg_attrs)?;

            continue;
        }

        let method_info = MethodInfo::new(
            &zbus,
            method,
            &method_attrs,
            &cfg_attrs,
            &doc_attrs,
            introspect_docs,
        )?;
        let attr_property = method_attrs.property;
        if let Some(prop_attrs) = &attr_property {
            let property: &mut Property = properties
                .entry(method_info.member_name.to_string())
                .or_default();
            if method_info.method_type == MethodType::Property(PropertyType::Getter) {
                let emits_changed_signal = if let Some(s) = &prop_attrs.emits_changed_signal {
                    PropertyEmitsChangedSignal::parse(s, method.span())?
                } else {
                    PropertyEmitsChangedSignal::True
                };
                property.read = true;
                property.emits_changed_signal = emits_changed_signal;
            } else {
                property.write = true;
                if prop_attrs.emits_changed_signal.is_some() {
                    return Err(Error::new_spanned(
                        method,
                        "`emits_changed_signal` cannot be specified on setters",
                    ));
                }
            }
        }
        methods.push((method, method_info));
    }

    for (method, method_info) in methods {
        let info = method_info.clone();
        let MethodInfo {
            method_type,
            has_inputs,
            is_async,
            doc_comments,
            is_mut,
            method_await,
            typed_inputs,
            signal_emitter_arg,
            intro_args,
            is_result_output,
            args_from_msg,
            args_names,
            reply,
            member_name,
            cfg_attrs,
            doc_attrs,
            ..
        } = method_info;

        let mut method_clone = method.clone();
        let Signature {
            ident,
            inputs,
            output,
            ..
        } = &mut method.sig;

        clear_input_arg_attrs(inputs);

        match method_type {
            MethodType::Signal => {
                introspect.extend(doc_comments);
                introspect.extend(introspect_signal(&member_name, &intro_args));
                let signal_emitter = signal_emitter_arg.unwrap().pat;

                method.block = parse_quote!({
                    #signal_emitter.emit(
                        <#self_ty as #zbus::object_server::Interface>::name(),
                        #member_name,
                        &(#args_names),
                    )
                    .await
                });

                method_clone.sig.asyncness = Some(Async(method_clone.span()));
                *method_clone.sig.inputs.first_mut().unwrap() = parse_quote!(&self);
                method_clone.vis = Visibility::Inherited;
                let sig = &method_clone.sig;
                let signal_docs = if doc_attrs.is_empty() {
                    let doc = format!("Emit the “{member_name}” signal.");
                    quote! { #[doc = #doc] }
                } else {
                    quote! { #(#doc_attrs)* }
                };
                signals_trait_methods.extend(quote! {
                    #signal_docs
                    #sig;
                });
                method_clone.block = parse_quote!({
                    self.emit(
                        #iface_name,
                        #member_name,
                        &(#args_names),
                    )
                    .await
                });
                signals_emitter_impl_methods.extend(quote! {
                    #method_clone
                });
                method_clone.block = parse_quote!({
                    <#zbus::object_server::InterfaceRef<#self_ty>>::signal_emitter(self)
                        .emit(
                            #iface_name,
                            #member_name,
                            &(#args_names),
                        )
                        .await
                });
                signals_interface_ref_impl_methods.extend(quote! {
                    #method_clone
                });
            }
            MethodType::Property(_) => {
                let p = properties.get_mut(&member_name).unwrap();

                let sk_member_name = case::snake_or_kebab_case(&member_name, true);
                let prop_changed_method_name = format_ident!("{sk_member_name}_changed");
                let prop_invalidate_method_name = format_ident!("{sk_member_name}_invalidate");

                p.doc_comments.extend(doc_comments);
                if has_inputs {
                    let set_call = if is_result_output {
                        quote!(self.#ident(#args_names)#method_await)
                    } else if is_async {
                        quote!(
                            ::std::result::Result::<_, #zbus::fdo::Error>::Ok(
                                self.#ident(#args_names).await,
                            )
                        )
                    } else {
                        quote!(
                            ::std::result::Result::<_, #zbus::fdo::Error>::Ok(
                                self.#ident(#args_names),
                            )
                        )
                    };

                    let value_param = typed_inputs
                        .iter()
                        .find(|input| {
                            let a = ArgAttributes::parse(&input.attrs).unwrap();
                            !a.object_server && !a.connection && !a.header && !a.signal_emitter
                        })
                        .ok_or_else(|| Error::new_spanned(inputs, "Expected a value argument"))?;

                    // Use setter argument type as the property type if the getter is not
                    // explicitly defined.
                    if !p.read {
                        p.ty = Some((*value_param.ty).clone());
                        p.emits_changed_signal = PropertyEmitsChangedSignal::False;
                    }

                    let value_param_name = &value_param.pat;
                    let value_ty = &value_param.ty;
                    let storage = format_ident!("__zbus__value");
                    let (value_ty, value_arg) = match borrow_ref_arg(value_ty, &storage) {
                        // The compiler infers the type the value is deserialized into.
                        Some(borrow) => {
                            let items = ref_arg_items(RefArgsOf::Setter, &zbus);

                            (
                                quote! { _ },
                                quote! {
                                    #items
                                    let #value_param_name = #borrow;
                                },
                            )
                        }
                        None => {
                            let value_ty = elide_lifetimes(value_ty);

                            (
                                quote! { #value_ty },
                                quote! {
                                    let #value_param_name = #storage;
                                },
                            )
                        }
                    };
                    // Each arm yields `Result<(), BoxDBusError>`. A getter's failure inside the
                    // `*_changed` helper is carried by `Error::DBus`, which the conversion boxes
                    // as is, so its error name reaches the caller of `Set` unchanged.
                    let prop_changed_method = match p.emits_changed_signal {
                        PropertyEmitsChangedSignal::True => {
                            quote!({
                                self
                                    .#prop_changed_method_name(&__zbus__signal_emitter)
                                    .await
                                    .map_err(|e| {
                                        #zbus::object_server::IntoDBusError::into_dbus_error(e)
                                    })
                            })
                        }
                        PropertyEmitsChangedSignal::Invalidates => {
                            quote!({
                                self
                                    .#prop_invalidate_method_name(&__zbus__signal_emitter)
                                    .await
                                    .map_err(|e| {
                                        #zbus::object_server::IntoDBusError::into_dbus_error(e)
                                    })
                            })
                        }
                        PropertyEmitsChangedSignal::False | PropertyEmitsChangedSignal::Const => {
                            quote!({ ::std::result::Result::<_, #zbus::BoxDBusError>::Ok(()) })
                        }
                    };
                    let do_set = quote!({
                        #args_from_msg
                        match #zbus::as_variant::deserialize_for_property::<#value_ty>(__zbus__new_value) {
                            ::std::result::Result::Ok(__zbus__value) => {
                                #value_arg
                                match #set_call {
                                    ::std::result::Result::Ok(()) => #prop_changed_method,
                                    ::std::result::Result::Err(e) => {
                                        ::std::result::Result::Err(
                                            #zbus::object_server::IntoDBusError::into_dbus_error(e),
                                        )
                                    }
                                }
                            }
                            // A value that doesn't deserialize is an invalid argument of `Set`.
                            ::std::result::Result::Err(e) => {
                                ::std::result::Result::Err(
                                    #zbus::object_server::IntoDBusError::into_dbus_error(
                                        #zbus::fdo::Error::InvalidArgs(
                                            ::std::string::ToString::to_string(&e),
                                        ),
                                    ),
                                )
                            }
                        }
                    });

                    if is_mut {
                        let q = quote!(
                            #(#cfg_attrs)*
                            #member_name => {
                                ::std::option::Option::Some((move || async move { #do_set }) ().await)
                            }
                        );
                        set_mut_dispatch.extend(q);

                        let q = quote!(
                            #(#cfg_attrs)*
                            #member_name => #zbus::object_server::DispatchResult::RequiresMut,
                        );
                        set_dispatch.extend(q);
                    } else {
                        let q = quote!(
                            #(#cfg_attrs)*
                            #member_name => {
                                #zbus::object_server::DispatchResult::Async(::std::boxed::Box::pin(async move {
                                    #do_set
                                }))
                            }
                        );
                        set_dispatch.extend(q);
                    }
                } else {
                    let is_fallible_property = is_result_output;

                    p.ty = Some(get_return_type(output)?.clone());

                    let value_convert = quote!(
                        #zbus::as_variant::to_owned_variant(&value).map_err(|e| {
                            #zbus::object_server::IntoDBusError::into_dbus_error(
                                #zbus::fdo::Error::Failed(e.to_string()),
                            )
                        })
                    );
                    let inner = if is_fallible_property {
                        quote!(
                            match self.#ident(#args_names)#method_await {
                                ::std::result::Result::Ok(value) => #value_convert,
                                ::std::result::Result::Err(e) => ::std::result::Result::Err(
                                    #zbus::object_server::IntoDBusError::into_dbus_error(e),
                                ),
                            }
                        )
                    } else {
                        quote!({
                            let value = self.#ident(#args_names)#method_await;
                            #value_convert
                        })
                    };

                    let q = quote!(
                        #(#cfg_attrs)*
                        #member_name => {
                            #args_from_msg
                            ::std::option::Option::Some(#inner)
                        },
                    );
                    get_dispatch.extend(q);

                    let q = if is_fallible_property {
                        quote!({
                            #args_from_msg
                            if let Ok(prop) = self.#ident(#args_names)#method_await {
                            __zbus__props.insert(
                                ::std::string::ToString::to_string(#member_name),
                                #zbus::as_variant::to_owned_variant(&prop)
                                    .map_err(|e| #zbus::fdo::Error::Failed(e.to_string()))?,
                            );
                        }})
                    } else {
                        quote!({
                            #args_from_msg
                            __zbus__props.insert(
                                ::std::string::ToString::to_string(#member_name),
                                {
                                    let value = self.#ident(#args_names)#method_await;
                                    #zbus::as_variant::to_owned_variant(&value)
                                        .map_err(|e| #zbus::fdo::Error::Failed(e.to_string()))?
                                },
                            );
                        })
                    };

                    get_all.extend(q);

                    let prop_value_handled = if is_fallible_property {
                        quote!(match self.#ident(#args_names)#method_await {
                            ::std::result::Result::Ok(value) => value,
                            ::std::result::Result::Err(e) => {
                                return ::std::result::Result::Err(
                                    #zbus::object_server::IntoDBusError::into_error(e),
                                );
                            }
                        })
                    } else {
                        quote!(self.#ident(#args_names)#method_await)
                    };

                    if p.emits_changed_signal == PropertyEmitsChangedSignal::True {
                        let changed_doc = format!(
                            "Emit the “PropertiesChanged” signal with the new value for the\n\
                             `{member_name}` property.\n\n\
                             This method should be called if a property value changes outside\n\
                             its setter method."
                        );
                        let prop_changed_method = quote!(
                            #[doc = #changed_doc]
                            pub async fn #prop_changed_method_name(
                                &self,
                                __zbus__signal_emitter: &#zbus::object_server::SignalEmitter<'_>,
                            ) -> #zbus::Result<()> {
                                let __zbus__header = ::std::option::Option::None::<&#zbus::message::Header<'_>>;
                                let __zbus__connection = __zbus__signal_emitter.connection();
                                let __zbus__object_server = __zbus__connection.object_server();
                                #args_from_msg
                                let value = #prop_value_handled;
                                let mut changed = ::std::collections::HashMap::new();
                                changed.insert(
                                    #member_name,
                                    #zbus::as_variant::Serialize(&value),
                                );
                                __zbus__signal_emitter.emit(
                                    "org.freedesktop.DBus.Properties",
                                    "PropertiesChanged",
                                    &(
                                        #zbus::names::InterfaceName::from_static_str_unchecked(
                                            #iface_name,
                                        ),
                                        changed,
                                        ::std::borrow::Cow::<[&str]>::Borrowed(&[]),
                                    ),
                                ).await
                            }
                        );

                        generated_signals.extend(prop_changed_method);
                    }

                    if p.emits_changed_signal == PropertyEmitsChangedSignal::Invalidates {
                        let invalidate_doc = format!(
                            "Emit the “PropertiesChanged” signal for the `{member_name}` property\n\
                             without including the new value.\n\n\
                             It is usually better to call `{prop_changed_method_name}` instead so\n\
                             that interested peers do not need to fetch the new value separately\n\
                             (causing excess traffic on the bus)."
                        );
                        let prop_invalidate_method = quote!(
                            #[doc = #invalidate_doc]
                            pub async fn #prop_invalidate_method_name(
                                &self,
                                __zbus__signal_emitter: &#zbus::object_server::SignalEmitter<'_>,
                            ) -> #zbus::Result<()> {
                                #zbus::fdo::Properties::properties_changed(
                                    __zbus__signal_emitter,
                                    #zbus::names::InterfaceName::from_static_str_unchecked(#iface_name),
                                    ::std::collections::HashMap::new(),
                                    ::std::borrow::Cow::Borrowed(&[#member_name]),
                                ).await
                            }
                        );

                        generated_signals.extend(prop_invalidate_method);
                    }
                }
            }
            MethodType::Other => {
                introspect.extend(doc_comments);
                introspect.extend(introspect_method(&member_name, &intro_args));

                let m = quote! {
                    #(#cfg_attrs)*
                    #member_name => {
                        let future = async move {
                            #args_from_msg
                            let reply = self.#ident(#args_names)#method_await;
                            let __zbus__hdr = __zbus__message.header();
                            if __zbus__hdr
                                .primary()
                                .flags()
                                .contains(#zbus::message::Flags::NO_REPLY_EXPECTED)
                            {
                                Ok(())
                            } else {
                                #reply
                            }
                        };
                        #zbus::object_server::DispatchResult::from_handler(future)
                    },
                };

                if is_mut {
                    call_dispatch.extend(quote! {
                        #(#cfg_attrs)*
                        #member_name => #zbus::object_server::DispatchResult::RequiresMut,
                    });
                    call_mut_dispatch.extend(m);
                } else {
                    call_dispatch.extend(m);
                }
            }
        }

        if let Some(proxy) = &mut proxy {
            proxy.add_method(info, &properties)?;
        }
    }

    introspect_properties(&mut introspect, properties)?;
    let state_methods = state_methods.expand(&zbus)?;

    let generics = &input.generics;
    let where_clause = &generics.where_clause;

    let generated_signals_impl = if generated_signals.is_empty() {
        quote!()
    } else {
        quote! {
            impl #generics #self_ty
            #where_clause
            {
                #generated_signals
            }
        }
    };
    let signals_trait_and_impl = if signals_trait_methods.is_empty() {
        quote!()
    } else {
        let signals_trait_name = format_ident!("{}Signals", ty);
        let signals_trait_doc = format!("Trait providing all signal emission methods for `{ty}`.");

        quote! {
            #[doc = #signals_trait_doc]
            #[#zbus::export::async_trait::async_trait]
            pub trait #signals_trait_name {
                #signals_trait_methods
            }

            #[#zbus::export::async_trait::async_trait]
            impl #signals_trait_name for #zbus::object_server::SignalEmitter<'_>
            {
                #signals_emitter_impl_methods
            }

            #[#zbus::export::async_trait::async_trait]
            impl #generics #signals_trait_name for #zbus::object_server::InterfaceRef<#self_ty>
            #where_clause
            {
                #signals_interface_ref_impl_methods
            }
        }
    };

    let proxy = proxy.map(|proxy| proxy.r#gen()).transpose()?;
    let introspect_format_str = format!("{}<interface name=\"{iface_name}\">", "{:indent$}");

    Ok(quote! {
        #input

        #generated_signals_impl

        #signals_trait_and_impl

        #[#zbus::export::async_trait::async_trait]
        impl #generics #zbus::object_server::Interface for #self_ty
        #where_clause
        {
            #[doc = "Return the name of the interface."]
            fn name() -> #zbus::names::InterfaceName<'static> {
                #zbus::names::InterfaceName::from_static_str_unchecked(#iface_name)
            }

            #[doc = "Whether each method call will be handled from a different spawned task."]
            fn spawn_tasks_for_methods(&self) -> bool {
                #with_spawn
            }

            #[doc = "Get a property value. Returns `None` if the property doesn't exist."]
            async fn get(
                &self,
                __zbus__property_name: &str,
                __zbus__object_server: &#zbus::ObjectServer,
                __zbus__connection: &#zbus::Connection,
                __zbus__header: Option<&#zbus::message::Header<'_>>,
                __zbus__signal_emitter: &#zbus::object_server::SignalEmitter<'_>,
            ) -> ::std::option::Option<
                ::std::result::Result<#zbus::OwnedVariant, #zbus::BoxDBusError>,
            > {
                match __zbus__property_name {
                    #get_dispatch
                    _ => ::std::option::Option::None,
                }
            }

            #[doc = "Return all the properties."]
            async fn get_all(
                &self,
                __zbus__object_server: &#zbus::ObjectServer,
                __zbus__connection: &#zbus::Connection,
                __zbus__header: Option<&#zbus::message::Header<'_>>,
                __zbus__signal_emitter: &#zbus::object_server::SignalEmitter<'_>,
            ) -> #zbus::fdo::Result<::std::collections::HashMap<
                ::std::string::String,
                #zbus::OwnedVariant,
            >> {
                let mut __zbus__props: ::std::collections::HashMap<
                    ::std::string::String,
                    #zbus::OwnedVariant,
                > = ::std::collections::HashMap::new();
                #get_all
                Ok(__zbus__props)
            }

            #[doc = "Set a property value (`&self`)."]
            fn set<'call>(
                &'call self,
                __zbus__property_name: &'call str,
                __zbus__new_value: &'call #zbus::Variant<'_>,
                __zbus__object_server: &'call #zbus::ObjectServer,
                __zbus__connection: &'call #zbus::Connection,
                __zbus__header: Option<&'call #zbus::message::Header<'_>>,
                __zbus__signal_emitter: &'call #zbus::object_server::SignalEmitter<'_>,
            ) -> #zbus::object_server::DispatchResult<'call> {
                match __zbus__property_name {
                    #set_dispatch
                    _ => #zbus::object_server::DispatchResult::NotFound,
                }
            }

            #[doc = "Set a property value (`&mut self`). Invoked when `set` returns `RequiresMut`."]
            async fn set_mut(
                &mut self,
                __zbus__property_name: &str,
                __zbus__new_value: &#zbus::Variant<'_>,
                __zbus__object_server: &#zbus::ObjectServer,
                __zbus__connection: &#zbus::Connection,
                __zbus__header: Option<&#zbus::message::Header<'_>>,
                __zbus__signal_emitter: &#zbus::object_server::SignalEmitter<'_>,
            ) -> ::std::option::Option<::std::result::Result<(), #zbus::BoxDBusError>> {
                match __zbus__property_name {
                    #set_mut_dispatch
                    _ => ::std::option::Option::None,
                }
            }

            #[doc = "Call a method (`&self`)."]
            fn call<'call>(
                &'call self,
                __zbus__object_server: &'call #zbus::ObjectServer,
                __zbus__connection: &'call #zbus::Connection,
                __zbus__message: &'call #zbus::message::Message,
                name: #zbus::names::MemberName<'call>,
            ) -> #zbus::object_server::DispatchResult<'call> {
                match name.as_str() {
                    #call_dispatch
                    _ => #zbus::object_server::DispatchResult::NotFound,
                }
            }

            #[doc = "Call a method (`&mut self`). Invoked when `call` returns `RequiresMut`."]
            fn call_mut<'call>(
                &'call mut self,
                __zbus__object_server: &'call #zbus::ObjectServer,
                __zbus__connection: &'call #zbus::Connection,
                __zbus__message: &'call #zbus::message::Message,
                name: #zbus::names::MemberName<'call>,
            ) -> #zbus::object_server::DispatchResult<'call> {
                match name.as_str() {
                    #call_mut_dispatch
                    _ => #zbus::object_server::DispatchResult::NotFound,
                }
            }

            #[doc = "Write introspection XML to the writer, with the given indentation level."]
            fn introspect_to_writer(&self, writer: &mut dyn ::std::fmt::Write, level: usize) {
                ::std::writeln!(
                    writer,
                    #introspect_format_str,
                    "",
                    indent = level
                ).unwrap();
                {
                    use #zbus::Type;

                    let level = level + 2;
                    #introspect
                }
                ::std::writeln!(writer, r#"{:indent$}</interface>"#, "", indent = level).unwrap();
            }

            #state_methods
        }

        #proxy
    })
}

/// The methods of an interface that `#[zbus(save)]` and `#[zbus(resume)]` mark, which save the
/// state of the interface for a hand-over of its connection, and go on from it in the connection
/// that takes over. Neither is a D-Bus method, and each goes with the other.
#[derive(Default)]
struct StateMethods {
    save: Option<StateMethod>,
    resume: Option<StateMethod>,
}

/// A method that `#[zbus(save)]` or `#[zbus(resume)]` marks.
struct StateMethod {
    ident: Ident,
    /// What is appended to a call of the method: `.await` for an `async` one.
    method_await: TokenStream,
    /// The type of the state: what the method returns, or takes.
    ty: Type,
    /// The `cfg` attributes of the method, which the methods of `Interface` that call it take on.
    cfg_attrs: Vec<Attribute>,
}

impl StateMethods {
    /// Add `method`, which `attrs` mark `#[zbus(save)]` or `#[zbus(resume)]`, and whose `cfg`
    /// attributes are `cfg_attrs`, unless it is not of the shape that its attribute asks for.
    fn add(
        &mut self,
        method: &ImplItemFn,
        attrs: &MethodAttributes,
        cfg_attrs: &[&Attribute],
    ) -> syn::Result<()> {
        let marked = if attrs.save { "save" } else { "resume" };
        let sig = &method.sig;
        if (attrs.save && attrs.resume)
            || attrs.signal
            || attrs.property.is_some()
            || attrs.name.is_some()
            || attrs.out_args.is_some()
            || attrs.proxy.is_some()
        {
            return Err(Error::new_spanned(
                sig,
                format!("`#[zbus({marked})]` goes with no other attribute of `zbus`"),
            ));
        }
        if !sig.generics.params.is_empty() || sig.generics.where_clause.is_some() {
            return Err(Error::new_spanned(
                &sig.generics,
                format!("the method that `#[zbus({marked})]` marks can't be generic"),
            ));
        }
        let mut inputs = sig.inputs.iter();
        // Whether the method takes `&mut self`, if it takes `self` by reference.
        let takes_mut = match inputs.next() {
            Some(FnArg::Receiver(receiver)) => match &receiver.kind {
                syn::ReceiverKind::Reference(_, _, mutability) => Some(mutability.is_some()),
                _ => None,
            },
            _ => None,
        };
        let (ty, slot) = if attrs.save {
            let ty = match &sig.output {
                ReturnType::Type(_, ty) if !is_unit(ty) => Some(ty),
                _ => None,
            };
            let ty = match (takes_mut, inputs.next(), ty) {
                (Some(false), None, Some(ty)) => ty,
                _ => {
                    return Err(Error::new_spanned(
                        sig,
                        "`#[zbus(save)]` marks a method that takes `&self` alone, and returns \
                         the state of the interface",
                    ));
                }
            };

            (ty, &mut self.save)
        } else {
            let returns_nothing = match &sig.output {
                ReturnType::Default => true,
                ReturnType::Type(_, ty) => is_unit(ty),
            };
            let state = match (takes_mut, inputs.next(), inputs.next(), returns_nothing) {
                (Some(_), Some(FnArg::Typed(state)), None, true) => state,
                _ => {
                    return Err(Error::new_spanned(
                        sig,
                        "`#[zbus(resume)]` marks a method that takes `&mut self`, or `&self`, and \
                         the state of the interface, and returns nothing",
                    ));
                }
            };
            // Nothing else strips them from the method, which is emitted as it is.
            if let Some(attr) = state.attrs.iter().find(|attr| attr.path().is_ident("zbus")) {
                return Err(Error::new_spanned(
                    attr,
                    "the state that `#[zbus(resume)]` takes is an argument with no attribute of \
                     `zbus`",
                ));
            }
            let ty = &state.ty;

            (ty, &mut self.resume)
        };
        if matches!(**ty, Type::Reference(_)) {
            return Err(Error::new_spanned(
                ty,
                "the state of an interface is a type of its own, not a reference: it goes over to \
                 another process",
            ));
        }
        if slot.is_some() {
            return Err(Error::new_spanned(
                sig,
                format!("only one method of an interface can be marked `#[zbus({marked})]`"),
            ));
        }
        *slot = Some(StateMethod {
            ident: sig.ident.clone(),
            method_await: if sig.asyncness.is_some() {
                quote!(.await)
            } else {
                quote!()
            },
            ty: (**ty).clone(),
            cfg_attrs: cfg_attrs.iter().map(|attr| (*attr).clone()).collect(),
        });

        Ok(())
    }

    /// The methods of `Interface` that tell that the interface has a state and call the two
    /// methods, if there are any, which can't go one without the other.
    ///
    /// Only an interface that marks them has them, so that the code generated for any other
    /// works with the earlier `zbus` 6 releases as well, whose `Interface` has no such methods.
    fn expand(self, zbus: &TokenStream) -> syn::Result<TokenStream> {
        let (save, resume) = match (self.save, self.resume) {
            (Some(save), Some(resume)) => (save, resume),
            (None, None) => return Ok(quote!()),
            (Some(save), None) => {
                return Err(Error::new(
                    save.ident.span(),
                    "`#[zbus(save)]` goes with a method marked `#[zbus(resume)]`, which takes \
                     the state that it returns",
                ));
            }
            (None, Some(resume)) => {
                return Err(Error::new(
                    resume.ident.span(),
                    "`#[zbus(resume)]` goes with a method marked `#[zbus(save)]`, which returns \
                     the state that it takes",
                ));
            }
        };
        // Each of the methods of `Interface` is there only where both methods are.
        let cfg_attrs: Vec<_> = save.cfg_attrs.iter().chain(&resume.cfg_attrs).collect();
        let (save_ident, save_await) = (&save.ident, &save.method_await);
        let (resume_ident, resume_await) = (&resume.ident, &resume.method_await);
        let ty = &resume.ty;
        let any = quote! { dyn ::std::any::Any + ::std::marker::Send };
        // The methods are called by their paths, which find those of the interface before any of
        // `Interface` of the same names: a method call on the `&mut self` of `resume_state` would
        // find `Interface::resume_state`, where the trait is in scope, before a method of the
        // interface of that name that takes `&self`.
        //
        // The state that `save` returns is the one that `resume` takes, which the compiler
        // checks here, and points at what `save` returns where they differ.
        let saved = quote_spanned! {save.ty.span()=>
            let state: #ty = Self::#save_ident(self)#save_await;
        };

        Ok(quote! {
            #(#cfg_attrs)*
            #[doc(hidden)]
            fn has_state(&self) -> bool {
                true
            }

            #(#cfg_attrs)*
            #[doc(hidden)]
            async fn save_state(
                &self,
            ) -> ::std::option::Option<#zbus::Result<#zbus::object_server::InterfaceState>> {
                #saved
                ::std::option::Option::Some(#zbus::object_server::InterfaceState::save(&state))
            }

            #(#cfg_attrs)*
            #[doc(hidden)]
            fn read_state(
                &self,
                state: &#zbus::object_server::InterfaceState,
            ) -> ::std::option::Option<#zbus::Result<::std::boxed::Box<#any>>> {
                ::std::option::Option::Some(
                    state
                        .read::<#ty>()
                        .map(|state| ::std::boxed::Box::new(state) as ::std::boxed::Box<#any>),
                )
            }

            #(#cfg_attrs)*
            #[doc(hidden)]
            async fn resume_state(&mut self, state: ::std::boxed::Box<#any>) {
                if let ::std::result::Result::Ok(state) = state.downcast::<#ty>() {
                    Self::#resume_ident(self, *state)#resume_await;
                }
            }
        })
    }
}

/// Whether `ty` is the unit type, `()`.
fn is_unit(ty: &Type) -> bool {
    matches!(ty, Type::Tuple(tuple) if tuple.elems.is_empty())
}

/// The arguments, of a method or of a property setter, that `ref_arg_items` are for.
#[derive(Clone, Copy)]
enum RefArgsOf {
    Method,
    Setter,
}

/// The items through which `borrow_ref_arg` picks the type a `&T` argument is deserialized into.
///
/// The choice is between `&T` itself, which borrows from the message, `T`, and `Vec<E>` for a
/// slice `[E]`. Trait implementations for those would overlap, so the items leave it to the method
/// resolution instead: the `__ZbusRefArg` trait is implemented for `&&&__ZbusRefArgOf<T>`,
/// `&&__ZbusRefArgOf<T>` and `&__ZbusRefArgOf<[E]>`, each with the bounds of one choice, and
/// calling its method on a `&&&__ZbusRefArgOf<T>` picks the first implementation that applies,
/// from the outermost reference inwards. A method argument is first borrowed, as it was in 5.x,
/// then owned, as in 6.0, and then collected. A property value doesn't keep the bytes of an array
/// together, so a setter argument is first collected, then owned, and only then borrowed.
///
/// The items go in each block that needs them, rather than in `zbus`, so that the code generated
/// works with the earlier `zbus` 6 releases as well.
fn ref_arg_items(of: RefArgsOf, zbus: &TokenStream) -> TokenStream {
    let serde = quote! { #zbus::export::serde };
    let borrowed = |refs: TokenStream| {
        quote! {
            impl<'de, T> __ZbusRefArg<'de> for #refs __ZbusRefArgOf<T>
            where
                T: ?::std::marker::Sized + 'de,
                &'de T: #zbus::Type + #serde::Deserialize<'de>,
            {
                type Storage = &'de T;
                type Target = T;

                fn __zbus_ref_arg<'s>(self, storage: &'s &'de T) -> &'s T {
                    storage
                }
            }
        }
    };
    // `Deserialize` implies `Sized`. Without the relaxed bound, the compiler would suggest relaxing
    // it when no implementation applies.
    let owned = |refs: TokenStream| {
        quote! {
            impl<'de, T> __ZbusRefArg<'de> for #refs __ZbusRefArgOf<T>
            where
                T: ?::std::marker::Sized + #zbus::Type + #serde::Deserialize<'de>,
            {
                type Storage = T;
                type Target = T;

                fn __zbus_ref_arg(self, storage: &T) -> &T {
                    storage
                }
            }
        }
    };
    let collected = |refs: TokenStream| {
        quote! {
            impl<'de, E> __ZbusRefArg<'de> for #refs __ZbusRefArgOf<[E]>
            where
                E: #zbus::Type + #serde::Deserialize<'de>,
            {
                type Storage = ::std::vec::Vec<E>;
                type Target = [E];

                fn __zbus_ref_arg(self, storage: &::std::vec::Vec<E>) -> &[E] {
                    storage
                }
            }
        }
    };
    let impls = match of {
        RefArgsOf::Method => [
            borrowed(quote! { &&& }),
            owned(quote! { && }),
            collected(quote! { & }),
        ],
        RefArgsOf::Setter => [
            collected(quote! { &&& }),
            owned(quote! { && }),
            borrowed(quote! { & }),
        ],
    };

    quote! {
        trait __ZbusRefArg<'de> {
            type Storage: #zbus::Type + #serde::Deserialize<'de>;
            type Target: ?::std::marker::Sized;

            fn __zbus_ref_arg(self, storage: &Self::Storage) -> &Self::Target;
        }

        struct __ZbusRefArgOf<T: ?::std::marker::Sized>(::std::marker::PhantomData<T>);

        #(#impls)*
    }
}

/// The expression borrowing an argument of type `&T` from `storage`, the value it's deserialized
/// into, through the items from `ref_arg_items`. These decide the type of `storage`, so the
/// compiler infers it from this expression.
fn borrow_ref_arg(ty: &Type, storage: &Ident) -> Option<TokenStream> {
    // A type from a `macro_rules!` fragment comes in an invisible group.
    let mut pointee = ty;
    while let Type::Group(group) = pointee {
        pointee = &group.elem;
    }
    let Type::Reference(reference) = pointee else {
        return None;
    };
    let pointee = elide_lifetimes(&reference.elem);

    // The span makes the compiler point at the argument if no implementation applies.
    Some(quote_spanned! {ty.span()=>
        (&&&__ZbusRefArgOf::<#pointee>(::std::marker::PhantomData)).__zbus_ref_arg(&#storage)
    })
}

/// `ty` with its lifetimes, other than `'static`, elided.
///
/// The generated code names the types of the arguments outside of the methods and setters taking
/// them, where the lifetime parameters of those aren't declared.
fn elide_lifetimes(ty: &Type) -> Type {
    struct ElideLifetimes;

    impl Fold for ElideLifetimes {
        fn fold_lifetime(&mut self, lifetime: syn::Lifetime) -> syn::Lifetime {
            if lifetime.ident == "static" {
                return lifetime;
            }

            syn::Lifetime::new("'_", lifetime.span())
        }
    }

    ElideLifetimes.fold_type(ty.clone())
}

fn get_args_from_inputs(
    inputs: &[PatType],
    method_type: MethodType,
    zbus: &TokenStream,
) -> syn::Result<(TokenStream, TokenStream)> {
    if inputs.is_empty() {
        Ok((quote!(), quote!()))
    } else {
        let mut server_arg_decl = None;
        let mut conn_arg_decl = None;
        let mut header_arg_decl = None;
        let mut signal_emitter_arg_decl = None;
        let mut args_names = Vec::new();
        let mut tys = Vec::new();

        for input in inputs {
            let ArgAttributes {
                object_server,
                connection,
                header,
                signal_emitter,
            } = ArgAttributes::parse(&input.attrs)?;

            if object_server {
                if server_arg_decl.is_some() {
                    return Err(Error::new_spanned(
                        input,
                        "There can only be one object_server argument",
                    ));
                }

                let server_arg = &input.pat;
                server_arg_decl = Some(quote! { let #server_arg = &__zbus__object_server; });
            } else if connection {
                if conn_arg_decl.is_some() {
                    return Err(Error::new_spanned(
                        input,
                        "There can only be one connection argument",
                    ));
                }

                let conn_arg = &input.pat;
                conn_arg_decl = Some(quote! { let #conn_arg = &__zbus__connection; });
            } else if header {
                if header_arg_decl.is_some() {
                    return Err(Error::new_spanned(
                        input,
                        "There can only be one header argument",
                    ));
                }

                let header_arg = &input.pat;

                header_arg_decl = match method_type {
                    MethodType::Property(_) => Some(quote! {
                        let #header_arg =
                            ::std::option::Option::<&#zbus::message::Header<'_>>::cloned(
                                __zbus__header,
                            );
                    }),
                    _ => Some(quote! { let #header_arg = __zbus__message.header(); }),
                };
            } else if signal_emitter {
                if signal_emitter_arg_decl.is_some() {
                    return Err(Error::new_spanned(
                        input,
                        "There can only be one `signal_emitter` argument",
                    ));
                }

                let signal_emitter_arg = &input.pat;

                signal_emitter_arg_decl = match method_type {
                    MethodType::Property(_) => Some(
                        quote! { let #signal_emitter_arg = ::std::clone::Clone::clone(__zbus__signal_emitter); },
                    ),
                    _ => Some(quote! {
                        let #signal_emitter_arg = match __zbus__hdr.path() {
                            ::std::option::Option::Some(p) => {
                                #zbus::object_server::SignalEmitter::new(__zbus__connection, p).expect("Infallible conversion failed")
                            }
                            ::std::option::Option::None => {
                                let err = #zbus::fdo::Error::UnknownObject("Path Required".into());
                                return __zbus__connection.reply_dbus_error(&__zbus__hdr, err).await;
                            }
                        };
                    }),
                };
            } else {
                args_names.push(pat_ident(input).unwrap());
                tys.push(&*input.ty);
            }
        }

        let mut ref_items = None;
        let (hdr_init, msg_init, args_decl) = match method_type {
            MethodType::Property(PropertyType::Getter) => (quote! {}, quote! {}, quote! {}),
            MethodType::Property(PropertyType::Setter) => (
                quote! { let __zbus__hdr = __zbus__header.as_ref().unwrap(); },
                quote! {},
                quote! {},
            ),
            _ => (
                quote! { let __zbus__hdr = __zbus__message.header(); },
                quote! { let __zbus__msg_body = __zbus__message.body(); },
                {
                    let mut storages = vec![];
                    let mut storage_tys = vec![];
                    let mut borrows = quote! {};
                    for (i, (ty, arg_name)) in tys.iter().zip(&args_names).enumerate() {
                        let storage = format_ident!("__zbus__arg_{i}", span = Span::mixed_site());
                        match borrow_ref_arg(ty, &storage) {
                            Some(borrow) => {
                                borrows.extend(quote! {
                                    let #arg_name = #borrow;
                                });
                                storages.push(storage);
                                // The compiler infers the type the argument is deserialized into.
                                storage_tys.push(quote! { _ });
                            }
                            None => {
                                storages.push((*arg_name).clone());
                                storage_tys.push(quote! { #ty });
                            }
                        }
                    }
                    if !borrows.is_empty() {
                        ref_items = Some(ref_arg_items(RefArgsOf::Method, zbus));
                    }
                    quote! {
                        let (#(#storages),*): (#(#storage_tys),*) =
                            match __zbus__msg_body.deserialize() {
                                ::std::result::Result::Ok(r) => r,
                                // Arguments that don't deserialize, be it for their signature
                                // or for their values, are invalid ones.
                                ::std::result::Result::Err(e) => {
                                    let err = #zbus::fdo::Error::InvalidArgs(
                                        ::std::string::ToString::to_string(&e),
                                    );
                                    return __zbus__connection.reply_dbus_error(&__zbus__hdr, err).await;
                                }
                            };
                        #borrows
                    }
                },
            ),
        };

        let args_from_msg = quote! {
            #ref_items

            #hdr_init

            #msg_init

            #server_arg_decl

            #conn_arg_decl

            #header_arg_decl

            #signal_emitter_arg_decl

            #args_decl
        };

        let all_args_names = inputs.iter().filter_map(pat_ident);
        let all_args_names = quote! { #(#all_args_names,)* };

        Ok((args_from_msg, all_args_names))
    }
}

// Removes all `zbus` attributes from the given inputs.
fn clear_input_arg_attrs(inputs: &mut Punctuated<FnArg, Token![,]>) {
    for input in inputs {
        if let FnArg::Typed(t) = input {
            t.attrs.retain(|attr| !attr.path().is_ident("zbus"));
        }
    }
}

fn introspect_signal(name: &str, args: &TokenStream) -> TokenStream {
    let format_str = format!("{}<signal name=\"{name}\">", "{:indent$}");
    quote!(
        ::std::writeln!(writer, #format_str, "", indent = level).unwrap();
        {
            let level = level + 2;
            #args
        }
        ::std::writeln!(writer, "{:indent$}</signal>", "", indent = level).unwrap();
    )
}

fn introspect_method(name: &str, args: &TokenStream) -> TokenStream {
    let format_str = format!("{}<method name=\"{name}\">", "{:indent$}");
    quote!(
        ::std::writeln!(writer, #format_str, "", indent = level).unwrap();
        {
            let level = level + 2;
            #args
        }
        ::std::writeln!(writer, "{:indent$}</method>", "", indent = level).unwrap();
    )
}

fn introspect_input_args<'i>(
    inputs: &'i [PatType],
    is_signal: bool,
    cfg_attrs: &'i [&'i syn::Attribute],
) -> impl Iterator<Item = TokenStream> + 'i {
    inputs
        .iter()
        .filter_map(move |pat_type @ PatType { ty, attrs, .. }| {
            if is_special_arg(attrs) {
                return None;
            }

            let ident = pat_ident(pat_type).unwrap();
            let arg_name = quote!(#ident).to_string();
            let arg_name = arg_name.strip_prefix("r#").unwrap_or(arg_name.as_str());
            let dir = if is_signal { "" } else { " direction=\"in\"" };
            let format_str = format!(
                "{}<arg name=\"{arg_name}\" type=\"{}\"{dir}/>",
                "{:indent$}", "{}",
            );
            Some(quote!(
                #(#cfg_attrs)*
                ::std::writeln!(writer, #format_str, "", <#ty>::SIGNATURE, indent = level).unwrap();
            ))
        })
}

fn count_regular_args(inputs: &[PatType]) -> usize {
    inputs
        .iter()
        .filter(|PatType { attrs, .. }| !is_special_arg(attrs))
        .count()
}

fn is_special_arg(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("zbus") {
            return false;
        }

        let Ok(list) = &attr.meta.require_list() else {
            return false;
        };
        let Ok(nested) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        else {
            return false;
        };

        nested.iter().any(|nested_meta| {
            matches!(
                nested_meta,
                Meta::Path(path)
                if path.is_ident("object_server") ||
                    path.is_ident("connection") ||
                    path.is_ident("header") ||
                    path.is_ident("signal_emitter")
            )
        })
    })
}

fn introspect_output_arg(
    ty: &Type,
    arg_name: Option<&String>,
    cfg_attrs: &[&syn::Attribute],
) -> TokenStream {
    let arg_name_attr = match arg_name {
        Some(name) => format!("name=\"{name}\" "),
        None => String::from(""),
    };

    let format_str = format!(
        "{}<arg {arg_name_attr}type=\"{}\" direction=\"out\"/>",
        "{:indent$}", "{}",
    );
    quote!(
        #(#cfg_attrs)*
        ::std::writeln!(writer, #format_str, "", <#ty>::SIGNATURE, indent = level).unwrap();
    )
}

fn get_result_inner_type(p: &TypePath) -> syn::Result<&Type> {
    if let PathArguments::AngleBracketed(AngleBracketedGenericArguments { args, .. }) = &p
        .path
        .segments
        .last()
        .ok_or_else(|| Error::new_spanned(p, "unsupported result type"))?
        .arguments
        && let Some(syn::GenericArgument::Type(ty)) = args.first()
    {
        return Ok(ty);
    }

    Err(Error::new_spanned(p, "unhandled Result return"))
}

fn introspect_add_output_args(
    args: &mut TokenStream,
    output: &ReturnType,
    arg_names: Option<&[String]>,
    cfg_attrs: &[&syn::Attribute],
) -> syn::Result<bool> {
    let mut is_result_output = false;

    if let ReturnType::Type(_, ty) = output {
        let mut ty = ty.as_ref();

        if let Type::Path(p) = ty {
            is_result_output = p
                .path
                .segments
                .last()
                .ok_or_else(|| Error::new_spanned(ty, "unsupported output type"))?
                .ident
                == "Result";
            if is_result_output {
                ty = get_result_inner_type(p)?;
            }
        }

        if let Type::Tuple(t) = ty {
            if let Some(arg_names) = arg_names
                && t.elems.len() != arg_names.len()
            {
                return Err(Error::new_spanned(
                    ty,
                    format!(
                        "out_args specifies {} names but method returns {} values",
                        arg_names.len(),
                        t.elems.len()
                    ),
                ));
            }
            for i in 0..t.elems.len() {
                let name = arg_names.map(|names| &names[i]);
                args.extend(introspect_output_arg(&t.elems[i], name, cfg_attrs));
            }
        } else {
            // Note: The type might still serialize as a DBus struct/tuple if it has a custom
            // signature (e.g., `#[zbus(signature = "(...)")]`), but we can't detect this
            // from the Rust type structure alone.
            //
            // If out_args has exactly one name, apply it to this output.
            // If out_args has multiple names, the user likely has a type with a tuple signature,
            // but we can't generate separate <arg> elements for each field since we don't have
            // access to the individual field types. In this case, we generate a single <arg>
            // with the type's full signature and no name. The signature will be correct at runtime.
            let name = arg_names.and_then(|names| {
                if names.len() == 1 {
                    Some(&names[0])
                } else {
                    None
                }
            });
            args.extend(introspect_output_arg(ty, name, cfg_attrs));
        }
    }

    Ok(is_result_output)
}

fn get_return_type(output: &ReturnType) -> syn::Result<&Type> {
    if let ReturnType::Type(_, ty) = output {
        let ty = ty.as_ref();

        if let Type::Path(p) = ty {
            let is_result_output = p
                .path
                .segments
                .last()
                .ok_or_else(|| Error::new_spanned(ty, "unsupported property type"))?
                .ident
                == "Result";
            if is_result_output {
                return get_result_inner_type(p);
            }
        }

        Ok(ty)
    } else {
        Err(Error::new_spanned(output, "Invalid return type"))
    }
}

fn introspect_properties(
    introspection: &mut TokenStream,
    properties: BTreeMap<String, Property>,
) -> syn::Result<()> {
    for (name, prop) in properties {
        let access = if prop.read && prop.write {
            "readwrite"
        } else if prop.read {
            "read"
        } else if prop.write {
            "write"
        } else {
            unreachable!("Properties should have at least one access type");
        };
        let ty = prop.ty.unwrap();

        let doc_comments = prop.doc_comments;
        if prop.emits_changed_signal == PropertyEmitsChangedSignal::True {
            let format_str = format!(
                "{}<property name=\"{name}\" type=\"{}\" access=\"{access}\"/>",
                "{:indent$}", "{}",
            );
            introspection.extend(quote!(
                #doc_comments
                ::std::writeln!(writer, #format_str, "", <#ty>::SIGNATURE, indent = level).unwrap();
            ));
        } else {
            let emits_changed_signal = prop.emits_changed_signal.to_string();
            let annot_name = "org.freedesktop.DBus.Property.EmitsChangedSignal";
            let format_str = format!(
                "{}<property name=\"{name}\" type=\"{}\" access=\"{access}\">\n\
                    {}<annotation name=\"{annot_name}\" value=\"{emits_changed_signal}\"/>\n\
                {}</property>",
                "{:indent$}", "{}", "{:annot_indent$}", "{:indent$}",
            );
            introspection.extend(quote!(
                #doc_comments
                ::std::writeln!(
                    writer,
                    #format_str,
                    "", <#ty>::SIGNATURE, "", "", indent = level, annot_indent = level + 2,
                ).unwrap();
            ));
        }
    }

    Ok(())
}

/// The code writing `lines` as an XML comment in the introspection data.
///
/// The lines are joined into one literal and written by a runtime helper, rather than a `writeln!`
/// per line, to keep the generated code small.
pub fn to_xml_docs(lines: Vec<String>, zbus: &TokenStream) -> TokenStream {
    let mut lines: Vec<&str> = lines
        .iter()
        .skip_while(|s| is_blank(s))
        .flat_map(|s| s.split('\n'))
        .collect();

    while let Some(true) = lines.last().map(|s| is_blank(s)) {
        lines.pop();
    }

    if lines.is_empty() {
        return quote!();
    }

    let lines = lines.join("\n");

    quote!(#zbus::object_server::introspect_doc_comment(writer, level, #lines);)
}

// Like ImplItemFn, but with a semicolon at the end instead of a body block
struct ImplItemSignal {
    attrs: Vec<Attribute>,
    vis: Visibility,
    sig: Signature,
}

impl Parse for ImplItemSignal {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let attrs = input.call(Attribute::parse_outer)?;
        let vis = input.parse()?;
        let sig = input.parse()?;
        let _: Token![;] = input.parse()?;

        Ok(ImplItemSignal { attrs, vis, sig })
    }
}

#[derive(Debug)]
struct Proxy {
    // The type name
    ty: Ident,
    // The interface name
    iface_name: String,
    // The zbus crate
    zbus: TokenStream,
    // The value of the `crate` attribute, to forward to the generated proxy macro invocation.
    crate_path: Option<String>,

    // Input
    attrs: ProxyAttributes,

    // Output
    methods: TokenStream,
}

impl Proxy {
    fn new(
        ty: &Ident,
        iface_name: &str,
        attrs: ProxyAttributes,
        zbus: &TokenStream,
        crate_path: Option<String>,
    ) -> Self {
        Self {
            iface_name: iface_name.to_string(),
            ty: ty.clone(),
            zbus: zbus.clone(),
            crate_path,
            attrs,
            methods: quote!(),
        }
    }

    fn add_method(
        &mut self,
        method_info: MethodInfo,
        properties: &BTreeMap<String, Property>,
    ) -> syn::Result<()> {
        let inputs: Punctuated<PatType, Comma> = method_info
            .typed_inputs
            .iter()
            .filter(|input| {
                let a = ArgAttributes::parse(&input.attrs).unwrap();
                !a.object_server && !a.connection && !a.header && !a.signal_emitter
            })
            .cloned()
            .collect();
        let zbus = &self.zbus;
        let proxy_object = method_info
            .proxy_attrs
            .as_ref()
            .is_some_and(|attrs| attrs.object.is_some());
        let generic_property = matches!(
            method_info.method_type,
            MethodType::Property(PropertyType::Getter)
        ) && !proxy_object
            && type_borrows(get_return_type(&method_info.output)?);
        let generic_type = format_ident!("__ZbusProxyProperty");
        let ret = match &method_info.output {
            ReturnType::Type(_, ty) => {
                let ty = ty.as_ref();

                if let Type::Path(p) = ty {
                    let is_result_output = p
                        .path
                        .segments
                        .last()
                        .ok_or_else(|| Error::new_spanned(ty, "unsupported return type"))?
                        .ident
                        == "Result";
                    if is_result_output {
                        let is_prop = matches!(method_info.method_type, MethodType::Property(_));

                        if is_prop {
                            // Proxy methods always return `zbus::Result<T>`
                            let inner_ty = get_result_inner_type(p)?;
                            quote! { #zbus::Result<#inner_ty> }
                        } else {
                            quote! { #ty }
                        }
                    } else {
                        quote! { #zbus::Result<#ty> }
                    }
                } else {
                    quote! { #zbus::Result<#ty> }
                }
            }
            ReturnType::Default => quote! { #zbus::Result<()> },
        };
        let (generics, ret, where_clause) = if generic_property {
            (
                quote! { <#generic_type> },
                quote! { #zbus::Result<#generic_type> },
                quote! {
                    where
                        #generic_type: #zbus::export::serde::de::DeserializeOwned
                            + #zbus::Type
                },
            )
        } else {
            (quote! {}, ret, quote! {})
        };
        let generic_property_doc = generic_property.then(|| {
            let doc = concat!(
                "Callers select a `DeserializeOwned + Type` result with the same D-Bus ",
                "signature as the interface property.",
            );

            quote! { #[doc = #doc] }
        });
        let ident = &method_info.ident;
        let member_name = method_info.member_name;
        let mut proxy_method_attrs = quote! { name = #member_name, };
        proxy_method_attrs.extend(match method_info.method_type {
            MethodType::Signal => quote!(signal,),
            MethodType::Property(_) => {
                let emits_changed_signal = properties
                    .get(&member_name)
                    .unwrap()
                    .emits_changed_signal
                    .to_string();
                let emits_changed_signal = quote! { emits_changed_signal = #emits_changed_signal };

                quote! { property(#emits_changed_signal), }
            }
            MethodType::Other => quote!(),
        });
        if let Some(attrs) = method_info.proxy_attrs {
            if let Some(object) = attrs.object {
                proxy_method_attrs.extend(quote! { object = #object, });
            }
            match (attrs.proxy_type_name, attrs.async_object) {
                (Some(_), Some(_)) => {
                    return Err(Error::new(
                        method_info.ident.span(),
                        "`proxy_type_name` and `async_object` name the same thing; use \
                         `proxy_type_name`",
                    ));
                }
                (Some(name), None) | (None, Some(name)) => {
                    proxy_method_attrs.extend(quote! { proxy_type_name = #name, });
                }
                (None, None) => {}
            }
            if attrs.object_vec {
                proxy_method_attrs.extend(quote! { object_vec, });
            }
            if attrs.no_reply {
                proxy_method_attrs.extend(quote! { no_reply, });
            }
            if attrs.no_autostart {
                proxy_method_attrs.extend(quote! { no_autostart, });
            }
            if attrs.allow_interactive_auth {
                proxy_method_attrs.extend(quote! { allow_interactive_auth, });
            }
        }
        let cfg_attrs = method_info.cfg_attrs;
        let doc_attrs = method_info.doc_attrs;
        self.methods.extend(quote! {
            #(#cfg_attrs)*
            #(#doc_attrs)*
            #generic_property_doc
            #[zbus(#proxy_method_attrs)]
            fn #ident #generics(&self, #inputs) -> #ret
            #where_clause;
        });

        Ok(())
    }

    fn r#gen(&self) -> syn::Result<TokenStream> {
        let attrs = &self.attrs;
        let (assume_defaults, default_path, default_service, async_name, ty, methods) = (
            attrs
                .assume_defaults
                .map(|value| quote! { assume_defaults = #value, }),
            attrs
                .default_path
                .as_ref()
                .map(|value| quote! { default_path = #value, }),
            attrs
                .default_service
                .as_ref()
                .map(|value| quote! { default_service = #value, }),
            attrs
                .async_name
                .as_ref()
                .map(|value| quote! { async_name = #value, }),
            &self.ty,
            &self.methods,
        );
        let iface_name = &self.iface_name;
        let vis = match &self.attrs.visibility {
            Some(s) => parse_str::<Visibility>(s)?,
            None => Visibility::Public(Token![pub](ty.span())),
        };
        let zbus = &self.zbus;
        let crate_path = self
            .crate_path
            .as_ref()
            .map(|value| quote! { crate = #value, });
        let proxy_doc = format!("Proxy for the `{iface_name}` interface.");
        // The `proxy` feature of the `zbus` the generated code is compiled against decides whether
        // the proxy is generated, through a `zbus` macro that either forwards or drops its input.
        // The `proxy` feature of this crate can differ from it: Cargo unifies the features of host
        // dependencies, such as proc-macros and build scripts, separately from the target ones.
        Ok(quote! {
            #zbus::__if_proxy_feature! {
                #[doc = #proxy_doc]
                #[#zbus::proxy(
                    name = #iface_name,
                    #crate_path
                    #assume_defaults
                    #default_path
                    #default_service
                    #async_name
                )]
                #vis trait #ty {
                    #methods
                }
            }
        })
    }
}

fn type_borrows(ty: &Type) -> bool {
    struct FindBorrow(bool);

    impl Fold for FindBorrow {
        fn fold_type_reference(&mut self, node: TypeReference) -> TypeReference {
            self.0 = true;

            node
        }

        fn fold_lifetime(&mut self, lifetime: syn::Lifetime) -> syn::Lifetime {
            self.0 |= lifetime.ident != "static";

            lifetime
        }
    }

    let mut finder = FindBorrow(false);
    finder.fold_type(ty.clone());

    finder.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse::Parser;

    /// Property setters must name the crate the user asked for, not a literal `::zbus`.
    #[test]
    fn property_setter_honours_crate_attribute() {
        let args = Punctuated::<Meta, Token![,]>::parse_terminated
            .parse2(quote! { name = "org.freedesktop.CrateAttrTest", crate = "mybus" })
            .unwrap();
        let input: ItemImpl = parse_quote! {
            impl CrateAttrTest {
                #[zbus(property)]
                fn set_owned(&self, _value: u32) {}

                #[zbus(property)]
                fn set_borrowed(&self, _value: Variant<'_>) {}
            }
        };

        let expanded = expand(args, input).unwrap().to_string();

        assert!(
            !expanded.contains(":: zbus ::"),
            "generated code names ::zbus instead of the requested crate: {expanded}"
        );
        assert!(
            expanded.contains(":: mybus :: as_variant :: deserialize_for_property"),
            "generated code lost the value deserialization: {expanded}"
        );
    }

    /// The methods that `#[zbus(save)]` and `#[zbus(resume)]` mark are no D-Bus methods: the
    /// generated code calls them from the methods of `Interface` that save and resume the state of
    /// the interface, and nothing else.
    #[test]
    fn state_methods_are_no_dbus_methods() {
        let expanded = expand(
            args(),
            parse_quote! {
                impl StateTest {
                    fn greet(&self) {}

                    #[zbus(save)]
                    async fn save(&self) -> u64 {
                        0
                    }

                    #[zbus(resume)]
                    fn resume(&mut self, greetings: u64) {}
                }
            },
        )
        .unwrap()
        .to_string();

        for generated in [
            "fn has_state",
            "fn save_state",
            "fn read_state",
            "fn resume_state",
        ] {
            assert!(expanded.contains(generated), "no `{generated}`: {expanded}");
        }
        assert!(expanded.contains("\"Greet\""), "{expanded}");
        for member in ["\"Save\"", "\"Resume\""] {
            assert!(
                !expanded.contains(member),
                "{member} is dispatched: {expanded}"
            );
        }
    }

    /// An interface that marks no state gets none of the methods of `Interface` for a state, so
    /// that its code works with the earlier `zbus` 6 releases as well.
    #[test]
    fn an_interface_without_state_methods_saves_nothing() {
        let expanded = expand(
            args(),
            parse_quote! {
                impl StateTest {
                    fn greet(&self) {}
                }
            },
        )
        .unwrap()
        .to_string();

        assert!(!expanded.contains("has_state"), "{expanded}");
        assert!(!expanded.contains("save_state"), "{expanded}");
        assert!(!expanded.contains("InterfaceState"), "{expanded}");
    }

    #[test]
    fn save_and_resume_go_together() {
        let cases: [(ItemImpl, &str); 2] = [
            (
                parse_quote! {
                    impl StateTest {
                        #[zbus(save)]
                        fn save(&self) -> u64 {
                            0
                        }
                    }
                },
                "`#[zbus(save)]` goes with a method marked `#[zbus(resume)]`",
            ),
            (
                parse_quote! {
                    impl StateTest {
                        #[zbus(resume)]
                        fn resume(&mut self, greetings: u64) {}
                    }
                },
                "`#[zbus(resume)]` goes with a method marked `#[zbus(save)]`",
            ),
        ];

        for (input, expected) in cases {
            let error = expand(args(), input).unwrap_err().to_string();

            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn state_methods_of_another_shape_are_refused() {
        let save_shape = "`#[zbus(save)]` marks a method that takes `&self` alone";
        let resume_shape = "`#[zbus(resume)]` marks a method that takes `&mut self`, or `&self`";
        let cases: [(ItemImpl, &str); 11] = [
            (
                parse_quote! {
                    impl StateTest {
                        #[zbus(save)]
                        fn save(&mut self) -> u64 { 0 }
                        #[zbus(resume)]
                        fn resume(&mut self, greetings: u64) {}
                    }
                },
                save_shape,
            ),
            (
                parse_quote! {
                    impl StateTest {
                        #[zbus(save)]
                        fn save(&self, extra: u32) -> u64 { 0 }
                        #[zbus(resume)]
                        fn resume(&mut self, greetings: u64) {}
                    }
                },
                save_shape,
            ),
            (
                parse_quote! {
                    impl StateTest {
                        #[zbus(save)]
                        fn save(&self) {}
                        #[zbus(resume)]
                        fn resume(&mut self, greetings: u64) {}
                    }
                },
                save_shape,
            ),
            (
                parse_quote! {
                    impl StateTest {
                        #[zbus(save)]
                        fn save(&self) -> u64 { 0 }
                        #[zbus(resume)]
                        fn resume(&mut self, greetings: u64) -> bool { true }
                    }
                },
                resume_shape,
            ),
            (
                parse_quote! {
                    impl StateTest {
                        #[zbus(save)]
                        fn save(&self) -> u64 { 0 }
                        #[zbus(resume)]
                        fn resume(&mut self, greetings: u64, extra: u32) {}
                    }
                },
                resume_shape,
            ),
            (
                parse_quote! {
                    impl StateTest {
                        #[zbus(save)]
                        fn save(&self) -> u64 { 0 }
                        #[zbus(resume)]
                        fn resume(self, greetings: u64) {}
                    }
                },
                resume_shape,
            ),
            (
                parse_quote! {
                    impl StateTest {
                        #[zbus(save)]
                        fn save(&self) -> u64 { 0 }
                        #[zbus(resume)]
                        fn resume(&mut self, #[zbus(header)] greetings: u64) {}
                    }
                },
                "the state that `#[zbus(resume)]` takes is an argument with no attribute of `zbus`",
            ),
            (
                parse_quote! {
                    impl StateTest {
                        #[zbus(save)]
                        fn save(&self) -> &str { "" }
                        #[zbus(resume)]
                        fn resume(&mut self, name: &str) {}
                    }
                },
                "the state of an interface is a type of its own, not a reference",
            ),
            (
                parse_quote! {
                    impl StateTest {
                        #[zbus(save)]
                        fn save<T>(&self) -> u64 { 0 }
                        #[zbus(resume)]
                        fn resume(&mut self, greetings: u64) {}
                    }
                },
                "the method that `#[zbus(save)]` marks can't be generic",
            ),
            (
                parse_quote! {
                    impl StateTest {
                        #[zbus(save, property)]
                        fn save(&self) -> u64 { 0 }
                        #[zbus(resume)]
                        fn resume(&mut self, greetings: u64) {}
                    }
                },
                "`#[zbus(save)]` goes with no other attribute of `zbus`",
            ),
            (
                parse_quote! {
                    impl StateTest {
                        #[zbus(save)]
                        fn save(&self) -> u64 { 0 }
                        #[zbus(save)]
                        fn save_again(&self) -> u64 { 0 }
                        #[zbus(resume)]
                        fn resume(&mut self, greetings: u64) {}
                    }
                },
                "only one method of an interface can be marked `#[zbus(save)]`",
            ),
        ];

        for (input, expected) in cases {
            let error = expand(args(), input).unwrap_err().to_string();

            assert!(error.contains(expected), "{error}");
        }
    }

    /// The arguments of the `#[interface]` attribute of the interfaces of the tests above.
    fn args() -> Punctuated<Meta, Token![,]> {
        Punctuated::<Meta, Token![,]>::parse_terminated
            .parse2(quote! { name = "org.zbus.StateTest" })
            .unwrap()
    }
}
