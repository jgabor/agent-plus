//! Which of a session's configuration options names its model.

use acp::{ConfigOption, ConfigOptionKind, ConfigSelectOptions};

#[test]
fn only_a_select_option_in_the_model_category_names_a_model() {
    let select = ConfigOptionKind::Select {
        current_value: "fake-model-1".to_owned(),
        options: ConfigSelectOptions::Ungrouped(Vec::new()),
    };
    let boolean = ConfigOptionKind::Boolean {
        current_value: true,
    };
    for (category, kind, expected) in [
        (Some("model"), &select, Some("fake-model-1")),
        (Some("mode"), &select, None),
        (None, &select, None),
        (Some("model"), &boolean, None),
    ] {
        // Its id is `model` each time, because the id doesn't decide.
        let option = ConfigOption {
            id: "model".to_owned(),
            name: "Model".to_owned(),
            description: None,
            category: category.map(str::to_owned),
            kind: kind.clone(),
        };
        assert_eq!(option.model(), expected, "{option:?}");
    }
}
