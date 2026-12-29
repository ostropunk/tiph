//! Checks of a program's texts against its code: every text asked for is there, none is left over, no words
//! are written in the code, and each language has what English has.

use std::collections::HashSet;
use std::path::PathBuf;

use crate::App;
use crate::lang::{BUILT_IN, Text, Texts, built_in, form, parse};

/// What to check. A test of the program's runs it.
pub struct Checks<'a> {
    pub app: &'static App,
    /// The folders with its code. (Files named `lang.rs` and `lang_tests.rs` aren't looked into: they have
    /// examples.)
    pub code: &'a [&'a str],
    /// How the keys start that are put together in the code: each such text counts as used.
    pub keys_made: &'a [&'a str],
    /// Keys that the code asks for in another way than `t!("…")`: from a table, say.
    pub other_keys: Vec<String>,
}

impl Checks<'_> {
    /// Fails with all that is wrong.
    pub fn run(&self) {
        let wrong = self.wrong();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    fn wrong(&self) -> Vec<String> {
        // English as it is shown: those here too, which the program may ask for.
        let english = built_in(self.app, "en");
        let mut wrong = vec![];
        let mut used = HashSet::new();
        for (file, code) in self.source() {
            wrong.extend(
                words_in(&code, self.app.name).iter().map(|w| format!("{file}: words in the code: {w}")),
            );
            for key in keys_in(&code) {
                if !english.contains_key(&key) {
                    wrong.push(format!("{file}: {key} isn't in English"));
                }
                used.insert(key);
            }
        }
        for key in &self.other_keys {
            if !english.contains_key(key) {
                wrong.push(format!("{key} isn't in English"));
            }
            used.insert(key.clone());
        }
        for (code, file) in self.app.languages {
            // (A broken one would leave only the English.)
            if let Err(e) = file.parse::<toml::Table>() {
                wrong.push(format!("{code}.toml doesn't read: {e}"));
            }
            let texts = parse(file);
            if *code == "en" {
                // (A text of this library, in the program's words.)
                if *file != BUILT_IN[0].1 {
                    used.extend(parse(BUILT_IN[0].1).into_keys());
                }
                let is_used =
                    |k: &String| used.contains(k) || self.keys_made.iter().any(|m| k.starts_with(m));
                let left_over = texts.keys().filter(|k| !is_used(k));
                wrong.extend(left_over.map(|k| format!("en: nothing asks for {k}")));
            } else {
                wrong.extend(differences(code, &texts, &english));
            }
        }
        wrong.sort();
        wrong
    }

    /// The source files: their paths and text.
    fn source(&self) -> Vec<(String, String)> {
        let mut out = vec![];
        let mut dirs: Vec<PathBuf> = self.code.iter().map(Into::into).collect();
        while let Some(dir) = dirs.pop() {
            for entry in
                std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())).flatten()
            {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|x| x == "rs")
                    && !path.ends_with("lang.rs")
                    && !path.ends_with("lang_tests.rs")
                    && !path.ends_with("testing/texts.rs")
                {
                    out.push((path.display().to_string(), std::fs::read_to_string(&path).unwrap()));
                }
            }
        }
        out
    }
}

/// What a language has that English hasn't, or in another way: a key, a `{name}`, a number form.
fn differences(code: &str, texts: &Texts, english: &Texts) -> Vec<String> {
    let mut wrong = vec![];
    for (key, text) in texts {
        let Some(e) = english.get(key) else {
            wrong.push(format!("{code}: {key} isn't in English"));
            continue;
        };
        if marks(text) != marks(e) {
            wrong.push(format!("{code}: {key} fills other names"));
        }
        if let (Text::Forms(forms), Text::Forms(_)) = (text, e) {
            let lacks = |n| !forms.contains_key(form(code, n)) && !forms.contains_key("other");
            if let Some(n) = [0, 1, 2, 5, 22].into_iter().find(|n| lacks(*n)) {
                wrong.push(format!("{code}: {key} lacks {}", form(code, n)));
            }
        }
    }
    wrong
}

