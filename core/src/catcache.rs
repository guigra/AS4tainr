//! The catalog queries an SQL statement's preparation asks (global
//! variables, the files and columns it names, its source files, whether
//! any file has trigger programs), kept per SQL session and used again
//! while the catalog has not changed.
//!
//! The catalog's generation, `as4tainr.catalog_generation.n`, goes up by
//! one when a transaction that changed a covered catalog table commits
//! (a deferred constraint trigger, so the row is locked only while its
//! transaction commits, after every other lock it takes). Of `objects`
//! and `source_members`, only the columns the cached queries read count
//! (`watched_columns`): a data area's change, which sets its object's
//! `changed`, moves nothing. A transaction at repeatable read or
//! serializable that cannot update the row (another bump came after its
//! snapshot) adds a row to `catalog_late_bumps` instead, whose count is
//! part of the generation, so its commit does not fail for that. Two
//! serializable transactions (commit level *RR) that change the catalog
//! at the same time can still have one fail at commit (40001), as
//! PostgreSQL's serializable transactions can whenever they depend on
//! each other's changes. A statement
//! reads the generation first (`generation`, with the lock probe, in one
//! round trip) and then asks its catalog queries in [`scope`]: a query
//! asked before at the same generation, on the catalog connection, with
//! the same text and parameters, gets the rows it got then. Read before
//! the queries, the generation is never newer than what they see, so kept
//! rows are never older than their generation: a change between the two
//! reads only makes the next statement ask again.
//!
//! A query is kept only when every table it names is covered
//! ([`COVERED`]) and it reads nothing else that changes (session settings,
//! the system catalogs, the clock): [`cacheable`]. While the catalog
//! connection's own transaction has changed covered tables (not committed
//! yet, so the generation has not moved), nothing is kept or used.
//!
//! On unless `AS4TAINR_SQL_CATALOG_CACHE=off` ([`enabled`]); off, a
//! statement asks its catalog queries as it did before (no generation, the
//! lock probe with the first of them).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use tokio_postgres::types::{ToSql, Type};
use tokio_postgres::{Client, Row};

/// The catalog tables whose changes move the generation: every table the
/// cached queries read.
pub const COVERED: &[&str] = &[
    "files",
    "file_fields",
    "file_keys",
    "file_triggers",
    "objects",
    "source_files",
    "source_members",
    "sql_aliases",
    "sql_variables",
    "temporal_tables",
];

/// Functions of `as4tainr_svc` a cached query may call: they read covered
/// tables only.
const COVERED_FUNCTIONS: &[&str] = &["any_pftrg"];

/// Whether sessions keep their statements' catalog queries:
/// `AS4TAINR_SQL_CATALOG_CACHE` is `on` (the default) or `off`; any other
/// value is an error that names the variable. Read once per process.
pub fn enabled() -> Result<bool> {
    static FLAG: std::sync::OnceLock<Result<bool, String>> = std::sync::OnceLock::new();
    FLAG.get_or_init(|| parse_flag(std::env::var("AS4TAINR_SQL_CATALOG_CACHE").ok().as_deref()))
        .clone()
        .map_err(anyhow::Error::msg)
}

fn parse_flag(v: Option<&str>) -> Result<bool, String> {
    match v.map(str::trim) {
        None | Some("") => Ok(true),
        Some(v) if v.eq_ignore_ascii_case("on") => Ok(true),
        Some(v) if v.eq_ignore_ascii_case("off") => Ok(false),
        Some(v) => Err(format!(
            "AS4TAINR_SQL_CATALOG_CACHE must be on or off, not {v:?}"
        )),
    }
}

/// Entries a session keeps at most; when full, all are dropped.
const MAX_ENTRIES: usize = 1024;
/// A result with more rows than this is not kept.
const MAX_ROWS: usize = 256;

/// The columns of a covered table whose changes move the generation, when
/// not all of them: those the cached queries read. `objects.changed`, which
/// every data area, user space and source member change sets (save.rs),
/// and a source member's lines are not among them.
fn watched_columns(table: &str) -> Option<&'static str> {
    match table {
        "objects" => Some("library, name, objtype, attribute"),
        "source_members" => Some("library, file, member, added"),
        _ => None,
    }
}

