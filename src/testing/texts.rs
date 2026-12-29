//! Checks a program's texts against its code: every text that the code asks for is in English, no text is
//! unused, and the code has no words for the user in it. The other languages may have only keys that English
//! has, with the same `{name}`s and all number forms. (A text that is missing in one of them is no fault: it
//! is shown in English.)

use std::collections::HashSet;

use super::source_files;
use crate::App;
use crate::lang::{BUILT_IN, Text, Texts, built_in, number_form, parse};

/// What to check. The program has a test that fills this in and calls [`run`](Checks::run).
pub struct Checks<'a> {
    pub app: &'static App,
    /// The folders with its code. (Files called `lang.rs` and `lang_tests.rs` are
    /// skipped, because the texts in them are examples.)
    pub code_folders: &'a [&'a str],
    /// Some keys are put together in the code, such as `format!("month.{n}")`. This has how they start,
    /// "month.": all texts whose keys start so count as used.
    pub key_starts: &'a [&'a str],
    /// Keys that the code asks for in another way than `t!("…")`: from a table, say.
    pub other_keys: Vec<String>,
}

impl Checks<'_> {
    /// Panics with a list of all mistakes, if there are any.
    pub fn run(&self) {
        let mistakes = self.find_mistakes();
        assert!(mistakes.is_empty(), "{mistakes:#?}");
    }

    fn find_mistakes(&self) -> Vec<String> {
        // The program's English texts and this library's: the program may ask for those too.
        let english = built_in(self.app, "en");
        let mut mistakes = vec![];
        let mut used = HashSet::new();
        for (file, source) in without_examples(source_files(self.code_folders)) {
            mistakes.extend(
                words_in(&source, self.app.name)
                    .iter()
                    .map(|words| format!("{file}: words in the code: {words}")),
            );
            for key in keys_in(&source) {
                if !english.contains_key(&key) {
                    mistakes.push(format!("{file}: {key} isn't in English"));
                }
                used.insert(key);
            }
        }
        for key in &self.other_keys {
            if !english.contains_key(key) {
                mistakes.push(format!("{key} isn't in English"));
            }
            used.insert(key.clone());
        }
        for (code, file) in self.app.languages {
            // (Without this check a file that can't be read would go unnoticed: all texts would just be in
            // English.)
            if let Err(e) = file.parse::<toml::Table>() {
                mistakes.push(format!("{code}.toml doesn't read: {e}"));
            }
            let texts = parse(file);
            if *code == "en" {
                // (The program may have its own words for a text of this library. Its code doesn't ask for
                // that text, but the library does.)
                if *file != BUILT_IN[0].1 {
                    let library_texts = parse(BUILT_IN[0].1);
                    mistakes.extend(unfilled_names(&texts, &library_texts));
                    used.extend(library_texts.into_keys());
                }
                let is_used = |key: &String| {
                    used.contains(key) || self.key_starts.iter().any(|start| key.starts_with(start))
                };
                let left_over = texts.keys().filter(|key| !is_used(key));
                mistakes.extend(left_over.map(|key| format!("en: nothing asks for {key}")));
            } else {
                mistakes.extend(differences(code, &texts, &english));
            }
        }
        mistakes.sort();
        mistakes
    }
}

/// Leaves out the files whose texts are examples.
fn without_examples(mut files: Vec<(String, String)>) -> Vec<(String, String)> {
    let example_files = ["/lang.rs", "/lang_tests.rs", "/testing/texts.rs", "/testing/names.rs"];
    files.retain(|(file, _)| !example_files.iter().any(|ending| file.ends_with(ending)));
    files
}

/// The mistakes in a language's texts compared with the English: keys that English doesn't have, other
/// `{name}`s, and missing number forms.
fn differences(code: &str, texts: &Texts, english: &Texts) -> Vec<String> {
    let mut mistakes = vec![];
    for (key, text) in texts {
        let Some(english_text) = english.get(key) else {
            mistakes.push(format!("{code}: {key} isn't in English"));
            continue;
        };
        if placeholders(text) != placeholders(english_text) {
            mistakes.push(format!("{code}: {key} fills other names"));
        }
        if let (Text::Forms(forms), Text::Forms(_)) = (text, english_text) {
            let lacks =
                |number| !forms.contains_key(number_form(code, number)) && !forms.contains_key("other");
            if let Some(number) = [0, 1, 2, 5, 22].into_iter().find(|n| lacks(*n)) {
                mistakes.push(format!("{code}: {key} lacks {}", number_form(code, number)));
            }
        }
    }
    mistakes
}

/// The `{name}`s in the program's own words for a text of this library that the library doesn't fill in. (It is
/// no fault to leave one out, and all texts can have the program's name and command.)
fn unfilled_names(own_texts: &Texts, library_texts: &Texts) -> Vec<String> {
    let mut mistakes = vec![];
    for (key, own_text) in own_texts {
        let Some(library_text) = library_texts.get(key) else { continue };
        let filled_in = placeholders(library_text);
        for name in placeholders(own_text) {
            if !filled_in.contains(&name) && !["app", "command"].contains(&name.as_str()) {
                mistakes.push(format!("en: {key} has {{{name}}}, which isn't filled in"));
            }
        }
    }
    mistakes
}

