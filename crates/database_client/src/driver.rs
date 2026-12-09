use std::ptr::NonNull;

use anyhow::{Result, bail};
use futures::{StreamExt as _, stream::BoxStream};
use gpui::SharedString;
use sqlx::{
    Column as _, ConnectOptions as _, Connection as _, Database, Decode, Either, Row,
    TypeInfo as _, ValueRef as _,
    mysql::{MySql, MySqlConnectOptions, MySqlConnection, MySqlQueryResult},
    postgres::{PgConnectOptions, PgConnection, PgQueryResult, Postgres},
    sqlite::{SqliteConnectOptions, SqliteConnection, SqliteQueryResult, SqliteRow},
};

use crate::{
    connections::{Connection, Engine},
    dsn, redis_commands,
};

/// Results past this many rows are dropped, and the result says it was truncated.
pub const ROW_LIMIT: usize = 10_000;

pub struct ResultSet {
    pub columns: Vec<Column>,
    /// `None` is SQL NULL.
    pub rows: Vec<Vec<Option<SharedString>>>,
    pub truncated: bool,
}

pub struct Column {
    pub name: SharedString,
    pub type_name: SharedString,
}

pub enum Outcome {
    /// The rows of the last statement that returned any.
    Rows(ResultSet),
    /// No statement returned rows; the total rows they changed.
    Affected(u64),
}

/// An open connection, kept between runs so session state (attached databases, settings) lasts.
pub enum Session {
    Sqlite(SqliteConnection),
    MySql(MySqlConnection),
    Postgres(PgConnection),
    Redis(redis::aio::MultiplexedConnection),
}

/// Stops the statement a session is running, on the server side.
#[derive(Clone)]
pub enum Canceller {
    Sqlite(SqliteInterrupt),
    /// `KILL QUERY` from a second connection.
    MySql {
        options: MySqlConnectOptions,
        connection_id: u64,
    },
    /// `pg_cancel_backend` from a second connection.
    Postgres {
        options: PgConnectOptions,
        backend_pid: i32,
    },
}

#[derive(Clone, Copy)]
pub struct SqliteInterrupt(NonNull<libsqlite3_sys::sqlite3>);

// SAFETY: sqlite3_interrupt may be called from any thread while the connection is open. The panel
// calls it only while the run that owns the connection is in progress, so the connection is open.
unsafe impl Send for SqliteInterrupt {}
unsafe impl Sync for SqliteInterrupt {}

impl Canceller {
    pub async fn cancel(self) -> Result<()> {
        match self {
            Canceller::Sqlite(handle) => unsafe {
                libsqlite3_sys::sqlite3_interrupt(handle.0.as_ptr())
            },
            Canceller::MySql {
                options,
                connection_id,
            } => {
                let mut connection = options.connect().await?;
                let kill = format!("KILL QUERY {connection_id}");
                sqlx::query(&kill).execute(&mut connection).await?;
                connection.close().await?;
            }
            Canceller::Postgres {
                options,
                backend_pid,
            } => {
                let mut connection = options.connect().await?;
                sqlx::query("select pg_cancel_backend($1)")
                    .bind(backend_pid)
                    .execute(&mut connection)
                    .await?;
                connection.close().await?;
            }
        }
        Ok(())
    }
}