/// The generation table, its row and the triggers on the covered tables
/// (made at catalog initialization; idempotent).
pub fn ddl() -> String {
    let mut s = String::from(
        "CREATE TABLE IF NOT EXISTS as4tainr.catalog_generation (n bigint NOT NULL);
INSERT INTO as4tainr.catalog_generation (n)
  SELECT 0 WHERE NOT EXISTS (SELECT 1 FROM as4tainr.catalog_generation);
-- A row for each bump the generation's row could not take: a transaction
-- at repeatable read or serializable whose snapshot is older than another
-- transaction's bump (the generation is n plus the count of these rows;
-- the next bump that updates the row folds them into n).
CREATE TABLE IF NOT EXISTS as4tainr.catalog_late_bumps (at timestamptz NOT NULL DEFAULT now());
-- The generation goes up, once per transaction.
CREATE OR REPLACE FUNCTION as4tainr.catalog_bump() RETURNS void
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $as4tainr$
BEGIN
  IF current_setting('as4tainr.catalog_bumped', true) IS DISTINCT FROM pg_current_xact_id()::text THEN
    PERFORM set_config('as4tainr.catalog_bumped', pg_current_xact_id()::text, true);
    BEGIN
      -- The late bumps are folded into n, in one statement (one snapshot:
      -- the rows deleted are the rows counted), so the sum only goes up.
      WITH late AS (DELETE FROM as4tainr.catalog_late_bumps RETURNING 1)
      UPDATE as4tainr.catalog_generation SET n = n + 1 + (SELECT count(*) FROM late);
    EXCEPTION WHEN serialization_failure THEN
      INSERT INTO as4tainr.catalog_late_bumps DEFAULT VALUES;
    END;
  END IF;
END $as4tainr$;
-- At commit: the generation goes up.
CREATE OR REPLACE FUNCTION as4tainr.catalog_committed() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $as4tainr$
BEGIN
  PERFORM as4tainr.catalog_bump();
  RETURN NULL;
END $as4tainr$;
-- At once: this transaction has changed the catalog (no lock taken).
CREATE OR REPLACE FUNCTION as4tainr.catalog_changed() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $as4tainr$
BEGIN
  PERFORM set_config('as4tainr.catalog_dirty', pg_current_xact_id()::text, true);
  -- A TRUNCATE fires no row trigger: the generation goes up now.
  IF TG_OP = 'TRUNCATE' THEN
    PERFORM as4tainr.catalog_bump();
  END IF;
  RETURN NULL;
END $as4tainr$;
",
    );
    for t in COVERED {
        let (update, cols) = match watched_columns(t) {
            Some(cols) => {
                let mut sorted: Vec<&str> = cols.split(", ").collect();
                sorted.sort_unstable();
                (format!("UPDATE OF {cols}"), sorted.join(","))
            }
            None => ("UPDATE".to_string(), String::new()),
        };
        s.push_str(&format!(
            "DO $as4tainr$ BEGIN
  IF to_regclass('as4tainr.{t}') IS NOT NULL THEN
    -- Made again when an earlier version's watched columns differ.
    IF EXISTS (SELECT 1 FROM pg_trigger g WHERE g.tgrelid = 'as4tainr.{t}'::regclass
                  AND g.tgname IN ('zz_catalog_committed', 'zz_catalog_changed')
                  AND (SELECT coalesce(string_agg(a.attname::text, ',' ORDER BY a.attname), '')
                         FROM pg_attribute a
                        WHERE a.attrelid = g.tgrelid AND a.attnum = ANY (g.tgattr)) <> '{cols}') THEN
      DROP TRIGGER IF EXISTS zz_catalog_committed ON as4tainr.{t};
      DROP TRIGGER IF EXISTS zz_catalog_changed ON as4tainr.{t};
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = 'as4tainr.{t}'::regclass AND tgname = 'zz_catalog_committed') THEN
      CREATE CONSTRAINT TRIGGER zz_catalog_committed AFTER INSERT OR {update} OR DELETE ON as4tainr.{t}
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION as4tainr.catalog_committed();
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = 'as4tainr.{t}'::regclass AND tgname = 'zz_catalog_changed') THEN
      CREATE TRIGGER zz_catalog_changed AFTER INSERT OR {update} OR DELETE OR TRUNCATE ON as4tainr.{t}
        FOR EACH STATEMENT EXECUTE FUNCTION as4tainr.catalog_changed();
    END IF;
  END IF;
END $as4tainr$;
"
        ));
    }
    s
}

