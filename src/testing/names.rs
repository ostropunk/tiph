//! Refuses names in a program's code that say too little, such as `what` or `done`: somebody who sees only the
//! name can't tell what it is.

use super::source_files;

/// Words that aren't names by themselves: they don't say what a thing is or does. As a part of a name, such as in
/// `gone_paths`, they can be right.
const VAGUE_WORDS: &[&str] = &[
    "all", "done", "given", "gone", "got", "held", "here", "its", "keep", "kept", "made", "nr", "one",
    "ones", "others", "put", "said", "some", "stuff", "tell", "there", "thing", "things", "want", "wanted",
    "way", "ways", "what",
];

/// Panics with a list of the vague names in `code_folders`, if there are any: of functions, fields, variants,
/// parameters and variables.
pub fn refuse_vague_names(code_folders: &[&str]) {
    let vague: Vec<String> = source_files(code_folders)
        .into_iter()
        .filter(|(file, _)| !file.ends_with("testing/names.rs"))
        .flat_map(|(file, code)| vague_names(&code).into_iter().map(move |name| format!("{file}: {name}")))
        .collect();
    assert!(vague.is_empty(), "these names say too little: {vague:#?}");
}

/// The code without comments and without what is in quotes.
fn without_texts(code: &str) -> String {
    let mut plain = String::new();
    let mut rest = code;
    while let Some(i) = rest.find(['"', '/', '\'']) {
        plain.push_str(&rest[..i]);
        rest = &rest[i..];
        let length = if rest.starts_with("//") {
            rest.find('\n').unwrap_or(rest.len())
        } else if let Some(end_mark) = raw_text_end(&plain).filter(|_| rest.starts_with('"')) {
            rest[1..].find(&end_mark).map_or(rest.len(), |end| 1 + end + end_mark.len())
        } else if let Some(after_quote) = rest.strip_prefix('"') {
            let mut is_escaped = false;
            let is_end = |c: char| {
                let ends = c == '"' && !is_escaped;
                is_escaped = c == '\\' && !is_escaped;
                ends
            };
            after_quote.find(is_end).map_or(rest.len(), |end| end + 2)
        } else if rest.starts_with("'\"'") {
            3
        } else {
            plain.push_str(&rest[..1]);
            1
        };
        rest = &rest[length..];
    }
    plain + rest
}

/// What ends the raw text that begins after `before`: `"#` for one that begins with `r#"`. None if what begins there
/// isn't a raw text.
fn raw_text_end(before: &str) -> Option<String> {
    let without_hashes = before.trim_end_matches('#');
    let before_r = without_hashes.strip_suffix('r')?;
    let before_prefix = before_r.strip_suffix('b').unwrap_or(before_r);
    let is_part_of_name = before_prefix.ends_with(|c: char| c.is_alphanumeric() || c == '_');
    (!is_part_of_name).then(|| format!("\"{}", &before[without_hashes.len()..]))
}

/// The vague words that the code uses as names: of functions, fields, variants, parameters or variables.
fn vague_names(code: &str) -> Vec<String> {
    let is_in_name = |c: char| c.is_alphanumeric() || c == '_';
    let plain = without_texts(code);
    let mut vague_names = vec![];
    for (i, word) in plain.match_indices(|c: char| !is_in_name(c)).map(|(i, separator)| {
        let after = &plain[i + separator.len()..];
        (i + separator.len(), &after[..after.find(|c| !is_in_name(c)).unwrap_or(after.len())])
    }) {
        let (before, after) = (&plain[..i], &plain[i + word.len()..]);
        // What a library or a type has is called with a dot or `::`. Where it is defined, neither is there.
        let is_used_from_elsewhere =
            before.ends_with('.') && !before.ends_with("..") || before.ends_with("::");
        // In `tn!("…", count, all = total)`, `all` is the text's own name for it.
        let is_in_text = after.starts_with(" = ") && before.trim_end().ends_with(',');
        // `Sampler::all()` and `ChannelMode::ALL` are always written with the type.
        let is_of_type = word == "ALL" || (word == "all" && before.ends_with("fn "));
        if word != "Some"
            && !is_of_type
            && VAGUE_WORDS.contains(&word.to_lowercase().as_str())
            && !is_used_from_elsewhere
            && !is_in_text
        {
            vague_names.push(word.to_owned());
        }
    }
    vague_names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_names_here_say_enough() {
        refuse_vague_names(&[concat!(env!("CARGO_MANIFEST_DIR"), "/src")]);
    }

    #[test]
    fn vague_names_of_all_kinds_are_found() {
        let code = r##"
            // all of the things
            fn tell(what: &str) { let text = "one of all"; }
            struct Pair { held: bool }
            enum End { Done, Stopped(char) }
            for thing in things.iter().all(|one| one.is_on('"')) {}
            let (gone, kept_paths) = (paths.all(), tn!("kit.some", count, all = total));
        "##;
        let expected = ["tell", "what", "held", "Done", "thing", "things", "one", "one", "gone"];
        assert_eq!(vague_names(code), expected);
    }

    #[test]
    fn raw_texts_are_left_out() {
        let code =
            "f(r\"C:\\\"); let gone = br##\"a \"# done\"##; let kept = 1; var(\"\\\" said\"); let made = 2;";
        assert_eq!(vague_names(code), ["gone", "kept", "made"]);
    }

    #[test]
    fn a_texts_own_names_are_left_out() {
        assert!(vague_names("tn!(\"a\", count, all = total)").is_empty());
        let code = "t!(\n    \"a\",\n    what = item_name,\n    nr = number,\n); done = true;";
        assert_eq!(vague_names(code), ["done"]);
    }
}
