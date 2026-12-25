use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::{DbError, SCHEMA_BASELINE_VERSION};

const BASELINE_SQL: &str = include_str!("baseline.sql");

struct Migration {
    version: u32,
    apply: fn(&Transaction<'_>) -> rusqlite::Result<()>,
}

// Append replay-safe migrations here, beginning with version 102. Each migration and its
// version bump commit together. Never change the baseline or an already released migration.
const MIGRATIONS: &[Migration] = &[];

pub(super) fn migrate(connection: &mut Connection) -> Result<(), DbError> {
    migrate_with(connection, MIGRATIONS)
}

fn migrate_with(connection: &mut Connection, migrations: &[Migration]) -> Result<(), DbError> {
    let supported = SCHEMA_BASELINE_VERSION + migrations.len() as u32;
    for (offset, migration) in migrations.iter().enumerate() {
        assert_eq!(
            migration.version,
            SCHEMA_BASELINE_VERSION + 1 + offset as u32
        );
    }

    loop {
        // Re-read under the write lock so concurrent opens cannot both initialize or migrate.
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let next = match version {
            0 => {
                let occupied: bool =
                    tx.query_row("select exists(select 1 from sqlite_schema)", [], |row| {
                        row.get(0)
                    })?;
                if occupied {
                    return Err(DbError::UnversionedDatabase);
                }
                tx.execute_batch(BASELINE_SQL)?;
                SCHEMA_BASELINE_VERSION
            }
            found if found < SCHEMA_BASELINE_VERSION => {
                return Err(DbError::UnsupportedSchemaVersion {
                    found,
                    minimum: SCHEMA_BASELINE_VERSION,
                });
            }
            found if found > supported => {
                return Err(DbError::NewerSchemaVersion { found, supported });
            }
            current if current == supported => return Ok(()),
            current => {
                let migration = &migrations[(current - SCHEMA_BASELINE_VERSION) as usize];
                (migration.apply)(&tx)?;
                migration.version
            }
        };
        tx.pragma_update(None, "user_version", next)?;
        tx.commit()?;
        if next == supported {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forward_migrations_are_atomic_and_accept_replays() {
        let mut connection = Connection::open_in_memory().unwrap();
        let failing_migrations = [
            Migration {
                version: 102,
                apply: |tx| {
                    tx.execute_batch("create table if not exists test_migration (id integer)")
                },
            },
            Migration {
                version: 103,
                apply: |tx| {
                    tx.execute_batch("insert into test_migration values (42)")?;
                    tx.execute_batch("insert into missing_table values (0)")
                },
            },
        ];
        assert!(migrate_with(&mut connection, &failing_migrations).is_err());

        let version = |conn: &Connection| {
            conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
                .unwrap()
        };
        assert_eq!(version(&connection), 102);
        let count = |conn: &Connection| {
            conn.query_row("select count(*) from test_migration", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
        };
        assert_eq!(count(&connection), 0);

        let migrations = [
            Migration {
                version: 102,
                apply: failing_migrations[0].apply,
            },
            Migration {
                version: 103,
                apply: |tx| {
                    tx.execute_batch("create index if not exists test_index on test_migration(id)")
                },
            },
        ];
        migrate_with(&mut connection, &migrations).unwrap();
        assert_eq!(version(&connection), 103);
        connection.pragma_update(None, "user_version", 101).unwrap();
        migrate_with(&mut connection, &migrations).unwrap();
        assert_eq!(version(&connection), 103);
    }
}
