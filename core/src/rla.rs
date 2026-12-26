//! Record-level access (RLA): the RPG file operations `SETLL`, `SETGT`,
//! `CHAIN`, `READ`, `READP`, `READE`, `READPE`, `WRITE`, `UPDATE`, `DELETE`
//! implemented over a PostgreSQL table.
//!
//! An open file keeps a cursor position, like an IBM i open data path. The
//! position is not a database cursor: each read is a small keyset query
//! ("the next row after this key"), so many files can be open per job
//! without holding transactions open.
//!
//! Access path order is (key fields..., rrn), so records with duplicate
//! keys come back in arrival order, as on IBM i. Unkeyed files are read in
//! arrival (rrn) order.

use crate::catalog::{ident, FileRef};
use crate::dds::FieldDef;
use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use tokio_postgres::types::{ToSql, Type};
use tokio_postgres::{Client, Row, Statement};

/// Record values as strings keyed by field name (numbers as plain decimal
/// text). Character fields keep their trailing blanks.
pub type Record = BTreeMap<String, String>;

/// The key under which a record lists its fields that hold the null value
/// (names separated by commas). Field names cannot contain NUL, so the key
/// is never a field. A record read has it when a field is null (the
/// field's own entry then has the field's default value); a record written
/// or updated with it writes those fields as null.
pub const NULLS: &str = "\0NULLS";

/// The fields a record says are null.
pub fn null_fields(rec: &Record) -> Vec<String> {
    rec.get(NULLS)
        .map(|v| {
            v.split(',')
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq)]
enum Position {
    /// Before the first record (file just opened, or `SETLL *LOVAL`).
    Start,
    /// After the last record (`SETGT *HIVAL`).
    End,
    /// `SETLL key`: before the first record whose key >= key.
    BeforeKey(Vec<String>),
    /// `SETGT key`: after the last record whose key <= key.
    AfterKey(Vec<String>),
    /// On a specific record (after `CHAIN` or a successful read).
    AtRecord { keys: Vec<String>, rrn: i64 },
    /// After a read reached end of file (READ, READP, READE or READPE):
    /// no read finds a record, in either direction, until SETLL, SETGT or
    /// CHAIN positions the file again (ILE RPG Reference, "READ (Read a
    /// Record)", IBM i 7.5,
    /// https://www.ibm.com/docs/en/ssw_ibm_i_75/rzasd/zzread.htm, read
    /// 2026-11-23: "The file must be repositioned after an EOF condition").
    /// PUB400, IBM i 7.5: after READE's end of file, READ twice
    /// (2026-11-23) and READPE (2026-11-17); after READ's, READP's
    /// and READPE's, each of READ, READP, READE and READPE
    /// (tools/golden/native238 n238_rd, 2026-12-12).
    ///
    /// It holds where the file is under the end of file, which a CHAIN
    /// that finds no record goes back to (PUB400, IBM i 7.5, 2026-12-12,
    /// tools/golden/native240 n240_re): after READ's end of file, the end;
    /// after READP's, the start; after READE or READPE found no more
    /// records, the last record read.
    Ended(Box<Position>),
}

/// The read operations `OpenFile::read_locked` does: READ, READP, READE
/// and READPE (with their search argument), and CHAIN.
#[derive(Debug, Clone, Copy)]
pub enum ReadOp<'k> {
    Read,
    ReadP,
    ReadE(Option<&'k [String]>),
    ReadPE(Option<&'k [String]>),
    Chain(&'k [String]),
}

/// The most records deleted by other jobs, one after another, that one
/// read goes past before it gives up.
pub const MAX_VANISHED: usize = 10_000;

/// A record read, then gone when it came to be locked: another job deleted
/// it in between (CPF5013).
#[derive(Debug)]
pub struct Vanished {
    pub rrn: i64,
    pub file: String,
}

impl std::fmt::Display for Vanished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "CPF5013: Record {} in file {} was deleted by another job.",
            self.rrn, self.file
        )
    }
}

impl std::error::Error for Vanished {}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ReadResult {
    /// %FOUND for CHAIN; for reads, true when a record was returned.
    pub found: bool,
    /// %EOF after READ/READE (or beginning-of-file after READP/READPE).
    pub eof: bool,
    pub record: Option<Record>,
    pub rrn: Option<i64>,
}

impl ReadResult {
    fn none() -> Self {
        ReadResult {
            found: false,
            eof: true,
            record: None,
            rrn: None,
        }
    }
}

pub struct OpenFile {
    pub file: FileRef,
    pos: Position,
    /// The key used by the last SETLL/SETGT/CHAIN, for READE/READPE with no
    /// search argument.
    last_key: Option<Vec<String>>,
    /// The direction (forward) and key of the READE or READPE that read
    /// the last record, while the reads go on with them: one whose next
    /// record has another key then leaves the file on its last record.
    equal_run: Option<(bool, Vec<String>)>,
    /// The record the next UPDATE/DELETE acts on.
    current_rrn: Option<i64>,
    eof: bool,
    equal: bool,
    /// Opened for update (RPG file type U): reads lock the record found.
    pub update: bool,
    /// The record this open file holds locked, if any.
    locked: Option<i64>,
    /// What locks are taken on: the physical file (`LIB/FILE`), also when
    /// this is a logical file over it.
    lock_name: String,
    /// Input records are blocked (`with_blocking`): a READ fetches the
    /// next records with the one it reads.
    blocking: bool,
    /// The records fetched ahead, in order, for the next READs.
    block: std::collections::VecDeque<(Record, i64)>,
    /// The statements of this file's record operations, prepared once on
    /// its connection (`with_statement_cache`), or `None`.
    statements: Option<Statements>,
}

