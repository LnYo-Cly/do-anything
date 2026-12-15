//! End-to-end tests for the `db.query` step.
//!
//! Every SQLite test prepares its own database file with `rusqlite` in a
//! temporary directory and then runs the compiled binary against it, so no
//! database file is ever committed. The PostgreSQL tests need a server: they
//! read `DA_TEST_POSTGRES_URL` and print why they are skipped when it is unset.

// The whole file needs the built-in database step; a build without it compiles
// an empty test target.
#![cfg(feature = "db")]
// Every test uses a different subset of the helpers below.
#![allow(dead_code, unused_imports)]

use crate::support;

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use crate::support::TempDir;
use serde_json::Value;

/// The binary under test, as an absolute path.
fn da() -> &'static str {
    env!("CARGO_BIN_EXE_da")
}

/// Runs the binary with `dir` as its working directory.
fn run_da_in(dir: &Path, args: &[&str]) -> Output {
    Command::new(da())
        .current_dir(dir)
        .args(args)
        .output()
        .expect("failed to run the da binary")
}

/// Runs the binary with `dir` as its working directory and extra variables.
fn run_da_with_env(dir: &Path, args: &[&str], environment: &[(&str, &str)]) -> Output {
    let mut command = Command::new(da());
    command.current_dir(dir).args(args);
    for (name, value) in environment {
        command.env(name, value);
    }
    command.output().expect("failed to run the da binary")
}

fn exit_code(output: &Output) -> Option<i32> {
    output.status.code()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("test paths must be valid UTF-8")
}

/// Everything the run said, on either channel.
///
/// A run with `--output json` writes the whole report, including the message of
/// every problem, to standard output; standard error only carries diagnostics.
fn messages(output: &Output) -> String {
    format!("{}{}", stdout(output), stderr(output))
}

/// The `rows` of a successful single-step run, as JSON.
fn rows_of(output: &Output) -> Value {
    let parsed: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!("stdout must be one JSON value: {error}\n{}", stdout(output))
    });
    parsed["cases"][0]["steps"][0]["result"]["rows"].clone()
}

/// Runs one case and returns its output.
fn run_case(dir: &TempDir, case: &str) -> Output {
    let path = dir.write("case.yaml", case);
    run_da_in(
        dir.path(),
        &["--output", "json", "run", path_str(&path), "--no-bundle"],
    )
}

/// Statement used by the write gate, with the data it would change.
///
/// Every entry must be refused: a plain write in either case, a write hidden
/// behind a leading comment, a write inside a common table expression, and a
/// second statement behind a read.
///
/// SQLite has no data-modifying common table expression, so the `WITH ... DELETE`
/// entry is a syntax error there rather than a write an engine stopped.
/// PostgreSQL does have them, and in the PostgreSQL run of this test the
/// read-only transaction is what refuses it.
const WRITE_STATEMENTS: &[&str] = &[
    "INSERT INTO items (id, name) VALUES (99, 'mallory')",
    "insert into items (id, name) values (98, 'mallory')",
    "UPDATE items SET name = 'changed' WHERE id = 1",
    "DELETE FROM items WHERE id = 1",
    "CREATE TABLE extra (id INTEGER)",
    "DROP TABLE items",
    "-- a comment first\nINSERT INTO items (id, name) VALUES (97, 'mallory')",
    "WITH gone AS (DELETE FROM items RETURNING *) SELECT * FROM gone",
    "SELECT 1; INSERT INTO items (id, name) VALUES (96, 'mallory')",
    "  \n\tDELETE FROM items\n",
];

/// Creates a SQLite database with the rows every test asserts on.
fn sqlite_fixture(path: &Path) {
    let connection = rusqlite::Connection::open(path).expect("the fixture database must open");
    connection
        .execute_batch(
            "CREATE TABLE items (
                 id INTEGER PRIMARY KEY,
                 name TEXT,
                 score REAL,
                 flag INTEGER,
                 note TEXT,
                 data BLOB
             );
             INSERT INTO items VALUES (1, 'alice', 1.5, 1, NULL, X'00ff');
             INSERT INTO items VALUES (2, 'bob', 2.25, 0, 'hello', NULL);
             INSERT INTO items VALUES (3, 'carol', 3.0, 1, 'bye', X'10');",
        )
        .expect("the fixture schema must be written");
}

/// The names and rows of the fixture table, read straight from the file.
fn sqlite_rows(path: &Path) -> Vec<(i64, String)> {
    let connection = rusqlite::Connection::open(path).expect("the fixture database must open");
    let mut statement = connection
        .prepare("SELECT id, name FROM items ORDER BY id")
        .expect("the fixture table must be readable");
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("the fixture rows must be readable")
        .collect::<Result<Vec<_>, _>>()
        .expect("the fixture rows must decode")
}

fn fixture(dir: &TempDir) -> PathBuf {
    let path = dir.path().join("app.db");
    sqlite_fixture(&path);
    path
}

