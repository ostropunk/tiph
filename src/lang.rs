//! Every text that a program shows, by key, in the chosen language: `t!("viewer.next")`,
//! `t!("files.renamed", name = new)`, `tn!("count.pictures", n)`. The texts are in the program's language files
//! ([`App::languages`]); the texts of this library itself are here in `languages/`. The user can have a file
//! too, `~/.local/share/<command>/languages/<code>.toml`, to change texts or to add a language. If several
//! files have the same key, the user's file counts first, then the program's.
//!
//! The language is the one chosen in the program, else the system's (the first that is set of `LANGUAGE`,
//! `LC_ALL`, `LC_MESSAGES` and `LANG`; if it names several, the first that there are texts in), else English. A text that is missing in the language is shown in
//! English. If English doesn't have it either, the key itself is shown, and the log says so. The decimal mark
//! is that of the system's locale (`LC_NUMERIC`), or if that has none, the one in the language file.
//!
//! Each program defines the macros `t!` and `tn!` itself. They call a function `text` in the program, which
//! calls [`start`](crate::start) and then [`text`] here. So the program's texts are there in its tests too.

use std::collections::HashMap;
use std::fmt::Display;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;

use crate::{App, IS_TEST, app};

/// The texts of this library: for each language its code and what is in the language file. English is first.
pub(crate) const BUILT_IN: &[(&str, &str)] =
    &[("en", include_str!("../languages/en.toml")), ("sv", include_str!("../languages/sv.toml"))];

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Text {
    Plain(String),
    /// A text that changes with a number, such as "1 file" and "2 files". The keys are the names that
    /// Unicode's CLDR gives the forms: zero, one, two, few, many, other.
    Forms(HashMap<String, String>),
}

pub(crate) type Texts = HashMap<String, Text>;

struct ChosenLanguage {
    code: String,
    /// Empty if the language is English: then the texts are only in `english`.
    texts: Texts,
    english: Texts,
}

static CHOSEN_LANGUAGE: OnceLock<ChosenLanguage> = OnceLock::new();

fn chosen_language() -> &'static ChosenLanguage {
    CHOSEN_LANGUAGE.get_or_init(|| {
        let code = chosen_code();
        let english = load("en");
        let texts = if code == "en" { Texts::new() } else { load(&code) };
        ChosenLanguage { code, texts, english }
    })
}

/// The code of the language to use: the one chosen in the program, else the system's, else "en".
fn chosen_code() -> String {
    // The tests expect English texts, whatever language the computer has.
    if IS_TEST {
        return "en".into();
    }
    let variables = ["LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"];
    let wanted_locales = variables.iter().filter_map(|variable| std::env::var(variable).ok());
    (app().language)()
        .map(|locale| language_code(&locale))
        .filter(|code| !code.is_empty())
        .or_else(|| system_code(wanted_locales, has_texts))
        .unwrap_or_else(|| "en".into())
}

/// The first language that there are texts in, of those in the first of `variables` that isn't empty. Such a
/// variable can name several, with the one the user likes best first: "nb:sv". If there are texts in none of
/// them, it is the first.
fn system_code(variables: impl Iterator<Item = String>, has_texts: impl Fn(&str) -> bool) -> Option<String> {
    let mut code_lists = variables.map(|value| -> Vec<String> {
        value.split(':').map(language_code).filter(|code| !code.is_empty()).collect()
    });
    let codes = code_lists.find(|codes| !codes.is_empty())?;
    codes.iter().find(|code| has_texts(code)).or(codes.first()).cloned()
}

/// Whether the program or the user has a language file for the language.
fn has_texts(code: &str) -> bool {
    app().languages.iter().any(|(file_code, _)| *file_code == code) || own_file(code).is_file()
}

/// Where the user can put their own texts in a language.
fn own_file(code: &str) -> PathBuf {
    glib::user_data_dir().join(app().command).join("languages").join(format!("{code}.toml"))
}

