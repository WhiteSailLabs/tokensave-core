//! Forms of a Rust call that its name alone does not show.
//!
//! `panic!()` runs a macro and not a function called `panic`. The extractor
//! records the form in front of the name, and the resolver uses it to pick a
//! target. Whoever reads the stored references gets the name as written.

const MACRO_PREFIX: &str = "<rust-macro>::";

/// A call with a form that limits its possible targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallForm<'r> {
    /// `path!(...)`, with the path as written.
    Macro(&'r str),
}

/// The reference for a call of the macro `path`.
pub(super) fn encode_macro(path: &str) -> String {
    format!("{MACRO_PREFIX}{path}")
}

/// The form recorded in `reference`, if any.
pub(crate) fn decode(reference: &str) -> Option<CallForm<'_>> {
    reference.strip_prefix(MACRO_PREFIX).map(CallForm::Macro)
}

/// The reference as written in the source, without the form.
pub(crate) fn spelling(reference: &str) -> &str {
    match decode(reference) {
        Some(CallForm::Macro(path)) => path,
        None => reference,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolution::simple_ref_name;

    #[test]
    fn a_macro_call_keeps_its_name_and_its_path() {
        let encoded = encode_macro("std::panic");
        assert_eq!(decode(&encoded), Some(CallForm::Macro("std::panic")));
        assert_eq!(spelling(&encoded), "std::panic");
        assert_eq!(simple_ref_name(&encoded), "panic");
        assert_eq!(decode("std::panic"), None);
        assert_eq!(spelling("std::panic"), "std::panic");
    }
}
