//! Version-aware `Deserialize` implementations for structs.

use crate::{
    structs::{FieldInfo, StructExpansion, discriminators, inner_option_type},
    support::{
        decoding_selects, type_deserialization_guard, unavailable_decode_error,
    },
};
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use std::collections::BTreeMap;
use syn::ext::IdentExt;

/// The local variables of one decoding: a slot per field, and a raw JSON
/// value per wire name that several fields share.
struct Slots {
    fields: BTreeMap<String, syn::Ident>,
    raw: BTreeMap<String, syn::Ident>,
}

impl Slots {
    fn field(&self, field: &FieldInfo) -> &syn::Ident {
        &self.fields[&field.ident.to_string()]
    }
}

/// The strongest of the `Takes` that the expressions give, or `Nothing`
/// without any.
fn strongest(takes: impl Iterator<Item = TokenStream2>) -> TokenStream2 {
    takes
        .reduce(|strongest, takes| {
            quote! { ::core::cmp::Ord::max(#strongest, #takes) }
        })
        .unwrap_or_else(|| quote! { ::qapi::__private::Takes::Nothing })
}

impl StructExpansion<'_> {
    fn slots(&mut self) -> Slots {
        let fields = self
            .fields
            .iter()
            .map(|field| {
                let slot =
                    self.names.ident(&format!("field_{}", field.ident.unraw()));
                (field.ident.to_string(), slot)
            })
            .collect();
        let raw = self
            .shared_wires()
            .into_keys()
            .collect::<Vec<_>>()
            .into_iter()
            .map(|wire| {
                let encoded: String =
                    wire.bytes().map(|byte| format!("{byte:02x}")).collect();
                let raw = self.names.ident(&format!("raw_{encoded}"));
                (wire, raw)
            })
            .collect();
        Slots { fields, raw }
    }

    /// In a peer's version scope, refuse a value without a field that the
    /// version requires.
    fn required_checks(
        &self,
        result: &syn::Ident,
        error_ty: &TokenStream2,
    ) -> TokenStream2 {
        let checks = self
            .fields
            .iter()
            .filter(|field| field.attrs.required.is_some())
            .map(|field| {
                let ident = &field.ident;
                let message = format!(
                    "{}: missing required field `{}`",
                    self.name_str,
                    field.wire()
                );
                let active = field.active();
                quote! {
                    if ::qapi::scoped_qemu_version().is_some() && #active && #result.#ident.is_none() {
                        return ::core::result::Result::Err(<#error_ty as ::qapi::__private::serde::de::Error>::custom(#message));
                    }
                }
            });
        quote! { #(#checks)* }
    }

    /// Decode the raw value of a shared wire name into the one version
    /// alternate of `group` that decoding selects, keeping that alternate's
    /// error. In a scope that none of them is active in, the value is
    /// refused.
    fn decode_alternates(
        &self,
        slots: &Slots,
        (wire, group): (&str, &[&FieldInfo]),
        raw_value: &syn::Ident,
        error: &syn::Ident,
        error_ty: &TokenStream2,
    ) -> TokenStream2 {
        let raw = &slots.raw[wire];
        let branches = group.iter().enumerate().map(|(index, field)| {
            let slot = slots.field(field);
            let inner =
                inner_option_type(&field.ty).expect("alternates are options");
            let latest = index == 0;
            let selected = decoding_selects(quote! { #latest }, field.active());
            let context = format!("{}.{}: {{}}", self.name_str, wire);
            quote! {
                if #selected {
                    #slot = ::core::option::Option::Some(
                        ::qapi::__private::serde_json::from_value::<#inner>(#raw_value).map_err(|#error| {
                            <#error_ty as ::qapi::__private::serde::de::Error>::custom(::std::format!(#context, #error))
                        })?,
                    );
                } else
            }
        });
        let unavailable = unavailable_decode_error(&self.path(group[0]));
        quote! {
            if let ::core::option::Option::Some(#raw_value) = #raw {
                #(#branches)* {
                    return ::core::result::Result::Err(#unavailable);
                }
            }
        }
    }

    /// Declare the slots of the shared wire names' alternates.
    fn alternate_slots(&self, slots: &Slots) -> TokenStream2 {
        let declarations =
            self.shared_wires().into_values().flatten().map(|field| {
                let slot = slots.field(field);
                let ty = &field.ty;
                quote! { let mut #slot: #ty = ::core::option::Option::None; }
            });
        quote! { #(#declarations)* }
    }

    /// The value of a field once its slot is filled: an `Option` as it is,
    /// any other type required.
    fn finish_field(
        &self,
        slots: &Slots,
        field: &FieldInfo,
        error_ty: &TokenStream2,
    ) -> TokenStream2 {
        let slot = slots.field(field);
        let ident = &field.ident;
        if field.is_option() {
            quote! { #ident: #slot }
        } else {
            let missing = self.missing_field(&field.wire(), error_ty);
            quote! {
                #ident: #slot.ok_or_else(|| #missing)?
            }
        }
    }

    /// The error for a member that the value lacks, named with the type as
    /// the expansion's other errors are.
    fn missing_field(
        &self,
        wire: &str,
        error_ty: &TokenStream2,
    ) -> TokenStream2 {
        let message = format!("{}: missing field `{wire}`", self.name_str);
        quote! { <#error_ty as ::qapi::__private::serde::de::Error>::custom(#message) }
    }

    /// A struct without flattened fields: decoded as a map, key by key.
    pub(crate) fn de_plain(&mut self) -> syn::Result<TokenStream2> {
        let name = self.name;
        let name_str = self.name_str.clone();
        let deserializer_ty = self.names.ty("Deserializer");
        let deserializer = self.names.ident("deserializer");
        let visitor_ty = self.names.ty("Visitor");
        let access_ty = self.names.ty("MapAccess");
        let access = self.names.ident("access");
        let formatter = self.names.ident("formatter");
        let key = self.names.ident("key");
        let result = self.names.ident("result");
        let raw_value = self.names.ident("raw_value");
        let error = self.names.ident("error");
        let slots = self.slots();
        let error_ty = quote! { #access_ty::Error };
        let type_guard = type_deserialization_guard(name, self.ta);
        let shared = self.shared_wires();

        let mut declarations = Vec::new();
        let mut arms = Vec::new();
        for field in self.fields {
            if shared.contains_key(&field.wire()) {
                continue;
            }
            let slot = slots.field(field);
            let wire = field.wire();
            let ty = inner_option_type(&field.ty).unwrap_or(&field.ty);
            declarations.push(quote! { let mut #slot: ::core::option::Option<#ty> = ::core::option::Option::None; });
            arms.push(quote! {
                #wire => { #slot = ::core::option::Option::Some(::qapi::__private::serde::de::MapAccess::next_value::<#ty>(&mut #access)?); }
            });
        }
        for (wire, raw) in &slots.raw {
            declarations.push(quote! { let mut #raw: ::core::option::Option<::qapi::__private::serde_json::Value> = ::core::option::Option::None; });
            arms.push(quote! {
                #wire => { #raw = ::core::option::Option::Some(::qapi::__private::serde::de::MapAccess::next_value::<::qapi::__private::serde_json::Value>(&mut #access)?); }
            });
        }
        let alternate_slots = self.alternate_slots(&slots);
        let alternates = shared.iter().map(|(wire, group)| {
            self.decode_alternates(
                &slots,
                (wire, group),
                &raw_value,
                &error,
                &error_ty,
            )
        });
        let values: Vec<_> = self
            .fields
            .iter()
            .map(|field| self.finish_field(&slots, field, &error_ty))
            .collect();
        let required = self.required_checks(&result, &error_ty);
        Ok(quote! {
            #[allow(deprecated)]
            impl<'de> ::qapi::__private::serde::Deserialize<'de> for #name {
                fn deserialize<#deserializer_ty>(#deserializer: #deserializer_ty) -> ::core::result::Result<Self, #deserializer_ty::Error>
                where #deserializer_ty: ::qapi::__private::serde::Deserializer<'de> {
                    #type_guard
                    struct #visitor_ty;
                    impl<'de> ::qapi::__private::serde::de::Visitor<'de> for #visitor_ty {
                        type Value = #name;
                        fn expecting(&self, #formatter: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                            ::core::fmt::Formatter::write_str(#formatter, #name_str)
                        }
                        fn visit_map<#access_ty>(self, mut #access: #access_ty) -> ::core::result::Result<Self::Value, #access_ty::Error>
                        where #access_ty: ::qapi::__private::serde::de::MapAccess<'de> {
                            #(#declarations)*
                            while let ::core::option::Option::Some(#key) = ::qapi::__private::serde::de::MapAccess::next_key::<::qapi::__private::Key<'de>>(&mut #access)? {
                                match #key.as_str() {
                                    #(#arms)*
                                    _ => { let _ = ::qapi::__private::serde::de::MapAccess::next_value::<::qapi::__private::serde::de::IgnoredAny>(&mut #access)?; }
                                }
                            }
                            #alternate_slots
                            #(#alternates)*
                            let #result = #name { #(#values),* };
                            #required
                            ::core::result::Result::Ok(#result)
                        }
                    }
                    ::qapi::__private::serde::Deserializer::deserialize_map(#deserializer, #visitor_ty)
                }
            }
        })
    }

    /// The wire tag of the branch that the union field decodes from
    /// `object`, as an `Option<String>`: the value of the member that is
    /// the discriminator in the peer's release, or unscoped in the newest
    /// that the build represents. A discriminator that shares its wire
    /// name gives the tag where it is the alternate that decoding selects.
    /// A value that does not decode fails with `failed`, which makes the
    /// error of the member's wire name, or without it names no branch.
    /// `tag` and `raw_value` name locals.
    fn branch_tag(
        &self,
        object: &syn::Ident,
        [tag, raw_value]: [&syn::Ident; 2],
        failed: Option<&dyn Fn(&str) -> TokenStream2>,
    ) -> TokenStream2 {
        let discriminators = discriminators(self.fields);
        let single = discriminators.len() == 1;
        let shared = self.shared_wires();
        let tags = discriminators.iter().map(|field| {
            let wire = field.wire();
            let ty = inner_option_type(&field.ty).unwrap_or(&field.ty);
            let decoded = quote! {
                ::qapi::__private::serde_json::from_value::<#ty>(::core::clone::Clone::clone(#raw_value))
            };
            let value = match failed {
                Some(failed) => {
                    let failed = failed(&wire);
                    quote! {
                        match #object.get(#wire) {
                            ::core::option::Option::Some(#raw_value) => ::core::option::Option::Some(
                                ::std::string::ToString::to_string(&#decoded.map_err(#failed)?),
                            ),
                            ::core::option::Option::None => ::core::option::Option::None,
                        }
                    }
                }
                None => quote! {
                    match #object.get(#wire).map(|#raw_value| #decoded) {
                        ::core::option::Option::Some(::core::result::Result::Ok(#raw_value)) => {
                            ::core::option::Option::Some(::std::string::ToString::to_string(&#raw_value))
                        }
                        _ => ::core::option::Option::None,
                    }
                },
            };
            let discriminates = (!single).then(|| {
                decoding_selects(
                    {
                        let newest = field.discriminates_at_newest();
                        quote! { #newest }
                    },
                    field.discriminates(),
                )
            });
            let alternate = shared.get(&wire).map(|group| {
                let latest = std::ptr::eq(group[0], *field);
                decoding_selects(quote! { #latest }, field.active())
            });
            match (discriminates, alternate) {
                (None, None) => value,
                (Some(selected), None) | (None, Some(selected)) => quote! {
                    if #selected { #value } else { ::core::option::Option::None }
                },
                (Some(discriminates), Some(alternate)) => quote! {
                    if #discriminates && #alternate { #value } else { ::core::option::Option::None }
                },
            }
        });
        // In each release one member is the discriminator (see
        // `check_discriminator_runs`): the first that has a tag gives it.
        quote! { {
            let mut #tag: ::core::option::Option<::std::string::String> = ::core::option::Option::None;
            #(
                if ::core::option::Option::is_none(&#tag) {
                    #tag = #tags;
                }
            )*
            #tag
        } }
    }

    /// The wire names the struct decodes from an object: its members', its
    /// flattened bases' and its union branches', and `data` for a historical
    /// simple union. A flattened struct that holds it buffers only these. It
    /// takes those that have a member of the release that decoding reads
    /// the object as, and otherwise what its flattened fields take: the
    /// union field for the branch that the object selects.
    pub(crate) fn members_impl(&mut self) -> TokenStream2 {
        let name = self.name;
        let wire = self.names.ident("wire");
        let branch = self.names.ident("branch");
        let object = self.names.ident("object");
        let tag = self.names.ident("tag");
        let raw_value = self.names.ident("raw_value");
        let mut wires: std::collections::BTreeSet<String> =
            self.members().map(FieldInfo::wire).collect();
        let current = wires.iter().map(|wire| {
            let current = self.wire_current(wire);
            quote! { #wire => #current, }
        });
        let own_takes = quote! {
            (match #wire { #(#current)* _ => false })
        };
        if !self.ta.simple_union.is_empty() {
            wires.insert("data".to_owned());
        }
        let own = if wires.is_empty() {
            quote! { false }
        } else {
            let wires = wires.iter();
            quote! { ::core::matches!(#wire, #(#wires)|*) }
        };
        let flattened =
            self.fields.iter().filter(|field| field.is_flattened()).map(
                |field| {
                    let ty = &field.ty;
                    quote! { || {
                        #[allow(unused_imports)]
                        use ::qapi::__private::{KnowsAll as _, KnowsSome as _};
                        #[allow(clippy::needless_borrow)]
                        (&::qapi::__private::Probe::<#ty>::NEW).knows(#wire)
                    } }
                },
            );
        let flattened_takes = strongest(
            self.fields.iter().filter(|field| field.is_flattened()).map(
                |field| {
                    if field.attrs.union_field.is_some() {
                        let tag =
                            self.branch_tag(&object, [&tag, &raw_value], None);
                        let takes = self.flattened_takes(
                            field,
                            &wire,
                            &quote! { ::core::option::Option::as_deref(&#branch) },
                            &object,
                        );
                        quote! { {
                            let #branch: ::core::option::Option<::std::string::String> = #tag;
                            #takes
                        } }
                    } else {
                        self.flattened_takes(
                            field,
                            &wire,
                            &quote! { ::core::option::Option::None },
                            &object,
                        )
                    }
                },
            ),
        );
        quote! {
            #[allow(deprecated)]
            impl ::qapi::__private::QapiMembers for #name {
                fn knows(#wire: &str) -> bool {
                    #own #(#flattened)*
                }
                fn takes(
                    #wire: &str,
                    _: ::core::option::Option<&str>,
                    #object: &::qapi::__private::serde_json::Map<::std::string::String, ::qapi::__private::serde_json::Value>,
                ) -> ::qapi::__private::Takes {
                    if #own_takes {
                        return ::qapi::__private::Takes::Member;
                    }
                    #flattened_takes
                }
            }
        }
    }

    /// A struct with flattened bases or a union: decoded from the JSON
    /// object, whose members the struct's fields take out before the
    /// bases decode the rest and the union its branch.
    ///
    /// A full-history type can hold a wire name twice, as a member and
    /// in a flattened field: QEMU 9.1 moved `handle` from the members
    /// of `SevInfo` into a branch. A member that is none of the release
    /// that decoding reads the object as therefore leaves the value to a
    /// flattened field that holds it. Where none does, it keeps the
    /// value, as the lone member of a plain struct does:
    /// `qapi::__private::take_member` decides, and keeps for a branch
    /// written by hand the members that it decoded before.
    pub(crate) fn de_flattened(&mut self) -> syn::Result<TokenStream2> {
        let name = self.name;
        let name_str = self.name_str.clone();
        let deserializer_ty = self.names.ty("Deserializer");
        let deserializer = self.names.ident("deserializer");
        let map = self.names.ident("map");
        let kept = self.names.ident("kept");
        let object = self.names.ident("object");
        let payload = self.names.ident("payload");
        let tag = self.names.ident("tag");
        let branch_tag = self.names.ident("branch_tag");
        let flat_takes = self.names.ident("flat_takes");
        let wire_var = self.names.ident("wire");
        let result = self.names.ident("result");
        let raw_value = self.names.ident("raw_value");
        let error = self.names.ident("error");
        let slots = self.slots();
        let error_ty = quote! { #deserializer_ty::Error };
        let type_guard = type_deserialization_guard(name, self.ta);
        let custom = |message: TokenStream2| {
            quote! { <#error_ty as ::qapi::__private::serde::de::Error>::custom(#message) }
        };
        let shared = self.shared_wires();
        let discriminators = discriminators(self.fields);

        let has_union =
            self.fields.iter().any(|field| field.attrs.union_field.is_some());
        // Without a flattened base, which reads the map after the
        // members leave it, the payload takes the map itself.
        let has_base = self.fields.iter().any(|field| {
            field.is_flattened() && field.attrs.union_field.is_none()
        });
        let has_members = self.members().next().is_some();

        // The wire tag of the branch, which says what the union field
        // holds, read before the members take their values out.
        let branch_tag_value = has_union.then(|| {
            let failed = |wire: &str| {
                let context = format!("{name_str}.{wire}: {{}}");
                let failed =
                    custom(quote! { ::std::format!(#context, #error) });
                quote! { |#error| #failed }
            };
            let value =
                self.branch_tag(&map, [&tag, &raw_value], Some(&failed));
            quote! {
                let #branch_tag: ::core::option::Option<::std::string::String> = #value;
            }
        });
        // How the flattened bases and the branch of the union hold a
        // wire name of the object.
        let flat_takes_closure = has_members.then(|| {
            let bases = strongest(
                self.fields
                    .iter()
                    .filter(|field| {
                        field.is_flattened()
                            && field.attrs.union_field.is_none()
                    })
                    .map(|field| {
                        self.flattened_takes(
                            field,
                            &wire_var,
                            &quote! { ::core::option::Option::None },
                            &object,
                        )
                    }),
            );
            let branch = strongest(
                self.fields
                    .iter()
                    .filter(|field| field.attrs.union_field.is_some())
                    .map(|field| {
                        self.flattened_takes(
                            field,
                            &wire_var,
                            &quote! { ::core::option::Option::as_deref(&#branch_tag) },
                            &object,
                        )
                    }),
            );
            quote! {
                let mut #kept = ::qapi::__private::serde_json::Map::new();
                let #flat_takes = |
                    #wire_var: &str,
                    #object: &::qapi::__private::serde_json::Map<::std::string::String, ::qapi::__private::serde_json::Value>,
                | -> (::qapi::__private::Takes, ::qapi::__private::Takes) {
                    (#bases, #branch)
                };
            }
        });
        // The value of a wire name for the `members` that have it.
        let taken = |wire: &str, members: &[&FieldInfo]| {
            let current =
                members.iter().map(|member| self.member_current(member));
            quote! {
                ::qapi::__private::take_member(
                    &mut #map,
                    &mut #kept,
                    #wire,
                    false #(|| #current)*,
                    &#flat_takes,
                )
            }
        };
        // The discriminators decode first, then the other members.
        let (mut first, mut rest) = (Vec::new(), Vec::new());
        for field in self.members() {
            let wire = field.wire();
            if shared.contains_key(&wire) {
                continue;
            }
            let slot = slots.field(field);
            let context = format!("{name_str}.{wire}: {{}}");
            let failed = custom(quote! { ::std::format!(#context, #error) });
            let taken = taken(&wire, &[field]);
            let ty = inner_option_type(&field.ty).unwrap_or(&field.ty);
            let decode = quote! {
                let #slot: ::core::option::Option<#ty> = match #taken {
                    ::core::option::Option::Some(#raw_value) => ::core::option::Option::Some(
                        ::qapi::__private::serde_json::from_value::<#ty>(#raw_value).map_err(|#error| #failed)?,
                    ),
                    ::core::option::Option::None => ::core::option::Option::None,
                };
            };
            if field.attrs.discriminator.is_empty() {
                rest.push(decode);
            } else {
                first.push(decode);
            }
        }
        for (wire, group) in &shared {
            let raw = &slots.raw[wire];
            let taken = taken(wire, group);
            let alternates = self.decode_alternates(
                &slots,
                (wire, group),
                &raw_value,
                &error,
                &error_ty,
            );
            let decode = quote! {
                let #raw = #taken;
                #alternates
            };
            if group.iter().all(|field| field.attrs.discriminator.is_empty()) {
                rest.push(decode);
            } else {
                first.push(decode);
            }
        }
        let alternate_slots = self.alternate_slots(&slots);

        // The branch decodes what the members leave in the object, and
        // what they keep for it.
        let union_payload = has_union.then(|| {
            let simple = self.simple_union_layout(true);
            let missing = self.missing_field("data", &error_ty);
            let (data, left) = if has_base {
                (
                    quote! { #map.get("data").cloned() },
                    quote! { ::core::clone::Clone::clone(&#map) },
                )
            } else {
                (
                    quote! { #map.remove("data") },
                    quote! { ::core::mem::take(&mut #map) },
                )
            };
            quote! {
                let #payload = if #simple {
                    #data.or_else(|| #kept.remove("data")).ok_or_else(|| #missing)?
                } else {
                    let mut #object = #left;
                    ::core::iter::Extend::extend(&mut #object, #kept);
                    ::qapi::__private::serde_json::Value::Object(#object)
                };
            }
        });

        let mut flattened = Vec::new();
        for field in self.fields.iter().filter(|field| field.is_flattened()) {
            let slot = slots.field(field);
            let ty = &field.ty;
            let decode = if field.attrs.union_field.is_some() {
                let branch_ty = inner_option_type(ty).unwrap_or(ty);
                let failed = custom(quote! { #error });
                let dispatch = quote! {
                    <#branch_ty as ::qapi::QapiFlatUnion>::deserialize_variant_value(
                        #tag,
                        #payload,
                    ).map_err(|#error| #failed)?
                };
                let decode = match discriminators.as_slice() {
                    [single] if !single.is_option() => {
                        let missing =
                            self.missing_field(&single.wire(), &error_ty);
                        let dispatch = if field.is_option() {
                            quote! { ::core::option::Option::Some(#dispatch) }
                        } else {
                            dispatch
                        };
                        quote! {
                            match #branch_tag.as_deref() {
                                ::core::option::Option::Some(#tag) => #dispatch,
                                ::core::option::Option::None => return ::core::result::Result::Err(#missing),
                            }
                        }
                    }
                    _ => quote! {
                        match #branch_tag.as_deref() {
                            ::core::option::Option::Some(#tag) => ::core::option::Option::Some(#dispatch),
                            ::core::option::Option::None => ::core::option::Option::None,
                        }
                    },
                };
                quote! { { #decode } }
            } else {
                let context = format!("{name_str}: {{}}");
                let failed =
                    custom(quote! { ::std::format!(#context, #error) });
                quote! {
                    ::qapi::__private::serde_json::from_value::<#ty>(::qapi::__private::serde_json::Value::Object(::core::clone::Clone::clone(&#map)))
                        .map_err(|#error| #failed)?
                }
            };
            // A gated field is an Option (see `gen_struct`).
            let decode = match self.flattened_selected(field) {
                Some(selected) => quote! {
                    if #selected { #decode } else { ::core::option::Option::None }
                },
                None => decode,
            };
            flattened.push(quote! { let #slot: #ty = #decode; });
        }

        let values: Vec<_> = self
            .fields
            .iter()
            .map(|field| {
                let ident = &field.ident;
                let slot = slots.field(field);
                if field.is_flattened() || shared.contains_key(&field.wire()) {
                    quote! { #ident: #slot }
                } else {
                    self.finish_field(&slots, field, &error_ty)
                }
            })
            .collect();
        let required = self.required_checks(&result, &error_ty);
        let map_mut =
            (has_members || (has_union && !has_base)).then(|| quote! { mut });
        Ok(quote! {
            #[allow(deprecated)]
            impl<'de> ::qapi::__private::serde::Deserialize<'de> for #name {
                fn deserialize<#deserializer_ty>(#deserializer: #deserializer_ty) -> ::core::result::Result<Self, #deserializer_ty::Error>
                where #deserializer_ty: ::qapi::__private::serde::Deserializer<'de> {
                    #type_guard
                    let #map_mut #map = ::qapi::__private::deserialize_object(
                        #deserializer,
                        #name_str,
                        <Self as ::qapi::__private::QapiMembers>::knows,
                    )?;
                    #alternate_slots
                    #branch_tag_value
                    #flat_takes_closure
                    #(#first)*
                    #(#rest)*
                    #union_payload
                    #(#flattened)*
                    let #result = #name { #(#values),* };
                    #required
                    ::core::result::Result::Ok(#result)
                }
            }
        })
    }
}