/// What a session keeps: the generation its entries were read at, and the
/// rows by query text and parameters.
#[derive(Default)]
pub struct QueryCache {
    generation: Option<i64>,
    entries: HashMap<String, Vec<Row>>,
}

/// The catalog's generation now, as the catalog connection sees it; None
/// while its own transaction has changed covered tables (or before the
/// catalog has the table), when nothing may be kept or used.
pub async fn generation(client: &Client) -> Result<Option<i64>> {
    let row = client
        .query_typed_opt(
            "SELECT n + (SELECT count(*) FROM as4tainr.catalog_late_bumps),
                    current_setting('as4tainr.catalog_dirty', true) IS NOT NULL
                    AND current_setting('as4tainr.catalog_dirty', true) <> ''
               FROM as4tainr.catalog_generation",
            &[],
        )
        .await;
    Ok(match row {
        Ok(Some(r)) if !r.get::<_, bool>(1) => Some(r.get(0)),
        _ => None,
    })
}

#[derive(Clone)]
pub struct Ctx {
    cache: Arc<Mutex<QueryCache>>,
    /// The catalog connection's address: only its queries are kept.
    catalog: usize,
    on: bool,
}

impl Ctx {
    /// The cache of a session at the generation just read: entries of an
    /// older generation are dropped.
    pub fn new(cache: &Arc<Mutex<QueryCache>>, catalog: &Client, generation: Option<i64>) -> Ctx {
        if let Ok(mut c) = cache.lock() {
            if c.generation != generation || generation.is_none() {
                c.entries.clear();
                c.generation = generation;
            }
        }
        Ctx {
            cache: cache.clone(),
            catalog: catalog as *const Client as usize,
            on: generation.is_some(),
        }
    }
}

tokio::task_local! {
    static CTX: Ctx;
}

/// Run a statement's catalog queries with the session's cache.
pub async fn scope<F: std::future::Future>(ctx: Ctx, f: F) -> F::Output {
    CTX.scope(ctx, f).await
}

/// Whether a query's rows depend only on covered tables.
pub fn cacheable(sql: &str) -> bool {
    let low = sql.to_ascii_lowercase();
    for bad in [
        "pg_catalog",
        "information_schema",
        "qsys2.",
        "current_setting",
        "current_user",
        "session_user",
        "now()",
        "clock_timestamp",
        "current_timestamp",
        "current_date",
        "nextval",
        "random(",
        "pg_",
    ] {
        if low.contains(bad) {
            return false;
        }
    }
    let mut rest = low.as_str();
    let mut named = false;
    while let Some(i) = rest.find("as4tainr") {
        let after = rest.get(i + "as4tainr".len()..).unwrap_or("");
        let (schema_svc, after) = match after.strip_prefix("_svc.") {
            Some(a) => (true, a),
            None => match after.strip_prefix('.') {
                Some(a) => (false, a),
                // as4tainr_cast or another schema: not covered.
                None => return false,
            },
        };
        let name: String = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let ok = if schema_svc {
            COVERED_FUNCTIONS.contains(&name.as_str())
        } else {
            COVERED.contains(&name.as_str())
        };
        if !ok {
            return false;
        }
        named = true;
        rest = after;
    }
    named
}

fn current(client: &Client, sql: &str) -> Option<Ctx> {
    let ctx = CTX.try_with(|c| c.clone()).ok()?;
    (ctx.on && ctx.catalog == client as *const Client as usize && cacheable(sql)).then_some(ctx)
}

fn get(ctx: &Ctx, key: &str) -> Option<Vec<Row>> {
    ctx.cache.lock().ok()?.entries.get(key).cloned()
}

fn put(ctx: &Ctx, key: String, rows: &[Row]) {
    if rows.len() > MAX_ROWS {
        return;
    }
    if let Ok(mut c) = ctx.cache.lock() {
        if c.entries.len() >= MAX_ENTRIES {
            c.entries.clear();
        }
        c.entries.insert(key, rows.to_vec());
    }
}

fn key_typed(sql: &str, params: &[(&(dyn ToSql + Sync), Type)]) -> String {
    let mut k = String::from(sql);
    for (v, t) in params {
        k.push_str(&format!("\u{0}{}:{v:?}", t.name()));
    }
    k
}

