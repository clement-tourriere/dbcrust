# <a name="dbobjects"></a> 14. Using Database Objects and Collections

Oracle Database named object types and user-defined collection types can be
fetched directly in queries. A named object value is represented by a
[DbObject](crate::DbObject). Collection values are represented by
[NestedTable](crate::NestedTable), [Varray](crate::Varray), or
[AssociativeArray](crate::AssociativeArray), depending on the database type.

Use [DbObject::get()](crate::DbObject::get) to access an object attribute by
name. Collection values provide methods for accessing and updating elements,
and can be converted into a `Vec` with `TryInto`. The associated
[`DbObjectType`](crate::DbObjectType) describes the database type and provides
constructors for creating values.

To create a named object type called OBJECT_DATA, for example:

```sql
create type object_data as object (
    name varchar2(100),
    age number
);
```

To create a table with a column of that object type, for example:

```sql
create table object_table (
    id number primary key,
    obj object_data
);
```

## <a name="insertobject"></a> 14.1 Inserting Database Objects and Collections

To create a new object value, use
[Connection::get_type()](crate::Connection::get_type) to look up its database
type, then call [DbObjectType::new_object()](crate::DbObjectType::new_object)
to create an object. Set its attributes with
[DbObject::set()](crate::DbObject::set) and pass it as a bind value in the
INSERT statement. For example, given an OBJECT_DATA type and an OBJECT_TABLE
table with an OBJ column of that type:

```rust
let object_type = connection.get_type("OBJECT_DATA")?;
let mut obj = object_type.new_object()?;

obj.set("NAME", "Alice")?;
obj.set("AGE", 30)?;

let id = 1;

connection.execute(
    "insert into object_table (id, obj) values (:1, :2)",
    &[&id, &obj],
)?;

connection.commit()?;
```

A new object's attributes are initially NULL. Use
[DbObject::set_null()](crate::DbObject::set_null) to explicitly
set an attribute to NULL. The driver checks assigned values against the
attribute's declared type. If an assignment fails, the existing value is
retained.

Objects and collections can be passed as bind values to SQL and PL/SQL
statements.

Create a collection with the constructor for its database type:
[DbObjectType::new_nested_table()](crate::DbObjectType::new_nested_table),
[DbObjectType::new_varray()](crate::DbObjectType::new_varray), or [DbObjectType::new_associative_array()](crate::DbObjectType::new_associative_array).

`NestedTable` and `Varray` use zero-based positions. Use
[push()](crate::NestedTable::push) to append a value and
[push_null()](crate::NestedTable::push_null) to append a NULL element. Both
methods add the element at the end of the collection.

`AssociativeArray` uses signed 32-bit integer keys. Use
[AssociativeArray::insert()](crate::AssociativeArray::insert) to add or replace
a value at a key and
[AssociativeArray::insert_null()](crate::AssociativeArray::insert_null) to add
or replace a NULL value.

## <a name="fetchobject"></a> 14.2 Fetching Database Objects and Collections

Fetch an object or collection from a query result with
[Row::take()](crate::Row::take) and assign it to [DbObject](crate::DbObject).
Use [DbObject::get()](crate::DbObject::get) to read an object attribute by
name. For example:

```rust
let mut row = connection.query_row(
    "select obj from object_table where id = :1",
    &[&id],
)?;

let obj: oracledb::DbObject = row.take(0)?;
let name: &str = obj.get("NAME")?;
let age: i32 = obj.get("AGE")?;
println!("name: {name}, age: {age}");
```

This prints:

```text
name: Alice, age: 30
```

After fetching an object, use
[DbObject::db_object_type()](crate::DbObject::db_object_type) to check its
database type. Call [DbObjectType::fqn()](crate::DbObjectType::fqn) to get the
fully qualified type name, which includes the schema (for example,
HR.OBJECT_DATA).

Use `NestedTable`, `Varray`, or `AssociativeArray` to fetch a collection.

Collections can be converted into a `Vec` with `TryInto`. Fetched objects and
collections can also be passed as bind values to later SQL or PL/SQL statements.