/// The `{name}`s in a text.
fn placeholders(text: &Text) -> Vec<String> {
    let texts = match text {
        Text::Plain(text) => vec![text.clone()],
        Text::Forms(forms) => forms.values().cloned().collect(),
    };
    let mut names: Vec<String> = texts
        .iter()
        .flat_map(|text| {
            text.split('{')
                .skip(1)
                .filter_map(|after_brace| after_brace.split_once('}').map(|(name, _)| name.to_string()))
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Every key that a piece of code asks for: `t!("…"`, `tn!("…"`.
fn keys_in(source: &str) -> Vec<String> {
    let mut keys = vec![];
    for macro_start in ["t!(", "tn!("] {
        for (i, _) in source.match_indices(macro_start) {
            // (The macro's name must be all of the word: `assert!(` ends with `t!(` too.)
            if source[..i].ends_with(|character: char| character.is_alphanumeric() || character == '_') {
                continue;
            }
            let argument = source[i + macro_start.len()..].trim_start().strip_prefix('"');
            keys.extend(argument.and_then(|quoted| quoted.split_once('"')).map(|(key, _)| key.to_string()));
        }
    }
    keys
}

/// The words for the user that are written in a piece of code, instead of in the language files: texts in
/// quotes that are given to a widget, a dialog or a screen reader. The text may be on the line after the
/// call.
fn words_in(source: &str, program: &str) -> Vec<String> {
    // The calls that take a text for the user. `set_title` counts as `title`, and so on. For `append…` and
    // `new` only a text in `Some("…")` counts: that is a label.
    let text_calls = [
        "title",
        "subtitle",
        "label",
        "with_label",
        "new_with_label",
        "tooltip_text",
        "tooltip_markup",
        "heading",
        "description",
        "body",
        "text",
        "markup",
        "placeholder_text",
        "button_label",
        "accept_label",
        "alternative_text",
        "accessible_label",
        "announce",
        "tell",
        "toast",
        "Label",
        "Description",
        "ValueText",
        "append",
        "append_submenu",
        "append_section",
        "new",
    ];
    let is_name_character = |character: char| character.is_alphanumeric() || character == '_';
    let mut found = vec![];
    for (i, _) in source.match_indices('(') {
        let before = &source[..i];
        let name = &before[before.trim_end_matches(is_name_character).len()..];
        let name = name.strip_prefix("set_").unwrap_or(name);
        if !text_calls.contains(&name) {
            continue;
        }
        let mut argument = source[i + 1..].trim_start();
        let is_optional = argument.starts_with("Some(");
        argument = argument.strip_prefix("Some(").unwrap_or(argument).trim_start();
        argument = argument.trim_start_matches('&').trim_start();
        argument = argument.strip_prefix("format!(").unwrap_or(argument).trim_start();
        if (name.starts_with("append") || name == "new") && !is_optional {
            continue;
        }
        let Some(text) = argument.strip_prefix('"').and_then(|quoted| quoted.split('"').next()) else {
            continue;
        };
        // The name of an action ("next") or a setting ("export-folder") isn't shown to the user.
        let is_id = !text.contains(' ')
            && !text.starts_with(char::is_uppercase)
            && (name == "new" || text.contains('-'));
        if text.starts_with(char::is_alphabetic) && text != program && !is_id {
            found.push(text.to_string());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each kind of mistake is found.
    #[test]
    fn mistakes_are_found() {
        let temp_dir = crate::testing::TempDir::new("texts");
        std::fs::create_dir(temp_dir.path().join("sub")).unwrap();
        let source =
            r#"f(t!("a.used"), tn!( "a.many", 2), t!("a.no_such"), format!("x")); x.set_title("Hello");"#;
        std::fs::write(temp_dir.path().join("sub/x.rs"), source).unwrap();
        static BROKEN: App = App {
            command: "x",
            name: "X",
            old_commands: &[],
            languages: &[
                (
                    "en",
                    "[a]\nused = \"{n} x\"\nleft = \"y\"\nmade_1 = \"z\"\nmany = { one = \"1\", other = \"2\" }\n[files]\nsame_file = \"mine {app} {old}\"",
                ),
                ("pl", "[a]\nused = \"{m} x\"\nmore = \"y\"\nmany = { one = \"1\" }"),
                ("sv", "[a"),
            ],
            language: || None,
        };
        let checks = Checks {
            app: &BROKEN,
            code_folders: &[temp_dir.path().to_str().unwrap()],
            key_starts: &["a.made_"],
            other_keys: vec!["a.in_a_table".into()],
        };
        let mistakes = checks.find_mistakes().join("\n");
        for expected in [
            "words in the code: Hello",
            "x.rs: a.no_such isn't in English",
            "a.in_a_table isn't in English",
            "en: nothing asks for a.left",
            "pl: a.used fills other names",
            "pl: a.more isn't in English",
            "pl: a.many lacks",
            "sv.toml doesn't read",
            "en: files.same_file has {old}, which isn't filled in",
        ] {
            assert_eq!(mistakes.matches(expected).count(), 1, "{expected}: {mistakes}");
        }
        assert_eq!(checks.find_mistakes().len(), 9, "{mistakes}");
    }

    #[test]
    fn words_are_found_wherever_they_are_given() {
        let source = r#"
        menu.append(Some("Open"), Some("win.open"));
            page.set_title("No pictures");
            dialog.set_heading(Some("Rename"));
            page.set_description(
                Some("Add a folder"),
            );
            gtk::Button::with_label(
                "Close",
            );
            let row = gtk::Label::builder().label("Size").css_classes(["heading"]).build();
            w.update_property(&[gtk::accessible::Property::Label("Tags")]);
            organiser.tell(&format!("Saved {n}"));
            title.set_title(&t!("menu.open"));
            zoom.set_label("100%");
            window.set_title(Some("Tiph"));
            gio::SimpleAction::new("next", None);
        "#;
        let expected =
            ["Open", "No pictures", "Rename", "Add a folder", "Close", "Size", "Tags", "Saved {n}"];
        assert_eq!(words_in(source, "Tiph"), expected);
    }
}
