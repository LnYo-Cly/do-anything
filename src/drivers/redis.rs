//! The `redis.command` step (behind the opt-in `redis` feature).
//!
//! Runs one read-only command against a Redis or Valkey server and returns its
//! decoded JSON value. Every step opens a fresh connection, executes one
//! allowlisted read-only command with a bounded timeout, and closes the
//! connection on drop so no state leaks across steps or cases.

use std::time::Duration;

use redis::{Client, ErrorKind, RedisError, Value as RedisValue};
use schemars::{JsonSchema, schema_for};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::core::registry::{Registry, StepDefinition, StepError, allow_retry};
use crate::core::session::Sessions;

/// Name of the step this module registers.
pub const STEP_NAME: &str = "redis.command";

const DEFAULT_TIMEOUT_MS: u64 = 10_000;

/// Strict read-only, non-blocking command allowlist (uppercase canonical names).
///
/// Write, administrative, destructive, scripting, pub/sub, transaction,
/// blocking (`BLPOP`, `BRPOP`, `XREAD`), and unbounded full-keyspace scan
/// (`KEYS`) commands are intentionally excluded.
const ALLOWED_COMMANDS: &[&str] = &[
    // Connection and key metadata
    "DBSIZE",
    "EXISTS",
    "EXPIRETIME",
    "PEXPIRETIME",
    "PING",
    "PTTL",
    "TTL",
    "TYPE",
    // Strings
    "BITCOUNT",
    "BITPOS",
    "GET",
    "GETBIT",
    "GETRANGE",
    "MGET",
    "STRLEN",
    // Hashes
    "HEXISTS",
    "HGET",
    "HGETALL",
    "HKEYS",
    "HLEN",
    "HMGET",
    "HSCAN",
    "HSTRLEN",
    "HVALS",
    // Lists
    "LINDEX",
    "LLEN",
    "LPOS",
    "LRANGE",
    // Sets
    "SCARD",
    "SDIFF",
    "SINTER",
    "SINTERCARD",
    "SISMEMBER",
    "SMEMBERS",
    "SMISMEMBER",
    "SSCAN",
    "SUNION",
    // Sorted sets
    "ZCARD",
    "ZCOUNT",
    "ZLEXCOUNT",
    "ZMSCORE",
    "ZRANGE",
    "ZRANGEBYLEX",
    "ZRANGEBYSCORE",
    "ZRANK",
    "ZREVRANGE",
    "ZREVRANGEBYLEX",
    "ZREVRANGEBYSCORE",
    "ZREVRANK",
    "ZSCAN",
    "ZSCORE",
    // Streams (non-blocking)
    "XLEN",
    "XRANGE",
    "XREVRANGE",
    // Geo (read-only)
    "GEODIST",
    "GEOHASH",
    "GEOPOS",
    "GEOSEARCH",
    // HyperLogLog and cursor scan
    "PFCOUNT",
    "SCAN",
    // RedisJSON (read-only)
    "JSON.ARRLEN",
    "JSON.GET",
    "JSON.MGET",
    "JSON.OBJKEYS",
    "JSON.OBJLEN",
    "JSON.STRLEN",
    "JSON.TYPE",
];

/// Registers the steps of this driver.
pub fn register(registry: &mut Registry) -> Result<(), String> {
    let args_schema = serde_json::to_value(schema_for!(RedisCommandArgs))
        .map_err(|error| format!("could not build the schema of `{STEP_NAME}`: {error}"))?;
    registry.register(StepDefinition {
        name: STEP_NAME,
        description: "Runs one allowlisted read-only Redis or Valkey command and returns `command`, `type` and `value`.",
        args_schema,
        validate,
        check_retry: allow_retry,
        lint_warnings: crate::core::registry::no_lint_warnings,
        run,
    })
}

/// Arguments of `redis.command`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RedisCommandArgs {
    /// Connection URL: `redis://`, `rediss://`, `valkey://` or `valkeys://`.
    // The scheme is checked in `validate` on the expanded value so `${env:REDIS_URL}`
    // passes schema validation cleanly.
    url: String,
    /// One allowlisted read-only Redis command name (case-insensitive), for
    /// example `GET`, `HGETALL`, `TTL`, `EXISTS`, `LRANGE` or `SMEMBERS`.
    command: String,
    /// Arguments passed to the command in order. Each one is a string, number
    /// or boolean.
    #[serde(default)]
    args: Vec<Arg>,
    /// Timeout for connecting and waiting for the reply, in milliseconds.
    /// Defaults to 10000.
    #[schemars(extend("minimum" = 1))]
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

