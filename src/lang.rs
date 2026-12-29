//! Every text that a program shows, by key, in the chosen language: `t!("viewer.next")`,
//! `t!("files.renamed", name = new)`, `tn!("count.pictures", n)`. The texts are in the program's language files
//! ([`App::languages`]; its English one has every key), over those here in `languages/`. A file of the
//! user's own, `~/.local/share/<command>/languages/<code>.toml`, goes over both, or adds a language. Which
//! language: the one chosen in the program, else the system's (`LANGUAGE`, `LC_ALL`, `LC_MESSAGES`,
//! `LANG`), else English. A key missing in the language shows the English; missing there too, the key itself
//! (and the log says so). The decimal mark follows the system's locale (`LC_NUMERIC`); the files' is the
//! fallback.
//!
//! The macros `t!` and `tn!` are a program's own: they call its `text`, which calls [`start`](crate::start) and
//! then [`text`]. So its tests have its texts too.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::OnceLock;

use crate::{App, IS_TEST, app};

/// The languages of the texts here: (code, file).
pub(crate) const BUILT_IN: &[(&str, &str)] =
    &[("en", include_str!("../languages/en.toml")), ("sv", include_str!("../languages/sv.toml"))];

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Text {
    One(String),
    /// A number's forms, by CLDR category: zero, one, two, few, many, other.
    Forms(HashMap<String, String>),
}

pub(crate) type Texts = HashMap<String, Text>;

struct Lang {
    code: String,
    /// Empty for English: `english` has them.
    texts: Texts,
    english: Texts,
}

static LANG: OnceLock<Lang> = OnceLock::new();

fn lang() -> &'static Lang {
    LANG.get_or_init(|| {
        let code = chosen();
        let english = load("en");
        let texts = if code == "en" { Texts::new() } else { load(&code) };
        Lang { code, texts, english }
    })
}

/// The language chosen: the setting, else the system's (its first part: sv_SE.UTF-8 is sv).
fn chosen() -> String {
    // The tests check English texts, whatever the machine's language.
    if IS_TEST {
        return "en".into();
    }
    let from_env = ["LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .flat_map(|v| v.split(':').map(str::to_string).collect::<Vec<_>>())
        .map(|v| short(&v))
        .find(|v| !v.is_empty());
    (app().language)()
        .map(|v| short(&v))
        .filter(|v| !v.is_empty())
        .or(from_env)
        .unwrap_or_else(|| "en".into())
}

fn short(v: &str) -> String {
    let c = v.split(['_', '.', '@', '-']).next().unwrap_or_default().to_lowercase();
    if c == "c" || c == "posix" { "en".into() } else { c }
}

/// A language's texts: those here, the program's over them, and the user's own file over both.
fn load(code: &str) -> Texts {
    let mut texts = built_in(app(), code);
    let own = glib::user_data_dir().join(app().command).join("languages").join(format!("{code}.toml"));
    if let Ok(s) = std::fs::read_to_string(&own) {
        texts.extend(parse(&s));
    }
    texts
}

/// A language's texts, without the user's own.
pub(crate) fn built_in(app: &App, code: &str) -> Texts {
    let files = BUILT_IN.iter().chain(app.languages).filter(|(c, _)| *c == code);
    files.flat_map(|(_, file)| parse(file)).collect()
}

const FORMS: &[&str] = &["zero", "one", "two", "few", "many", "other"];

/// A language file: dotted keys (`[viewer]` then `next = "…"` is `viewer.next`); a table of only
/// number forms is one text. Empty texts are left out (the English shows).
pub(crate) fn parse(s: &str) -> Texts {
    let mut out = Texts::new();
    match s.parse::<toml::Table>() {
        Ok(t) => walk(&t, "", &mut out),
        Err(e) => glib::g_warning!(app().command, "a language file doesn't read: {e}"),
    }
    out
}

fn walk(t: &toml::Table, prefix: &str, out: &mut Texts) {
    for (k, v) in t {
        let key = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
        match v {
            toml::Value::String(s) if !s.is_empty() => {
                out.insert(key, Text::One(s.clone()));
            }
            toml::Value::Table(sub) if !sub.is_empty() && sub.keys().all(|k| FORMS.contains(&k.as_str())) => {
                let forms: HashMap<String, String> = sub
                    .iter()
                    .filter_map(|(k, v)| {
                        v.as_str().filter(|s| !s.is_empty()).map(|s| (k.clone(), s.to_string()))
                    })
                    .collect();
                if !forms.is_empty() {
                    out.insert(key, Text::Forms(forms));
                }
            }
            toml::Value::Table(sub) => walk(sub, &key, out),
            _ => {}
        }
    }
}

/// The number form `n` takes in a language (CLDR's rules, for the languages likely here).
pub(crate) fn form(code: &str, n: u64) -> &'static str {
    let (n10, n100) = (n % 10, n % 100);
    match code {
        "ja" | "zh" | "ko" | "th" | "vi" | "id" => "other",
        "fr" | "pt" => {
            if n <= 1 {
                "one"
            } else {
                "other"
            }
        }
        "pl" => match n {
            1 => "one",
            _ if (2..=4).contains(&n10) && !(12..=14).contains(&n100) => "few",
            _ => "many",
        },
        "ru" | "uk" => match () {
            _ if n10 == 1 && n100 != 11 => "one",
            _ if (2..=4).contains(&n10) && !(12..=14).contains(&n100) => "few",
            _ => "many",
        },
        "cs" | "sk" => match n {
            1 => "one",
            2..=4 => "few",
            _ => "other",
        },
        "ro" => match n {
            1 => "one",
            _ if n == 0 || (1..=19).contains(&n100) => "few",
            _ => "other",
        },
        _ => {
            if n == 1 {
                "one"
            } else {
                "other"
            }
        }
    }
}

