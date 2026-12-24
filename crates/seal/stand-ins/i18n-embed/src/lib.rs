//! Stands in for `i18n-embed` in the `age` crate, which picks a language for
//! its messages with it. This one has no language, and does nothing: it is only
//! what `age`'s `src/i18n.rs` needs to compile.

use std::convert::Infallible;

pub mod unic_langid {
    pub struct LanguageIdentifier;

    impl std::str::FromStr for LanguageIdentifier {
        type Err = super::I18nEmbedError;

        fn from_str(_: &str) -> Result<Self, Self::Err> {
            Ok(LanguageIdentifier)
        }
    }
}

use unic_langid::LanguageIdentifier;

pub type I18nEmbedError = Infallible;

pub trait I18nAssets {}

impl<T> I18nAssets for T {}

pub trait LanguageLoader {}

pub trait Localizer {
    fn language_loader(&self) -> &dyn LanguageLoader;
    fn i18n_assets(&self) -> &dyn I18nAssets;
    fn select(&self, _: &[LanguageIdentifier]) -> Result<Vec<LanguageIdentifier>, I18nEmbedError>;
}

pub fn select(
    _: &dyn LanguageLoader,
    _: &dyn I18nAssets,
    _: &[LanguageIdentifier],
) -> Result<Vec<LanguageIdentifier>, I18nEmbedError> {
    Ok(Vec::new())
}

pub mod fluent {
    pub struct FluentLanguageLoader;

    impl super::LanguageLoader for FluentLanguageLoader {}

    impl FluentLanguageLoader {
        pub fn load_languages(
            &self,
            _: &dyn super::I18nAssets,
            _: &[super::LanguageIdentifier],
        ) -> Result<(), super::I18nEmbedError> {
            Ok(())
        }

        pub fn set_use_isolating(&self, _: bool) {}
    }

    #[macro_export]
    macro_rules! fluent_language_loader {
        () => {
            $crate::fluent::FluentLanguageLoader
        };
    }
    pub use fluent_language_loader;
}