fn key_untyped(sql: &str, params: &[&(dyn ToSql + Sync)]) -> String {
    let mut k = String::from(sql);
    k.push('\u{1}');
    for v in params {
        k.push_str(&format!("\u{0}{v:?}"));
    }
    k
}

/// `Client::query_typed`, kept in the statement's scope.
pub async fn query_typed(
    client: &Client,
    sql: &str,
    params: &[(&(dyn ToSql + Sync), Type)],
) -> Result<Vec<Row>, tokio_postgres::Error> {
    let Some(ctx) = current(client, sql) else {
        return client.query_typed(sql, params).await;
    };
    let key = key_typed(sql, params);
    if let Some(rows) = get(&ctx, &key) {
        return Ok(rows);
    }
    let rows = client.query_typed(sql, params).await?;
    put(&ctx, key, &rows);
    Ok(rows)
}

/// `Client::query_typed_one`'s value, kept in the statement's scope: the
/// one row, or an error when there is not exactly one.
pub async fn query_typed_one(
    client: &Client,
    sql: &str,
    params: &[(&(dyn ToSql + Sync), Type)],
) -> Result<Row> {
    if current(client, sql).is_none() {
        return Ok(client.query_typed_one(sql, params).await?);
    }
    let mut rows = query_typed(client, sql, params).await?;
    match rows.len() {
        1 => rows
            .pop()
            .ok_or_else(|| anyhow::anyhow!("query returned no row")),
        n => anyhow::bail!("query returned {n} rows, not one"),
    }
}

/// `Client::query`, kept in the statement's scope.
pub async fn query(
    client: &Client,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Vec<Row>, tokio_postgres::Error> {
    let Some(ctx) = current(client, sql) else {
        return client.query(sql, params).await;
    };
    let key = key_untyped(sql, params);
    if let Some(rows) = get(&ctx, &key) {
        return Ok(rows);
    }
    let rows = client.query(sql, params).await?;
    put(&ctx, key, &rows);
    Ok(rows)
}

/// `Client::query_opt`, kept in the statement's scope.
pub async fn query_opt(
    client: &Client,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Option<Row>> {
    if current(client, sql).is_none() {
        return Ok(client.query_opt(sql, params).await?);
    }
    let mut rows = query(client, sql, params).await?;
    match rows.len() {
        0 => Ok(None),
        1 => Ok(rows.pop()),
        n => anyhow::bail!("query returned {n} rows, not one at most"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flag_is_on_or_off() {
        assert_eq!(parse_flag(None), Ok(true));
        assert_eq!(parse_flag(Some("")), Ok(true));
        assert_eq!(parse_flag(Some("on")), Ok(true));
        assert_eq!(parse_flag(Some("OFF")), Ok(false));
        let e = parse_flag(Some("yes")).unwrap_err();
        assert!(e.contains("AS4TAINR_SQL_CATALOG_CACHE"), "{e}");
    }

    #[test]
    fn only_queries_of_covered_tables_are_kept() {
        assert!(cacheable(
            "SELECT library, name, data_type, dft FROM as4tainr.sql_variables WHERE name = ANY($1)"
        ));
        assert!(cacheable("SELECT as4tainr_svc.any_pftrg()"));
        assert!(cacheable(
            "WITH nf AS (SELECT name FROM as4tainr.files f WHERE f.library = ANY($1))
             SELECT ff.name FROM as4tainr.file_fields ff JOIN nf ON nf.name = ff.file"
        ));
        // Not covered, or reading something else that changes.
        assert!(!cacheable(
            "SELECT EXISTS (SELECT 1 FROM as4tainr.object_locks)"
        ));
        assert!(!cacheable("SELECT n FROM as4tainr.catalog_generation"));
        assert!(!cacheable(
            "SELECT atttypmod FROM pg_catalog.pg_attribute WHERE attrelid = $1"
        ));
        assert!(!cacheable("SELECT * FROM qsys2.systables"));
        assert!(!cacheable(
            "SELECT 1 FROM as4tainr.objects WHERE owner = current_setting('as4tainr.user')"
        ));
        assert!(!cacheable("SELECT as4tainr_svc.pftrg_take()"));
        assert!(!cacheable("SELECT 1"));
    }
}