fn language_code(locale: &str) -> String {
    let code = locale.split(['_', '.', '@', '-']).next().unwrap_or_default().to_lowercase();
    if code == "c" || code == "posix" { "en".into() } else { code }
}

/// All texts in a language: the library's, the program's and those in the user's own file. Where several have
/// the same key, the last of these counts.
fn load(code: &str) -> Texts {
    let mut texts = built_in(app(), code);
    // (Not in tests: they expect the texts that come with the program.)
    if !IS_TEST && let Ok(file_text) = std::fs::read_to_string(own_file(code)) {
        texts.extend(parse(&file_text));
    }
    texts
}

/// The texts in a language that come with this library and the program, without the user's own file.
pub(crate) fn built_in(app: &App, code: &str) -> Texts {
    let files = BUILT_IN.iter().chain(app.languages).filter(|(file_code, _)| *file_code == code);
    files.flat_map(|(_, file)| parse(file)).collect()
}

const NUMBER_FORMS: &[&str] = &["zero", "one", "two", "few", "many", "other"];

/// Reads a language file. `next = "…"` under `[viewer]` gets the key `viewer.next`. A table that has only
/// number forms is one text. Empty texts are left out, so that the English ones are shown.
pub(crate) fn parse(file_text: &str) -> Texts {
    let mut texts = Texts::new();
    match file_text.parse::<toml::Table>() {
        Ok(table) => collect_texts(&table, "", &mut texts),
        Err(e) => glib::g_warning!(app().command, "a language file doesn't read: {e}"),
    }
    texts
}

fn collect_texts(table: &toml::Table, prefix: &str, texts: &mut Texts) {
    for (name, value) in table {
        let key = if prefix.is_empty() { name.clone() } else { format!("{prefix}.{name}") };
        match value {
            toml::Value::String(text) if !text.is_empty() => {
                texts.insert(key, Text::Plain(text.clone()));
            }
            toml::Value::Table(subtable)
                if !subtable.is_empty()
                    && subtable.keys().all(|form| NUMBER_FORMS.contains(&form.as_str())) =>
            {
                let forms: HashMap<String, String> = subtable
                    .iter()
                    .filter_map(|(form, form_value)| {
                        form_value
                            .as_str()
                            .filter(|form_text| !form_text.is_empty())
                            .map(|form_text| (form.clone(), form_text.to_string()))
                    })
                    .collect();
                if !forms.is_empty() {
                    texts.insert(key, Text::Forms(forms));
                }
            }
            toml::Value::Table(subtable) => collect_texts(subtable, &key, texts),
            _ => {}
        }
    }
}

/// The name of the form that a text takes with this number, in the language `code`. The rules are Unicode's
/// (CLDR), for the languages that are most likely here. Others are treated as English.
pub(crate) fn number_form(code: &str, number: u64) -> &'static str {
    let (last_digit, last_two_digits) = (number % 10, number % 100);
    match code {
        "ja" | "zh" | "ko" | "th" | "vi" | "id" => "other",
        "fr" | "pt" => {
            if number <= 1 {
                "one"
            } else {
                "other"
            }
        }
        "pl" => match number {
            1 => "one",
            _ if (2..=4).contains(&last_digit) && !(12..=14).contains(&last_two_digits) => "few",
            _ => "many",
        },
        "ru" | "uk" => match () {
            _ if last_digit == 1 && last_two_digits != 11 => "one",
            _ if (2..=4).contains(&last_digit) && !(12..=14).contains(&last_two_digits) => "few",
            _ => "many",
        },
        "cs" | "sk" => match number {
            1 => "one",
            2..=4 => "few",
            _ => "other",
        },
        "ro" => match number {
            1 => "one",
            _ if number == 0 || (1..=19).contains(&last_two_digits) => "few",
            _ => "other",
        },
        _ => {
            if number == 1 {
                "one"
            } else {
                "other"
            }
        }
    }
}

