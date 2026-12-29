//! The window's way of writing to the library: on a thread with a connection of its own, one
//! write after the other. Another writer (a scan, an import, another program) may have the library
//! locked for a moment; the window goes on meanwhile. The window's own connection only reads.

use std::path::PathBuf;
use std::sync::mpsc;

use rusqlite::Connection;

use crate::library::Tables;

type Write = Box<dyn FnOnce(rusqlite::Result<&Connection>) + Send>;

#[derive(Clone)]
pub struct Writer {
    writes: mpsc::Sender<Write>,
}

impl Writer {
    /// Starts the thread for the library at `db`. (It opens it at the first write; if that fails,
    /// the write does, and the next one tries again.)
    pub fn start(tables: &'static Tables, db: PathBuf) -> Writer {
        let (writes, rx) = mpsc::channel::<Write>();
        let work = move || {
            let mut open: Option<Connection> = None;
            for write in rx {
                match open.take().map_or_else(|| tables.open(&db), Ok) {
                    Ok(conn) => write(Ok(open.insert(conn))),
                    Err(e) => write(Err(e)),
                }
            }
        };
        std::thread::Builder::new()
            .name(format!("{}-writer", crate::app().command))
            .spawn(work)
            .expect("a thread for writing to the library");
        Writer { writes }
    }

    /// Runs `write` after those asked for before it, and gives what came of it.
    pub async fn run<T: Send + 'static>(
        &self,
        write: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> rusqlite::Result<T> {
        self.ask(write).recv().await.unwrap_or(Err(rusqlite::Error::InvalidQuery))
    }

    /// The same for work that is off the window's thread already.
    pub fn run_and_wait<T: Send + 'static>(
        &self,
        write: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> rusqlite::Result<T> {
        self.ask(write).recv_blocking().unwrap_or(Err(rusqlite::Error::InvalidQuery))
    }

    fn ask<T: Send + 'static>(
        &self,
        write: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> async_channel::Receiver<rusqlite::Result<T>> {
        let (done, result) = async_channel::bounded(1);
        let write: Write = Box::new(move |conn| {
            let _ = done.send_blocking(conn.and_then(write));
        });
        // (Neither fails unless a write panicked, and the thread ended with it.)
        let _ = self.writes.send(write);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::TEST_TABLES;

    /// One after the other, in the order asked; one that fails doesn't stop those after it.
    #[test]
    fn writes_are_done_in_order() {
        let d = crate::testing::TempDir::new("writer");
        let db = d.path().join("library.db");
        let writer = Writer::start(&TEST_TABLES, db.clone());
        let add = |name: &'static str| {
            move |conn: &Connection| conn.execute("INSERT INTO albums (name) VALUES (?1)", [name])
        };
        let asked = ["One", "One", "Two"].map(|name| writer.ask(add(name)));
        assert_eq!(asked.map(|done| done.recv_blocking().unwrap().is_ok()), [true, false, true]);
        let count = |conn: &Connection| conn.query_row("SELECT COUNT(*) FROM albums", [], |r| r.get(0));
        assert_eq!(writer.run_and_wait::<i64>(count), Ok(2));
        assert_eq!(count(&TEST_TABLES.open(&db).unwrap()), Ok(2));
    }
}