/// One scalar command argument sent as a RESP bulk string.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(inline)]
enum Arg {
    /// A boolean (`true` / `false`).
    Bool(bool),
    /// A whole number.
    Integer(i64),
    /// A floating-point number.
    Float(f64),
    /// A string.
    Text(String),
}

impl Arg {
    fn to_resp_string(&self) -> String {
        match self {
            Self::Bool(flag) => flag.to_string(),
            Self::Integer(number) => number.to_string(),
            Self::Float(number) => number.to_string(),
            Self::Text(text) => text.clone(),
        }
    }
}

fn validate(args: &Value) -> Result<(), String> {
    check(&parse(args)?)
}

fn parse(args: &Value) -> Result<RedisCommandArgs, String> {
    serde_json::from_value(args.clone()).map_err(|error| format!("invalid arguments: {error}"))
}

fn check(args: &RedisCommandArgs) -> Result<(), String> {
    check_url_scheme(&args.url)?;
    let canonical = canonical_command(&args.command);
    if canonical.is_empty() {
        return Err(
            "invalid arguments: `command` must name one read-only Redis command".to_string(),
        );
    }
    if !is_allowed_command(&canonical) {
        return Err(format!(
            "invalid arguments: `{STEP_NAME}` only allows read-only commands; `{canonical}` is not permitted"
        ));
    }
    if args.timeout_ms == 0 {
        return Err("invalid arguments: `timeout_ms` must be at least 1".to_string());
    }
    Ok(())
}

/// Validates the URL scheme without ever repeating the URL (which may carry a
/// password) in the error message.
fn check_url_scheme(url: &str) -> Result<(), String> {
    if url.starts_with("redis://")
        || url.starts_with("rediss://")
        || url.starts_with("valkey://")
        || url.starts_with("valkeys://")
    {
        return Ok(());
    }
    Err(
        "invalid arguments: `url` must start with `redis://`, `rediss://`, `valkey://` or `valkeys://`"
            .to_string(),
    )
}

fn canonical_command(raw: &str) -> String {
    raw.trim().to_ascii_uppercase()
}

fn is_allowed_command(canonical: &str) -> bool {
    ALLOWED_COMMANDS.contains(&canonical)
}

fn run(args: &Value, _sessions: &mut Sessions) -> Result<Value, StepError> {
    let args = parse(args).map_err(StepError::InvalidArguments)?;
    check(&args).map_err(StepError::InvalidArguments)?;
    let command = canonical_command(&args.command);
    let timeout = Duration::from_millis(args.timeout_ms);

    // Install the workspace `ring` rustls provider before any `rediss://` TLS
    // handshake. Calling this repeatedly is harmless.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let client = Client::open(args.url.as_str()).map_err(|_| {
        // Never include the URL or raw parser error that might echo credentials.
        StepError::InvalidArguments(
            "invalid arguments: `url` is not a valid Redis connection URL".to_string(),
        )
    })?;

    let mut conn = client
        .get_connection_with_timeout(timeout)
        .map_err(|error| connect_error(&error, timeout))?;
    conn.set_read_timeout(Some(timeout))
        .map_err(|error| connect_error(&error, timeout))?;
    conn.set_write_timeout(Some(timeout))
        .map_err(|error| connect_error(&error, timeout))?;

    let mut cmd = redis::cmd(&command);
    for arg in &args.args {
        cmd.arg(arg.to_resp_string());
    }

    let reply: RedisValue = cmd
        .query(&mut conn)
        .map_err(|error| execute_error(&error, timeout))?;
    let (kind, value) = decode_reply(&command, reply)?;

    Ok(json!({
        "command": command,
        "type": kind,
        "value": value,
    }))
}

fn connect_error(error: &RedisError, timeout: Duration) -> StepError {
    if error.is_timeout() {
        return StepError::Timeout(format!(
            "the connection to the Redis server timed out after {} ms; increase `timeout_ms` or check `url`: {error}",
            timeout.as_millis()
        ));
    }
    if error.kind() == ErrorKind::InvalidClientConfig {
        return StepError::InvalidArguments(
            "invalid arguments: `url` is not a valid Redis connection URL".to_string(),
        );
    }
    StepError::Environment(format!(
        "could not connect to the Redis server: {error}; check `url`, that the server is running and that the network reaches it"
    ))
}

