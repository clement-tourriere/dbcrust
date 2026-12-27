# <a name="sqlexecution"></a> 4. Executing SQL

Executing SQL statements is the primary way in which a Rust application
communicates with Oracle Database. Statements include queries, Data
Manipulation Language (DML), and Data Definition Language (DDL). A few other
[specialty statements] can also be executed.

SELECT statements are executed using one of these methods
[Connection::query()](crate::Connection::query) or
[Connection::query_row()](crate::Connection::query_row()).

All other statements are executed using
[Connection::execute()](crate::Connection::execute)

PL/SQL statements are discussed in [PL/SQL](#plsqlexecution).

To help you create SQL and PL/SQL statements, Oracle hosts
[FreeSQL.com][freesql] which gives you an online editor immediately connected
to a database. It also has tutorials and a library of statements.

**SQL Statement Syntax**

SQL statements executed in rust-oracledb should not contain a trailing
semicolon (";") or forward slash ("/"). This will fail:

```rust
connection.query_row("select * from MyTable;")   // fails due to semicolon
```

This is correct:

```rust
connection.query_row("select * from MyTable")
```

**IMPORTANT**: Interpolating or concatenating user data with SQL statements,
for example
`connection.query(&format!("SELECT * FROM mytab WHERE mycol = '{myvar}'"), &[])`,
is a security risk and impacts performance. Use [bind variables](#bind) instead,
for example
`connection.query("SELECT * FROM mytab WHERE mycol = :1", &[&myvar])`.

## <a name="sqlqueries"></a> 4.1 SELECT Statements

Queries (statements beginning with SELECT or WITH) can be executed using
the method [Connection::query()](crate::Connection::query) or
[Connection::query_row()](crate::Connection::query_row()).

### <a name="fetchsinglerow"></a> 4.1.1 Fetching a Single Row

To fetch a single row, use
[Connection::query_row()](crate::Connection::query_row()). This method returns
a row directly. For example:

```rust
use oracledb;

fn main() -> Result<(), oracledb::Error> {

    let config = oracledb::Config::default()
       .set_credentials("hr", "password")
       .set_connect_string("localhost:1521/orclpdb")?;

    // establish standalone connection to the database
    let connection = oracledb::connect(config)?;

    // perform a query and display the results of that query
    let row = connection.query_row("select user from dual", &[])?;
    let result: String = row.get(0)?;
    println!("Connected user is {}", result);

    Ok(())
}
```

This prints the following output:

```text
Connected user is HR
```

### <a name="fetchmultiplerows"></a> 4.1.2 Fetching Multiple Rows

If your SQL statement may return more than one row, use
[Connection::query()](crate::Connection::query) to execute the statement. This
method returns a Cursor, which allows you to iterate over the results one row
at a time. A cursor represents the result set of a query and provides access to
rows returned by the database. Cursors are automatically closed when they go
out of scope.

An example of fetching multiple rows is shown below:


```rust
use oracledb;

fn main() -> Result<(), oracledb::Error> {

    let cursor = connection.query(
        "SELECT first_name FROM employees ORDER BY employee_id",
        &[],
    )?;

    for row in cursor {
        let row = row?;
        let result: String = row.get(0)?;
        println!("{}", result);
    }

    Ok(())
}
```

### <a name="gettingrowvalues"></a> 4.1.3 Getting Row Values

Column values in a [Row](crate::Row) can be accessed by position or by column
name. When using a position, pass the column index as a `usize`, where the
first selected column is `0`. When using a column name, pass the column name.
For example:

```rust
let row = connection.query_row(
    "select 'Learning rust-oracledb' as title, 100 as book_id from dual",
    &[],
)?;

let title: String = row.get(0)?;
let book_id: i32 = row.get("book_id")?;
```

Use [Row::get()](crate::Row::get()) to read a value without changing the row.
It can return borrowed values, such as `&str` or `&[u8]`, or owned values, such
as `String` or `Vec<u8>`. Owned values are copied from the row. For example,
this reads the `TITLE` column and leaves it available in the row:

```rust
let title_from_get: String = row.get("title")?;
println!("get() title: {title_from_get}");
```

Use [Row::take()](crate::Row::take()) to move a value out of the row. This is
useful when you want to avoid copying the value, and it is required for values
that cannot be copied, such as [Cursor](crate::Cursor) and [Lob](crate::Lob).
The row must be mutable. After the value is taken, that column is null in the
row. For example:

```rust
let mut row =
    connection.query_row(
    "select 'Learning rust-oracledb' as title from dual", &[]
)?;

// Row::take() moves the value out of the row.
let title_from_take: String = row.take("TITLE")?;
println!("take() title: {title_from_take}");

// After take(), the column is null in this row.
let title_after_take: Option<String> = row.get("TITLE")?;
println!("title after take(): {title_after_take:?}");
```

The output is:

```text
take() title: Learning rust-oracledb
title after take(): None
```

The methods [Row::get_array()](crate::Row::get_array()) and
[Row::take_array()](crate::Row::take_array()) are used when a column value in
the row is an array. They behave like `get()` and `take()`: `get_array()` reads
the array without changing the row, while `take_array()` moves the array out of
the row.

Column metadata for a row can be inspected with
[Row::columns()](crate::Row::columns()). This returns metadata for the columns
in that row, including the column name and database type information. For example:

```rust
for column in row.columns() {
    println!("column: {} {}", column.name(), column.data_type());
}
```

This prints:

```text
column: TITLE VARCHAR2(100)
```

[Metadata::data_type()](crate::Metadata::data_type()) returns a string
representation of the database type while
[Metadata::db_type()](crate::Metadata::db_type())
returns the rust-oracledb database type constant. For example, for a
`VARCHAR2(100)` column, [Metadata::data_type()](crate::Metadata::data_type())
returns `VARCHAR2(100)`, while
[Metadata::db_type()](crate::Metadata::db_type()) returns
[DB_TYPE_VARCHAR](crate::DB_TYPE_VARCHAR).

### <a name="defaultfetchtypes"></a> 4.1.4 Fetch Data Types

The following table lists Oracle Database types that rust-oracledb can fetch,
the corresponding oracledb database type, and common Rust types that values can
be fetched as. The application specifies the Rust type, for example with
`row.get()` or by assigning the result to a typed variable.

The first column lists the Oracle Database Type. The second column displays the
oracledb Database Type. The third column displays the type of Rust object that
is fetched.

| Oracle Database Type           | oracledb Database Type | Supported Rust Fetch Types  |
| ------------------------------ | ---------------------- | ----------------------------|
| CHAR                           | DB_TYPE_CHAR           | `String`                    |
| VARCHAR2                       | DB_TYPE_VARCHAR        | `String`                    |
| NCHAR                          | DB_TYPE_NCHAR          | `String`                    |
| NVARCHAR2                      | DB_TYPE_NVARCHAR       | `String`                    |
| NUMBER                         | DB_TYPE_NUMBER         | [OracleNumber](crate::OracleNumber), `i8`, `i16`, `i32`, `i64`, `i128`, `isize`, `u8`, `u16`, `u32`, `u64`, `u128` and `usize`                         |
| BINARY_FLOAT                   | DB_TYPE_BINARY_FLOAT   | `f32`                       |
| BINARY_DOUBLE                  | DB_TYPE_BINARY_DOUBLE  | `f64`                       |
| DATE                           | DB_TYPE_DATE           | [OracleTimestamp](crate::OracleTimestamp) |
| TIMESTAMP                      | DB_TYPE_TIMESTAMP      | [OracleTimestamp](crate::OracleTimestamp) |
| TIMESTAMP WITH TIME ZONE       | DB_TYPE_TIMESTAMP_TZ   | [OracleTimestamp](crate::OracleTimestamp) |
| TIMESTAMP WITH LOCAL TIME ZONE | DB_TYPE_TIMESTAMP_LTZ  | [OracleTimestamp](crate::OracleTimestamp) |
| CLOB                           | DB_TYPE_CLOB           | `String`                    |
| NCLOB                          | DB_TYPE_NCLOB          | `String`                    |
| BLOB                           | DB_TYPE_BLOB           | `Vec<u8>`                   |
| RAW                            | DB_TYPE_RAW            | `Vec<u8>`                   |
| LONG                           | DB_TYPE_LONG           | `String`                    |
| LONG RAW                       | DB_TYPE_LONG_RAW       | `Vec<u8>`                   |
| JSON                           | DB_TYPE_JSON           | [JsonValue](crate::JsonValue)        |
| VECTOR                         | DB_TYPE_VECTOR         | [Vector](crate::Vector)          |
| ROWID                          | DB_TYPE_ROWID          | `String`                     |
| UROWID                         | DB_TYPE_UROWID         | `String`                     |

When fetching NUMBER values as Rust integer types, the value must be in range
for the requested Rust type. Binary types are represented as byte arrays
(`Vec<u8>`).

### <a name="rowlimit"></a> 4.1.5 Limiting Rows

Query data is commonly broken into one or more sets:

- To give an upper bound on the number of rows that a query has to process,
  which can help improve database scalability.
- To perform 'Web pagination' that allows moving from one set of rows to a
  next, or previous, set on demand.
- For fetching of all data in consecutive small sets for batch processing. This
  happens because the number of records is too large for Rust to handle at one
  time.

The latter can be handled by calling
[Connection::query()](crate::Connection::query) with one execution of the SQL
query.

'Web pagination' and limiting the maximum number of rows are detailed in this
section. For each 'page' of results, a SQL query is executed to get the
appropriate set of rows from a table. Since the query may be executed more than
once, ensure to use [bind variables](#bind) for row numbers and row limits.

Oracle Database 12c SQL introduced an `OFFSET` / `FETCH` clause which is
similar to the `LIMIT` keyword of MySQL. In Rust, you can fetch a set of rows
using:

```rust
let myoffset: i32 = 0;       # do not skip any rows (start at row 1)
let mymaxnumrows: u32 = 20   # get 20 rows

let sql = r#"
        SELECT last_name
        FROM employees
        ORDER BY last_name
        OFFSET :offset ROWS FETCH NEXT :maxnumrows ROWS ONLY
    "#;

let mut stmt = conn
        .statement(sql)
        .fetch_array_size(mymaxnumrows as usize)
        .build()?;

for row_result in stmt.query_named(&[
        ("offset", &myoffset),
        ("maxnumrows", &mymaxnumrows),
    ])? {
        let last_name: &str = row_result?.get(0)?;
        println!("{last_name}");
    }
```

In applications where the SQL query is not known in advance, this method
sometimes involves appending the `OFFSET` clause to the 'real' user
query. Be very careful to avoid SQL injection security issues.

Ensure to use [bind variables](#bind) for the upper and lower limit values.

## <a name="dml"></a> 4.2 INSERT and UPDATE Statements

SQL Data Manipulation Language statements (DML) such as INSERT and
UPDATE can easily be executed with rust-oracledb by using
[Connection::execute()](crate::Connection::execute). For example:

```rust
connection.execute("insert into MyTable values (:idbv, :nmbv)", &[&1, &"Fredico"])?;
```

Do not concatenate or interpolate user data into SQL statements. See
[Using Bind Variables](#bind) instead.

When handling multiple data values, use
[Connection::execute_batch()](crate::Connection::execute_batch). See
[Batch Statement Operations](#batchstmnt).

By default data is not committed to the database and other users will
not be able to see your changes until your connection commits them by
calling [Connection::commit()](crate::Connection::commit). You can optionally
rollback changes by calling
[Connection::rollback()](crate::Connection::rollback). An implicit rollback
will occur if your application finishes and does not explicitly commit any
work.

To commit your changes, call:

```rust
connection.commit()?;
```

Note that the commit occurs on the connection.

See [Managing Transactions](#txnmgmnt) for best practices on committing and
rolling back data changes.

## <a name="statementbuilding"></a> 4.3 Building and Inspecting Statements

The methods [Connection::query()](crate::Connection::query),
[Connection::query_row()](crate::Connection::query_row),
[Connection::execute()](crate::Connection::execute), and
[Connection::execute_batch()](crate::Connection::execute_batch) are
available for ordinary statement execution. These methods build statements
using the default statement options.

Use [Connection::statement()](crate::Connection::statement) when you need to
configure statement-specific options or inspect a statement before executing it.
The method returns a [StatementBuilder](crate::StatementBuilder). After
configuring the builder, call
[StatementBuilder::build()](crate::StatementBuilder::build)
to create a [Statement](crate::Statement).

For example:

```rust
let mut statement = connection
    .statement("select user from dual")?
    .prefetch_rows(10)
    .fetch_array_size(100)
    .build()?;

let row = statement.query_row(&[])?;
let user: String = row.get(0)?;
println!("Connected user is {user}");
```

Statements are cached by default. To prevent a statement from being cached,
call
[StatementBuilder::exclude_from_cache()](crate::StatementBuilder::exclude_from_cache)
before calling [StatementBuilder::build()](crate::StatementBuilder::build):

```rust
let row = connection
    .statement("select user from dual")?
    .exclude_from_cache()
    .build()?
    .query_row(&[])?;

let user: String = row.get(0)?;
```

The statement builder provides the following options:

- [StatementBuilder::fetch_array_size()](crate::StatementBuilder::fetch_array_size)
  specifies the number of rows fetched during each subsequent fetch operation
  after the statement is initially executed.
- [StatementBuilder::prefetch_rows()](crate::StatementBuilder::prefetch_rows)
  specifies the number of rows fetched during the initial execution of a
  query.
- [StatementBuilder::fetch_lobs()](crate::StatementBuilder::fetch_lobs)
  specifies that LOB values should be fetched as LOB locators.
- [StatementBuilder::exclude_from_cache()](crate::StatementBuilder::exclude_from_cache)
  prevents the statement from being cached.

### <a name="statementinspecting"></a> 4.3.1 Inspecting a Statement

A built statement can be inspected before execution. The
[Statement::sql()](crate::Statement::sql) method returns the SQL text, while
[Statement::bind_names()](crate::Statement::bind_names) returns the bind names
in the statement. If the SQL statement does not contain any bind variables,
[Statement::bind_names()](crate::Statement::bind_names) returns an empty
slice.

The following methods identify the type of statement:

- [Statement::is_query()](crate::Statement::is_query)
- [Statement::is_dml()](crate::Statement::is_dml)
- [Statement::is_dml_returning()](crate::Statement::is_dml_returning)
- [Statement::is_ddl()](crate::Statement::is_ddl)
- [Statement::is_plsql()](crate::Statement::is_plsql)

For example:

```rust
let sql = "select user from dual where user = :user";
let mut statement = connection.statement(sql)?.build()?;

println!("SQL: {}", statement.sql());
println!("Bind names: {:?}", statement.bind_names());

if statement.is_query() {
    println!("The statement is a query");
}
```

A statement may not be fully parsed by the database immediately after it is
built. Use [Statement::is_fully_parsed()](crate::Statement::is_fully_parsed)
to check its state. Calling
[Statement::ensure_fully_parsed()](crate::Statement::ensure_fully_parsed)
causes the database to fully parse the statement when necessary and may
perform a database round-trip. DDL statements may also be executed as part of
this operation.

After a statement has been fully parsed,
[Statement::out_metadata()](crate::Statement::out_metadata) returns metadata
for the data produced by the statement. This includes query columns, OUT bind
values from PL/SQL statements, and returned values from DML RETURNING
statements.

```rust
let mut statement = connection
    .statement("select user from dual")?
    .build()?;

statement.ensure_fully_parsed()?;

for metadata in statement.out_metadata() {
    println!("Column type: {}", metadata.db_type());
}
```

## <a name="validatingsql"></a> 4.4 Dynamic SQL Construction and Validation

When dynamically building SQL statements, you can use the methods
[oracledb::enquote_name()](crate::utils::enquote_name()),
[oracledb::enquote_literal()](crate::utils::enquote_literal()),
[oracledb::is_qualified_sql_name()](crate::utils::is_qualified_sql_name()), and
[oracledb::is_simple_sql_name()](crate::utils::is_simple_sql_name()) to help
prevent SQL injection when processing user input.

**IMPORTANT**: When constructing SQL statements dynamically, do not concatenate
or interpolate data values into SQL text. Instead, use bind variables for all
data values. See [Using bind variables](#bind).

### <a name="quotenames"></a> 4.4.1 Quoting SQL Identifiers

[oracledb::enquote_name()](crate::utils::enquote_name()) is used to safely
quote SQL identifiers such as table names or column names. This can be used
when you need to dynamically include identifiers in your SQL statement. For
example, if your application allows users to provide an arbitrary column name
to filter query results, you could ensure that the column name supplied by the
user is validated with `enquote_name()`. For the data value itself, you would
continue to use [bind variable](#bind) syntax:

```rust
let col = "DEPARTMENT_NAME";
let val = "SALES";

let col = oracledb::enquote_name(col)?;
let sql = "select * from departments where {col} = :1";
let cursor = connection.query(&sql, &[&val])?;
```

### <a name="quoteliterals"></a> 4.4.2 Quoting Literals

When including literal values dynamically in SQL statements, it is important
to quote them properly so that SQL interprets them correctly. This can be done
by using [oracledb::enquote_literal()](crate::utils::enquote_literal()). Note
that quoting literals should only be done when [bind variables](#bind) cannot
be used.

An example of quoting literals is shown below:

```rust
let val = oracledb::enquote_literal("O'Reilly");
let sql = ["select * from employees where last_name = ", &val].concat();

println!("{sql}");
```

This prints:

```text
select * from employees where last_name = 'O''Reilly'
```

Note how the single quote in "O'Reilly" is automatically escaped (''), so the
SQL remains valid.

### <a name="validatesimplesqlnames"></a> 4.4.3 Validating Simple SQL Names

[oracledb::is_simple_sql_name()](crate::utils::is_simple_sql_name()) checks
whether the input value contains a valid SQL name. If the value is not quoted,
the first character must be alphabetic and the remaining characters must be
alphanumeric or contain the characters '_', '$', or '#'. A quoted name may not
contain embedded quotes and no characters other than whitespace are allowed
outside the quotes. Some valid and invalid SQL names are shown in the following
example:

```rust
// Valid Simple SQL Names
println!("{}", oracledb::is_simple_sql_name("employee_id"))  // true
println!("{}", oracledb::is_simple_sql_name("Salary"))       // true
println!("{}", oracledb::is_simple_sql_name("dept2"))        // true
println!("{}", oracledb::is_simple_sql_name(" \"EMP\" "))    // true

// Invalid Simple SQL Names
println!("{}", oracledb::is_simple_sql_name("123column"))  // false (starts with a number)
println!("{}", oracledb::is_simple_sql_name("first-name")) // false (contains hyphen)
println!("{}", oracledb::is_simple_sql_name("first name")) // false (contains space)
println!("{}", oracledb::is_simple_sql_name(""))           // false (empty string)
println!("{}", oracledb::is_simple_sql_name(" \"EMP\"X ")) // false (characters outside quotes)
```

### <a name="validatequalifiedsqlnames"></a> 4.4.4 Validating Qualified SQL Names

[oracledb::is_qualified_sql_name()](crate::utils::is_qualified_sql_name())
checks whether the input value contains a valid qualified SQL name. The name
must be one or more simple SQL names separated by periods (and any amount of
whitespace), optionally followed by the '@' symbol and one or more simple SQL
names referring to a database link name. Some valid and invalid SQL names are
shown in the following example:

```rust
// Valid Qualified SQL Names
println!("{}", oracledb::is_qualified_sql_name("HR.employees"))     // true
println!("{}", oracledb::is_qualified_sql_name("SALES.Order"))      // true
println!("{}", oracledb::is_qualified_sql_name("MYSCHEMA.MyTable")) // true

// Invalid Qualified SQL Names
println!("{}", oracledb::is_qualified_sql_name("HR..Employees"))  // false (contains double dot)
println!("{}", oracledb::is_qualified_sql_name("HR.123Orders"))   // false (object name
                                                                 // starts with number)
println!("{}", oracledb::is_qualified_sql_name("HR.Orders-2026")) // false (contains hyphen)
```

[specialty statements]: https://www.oracle.com/pls/topic/lookup?ctx=dblatest&id=GUID-E1749EF5-2264-44DF-99EF-AEBEB943BED6
[freesql]: https://freesql.com/