impl Session {
    /// The canceller is `None` when the engine can't stop a command on the server side (Redis
    /// runs each command to completion); cancelling then drops the run and its connection.
    pub async fn connect(connection: &Connection) -> Result<(Session, Option<Canceller>)> {
        match connection.driver {
            Engine::Sqlite => {
                // shortcut: dataSourceName is used as a plain path; go-sqlite3's `file:...?mode=ro`
                // URIs (valid for sqls) aren't parsed. Upgrade if someone saves one.
                let mut connection = SqliteConnectOptions::new()
                    .filename(&connection.data_source_name)
                    .connect()
                    .await?;
                let handle = connection.lock_handle().await?.as_raw_handle();
                Ok((
                    Session::Sqlite(connection),
                    Some(Canceller::Sqlite(SqliteInterrupt(handle))),
                ))
            }
            Engine::MySql => {
                let options = dsn::mysql(&connection.data_source_name)?;
                let mut connection = options.connect().await?;
                let (connection_id,): (u64,) = sqlx::query_as("select connection_id()")
                    .fetch_one(&mut connection)
                    .await?;
                Ok((
                    Session::MySql(connection),
                    Some(Canceller::MySql {
                        options,
                        connection_id,
                    }),
                ))
            }
            Engine::Postgres => {
                let options = dsn::postgres(&connection.data_source_name)?;
                let mut connection = options.connect().await?;
                let (backend_pid,): (i32,) = sqlx::query_as("select pg_backend_pid()")
                    .fetch_one(&mut connection)
                    .await?;
                Ok((
                    Session::Postgres(connection),
                    Some(Canceller::Postgres {
                        options,
                        backend_pid,
                    }),
                ))
            }
            Engine::Redis => {
                let client = redis::Client::open(connection.data_source_name.as_str())?;
                // The default 500 ms reply timeout fails blocking commands like BLPOP while leaving
                // them blocked on the server, in front of every later command on this connection.
                let config = redis::AsyncConnectionConfig::new().set_response_timeout(None);
                let connection = client
                    .get_multiplexed_async_connection_with_config(&config)
                    .await?;
                Ok((Session::Redis(connection), None))
            }
        }
    }

    pub async fn execute(&mut self, sql: &str) -> Result<Outcome> {
        match self {
            Session::Sqlite(connection) => {
                collect(
                    sqlx::raw_sql(sql).fetch_many(&mut *connection),
                    SqliteQueryResult::rows_affected,
                    sqlite_cell,
                )
                .await
            }
            Session::MySql(connection) => {
                collect(
                    sqlx::raw_sql(sql).fetch_many(&mut *connection),
                    MySqlQueryResult::rows_affected,
                    text_cell::<MySql>,
                )
                .await
            }
            Session::Postgres(connection) => {
                collect(
                    sqlx::raw_sql(sql).fetch_many(&mut *connection),
                    PgQueryResult::rows_affected,
                    text_cell::<Postgres>,
                )
                .await
            }
            Session::Redis(connection) => {
                let mut last = None;
                for line in redis_commands::command_lines(sql) {
                    let args = redis_commands::split_command(line)?;
                    let Some((name, rest)) = args.split_first() else {
                        continue;
                    };
                    let reply = redis::cmd(name)
                        .arg(rest)
                        .query_async::<redis::Value>(connection)
                        .await?;
                    last = Some(redis_commands::reply_grid(&args, reply));
                }
                match last {
                    Some(set) => Ok(Outcome::Rows(set)),
                    None => bail!("no Redis command on these lines"),
                }
            }
        }
    }
}

/// Reads a multi-statement stream, where each statement's rows come before its query result.
async fn collect<Q, R: Row>(
    mut stream: BoxStream<'_, sqlx::Result<Either<Q, R>>>,
    rows_affected: impl Fn(&Q) -> u64,
    cell: impl Fn(&R, usize) -> Option<SharedString>,
) -> Result<Outcome> {
    let mut affected = 0;
    let mut last = None;
    let mut current: Option<ResultSet> = None;
    while let Some(item) = stream.next().await {
        match item? {
            Either::Right(row) => {
                let set = current.get_or_insert_with(|| ResultSet {
                    columns: row
                        .columns()
                        .iter()
                        .map(|column| Column {
                            name: column.name().to_string().into(),
                            // SQLite reports computed columns, which have no declared type, as NULL.
                            type_name: match column.type_info().name() {
                                "NULL" => SharedString::default(),
                                name => name.to_string().into(),
                            },
                        })
                        .collect(),
                    rows: Vec::new(),
                    truncated: false,
                });
                if set.rows.len() == ROW_LIMIT {
                    set.truncated = true;
                    break;
                }
                set.rows
                    .push((0..row.len()).map(|index| cell(&row, index)).collect());
            }
            Either::Left(result) => {
                affected += rows_affected(&result);
                last = current.take().or(last);
            }
        }
    }
    // shortcut: a SELECT that returns no rows reports "0 rows affected", since the stream carries
    // no column names without a row. Upgrade by describing the statement first.
    Ok(match current.or(last) {
        Some(set) => Outcome::Rows(set),
        None => Outcome::Affected(affected),
    })
}

