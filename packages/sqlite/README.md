# sqlite

SQLite for Colibri, as a package. The database engine is compiled into your program (the Rust crate
`rusqlite` with its bundled SQLite), so nothing has to be installed on the machine, on any system,
and a program built with `colibri build` is still one executable.

It is also a worked example of a package with Rust bindings: `native/` is a small Rust crate, and
`lib.colibri` is the Colibri API built on top of it. The guide page
[Rust bindings](../../guide/rust-bindings.md) explains the mechanism.

```colibri
import sqlite

fn main() -> Result[()] {
    let db = sqlite.open_memory()?
    db.exec_batch("create table pets (id integer primary key, name text not null, age integer)")?
    db.execute("insert into pets (name, age) values (?, ?)", [.Str("Mochi"), .Int(3)])?
    for row in db.query("select name, age from pets where age > ?", [.Int(2)])? {
        print("{row.get_str("name")?} is {row.get_int("age")?}")
    }
    return ok(())
}
```

## Using it

You need Rust (https://rustup.rs) to build the project runner the first time (a few minutes, then
cached); a program you `colibri build` needs nothing where it runs. A package with Rust bindings
is described in [Rust bindings](../../guide/rust-bindings.md).

Put a copy of this folder next to your project (a git submodule, a subtree or a plain copy) and
depend on it by path:

```toml
[package]
name = "pets"

[dependencies]
sqlite = { path = "vendor/sqlite" }
```

```console
$ colibri run          # builds the runner, with SQLite inside, the first time
$ colibri build -o pets
```

Commit the `colibri.rust.lock` that `colibri` writes next to your manifest. (`example/` here is
exactly such a project; it depends on this folder with `path = ".."`.)