#[test]
fn one_query_returns_columns_rows_and_the_json_types() {
    let dir = TempDir::new("db-types");
    fixture(&dir);
    let case = r#"
name: Reads the order rows
steps:
  - db.query:
      url: sqlite:app.db
      sql: SELECT id, name, score, flag, note, data FROM items ORDER BY id
    expect:
      - path: $.columns
        equals: [id, name, score, flag, note, data]
      - path: $.row_count
        equals: 3
      - path: $.truncated
        equals: false
      - path: $.rows[0].id
        equals: 1
      - path: $.rows[0].name
        equals: alice
      - path: $.rows[0].score
        equals: 1.5
      - path: $.rows[0].flag
        equals: 1
      - path: $.rows[0].note
        equals: null
      - path: $.rows[0].data
        equals: "00ff"
      - path: $.rows[1].data
        equals: null
"#;

    let output = run_case(&dir, case);

    assert_eq!(exit_code(&output), Some(0), "stderr: {}", stderr(&output));
}

#[test]
fn structured_matchers_assert_query_counts_rows_and_partial_columns() {
    let dir = TempDir::new("db-structured-matchers");
    fixture(&dir);
    let case = r#"
name: Structured SQL row assertions
steps:
  - db.query:
      url: sqlite:app.db
      sql: SELECT id, name, score, flag, note FROM items ORDER BY id
    expect:
      - path: $.row_count
        gte: 3
      - path: $.row_count
        gt: 2
      - path: $.row_count
        lte: 3
      - path: $.row_count
        lt: 10
      - path: $.rows
        length: 3
      - path: $.rows[0]
        matches:
          name: alice
          score: 1.5
      - path: $.rows
        any_matches:
          name: bob
          note: hello
      - path: $.rows
        all_match:
          flag: 1
"#;
    // `all_match` fails on row 1 (bob has flag: 0) with pinpoint diagnostics.
    let failing = run_case(&dir, case);
    assert_eq!(exit_code(&failing), Some(1), "stderr: {}", stderr(&failing));
    assert!(
        stdout(&failing).contains("item 1:") && stdout(&failing).contains("flag"),
        "expected item 1 flag diagnostic, got stdout: {}",
        stdout(&failing)
    );

    let passing_case = r#"
name: Structured SQL row assertions pass
steps:
  - db.query:
      url: sqlite:app.db
      sql: SELECT id, name, score, flag, note FROM items WHERE flag = 1 ORDER BY id
    expect:
      - path: $.row_count
        gte: 2
      - path: $.rows
        length: 2
      - path: $.rows[0]
        matches:
          name: alice
      - path: $.rows
        any_matches:
          name: carol
      - path: $.rows
        all_match:
          flag: 1
"#;
    let passing = run_case(&dir, passing_case);
    assert_eq!(exit_code(&passing), Some(0), "stderr: {}", stderr(&passing));
}

#[test]
fn parameters_are_bound_in_order() {
    let dir = TempDir::new("db-params");
    fixture(&dir);
    let case = r#"
name: Binds parameters
steps:
  - db.query:
      url: sqlite:app.db
      sql: SELECT name, score, flag, note FROM items WHERE id = ?1
      params: [2]
    expect:
      - path: $.rows
        equals:
          - { name: bob, score: 2.25, flag: 0, note: hello }
"#;

    let output = run_case(&dir, case);

    assert_eq!(exit_code(&output), Some(0), "stderr: {}", stderr(&output));

    let case = r#"
name: Binds an anonymous parameter
steps:
  - db.query:
      url: sqlite:app.db
      sql: SELECT name FROM items WHERE name = ? OR id = ?
      params: [carol, 99]
    expect:
      - path: $.rows
        equals:
          - { name: carol }
"#;
    let output = run_case(&dir, case);

    assert_eq!(exit_code(&output), Some(0), "stderr: {}", stderr(&output));
}

#[test]
fn a_result_longer_than_max_rows_is_truncated() {
    let dir = TempDir::new("db-max-rows");
    fixture(&dir);
    let case = r#"
name: Truncates
steps:
  - db.query:
      url: sqlite:app.db
      sql: SELECT id FROM items ORDER BY id
      max_rows: 2
    expect:
      - path: $.row_count
        equals: 2
      - path: $.truncated
        equals: true
      - path: $.rows
        equals:
          - { id: 1 }
          - { id: 2 }
"#;

    let output = run_case(&dir, case);

    assert_eq!(exit_code(&output), Some(0), "stderr: {}", stderr(&output));
}

#[test]
fn a_missing_sqlite_file_is_an_environment_error_and_is_not_created() {
    let dir = TempDir::new("db-missing");
    let missing = dir.path().join("missing.db");

    let case = r#"
name: Reads a database that is not there
steps:
  - db.query:
      url: sqlite:missing.db
      sql: SELECT 1
"#;
    let output = run_case(&dir, case);

    assert_eq!(exit_code(&output), Some(4), "stderr: {}", stderr(&output));
    assert!(
        messages(&output).contains("missing.db"),
        "the message must name the file: {}",
        messages(&output)
    );
    assert!(
        !missing.exists(),
        "a missing database must not be created: {}",
        missing.display()
    );
}

