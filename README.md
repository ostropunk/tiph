# tiph

What [Apertiph](https://github.com/ostropunk/apertiph), a picture viewer, and
[Digistiph](https://github.com/ostropunk/digistiph), a sample browser, have in common under the window. A Rust
library for Linux and Mac, named after the ending they share.

It is made for those two programs: it changes when they need it to, and isn't on crates.io. You are free to use
it, or parts of it, in yours.

## What is in it

- **`lang`**: every text in the user's language, with number forms, and a language file of the user's own.
- **`fsx`**: careful file handling. A move or a copy never writes over a file. When a file is moved to another disk,
  the copy is compared with the original before the original is removed. A file that is only half written has a
  hidden name, on every disk that can rename safely.
- **`library`**: opens the program's library, an SQLite file. An older file is backed up and then brought up to
  date.
- **`backup`**: makes a backup of the library each day that something has changed in it, and checks it. A few recent
  and a few older backups are kept. The user can go back to one, also while the library is in use or if it is
  damaged.
- **`writer`**: writes to the library on a thread of its own, so that the window never waits.
- **`watch`**: tells when something changes in the user's folders, and knows which of them are missing, for example
  because their disk is unplugged.
- **`settings`**: changes one setting in a TOML file and leaves the others alone.
- **`updates`**: finds out whether there is a newer version of the program at GitHub, for copies that no package
  manager keeps up to date. It asks at most once a day, and installs nothing.
- **`testing`**: helpers for tests, and a check of a program's texts against its code, and one that
  refuses vague names. Only with the feature `testing`.

## How to use it

```toml
[dependencies]
tiph = { git = "https://github.com/ostropunk/tiph", tag = "v0.3.0" }

[dev-dependencies]
tiph = { git = "https://github.com/ostropunk/tiph", tag = "v0.3.0", features = ["testing"] }
```

At the very beginning of `main`, say which program it is. `start` also makes the program use the system's locale. If
you leave it out, the program stops with an error the first time that it looks up a text or writes a file, also in
tests:

```rust
static APP: tiph::App = tiph::App {
    command: "myviewer", // also the name of its folders and hidden files
    name: "My Viewer",
    old_commands: &[],
    languages: &[("en", include_str!("../languages/en.toml"))],
    language: || None, // use the system's language
};

tiph::start(&APP);
```

On a Mac, a program that is started from the Finder isn't told the user's language. It has to set the variable `LANG`
itself, before `start`.

Then describe the tables in your library. `upgrade` changes them from one version to a later one; version 0 is an
empty file:

```rust
static TABLES: tiph::library::Tables = tiph::library::Tables {
    version: 1,
    upgrade: |conn, _from, _to| conn.execute_batch("CREATE TABLE pictures (path TEXT PRIMARY KEY)"),
};

let library = TABLES.open(path)?;
TABLES.make_daily_backup(&library, path)?; // the day's backup, if it is due
```

## Texts

Each text has a key, such as `files.there_already`. It is taken from the first of these files that has the key:

1. the user's own, `~/.local/share/<command>/languages/<code>.toml`
2. the program's
3. [`languages/`](languages) here, for the texts of this library: English and Swedish

If none of them has the text in the user's language, it is shown in English. In every text, `{app}` is the program's
name and `{command}` its command.

**To add a language,** copy `languages/en.toml` to `languages/<code>.toml`, translate the right-hand sides, keep
every `{name}`, and add the file to `BUILT_IN` in `src/lang.rs`. `cargo test` checks it.

**The macros** `t!` and `tn!` give a text by its key. Each program defines them itself: see
[Apertiph's `lang.rs`](https://github.com/ostropunk/apertiph/blob/main/core/src/lang.rs).

## More

What it is built from, and how it is tested: [docs/specs.md](docs/specs.md). Licence: MIT.
