//! The MySQL / MariaDB backend of `db.query` (behind the opt-in `mysql` feature).
//!
//! Two independent server-side layers keep a query from writing, without relying
//! on SQL string inspection: the session is switched to `READ ONLY`, and the
//! statement executes inside an explicit `START TRANSACTION READ ONLY` that is
//! always rolled back. Using the binary prepared statement protocol
//! (`COM_STMT_PREPARE`) also rejects multi-statement SQL on the server before
//! execution begins.

use std::time::Duration;

use mysql_async::Value as MyValue;
use mysql_async::consts::ColumnType;
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Error, IoError, Opts, OptsBuilder, Params, ServerError, SslOpts, TxOpts};
use serde_json::{Map, Value, json};

use super::{Param, hex, refused_statement, result};
use crate::core::registry::StepError;

/// MySQL `binary` collation ID (`charset = binary`), used on `BLOB`, `BINARY`,
/// `VARBINARY` and `BIT` columns to distinguish raw bytes from character text.
const BINARY_COLLATION: u16 = 63;

/// MySQL `ER_UNKNOWN_SYSTEM_VARIABLE` error code, returned by MariaDB for
/// `max_execution_time`.
const ER_UNKNOWN_SYSTEM_VARIABLE: u16 = 1193;

/// MySQL `ER_QUERY_INTERRUPTED` / `ER_MAX_EXECUTION_TIME_EXCEEDED` error codes.
const ER_QUERY_INTERRUPTED: u16 = 1317;
const ER_MAX_EXECUTION_TIME_EXCEEDED: u16 = 3024;

/// Runs `sql` against the MySQL or MariaDB server `url` names.
pub(super) fn query(
    url: &str,
    sql: &str,
    params: &[Param],
    max_rows: u64,
    timeout: Duration,
) -> Result<Value, StepError> {
    let opts = parse_opts(url)?;
    // Install the workspace `ring` rustls crypto provider before TLS handshakes.
    // Calling this repeatedly is harmless: subsequent calls return `Err` and
    // keep the already-installed provider.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            StepError::Environment(format!(
                "could not start the runtime for the MySQL query: {error}"
            ))
        })?;

    runtime.block_on(async {
        match tokio::time::timeout(timeout, run_query(opts, sql, params, max_rows, timeout)).await {
            Ok(outcome) => outcome,
            Err(_) => Err(StepError::Timeout(format!(
                "the MySQL query did not finish within {} ms; increase `timeout_ms`",
                timeout.as_millis()
            ))),
        }
    })
}

async fn run_query(
    opts: Opts,
    sql: &str,
    params: &[Param],
    max_rows: u64,
    timeout: Duration,
) -> Result<Value, StepError> {
    let mut conn = Conn::new(opts)
        .await
        .map_err(|error| connect_error(&error))?;

    // First server-side layer: every transaction in this session is read-only.
    conn.query_drop("SET SESSION TRANSACTION READ ONLY")
        .await
        .map_err(|error| plan_error(&error))?;

    // Best-effort server-side execution cap (supported on MySQL 5.7.8+ / 8.x;
    // MariaDB uses a different variable name and returns ER_UNKNOWN_SYSTEM_VARIABLE).
    let max_ms = timeout.as_millis().min(u128::from(u32::MAX));
    if let Err(error) = conn
        .query_drop(format!("SET SESSION max_execution_time = {max_ms}"))
        .await
        && !is_unknown_system_var(&error)
    {
        return Err(plan_error(&error));
    }

    // Second server-side layer: explicit `READ ONLY` transaction, always rolled back.
    let mut tx_opts = TxOpts::default();
    tx_opts.with_readonly(Some(true));
    let mut tx = conn
        .start_transaction(tx_opts)
        .await
        .map_err(|error| plan_error(&error))?;

    // Binary prepare enforces one statement on the server before anything runs.
    let stmt = tx
        .prep(sql)
        .await
        .map_err(|error| refused_statement(&detail(&error)))?;

    let bound: Vec<MyValue> = params.iter().map(bind).collect();
    let mut rows = tx
        .exec_iter(&stmt, Params::Positional(bound))
        .await
        .map_err(|error| execute_error(&error))?;

    let stmt_columns = stmt.columns();
    let meta_source = if !rows.columns_ref().is_empty() {
        rows.columns_ref()
    } else {
        &stmt_columns
    };
    let col_meta: Vec<(String, ColumnType, u16)> = meta_source
        .iter()
        .map(|column| {
            (
                column.name_str().into_owned(),
                column.column_type(),
                column.character_set(),
            )
        })
        .collect();
    let columns: Vec<String> = col_meta.iter().map(|(name, _, _)| name.clone()).collect();

    let mut decoded = Vec::new();
    let mut truncated = false;
    while let Some(row) = rows.next().await.map_err(|error| execute_error(&error))? {
        if decoded.len() as u64 == max_rows {
            // Stop at `max_rows + 1` so large tables are never loaded whole.
            truncated = true;
            break;
        }
        let mut object = Map::with_capacity(col_meta.len());
        for (index, (name, col_type, charset)) in col_meta.iter().enumerate() {
            object.insert(name.clone(), cell(row.as_ref(index), *col_type, *charset));
        }
        decoded.push(object);
    }

    if truncated {
        // Closing the connection directly aborts server streaming without
        // draining potentially millions of remaining rows, and the server rolls
        // back the uncommitted read-only transaction automatically.
        drop(rows);
        drop(tx);
        drop(conn);
    } else {
        drop(rows);
        let _ = tx.rollback().await;
        let _ = conn.disconnect().await;
    }

    Ok(result(columns, decoded, truncated))
}

