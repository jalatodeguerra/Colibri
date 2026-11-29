//! The Rust side of the `sqlite` package: a thin layer over `rusqlite` (with SQLite compiled in,
//! so no system library is needed). `lib.colibri` builds the API people use on top of it.
//!
//! The boundary is kept to numbers, text and bytes: a statement's parameters are gathered in a
//! `Params` object, a query's answer is a `Rows` object, and a failure is the text
//! `CODE<US>MESSAGE` (`<US>` is the character U+001F), which the Colibri side turns into its
//! `Error`.

use colibri_runtime as colibri;
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, OpenFlags};

const SEP: char = '\u{1f}';

/// A failure as the text the Colibri side parses: the extended result code, then the message.
fn failure(error: rusqlite::Error) -> String {
    let (code, message) = match &error {
        rusqlite::Error::SqliteFailure(e, text) => (
            e.extended_code,
            text.clone().unwrap_or_else(|| error.to_string()),
        ),
        rusqlite::Error::SqlInputError { error: e, msg, .. } => (e.extended_code, msg.clone()),
        // Not SQLite's own: a parameter that is not in the statement, a count that is wrong.
        other => (rusqlite::ffi::SQLITE_MISUSE, other.to_string()),
    };
    format!("{code}{SEP}{message}")
}

fn misuse(message: &str) -> String {
    format!("{}{SEP}{message}", rusqlite::ffi::SQLITE_MISUSE)
}

const CLOSED: &str = "the database is closed";

/// The values to bind to the `?` (or named) parameters of a statement, in order.
#[colibri::export]
pub struct Params {
    items: Vec<(Option<String>, Value)>,
}

#[colibri::export]
impl Params {
    pub fn new() -> Params {
        Params { items: Vec::new() }
    }

    pub fn len(&self) -> i64 {
        self.items.len() as i64
    }

    /// Names the parameter that was added last (`:name`, `@name`, `$name`, or a bare `name`).
    pub fn name_last(&mut self, name: String) {
        if let Some(last) = self.items.last_mut() {
            last.0 = Some(name);
        }
    }

    pub fn push_null(&mut self) {
        self.items.push((None, Value::Null));
    }

    pub fn push_int(&mut self, value: i64) {
        self.items.push((None, Value::Integer(value)));
    }

    /// NaN is refused: SQLite would store it as NULL without a word.
    pub fn push_float(&mut self, value: f64) -> Result<(), String> {
        if value.is_nan() {
            return Err(format!(
                "{}{SEP}NaN cannot be stored: SQLite would turn it into NULL",
                rusqlite::ffi::SQLITE_RANGE
            ));
        }
        self.items.push((None, Value::Real(value)));
        Ok(())
    }

    pub fn push_text(&mut self, value: String) {
        self.items.push((None, Value::Text(value)));
    }

    pub fn push_blob(&mut self, value: colibri::Bytes) {
        self.items.push((None, Value::Blob(value.0)));
    }
}

/// What a statement answered: the column names, the rows (every value is NULL, an integer, a
/// float, text or a blob), and how many rows the statement changed.
#[colibri::export]
pub struct Rows {
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
    changed: i64,
}

impl Rows {
    fn cell(&self, row: i64, col: i64) -> &Value {
        let r = &self.rows[usize::try_from(row).expect("a row index is not negative")];
        &r[usize::try_from(col).expect("a column index is not negative")]
    }
}

#[colibri::export]
impl Rows {
    pub fn column_count(&self) -> i64 {
        self.columns.len() as i64
    }

    pub fn column_name(&self, col: i64) -> String {
        self.columns[usize::try_from(col).expect("a column index is not negative")].clone()
    }

    pub fn row_count(&self) -> i64 {
        self.rows.len() as i64
    }

    pub fn changed(&self) -> i64 {
        self.changed
    }

    /// 0 NULL, 1 integer, 2 float, 3 text, 4 blob.
    pub fn kind(&self, row: i64, col: i64) -> i64 {
        match self.cell(row, col) {
            Value::Null => 0,
            Value::Integer(_) => 1,
            Value::Real(_) => 2,
            Value::Text(_) => 3,
            Value::Blob(_) => 4,
        }
    }

    pub fn int(&self, row: i64, col: i64) -> i64 {
        match self.cell(row, col) {
            Value::Integer(i) => *i,
            _ => 0,
        }
    }

    pub fn float(&self, row: i64, col: i64) -> f64 {
        match self.cell(row, col) {
            Value::Real(f) => *f,
            Value::Integer(i) => *i as f64,
            _ => 0.0,
        }
    }

    pub fn text(&self, row: i64, col: i64) -> String {
        match self.cell(row, col) {
            Value::Text(s) => s.clone(),
            _ => String::new(),
        }
    }

    pub fn blob(&self, row: i64, col: i64) -> colibri::Bytes {
        match self.cell(row, col) {
            Value::Blob(b) => colibri::Bytes(b.clone()),
            _ => colibri::Bytes(Vec::new()),
        }
    }
}

/// An open database connection.
#[colibri::export]
pub struct Database {
    conn: Option<Connection>,
}

impl Database {
    fn conn(&self) -> Result<&Connection, String> {
        self.conn.as_ref().ok_or_else(|| misuse(CLOSED))
    }
}

fn wrap(conn: Connection) -> Result<Database, String> {
    conn.set_prepared_statement_cache_capacity(64);
    // Foreign keys are off by default in SQLite, which surprises people; the package turns them on.
    conn.execute_batch("PRAGMA foreign_keys = ON")
        .map_err(failure)?;
    Ok(Database { conn: Some(conn) })
}

