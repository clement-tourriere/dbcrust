---
title: "MongoDB Guide"
---

# MongoDB Guide

DBCrust provides comprehensive MongoDB support with a familiar SQL-like interface that translates to native MongoDB operations. This guide covers everything from basic connections to advanced querying and database management.

## 🚀 Getting Started with MongoDB

### Connection Methods

DBCrust supports multiple MongoDB connection methods:


**Standard MongoDB**


```bash
# Local MongoDB instance
dbcrust mongodb://localhost:27017/myapp

# With authentication
dbcrust mongodb://user:password@localhost:27017/myapp

# With connection options
dbcrust mongodb://user:pass@localhost:27017/myapp?authSource=admin
```


**MongoDB Atlas**


```bash
# MongoDB Atlas with SRV record
dbcrust mongodb+srv://user:password@cluster.mongodb.net/myapp

# Atlas with specific options
dbcrust mongodb+srv://user:pass@cluster.mongodb.net/myapp?retryWrites=true
```


**Docker Container**


```bash
# Interactive container selection
dbcrust docker://

# Direct MongoDB container connection
dbcrust docker://mongodb-dev
dbcrust docker://mongo-container/myapp
```


**Session Management**


```bash
# Save MongoDB connection as session
dbcrust mongodb://localhost:27017/myapp
\ss mongo_local

# Reconnect using session
dbcrust session://mongo_local
```

### First Steps

After connecting to MongoDB, explore your database:

```sql
-- List all collections (equivalent to "tables" in SQL)
\collections

-- Examine a collection's structure
\dc users

-- List database statistics
\mstats

-- Simple query to see data
SELECT * FROM users LIMIT 5;
```

## 🔍 SQL-to-MongoDB Query Translation

A `SELECT` is parsed with a real SQL parser and run as one MongoDB `find`.
DBCrust supports a defined subset and **rejects everything else with an
error before sending anything** — it never runs a query different from the one you
typed.

```text
SELECT * | field [, field …]
FROM collection                 -- a dotted name is one collection: events.archive
[WHERE condition]
[ORDER BY field [ASC | DESC] [, …]]
[LIMIT n] [OFFSET m]
```

- **Fields** are identifiers or dotted paths into nested documents
  (`profile.city`); `"double quotes"` quote names with spaces or punctuation. A field
  cannot start with `$` (that is a query operator, e.g. `$where`). `SELECT a, b` returns
  exactly those columns, in that order, and no `_id` unless you select it.
- **Conditions** combine `AND`, `OR`, `NOT` and parentheses over
  `field <op> literal` (`=  !=  <>  <  <=  >  >=`, the literal may be on either side),
  `IN (…)`, `NOT IN (…)`, `BETWEEN … AND …`, `IS [NOT] NULL`, `LIKE`/`ILIKE` and the
  regex operators below.
- **Literals** are numbers, `'single-quoted strings'` and `true`/`false`. A quoted
  string stays a string (`zip = '02134'` is text, `age = 25` is a number); the one
  conversion is `_id = '<24 hex digits>'`, which is an ObjectId. `= NULL` is rejected
  (it never matches in SQL): write `IS NULL`.
- **`LIMIT n`** caps the rows; without it a query returns at most **100** documents.
  `LIMIT 0` returns no rows. A malformed limit (`LIMIT abc`, `LIMIT -1`, `LIMIT ALL`)
  is an error, not the default. `OFFSET m` skips documents.
- **Column qualifiers:** a field written with the collection name in front
  (`SELECT users.name FROM users WHERE users.age > 30`) is that collection's column
  (`name`, `age`). A field that is itself called like the collection is
  `users.users.name`. Any other prefix is a nested path (`profile.city`).
  `user` and `current_user` are ordinary field names here.
- **Names** with `-`, a leading digit or other punctuation need double quotes:
  `FROM "my-coll"`, `FROM "2024_logs"`, `"my-field"`. Unquoted they are a syntax error
  that says so.
- **Numbers:** an integer literal must fit 64 bits (`9223372036854775808` is an
  error, not a rounded double); write a decimal point for a decimal.