fn text_for_number(text: &Text, code: &str, number: Option<u64>) -> String {
    match text {
        Text::Plain(only_text) => only_text.clone(),
        Text::Forms(forms) => {
            let form_name = number_form(code, number.unwrap_or(0));
            forms
                .get(form_name)
                .or_else(|| forms.get("other"))
                .or_else(|| forms.values().next())
                .cloned()
                .unwrap_or_default()
        }
    }
}

/// Puts the values in `args` in place of the `{name}`s in the text. A `{name}` that is in a value, such as in
/// the name of a file, stays as it is.
pub(crate) fn fill_in(text: &str, args: &[(&str, &dyn Display)]) -> String {
    let mut filled_text = String::new();
    let mut unread = text;
    while let Some(start) = unread.find('{') {
        let (before, from_brace) = unread.split_at(start);
        filled_text.push_str(before);
        let arg = from_brace.find('}').and_then(|end| {
            let (_, value) = args.iter().find(|(name, _)| *name == &from_brace[1..end])?;
            Some((value, end + 1))
        });
        let length = match arg {
            Some((value, length)) => {
                filled_text.push_str(&value.to_string());
                length
            }
            None => {
                filled_text.push('{');
                1
            }
        };
        unread = &from_brace[length..];
    }
    filled_text + unread
}

/// Takes a number as text, "2.4", and gives it with the decimal mark of the system's locale: "2,4" in
/// Swedish. If the locale has none, the mark in the language file is used.
pub fn decimal(number_text: String) -> String {
    let mark = system_decimal_mark().unwrap_or_else(|| text("format.decimal_mark", None, &[]));
    if mark == "." { number_text } else { number_text.replace('.', &mark) }
}

/// The decimal mark of the system's locale. None if that isn't installed or doesn't say, and always None in tests.
fn system_decimal_mark() -> Option<String> {
    static DECIMAL_MARK: OnceLock<Option<String>> = OnceLock::new();
    DECIMAL_MARK
        .get_or_init(|| {
            if IS_TEST || !crate::HAS_NUMBER_LOCALE.load(Ordering::Relaxed) {
                return None;
            }
            // SAFETY: the answer is read at once, and nothing changes the locale after the start.
            unsafe {
                let mark_pointer = libc::nl_langinfo(libc::RADIXCHAR);
                if mark_pointer.is_null() {
                    return None;
                }
                let mark = std::ffi::CStr::from_ptr(mark_pointer).to_string_lossy().into_owned();
                (!mark.is_empty()).then_some(mark)
            }
        })
        .clone()
}

/// The code of the language in use, such as "sv" or "en". (There may be no texts in it: they are then shown
/// in English.)
pub fn code() -> &'static str {
    &chosen_language().code
}

/// The text for `key`, with the values in `args` filled in. If there is a `number`, it decides the form of
/// the text, and is filled in as `{count}`. Programs use this through their macros `t!` and `tn!`.
pub fn text(key: &str, number: Option<u64>, args: &[(&str, &dyn Display)]) -> String {
    let language = chosen_language();
    let shown_text = match (language.texts.get(key), language.english.get(key)) {
        (Some(found_text), _) => text_for_number(found_text, &language.code, number),
        (None, Some(english_text)) => text_for_number(english_text, "en", number),
        (None, None) => {
            glib::g_warning!(app().command, "no text for the key {key}");
            key.to_string()
        }
    };
    if !shown_text.contains('{') {
        return shown_text;
    }
    let mut all_args = args.to_vec();
    if let Some(number) = &number {
        all_args.insert(0, ("count", number));
    }
    // (A value that the caller gives for one of these counts first: the text may be about another program.)
    for (name, value) in [("app", &app().name), ("command", &app().command)] {
        if !args.iter().any(|(arg_name, _)| *arg_name == name) {
            all_args.insert(0, (name, value));
        }
    }
    fill_in(&shown_text, &all_args)
}

