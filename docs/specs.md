# Specs

- **Language:** Rust, edition 2024, 1.92 or later (glib needs it).
- **System:** Linux, or a Mac. What each does in its own way is in `src/fsx/linux.rs` and `src/fsx/mac.rs`. No GTK, no
  screen.
- **Memory:** the texts of one language, and English. While a backup is compared with an earlier one
  of the same size, both are in memory.

## Dependencies

| Crate | For | Licence |
| --- | --- | --- |
| `rusqlite`, with SQLite itself built in | the library and its backups | MIT; SQLite: public domain |
| `glib` (needs the system's GLib 2) | the user's folders, local time, the log | MIT; GLib: LGPL-2.1-or-later |
| `notify` | watching folders | CC0-1.0 |
| `toml` | language files, settings | MIT or Apache-2.0 |
| `async-channel` | answers from the writer's thread | MIT or Apache-2.0 |
| `thiserror`, `libc` | errors, system calls | MIT or Apache-2.0 |

`rusqlite`'s and `toml`'s types are in the interface: a program needs the same versions of them as this library.

## Tests

`cargo test`. They write only to folders of their own in the system's temp folder and `/dev/shm`, and take a few
seconds. Those for a full disk run in a process of their own with a limit on file sizes.

## Versions

Each version that a program uses has a tag, `v0.1.0`. The number in the middle goes up when a program has to
change something to use it.