#[test]
fn every_write_statement_is_refused_and_the_data_is_unchanged() {
    let dir = TempDir::new("db-writes");
    let database = fixture(&dir);
    let before = sqlite_rows(&database);
    assert_eq!(before.len(), 3);

    for sql in WRITE_STATEMENTS {
        let case = format!(
            "name: Writes\nsteps:\n  - db.query:\n      url: sqlite:app.db\n      sql: {sql:?}\n"
        );
        let output = run_case(&dir, &case);

        assert_eq!(
            exit_code(&output),
            Some(4),
            "`{sql}` must be refused, stderr: {}\nstdout: {}",
            stderr(&output),
            stdout(&output)
        );
        assert!(
            messages(&output).contains("read-only") || messages(&output).contains("read only"),
            "the message must say the step is read-only for `{sql}`: {}",
            messages(&output)
        );
        assert_eq!(
            sqlite_rows(&database),
            before,
            "`{sql}` changed the database"
        );
    }
}

/// Runs one statement that would create a file, and proves it created none.
///
/// `VACUUM INTO` and `ATTACH` are the two statements that reach the file system
/// outside the database file itself. A write refused after it starts can leave a
/// zero-byte target behind, so the step must refuse both before the statement
/// runs, and the database must be left alone as well.
fn assert_file_writing_statement_leaves_nothing(
    dir: &TempDir,
    database: &Path,
    sql: &str,
    target: &Path,
) {
    let before = sqlite_rows(database);
    let case = format!(
        "name: Writes a file\nsteps:\n  - db.query:\n      url: sqlite:app.db\n      sql: {sql:?}\n"
    );
    let output = run_case(dir, &case);

    assert_eq!(
        exit_code(&output),
        Some(4),
        "`{sql}` must be refused, stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    assert!(
        messages(&output).contains("read-only"),
        "the message must say the step is read-only for `{sql}`: {}",
        messages(&output)
    );
    assert!(
        !target.exists(),
        "`{sql}` left a file at {}",
        target.display()
    );
    assert_eq!(
        sqlite_rows(database),
        before,
        "`{sql}` changed the database"
    );
}

#[test]
fn a_vacuum_into_is_refused_and_leaves_no_file() {
    let dir = TempDir::new("db-vacuum-into");
    let database = fixture(&dir);
    let target = dir.path().join("copy.db");
    let sql = format!("VACUUM INTO '{}'", target.display());

    assert_file_writing_statement_leaves_nothing(&dir, &database, &sql, &target);
}

#[test]
fn an_attach_is_refused_and_leaves_no_file() {
    let dir = TempDir::new("db-attach");
    let database = fixture(&dir);
    let target = dir.path().join("attached.db");
    let sql = format!("ATTACH DATABASE '{}' AS x", target.display());

    assert_file_writing_statement_leaves_nothing(&dir, &database, &sql, &target);
}

#[test]
fn a_read_only_pragma_still_runs() {
    let dir = TempDir::new("db-pragma");
    fixture(&dir);
    let case = r#"
name: Reads the table schema
steps:
  - db.query:
      url: sqlite:app.db
      sql: PRAGMA table_info(items)
    expect:
      - path: $.row_count
        equals: 6
      - path: $.rows[0].name
        equals: id
      - path: $.rows[0].type
        equals: INTEGER
"#;

    let output = run_case(&dir, case);

    assert_eq!(exit_code(&output), Some(0), "stderr: {}", stderr(&output));
}

#[test]
fn a_statement_list_is_refused_before_anything_runs() {
    let dir = TempDir::new("db-multi");
    let database = fixture(&dir);

    let case = r#"
name: Two statements
steps:
  - db.query:
      url: sqlite:app.db
      sql: "SELECT id FROM items; DELETE FROM items"
"#;
    let output = run_case(&dir, case);

    assert_eq!(exit_code(&output), Some(4), "stderr: {}", stderr(&output));
    assert_eq!(
        sqlite_rows(&database).len(),
        3,
        "the rows must be unchanged"
    );
}

#[test]
fn a_trailing_semicolon_and_comment_are_one_statement() {
    let dir = TempDir::new("db-trailing");
    fixture(&dir);
    let case = r#"
name: One statement with a trailing comment
steps:
  - db.query:
      url: sqlite:app.db
      sql: "SELECT id FROM items ORDER BY id; -- the end"
    expect:
      - path: $.row_count
        equals: 3
"#;

    let output = run_case(&dir, case);

    assert_eq!(exit_code(&output), Some(0), "stderr: {}", stderr(&output));
}

#[test]
fn a_url_with_an_unknown_scheme_is_invalid_arguments() {
    let dir = TempDir::new("db-scheme");
    let case = r#"
name: Unknown scheme
steps:
  - db.query:
      url: oracle://localhost/app
      sql: SELECT 1
"#;
    let output = run_case(&dir, case);

    assert_eq!(exit_code(&output), Some(3), "stderr: {}", stderr(&output));
    assert!(
        messages(&output).contains("sqlite:") && messages(&output).contains("postgres://"),
        "the message must name the accepted schemes: {}",
        messages(&output)
    );
}

