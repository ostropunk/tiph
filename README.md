# tiph

What [Apertiph](https://github.com/ostropunk/apertiph), a picture viewer, and
[Digistiph](https://github.com/ostropunk/digistiph), a sample browser, have in common under the window. A Rust
library for Linux and Mac, named after the ending they share.

It is made for those two programs: it changes when they need it to, and isn't on crates.io. You are free to use
it, or parts of it, in yours.

## What is in it

- **`lang`**: every text in the user's language, with number forms, and a language file of the user's own.
- **`fsx`**: careful file handling. A move or a copy never writes over a file. One that is moved to another
  disk is compared before the original goes. What is half written has a hidden name, wherever the disk can rename
  safely.
- **`library`**: opens an SQLite file, and brings an older one up to date, after a copy of it was made.
- **`backup`**: a copy of that file a day when something has changed, checked before it counts; a few recent and
  a few older ones are kept. Goes back to one, also while the file is in use or when it is damaged.
- **`writer`**: writes to the library on a thread of its own, so that the window never waits.
- **`watch`**: tells when something changes in the user's folders, and knows which of them are away: on a disk
  that is unplugged.
- **`settings`**: changes one setting in a TOML file and leaves the others alone.
- **`testing`**: helpers for tests, and a check that all texts are there. Only with the feature `testing`.

## How to use it

```toml
[dependencies]
tiph = { git = "https://github.com/ostropunk/tiph", tag = "v0.1.0" }

[dev-dependencies]
tiph = { git = "https://github.com/ostropunk/tiph", tag = "v0.1.0", features = ["testing"] }
```

Say which program it is, first of all in `main`. That takes the system's locale too. Without it, the first text or
file stops the program with an error, also in tests:

```rust
static APP: tiph::App = tiph::App {
    command: "myviewer", // also the name of its folders and hidden files
    name: "My Viewer",
    old_commands: &[],
    languages: &[("en", include_str!("../languages/en.toml"))],
    language: || None, // the system's
};

tiph::start(&APP);
```

Then give it the library's tables. `upgrade` does the steps from one version to another:

```rust
static TABLES: tiph::library::Tables = tiph::library::Tables {
    version: 1,
    upgrade: |conn, _from, _to| conn.execute_batch("CREATE TABLE pictures (path TEXT PRIMARY KEY)"),
};

let library = TABLES.open(path)?;
TABLES.make_daily_backup(&library, path)?; // the day's backup, if it is due
```

## Texts

The texts are looked up by key (`files.there_already`) in these files, the first that has it:

1. the user's own, `~/.local/share/<command>/languages/<code>.toml`
2. the program's
3. [`languages/`](languages) here, for the texts of this library: English and Swedish

A key that is in none of them for the language shows in English. In every text, `{app}` is the program's name and
`{command}` its command.

**To add a language,** copy `languages/en.toml` to `languages/<code>.toml`, translate the right-hand sides, keep
every `{name}`, and add the file to `BUILT_IN` in `src/lang.rs`. `cargo test` checks it.

**The macros** `t!` and `tn!` are for each program to define, as its texts are its own: see
[Apertiph's `lang.rs`](https://github.com/ostropunk/apertiph/blob/main/core/src/lang.rs).

## More

What it is built from, and how it is tested: [docs/specs.md](docs/specs.md). Licence: MIT.