/// Parses `mysql://` or `mysqls://` into connection options without ever
/// copying the URL (which may carry a password) into an error message.
fn parse_opts(url: &str) -> Result<Opts, StepError> {
    let (normalized, force_tls) = if let Some(rest) = url.strip_prefix("mysqls://") {
        (format!("mysql://{rest}"), true)
    } else {
        (url.to_string(), false)
    };

    let opts = Opts::from_url(&normalized).map_err(|error| {
        StepError::InvalidArguments(format!(
            "invalid arguments: `url` is not a MySQL connection string: {}",
            sanitize_url_error(&error)
        ))
    })?;

    let mut builder = OptsBuilder::from_opts(opts.clone());
    if force_tls && opts.ssl_opts().is_none() {
        builder = builder.ssl_opts(SslOpts::default());
    }
    // Avoid probing a local Unix socket when the URL connects over TCP; in
    // containerized environments `@@socket` often points at a container path.
    if opts.socket().is_none() {
        builder = builder.prefer_socket(false);
    }
    Ok(Opts::from(builder))
}

fn sanitize_url_error(error: &mysql_async::UrlError) -> &'static str {
    use mysql_async::UrlError;
    match error {
        UrlError::UnsupportedScheme { .. } => "unsupported scheme",
        UrlError::Invalid => "invalid or incomplete connection URL",
        UrlError::Parse(_) => "could not parse URL syntax",
        UrlError::UnknownParameter { .. } => "unknown connection URL parameter",
        UrlError::InvalidParamValue { .. } => "invalid value for connection URL parameter",
        UrlError::FeatureRequired { .. } => {
            "connection URL parameter requires an unenabled feature"
        }
        UrlError::InvalidPoolConstraints { .. } => "invalid pool constraints",
    }
}

fn is_unknown_system_var(error: &Error) -> bool {
    matches!(
        error,
        Error::Server(ServerError {
            code: ER_UNKNOWN_SYSTEM_VARIABLE,
            ..
        })
    )
}

fn connect_error(error: &Error) -> StepError {
    if is_timeout_io(error) {
        return StepError::Timeout(format!(
            "the connection to the MySQL server timed out; increase `timeout_ms` or check `url`: {}",
            detail(error)
        ));
    }
    StepError::Environment(format!(
        "could not connect to the MySQL database: {}; check `url`, that the server is running and that the network reaches it",
        detail(error)
    ))
}

fn plan_error(error: &Error) -> StepError {
    StepError::Environment(format!(
        "could not start a read-only MySQL transaction: {}",
        detail(error)
    ))
}

fn execute_error(error: &Error) -> StepError {
    if is_timeout_io(error)
        || matches!(
            error,
            Error::Server(ServerError {
                code: ER_QUERY_INTERRUPTED | ER_MAX_EXECUTION_TIME_EXCEEDED,
                ..
            })
        )
    {
        return StepError::Timeout(format!(
            "the MySQL query did not finish within the timeout and was stopped: {}; increase `timeout_ms`",
            detail(error)
        ));
    }
    refused_statement(&detail(error))
}