/// The size of a file, such as "1.5 MB".
pub fn file_size(bytes: u64) -> String {
    let mut size = bytes as f64;
    let units = ["B", "kB", "MB", "GB", "TB"];
    let mut unit_index = 0;
    while size >= 999.5 && unit_index < units.len() - 1 {
        size /= 1000.0;
        unit_index += 1;
    }
    let decimals = usize::from(unit_index > 0 && size < 9.95);
    format!("{} {}", decimal(format!("{size:.decimals$}")), units[unit_index])
}

macro_rules! t {
    ($key:expr) => { $crate::lang::text($key, None, &[]) };
    ($key:expr, $($k:ident = $v:expr),+ $(,)?) => {
        $crate::lang::text($key, None, &[$((stringify!($k), &$v as &dyn std::fmt::Display)),+])
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_texts_here_are_whole() {
        let checks = crate::testing::texts::Checks {
            app: &App {
                command: "tiph",
                name: "Tiph",
                old_commands: &[],
                languages: BUILT_IN,
                language: || None,
            },
            code_folders: &[&format!("{}/src", env!("CARGO_MANIFEST_DIR"))],
            key_starts: &["format."],
            other_keys: vec![],
        };
        checks.run();
    }

    #[test]
    fn the_programs_name_is_filled_in() {
        assert_eq!(t!("backup.newer", name = "x"), "“x” was made by a newer Tiph");
        assert!(t!("backup.gone").contains("`tiph backups`"));
        assert!(text("backup.newer", None, &[("name", &"x"), ("app", &"Other")]).ends_with("newer Other"));
    }

    #[test]
    fn the_first_language_with_texts_is_used() {
        let code_for = |variables: &[&str]| {
            system_code(variables.iter().map(|value| value.to_string()), |code| ["en", "sv"].contains(&code))
        };
        assert_eq!(code_for(&["nb:sv", "de_DE.UTF-8"]).unwrap(), "sv");
        assert_eq!(code_for(&["", "sv_SE.UTF-8"]).unwrap(), "sv");
        assert_eq!(code_for(&["nb:C:sv"]).unwrap(), "en");
        assert_eq!(code_for(&["nb:da", "sv"]).unwrap(), "nb");
        assert_eq!(code_for(&[""]), None);
    }

    #[test]
    fn a_name_in_braces_in_a_value_stays() {
        let args: &[(&str, &dyn Display)] = &[("from", &"{to}.jpg"), ("to", &"b")];
        assert_eq!(fill_in("{from} -> {to} {other} {", args), "{to}.jpg -> b {other} {");
    }

    #[test]
    fn a_programs_texts_go_over_those_here() {
        let languages = &[("en", "[files]\nsame_file = \"own\"\n[viewer]\nnext = \"Next\"\n")];
        let app = App { command: "x", name: "X", old_commands: &[], languages, language: || None };
        let texts = built_in(&app, "en");
        let has_text = |key: &str, text: &str| texts[key] == Text::Plain(text.into());
        assert!(
            has_text("files.same_file", "own")
                && has_text("viewer.next", "Next")
                && has_text("backup.daily", "daily")
        );
    }

    #[test]
    fn sizes() {
        let sizes = [12, 999, 1_500_000, 27_000_000_000].map(file_size);
        assert_eq!(sizes, ["12 B", "999 B", "1.5 MB", "27 GB"]);
    }

    #[test]
    fn forms_fill_and_fall_back() {
        let texts = parse(
            "[count]\npictures = { one = \"{count} picture\", other = \"{count} pictures\" }\nx = \"\"\n",
        );
        assert!(!texts.contains_key("count.x"));
        let pictures = &texts["count.pictures"];
        assert_eq!(fill_in(&text_for_number(pictures, "en", Some(1)), &[("count", &1)]), "1 picture");
        assert_eq!(fill_in(&text_for_number(pictures, "pl", Some(3)), &[("count", &3)]), "3 pictures"); // no "few": other
        assert_eq!(number_form("pl", 22), "few");
        assert_eq!(number_form("pl", 12), "many");
        assert_eq!(number_form("fr", 0), "one");
        assert_eq!(language_code("sv_SE.UTF-8"), "sv");
        assert_eq!(language_code("C"), "en");
    }
}