/// Statements prepared on one connection, by their SQL text. A record
/// operation's statement depends only on the file and the kind of
/// operation, so a file has few; PostgreSQL then parses and plans each
/// once instead of at every READ, CHAIN, WRITE or UPDATE. What a statement
/// returns does not change: each one still runs against the table as it
/// is when it runs.
///
/// A prepared statement fails where its SQL text would not in two cases
/// only, and neither can arise here:
/// - its result's types changed with the table (0A000): every column a
///   record operation returns is text (`FieldDef::read_expr`) and `rrn`
///   is bigint, whatever the table's columns are;
/// - it is used on another connection (26000): the RPG engine uses an open
///   file on the one connection its machine borrows for its whole run, and
///   drops the statements (`forget_statements`) when the run ends, before
///   the file is kept for the program's next call.
///
/// So no error is retried: an error is the one the SQL text gives.
#[derive(Default)]
struct Statements {
    /// The connection they were prepared on (its address): statements of
    /// another connection are never used.
    client: usize,
    by_sql: std::collections::HashMap<String, Statement>,
}

/// How many prepared statements an open file keeps; when it has that many
/// they are all dropped (and closed on the server) and prepared again as
/// needed.
const MAX_STATEMENTS: usize = 32;

/// How many records a blocked READ fetches at once.
const BLOCK_RECORDS: usize = 100;

/// Advisory lock class for record locks (a hash of the physical file
/// name is the first key, the relative record number the second).
const RECORD_LOCK_SQL: &str = "SELECT pg_advisory_lock(hashtext($1), ($2::bigint)::int)";
const RECORD_TRY_LOCK_SQL: &str = "SELECT pg_try_advisory_lock(hashtext($1), ($2::bigint)::int)";
const RECORD_UNLOCK_SQL: &str = "SELECT pg_advisory_unlock(hashtext($1), ($2::bigint)::int)";
/// A read that moves an update file's lock to another record: the record
/// locked before is released and the new one tried in one statement.
const RECORD_MOVE_LOCK_SQL: &str = "SELECT pg_advisory_unlock(hashtext($1), ($2::bigint)::int),
            pg_try_advisory_lock(hashtext($1), ($3::bigint)::int)";

/// Parameters with their types for `query_typed`/`execute_typed`: the
/// statement goes to the server in one round trip, as an unnamed
/// statement. `query` with SQL text prepares a statement first, a round
/// trip of its own, on every record operation.
fn as_text(params: &[String]) -> Vec<(&(dyn ToSql + Sync), Type)> {
    params
        .iter()
        .map(|s| (s as &(dyn ToSql + Sync), Type::TEXT))
        .collect()
}

/// The parameters of the record lock statements: the physical file's
/// name and the relative record number.
fn lock_params<'a>(name: &'a String, rrn: &'a i64) -> [(&'a (dyn ToSql + Sync), Type); 2] {
    [(name, Type::TEXT), (rrn, Type::INT8)]
}