A `git` dependency works too, since it can name a folder of the repository with `dir`. The root
package names this one in `allow-rust` (the guide's
[packages](../../guide/packages.md#dependencies-from-git) page says what that is):

```toml
[package]
name = "pets"
allow-rust = ["sqlite"]

[dependencies]
sqlite = { git = "https://github.com/jalatodeguerra/Colibri", dir = "packages/sqlite" }
```

## Capabilities

`sqlite.open(path)` opens (and creates) a file, so the package needs the `fs` capability, which
`colibri` grants. A program that embeds Colibri and does not grant `fs` cannot load the package at
all, even to use `open_memory`.

## The API

Everything that can fail gives a `Result[T, sqlite.DbError]`. `DbError` has `code` (SQLite's
extended result code), `kind` (`Sql`, `Perm`, `Abort`, `Busy`, `Locked`, `ReadOnly`, `Interrupt`,
`IoErr`, `Full`, `CantOpen`, `Corrupt`, `Constraint`, `Mismatch`, `Range`, `Misuse` or `Other`),
and `message`; `e.is_constraint()` asks about the most common case. `?` turns it into a plain
`Result[T]` error, and `e.is[sqlite.DbError]()` and `e.as[sqlite.DbError]()` find the `DbError`
again. (The type is not called `Error`, as in `fs.Error`, because `Error` is the language's own
type and a package cannot declare another one with that name.)

| Function | What it does |
|----------|--------------|
| `sqlite.open(path)` | opens, or creates, a database file |
| `sqlite.open_memory()` | a database in memory |
| `sqlite.version()` | the SQLite version inside |
| `db.exec_batch(sql)` | runs several statements (`;` separated), no parameters: schemas, pragmas |
| `db.execute(sql, params = [])` | runs one statement; gives the number of rows changed |
| `db.query(sql, params = [])` | gives a `List[Row]` |
| `db.query_one(sql, params = [])` | gives the first `Row?` |
| `db.execute_named(sql, {":id": .Int(1)})`, `db.query_named(..)` | named parameters (`:id`, `@id`, `$id`; the sign may be left out) |
| `db.prepare(sql)` | a `Statement` |
| `db.begin()`, `commit()`, `rollback()`, `in_transaction()` | transactions by hand |
| `db.transaction(fn)` | runs `fn(db)` in a transaction: commits on `ok`, rolls back on `err` and on a panic |
| `db.last_insert_id()` | the rowid of the last insert |
| `db.close()` | closes; a second close is fine, any other use then is an error |

**Values.** Parameters are a list of `sqlite.Value`: `.Null`, `.Int(n)`, `.Float(x)`, `.Str(s)`,
`.Bytes(b)`. The values go to the `?` marks in order. Pass values as parameters, and never paste
them into the SQL text: `"... where name = '" + name + "'"` is how SQL injection happens, and a
parameter cannot be mistaken for SQL.

**Rows.** A row reads a column by name or by position (from 0). `get_int`, `get_float`, `get_str`
and `get_bytes` take the name; `get_int_at(0)` and the others take the position. A NULL, or a
value of another type, is an error (`Mismatch`); an integer may be read as a float and nothing else
converts. `get_opt_int`, `get_opt_float`, `get_opt_str` and `get_opt_bytes` give `none` for NULL
instead. `row.value(name)` gives a `sqlite.Value` of whatever type the column holds, `row.values()`
all of them, `row.columns()` the names, `row.is_null(name)` asks.

A read by name looks the name up among the columns on each call (about 2 microseconds with a
handful of columns). That does not matter for a page of rows, but in a loop over many rows read by
position instead: `get_int_at(0)` and the other `get_*_at` methods skip the lookup.

**Prepared statements.** `let s = db.prepare("insert into t (a, b) values (?, ?)")?` compiles the
statement once (a bad statement fails here). `s.bind(1, .Int(5))?` (positions start at 1, as in
SQLite), `s.bind_named(":a", ..)?` and `s.bind_all([..])?` set the values, which stay until changed.
Then `s.execute()?` or `s.query()?`, or walk the rows: `while s.step()? { let row = s.row()? ... }`.
`s.reset()` starts over. Statements are also cached by the connection (the last 64), so running the
same SQL text again does not compile it again. The rows of a statement are gathered when it runs,
so a very large answer is held in memory.

```colibri
import sqlite

fn main() -> Result[()] {
    let db = sqlite.open_memory()?
    db.exec_batch("create table t (n integer)")?
    let add = db.prepare("insert into t (n) values (?)")?
    for n in 1..4 {
        add.bind(1, .Int(n))?
        add.execute()?
    }
    // Both updates happen, or neither does.
    db.transaction(fn(tx) -> Result[(), sqlite.DbError] {
        tx.execute("update t set n = n * 10")?
        tx.execute("delete from t where n > ?", [.Int(20)])?
        return ok(())
    })?
    let total = db.query_one("select sum(n) as total from t")?.expect("a row")
    print(total.get_int("total")?)
    return ok(())
}
```

```output
30
```

SQLite behaviour worth knowing: foreign keys are switched on for each connection (SQLite's own
default is off); a column has a type affinity, not a strict type, so the value you read back is
what SQLite stored; a NaN is refused (SQLite would store it as NULL), and text in the file that is not valid UTF-8
is an error (select `cast(col as blob)` to read it as bytes).

**Threads and coroutines.** A `Database`, a `Statement` and a `Row` cannot be sent to a thread
task: the checker refuses it. Open the database inside the task instead (a file database may be
opened by several connections; SQLite's own locking applies, and `Busy` is the error when it
gives up). Coroutines on one thread share their connection, so they also share its transaction:
a coroutine that waits inside `transaction` leaves the transaction open for the others.

## Files

| File | What it is |
|------|------------|
| `colibri.toml` | the package; `sqlite_native = { path = "native/" }` under `[rust-dependencies]` |
| `lib.colibri` | the Colibri API; what `import sqlite` reads from a project that depends on this one |
| `native/` | the Rust crate: `rusqlite` with a bundled SQLite, exported with `#[colibri::export]` |
| `sqlite_native.cbi`, `colibri.rust.lock` | written by `colibri bindings`; committed, so that `colibri check` and editors need no Rust |
| `tests.colibri` | `colibri test`: CRUD, NULLs, blobs, transactions, errors, prepared statements |
| `main.colibri` | makes this folder a package that `colibri bindings` and `colibri test` accept |
| `example/` | a project that depends on this package; `expected.txt` is its output |
| `smoke.sh` | what CI runs on each platform: tests, the example built and run, the size limit |

```console
$ colibri test packages/sqlite
$ bash packages/sqlite/smoke.sh PATH-TO-COLIBRI
```