/// The `{name}`s in a text.
fn marks(t: &Text) -> Vec<String> {
    let all = match t {
        Text::One(s) => vec![s.clone()],
        Text::Forms(f) => f.values().cloned().collect(),
    };
    let mut out: Vec<String> = all
        .iter()
        .flat_map(|s| s.split('{').skip(1).filter_map(|p| p.split_once('}').map(|(m, _)| m.to_string())))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Every key that a piece of code asks for: `t!("…"`, `tn!("…"`.
fn keys_in(code: &str) -> Vec<String> {
    let mut out = vec![];
    for open in ["t!(", "tn!("] {
        for (i, _) in code.match_indices(open) {
            // Not format!( or print!(: the macro's own name.
            if code[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_') {
                continue;
            }
            let given = code[i + open.len()..].trim_start().strip_prefix('"');
            out.extend(given.and_then(|g| g.split_once('"')).map(|(key, _)| key.to_string()));
        }
    }
    out
}

/// The texts that a piece of code gives a widget, a dialog or a screen reader as they are, not
/// from the language files; also on the line after the call.
fn words_in(code: &str, program: &str) -> Vec<String> {
    // Each also as `set_…`; `append` and `new` only with a label (`Some("…")`).
    let takes_text = [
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
    let is_name = |c: char| c.is_alphanumeric() || c == '_';
    let mut found = vec![];
    for (i, _) in code.match_indices('(') {
        let before = &code[..i];
        let name = &before[before.trim_end_matches(is_name).len()..];
        let name = name.strip_prefix("set_").unwrap_or(name);
        if !takes_text.contains(&name) {
            continue;
        }
        let mut given = code[i + 1..].trim_start();
        let is_optional = given.starts_with("Some(");
        given = given.strip_prefix("Some(").unwrap_or(given).trim_start();
        given = given.trim_start_matches('&').trim_start();
        given = given.strip_prefix("format!(").unwrap_or(given).trim_start();
        if (name.starts_with("append") || name == "new") && !is_optional {
            continue;
        }
        let Some(text) = given.strip_prefix('"').and_then(|g| g.split('"').next()) else { continue };
        // An action's ("next") or a setting's own name ("export-folder") isn't read by anybody.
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
        let d = crate::testing::TempDir::new("texts");
        std::fs::create_dir(d.path().join("sub")).unwrap();
        let code =
            r#"f(t!("a.used"), tn!( "a.many", 2), t!("a.no_such"), format!("x")); x.set_title("Hello");"#;
        std::fs::write(d.path().join("sub/x.rs"), code).unwrap();
        static BROKEN: App = App {
            command: "x",
            name: "X",
            old_commands: &[],
            languages: &[
                (
                    "en",
                    "[a]\nused = \"{n} x\"\nleft = \"y\"\nmade_1 = \"z\"\nmany = { one = \"1\", other = \"2\" }\n[files]\nsame_file = \"mine\"",
                ),
                ("pl", "[a]\nused = \"{m} x\"\nmore = \"y\"\nmany = { one = \"1\" }"),
                ("sv", "[a"),
            ],
            language: || None,
        };
        let checks = Checks {
            app: &BROKEN,
            code: &[d.path().to_str().unwrap()],
            keys_made: &["a.made_"],
            other_keys: vec!["a.in_a_table".into()],
        };
        let wrong = checks.wrong().join("\n");
        for expected in [
            "words in the code: Hello",
            "x.rs: a.no_such isn't in English",
            "a.in_a_table isn't in English",
            "en: nothing asks for a.left",
            "pl: a.used fills other names",
            "pl: a.more isn't in English",
            "pl: a.many lacks",
            "sv.toml doesn't read",
        ] {
            assert_eq!(wrong.matches(expected).count(), 1, "{expected}: {wrong}");
        }
        assert_eq!(checks.wrong().len(), 8, "{wrong}");
    }

    #[test]
    fn words_are_found_wherever_they_are_given() {
        let code = r#"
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
        assert_eq!(words_in(code, "Tiph"), expected);
    }
}