/// The job holding a record lock, by its database session's
/// application_name (`runtime::job_session` sets it to the job's name).
async fn lock_holder(client: &Client, lock_name: &str, rrn: i64) -> Option<String> {
    let row = client
        .query_opt(
            "SELECT a.application_name FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid
             WHERE l.locktype = 'advisory' AND l.granted AND l.objsubid = 2
               AND l.classid = (hashtext($1)::bigint & 4294967295)::oid
               AND l.objid = ($2::bigint & 4294967295)::oid
               AND l.pid <> pg_backend_pid() LIMIT 1",
            &[&lock_name, &rrn],
        )
        .await
        .ok()??;
    let name: String = row.get(0);
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// The record locks on a physical file (DSPRCDLCK): record number, the
/// job's name (its session's application_name), and whether it holds
/// the lock (false: it waits for it), by record number.
pub async fn record_locks(client: &Client, lock_name: &str) -> Result<Vec<(i64, String, bool)>> {
    Ok(client
        .query(
            "SELECT l.objid::bigint, a.application_name, l.granted
               FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid
              WHERE l.locktype = 'advisory' AND l.objsubid = 2
                AND l.classid = (hashtext($1)::bigint & 4294967295)::oid
              ORDER BY 1, 3 DESC, 2",
            &[&lock_name],
        )
        .await?
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect())
}

enum Dir {
    Forward,
    Backward,
}

impl OpenFile {
    /// The relative record number of the record last read, positioned
    /// on or written (the file information data structure shows it).
    pub fn current_rrn(&self) -> Option<i64> {
        self.current_rrn
    }

    /// Back to a record (a change made again after its *BEFORE trigger
    /// programs).
    pub fn set_current_rrn(&mut self, rrn: Option<i64>) {
        self.block.clear();
        self.current_rrn = rrn;
    }

    pub fn new(file: FileRef) -> Self {
        OpenFile {
            file,
            pos: Position::Start,
            last_key: None,
            equal_run: None,
            current_rrn: None,
            eof: false,
            equal: false,
            update: false,
            locked: None,
            lock_name: String::new(),
            blocking: false,
            block: std::collections::VecDeque::new(),
            statements: None,
        }
    }

    /// Prepare the statements of record operations once and use them
    /// again (`Statements`), on the connection this open file was made
    /// with. Every result is text and the statements are dropped when the
    /// run that made them ends (`forget_statements`), so a prepared
    /// statement gives the same results and errors as one prepared at each
    /// operation, also inside a transaction block (a change with trigger
    /// programs).
    pub fn with_statement_cache(mut self) -> Self {
        self.statements = Some(Statements::default());
        self
    }

    /// Drop the prepared statements (closed on the server): the file's
    /// next operation may be on another connection.
    pub fn forget_statements(&mut self) {
        if let Some(cache) = self.statements.as_mut() {
            *cache = Statements::default();
        }
    }

    /// Run a record operation's statement, whose parameters are all text:
    /// prepared once when the file has the statement cache, else as an
    /// unnamed statement in one round trip.
    async fn run_text(
        &mut self,
        client: &Client,
        sql: &str,
        params: &[String],
    ) -> std::result::Result<Vec<Row>, tokio_postgres::Error> {
        let Some(cache) = self.statements.as_mut() else {
            return client.query_typed(sql, &as_text(params)).await;
        };
        // Another connection than the statements': they are dropped (a
        // live connection's address is its own; see `Statements`).
        let id = client as *const Client as usize;
        if cache.client != id {
            cache.by_sql.clear();
            cache.client = id;
        }
        let refs: Vec<&(dyn ToSql + Sync)> =
            params.iter().map(|s| s as &(dyn ToSql + Sync)).collect();
        let st = match cache.by_sql.get(sql) {
            Some(st) => st.clone(),
            None => {
                if cache.by_sql.len() >= MAX_STATEMENTS {
                    cache.by_sql.clear();
                }
                let types = vec![Type::TEXT; params.len()];
                let st = client.prepare_typed(sql, &types).await?;
                cache.by_sql.insert(sql.to_string(), st.clone());
                st
            }
        };
        client.query(&st, &refs).await
    }

    /// Block input records, as the RPG compiler does for an input-only
    /// file (ILE RPG Reference, BLOCK keyword): sequential READs get the
    /// records from a block fetched at once, so they do not see changes
    /// other jobs make to the records already in it. Any other operation
    /// on the file drops the block.
    pub fn with_blocking(mut self) -> Self {
        self.blocking = true;
        self
    }

    pub fn eof(&self) -> bool {
        self.eof
    }

    /// Open for update: reads lock records. `lock_name` names the physical
    /// file the records belong to.
    pub fn for_update(mut self, lock_name: String) -> Self {
        self.update = true;
        self.lock_name = lock_name;
        self
    }

    /// The record this open file holds locked.
    pub fn locked(&self) -> Option<i64> {
        self.locked
    }

    /// Record locks after a read (IBM i rules for a file opened for
    /// update): reading releases the record locked before, and the record
    /// read is locked, unless `lock` is false (the N extender). When another
    /// job holds it, the read waits (the session's lock_timeout, WAITRCD)
    /// and then fails with CPF5027; the record is read again once it is
    /// locked, so the program sees the other job's changes.
    pub async fn lock_after_read(
        &mut self,
        client: &Client,
        mut r: ReadResult,
        lock: bool,
        job_number: Option<i64>,
    ) -> Result<ReadResult> {
        let want = if self.update && lock && r.found {
            r.rrn
        } else {
            None
        };
        let Some(rrn) = want else {
            self.release(client).await?;
            return Ok(r);
        };
        if self.locked == Some(rrn) {
            return Ok(r);
        }
        let got: bool = match self.locked.take() {
            // One round trip for both, the common case of reading on
            // through a file opened for update.
            Some(before) => client
                .query_typed_one(
                    RECORD_MOVE_LOCK_SQL,
                    &[
                        (&self.lock_name, Type::TEXT),
                        (&before, Type::INT8),
                        (&rrn, Type::INT8),
                    ],
                )
                .await?
                .get(1),
            None => client
                .query_typed_one(RECORD_TRY_LOCK_SQL, &lock_params(&self.lock_name, &rrn))
                .await?
                .get(0),
        };
        if !got {
            // WRKACTJOB shows the job waiting for a lock (LCKW).
            let set = |a: &'static str| async move {
                if let Some(n) = job_number {
                    let _ = client
                        .execute(
                            "UPDATE as4tainr.jobs SET activity=$2 WHERE number=$1",
                            &[&n, &a],
                        )
                        .await;
                }
            };
            set("LCKW").await;
            let waited = client
                .execute_typed(RECORD_LOCK_SQL, &lock_params(&self.lock_name, &rrn))
                .await;
            set("RUN").await;
            if let Err(e) = waited {
                if e.code() == Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE) {
                    self.current_rrn = None;
                    let by = lock_holder(client, &self.lock_name, rrn)
                        .await
                        .map(|j| format!(" by job {j}"))
                        .unwrap_or_default();
                    bail!(
                        "CPF5027: Record {rrn} in file {} is in use{by}.",
                        self.lock_name
                    );
                }
                return Err(e.into());
            }
        }
        // The record as it is now that it is locked: another job may have
        // changed or deleted it since it was read, also when the lock came
        // at once (that job's UPDATE and release came between the read and
        // the lock); the old image would undo its change at UPDATE.
        match self
            .fetch_one(
                client,
                "t.rrn = CAST($1::text AS bigint)",
                "t.rrn",
                &[rrn.to_string()],
            )
            .await?
        {
            Some((rec, _)) => r.record = Some(rec),
            None => {
                client
                    .execute_typed(RECORD_UNLOCK_SQL, &lock_params(&self.lock_name, &rrn))
                    .await?;
                self.current_rrn = None;
                return Err(anyhow::Error::new(Vanished {
                    rrn,
                    file: self.lock_name.clone(),
                }));
            }
        }
        self.locked = Some(rrn);
        Ok(r)
    }

    /// A read of an update file, then its record locked (lock_after_read).
    /// A record another job deletes between the two is not there any more:
    /// a READ, READP, READE or READPE goes on to the next record and a
    /// CHAIN finds none, as they do when the record was deleted before the
    /// read began, so a read that races a delete ends as one or the other
    /// order of the two would. It used to end the program with CPF5013.
    /// Gives up, with CPF5013, after `MAX_VANISHED` such records in a row.
    /// Source: PUB400, IBM i 7.5, 2026-12-15 (tools/golden/delete-race.txt): a
    /// READ that waits for a record another job then deletes gets the next
    /// record, a READP the one before, and a CHAIN no record; by key
    /// (tools/golden/delete-race-key.txt), a READE the next record with the key
    /// or the end of file, a READPE the one before with the key.
    pub async fn read_locked(
        &mut self,
        client: &Client,
        op: ReadOp<'_>,
        lock: bool,
        job_number: Option<i64>,
    ) -> Result<ReadResult> {
        let mut last = None;
        for _ in 0..MAX_VANISHED {
            // A CHAIN that loses its record leaves the file where it was.
            let before = matches!(op, ReadOp::Chain(_)).then(|| self.pos.clone());
            let r = match op {
                ReadOp::Read => self.read(client).await?,
                ReadOp::ReadP => self.read_previous(client).await?,
                ReadOp::ReadE(k) => self.read_equal(client, k).await?,
                ReadOp::ReadPE(k) => self.read_previous_equal(client, k).await?,
                ReadOp::Chain(k) => self.chain(client, k).await?,
            };
            match self.lock_after_read(client, r, lock, job_number).await {
                Err(e) if e.downcast_ref::<Vanished>().is_some() => {
                    if let Some(before) = before {
                        // As a CHAIN that finds no record: the file stays
                        // where it was before the CHAIN.
                        self.pos = match before {
                            Position::Ended(under) => *under,
                            p => p,
                        };
                        self.current_rrn = None;
                        self.eof = false;
                        return Ok(ReadResult {
                            found: false,
                            eof: false,
                            record: None,
                            rrn: None,
                        });
                    }
                    last = Some(e);
                }
                other => return other,
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("CPF5013: records deleted by another job")))
    }

    /// Release the record lock this open file holds (UPDATE, DELETE,
    /// UNLOCK, close).
    pub async fn release(&mut self, client: &Client) -> Result<()> {
        if let Some(rrn) = self.locked.take() {
            client
                .execute_typed(RECORD_UNLOCK_SQL, &lock_params(&self.lock_name, &rrn))
                .await?;
        }
        Ok(())
    }

    /// %EQUAL after SETLL.
    pub fn equal(&self) -> bool {
        self.equal
    }

    fn field(&self, name: &str) -> Result<&FieldDef> {
        self.file
            .file
            .fields
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| {
                anyhow!(
                    "field {name} not in record format {}",
                    self.file.file.format
                )
            })
    }

    fn key_fields(&self) -> Result<Vec<&FieldDef>> {
        self.file.file.keys.iter().map(|k| self.field(k)).collect()
    }

    fn select_list(&self) -> String {
        let mut cols: Vec<String> = self
            .file
            .file
            .fields
            .iter()
            .map(|f| f.read_expr(&format!("t.{}", f.column())))
            .collect();
        cols.push("t.rrn".into());
        // Which null-capable fields are null, by name.
        let nulls: Vec<String> = self
            .file
            .file
            .fields
            .iter()
            .filter(|f| f.null_capable)
            .map(|f| {
                format!(
                    "CASE WHEN t.{} IS NULL THEN {} END",
                    f.column(),
                    crate::dds::quote(&f.name)
                )
            })
            .collect();
        if nulls.is_empty() {
            cols.push("''".into());
        } else {
            cols.push(format!("concat_ws(',', {})", nulls.join(", ")));
        }
        cols.join(", ")
    }

    fn row_to_record(&self, row: &Row) -> (Record, i64) {
        let mut rec = Record::new();
        let n = self.file.file.fields.len();
        for (i, f) in self.file.file.fields.iter().enumerate() {
            rec.insert(f.name.clone(), row.get::<_, String>(i));
        }
        let rrn: i64 = row.get(n);
        let nulls: String = row.get(n + 1);
        if !nulls.is_empty() {
            rec.insert(NULLS.to_string(), nulls);
        }
        (rec, rrn)
    }

    fn record_keys(&self, rec: &Record) -> Vec<String> {
        self.file
            .file
            .keys
            .iter()
            .map(|k| rec.get(k).cloned().unwrap_or_default())
            .collect()
    }

    /// Normalize a value for a field before it is bound as a parameter.
    fn normalize(f: &FieldDef, v: &str) -> String {
        // A character field holds any bytes, X'00' too (a record is bytes
        // on IBM i): PostgreSQL text cannot, so NUL is kept as
        // ebcdic::NUL_CHAR, which converts back to X'00'.
        f.to_db(&v.replace('\0', &crate::tn5250::ebcdic::NUL_CHAR.to_string()))
    }

    /// Build `(k1, ..., km) <op> (CAST($n AS t1), ...)` for a key prefix.
    fn key_cond(
        &self,
        prefix: &[String],
        op: &str,
        params: &mut Vec<String>,
        with_rrn: Option<i64>,
    ) -> Result<String> {
        let kf = self.key_fields()?;
        if prefix.len() > kf.len() {
            bail!(
                "{} key values given, file {} has {} key fields",
                prefix.len(),
                self.file.file.name,
                kf.len()
            );
        }
        let mut lhs = Vec::new();
        let mut rhs = Vec::new();
        let mut desc = Vec::new();
        for (f, v) in kf.iter().zip(prefix) {
            params.push(Self::normalize(f, v));
            lhs.push(format!("t.{}", f.column()));
            rhs.push(format!("CAST(${}::text AS {})", params.len(), f.sql_type()));
            desc.push(self.file.file.is_descending(&f.name));
        }
        if let Some(rrn) = with_rrn {
            params.push(rrn.to_string());
            lhs.push("t.rrn".into());
            rhs.push(format!("CAST(${}::text AS bigint)", params.len()));
            desc.push(false);
        }
        if op == "=" {
            let eq: Vec<String> = lhs
                .iter()
                .zip(&rhs)
                .map(|(l, r)| format!("{l} = {r}"))
                .collect();
            return Ok(format!("({})", eq.join(" AND ")));
        }
        if !desc.contains(&true) {
            return Ok(format!("({}) {op} ({})", lhs.join(", "), rhs.join(", ")));
        }
        // A descending key: compare in access path order field by field.
        // "after" (> or >=) means greater for ascending keys and smaller
        // for descending ones.
        let after = op.starts_with('>');
        let strict = op.len() == 1;
        let mut terms = Vec::new();
        for i in 0..lhs.len() {
            let mut t: Vec<String> = (0..i).map(|j| format!("{} = {}", lhs[j], rhs[j])).collect();
            let cmp = if after != desc[i] { ">" } else { "<" };
            t.push(format!("{} {cmp} {}", lhs[i], rhs[i]));
            terms.push(format!("({})", t.join(" AND ")));
        }
        if !strict {
            let eq: Vec<String> = lhs
                .iter()
                .zip(&rhs)
                .map(|(l, r)| format!("{l} = {r}"))
                .collect();
            terms.push(format!("({})", eq.join(" AND ")));
        }
        Ok(format!("({})", terms.join(" OR ")))
    }

    fn order_by(&self, dir: &Dir) -> String {
        let forward = matches!(dir, Dir::Forward);
        let d = |descending: bool| if forward != descending { "ASC" } else { "DESC" };
        let mut cols: Vec<String> = self
            .file
            .file
            .keys
            .iter()
            .map(|k| {
                let col = self
                    .file
                    .file
                    .fields
                    .iter()
                    .find(|f| &f.name == k)
                    .map(|f| f.column())
                    .unwrap_or_else(|| ident(k));
                format!("t.{col} {}", d(self.file.file.is_descending(k)))
            })
            .collect();
        cols.push(format!("t.rrn {}", d(false)));
        cols.join(", ")
    }

    /// Condition selecting the records after (or before) the current position.
    fn position_cond(&self, dir: &Dir, params: &mut Vec<String>) -> Result<Option<String>> {
        let keyed = !self.file.file.keys.is_empty();
        Ok(match (&self.pos, dir) {
            (Position::Start, Dir::Forward) | (Position::End, Dir::Backward) => Some("TRUE".into()),
            (Position::Start, Dir::Backward)
            | (Position::End, Dir::Forward)
            | (Position::Ended(_), _) => None,
            (Position::BeforeKey(p), Dir::Forward) => Some(self.key_cond(p, ">=", params, None)?),
            (Position::BeforeKey(p), Dir::Backward) => Some(self.key_cond(p, "<", params, None)?),
            (Position::AfterKey(p), Dir::Forward) => Some(self.key_cond(p, ">", params, None)?),
            (Position::AfterKey(p), Dir::Backward) => Some(self.key_cond(p, "<=", params, None)?),
            (Position::AtRecord { keys, rrn }, d) => {
                let op = if matches!(d, Dir::Forward) { ">" } else { "<" };
                if keyed {
                    Some(self.key_cond(keys, op, params, Some(*rrn))?)
                } else {
                    params.push(rrn.to_string());
                    Some(format!(
                        "t.rrn {op} CAST(${}::text AS bigint)",
                        params.len()
                    ))
                }
            }
        })
    }

    async fn fetch_one(
        &mut self,
        client: &Client,
        where_: &str,
        order: &str,
        params: &[String],
    ) -> Result<Option<(Record, i64)>> {
        let sql = format!(
            // Every column is qualified with `t.`: an unqualified ORDER BY
            // name binds to the *output* column (`ordno::text`) and sorts
            // numeric keys as text ("10" before "9").
            "SELECT {} FROM {} AS t WHERE {where_} ORDER BY {order} LIMIT 1",
            self.select_list(),
            self.file.table()
        );
        let rows = self.run_text(client, &sql, params).await?;
        Ok(rows.first().map(|r| self.row_to_record(r)))
    }

    /// A read's outcome: on the record found, or end of file
    /// (`Position::Ended`: no read goes on until the file is positioned
    /// again), with the file at `under` beneath it.
    fn land(&mut self, found: Option<(Record, i64)>, under: Position) -> ReadResult {
        match found {
            Some((rec, rrn)) => {
                self.pos = Position::AtRecord {
                    keys: self.record_keys(&rec),
                    rrn,
                };
                self.current_rrn = Some(rrn);
                self.eof = false;
                ReadResult {
                    found: true,
                    eof: false,
                    record: Some(rec),
                    rrn: Some(rrn),
                }
            }
            None => {
                self.pos = Position::Ended(Box::new(under));
                self.current_rrn = None;
                self.eof = true;
                ReadResult::none()
            }
        }
    }

    async fn read_dir(
        &mut self,
        client: &Client,
        dir: Dir,
        equal_key: Option<Vec<String>>,
    ) -> Result<ReadResult> {
        let mut params = Vec::new();
        let Some(pos) = self.position_cond(&dir, &mut params)? else {
            self.eof = true;
            self.current_rrn = None;
            return Ok(ReadResult::none());
        };
        let order = self.order_by(&dir);
        let forward = matches!(dir, Dir::Forward);
        if let Some(k) = &equal_key {
            return self
                .read_equal_dir(client, forward, k, &pos, &order, params)
                .await;
        }
        self.equal_run = None;
        let where_ = pos;
        let row = self.fetch_one(client, &where_, &order, &params).await?;
        // Where the file is under an end of file: past the last record
        // read.
        let under = if forward {
            Position::End
        } else {
            Position::Start
        };
        Ok(self.land(row, under))
    }

    /// READE and READPE: the next record (or the one before), when its key
    /// is the search argument; else end of file (ILE RPG Reference, "READE
    /// (Read Equal Key)", IBM i 7.5,
    /// https://www.ibm.com/docs/en/ssw_ibm_i_75/rzasd/zzreade.htm, read
    /// 2026-12-12: READE "retrieves the next sequential record [...] if the
    /// key of the record matches the search argument"; else "an EOF
    /// condition occurs, and the record is not returned to the program"). A
    /// record further on with that key is not looked for, and the record
    /// whose key differs is passed: a read after a CHAIN that finds no
    /// record goes on after it. Following READEs (or READPEs) of the same
    /// key that read records leave the file on the last one instead. No
    /// record left: the file stays on the last record read. PUB400, IBM i
    /// 7.5, 2026-12-12 (tools/golden/native240 n240_re: just opened, READE
    /// of key 2 with 1 1 next is end of file, then CHAIN 0 and READ read
    /// 1 2; after READEs of key 1 reached 2 1, CHAIN 0 and READ read 2 1).
    async fn read_equal_dir(
        &mut self,
        client: &Client,
        forward: bool,
        key: &[String],
        pos: &str,
        order: &str,
        mut params: Vec<String>,
    ) -> Result<ReadResult> {
        let eq = self.key_cond(key, "=", &mut params, None)?;
        let sql = format!(
            "SELECT {}, coalesce({eq}, false) FROM {} AS t WHERE {pos} ORDER BY {order} LIMIT 1",
            self.select_list(),
            self.file.table()
        );
        let rows = self.run_text(client, &sql, &params).await?;
        let run = std::mem::take(&mut self.equal_run);
        let Some(row) = rows.first() else {
            return Ok(self.land(None, self.pos.clone()));
        };
        let matches: bool = row.get(self.file.file.fields.len() + 2);
        let (rec, rrn) = self.row_to_record(row);
        if matches {
            self.equal_run = Some((forward, key.to_vec()));
            return Ok(self.land(Some((rec, rrn)), Position::Start));
        }
        let under = if run.as_ref().is_some_and(|(f, k)| *f == forward && k == key) {
            self.pos.clone()
        } else {
            Position::AtRecord {
                keys: self.record_keys(&rec),
                rrn,
            }
        };
        Ok(self.land(None, under))
    }

    // ---- positioning --------------------------------------------------

    /// SETLL. An empty key means *LOVAL. Returns %EQUAL.
    pub async fn setll(&mut self, client: &Client, key: &[String]) -> Result<bool> {
        self.equal_run = None;
        self.block.clear();
        self.current_rrn = None;
        self.eof = false;
        if key.is_empty() {
            self.pos = Position::Start;
            self.last_key = None;
            self.equal = false;
            return Ok(false);
        }
        let mut params = Vec::new();
        let cond = self.key_cond(key, "=", &mut params, None)?;
        self.equal = self
            .fetch_one(client, &cond, "t.rrn", &params)
            .await?
            .is_some();
        self.pos = Position::BeforeKey(key.to_vec());
        self.last_key = Some(key.to_vec());
        Ok(self.equal)
    }

    /// SETGT. An empty key means *HIVAL.
    pub async fn setgt(&mut self, _client: &Client, key: &[String]) -> Result<bool> {
        self.equal_run = None;
        self.block.clear();
        self.current_rrn = None;
        self.eof = false;
        self.equal = false;
        if key.is_empty() {
            self.pos = Position::End;
            self.last_key = None;
            return Ok(false);
        }
        self.pos = Position::AfterKey(key.to_vec());
        self.last_key = Some(key.to_vec());
        Ok(false)
    }

    // ---- reads ----------------------------------------------------------

    pub async fn chain(&mut self, client: &Client, key: &[String]) -> Result<ReadResult> {
        self.equal_run = None;
        self.block.clear();
        if key.is_empty() {
            bail!("CHAIN needs a search argument");
        }
        let mut params = Vec::new();
        let cond = self.key_cond(key, "=", &mut params, None)?;
        let order = self.order_by(&Dir::Forward);
        let row = self.fetch_one(client, &cond, &order, &params).await?;
        self.last_key = Some(key.to_vec());
        let r = match row {
            Some(found) => self.land(Some(found), Position::Start),
            None => {
                // Not found: no current record, and the file stays where
                // it was (under an end of file, where the file is beneath
                // it), so a read goes on from there. ILE RPG says the file
                // must be positioned again first ("CHAIN (Random Retrieval
                // from a File)", IBM i 7.5,
                // https://www.ibm.com/docs/en/ssw_ibm_i_75/rzasd/zzchain.htm,
                // read 2026-12-12); a read without it goes on from where
                // the file was, not from the key (PUB400, IBM i 7.5,
                // 2026-12-12, tools/golden/native238 n238_rd case F,
                // native239 n239_ch, native240 n240_re: on 3 1, CHAIN 0 then
                // READ is end of file; just opened, CHAIN 0 then READ reads
                // 1 1).
                if let Position::Ended(under) = &self.pos {
                    self.pos = (**under).clone();
                }
                self.current_rrn = None;
                ReadResult {
                    found: false,
                    eof: false,
                    record: None,
                    rrn: None,
                }
            }
        };
        // CHAIN does not set %EOF.
        self.eof = false;
        Ok(ReadResult { eof: false, ..r })
    }

    pub async fn read(&mut self, client: &Client) -> Result<ReadResult> {
        self.equal_run = None;
        if !self.blocking {
            return self.read_dir(client, Dir::Forward, None).await;
        }
        if let Some(next) = self.block.pop_front() {
            return Ok(self.land(Some(next), Position::End));
        }
        let mut params = Vec::new();
        let Some(where_) = self.position_cond(&Dir::Forward, &mut params)? else {
            self.eof = true;
            self.current_rrn = None;
            return Ok(ReadResult::none());
        };
        let sql = format!(
            "SELECT {} FROM {} AS t WHERE {where_} ORDER BY {} LIMIT {BLOCK_RECORDS}",
            self.select_list(),
            self.file.table(),
            self.order_by(&Dir::Forward)
        );
        let rows = self.run_text(client, &sql, &params).await?;
        let mut rows = rows.iter().map(|r| self.row_to_record(r));
        let first = rows.next();
        self.block = rows.collect();
        Ok(self.land(first, Position::End))
    }

    pub async fn read_previous(&mut self, client: &Client) -> Result<ReadResult> {
        self.block.clear();
        self.read_dir(client, Dir::Backward, None).await
    }

    /// READE. With no key, uses the key of the last SETLL/SETGT/CHAIN.
    pub async fn read_equal(
        &mut self,
        client: &Client,
        key: Option<&[String]>,
    ) -> Result<ReadResult> {
        self.block.clear();
        let key = self.equal_key(key)?;
        self.read_dir(client, Dir::Forward, Some(key)).await
    }

    pub async fn read_previous_equal(
        &mut self,
        client: &Client,
        key: Option<&[String]>,
    ) -> Result<ReadResult> {
        self.block.clear();
        let key = self.equal_key(key)?;
        self.read_dir(client, Dir::Backward, Some(key)).await
    }

    fn equal_key(&mut self, key: Option<&[String]>) -> Result<Vec<String>> {
        match key {
            Some(k) if !k.is_empty() => {
                self.last_key = Some(k.to_vec());
                Ok(k.to_vec())
            }
            _ => self.last_key.clone().ok_or_else(|| {
                anyhow!("READE/READPE without a key needs a prior SETLL, SETGT or CHAIN")
            }),
        }
    }

    // ---- writes -----------------------------------------------------------

    fn values_for(&self, rec: &Record, params: &mut Vec<String>) -> Result<Vec<(String, String)>> {
        self.not_a_view()?;
        for k in rec.keys().filter(|k| k.as_str() != NULLS) {
            self.field(k)?;
        }
        let mut out = Vec::new();
        let nulls = null_fields(rec);
        for f in &self.file.file.fields {
            // GENERATED ALWAYS: the database gives the value; the one in
            // the record is not used.
            if f.identity.as_ref().is_some_and(|i| i.always) {
                continue;
            }
            if nulls.contains(&f.name) {
                if !f.null_capable {
                    bail!(
                        "field {} of file {} is not null-capable",
                        f.name,
                        self.file.file.name
                    );
                }
                out.push((f.column(), "NULL".into()));
                continue;
            }
            if let Some(v) = rec.get(&f.name) {
                params.push(Self::normalize(f, v));
                out.push((
                    f.column(),
                    format!("CAST(${}::text AS {})", params.len(), f.sql_type()),
                ));
            }
        }
        Ok(out)
    }

    pub async fn write(&mut self, client: &Client, rec: &Record) -> Result<i64> {
        self.block.clear();
        let mut params = Vec::new();
        let vals = self.values_for(rec, &mut params)?;
        let sql = if vals.is_empty() {
            format!(
                "INSERT INTO {} DEFAULT VALUES RETURNING rrn",
                self.file.table()
            )
        } else {
            let (cols, exprs): (Vec<_>, Vec<_>) = vals.into_iter().unzip();
            format!(
                "INSERT INTO {} ({}) VALUES ({}) RETURNING rrn",
                self.file.table(),
                cols.join(", "),
                exprs.join(", ")
            )
        };
        let rows = self
            .run_text(client, &sql, &params)
            .await
            .map_err(map_db_error)?;
        let row = rows
            .first()
            .ok_or_else(|| anyhow!("INSERT into {} returned no row", self.file.file.name))?;
        Ok(row.get(0))
    }

    fn require_current(&self, op: &str) -> Result<i64> {
        self.current_rrn.ok_or_else(|| {
            anyhow!(
                "CPF5013: {op} on file {} requires a prior successful read",
                self.file.file.name
            )
        })
    }

    pub async fn update(&mut self, client: &Client, rec: &Record) -> Result<()> {
        self.block.clear();
        let rrn = self.require_current("UPDATE")?;
        let mut params = Vec::new();
        let vals = self.values_for(rec, &mut params)?;
        if vals.is_empty() {
            return Ok(());
        }
        let sets: Vec<String> = vals
            .into_iter()
            .map(|(c, e)| format!("{c} = {e}"))
            .collect();
        params.push(rrn.to_string());
        let sql = format!(
            "UPDATE {} SET {} WHERE rrn = CAST(${}::text AS bigint)",
            self.file.table(),
            sets.join(", "),
            params.len()
        );
        // UPDATE ... RETURNING: the rows returned are the rows changed.
        let sql = format!("{sql} RETURNING rrn");
        let n = self
            .run_text(client, &sql, &params)
            .await
            .map_err(map_db_error)?
            .len();
        if n == 0 {
            bail!(
                "CPF5013: record {rrn} of file {} no longer exists",
                self.file.file.name
            );
        }
        // An update can change key values; stay on the same record.
        let keys = self.record_keys_after_update(rec);
        if let Some(keys) = keys {
            self.pos = Position::AtRecord { keys, rrn };
        }
        Ok(())
    }

    fn record_keys_after_update(&self, rec: &Record) -> Option<Vec<String>> {
        match &self.pos {
            Position::AtRecord { keys, .. } => Some(
                self.file
                    .file
                    .keys
                    .iter()
                    .zip(keys)
                    .map(|(k, old)| rec.get(k).cloned().unwrap_or_else(|| old.clone()))
                    .collect(),
            ),
            _ => None,
        }
    }

    /// Records are changed through physical and logical files; changing
    /// them through an SQL view is not supported yet.
    fn not_a_view(&self) -> Result<()> {
        if self.file.file.view.is_some() {
            bail!(
                "File {} is an SQL view; changing records through it is not supported yet.",
                self.file.file.name
            );
        }
        Ok(())
    }

    pub async fn delete(&mut self, client: &Client) -> Result<()> {
        self.block.clear();
        self.not_a_view()?;
        let rrn = self.require_current("DELETE")?;
        let n = client
            .execute_typed(
                &format!("DELETE FROM {} WHERE rrn = $1", self.file.table()),
                &[(&rrn, Type::INT8)],
            )
            .await?;
        if n == 0 {
            bail!(
                "CPF5013: record {rrn} of file {} no longer exists",
                self.file.file.name
            );
        }
        // Position stays where the deleted record was, so READ continues
        // with the next one.
        self.current_rrn = None;
        Ok(())
    }
}

fn map_db_error(e: tokio_postgres::Error) -> anyhow::Error {
    if let Some(db) = e.as_db_error() {
        return match db.code().code() {
            "23505" => anyhow!("CPF5026: duplicate key on a UNIQUE file"),
            "23514" => {
                anyhow!("CPF502F: the record does not satisfy a check constraint of the file")
            }
            "23503" => anyhow!(
                "CPF502D: referential constraint violation: {}",
                db.message()
            ),
            "22003" => anyhow!(
                "RNX0103: value does not fit the numeric field ({})",
                db.message()
            ),
            "22P02" => anyhow!("RNX0105: value is not a valid number ({})", db.message()),
            _ => anyhow!("database error {}: {}", db.code().code(), db.message()),
        };
    }
    anyhow!(e)
}
