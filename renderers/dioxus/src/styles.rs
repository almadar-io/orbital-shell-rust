//! The native renderer uses the same compiled utility stylesheet as the web client.
//! The themes sheet is the program's compiled `themes.css`; a host paints it and never builds themes itself.

#[cfg(any(test, all(feature = "native", not(target_arch = "wasm32"))))]
use orbital_core::Value;

const BASE: &str = include_str!("../assets/css/almadar.css");
const WEB_CLIENT: &str = include_str!("../assets/css/web-client.css");

pub fn stylesheets() -> Vec<String> {
    vec![WEB_CLIENT.to_string(), BASE.to_string()]
}

/// The stylesheets a native host paints: the program's compiled themes sheet (`themes.css`, written by `orb compile` from
/// `std-theme-boot`'s THEME_SHEET), then the shared web and base sheets.
pub fn compiled_stylesheets(themes_css: String) -> Vec<String> {
    vec![themes_css, WEB_CLIENT.to_string(), BASE.to_string()]
}

/// [`compiled_stylesheets`] over the sheet written beside `program` (the program file the host opens).
pub fn compiled_stylesheets_beside(program: &std::path::Path) -> Result<Vec<String>, String> {
    let sheet = program.with_file_name(orbital_core::runtime::theme::THEME_SHEET_CSS_FILE);
    std::fs::read_to_string(&sheet)
        .map(compiled_stylesheets)
        .map_err(|e| format!("{}: the program's compiled themes sheet is missing ({e}); compile the program again", sheet.display()))
}

#[cfg(any(test, all(feature = "native", not(target_arch = "wasm32"))))]
pub(crate) fn style_with_props(base: &str, props: &Value) -> String {
    let mut style = base.trim_end_matches(';').to_string();
    let Some(fields) = props
        .as_object()
        .and_then(|props| props.get("style"))
        .and_then(Value::as_object)
    else {
        return style;
    };
    for (name, value) in fields.iter() {
        let Some(value) = value.as_str() else {
            continue;
        };
        let Some(name) = css_property_name(name.as_ref()) else {
            continue;
        };
        if !style.is_empty() {
            style.push(';');
        }
        style.push_str(&name);
        style.push(':');
        style.push_str(value);
    }
    style
}

#[cfg(any(test, all(feature = "native", not(target_arch = "wasm32"))))]
fn css_property_name(name: &str) -> Option<String> {
    if name == "cssFloat" {
        return Some("float".to_string());
    }
    if name == "--" || name == "-" {
        return None;
    }
    let is_custom = name.starts_with("--");
    let mut chars = name.chars();
    if !is_custom && !chars.next()?.is_ascii_alphabetic() && !name.starts_with('-') {
        return None;
    }
    if !name
        .chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    if is_custom {
        return Some(name.to_string());
    }
    let mut property = String::with_capacity(name.len() + 4);
    if name.starts_with("Webkit")
        || name.starts_with("Moz")
        || name.starts_with("ms") && name.chars().nth(2).is_some_and(|c| c.is_ascii_uppercase())
        || name.starts_with('O') && name.chars().nth(1).is_some_and(|c| c.is_ascii_uppercase())
    {
        property.push('-');
    }
    for (index, character) in name.chars().enumerate() {
        if character.is_ascii_uppercase() {
            if index != 0 {
                property.push('-');
            }
            property.push(character.to_ascii_lowercase());
        } else {
            property.push(character);
        }
    }
    Some(property)
}

#[cfg(test)]
mod tests {
    use super::{compiled_stylesheets, style_with_props, stylesheets};
    use orbital_core::{Value, ValueMap};

    #[test]
    fn a_compiled_sheet_is_painted_first_and_the_shared_sheets_follow() {
        let sheets = compiled_stylesheets("/* compiled */".to_string());
        assert_eq!(sheets[0], "/* compiled */");
        assert_eq!(sheets[1..], stylesheets()[..]);
    }

    #[test]
    fn projects_authored_css_properties_after_component_defaults() {
        let mut authored = ValueMap::new();
        authored.insert("minHeight".into(), Value::String("2rem".into()));
        authored.insert("--panelTone".into(), Value::String("red".into()));
        authored.insert("WebkitLineClamp".into(), Value::String("2".into()));
        let mut props = ValueMap::new();
        props.insert("style".into(), Value::Object(authored.into()));
        let projected = style_with_props("min-height:1rem", &Value::Object(props.into()));
        assert!(projected.starts_with("min-height:1rem;"));
        assert!(projected.contains("min-height:2rem"));
        assert!(projected.contains("--panelTone:red"));
        assert!(projected.contains("-webkit-line-clamp:2"));
        assert!(!projected.contains("minHeight"));
    }

    #[test]
    fn ignores_values_outside_the_declared_string_style_contract() {
        let mut authored = ValueMap::new();
        authored.insert("width".into(), Value::Int(10));
        authored.insert("color".into(), Value::String("blue".into()));
        let mut props = ValueMap::new();
        props.insert("style".into(), Value::Object(authored.into()));
        assert_eq!(
            style_with_props("", &Value::Object(props.into())),
            "color:blue"
        );
    }
}