fn execute_error(error: &RedisError, timeout: Duration) -> StepError {
    if error.is_timeout() {
        return StepError::Timeout(format!(
            "the Redis command did not finish within {} ms; increase `timeout_ms`: {error}",
            timeout.as_millis()
        ));
    }
    StepError::Environment(format!("the Redis server returned an error: {error}"))
}

/// Decodes a RESP reply into a `(type_name, json_value)` pair.
///
/// For `HGETALL`, a flat RESP2 `[field, value, ...]` array is decoded as a JSON
/// object (`type: "map"`) to match RESP3 and let assertions use `matches`
/// directly on `$.value`.
fn decode_reply(command: &str, reply: RedisValue) -> Result<(&'static str, Value), StepError> {
    if command == "HGETALL" {
        if let RedisValue::Array(items) = reply {
            if items.len().is_multiple_of(2) {
                let mut map = Map::with_capacity(items.len() / 2);
                let mut iter = items.into_iter();
                while let (Some(key), Some(val)) = (iter.next(), iter.next()) {
                    let key_text = value_to_key(key)?;
                    let (_, val_json) = decode_value(val)?;
                    map.insert(key_text, val_json);
                }
                return Ok(("map", Value::Object(map)));
            }
            return decode_value(RedisValue::Array(items));
        } else {
            return decode_value(reply);
        }
    }
    decode_value(reply)
}

fn decode_value(value: RedisValue) -> Result<(&'static str, Value), StepError> {
    match value {
        RedisValue::Nil => Ok(("nil", Value::Null)),
        RedisValue::Int(number) => Ok(("integer", json!(number))),
        RedisValue::Double(number) => Ok((
            "double",
            serde_json::Number::from_f64(number).map_or(Value::Null, Value::Number),
        )),
        RedisValue::Boolean(flag) => Ok(("boolean", Value::Bool(flag))),
        RedisValue::Okay => Ok(("string", Value::String("OK".to_string()))),
        RedisValue::SimpleString(text) => Ok(("string", Value::String(text))),
        RedisValue::VerbatimString { text, .. } => Ok(("string", Value::String(text))),
        RedisValue::BulkString(bytes) => match std::str::from_utf8(&bytes) {
            Ok(text) => Ok(("string", Value::String(text.to_string()))),
            Err(_) => Ok(("bytes", Value::String(hex(&bytes)))),
        },
        RedisValue::BigNumber(bytes) => Ok((
            "string",
            Value::String(String::from_utf8_lossy(&bytes).into_owned()),
        )),
        RedisValue::Array(items) => {
            let mut decoded = Vec::with_capacity(items.len());
            for item in items {
                let (_, val) = decode_value(item)?;
                decoded.push(val);
            }
            Ok(("array", Value::Array(decoded)))
        }
        RedisValue::Set(items) => {
            let mut decoded = Vec::with_capacity(items.len());
            for item in items {
                let (_, val) = decode_value(item)?;
                decoded.push(val);
            }
            Ok(("set", Value::Array(decoded)))
        }
        RedisValue::Map(pairs) => {
            let mut map = Map::with_capacity(pairs.len());
            for (key, val) in pairs {
                let key_text = value_to_key(key)?;
                let (_, val_json) = decode_value(val)?;
                map.insert(key_text, val_json);
            }
            Ok(("map", Value::Object(map)))
        }
        RedisValue::Attribute { data, .. } => decode_value(*data),
        RedisValue::Push { data, .. } => {
            let mut decoded = Vec::with_capacity(data.len());
            for item in data {
                let (_, val) = decode_value(item)?;
                decoded.push(val);
            }
            Ok(("array", Value::Array(decoded)))
        }
        RedisValue::ServerError(err) => Err(StepError::Environment(format!(
            "the Redis server returned an error: {err}"
        ))),
        other => Ok(("unknown", Value::String(format!("{other:?}")))),
    }
}