fn pick(text: &Text, code: &str, n: Option<u64>) -> String {
    match text {
        Text::One(s) => s.clone(),
        Text::Forms(f) => {
            let want = form(code, n.unwrap_or(0));
            f.get(want).or_else(|| f.get("other")).or_else(|| f.values().next()).cloned().unwrap_or_default()
        }
    }
}

/// Fills `{name}` with its value.
pub(crate) fn fill(mut s: String, args: &[(&str, &dyn Display)]) -> String {
    for (k, v) in args {
        let mark = format!("{{{k}}}");
        if s.contains(&mark) {
            s = s.replace(&mark, &v.to_string());
        }
    }
    s
}

/// A number written with a point, with the system's decimal mark (its locale's `LC_NUMERIC`:
/// 2,4 in Swedish), else the language file's.
pub fn decimal(s: String) -> String {
    let mark = system_decimal_mark().unwrap_or_else(|| text("format.decimal_mark", None, &[]));
    if mark == "." { s } else { s.replace('.', &mark) }
}

/// The system locale's decimal mark (None: no locale set up, or it gives none).
fn system_decimal_mark() -> Option<String> {
    static MARK: OnceLock<Option<String>> = OnceLock::new();
    MARK.get_or_init(|| {
        if IS_TEST {
            return None;
        }
        // SAFETY: the answer is read at once, and nothing changes the locale after the start.
        unsafe {
            let p = libc::nl_langinfo(libc::RADIXCHAR);
            if p.is_null() {
                return None;
            }
            let s = std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned();
            (!s.is_empty()).then_some(s)
        }
    })
    .clone()
}

/// The language's code ("sv", "en"): the one texts are shown in.
pub fn code() -> &'static str {
    &lang().code
}

/// The text for `key` (see `t!`); `n`: the number its form follows (`tn!`).
pub fn text(key: &str, n: Option<u64>, args: &[(&str, &dyn Display)]) -> String {
    let l = lang();
    let s = match (l.texts.get(key), l.english.get(key)) {
        (Some(t), _) => pick(t, &l.code, n),
        (None, Some(t)) => pick(t, "en", n),
        (None, None) => {
            glib::g_warning!(app().command, "no text for the key {key}");
            key.to_string()
        }
    };
    if !s.contains('{') {
        return s;
    }
    let mut all = args.to_vec();
    if let Some(n) = &n {
        all.insert(0, ("count", n));
    }
    // (A program's own may be about another app.)
    for (name, value) in [("app", &app().name), ("command", &app().command)] {
        if !args.iter().any(|(k, _)| *k == name) {
            all.insert(0, (name, value));
        }
    }
    fill(s, &all)
}

/// "1.5 MB".
pub fn file_size(bytes: u64) -> String {
    let mut size = bytes as f64;
    let units = ["B", "kB", "MB", "GB", "TB"];
    let mut unit = 0;
    while size >= 999.5 && unit < units.len() - 1 {
        size /= 1000.0;
        unit += 1;
    }
    let decimals = usize::from(unit > 0 && size < 9.95);
    format!("{} {}", decimal(format!("{size:.decimals$}")), units[unit])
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
            code: &[&format!("{}/src", env!("CARGO_MANIFEST_DIR"))],
            keys_made: &["format."],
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
    fn a_programs_texts_go_over_those_here() {
        let languages = &[("en", "[files]\nsame_file = \"own\"\n[viewer]\nnext = \"Next\"\n")];
        let app = App { command: "x", name: "X", old_commands: &[], languages, language: || None };
        let texts = built_in(&app, "en");
        let is = |key: &str, text: &str| texts[key] == Text::One(text.into());
        assert!(is("files.same_file", "own") && is("viewer.next", "Next") && is("backup.daily", "daily"));
    }

    #[test]
    fn sizes() {
        let sizes = [12, 999, 1_500_000, 27_000_000_000].map(file_size);
        assert_eq!(sizes, ["12 B", "999 B", "1.5 MB", "27 GB"]);
    }

    #[test]
    fn forms_fill_and_fall_back() {
        let t = parse(
            "[count]\npictures = { one = \"{count} picture\", other = \"{count} pictures\" }\nx = \"\"\n",
        );
        assert!(!t.contains_key("count.x"));
        let p = &t["count.pictures"];
        assert_eq!(fill(pick(p, "en", Some(1)), &[("count", &1)]), "1 picture");
        assert_eq!(fill(pick(p, "pl", Some(3)), &[("count", &3)]), "3 pictures"); // no "few": other
        assert_eq!(form("pl", 22), "few");
        assert_eq!(form("pl", 12), "many");
        assert_eq!(form("fr", 0), "one");
        assert_eq!(short("sv_SE.UTF-8"), "sv");
        assert_eq!(short("C"), "en");
    }
}