#[cfg(not(feature = "mysql"))]
#[test]
fn mysql_scheme_without_feature_explains_how_to_enable_it() {
    let dir = TempDir::new("db-mysql-disabled");
    let case = r#"
name: MySQL without feature
steps:
  - db.query:
      url: ${env:DA_TEST_MYSQL_DISABLED_URL}
      sql: SELECT 1
"#;
    let path = dir.write("case.yaml", case);
    let output = run_da_with_env(
        dir.path(),
        &["--output", "json", "run", path_str(&path), "--no-bundle"],
        &[(
            "DA_TEST_MYSQL_DISABLED_URL",
            "mysql://da:do-not-leak@localhost/app",
        )],
    );

    assert_eq!(exit_code(&output), Some(3), "stderr: {}", stderr(&output));
    let said = messages(&output);
    assert!(said.contains("--features mysql"), "got: {said}");
    assert!(
        !said.contains("do-not-leak"),
        "error leaked password: {said}"
    );
}

#[cfg(feature = "mysql")]
#[test]
fn an_unreachable_mysql_server_is_an_environment_error() {
    let dir = TempDir::new("db-mysql-refused");
    let port = support::closed_port();
    let case = format!(
        r#"
name: The MySQL database is not there
steps:
  - db.query:
      url: "mysql://da:secret-mysql-pass@127.0.0.1:{port}/app"
      sql: SELECT 1
      timeout_ms: 5000
"#
    );
    let output = run_case(&dir, &case);

    assert_eq!(exit_code(&output), Some(4), "stderr: {}", stderr(&output));
    let parsed: Value =
        serde_json::from_slice(&output.stdout).expect("stdout must contain the JSON report");
    let err_msg = parsed["cases"][0]["steps"][0]["error"]["message"]
        .as_str()
        .expect("step error message must be present");
    assert!(
        err_msg.contains("connect") || err_msg.contains("connection"),
        "the message must say the connection failed: {err_msg}"
    );
    assert!(
        !err_msg.contains("secret-mysql-pass"),
        "error message leaked password: {err_msg}"
    );
}

#[test]
fn a_parameter_that_is_not_a_scalar_is_invalid_arguments() {
    let dir = TempDir::new("db-param-type");
    fixture(&dir);
    let case = r#"
name: A list parameter
steps:
  - db.query:
      url: sqlite:app.db
      sql: SELECT id FROM items WHERE id = ?
      params: [[1, 2]]
"#;
    let output = run_case(&dir, case);

    assert_eq!(exit_code(&output), Some(3), "stderr: {}", stderr(&output));
}

#[test]
fn an_unreachable_postgres_server_is_an_environment_error() {
    let dir = TempDir::new("db-pg-refused");
    let port = support::closed_port();
    let case = format!(
        r#"
name: The database is not there
steps:
  - db.query:
      url: "postgres://da:secret@127.0.0.1:{port}/app?sslmode=disable"
      sql: SELECT 1
      timeout_ms: 5000
"#
    );
    let output = run_case(&dir, &case);

    assert_eq!(exit_code(&output), Some(4), "stderr: {}", stderr(&output));
    assert!(
        messages(&output).contains("connect") || messages(&output).contains("connection"),
        "the message must say the connection failed: {}",
        messages(&output)
    );
}

#[test]
fn a_connection_string_from_the_environment_is_redacted_everywhere() {
    const SECRET: &str = "s3cr3t-DA-DB-4242";
    const NAME: &str = "DA_TEST_DB_SECRET_DIR";

    let dir = TempDir::new("db-secret");
    let secret_dir = dir.path().join(SECRET);
    std::fs::create_dir_all(&secret_dir).expect("the secret directory must be created");
    sqlite_fixture(&secret_dir.join("app.db"));

    // The second step fails on purpose —it names a database file that is not
    // there —so the path reaches a message, a failure bundle is written and
    // every channel can be searched. The URL is single-quoted: a Windows path
    // holds backslashes, which YAML would read as escapes inside double quotes.
    let case = r#"
name: Reads a database named by an environment variable
steps:
  - db.query:
      url: 'sqlite:${env:DA_TEST_DB_SECRET_DIR}/app.db'
      sql: SELECT name FROM items WHERE id = 1
  - db.query:
      url: 'sqlite:${env:DA_TEST_DB_SECRET_DIR}/missing.db'
      sql: SELECT 1
"#;
    let path = dir.write("case.yaml", case);
    let bundle = dir.path().join("bundles");

    let output = run_da_with_env(
        dir.path(),
        &[
            "--output",
            "json",
            "run",
            path_str(&path),
            "--bundle-dir",
            path_str(&bundle),
        ],
        &[(NAME, path_str(&secret_dir))],
    );
    assert_eq!(exit_code(&output), Some(4), "stderr: {}", stderr(&output));

    for (channel, content) in [("stdout", stdout(&output)), ("stderr", stderr(&output))] {
        assert!(
            !content.contains(SECRET),
            "{channel} leaked the secret: {content}"
        );
    }
    assert!(
        stdout(&output).contains("***"),
        "the report must show the redaction marker: {}",
        stdout(&output)
    );

    let mut files = 0;
    for entry in walk(&bundle) {
        files += 1;
        let text = std::fs::read_to_string(&entry).unwrap_or_default();
        assert!(
            !text.contains(SECRET),
            "{} leaked the secret: {text}",
            entry.display()
        );
    }
    assert!(files > 0, "the failing run must write a failure bundle");
}

