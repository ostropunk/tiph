//! Tests the use of the system's locale, which tests inside the library leave out. Each case needs a process of its own.
#![cfg(not(feature = "testing"))]

static APP: tiph::App = tiph::App {
    command: "tiph-locale-test",
    name: "Test",
    old_commands: &[],
    languages: &[("en", ""), ("sv", "")],
    language: || None,
};

/// If a locale isn't installed, numbers are written as the language's own file says.
#[test]
fn a_locale_that_isnt_installed_gives_the_languages_decimal_mark() {
    const CASE_VAR: &str = "TIPH_TEST_EXPECTED_NUMBER";
    if let Ok(expected_number) = std::env::var(CASE_VAR) {
        tiph::start(&APP);
        assert_eq!(tiph::lang::decimal("1.5".into()), expected_number);
        return;
    }
    // (The region XX doesn't exist, so these are installed nowhere. "C" is everywhere.)
    let cases = [
        (&[("LANG", "sv_XX.UTF-8")][..], "1,5"),
        (&[("LANG", "en_XX.UTF-8")], "1.5"),
        (&[("LANG", "sv_XX.UTF-8"), ("LC_NUMERIC", "C")], "1.5"),
        (&[("LANG", "C"), ("LANGUAGE", "sv")], "1.5"),
    ];
    for (variables, expected_number) in cases {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        for name in ["LANG", "LANGUAGE"] {
            child.env_remove(name);
        }
        for (name, _) in std::env::vars_os().filter(|(name, _)| name.to_string_lossy().starts_with("LC_")) {
            child.env_remove(name);
        }
        child.envs(variables.iter().copied()).env(CASE_VAR, expected_number);
        let output = child.output().unwrap();
        assert!(output.status.success(), "{variables:?}: {}", String::from_utf8_lossy(&output.stdout));
    }
}