- **`SELECT count(*) FROM collection [WHERE …]`** is the one aggregate: it returns a
  single `count` row (it is not capped by the 100-document default, and takes no
  `ORDER BY`/`LIMIT`/`OFFSET`).
- **Not supported** (each is an error): `JOIN`, several collections in `FROM`,
  subqueries, `UNION`, `WITH`, `GROUP BY`/`HAVING`, aggregate functions other than
  `count(*)`, `DISTINCT`, column aliases, expressions and function calls, comparing
  two fields, `REGEXP`, `LIMIT a, b`. Use `db.<collection>.aggregate([...])` for
  grouping and other aggregates.

### Basic SELECT Queries

```sql
SELECT * FROM users;
-- db.users.find({}).limit(100)

SELECT name, "profile.city" FROM users WHERE age >= 18 ORDER BY name LIMIT 20 OFFSET 40;
-- db.users.find({"age": {"$gte": 18}}, {"name": 1, "profile.city": 1, "_id": 0})
--          .sort({"name": 1}).skip(40).limit(20)
```

### Advanced WHERE Clause Support

#### Comparison Operators

```sql
-- Equality and comparison
SELECT * FROM users WHERE age = 25;
-- → {"age": 25}

SELECT * FROM products WHERE price > 100;
-- → {"price": {"$gt": 100}}

SELECT * FROM orders WHERE total >= 250;
-- → {"total": {"$gte": 250}}
```

A quoted string is always a string, so `'2024-01-01'` never matches a BSON date. To
filter on dates use the shell form with extended JSON:
`db.orders.find({"created_at": {"$gte": {"$date": "2024-01-01T00:00:00Z"}}})`.

#### LIKE Pattern Matching

```sql
-- SQL LIKE patterns translate to MongoDB regex
SELECT * FROM users WHERE name LIKE 'John%';
-- → {"name": {"$regex": "^John.*$", "$options": "is"}}

SELECT * FROM products WHERE description LIKE '%wireless%';
-- → {"description": {"$regex": "^.*wireless.*$", "$options": "is"}}

SELECT * FROM codes WHERE code LIKE 'A_B%';
-- → {"code": {"$regex": "^A.B.*$", "$options": "is"}}
```

**Pattern Translation:**
- `%` (wildcard) → `.*` (regex any characters)
- `_` (single char) → `.` (regex single character)
- The pattern must match the **whole** value (anchored with `^…$`), as in SQL
- Case-insensitive by default (`$options: "is"`: `i` plus `.` matching newlines)
- Regex special characters are automatically escaped

#### Regex Operators

```sql
-- PostgreSQL-style regex operators translate to $regex
SELECT * FROM logs WHERE line ~ 'AKIA[0-9A-Z]{16}';
-- → {"line": {"$regex": "AKIA[0-9A-Z]{16}"}}

SELECT * FROM users WHERE name ~* '^john';
-- → {"name": {"$regex": "^john", "$options": "i"}}

SELECT * FROM logs WHERE line !~ '^DEBUG';
-- → {"line": {"$not": /^DEBUG/}}   (a regular-expression value)
```

- `~` case-sensitive match, `~*` case-insensitive (`$options: "i"`)
- `!~` / `!~*` negate the match via `$not`
- Unlike `LIKE`, the pattern is used as-is (no escaping, full regex syntax)

#### IN Operator

```sql
-- Multiple value matching
SELECT * FROM orders WHERE status IN ('pending', 'processing', 'shipped');
-- → {"status": {"$in": ["pending", "processing", "shipped"]}}

SELECT * FROM users WHERE age IN (18, 21, 25, 30);
-- → {"age": {"$in": [18, 21, 25, 30]}}
```

#### OR Conditions

```sql
-- Multiple conditions with OR logic
SELECT * FROM users WHERE age > 65 OR status = 'premium';
-- → {"$or": [{"age": {"$gt": 65}}, {"status": "premium"}]}

SELECT * FROM products WHERE price < 10 OR category = 'clearance';
-- → {"$or": [{"price": {"$lt": 10}}, {"category": "clearance"}]}
```