/// Every file below `dir`, recursively.
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return files;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(walk(&path));
        } else {
            files.push(path);
        }
    }
    files
}

// ---------------------------------------------------------------------------
// PostgreSQL. The server comes from `DA_TEST_POSTGRES_URL`; without it these
// tests skip and print why.
// ---------------------------------------------------------------------------

/// The PostgreSQL URL the tests run against, if one was configured.
fn postgres_url() -> Option<String> {
    match std::env::var("DA_TEST_POSTGRES_URL") {
        Ok(url) if !url.trim().is_empty() => Some(url),
        _ => None,
    }
}

/// Prints the reason a PostgreSQL test is skipped, or returns the URL.
fn postgres_or_skip(test: &str) -> Option<String> {
    match postgres_url() {
        Some(url) => Some(url),
        None => {
            // The lint that forbids `eprintln!` covers this crate too, and
            // `cargo test -- --nocapture` is where the reason appears.
            let _ = writeln!(
                io::stderr(),
                "skipping `{test}`: DA_TEST_POSTGRES_URL is not set, so there is no PostgreSQL server to query"
            );
            None
        }
    }
}

/// The table the PostgreSQL tests read. It is created once per test process.
fn postgres_table(url: &str) -> &'static str {
    static TABLE: OnceLock<String> = OnceLock::new();
    TABLE.get_or_init(|| {
        let table = format!("da_db_query_{}", std::process::id());
        let mut client = postgres::Client::connect(url, postgres::NoTls)
            .expect("the PostgreSQL test server must accept the connection");
        client
            .batch_execute(&format!(
                "DROP TABLE IF EXISTS {table};
                 CREATE TABLE {table} (
                     id INTEGER PRIMARY KEY,
                     name TEXT,
                     score DOUBLE PRECISION,
                     flag BOOLEAN,
                     note TEXT
                 );
                 INSERT INTO {table} VALUES (1, 'alice', 1.5, true, NULL);
                 INSERT INTO {table} VALUES (2, 'bob', 2.25, false, 'hello');
                 INSERT INTO {table} VALUES (3, 'carol', 3.0, true, 'bye');"
            ))
            .expect("the PostgreSQL fixture must be written");
        table
    })
}

/// The fixture rows, read straight from the server.
fn postgres_rows(url: &str, table: &str) -> Vec<(i32, String)> {
    let mut client =
        postgres::Client::connect(url, postgres::NoTls).expect("the test server must accept us");
    client
        .query(&format!("SELECT id, name FROM {table} ORDER BY id"), &[])
        .expect("the fixture must be readable")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect()
}

#[test]
fn postgres_every_integer_and_float_width_keeps_its_value() {
    let Some(url) = postgres_or_skip("postgres_every_integer_and_float_width_keeps_its_value")
    else {
        return;
    };
    let dir = TempDir::new("db-pg-widths");
    // Every width the server can return, in one row. `postgres` decodes `i64`
    // from `INT8` only and `f64` from `FLOAT8` only, so each width needs its own
    // Rust type; a single wrong choice aborts the whole step.
    let case = format!(
        r#"
name: Reads every numeric width
steps:
  - db.query:
      url: '{url}'
      sql: >-
        SELECT 1::smallint AS small, 2::integer AS medium, 3::bigint AS large,
               4::oid AS oid, 1.5::real AS single, 2.25::double precision AS double
    expect:
      - path: $.columns
        equals: [small, medium, large, oid, single, double]
      - path: $.rows[0].small
        equals: 1
      - path: $.rows[0].medium
        equals: 2
      - path: $.rows[0].large
        equals: 3
      - path: $.rows[0].oid
        equals: 4
      - path: $.rows[0].single
        equals: 1.5
      - path: $.rows[0].double
        equals: 2.25
"#
    );

    let output = run_case(&dir, &case);

    assert_eq!(
        exit_code(&output),
        Some(0),
        "every width must decode; stdout: {}",
        stdout(&output)
    );
}

#[test]
fn postgres_an_integer_parameter_fits_every_integer_width() {
    let Some(url) = postgres_or_skip("postgres_an_integer_parameter_fits_every_integer_width")
    else {
        return;
    };
    let table = postgres_table(&url);
    let dir = TempDir::new("db-pg-int-params");
    // `id` is `integer`, the width a table's key usually has, and `$1` takes its
    // type from the placeholder, not from whatever Rust type the step happens to
    // send.
    let case = format!(
        r#"
name: Binds an integer parameter to an integer placeholder
steps:
  - db.query:
      url: '{url}'
      sql: SELECT name FROM {table} WHERE id = $1
      params: [2]
    expect:
      - path: $.rows
        equals:
          - {{ name: bob }}
  - db.query:
      url: '{url}'
      sql: SELECT $1::smallint AS small, $2::bigint AS large, $3::real AS single
      params: [7, 8, 9]
    expect:
      - path: $.rows[0]
        equals: {{ small: 7, large: 8, single: 9.0 }}
"#
    );

    let output = run_case(&dir, &case);

    assert_eq!(exit_code(&output), Some(0), "stdout: {}", stdout(&output));
}

