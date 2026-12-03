use rusqlite::{Connection, OpenFlags, params};
use serde::Deserialize;
use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
struct Config {
    database: PathBuf,
}

pub(crate) fn report(root: &Path, args: &[String]) -> Result<String, Box<dyn Error>> {
    let mut agent: Option<&str> = None;
    let mut from: Option<&str> = None;
    let mut to: Option<&str> = None;
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let value = args
            .next()
            .ok_or("expected value after tokens filter")?
            .as_str();
        let target = match flag.as_str() {
            "--agent" => &mut agent,
            "--from" => &mut from,
            "--to" => &mut to,
            _ => return Err(format!("unknown tokens filter: {flag}").into()),
        };
        if target.replace(value).is_some() {
            return Err(format!("duplicate tokens filter: {flag}").into());
        }
    }
    let config: Config = toml::from_str(&fs::read_to_string(root.join("falcon.toml"))?)?;
    let path = root.join(config.database);
    let exists = path.try_exists()?;
    let db = if exists {
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?
    } else {
        Connection::open_in_memory()?
    };
    for day in [from, to].into_iter().flatten() {
        let parsed: Option<String> =
            db.query_row("SELECT date(?1, '+0 days')", [day], |row| row.get(0))?;
        if parsed.as_deref() != Some(day) {
            return Err(format!("invalid date: {day}; expected YYYY-MM-DD").into());
        }
    }
    if matches!((from,to), (Some(start),Some(end)) if start > end) {
        return Err("--from must not be after --to".into());
    }
    if !exists {
        return Ok(String::from(
            "group\tkey\tinput\tcache_read\tcache_write\toutput\n",
        ));
    }
    let has_reported = {
        let mut stmt = db.prepare("PRAGMA table_info(ledger)")?;
        let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
        let mut found = false;
        for name in names {
            found |= name? == "cache_write_reported";
        }
        found
    };
    let cache_write = if has_reported {
        "CASE WHEN sum(CASE WHEN cache_write_reported = 0 THEN 1 ELSE 0 END) > 0 THEN 'unknown' ELSE CAST(sum(cache_write) AS TEXT) END"
    } else {
        "CAST(sum(cache_write) AS TEXT)"
    };
    let mut result = String::from("group\tkey\tinput\tcache_read\tcache_write\toutput\n");
    for (group, expression) in [
        ("turn", "CAST(turn_id AS TEXT)"),
        ("agent", "agent"),
        ("day", "substr(ts,1,10)"),
    ] {
        let sql = format!(
            "SELECT {expression}, sum(input), sum(cache_read), {cache_write}, sum(output) FROM ledger WHERE (?1 IS NULL OR agent = ?1) AND (?2 IS NULL OR substr(ts,1,10) >= ?2) AND (?3 IS NULL OR substr(ts,1,10) <= ?3) GROUP BY {expression} ORDER BY {expression}"
        );
        let mut stmt = db.prepare(&sql)?;
        let mut rows = stmt.query(params![agent, from, to])?;
        while let Some(row) = rows.next()? {
            use std::fmt::Write;
            writeln!(
                result,
                "{}\t{}\t{}\t{}\t{}\t{}",
                group,
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?
            )?;
        }
    }
    Ok(result)
}
