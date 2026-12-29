//! How the window writes to the library: on another thread, which has its own connection and does one write
//! after the other. If something else is writing (a scan, an import, another program), only that thread
//! waits, and the window goes on working. The window's own connection only reads.

use std::path::PathBuf;
use std::sync::mpsc;

use rusqlite::Connection;

use crate::library::Tables;

type WriteJob = Box<dyn FnOnce(rusqlite::Result<&Connection>) + Send>;

#[derive(Clone)]
pub struct Writer {
    job_sender: mpsc::Sender<WriteJob>,
}

impl Writer {
    /// Starts the thread for the library file at `db`. (The thread opens the file at the first write. If it
    /// can't, that write fails, and the next write tries again.)
    pub fn start(tables: &'static Tables, db: PathBuf) -> Writer {
        let (job_sender, job_receiver) = mpsc::channel::<WriteJob>();
        let run_jobs = move || {
            let mut open_conn: Option<Connection> = None;
            for job in job_receiver {
                match open_conn.take().map_or_else(|| tables.open(&db), Ok) {
                    Ok(conn) => job(Ok(open_conn.insert(conn))),
                    Err(e) => job(Err(e)),
                }
            }
        };
        std::thread::Builder::new()
            .name(format!("{}-writer", crate::app().command))
            .spawn(run_jobs)
            .expect("a thread for writing to the library");
        Writer { job_sender }
    }

    /// Runs `write` on the thread, after the writes that were sent earlier, and gives its result.
    pub async fn run<T: Send + 'static>(
        &self,
        write: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> rusqlite::Result<T> {
        self.send_job(write).recv().await.unwrap_or(Err(rusqlite::Error::InvalidQuery))
    }

    /// Does the same as [`run`](Writer::run), but blocks until it is done. Not for the window's own thread.
    pub fn run_and_wait<T: Send + 'static>(
        &self,
        write: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> rusqlite::Result<T> {
        self.send_job(write).recv_blocking().unwrap_or(Err(rusqlite::Error::InvalidQuery))
    }

    fn send_job<T: Send + 'static>(
        &self,
        write: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> async_channel::Receiver<rusqlite::Result<T>> {
        let (result_sender, result_receiver) = async_channel::bounded(1);
        let job: WriteJob = Box::new(move |conn| {
            let _ = result_sender.send_blocking(conn.and_then(write));
        });
        // (This fails only if an earlier write panicked and so ended the thread: the caller then gets an
        // error. The sending above fails only if nobody waits for the result any more.)
        let _ = self.job_sender.send(job);
        result_receiver
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::TEST_TABLES;

    /// The writes are done in the order they were sent, and one that fails doesn't stop the later ones.
    #[test]
    fn writes_are_done_in_order() {
        let temp_dir = crate::testing::TempDir::new("writer");
        let db = temp_dir.path().join("library.db");
        let writer = Writer::start(&TEST_TABLES, db.clone());
        let add_album = |name: &'static str| {
            move |conn: &Connection| conn.execute("INSERT INTO albums (name) VALUES (?1)", [name])
        };
        let result_receivers = ["One", "One", "Two"].map(|name| writer.send_job(add_album(name)));
        assert_eq!(
            result_receivers.map(|result_receiver| result_receiver.recv_blocking().unwrap().is_ok()),
            [true, false, true]
        );
        let count = |conn: &Connection| conn.query_row("SELECT COUNT(*) FROM albums", [], |row| row.get(0));
        assert_eq!(writer.run_and_wait::<i64>(count), Ok(2));
        assert_eq!(count(&TEST_TABLES.open(&db).unwrap()), Ok(2));
    }
}