#[test]
fn postgres_an_integer_parameter_that_does_not_fit_is_an_argument_error() {
    let Some(url) =
        postgres_or_skip("postgres_an_integer_parameter_that_does_not_fit_is_an_argument_error")
    else {
        return;
    };
    let dir = TempDir::new("db-pg-int-range");
    let case = format!(
        r#"
name: An integer parameter outside smallint
steps:
  - db.query:
      url: '{url}'
      sql: SELECT $1::smallint AS small
      params: [70000]
"#
    );

    let output = run_case(&dir, &case);

    // An argument the placeholder cannot hold is the case's mistake, not the
    // environment's, and the message has to name the parameter.
    assert_eq!(exit_code(&output), Some(3), "stdout: {}", stdout(&output));
    let said = messages(&output);
    assert!(said.contains("params[0]"), "got: {said}");
    assert!(said.contains("smallint"), "got: {said}");
}

#[test]
fn postgres_a_trailing_comment_does_not_break_the_text_wrapper() {
    let Some(url) = postgres_or_skip("postgres_a_trailing_comment_does_not_break_the_text_wrapper")
    else {
        return;
    };
    let dir = TempDir::new("db-pg-comment");
    // `numeric` is not decoded natively, so the step wraps the statement in a
    // subquery that casts it to text. The closing parenthesis must not end up
    // inside the comment.
    let case = format!(
        r#"
name: Reads numeric with a trailing comment
steps:
  - db.query:
      url: '{url}'
      sql: 'SELECT 1.25::numeric AS total -- trailing note'
    expect:
      - path: $.rows[0].total
        equals: "1.25"
  - db.query:
      url: '{url}'
      sql: 'SELECT 2.5::numeric AS total; -- trailing note'
    expect:
      - path: $.rows[0].total
        equals: "2.5"
"#
    );

    let output = run_case(&dir, &case);

    assert_eq!(exit_code(&output), Some(0), "stdout: {}", stdout(&output));
}

#[test]
fn postgres_a_server_error_keeps_the_server_message() {
    let Some(url) = postgres_or_skip("postgres_a_server_error_keeps_the_server_message") else {
        return;
    };
    let dir = TempDir::new("db-pg-error");
    let case = format!(
        r#"
name: Reads a table that is not there
steps:
  - db.query:
      url: '{url}'
      sql: SELECT * FROM da_no_such_table_for_a_test
"#
    );

    let output = run_case(&dir, &case);

    assert_eq!(exit_code(&output), Some(4), "stdout: {}", stdout(&output));
    let said = messages(&output);
    // `postgres::Error` prints the literal string `db error` and keeps the
    // server's text in `source()`, so a bare `{error}` loses every detail.
    // The severity and the message are localized by the server, so the test
    // checks the SQLSTATE and the table name, which are not.
    assert!(said.contains("42P01"), "the SQLSTATE must be shown: {said}");
    assert!(
        said.contains("da_no_such_table_for_a_test"),
        "the server's own message must be shown: {said}"
    );
    assert!(
        !said.contains("refused this one: db error"),
        "the message must not be the bare `db error`: {said}"
    );
}

#[test]
fn postgres_one_query_returns_columns_rows_and_types() {
    let Some(url) = postgres_or_skip("postgres_one_query_returns_columns_rows_and_types") else {
        return;
    };
    let table = postgres_table(&url);
    let dir = TempDir::new("db-pg-types");
    let case = format!(
        r#"
name: Reads the PostgreSQL rows
steps:
  - db.query:
      url: '{url}'
      sql: SELECT id, name, score, flag, note FROM {table} ORDER BY id
    expect:
      - path: $.columns
        equals: [id, name, score, flag, note]
      - path: $.row_count
        equals: 3
      - path: $.truncated
        equals: false
      - path: $.rows[0].id
        equals: 1
      - path: $.rows[0].name
        equals: alice
      - path: $.rows[0].score
        equals: 1.5
      - path: $.rows[0].flag
        equals: true
      - path: $.rows[0].note
        equals: null
"#
    );

    let output = run_case(&dir, &case);

    assert_eq!(exit_code(&output), Some(0), "stderr: {}", stderr(&output));
}

#[test]
fn postgres_parameters_are_bound_in_order() {
    let Some(url) = postgres_or_skip("postgres_parameters_are_bound_in_order") else {
        return;
    };
    let table = postgres_table(&url);
    let dir = TempDir::new("db-pg-params");
    let case = format!(
        r#"
name: Binds PostgreSQL parameters
steps:
  - db.query:
      url: '{url}'
      sql: SELECT name FROM {table} WHERE id = $1
      params: [2]
    expect:
      - path: $.rows
        equals:
          - {{ name: bob }}
"#
    );

    let output = run_case(&dir, &case);

    assert_eq!(exit_code(&output), Some(0), "stderr: {}", stderr(&output));
}