/// Opens (creating it when needed) the database file `path`. Needs the `fs` capability.
fn open_file(path: &str) -> Result<Database, String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    wrap(Connection::open_with_flags(path, flags).map_err(failure)?)
}

fn open_memory() -> Result<Database, String> {
    wrap(Connection::open_in_memory().map_err(failure)?)
}

#[colibri::export]
impl Database {
    /// Runs one or more statements separated by `;`, with no parameters and no answer.
    pub fn exec_batch(&self, sql: &str) -> Result<(), String> {
        self.conn()?.execute_batch(sql).map_err(failure)
    }

    /// Runs one statement with its parameters. The statement is prepared once and kept (the
    /// connection caches the last 64), so running the same text again is cheap.
    ///
    /// At most `limit` rows are read (a negative `limit` reads them all).
    pub fn run(&self, sql: &str, params: &Params, limit: i64) -> Result<Rows, String> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare_cached(sql).map_err(failure)?;
        let wanted = stmt.parameter_count();
        for (i, (name, value)) in params.items.iter().enumerate() {
            let index = match name {
                None => i + 1,
                Some(name) => find_parameter(&stmt, name)
                    .ok_or_else(|| misuse(&format!("the statement has no parameter `{name}`")))?,
            };
            if index > wanted {
                return Err(misuse(&format!(
                    "{} values were given for a statement with {wanted} parameters",
                    params.items.len()
                )));
            }
            stmt.raw_bind_parameter(index, value).map_err(failure)?;
        }
        if params.items.iter().all(|(n, _)| n.is_none()) && params.items.len() < wanted {
            return Err(misuse(&format!(
                "{} values were given for a statement with {wanted} parameters",
                params.items.len()
            )));
        }
        let columns: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
        let mut rows = Vec::new();
        {
            let mut cursor = stmt.raw_query();
            while limit < 0 || (rows.len() as i64) < limit {
                let Some(row) = cursor.next().map_err(failure)? else {
                    break;
                };
                let mut cells = Vec::with_capacity(columns.len());
                for i in 0..columns.len() {
                    let cell = match row.get_ref(i).map_err(failure)? {
                        ValueRef::Null => Value::Null,
                        ValueRef::Integer(i) => Value::Integer(i),
                        ValueRef::Real(f) => Value::Real(f),
                        ValueRef::Text(t) => match std::str::from_utf8(t) {
                            Ok(text) => Value::Text(text.to_string()),
                            Err(_) => {
                                return Err(format!(
                                    "{}{SEP}column {i} holds text that is not valid UTF-8; read it as a blob with CAST(.. AS BLOB)",
                                    rusqlite::ffi::SQLITE_MISMATCH
                                ));
                            }
                        },
                        ValueRef::Blob(b) => Value::Blob(b.to_vec()),
                    };
                    cells.push(cell);
                }
                rows.push(cells);
            }
        }
        Ok(Rows {
            columns,
            rows,
            // Only the statement's own rows: not what triggers or cascades changed.
            changed: if stmt.readonly() {
                0
            } else {
                conn.changes() as i64
            },
        })
    }

    /// The parameters of the statement in order: the name with its sign (`:age`), or an empty
    /// text for a `?`. Preparing it also finds out whether it is valid.
    pub fn parameter_names(&self, sql: &str) -> Result<Vec<String>, String> {
        let stmt = self.conn()?.prepare_cached(sql).map_err(failure)?;
        Ok((1..=stmt.parameter_count())
            .map(|i| stmt.parameter_name(i).unwrap_or("").to_string())
            .collect())
    }

    pub fn last_insert_id(&self) -> Result<i64, String> {
        Ok(self.conn()?.last_insert_rowid())
    }

    /// Whether a transaction is open (`BEGIN` without its `COMMIT` or `ROLLBACK`).
    pub fn in_transaction(&self) -> Result<bool, String> {
        Ok(!self.conn()?.is_autocommit())
    }

    pub fn is_open(&self) -> bool {
        self.conn.is_some()
    }

    /// Closes the connection. Closing twice is fine.
    pub fn close(&mut self) -> Result<(), String> {
        match self.conn.take() {
            None => Ok(()),
            Some(conn) => conn.close().map_err(|(_, e)| failure(e)),
        }
    }
}

/// The index of a named parameter; `name` may leave out the `:`, `@` or `$`.
fn find_parameter(stmt: &rusqlite::Statement<'_>, name: &str) -> Option<usize> {
    if name.starts_with([':', '@', '$']) {
        return stmt.parameter_index(name).ok().flatten();
    }
    [':', '@', '$']
        .iter()
        .find_map(|p| stmt.parameter_index(&format!("{p}{name}")).ok().flatten())
}

/// The version of the SQLite that is compiled in.
#[colibri::export]
pub fn version() -> String {
    rusqlite::version().to_string()
}

#[colibri::module]
fn sqlite_native(m: &mut colibri::Module<'_>) -> Result<(), colibri::Error> {
    m.add_class::<Params>()?;
    m.add_class::<Rows>()?;
    m.add_class::<Database>()?;
    m.add_fn(version::export)?;
    m.register_fn_named("open_memory", [], open_memory)?;
    // Only this function reaches the file system, so only it needs the capability.
    m.register_fn_named("open_file", ["path"], |path: String| open_file(&path))?
        .requires(colibri::Cap::Fs);
    Ok(())
}
