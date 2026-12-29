# Specs

- **Language:** Rust, edition 2024, 1.92 or later (glib needs it).
- **System:** Linux, or a Mac. What each does in its own way is in `src/fsx/linux.rs` and `src/fsx/mac.rs`. No GTK, no
  screen.
- **Memory:** it holds the texts of the user's language and of English. While a new backup is compared with an
  earlier one of the same size, both are in memory.

## Dependencies

| Crate | For | Licence |
| --- | --- | --- |
| `rusqlite`, with SQLite itself built in | the library and its backups | MIT; SQLite: public domain |
| `glib` (needs the system's GLib 2) | the user's folders, local time, the log | MIT; GLib: LGPL-2.1-or-later |
| `notify` | watching folders | CC0-1.0 |
| `toml` | language files, settings | MIT or Apache-2.0 |
| `async-channel` | answers from the writer's thread | MIT or Apache-2.0 |
| `thiserror`, `libc` | errors, system calls | MIT or Apache-2.0 |
| `semver`, `serde_json` | version numbers, and what GitHub says about them | MIT or Apache-2.0 |

Some functions take or give types from `rusqlite` and `toml`. So a program must use the same versions of these two
as this library.

## Tests

`cargo test`. They write only to folders of their own in the system's temp folder and in `/dev/shm`, and take a few
seconds. If there is no `/dev/shm`, as on a Mac, `TIPH_TEST_DISK` can name a folder on another disk; else the tests of
moving to another disk are skipped. The tests of a full disk run in processes of their own, with a limit on file sizes.

## Versions

Each version that a program uses has a tag, such as `v0.1.0`. The number in the middle goes up when programs must
change something to use the new version.