#[test]
fn postgres_max_rows_truncates() {
    let Some(url) = postgres_or_skip("postgres_max_rows_truncates") else {
        return;
    };
    let table = postgres_table(&url);
    let dir = TempDir::new("db-pg-max-rows");
    let case = format!(
        r#"
name: Truncates PostgreSQL rows
steps:
  - db.query:
      url: '{url}'
      sql: SELECT id FROM {table} ORDER BY id
      max_rows: 2
    expect:
      - path: $.row_count
        equals: 2
      - path: $.truncated
        equals: true
"#
    );

    let output = run_case(&dir, &case);

    assert_eq!(exit_code(&output), Some(0), "stderr: {}", stderr(&output));
}

#[test]
fn postgres_refuses_every_write_and_leaves_the_data_unchanged() {
    let Some(url) = postgres_or_skip("postgres_refuses_every_write_and_leaves_the_data_unchanged")
    else {
        return;
    };
    let table = postgres_table(&url);
    let before = postgres_rows(&url, table);
    assert_eq!(before.len(), 3);
    let dir = TempDir::new("db-pg-writes");

    for sql in WRITE_STATEMENTS {
        let sql = sql.replace("items", table);
        let case = format!(
            "name: Writes\nsteps:\n  - db.query:\n      url: '{url}'\n      sql: {sql:?}\n"
        );
        let output = run_case(&dir, &case);

        assert_eq!(
            exit_code(&output),
            Some(4),
            "`{sql}` must be refused, stderr: {}",
            stderr(&output)
        );
        // Exit 4 alone is not proof: a decode or bind error exits 4 as well, so
        // the gate would pass on a client that never reached the server.
        let said = messages(&output);
        assert!(
            said.contains("read-only"),
            "the message must say the step is read-only for `{sql}`: {said}"
        );
        assert_eq!(
            postgres_rows(&url, table),
            before,
            "`{sql}` changed the database"
        );
    }
}

// ---------------------------------------------------------------------------
// MySQL / MariaDB (behind `--features mysql`). The server comes from
// `DA_TEST_MYSQL_URL`; without it these tests skip and print why.
// ---------------------------------------------------------------------------

#[cfg(feature = "mysql")]
mod mysql_integration {
    use super::*;
    use mysql_async::prelude::Queryable;
    use mysql_async::{Conn, Opts, OptsBuilder};

    fn mysql_url() -> Option<String> {
        match std::env::var("DA_TEST_MYSQL_URL") {
            Ok(url) if !url.trim().is_empty() => Some(url),
            _ => None,
        }
    }

    fn mysql_or_skip(test: &str) -> Option<String> {
        match mysql_url() {
            Some(url) => Some(url),
            None => {
                let _ = writeln!(
                    io::stderr(),
                    "skipping `{test}`: DA_TEST_MYSQL_URL is not set, so there is no MySQL server to query"
                );
                None
            }
        }
    }

    fn mysql_opts(url: &str) -> Opts {
        let opts = Opts::from_url(url).expect("DA_TEST_MYSQL_URL must be a valid mysql:// URL");
        Opts::from(OptsBuilder::from_opts(opts).prefer_socket(false))
    }