#### BETWEEN Range Queries

```sql
-- Range queries for numbers (and text)
SELECT * FROM products WHERE price BETWEEN 100 AND 500;
-- → {"price": {"$gte": 100, "$lte": 500}}

SELECT * FROM people WHERE surname BETWEEN 'A' AND 'M';
-- → {"surname": {"$gte": "A", "$lte": "M"}}
```

#### NULL Handling

```sql
-- Check for missing or null fields
SELECT * FROM users WHERE email IS NULL;
-- → {"$or": [{"email": null}, {"email": {"$exists": false}}]}

SELECT * FROM profiles WHERE bio IS NOT NULL;
-- → {"bio": {"$exists": true, "$ne": null}}
```

### Complex Query Examples

```sql
-- Combining multiple conditions (AND binds tighter than OR)
SELECT * FROM shipwrecks
WHERE feature_type LIKE '%Visible%'
  AND depth BETWEEN 0 AND 50
  AND watlev IN ('always dry', 'covers and uncovers')
  OR coordinates IS NOT NULL;
-- → {"$or": [{"$and": [{…LIKE…}, {…BETWEEN…}, {…IN…}]}, {…IS NOT NULL…}]}

-- Pattern matching with range filtering
SELECT * FROM products
WHERE name LIKE 'iPhone%'
  AND price BETWEEN 500 AND 1500
  AND status != 'discontinued';

-- Multi-condition search
SELECT * FROM users
WHERE (age > 18 OR verified = true)
  AND email IS NOT NULL
  AND role IN ('admin', 'moderator', 'premium');
```

## 🛠 Database Management

DBCrust supports MongoDB database and collection management using familiar SQL syntax.

### Database Operations

```sql
-- Create a new database
CREATE DATABASE analytics;
-- MongoDB creates databases implicitly when first collection is created

-- Drop an existing database
DROP DATABASE old_database;
-- Permanently removes the database and all its collections

-- Switch to a different database
\c production
```

### Collection Operations

```sql
-- Create a new collection
CREATE COLLECTION user_profiles;
-- Creates an empty collection in the current database

-- Drop an existing collection
DROP COLLECTION temp_data;
-- Permanently removes the collection and all its documents; a missing
-- collection is an error unless you write DROP COLLECTION IF EXISTS temp_data;
-- (CREATE COLLECTION IF NOT EXISTS and DROP/CREATE DATABASE IF [NOT] EXISTS work
-- the same way; IF EXISTS is never read as a name)

-- List all collections
\collections
```

### Collection Management Workflow

```sql
-- Connect to MongoDB
dbcrust mongodb://localhost:27017/myapp

-- Create a new database
CREATE DATABASE ecommerce;

-- Switch to the new database
\c ecommerce

-- Create collections for our application
CREATE COLLECTION users;
CREATE COLLECTION products;
CREATE COLLECTION orders;
CREATE COLLECTION reviews;

-- Verify collections were created
\collections

-- Clean up test collections later
DROP COLLECTION temp_testing;
```

## 📊 MongoDB-Specific Commands

Beyond SQL translation, DBCrust provides native MongoDB commands for advanced operations.

### Collection Exploration

```sql
-- List all collections with details
\collections

-- Describe collection structure and sample data
\dc users

-- Get detailed database statistics
\mstats
```

### Index Management

```sql
-- List the non-default indexes (use \dc <collection> to see one collection's indexes)
\dmi

-- Create an index on one field: ascending (default), desc, text or hash
\cmi users email
\cmi users created desc
\cmi articles body text

-- Drop an index by name (the name \dmi shows, e.g. email_1)
\ddmi users email_1
```

`\cmi` and `\ddmi` use the driver's index API and print the index name. They accept
only these forms (one field, one of the four types); compound, unique, partial or TTL
indexes need `mongosh`. They refuse a collection that does not exist (a typo never
creates one), refuse to drop `_id_`, and are disabled with `--read-only`. A view has no
indexes of its own, so `\dmi`, `\d view` and `\dc view` show none for it.

### Text Search

