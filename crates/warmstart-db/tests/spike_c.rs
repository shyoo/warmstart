mod common;

use std::{
    sync::{mpsc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

use common::TestDir;
use warmstart_db::Db;

#[test]
fn spike_c_parallel_readers_while_writer_is_uncommitted() {
    const READERS: usize = 8;
    const QUERIES_PER_READER: usize = 100;
    const READ_DEADLINE: Duration = Duration::from_secs(2);

    let dir = TestDir::new();
    let db = Db::open(dir.path().join("spike.db")).unwrap();
    // Use the writer directly so even the first read connection opens during the transaction.
    db.put_setting("snapshot", &1, 1).unwrap();
    let db = &db;
    let checkout_hold = (Mutex::new(false), Condvar::new());
    let checkout_hold = &checkout_hold;
    let sqlite = thread::scope(|scope| {
        let (writer_started, started) = mpsc::channel();
        let (release_writer, writer_release) = mpsc::channel();
        let writer = scope.spawn(move || {
            db.write(|tx| {
                tx.execute("update settings set value = '2' where key = 'snapshot'", [])?;
                writer_started.send(Instant::now()).unwrap();
                writer_release
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
                Ok(())
            })
            .unwrap();
        });
        let write_start = started.recv_timeout(READ_DEADLINE).unwrap();

        let (results, readings) = mpsc::channel();
        for _ in 0..READERS {
            let results = results.clone();
            scope.spawn(move || {
                let checkout_started = Instant::now();
                db.read(|conn| {
                    assert!(conn.is_readonly(rusqlite::DatabaseName::Main)?);
                    let sqlite: String =
                        conn.query_row("select sqlite_version()", [], |r| r.get(0))?;
                    let mut query =
                        conn.prepare("select value from settings where key = 'snapshot'")?;
                    let first: i64 = query
                        .query_row([], |r| r.get::<_, String>(0))?
                        .parse()
                        .unwrap();
                    let first_read = checkout_started.elapsed();
                    assert_eq!(first, 1);
                    for _ in 1..QUERIES_PER_READER {
                        let value: String = query.query_row([], |r| r.get(0))?;
                        assert_eq!(value, "1");
                    }
                    results
                        .send((first_read, checkout_started.elapsed(), sqlite))
                        .unwrap();
                    // Keep every reader checked out until all eight report, proving overlap.
                    let (release, changed) = checkout_hold;
                    drop(
                        changed
                            .wait_while(release.lock().unwrap(), |released| !*released)
                            .unwrap(),
                    );
                    Ok(())
                })
                .unwrap();
            });
        }

        let samples = (0..READERS)
            .map(|_| readings.recv_timeout(READ_DEADLINE.saturating_sub(write_start.elapsed())))
            .collect::<Result<Vec<_>, _>>();
        let writer_held = write_start.elapsed();
        *checkout_hold.0.lock().unwrap() = true;
        checkout_hold.1.notify_all();
        release_writer.send(()).unwrap();
        writer.join().unwrap();

        let samples =
            samples.expect("all readers must finish their queries while the writer is held");
        assert!(writer_held < READ_DEADLINE);
        let first = samples.iter().map(|sample| sample.0).max().unwrap();
        let batch = samples.iter().map(|sample| sample.1).max().unwrap();
        eprintln!("Spike C: {READERS} readers × {QUERIES_PER_READER} SELECTs; longest first read {first:?}; longest batch {batch:?}; writer held through results {writer_held:?}");
        samples[0].2.clone()
    });

    eprintln!("Spike C: SQLite {sqlite}");
    assert_eq!(db.get_setting::<i64>("snapshot").unwrap(), Some((2, 1)));
}