    fn mysql_block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test tokio runtime must start")
            .block_on(future)
    }

    fn mysql_table(url: &str) -> &'static str {
        static TABLE: OnceLock<String> = OnceLock::new();
        TABLE.get_or_init(|| {
            let table = format!("da_db_query_{}", std::process::id());
            let opts = mysql_opts(url);
            mysql_block_on(async {
                let mut conn = Conn::new(opts)
                    .await
                    .expect("the MySQL test server must accept the connection");
                conn.query_drop(format!("DROP TABLE IF EXISTS {table}"))
                    .await
                    .expect("old fixture table must drop");
                conn.query_drop(format!(
                    "CREATE TABLE {table} (
                        id INT PRIMARY KEY,
                        name VARCHAR(64),
                        score DOUBLE,
                        price DECIMAL(10, 2),
                        flag TINYINT(1),
                        note TEXT,
                        payload JSON,
                        data VARBINARY(16),
                        created DATE
                    )"
                ))
                .await
                .expect("fixture table must be created");
                conn.query_drop(format!(
                    "INSERT INTO {table} VALUES
                        (1, 'alice', 1.5, 19.90, 1, NULL, '{{\"tier\":\"pro\"}}', X'00FF', '2026-12-06'),
                        (2, 'bob', 2.25, 0.50, 0, 'hello', '{{\"tier\":\"free\"}}', NULL, '2026-12-05'),
                        (3, 'carol', 3.0, 42.00, 1, 'bye', '{{\"tier\":\"pro\"}}', X'10', '2026-12-04')"
                ))
                .await
                .expect("fixture rows must be inserted");
                let _ = conn.disconnect().await;
            });
            table
        })
    }

    fn mysql_rows(url: &str, table: &str) -> Vec<(i64, String)> {
        let opts = mysql_opts(url);
        mysql_block_on(async {
            let mut conn = Conn::new(opts)
                .await
                .expect("the MySQL test server must accept us");
            let rows: Vec<(i64, String)> = conn
                .query(format!("SELECT id, name FROM {table} ORDER BY id"))
                .await
                .expect("the fixture must be readable");
            let _ = conn.disconnect().await;
            rows
        })
    }

    #[test]
    fn mysql_one_query_returns_columns_rows_and_types() {
        let Some(url) = mysql_or_skip("mysql_one_query_returns_columns_rows_and_types") else {
            return;
        };
        let table = mysql_table(&url);
        let dir = TempDir::new("db-mysql-types");
        let case = format!(
            r#"
name: Reads the MySQL rows
steps:
  - db.query:
      url: '{url}'
      sql: SELECT id, name, score, price, flag, note, payload, data, created FROM {table} ORDER BY id
    expect:
      - path: $.columns
        equals: [id, name, score, price, flag, note, payload, data, created]
      - path: $.row_count
        equals: 3
      - path: $.truncated
        equals: false
      - path: $.rows
        length: 3
      - path: $.rows[0]
        matches:
          id: 1
          name: alice
          score: 1.5
          price: "19.90"
          flag: 1
          note: null
          payload:
            tier: pro
          data: "00ff"
          created: "2026-12-06"
      - path: $.rows[1].data
        equals: null
      - path: $.rows
        any_matches:
          name: bob
          note: hello
"#
        );

        let output = run_case(&dir, &case);

        assert_eq!(
            exit_code(&output),
            Some(0),
            "stdout: {}\nstderr: {}",
            stdout(&output),
            stderr(&output)
        );
    }

    #[test]
    fn mysql_parameters_are_bound_in_order() {
        let Some(url) = mysql_or_skip("mysql_parameters_are_bound_in_order") else {
            return;
        };
        let table = mysql_table(&url);
        let dir = TempDir::new("db-mysql-params");
        let case = format!(
            r#"
name: Binds MySQL parameters
steps:
  - db.query:
      url: '{url}'
      sql: SELECT name, score FROM {table} WHERE id = ? AND flag = ?
      params: [2, false]
    expect:
      - path: $.rows
        equals:
          - {{ name: bob, score: 2.25 }}
"#
        );

        let output = run_case(&dir, &case);

        assert_eq!(
            exit_code(&output),
            Some(0),
            "stdout: {}\nstderr: {}",
            stdout(&output),
            stderr(&output)
        );
    }

    #[test]
    fn mysql_max_rows_truncates() {
        let Some(url) = mysql_or_skip("mysql_max_rows_truncates") else {
            return;
        };
        let table = mysql_table(&url);
        let dir = TempDir::new("db-mysql-max-rows");
        let case = format!(
            r#"
name: Truncates MySQL rows
steps:
  - db.query:
      url: '{url}'
      sql: SELECT id FROM {table} ORDER BY id
      max_rows: 2
    expect:
      - path: $.row_count
        equals: 2
      - path: $.truncated
        equals: true
      - path: $.rows
        equals:
          - {{ id: 1 }}
          - {{ id: 2 }}
"#
        );

        let output = run_case(&dir, &case);

        assert_eq!(
            exit_code(&output),
            Some(0),
            "stdout: {}\nstderr: {}",
            stdout(&output),
            stderr(&output)
        );
    }

    #[test]
    fn mysql_a_server_error_keeps_the_server_message() {
        let Some(url) = mysql_or_skip("mysql_a_server_error_keeps_the_server_message") else {
            return;
        };
        let dir = TempDir::new("db-mysql-error");
        let case = format!(
            r#"
name: Reads a missing MySQL table
steps:
  - db.query:
      url: '{url}'
      sql: SELECT * FROM da_no_such_mysql_table_for_a_test
"#
        );

        let output = run_case(&dir, &case);

        assert_eq!(exit_code(&output), Some(4), "stdout: {}", stdout(&output));
        let said = messages(&output);
        assert!(said.contains("42S02"), "the SQLSTATE must be shown: {said}");
        assert!(
            said.contains("da_no_such_mysql_table_for_a_test"),
            "the server's own message must be shown: {said}"
        );
    }

    #[test]
    fn mysql_refuses_every_write_and_leaves_the_data_unchanged() {
        let Some(url) = mysql_or_skip("mysql_refuses_every_write_and_leaves_the_data_unchanged")
        else {
            return;
        };
        let table = mysql_table(&url);
        let before = mysql_rows(&url, table);
        assert_eq!(before.len(), 3);
        let dir = TempDir::new("db-mysql-writes");

        for sql in WRITE_STATEMENTS {
            let sql = sql.replace("items", table);
            let case = format!(
                "name: Writes\nsteps:\n  - db.query:\n      url: '{url}'\n      sql: {sql:?}\n"
            );
            let output = run_case(&dir, &case);

            assert_eq!(
                exit_code(&output),
                Some(4),
                "`{sql}` must be refused, stdout: {}\nstderr: {}",
                stdout(&output),
                stderr(&output)
            );
            let said = messages(&output);
            assert!(
                said.contains("read-only"),
                "the message must say the step is read-only for `{sql}`: {said}"
            );
            assert_eq!(
                mysql_rows(&url, table),
                before,
                "`{sql}` changed the database"
            );
        }
    }
}
