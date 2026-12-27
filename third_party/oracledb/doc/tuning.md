# <a name="tuning"></a> 9. Tuning rust-oracledb

Some general tuning tips are:

- Tune your application architecture.

  A general application goal is to reduce the number of
  [round-trips](#roundtrips) between rust-oracledb and the database.

  For multi-user applications, make use of connection pooling. Create the pool
  once during application initialization. Do not oversize the pool, see
  [connection pooling](#connpooling).

  Make use of efficient rust-oracledb functions. For example, to insert
  multiple rows use
  [Connection::execute_batch()](crate::Connection::execute_batch) instead of
  [Connection::execute()](crate::Connection::execute).

- Tune your SQL statements. See the [SQL Tuning Guide].

  Use [bind variables](#bind) to avoid statement reparsing.

- Tune statement options created by
  [Connection::statement()](crate::Connection::statement), including
  `fetch_array_size()` and `prefetch_rows()`, for each SELECT query, see
  [Tuning Fetch Performance](#tuningfetch).

  Do simple optimizations like [limiting the number of rows](#rowlimit) and
  avoiding selecting columns not used in the application.

  It may be faster to work with simple scalar relational values than to use
  Oracle Database object types.

  Make good use of PL/SQL to avoid executing many individual statements from
  rust-oracledb.

  Tune the [Statement Cache](#stmtcache).

- Tune your database. See the [Database Performance Tuning Guide].

- Tune your network. For example, when inserting or retrieving a large number
  of rows (or for large data), or when using a slow network, then tune the
  Oracle Network Session Data Unit (SDU) and socket buffer sizes, see
  [Configuring Session Data Unit] and [Oracle Net Services: Best Practices for
  Database Performance and High Availability][Oracle Net Services].

  The SDU size may optionally be set in the connection
  [Easy Connect string](#easyconnect) or [connect descriptor](#conndescriptor).
  The SDU size that will actually be used is negotiated down to the lower of
  application-side value and the database network SDU configuration value.

- Do not commit or rollback unnecessarily.

## <a name="tuningfetch"></a> 9.1 Tuning Fetch Performance

To improve application performance and scalability, tune
[StatementBuilder::prefetch_rows()](crate::StatementBuilder::prefetch_rows)
and
[StatementBuilder::fetch_array_size()](crate::StatementBuilder::fetch_array_size)
for SELECT queries. `prefetch_rows()` sets how many rows are requested during
initial statement execution. Once those rows have been returned, iterating over
the cursor requests more rows in batches. `fetch_array_size()` sets the number
of rows requested in each subsequent fetch operation. The cursor returns rows
to the application one at a time, regardless of these settings.

Larger values can reduce [round-trips](#roundtrips), which may improve
performance when fetching many rows or using a slow network, but they can also
increase memory use. The best settings depend on the query and workload.
Benchmark with representative data and network conditions.

- Scenario 1: For queries that return an unknown but large number of rows,
  increase `fetch_array_size()` from its default value of *100* until you are
  satisfied with performance, memory use, and round-trip counts. For example:

  ```rust
  let statement = connection
      .statement("select * from very_big_table")?
      .fetch_array_size(1000)
      .build()?;

  let cursor = statement.query(&[])?;
  for row_result in cursor {
      let row = row_result?;
      println!("{row:?}");
  }
  ```

  In general, leave `prefetch_rows()` at its default value of *2* for this
  scenario. If you increase it, then set `fetch_array_size()` to a larger
  value, and avoid unnecessarily large values.

- Scenario 2: For a fixed number of rows, set `prefetch_rows()` to one more
  than the expected row count. The extra row can let the database indicate that
  there are no more rows without a separate fetch round-trip. For example, if
  you are using a SELECT query to retrieve a page of 20 rows, then set
  `prefetch_rows()` to *21*:

  ```rust
  let statement = connection
      .statement(
          "select last_name
           from employees
           order by last_name
           offset 0 rows fetch next 20 rows only",
      )?
      .prefetch_rows(21)
      .build()?;

    let cursor = statement.query(&[])?;
    for row_result in cursor {
        let row = row_result?;
        println!("{row:?}");
    }
  ```

  This will return all rows in one round-trip when the query's result columns
  support prefetching.

  In general, leave `fetch_array_size()` at its default value of *100* because
  no subsequent fetch is needed when all rows are prefetched.

- Scenario 3: If the number of rows returned by a SELECT query varies between
  executions but is never large, use the same approach as mentioned in
  scenario 2. Choose `fetch_array_size()` and `prefetch_rows()` values that
  work well for the expected maximum number of rows.

- Scenario 4: If you know that a SELECT query returns only one row, the default
  `prefetch_rows()` value of *2* allows the row and end-of-fetch indication to
  be returned with minimal round-trips:

  ```rust
  let statement = connection
      .statement("select * from MyTable where id = 1")?
      .fetch_array_size(1)
      .build()?;

  let row = statement.query_row(&[])?;
  println!("{row:?}");
  ```

For queries that return LOB, JSON, or VECTOR columns, no rows are prefetched,
so `fetch_array_size()` sets the number of rows requested during subsequent
fetches.

## <a name="roundtrips"></a> 9.2 Database Round-trips

A round-trip is defined as the travel of a message from rust-oracledb to the
database and back. Calling each rust-oracledb function, or accessing each
attribute, will require zero or more round-trips. For example, inserting a
simple row involves sending data to the database and getting a success response
back. This is a round-trip. Along with tuning an application's architecture
and [tuning its SQL statements][SQL Tuning Guide], a general performance and
scalability goal is to minimize [round-trips] because they impact application
performance and overall system scalability.

Some general tips for reducing round-trips are:

- Tune statement options created by
  [Connection::statement()](crate::Connection::statement) including
  `fetch_array_size` and `prefetch_rows` for each SELECT query.
- Use [Connection.execute_batch()](crate::Connection::execute_batch) for
  optimal DML execution.
- Only commit when necessary.
- Make use of PL/SQL procedures which execute multiple SQL statements instead
  of executing them individually from rust-oracledb.
- Use scalar types instead of Oracle Database object types.
- Avoid overuse of [Connection::ping()](crate::Connection::ping).
- Avoid setting
  [PoolConfig::set_ping_interval()](crate::PoolConfig::set_ping_interval) to
  *Some(Duration::ZERO)* or a small value.

### <a name="numroundtrips"></a> 9.2.1 Finding the Number of Round-Trips

Oracle's [Automatic Workload Repository] (AWR) reports show 'SQL*Net
round-trips to/from client' and are useful for finding the overall behavior of
a system.

Sometimes you may wish to find the number of round-trips used for a specific
application. Snapshots of the V$SESSTAT view taken before and after doing some
work can be used for this:

```rust
use oracledb;

fn get_round_trips(system_conn: &Connection, sid: usize) -> Result<usize, Error> {
    let sql = r#"
        select ss.value
        from v$sesstat ss, v$statname sn
        where ss.sid = :sid
          and ss.statistic# = sn.statistic#
          and sn.name like '%roundtrip%client%'
    "#;

    let row = system_conn.query_row(sql, &[&sid])?;
    row.get(0)
}

fn main() -> Result<(), Error> {
    let system_config = Config::default()
        .set_credentials("system", "system_password")
        .set_connect_string("localhost/orclpdb")?;

    let user_config = Config::default()
        .set_credentials("hr", "hr")
        .set_connect_string("localhost/orclpdb")?;

    let system_conn = oracledb::connect(system_config)?;
    let connection = oracledb::connect(user_config)?;

    let sid = connection.session_id()?;
    let round_trips_before = get_round_trips(&system_conn, sid)?;

    let cursor = connection.query("select level from dual connect by level <= 10", &[])?;
    let rows: Result<Vec<_>, Error> = cursor.collect();
    let rows = rows?;

    let round_trips_after = get_round_trips(&system_conn, sid)?;

    println!("Fetched {} rows.", rows.len());
    println!(
        "Round-trips required for query: {}",
        round_trips_after - round_trips_before
    );

    Ok(())
}
```

## <a name="stmtcache"></a> 9.3 Statement Caching

Rust-oracledb uses statement caching to make repeated execution of statements
efficient. Calls such as [Connection::execute()](crate::Connection::execute),
[Connection::execute_batch()](crate::Connection::execute_batch),
[Connection::query()](crate::Connection::query), and statements created with
[Connection::statement()](crate::Connection::statement) can reuse cached
statements, avoiding unnecessary statement reparsing and reducing metadata
transfer between rust-oracledb and the database. Performance and scalability
are improved.

Each standalone connection and pooled connection has its own statement cache
with a default size of *20*. The default size of the statement cache can be
changed using [Config::set_stmtcachesize()](crate::Config::set_stmtcachesize).
The size can be set before creating standalone connections or pools.

In general, set the statement cache size to the working set of statements
executed by the application. To manually tune the cache, monitor the general
application load and [Automatic Workload Repository] (AWR) statistics such as
"bytes sent via SQL*Net to client". This statistic can benefit when cached
statements avoid repeated statement metadata transfer between rust-oracledb and
the database. Adjust the statement cache size to suit the application workload.

### <a name="setstmtcache"></a> 9.3.1 Setting the Statement Cache

The statement cache size can be set by using
[Config::set_stmtcachesize()](crate::Config::set_stmtcachesize):

```rust
let config = Config::default()
    .set_credentials("hr", "hr")
    .set_stmtcachesize(40)
    .set_connect_string("dbhost.example.com/orclpdb")?;
```

### <a name="tunestmtcache"></a> 9.3.2 Tuning the Statement Cache

In general, set the statement cache to the size of the working set of
statements being executed by the application.

For manual tuning use views like V$SYSSTAT:

```sql
SELECT value FROM V$SYSSTAT WHERE name = 'parse count (total)';
```

Find the value before and after running application load to give the number of
statement parses during the load test. Alter the statement cache size and
repeat the test until you find a minimal number of parses.

If you have Automatic Workload Repository (AWR) reports you can monitor
general application load and the "bytes sent via SQL*Net to client" values.
The latter statistic should benefit from not shipping statement metadata to
rust-oracledb. Adjust the statement cache size and re-run the test to find
the best cache size.

### <a name="disablestmtcache"></a> 9.3.3 Disabling the Statement Cache

Statement caching can be disabled by setting the cache size to 0 in
[Config::set_stmtcachesize()](crate::Config::set_stmtcachesize):

```rust
let config = oracledb::Config::default()
    .set_credentials("hr", "hr")
    .set_stmtcachesize(0)
    .set_connect_string("dbhost.example.com/orclpdb")?;
```

Disabling the cache may be beneficial when the quantity or order of statements
causes cache entries to be flushed before they get a chance to be
reused. For example if there are more distinct statements than cache
slots, and the order of statement execution causes older statements to
be flushed from the cache before the statements are re-executed.

Disabling the statement cache may also be helpful in test and development
environments. The statement cache can become invalid if connections remain
open and database schema objects are recreated. Applications can then receive
errors such as ``ORA-3106``. However, after a statement execution error is
returned once to the application, rust-oracledb automatically drops that
statement from the cache. This lets subsequent re-executions of the statement
on that connection to succeed.

When an application wants to reuse statement text together with statement
options, call [Connection::statement()](crate::Connection::statement) to
create a [StatementBuilder](crate::StatementBuilder). Configure the builder
with methods such as
[StatementBuilder::fetch_array_size()](crate::StatementBuilder::fetch_array_size)
or [StatementBuilder::prefetch_rows()](crate::StatementBuilder::prefetch_rows),
then call [StatementBuilder::build()](crate::StatementBuilder::build) to
create the executable [Statement](crate::Statement).

Statements are eligible for statement caching by default.

To prevent a statement from being cached, call
[StatementBuilder::exclude_from_cache()](crate::StatementBuilder::exclude_from_cache)
before building the statement. If the same SQL text is already present in the
cache, this removes it from the cache for that execution. Otherwise, the
statement is not cached. This can prevent a rarely executed statement from
replacing a more frequently executed statement in a full cache. For example, if a
statement will only be executed once:

```rust
let row = connection
    .statement("select user from dual")?
    .exclude_from_cache()
    .build()?
    .query_row(&[])?;
```

Statements created with [Connection::statement()](crate::Connection::statement)
are cached by default, unless
[StatementBuilder::exclude_from_cache()](crate::StatementBuilder::exclude_from_cache)
is called before building the statement.

[Automatic Workload Repository]: https://www.oracle.com/pls/topic/lookup?ctx=dblatest&id=GUID-56AEF38E-9400-427B-A818-EDEC145F7ACD
[Configuring Session Data Unit]: https://www.oracle.com/pls/topic/lookup?ctx=dblatest&id=GUID-86D61D6F-AD26-421A-BABA-77949C8A2B04
[Database Performance Tuning Guide]: https://www.oracle.com/pls/topic/lookup?ctx=dblatest&id=TGDBA
[Oracle Net Services]: https://static.rainfocus.com/oracle/oow19/sess/1553616880266001WLIh/PF/OOW19_Net_CON4641_1569022126580001esUl.pdf
[SQL Tuning Guide]: https://www.oracle.com/pls/topic/lookup?ctx=dblatest&id=TGSQL
[round-trips]: https://www.oracle.com/pls/topic/lookup?ctx=dblatest&id=GUID-9B2F05F9-D841-
4493-A42D-A7D89694A2D1