/// MySQL and PostgreSQL send results of plain (unprepared) queries as text, whatever the
/// column type; binary columns come out as the server's text form (PostgreSQL's `\\x...` hex).
fn text_cell<DB: Database>(row: &DB::Row, index: usize) -> Option<SharedString>
where
    usize: sqlx::ColumnIndex<DB::Row>,
    String: for<'r> Decode<'r, DB>,
{
    let value = row.try_get_raw(index).ok()?;
    if value.is_null() {
        return None;
    }
    let text = <String as Decode<DB>>::decode(value).unwrap_or_else(|error| format!("<{error}>"));
    Some(text.into())
}

fn sqlite_cell(row: &SqliteRow, index: usize) -> Option<SharedString> {
    let value = row.try_get_raw(index).ok()?;
    if value.is_null() {
        return None;
    }
    let text = if value.type_info().name() == "BLOB" {
        row.try_get_unchecked::<Vec<u8>, _>(index)
            .map(|bytes| format!("<{} bytes>", bytes.len()))
    } else {
        // SQLite converts any non-blob value to text.
        row.try_get_unchecked::<String, _>(index)
    };
    Some(text.unwrap_or_else(|error| format!("<{error}>")).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn notes_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.db");
        let connection = Connection {
            alias: "notes".into(),
            driver: Engine::Sqlite,
            data_source_name: path.to_string_lossy().into_owned(),
        };
        std::fs::File::create(&path).unwrap();
        (dir, connection)
    }

    fn rows(outcome: Outcome) -> ResultSet {
        match outcome {
            Outcome::Rows(set) => set,
            Outcome::Affected(n) => panic!("expected rows, got {n} affected"),
        }
    }

    #[tokio::test]
    async fn runs_statements_and_formats_cells() {
        let (_dir, connection) = notes_db();
        let (mut session, _) = Session::connect(&connection).await.unwrap();

        let outcome = session
            .execute("create table notes (id integer, title text, score real, data blob); insert into notes values (1, 'groceries', 2.5, x'0102'), (2, null, null, null)")
            .await
            .unwrap();
        assert!(matches!(outcome, Outcome::Affected(2)));

        let set = rows(
            session
                .execute("select * from notes order by id")
                .await
                .unwrap(),
        );
        let names: Vec<_> = set.columns.iter().map(|c| c.name.as_ref()).collect();
        assert_eq!(names, ["id", "title", "score", "data"]);
        let first: Vec<_> = set.rows[0].iter().map(|c| c.as_deref()).collect();
        assert_eq!(
            first,
            [Some("1"), Some("groceries"), Some("2.5"), Some("<2 bytes>")]
        );
        assert_eq!(set.rows[1][1..], [None, None, None]);
        assert!(!set.truncated);

        let error = session
            .execute("select * from missing")
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("no such table"), "{error}");
    }

    #[tokio::test]
    async fn truncates_at_the_row_limit() {
        let (_dir, connection) = notes_db();
        let (mut session, _) = Session::connect(&connection).await.unwrap();
        let sql = format!(
            "with recursive n(i) as (select 1 union all select i + 1 from n where i < {}) select i from n",
            ROW_LIMIT + 1
        );
        let set = rows(session.execute(&sql).await.unwrap());
        assert_eq!(set.rows.len(), ROW_LIMIT);
        assert!(set.truncated);
    }

    #[tokio::test]
    async fn cancel_interrupts_a_running_statement() {
        let (_dir, connection) = notes_db();
        let (mut session, canceller) = Session::connect(&connection).await.unwrap();
        let canceller = canceller.unwrap();
        // Counts forever until interrupted.
        let endless = "with recursive n(i) as (select 1 union all select i + 1 from n) select count(*) from n";
        let started = Instant::now();
        let cancel = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            canceller.cancel().await.unwrap();
        });
        let error = session.execute(endless).await.err().unwrap();
        cancel.await.unwrap();
        assert!(error.to_string().contains("interrupt"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        // The session stays usable after a cancel.
        assert!(matches!(
            rows(session.execute("select 1").await.unwrap()).rows[0][0].as_deref(),
            Some("1")
        ));
    }

    /// A real server from `var`, as an sqls connection string; the test is skipped without it.
    fn server(var: &str, driver: Engine) -> Option<Connection> {
        let Ok(data_source_name) = std::env::var(var) else {
            eprintln!("skipped: set {var} to run against a real server");
            return None;
        };
        Some(Connection {
            alias: "test".into(),
            driver,
            data_source_name,
        })
    }

    async fn server_suite(connection: Connection, endless: &str) {
        let (mut session, canceller) = Session::connect(&connection).await.unwrap();
        let canceller = canceller.unwrap();
        session
            .execute("drop table if exists zsql_test")
            .await
            .unwrap();
        let outcome = session
            .execute("create table zsql_test (id int, title varchar(20), score real); insert into zsql_test values (1, 'groceries', 2.5), (2, null, null)")
            .await
            .unwrap();
        assert!(matches!(outcome, Outcome::Affected(2)));

        let set = rows(
            session
                .execute("select * from zsql_test order by id")
                .await
                .unwrap(),
        );
        let names: Vec<_> = set.columns.iter().map(|c| c.name.as_ref()).collect();
        assert_eq!(names, ["id", "title", "score"]);
        let first: Vec<_> = set.rows[0].iter().map(|c| c.as_deref()).collect();
        assert_eq!(first, [Some("1"), Some("groceries"), Some("2.5")]);
        assert_eq!(set.rows[1][1..], [None, None]);

        let error = session
            .execute("select * from zsql_missing")
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("zsql_missing"), "{error}");

        let started = Instant::now();
        let cancel = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            canceller.cancel().await.unwrap();
        });
        // Some statements end normally when killed (MySQL's SLEEP and BENCHMARK); the panel shows
        // any run you cancelled as cancelled, so what matters here is that it stopped promptly.
        let result = session.execute(endless).await;
        cancel.await.unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        eprintln!(
            "cancelled after {:?}: {:?}",
            started.elapsed(),
            result.err()
        );
        assert!(matches!(
            rows(session.execute("select 1").await.unwrap()).rows[0][0].as_deref(),
            Some("1")
        ));
        session.execute("drop table zsql_test").await.unwrap();
    }

    #[tokio::test]
    async fn mysql_server() {
        if let Some(connection) = server("ZSQL_TEST_MYSQL", Engine::MySql) {
            server_suite(
                connection,
                "select count(*) from information_schema.columns a, information_schema.columns b, information_schema.columns c",
            )
            .await;
        }
    }

    #[tokio::test]
    async fn postgres_server() {
        if let Some(connection) = server("ZSQL_TEST_POSTGRES", Engine::Postgres) {
            server_suite(connection, "select pg_sleep(60)").await;
        }
    }

    #[tokio::test]
    async fn redis_server() {
        let Some(connection) = server("ZSQL_TEST_REDIS", Engine::Redis) else {
            return;
        };
        let (mut session, canceller) = Session::connect(&connection).await.unwrap();
        assert!(canceller.is_none());
        let set = rows(
            session
                .execute("DEL zsql:user\nHSET zsql:user name Ada \"favorite color\" green\n# read it back\nHGETALL zsql:user")
                .await
                .unwrap(),
        );
        assert_eq!(set.columns[0].name.as_ref(), "field");
        assert_eq!(set.rows.len(), 2);
        assert!(
            set.rows
                .contains(&vec![Some("favorite color".into()), Some("green".into())])
        );

        let error = session.execute("HGET zsql:user").await.err().unwrap();
        assert!(
            error.to_string().contains("wrong number of arguments"),
            "{error}"
        );
        session.execute("DEL zsql:user").await.unwrap();
        // A blocking command waits (no reply timeout) until its run is dropped.
        let blocked = tokio::time::timeout(
            Duration::from_secs(1),
            session.execute("BLPOP zsql:never 0"),
        )
        .await;
        assert!(blocked.is_err(), "BLPOP returned instead of blocking");
    }
}