DBCrust provides powerful text search capabilities:

```sql
-- Search for documents containing specific terms
\search articles "mongodb tutorial"

-- Search across multiple fields
\search products "wireless bluetooth"

-- Search with complex terms
\search users "john developer senior"
```

**Text Search Features:**
- Full-text search using MongoDB `$text` operator
- Automatic index utilization if text indexes exist
- Multi-word search term support
- Results limited to 10 by default for performance

### Shell commands

Native MongoDB queries are typed as `db.<collection>…` shell commands (or with
`\find` and `\aggregate`). The arguments are **strict JSON**: keys and strings
are double-quoted, and there are no JavaScript values (`ObjectId(...)`,
`ISODate(...)`, regex literals). Use extended JSON instead:
`{"_id": {"$oid": "507f1f77bcf86cd799439011"}}`, `{"$date": "2024-01-15T10:30:00Z"}`.

```sql
db.users.find({"active": true, "age": {"$gte": 18}})
db.products.find({"category": "electronics"}, {"name": 1, "price": 1}).sort({"price": -1}).skip(20).limit(20)
db.orders.aggregate([{"$match": {"status": "completed"}}, {"$group": {"_id": "$user_id", "total": {"$sum": "$amount"}}}])
db.stats()
db.users
```

| Form | Meaning |
|------|---------|
| `db.<collection>` | the first 100 documents |
| `db.<collection>.find(filter, projection)` | `filter` and `projection` are JSON objects, both optional |
| `….sort({...})`, `….skip(n)`, `….limit(n)` | after `find`, in any order, each at most once; `sort` values are `1` or `-1` and keep the order you wrote them in; `limit` is a positive integer |
| `db.<collection>.aggregate([...])` | the pipeline is a JSON array of one-operator stage objects |
| `db.stats()` / `db.runCommand({ dbStats: 1 })` / `dbStats` | database statistics |

`find` returns at most 100 documents unless you give `limit(n)`. A limit of `0` is
rejected, because MongoDB treats it as "no limit". Anything outside this grammar
(another method, a trailing second statement, a JavaScript value) is an error;
DBCrust never runs a different query than the one you typed.

The same commands are available as backslash commands. Each argument is checked
before anything is sent:

```sql
\find users {"active": true, "age": {"$gte": 18}}
\find products {"category": "electronics"} {"name": 1, "price": 1} 20
\aggregate orders [{"$match": {"status": "completed"}}, {"$limit": 10}]
```

`\find <collection> [filter] [projection] [limit]` takes up to two JSON objects (they
may contain spaces) and an optional final positive integer.

**Columns.** The columns of a `find` are the union of the fields of the documents it
returned, so a field that only some documents have is still a column. With an
inclusion projection (`{"name": 1, "age": 1}`) the columns are exactly the fields you
asked for, in that order, with `_id` first unless you excluded it, and they are kept
even when no document matches. In a table a missing field is an empty cell and a BSON
`null` is `NULL`. In `-o json`, `-o jsonl` and Python both are `null`.

**Values in `json`, `jsonl`, `csv` and Python.** A date is RFC 3339 (`2026-01-01T00:00:00Z`,
milliseconds only when they are not zero), an ObjectId is its hex, and a binary is
`{"$binary":{"base64":"…","subType":"00"}}`. An array or a document is compact MongoDB
Extended JSON, whole, without the `JSON (2 elements, …)` header the table adds:

```bash
dbcrust mongodb://localhost/shop -o json -c 'db.users.find({"name":"Ada"},{"addr":1,"created":1,"_id":0})'
# {"columns":["addr","created"],"rows":[["{\"city\":\"Paris\"}","2026-01-01T00:00:00Z"]],"row_count":1,"truncated":false}
```

## 🏗 Data Types and Schema Handling

MongoDB's flexible schema is fully supported by DBCrust with intelligent type handling.

### Automatic Type Detection

DBCrust automatically detects and handles MongoDB's rich data types:

