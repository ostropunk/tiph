//! What [Apertiph](https://github.com/ostropunk/apertiph) and
//! [Digistiph](https://github.com/ostropunk/digistiph) have in common under the window. No GTK here.
//!
//! - [`lang`]: the texts, in the user's language
//! - [`fsx`]: files, without ever writing over another or losing one
//! - [`library`]: opening the SQLite file, and bringing its tables up to date
//! - [`backup`]: copies of that file, and the way back to one
//! - [`writer`]: writes to it, off the window's thread
//! - [`watch`]: the folders whose contents are in it
//! - [`settings`]: the user's settings file
//! - `testing`: helpers for tests (with the feature `testing`)
//!
//! A program says who it is with [`start`], first of all.

use std::sync::OnceLock;

#[macro_use]
pub mod lang;
pub mod backup;
pub mod fsx;
pub mod library;
pub mod settings;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod watch;
pub mod writer;

/// The program that uses this.
pub struct App {
    /// Its command, "apertiph": also the name of its folders, of its hidden files and in the log.
    pub command: &'static str,
    /// Its name as the user reads it, "Apertiph".
    pub name: &'static str,
    /// What it was called before: hidden files with these names are its own too.
    pub old_commands: &'static [&'static str],
    /// Its texts: (code, language file). English is there, and has them all.
    pub languages: &'static [(&'static str, &'static str)],
    /// The language the user chose in the program, if any; else the system's is used. It can't ask for a text
    /// itself: it is called when the first one is looked up.
    pub language: fn() -> Option<String>,
}

static APP: OnceLock<&App> = OnceLock::new();

/// Says which program this is, and takes the system's locale, for the names of months and the decimal mark. (GTK
/// does that too when it starts; a command may run without it.) To be called first of all, before there are other
/// threads. The first call counts. A program's tests call it too, in what they all use: `testutil`, say.
pub fn start(app: &'static App) {
    APP.get_or_init(|| {
        if !IS_TEST {
            // SAFETY: a plain call; see above about threads.
            unsafe { libc::setlocale(libc::LC_ALL, c"".as_ptr()) };
        }
        app
    });
}

pub(crate) fn app() -> &'static App {
    // (The tests here have no program.)
    #[cfg(test)]
    start(&App {
        command: "tiph",
        name: "Tiph",
        old_commands: &["old-tiph"],
        languages: &[],
        language: || None,
    });
    APP.get().expect("tiph::start is called first of all")
}

/// Whether tests run this, its own or a program's. Texts are then English, and waits are short.
const IS_TEST: bool = cfg!(any(test, feature = "testing"));