fn value_to_key(value: RedisValue) -> Result<String, StepError> {
    let (_, json) = decode_value(value)?;
    Ok(match json {
        Value::String(text) => text,
        other => other.to_string(),
    })
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_scalar_args_parse() {
        let args = parse(&json!({
            "url": "redis://127.0.0.1:6379/0",
            "command": "lrange",
            "args": ["queue:jobs", 0, -1, true, 1.5],
        }))
        .expect("arguments must parse");

        assert_eq!(args.timeout_ms, 10_000);
        let rendered: Vec<String> = args.args.iter().map(Arg::to_resp_string).collect();
        assert_eq!(rendered, vec!["queue:jobs", "0", "-1", "true", "1.5"]);
    }

    #[test]
    fn accepts_read_only_commands_and_rejects_write_admin_or_blocking_commands() {
        for cmd in [
            "get", "GET", "hgetall", "TTL", "exists", "lrange", "smembers", "zrange", "ping",
            "json.get",
        ] {
            validate(&json!({
                "url": "redis://127.0.0.1:6379/0",
                "command": cmd,
            }))
            .unwrap_or_else(|err| panic!("expected `{cmd}` to be allowed, got: {err}"));
        }

        for forbidden in [
            "SET",
            "set",
            "SETEX",
            "DEL",
            "UNLINK",
            "INCR",
            "DECR",
            "EXPIRE",
            "HSET",
            "LPUSH",
            "RPUSH",
            "LPOP",
            "SADD",
            "ZADD",
            "FLUSHDB",
            "FLUSHALL",
            "EVAL",
            "EVALSHA",
            "FCALL",
            "CONFIG",
            "SHUTDOWN",
            "KEYS",
            "BLPOP",
            "BRPOP",
            "XREAD",
            "PUBLISH",
            "MULTI",
            "EXEC",
            "GETDEL",
            "GETSET",
            "ZRANGESTORE",
            "JSON.SET",
        ] {
            let error = validate(&json!({
                "url": "redis://127.0.0.1:6379/0",
                "command": forbidden,
            }))
            .expect_err(&format!("`{forbidden}` must be refused"));
            assert!(
                error.contains("read-only"),
                "`{forbidden}` refusal must explain read-only policy: {error}"
            );
        }
    }

    #[test]
    fn rejects_unsupported_url_schemes_without_echoing_credentials() {
        for url in [
            "http://user:secret@127.0.0.1:6379",
            "postgres://user:secret@127.0.0.1/db",
            "unix:///tmp/redis.sock",
        ] {
            let error = validate(&json!({
                "url": url,
                "command": "PING",
            }))
            .expect_err("non-redis scheme must be rejected");
            assert!(error.contains("redis://"), "got: {error}");
            assert!(!error.contains("secret"), "error leaked secret: {error}");
            assert!(!error.contains(url), "error repeated url: {error}");
        }
    }

    #[test]
    fn decodes_resp_values_and_hgetall_maps_and_binary_hex() {
        assert_eq!(
            decode_reply("GET", RedisValue::Nil).expect("nil"),
            ("nil", Value::Null)
        );
        assert_eq!(
            decode_reply("TTL", RedisValue::Int(120)).expect("int"),
            ("integer", json!(120))
        );
        assert_eq!(
            decode_reply("PING", RedisValue::SimpleString("PONG".to_string())).expect("pong"),
            ("string", json!("PONG"))
        );
        assert_eq!(
            decode_reply("GET", RedisValue::BulkString(vec![0x00, 0xff])).expect("bytes"),
            ("bytes", json!("00ff"))
        );
        assert_eq!(
            decode_reply(
                "HGETALL",
                RedisValue::Array(vec![
                    RedisValue::BulkString(b"status".to_vec()),
                    RedisValue::BulkString(b"paid".to_vec()),
                    RedisValue::BulkString(b"count".to_vec()),
                    RedisValue::BulkString(b"3".to_vec()),
                ])
            )
            .expect("hgetall map"),
            ("map", json!({"status": "paid", "count": "3"}))
        );
    }

    #[test]
    fn the_argument_schema_accepts_env_url_and_refuses_zero_timeout() {
        let schema = serde_json::to_value(schema_for!(RedisCommandArgs))
            .expect("the argument schema must serialize");
        let env_args = json!({
            "url": "${env:REDIS_URL}",
            "command": "GET",
            "args": ["order:1"],
        });
        assert!(jsonschema::is_valid(&schema, &env_args));

        let zero_timeout = json!({
            "url": "redis://127.0.0.1:6379/0",
            "command": "PING",
            "timeout_ms": 0,
        });
        assert!(!jsonschema::is_valid(&schema, &zero_timeout));
        assert!(validate(&zero_timeout).is_err());
    }
}
