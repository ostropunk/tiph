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
//! - [`updates`]: whether there is a newer version at GitHub
//! - `testing`: helpers for tests (with the feature `testing`)
//!
//! Before it uses anything here, a program calls [`start`] to say which program it is.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

#[macro_use]
pub mod lang;
pub mod backup;
pub mod fsx;
pub mod library;
pub mod settings;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod updates;
pub mod watch;
pub mod writer;

/// What this library needs to know about the program that uses it.
pub struct App {
    /// The command that starts it, such as "apertiph". Its folders, its hidden files and its messages in the
    /// log have this name too.
    pub command: &'static str,
    /// Its name as the user reads it, "Apertiph".
    pub name: &'static str,
    /// The commands it had before, if it has changed its name. Left-over hidden files with these names are
    /// removed as if they were its own.
    pub old_commands: &'static [&'static str],
    /// Its texts: for each language the code, such as "sv", and what is in the language file. English must be
    /// there, and have every text.
    pub languages: &'static [(&'static str, &'static str)],
    /// Gives the language that the user has chosen in the program, if any. If none, the system's is used.
    /// This function must not look up a text itself: it is called while the first text is looked up, and
    /// would wait for ever.
    pub language: fn() -> Option<String>,
}

static APP: OnceLock<&App> = OnceLock::new();

/// Says which program this is, and makes it use the system's locale: that decides the names of months and the
/// decimal mark. (GTK does the same when it starts, but a command may run without GTK.) Call this before
/// anything else, and before other threads are started. Only the first call has an effect. A program's tests
/// must call it too, for example in a helper that all of them use.
pub fn start(app: &'static App) {
    APP.get_or_init(|| {
        if !IS_TEST {
            use_system_locale();
        }
        app
    });
}

/// Whether the system's way of writing numbers is in use. False if its locale isn't installed.
pub(crate) static HAS_NUMBER_LOCALE: AtomicBool = AtomicBool::new(false);

/// Makes the program use the system's locale. If a part of it isn't installed, such as the one for dates, the others
/// are used all the same: one call for all of them would change nothing then.
fn use_system_locale() {
    let use_part = |part| {
        // SAFETY: a plain call. It is made before there are other threads: see `start`.
        let result = unsafe { libc::setlocale(part, c"".as_ptr()) };
        !result.is_null()
    };
    let has_all = use_part(libc::LC_ALL);
    if !has_all {
        for part in [libc::LC_CTYPE, libc::LC_COLLATE, libc::LC_MESSAGES, libc::LC_MONETARY, libc::LC_TIME] {
            use_part(part);
        }
    }
    HAS_NUMBER_LOCALE.store(has_all || use_part(libc::LC_NUMERIC), Ordering::Relaxed);
}

pub(crate) fn app() -> &'static App {
    // (The tests of this library belong to no program, so they get one here.)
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

/// Whether this is built for tests, the library's own or a program's. Texts are then in English, and some
/// waits are shorter.
const IS_TEST: bool = cfg!(any(test, feature = "testing"));
