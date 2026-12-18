use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::{quote, quote_spanned};
use syn::{
    parse_quote,
    visit_mut::{self, VisitMut},
    Block, ItemMod, Signature,
};

#[proc_macro_attribute]
pub fn trace_module(args: TokenStream, input: TokenStream) -> TokenStream {
    let mut module = syn::parse_macro_input!(input as ItemMod);
    let module_id = if args.is_empty() {
        0u16
    } else {
        let arg = syn::parse_macro_input!(args as syn::LitInt);
        match arg.base10_parse::<u16>() {
            Ok(v) => v,
            Err(e) => return e.to_compile_error().into(),
        }
    };
    let mut gen = Gen::new(module_id, Vec::new());
    let Some((_, items)) = &mut module.content else {
        return syn::Error::new_spanned(module, "expected inline module")
            .to_compile_error()
            .into();
    };
    for item in items.iter_mut() {
        gen.visit_item_mut(item)
    }
    let sites = gen.sites;
    if sites.len() > MAX_SITES {
        return syn::Error::new_spanned(
            module.ident,
            format!("trace module exceeds {MAX_SITES} sites"),
        )
        .to_compile_error()
        .into();
    }
    items.push(parse_quote!(pub const TRACE_MODULE:u16=#module_id;));
    items.push(parse_quote!(
        pub const TRACE_MAP: &str = concat!(#(#sites),*);
    ));
    quote!(#module).into()
}
const MAX_SITES: usize = 65_531;

struct Gen {
    locals: Vec<syn::Ident>,
    module_id: u16,
    sites: Vec<proc_macro2::TokenStream>,
    name: String,
}
impl Gen {
    fn new(module_id: u16, locals: Vec<syn::Ident>) -> Self {
        Self {
            module_id,
            locals,
            sites: Vec::new(),
            name: String::new(),
        }
    }

    fn site(&mut self, span: Span, kind: &str) -> u32 {
        let id = (u32::from(self.module_id) << 16) | (self.sites.len() as u32 + 5);
        let name = &self.name;
        let kind = kind.replace(['\t', '\n', '\r'], " ");
        self.sites.push(quote_spanned!(span=>concat!(#id,"\t",file!(),":",line!(),":",column!(),"\t",module_path!(),"::",#name,"\t",#kind,"\n")));
        id
    }
    fn function(&mut self, sig: &Signature, b: &mut Block, attrs: &mut Vec<syn::Attribute>) {
        if sig.constness.is_some() || sig.asyncness.is_some() {
            return;
        }
        let parent = std::mem::replace(&mut self.name, sig.ident.to_string());
        let id = self.site(sig.ident.span(), "enter");
        self.visit_block_mut(b);
        if let Some(i) = attrs.iter().position(|a| a.path().is_ident("capture")) {
            let attr = attrs.remove(i);
            let mut fields = vec![];
            let mut result = None;
            let parsed = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("result") {
                    result = Some(self.site(sig.ident.span(), "result"));
                    return Ok(());
                }
                let tag = if meta.path.is_ident("link") {
                    "link"
                } else if meta.path.is_ident("value") {
                    "value"
                } else {
                    return Err(meta.error("expected link(name), value(name) or result"));
                };
                meta.parse_nested_meta(|field| {
                    let arg = field
                        .path
                        .get_ident()
                        .ok_or_else(|| field.error("expected parameter name"))?;
                    let key = self.site(arg.span(), &format!("{tag} {arg}"));
                    fields.push(quote!(::axile_trace::value(#key,&#arg);));
                    Ok(())
                })
            });
            if let Err(e) = parsed {
                let err = e.to_compile_error();
                b.stmts.insert(0, parse_quote!(#err;));
            }
            if let Some(key) = result {
                *b = parse_quote!({#[allow(clippy::redundant_closure_call)] let __result=(|| #b)();::axile_trace::value(#key,&__result);__result});
            }
            b.stmts.insert(0, parse_quote!({#(#fields)*}));
        }
        self.name = parent;
        let guard = syn::Ident::new("__trace_guard", Span::mixed_site());
        b.stmts
            .insert(0, parse_quote!(let #guard=::axile_trace::enter(#id);));
        if let Some(i) = attrs.iter().position(|a| a.path().is_ident("record")) {
            let attr = attrs.remove(i);
            let path = match attr.parse_args::<syn::Path>() {
                Ok(p) => p,
                Err(e) => {
                    let e = e.into_compile_error();
                    b.stmts.insert(0, parse_quote!(#e;));
                    return;
                }
            };
            let mut inputs = vec![];
            for arg in &sig.inputs {
                if let syn::FnArg::Typed(t) = arg {
                    if let syn::Pat::Ident(p) = &*t.pat {
                        let a = &p.ident;
                        inputs.push(quote!(#path::Capture::capture(&#a,stringify!(#a));));
                    }
                }
            }
            let out = &sig.output;
            *b = parse_quote!({#path::record(|| {#(#inputs)* let result=(|| #out #b)(); #path::Capture::capture(&result,"result"); result})});
        }
    }
}
impl VisitMut for Gen {
    fn visit_block_mut(&mut self, block: &mut Block) {
        visit_mut::visit_block_mut(self, block);
        if self.locals.is_empty() {
            return;
        }
        for i in (0..block.stmts.len()).rev() {
            let syn::Stmt::Local(local) = &block.stmts[i] else {
                continue;
            };
            let syn::Pat::Ident(binding) = &local.pat else {
                continue;
            };
            let name = &binding.ident;
            if local.init.is_some() && local.attrs.is_empty() && self.locals.contains(name) {
                let site = self.site(name.span(), &format!("local {name}"));
                block
                    .stmts
                    .insert(i + 1, parse_quote!(::axile_trace::value(#site, &#name);));
            }
        }
    }

    fn visit_item_fn_mut(&mut self, f: &mut syn::ItemFn) {
        self.function(&f.sig, &mut f.block, &mut f.attrs)
    }
    fn visit_impl_item_fn_mut(&mut self, f: &mut syn::ImplItemFn) {
        self.function(&f.sig, &mut f.block, &mut f.attrs)
    }
    fn visit_item_static_mut(&mut self, _: &mut syn::ItemStatic) {}
    fn visit_impl_item_const_mut(&mut self, _: &mut syn::ImplItemConst) {}
    fn visit_item_mod_mut(&mut self, _: &mut ItemMod) {}
    fn visit_item_const_mut(&mut self, _: &mut syn::ItemConst) {}
    fn visit_expr_const_mut(&mut self, _: &mut syn::ExprConst) {}
    fn visit_expr_async_mut(&mut self, _: &mut syn::ExprAsync) {}
    fn visit_expr_if_mut(&mut self, f: &mut syn::ExprIf) {
        visit_mut::visit_expr_if_mut(self, f);
        let yes = self.site(f.if_token.span, "then");
        f.then_branch
            .stmts
            .insert(0, parse_quote!(::axile_trace::event(#yes);));
        let no = self.site(f.if_token.span, "else");
        if let Some((_, other)) = &mut f.else_branch {
            if let syn::Expr::Block(block) = &mut **other {
                block
                    .block
                    .stmts
                    .insert(0, parse_quote!(::axile_trace::event(#no);));
            } else {
                **other = parse_quote!({::axile_trace::event(#no);#other});
            }
        } else {
            f.else_branch = Some((
                Default::default(),
                parse_quote!({::axile_trace::event(#no);}),
            ));
        }
    }
    fn visit_expr_match_mut(&mut self, f: &mut syn::ExprMatch) {
        visit_mut::visit_expr_match_mut(self, f);
        for arm in &mut f.arms {
            let pat = &arm.pat;
            let id = self.site(
                arm.fat_arrow_token.spans[0],
                &format!("match {}", quote!(#pat)),
            );
            let body = &arm.body;
            arm.body = parse_quote!({::axile_trace::event(#id);#body});
        }
    }
}

/// Instrument an existing impl without moving its methods into another module.
#[proc_macro_attribute]
pub fn trace_impl(args: TokenStream, input: TokenStream) -> TokenStream {
    let args = syn::parse_macro_input!(args with syn::punctuated::Punctuated::<syn::Ident,syn::Token![,]>::parse_terminated);
    let mut item = syn::parse_macro_input!(input as syn::ItemImpl);
    let mut args = args.into_iter();
    let Some(map) = args.next() else {
        return syn::Error::new_spanned(item, "expected MAP_<id>")
            .into_compile_error()
            .into();
    };
    let Some(module_id) = map
        .to_string()
        .rsplit('_')
        .next()
        .and_then(|s| s.parse::<u16>().ok())
    else {
        return syn::Error::new_spanned(map, "expected MAP_<id>")
            .into_compile_error()
            .into();
    };
    let mut gen = Gen::new(module_id, args.collect());
    gen.visit_item_impl_mut(&mut item);
    let sites = gen.sites;
    if sites.len() > MAX_SITES {
        return syn::Error::new_spanned(map, "too many sites")
            .into_compile_error()
            .into();
    }
    quote!(#item pub(super) const #map:&str=concat!(#(#sites),*);).into()
}

#[proc_macro_derive(TraceVariant)]
pub fn variant(input: TokenStream) -> TokenStream {
    let item = syn::parse_macro_input!(input as syn::ItemEnum);
    let name = item.ident;
    let arms = item.variants.iter().map(|v| {
        let id = &v.ident;
        let docs: Vec<_> = v
            .attrs
            .iter()
            .filter_map(|a| match &a.meta {
                syn::Meta::NameValue(m) if m.path.is_ident("doc") => Some(&m.value),
                _ => None,
            })
            .collect();
        quote!(Self::#id{..}=>(stringify!(#id),concat!(#(#docs),*)))
    });
    quote!(impl #name { pub(crate) fn trace_variant(&self)->(&'static str,&'static str) {match self {#(#arms),*}} }).into()
}