fn is_timeout_io(error: &Error) -> bool {
    matches!(
        error,
        Error::Io(IoError::Io(io))
            if matches!(
                io.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            )
    )
}

/// Formats a MySQL error preserving the server error code, SQLSTATE, and text.
fn detail(error: &Error) -> String {
    match error {
        Error::Server(server) => format!(
            "ERROR {} (SQLSTATE {}): {}",
            server.code, server.state, server.message
        ),
        Error::Io(IoError::Io(io)) => io.to_string(),
        Error::Io(IoError::Tls(tls)) => format!("TLS error: {tls}"),
        other => other.to_string(),
    }
}

/// Turns one step parameter into a MySQL binary protocol value.
fn bind(param: &Param) -> MyValue {
    match param {
        Param::Null(()) => MyValue::NULL,
        Param::Bool(flag) => MyValue::Int(i64::from(*flag)),
        Param::Integer(number) => MyValue::Int(*number),
        Param::Float(number) => MyValue::Double(*number),
        Param::Text(text) => MyValue::Bytes(text.as_bytes().to_vec()),
    }
}

/// Maps one MySQL binary protocol cell to JSON using column metadata.
fn cell(value: Option<&MyValue>, col_type: ColumnType, charset: u16) -> Value {
    match value {
        None | Some(MyValue::NULL) => Value::Null,
        Some(MyValue::Int(number)) => json!(number),
        Some(MyValue::UInt(number)) => json!(number),
        Some(MyValue::Float(number)) => {
            serde_json::Number::from_f64(f64::from(*number)).map_or(Value::Null, Value::Number)
        }
        Some(MyValue::Double(number)) => {
            serde_json::Number::from_f64(*number).map_or(Value::Null, Value::Number)
        }
        Some(MyValue::Bytes(bytes)) => match col_type {
            ColumnType::MYSQL_TYPE_JSON => serde_json::from_slice(bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(bytes).into_owned())),
            ColumnType::MYSQL_TYPE_DECIMAL | ColumnType::MYSQL_TYPE_NEWDECIMAL => {
                Value::String(String::from_utf8_lossy(bytes).into_owned())
            }
            ColumnType::MYSQL_TYPE_BIT | ColumnType::MYSQL_TYPE_GEOMETRY => {
                Value::String(hex(bytes))
            }
            _ if charset == BINARY_COLLATION => Value::String(hex(bytes)),
            _ => Value::String(String::from_utf8_lossy(bytes).into_owned()),
        },
        Some(MyValue::Date(year, month, day, hour, minute, second, micros)) => {
            if col_type == ColumnType::MYSQL_TYPE_DATE {
                Value::String(format!("{year:04}-{month:02}-{day:02}"))
            } else if *micros == 0 {
                Value::String(format!(
                    "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}"
                ))
            } else {
                Value::String(format!(
                    "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{micros:06}"
                ))
            }
        }
        Some(MyValue::Time(neg, days, hours, minutes, seconds, micros)) => {
            let sign = if *neg { "-" } else { "" };
            let total_hours = days.saturating_mul(24).saturating_add(u32::from(*hours));
            if *micros == 0 {
                Value::String(format!("{sign}{total_hours:02}:{minutes:02}:{seconds:02}"))
            } else {
                Value::String(format!(
                    "{sign}{total_hours:02}:{minutes:02}:{seconds:02}.{micros:06}"
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_opts_accepts_mysql_and_enables_tls_for_mysqls() {
        let plain = parse_opts("mysql://alice:secret@127.0.0.1:3306/app")
            .expect("plain mysql:// URL must parse");
        assert!(plain.ssl_opts().is_none());
        assert!(!plain.prefer_socket());

        let secure = parse_opts("mysqls://alice:secret@db.example.com:3306/app")
            .expect("mysqls:// URL must parse");
        assert!(secure.ssl_opts().is_some());
        assert!(!secure.prefer_socket());
    }

    #[test]
    fn parse_opts_error_never_repeats_password() {
        let secret = "super-secret-mysql-pass";
        let url = format!("mysql://user:{secret}@host:badport/app");
        let error = parse_opts(&url).expect_err("malformed port must fail");
        let StepError::InvalidArguments(message) = error else {
            panic!("expected InvalidArguments, got {error:?}");
        };
        assert!(
            !message.contains(secret),
            "error leaked password: {message}"
        );
    }

    #[test]
    fn binds_every_parameter_variant() {
        assert_eq!(bind(&Param::Null(())), MyValue::NULL);
        assert_eq!(bind(&Param::Bool(true)), MyValue::Int(1));
        assert_eq!(bind(&Param::Bool(false)), MyValue::Int(0));
        assert_eq!(bind(&Param::Integer(42)), MyValue::Int(42));
        assert_eq!(bind(&Param::Float(1.5)), MyValue::Double(1.5));
        assert_eq!(
            bind(&Param::Text("alice".to_string())),
            MyValue::Bytes(b"alice".to_vec())
        );
    }

    #[test]
    fn decodes_every_mysql_value_kind() {
        assert_eq!(cell(None, ColumnType::MYSQL_TYPE_VARCHAR, 45), Value::Null);
        assert_eq!(
            cell(Some(&MyValue::NULL), ColumnType::MYSQL_TYPE_LONG, 63),
            Value::Null
        );
        assert_eq!(
            cell(Some(&MyValue::Int(-7)), ColumnType::MYSQL_TYPE_LONG, 63),
            json!(-7)
        );
        assert_eq!(
            cell(
                Some(&MyValue::UInt(u64::MAX)),
                ColumnType::MYSQL_TYPE_LONGLONG,
                63
            ),
            json!(u64::MAX)
        );
        assert_eq!(
            cell(Some(&MyValue::Float(1.5)), ColumnType::MYSQL_TYPE_FLOAT, 63),
            json!(1.5)
        );
        assert_eq!(
            cell(
                Some(&MyValue::Double(2.25)),
                ColumnType::MYSQL_TYPE_DOUBLE,
                63
            ),
            json!(2.25)
        );
        assert_eq!(
            cell(
                Some(&MyValue::Bytes(b"hello".to_vec())),
                ColumnType::MYSQL_TYPE_VAR_STRING,
                45
            ),
            json!("hello")
        );
        assert_eq!(
            cell(
                Some(&MyValue::Bytes(vec![0x00, 0xff])),
                ColumnType::MYSQL_TYPE_BLOB,
                BINARY_COLLATION
            ),
            json!("00ff")
        );
        assert_eq!(
            cell(
                Some(&MyValue::Bytes(b"123.45".to_vec())),
                ColumnType::MYSQL_TYPE_NEWDECIMAL,
                BINARY_COLLATION
            ),
            json!("123.45")
        );
        assert_eq!(
            cell(
                Some(&MyValue::Bytes(br#"{"status":"paid"}"#.to_vec())),
                ColumnType::MYSQL_TYPE_JSON,
                BINARY_COLLATION
            ),
            json!({"status": "paid"})
        );
        assert_eq!(
            cell(
                Some(&MyValue::Date(2026, 12, 6, 0, 0, 0, 0)),
                ColumnType::MYSQL_TYPE_DATE,
                BINARY_COLLATION
            ),
            json!("2026-12-06")
        );
        assert_eq!(
            cell(
                Some(&MyValue::Date(2026, 12, 6, 14, 5, 9, 0)),
                ColumnType::MYSQL_TYPE_DATETIME,
                BINARY_COLLATION
            ),
            json!("2026-12-06 14:05:09")
        );
        assert_eq!(
            cell(
                Some(&MyValue::Date(2026, 12, 6, 14, 5, 9, 123456)),
                ColumnType::MYSQL_TYPE_TIMESTAMP,
                BINARY_COLLATION
            ),
            json!("2026-12-06 14:05:09.123456")
        );
        assert_eq!(
            cell(
                Some(&MyValue::Time(true, 1, 2, 3, 4, 0)),
                ColumnType::MYSQL_TYPE_TIME,
                BINARY_COLLATION
            ),
            json!("-26:03:04")
        );
    }

    #[test]
    fn detail_preserves_mysql_server_code_and_sqlstate() {
        let error = Error::Server(ServerError {
            code: 1792,
            state: "25006".to_string(),
            message: "Cannot execute statement in a READ ONLY transaction.".to_string(),
        });
        let text = detail(&error);
        assert!(text.contains("1792"), "got: {text}");
        assert!(text.contains("25006"), "got: {text}");
        assert!(text.contains("READ ONLY"), "got: {text}");
    }
}