```javascript
// Example MongoDB document
{
  "_id": ObjectId("507f1f77bcf86cd799439011"),
  "name": "John Doe",           // String
  "age": 30,                    // Integer
  "salary": 75000.50,           // Double
  "active": true,               // Boolean
  "tags": ["developer", "senior"], // Array
  "profile": {                  // Nested Document
    "bio": "Software engineer",
    "location": "San Francisco"
  },
  "created_at": ISODate("2024-01-15T10:30:00Z"), // Date
  "metadata": null              // Null
}
```

### Column Detection and Display

The columns are the union of the fields of the documents a query returns:

```sql
SELECT * FROM users LIMIT 3;
```

**Output:**
```
╭─────────────────────┬────────────┬─────┬─────────────┬────────┬─────────────────┬──────────────────────┬─────────────────────╮
│ _id                 │ name       │ age │ salary      │ active │ tags            │ profile              │ created_at          │
├─────────────────────┼────────────┼─────┼─────────────┼────────┼─────────────────┼──────────────────────┼─────────────────────┤
│ 507f1f77bcf86cd7... │ John Doe   │ 30  │ 75000.5     │ true   │ ["developer"... │ {"bio":"Software"... │ 2024-01-15T10:30... │
│ 507f1f88bcf86cd7... │ Jane Smith │ 28  │ 82000.0     │ true   │ ["manager",...  │ {"bio":"Product"...  │ 2024-01-14T15:22... │
│ 507f1f99bcf86cd7... │ Bob Wilson │ 35  │ 68000.0     │ false  │ []              │ {}                   │ 2024-01-13T09:15... │
╰─────────────────────┴────────────┴─────┴─────────────┴────────┴─────────────────┴──────────────────────┴─────────────────────╯
```

### Handling Missing Fields

MongoDB's flexible schema means documents may have different fields:

```sql
-- Query handles documents with missing fields gracefully
SELECT name, email, phone FROM users;
-- Missing fields are empty cells in a table and null in -o json
```

## 🔧 Advanced Features

### ObjectId Handling

DBCrust automatically handles MongoDB ObjectIds:

```sql
-- Query by ObjectId (automatically detected and converted)
SELECT * FROM users WHERE _id = '507f1f77bcf86cd799439011';
-- → {"_id": ObjectId("507f1f77bcf86cd799439011")}   (24 hex digits only; other strings stay text)

-- ObjectIds display as hex strings for readability
```

### Array and Nested Document Querying

```sql
-- Query array fields
SELECT * FROM users WHERE tags IN ('developer', 'senior');
-- Works with MongoDB array matching

-- Query nested document fields (use dot notation in native MongoDB commands)
db.users.find({"profile.location": "San Francisco"})
```

### Performance Optimization

#### Index Usage

Create indexes outside DBCrust (`mongosh`, migrations); `\dc <collection>` shows what exists.

#### Query Limits

```sql
-- Always use LIMIT for large collections
SELECT * FROM large_collection LIMIT 100;

-- Default limits are applied automatically for safety
```

## 🐳 Docker Integration

DBCrust seamlessly integrates with MongoDB Docker containers:

### Container Discovery

```bash
# Interactive container selection
dbcrust docker://

# Expected output:
# Available database containers:
# 1. postgres-dev (postgres:13) - Port 5432 → 5433
# 2. mysql-test (mysql:8.0) - Port 3306 → 3307
# 3. mongodb-cache (mongo:7) - Port 27017 → 27018
# 4. clickhouse-analytics (clickhouse:latest) - Port 8123 → 8124
#
# Select container (1-4): 3
```

### Supported MongoDB Images

DBCrust automatically detects these MongoDB container images:

- `mongo` (official MongoDB)
- `mongodb` (alternative official)
- `bitnami/mongodb` (Bitnami MongoDB)
- Any image containing "mongo" in the name

### Docker Environment Variables

DBCrust reads standard MongoDB Docker environment variables:

| Variable | Purpose | Example |
|----------|---------|---------|
| `MONGO_INITDB_ROOT_USERNAME` | Root username | `admin` |
| `MONGO_INITDB_ROOT_PASSWORD` | Root password | `secret123` |
| `MONGO_INITDB_DATABASE` | Initial database | `myapp` |

