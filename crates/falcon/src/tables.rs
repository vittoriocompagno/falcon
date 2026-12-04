//! Shared tables in Falcon's SQLite database, exposed as MCP tools.
//!
//! The model never writes SQL: it names a table and its columns, and passes rows
//! as JSON objects. Names are checked against a strict alphabet and every
//! identifier reaches SQL quoted; values are bound as parameters. A table `x`
//! lives in `shared_x`, listed in `shared_tables`. Every agent sees the same tables.

use std::{fs, path::Path};

use rusqlite::{Connection, OptionalExtension, ToSql, TransactionBehavior, types::Value as Sql};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::mcp::{Context, Outcome, Tool};

/// Prefix of the SQLite table holding a shared table's rows.
const PREFIX: &str = "shared_";
const MAX_NAME_CHARS: usize = 48;
const MAX_COLUMNS: usize = 32;
const MAX_VALUE_BYTES: usize = 4_096;
const MAX_ROW_BYTES: usize = 16_384;
const DEFAULT_MAX_TABLES: i64 = 100;
const DEFAULT_MAX_ROWS: i64 = 10_000;
const DEFAULT_READ_LIMIT: u64 = 50;
const MAX_READ_LIMIT: u64 = 200;
/// Column names SQLite or the tools already use.
const RESERVED_COLUMNS: &[&str] = &["id", "rowid", "oid", "_rowid_"];

const TOOLS: &[Tool] = &[
    Tool {
        name: "table_create",
        summary: "",
        description: |_| {
            "Create a table shared by all Falcon agents. Rows get an integer id. Names: a-z, 0-9, _.".into()
        },
        schema: || json!({"type":"object","properties":{"name":{"type":"string"},"columns":{"type":"array","items":{"type":"string"}}},"required":["name","columns"]}),
        call: create,
        extra: false,
    },
    Tool {
        name: "table_read",
        summary: "",
        description: |_| {
            "Read rows of a shared table; where = {column: value} filters by equality. No name: list tables.".into()
        },
        schema: || json!({"type":"object","properties":{"name":{"type":"string"},"limit":{"type":"integer"},"offset":{"type":"integer"},"where":{"type":"object"}}}),
        call: read,
        extra: false,
    },
    Tool {
        name: "table_update",
        summary: "",
        description: |_| {
            "Insert a row (no id) or update the given columns of row id. Values: string, number, bool, null.".into()
        },
        schema: || json!({"type":"object","properties":{"name":{"type":"string"},"row":{"type":"object"}},"required":["name","row"]}),
        call: update,
        extra: false,
    },
];

pub(crate) fn tools() -> &'static [Tool] {
    TOOLS
}

#[derive(Deserialize)]
struct Config {
    #[serde(default)]
    tables: Settings,
}

/// The `[tables]` section of `falcon.toml`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default = "default_max_tables")]
    max_tables: i64,
    #[serde(default = "default_max_rows")]
    max_rows: i64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_tables: DEFAULT_MAX_TABLES,
            max_rows: DEFAULT_MAX_ROWS,
        }
    }
}

pub(crate) fn default_max_tables() -> i64 {
    DEFAULT_MAX_TABLES
}

pub(crate) fn default_max_rows() -> i64 {
    DEFAULT_MAX_ROWS
}

fn settings(root: &Path) -> Result<Settings, String> {
    let text = fs::read_to_string(root.join("falcon.toml")).map_err(|e| e.to_string())?;
    let config: Config = toml::from_str(&text).map_err(|e| format!("falcon.toml: {e}"))?;
    Ok(config.tables)
}

/// Falcon's database with the registry in place.
fn open(root: &Path) -> Result<Connection, String> {
    let (db, _) = crate::core::database(root).map_err(|e| e.to_string())?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS shared_tables (
           name TEXT PRIMARY KEY, columns TEXT NOT NULL, created_by TEXT NOT NULL,
           created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
         );",
    )
    .map_err(|e| e.to_string())?;
    Ok(db)
}

/// One lowercase identifier: starts with a letter, then letters, digits or `_`.
fn valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= MAX_NAME_CHARS
        && bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn table_name(arguments: &Value) -> Result<&str, String> {
    let name = arguments["name"]
        .as_str()
        .ok_or("missing string argument: name")?;
    // `shared_tables` is the registry itself.
    if !valid_name(name) || name.starts_with("sqlite") || name == "tables" {
        return Err(format!(
            "invalid table name {name:?}: use a-z, 0-9 and _, starting with a letter, at most {MAX_NAME_CHARS} characters"
        ));
    }
    Ok(name)
}

fn quoted(name: &str) -> String {
    format!("\"{name}\"")
}

fn physical(table: &str) -> String {
    quoted(&format!("{PREFIX}{table}"))
}

