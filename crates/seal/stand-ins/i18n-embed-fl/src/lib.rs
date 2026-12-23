//! Stands in for `i18n-embed-fl` in the `age` crate, which looks up its
//! messages with it. Here, a message's text is its ID.

#[macro_export]
macro_rules! fl {
    ($loader:expr, $id:literal $(, $($args:tt)*)?) => {
        String::from($id)
    };
}