## 🔒 Authentication and Security

### Connection String Authentication

```bash
# Basic authentication
dbcrust mongodb://user:password@localhost:27017/myapp

# Authentication database specification
dbcrust mongodb://user:pass@localhost:27017/myapp?authSource=admin

# SSL/TLS connection
dbcrust mongodb://user:pass@localhost:27017/myapp?ssl=true
```

### Session-based Security

```bash
# Save secure production connection
dbcrust mongodb+srv://user:pass@cluster.mongodb.net/prod
\ss mongo_production

# Reconnect without exposing credentials
dbcrust session://mongo_production
```

## 🚨 Troubleshooting

### Common Connection Issues

#### Connection Refused

```bash
# Error: Connection refused
# Solution: Check if MongoDB is running
docker ps | grep mongo
mongosh --eval "db.adminCommand('ping')"
```

#### Authentication Failed

```bash
# Error: Authentication failed
# Solutions:
# 1. Check credentials
dbcrust mongodb://correct_user:correct_pass@localhost:27017/myapp

# 2. Specify authentication database
dbcrust mongodb://user:pass@localhost:27017/myapp?authSource=admin
```

#### Database Not Found

```sql
-- Error: Database doesn't exist
-- Solution: Create the database first
CREATE DATABASE myapp;
\c myapp
```

### Query Issues

#### Empty Results

```sql
-- If queries return no results, check:
-- 1. Collection exists
\collections

-- 2. Collection has data
db.users.aggregate([{"$count": "n"}])

-- 3. Query conditions are correct
SELECT * FROM users LIMIT 5;
```

#### Performance Issues

```sql
-- For slow queries:
-- 1. Check if indexes exist
\dmi

-- 2. Create appropriate indexes (with mongosh)

-- 3. Use LIMIT for large result sets
SELECT * FROM large_collection LIMIT 100;
```

## 📋 Best Practices

### Query Optimization

1. **Always use LIMIT** for exploratory queries:
   ```sql
   SELECT * FROM users LIMIT 10;
   ```

2. **Create indexes** for frequently queried fields (with `mongosh`; `\dmi` lists them).

3. **Use specific field selection** when possible:
   ```sql
   SELECT name, email FROM users WHERE active = true;
   ```

### Database Design

1. **Use meaningful collection names:**
   ```sql
   CREATE COLLECTION user_profiles;  -- Good
   CREATE COLLECTION data;          -- Bad
   ```

2. **Create appropriate indexes early** (with `mongosh`).

3. **Plan for text search needs:** `\search` uses MongoDB's `$text` operator, which needs a text index created outside DBCrust.

### Session Management

1. **Save frequently used connections:**
   ```sql
   dbcrust mongodb://localhost:27017/myapp
   \ss local_dev

   dbcrust mongodb+srv://user:pass@cluster.mongodb.net/prod
   \ss production
   ```

2. **Use descriptive session names:**
   ```bash
   dbcrust session://mongo_local_dev    # Good
   dbcrust session://db1               # Bad
   ```

## 🎯 Complete Workflow Example

Here's a complete example showing MongoDB usage in DBCrust:

```bash
# 1. Connect to MongoDB
dbcrust mongodb://localhost:27017/ecommerce

# 2. Explore the database
\collections
\mstats

# 3. Examine collection structures
\dc users
\dc products
\dc orders

# 4. Query with advanced filtering
SELECT * FROM users
WHERE email LIKE '%@company.com'
  AND active = true
  AND role IN ('admin', 'manager')
LIMIT 20;

# 5. Perform text search
\search products "wireless bluetooth headphones"

# 6. Use native MongoDB aggregation
\aggregate orders [{"$match": {"status": "completed"}}, {"$group": {"_id": "$product_id", "total_sales": {"$sum": "$amount"}}}, {"$sort": {"total_sales": -1}}, {"$limit": 10}]

# 7. Database management
CREATE COLLECTION user_sessions;
DROP COLLECTION temp_imports;

# 8. Save session for future use
\ss ecommerce_local
```