/// The columns of a shared table, if it exists.
fn lookup(db: &Connection, table: &str) -> Result<Option<Vec<String>>, String> {
    let stored: Option<String> = db
        .query_row(
            "SELECT columns FROM shared_tables WHERE name = ?1",
            [table],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    stored
        .map(|text| serde_json::from_str(&text).map_err(|e| e.to_string()))
        .transpose()
}

/// The columns of a shared table, or an error listing the tables that exist.
fn columns(db: &Connection, table: &str) -> Result<Vec<String>, String> {
    match lookup(db, table)? {
        Some(columns) => Ok(columns),
        None => {
            let names: Vec<String> = db
                .prepare("SELECT name FROM shared_tables ORDER BY name LIMIT 50")
                .and_then(|mut stmt| stmt.query_map([], |row| row.get(0))?.collect())
                .map_err(|e| e.to_string())?;
            Err(format!(
                "no table named {table}; tables: {}",
                if names.is_empty() {
                    "none".into()
                } else {
                    names.join(", ")
                }
            ))
        }
    }
}

fn create(context: &Context, arguments: &Value) -> Outcome {
    let table = table_name(arguments)?;
    let wanted: Vec<String> = arguments["columns"]
        .as_array()
        .ok_or("columns must be an array of names")?
        .iter()
        .map(|c| {
            c.as_str()
                .map(str::to_owned)
                .ok_or("column names must be strings")
        })
        .collect::<Result<_, _>>()?;
    if wanted.is_empty() || wanted.len() > MAX_COLUMNS {
        return Err(format!("a table needs 1 to {MAX_COLUMNS} columns"));
    }
    for (i, column) in wanted.iter().enumerate() {
        if !valid_name(column) || RESERVED_COLUMNS.contains(&column.as_str()) {
            return Err(format!(
                "invalid column name {column:?}: use a-z, 0-9 and _, starting with a letter; id is reserved"
            ));
        }
        if wanted[..i].contains(column) {
            return Err(format!("duplicate column {column}"));
        }
    }
    let limits = settings(&context.root)?;
    let mut db = open(&context.root)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    if let Some(existing) = lookup(&tx, table)? {
        return if existing == wanted {
            Ok(format!("table {table} already exists"))
        } else {
            Err(format!(
                "table {table} already exists with columns {}",
                existing.join(", ")
            ))
        };
    }
    let count: i64 = tx
        .query_row("SELECT count(*) FROM shared_tables", [], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    if count >= limits.max_tables {
        return Err(format!(
            "limit reached: {} tables (max_tables in [tables])",
            limits.max_tables
        ));
    }
    let definition: Vec<String> = wanted.iter().map(|c| quoted(c)).collect();
    tx.execute_batch(&format!(
        "CREATE TABLE {} (id INTEGER PRIMARY KEY, {});",
        physical(table),
        definition.join(", ")
    ))
    .map_err(|e| e.to_string())?;
    tx.execute(
        "INSERT INTO shared_tables (name, columns, created_by) VALUES (?1, ?2, ?3)",
        (table, json!(wanted).to_string(), &context.agent),
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(format!("created table {table}({})", wanted.join(", ")))
}

/// A JSON scalar as an SQLite value; nested values are refused.
fn to_sql(column: &str, value: &Value) -> Result<Sql, String> {
    Ok(match value {
        Value::Null => Sql::Null,
        Value::Bool(b) => Sql::Integer(i64::from(*b)),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => Sql::Integer(i),
            (None, Some(f)) => Sql::Real(f),
            _ => return Err(format!("{column}: number out of range")),
        },
        Value::String(s) if s.len() > MAX_VALUE_BYTES => {
            return Err(format!(
                "{column}: value longer than {MAX_VALUE_BYTES} bytes"
            ));
        }
        Value::String(s) => Sql::Text(s.clone()),
        _ => {
            return Err(format!(
                "{column}: values must be string, number, bool or null"
            ));
        }
    })
}

fn from_sql(value: Sql) -> Value {
    match value {
        Sql::Null => Value::Null,
        Sql::Integer(i) => json!(i),
        Sql::Real(f) => json!(f),
        Sql::Text(s) => json!(s),
        Sql::Blob(b) => json!(format!("<{} bytes>", b.len())),
    }
}

/// Checked `(column, value)` pairs of a JSON object, against the table's columns.
fn pairs(
    known: &[String],
    object: &Map<String, Value>,
    what: &str,
) -> Result<(Vec<String>, Vec<Sql>), String> {
    let mut names = Vec::new();
    let mut values = Vec::new();
    for (column, value) in object {
        if !known.contains(column) {
            return Err(format!(
                "unknown column {column:?} in {what}; columns: {}",
                known.join(", ")
            ));
        }
        names.push(quoted(column));
        values.push(to_sql(column, value)?);
    }
    Ok((names, values))
}

fn update(context: &Context, arguments: &Value) -> Outcome {
    let table = table_name(arguments)?;
    let mut row = arguments["row"]
        .as_object()
        .ok_or("row must be an object of column values")?
        .clone();
    if Value::Object(row.clone()).to_string().len() > MAX_ROW_BYTES {
        return Err(format!("row larger than {MAX_ROW_BYTES} bytes"));
    }
    let id = match row.remove("id") {
        None | Some(Value::Null) => None,
        Some(id) => Some(id.as_i64().ok_or("id must be an integer")?),
    };
    let limits = settings(&context.root)?;
    let mut db = open(&context.root)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let known = columns(&tx, table)?;
    let (names, values) = pairs(&known, &row, "row")?;
    let params: Vec<&dyn ToSql> = values.iter().map(|v| v as &dyn ToSql).collect();
    let reply = match id {
        None => {
            let count: i64 = tx
                .query_row(
                    &format!("SELECT count(*) FROM {}", physical(table)),
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?;
            if count >= limits.max_rows {
                return Err(format!(
                    "limit reached: {table} has {} rows (max_rows in [tables])",
                    limits.max_rows
                ));
            }
            let sql = if names.is_empty() {
                format!("INSERT INTO {} DEFAULT VALUES", physical(table))
            } else {
                let marks = vec!["?"; names.len()].join(", ");
                format!(
                    "INSERT INTO {} ({}) VALUES ({marks})",
                    physical(table),
                    names.join(", ")
                )
            };
            tx.execute(&sql, params.as_slice())
                .map_err(|e| e.to_string())?;
            json!({"inserted": tx.last_insert_rowid()})
        }
        Some(id) => {
            if names.is_empty() {
                return Err("nothing to update: row has only an id".into());
            }
            let set: Vec<String> = names.iter().map(|n| format!("{n} = ?")).collect();
            let mut params = params;
            params.push(&id);
            let changed = tx
                .execute(
                    &format!(
                        "UPDATE {} SET {} WHERE id = ?",
                        physical(table),
                        set.join(", ")
                    ),
                    params.as_slice(),
                )
                .map_err(|e| e.to_string())?;
            if changed == 0 {
                return Err(format!("no row with id {id} in {table}"));
            }
            json!({"updated": id})
        }
    };
    tx.commit().map_err(|e| e.to_string())?;
    Ok(reply.to_string())
}

fn read(context: &Context, arguments: &Value) -> Outcome {
    let db = open(&context.root)?;
    if arguments["name"].is_null() {
        return list(&db);
    }
    let table = table_name(arguments)?;
    let limit = match &arguments["limit"] {
        Value::Null => DEFAULT_READ_LIMIT,
        value => value
            .as_u64()
            .filter(|n| (1..=MAX_READ_LIMIT).contains(n))
            .ok_or(format!("limit must be 1 to {MAX_READ_LIMIT}"))?,
    };
    let offset = match &arguments["offset"] {
        Value::Null => 0,
        value => value
            .as_u64()
            .ok_or("offset must be a non-negative integer")?,
    };
    let filter = match &arguments["where"] {
        Value::Null => Map::new(),
        Value::Object(filter) => filter.clone(),
        _ => return Err("where must be an object of column values".into()),
    };
    let known = columns(&db, table)?;
    let mut with_id = vec!["id".to_owned()];
    with_id.extend(known.iter().cloned());
    let (names, values) = pairs(&with_id, &filter, "where")?;
    let condition = if names.is_empty() {
        String::new()
    } else {
        let tests: Vec<String> = names.iter().map(|n| format!("{n} IS ?")).collect();
        format!(" WHERE {}", tests.join(" AND "))
    };
    let params: Vec<&dyn ToSql> = values.iter().map(|v| v as &dyn ToSql).collect();
    let total: i64 = db
        .query_row(
            &format!("SELECT count(*) FROM {}{condition}", physical(table)),
            params.as_slice(),
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    let selected: Vec<String> = with_id.iter().map(|c| quoted(c)).collect();
    let mut stmt = db
        .prepare(&format!(
            "SELECT {} FROM {}{condition} ORDER BY id LIMIT {limit} OFFSET {offset}",
            selected.join(", "),
            physical(table)
        ))
        .map_err(|e| e.to_string())?;
    let rows: Vec<Value> = stmt
        .query_map(params.as_slice(), |row| {
            (0..with_id.len())
                .map(|i| row.get::<_, Sql>(i).map(from_sql))
                .collect::<rusqlite::Result<Vec<_>>>()
                .map(Value::Array)
        })
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(|e| e.to_string())?;
    let next = offset + rows.len() as u64;
    let mut reply = json!({"columns": with_id, "rows": rows, "total": total});
    if i64::try_from(next).is_ok_and(|next| next < total) {
        reply["next_offset"] = json!(next);
    }
    Ok(reply.to_string())
}

/// One line per shared table: `name(columns): N rows`.
fn list(db: &Connection) -> Outcome {
    let tables: Vec<(String, String)> = db
        .prepare("SELECT name, columns FROM shared_tables ORDER BY name")
        .and_then(|mut stmt| {
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect()
        })
        .map_err(|e| e.to_string())?;
    if tables.is_empty() {
        return Ok("no shared tables yet".into());
    }
    let mut lines = Vec::new();
    for (name, columns) in tables {
        let columns: Vec<String> = serde_json::from_str(&columns).map_err(|e| e.to_string())?;
        let rows: i64 = db
            .query_row(
                &format!("SELECT count(*) FROM {}", physical(&name)),
                [],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        lines.push(format!("{name}({}): {rows} rows", columns.join(", ")));
    }
    Ok(lines.join("\n"))
}
