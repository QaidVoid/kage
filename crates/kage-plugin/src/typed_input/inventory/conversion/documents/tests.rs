use super::*;

#[test]
fn authored_rendering_preserves_empty_sections_and_explicit_empty_bindings() {
    let input = "[ui]\n[keybindings]\nbindings = {}";
    let text = settings(Root::User, input).unwrap();
    assert_eq!(text, "ui { }\nkeybindings { bindings = {} }\n");
    assert_eq!(settings(Root::User, input).unwrap(), text);
}
