//! Stands in for `rust-embed` in the `age` crate, which embeds its translated
//! messages with it. This one embeds nothing.

#[proc_macro_derive(RustEmbed, attributes(folder))]
pub fn derive(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
    proc_macro::TokenStream::new()
}
