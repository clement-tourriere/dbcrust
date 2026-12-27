# <a name="authentication_methods"></a> 3. Authentication Options

Authentication allows only authorized users to access Oracle Database after
successful verification of their identity. This section details the various
Oracle Database authentication options supported in rust-oracledb.

## <a name="dbauthentication"></a> 3.1 Database Authentication

Database Authentication is the most basic authentication method that allows
users to connect to Oracle Database by using a valid database username and
their associated password. Oracle Database verifies the username and
password specified in the rust-oracledb connection method with the
information stored in the database. See [Database Authentication of Users] for
more information.

[Standalone connections](#standaloneconnection) and
[pooled connections](#connpooling) can be created in rust-oracledb using
database authentication. This can be done by specifying the database username
and the associated password in the
[Config::set_credentials()](crate::Config::set_credentials) method. An example
is:

```rust
// create configuration
let config = oracledb::Config::default()
    .set_credentials("hr", "password");
```

## <a name="proxyauth"></a> 3.2 Proxy Authentication

Proxy authentication allows a user (the "session user") to connect to Oracle
Database using the credentials of a "proxy user". Statements will run as the
session user. Proxy authentication is generally used in three-tier applications
where one user owns the schema while multiple end-users access the data. For
more information about proxy authentication, see the
[Oracle documentation][client access through a proxy].

An alternative to using proxy users is to set
[Connection::set_client_identifier](crate::Connection::set_client_identifier)
after connecting and use its value in statements and in the database, for
example for [monitoring](#endtoendtracing).

The following proxy examples use these schemas. The `mysessionuser`
schema is granted access to use the password of `myproxyuser`:

``` sql
CREATE USER myproxyuser IDENTIFIED BY myproxyuserpw;
GRANT CREATE SESSION TO myproxyuser;

CREATE USER mysessionuser IDENTIFIED BY itdoesntmatter;
GRANT CREATE SESSION TO mysessionuser;

ALTER USER mysessionuser GRANT CONNECT THROUGH myproxyuser;
```

After connecting to the database, the following query can be used to
show the session and proxy users:

``` sql
SELECT NVL(SYS_CONTEXT('USERENV', 'PROXY_USER'), 'None'),
       SYS_CONTEXT('USERENV', 'SESSION_USER')
FROM DUAL;
```

Standalone connection examples:

```rust
// Basic authentication without a proxy
let config = Config::default()
    .set_credentials("myproxyuser", "myproxyuserpw")
    .set_connect_string("localhost:1521/orclpdb")?;

let connection = oracledb::connect(config)?;
let row = connection.query_row(user_query, &[])?;
let proxy_user: String = row.get(0)?;
let session_user: String = row.get(1)?;
println!("PROXY_USER:   {}", proxy_user);   // PROXY_USER:   None
println!("SESSION_USER: {}", session_user); // SESSION_USER: MYPROXYUSER

// Basic authentication with a proxy
let config = Config::default()
    .set_credentials("myproxyuser[mysessionuser]", "myproxyuserpw")
    .set_connect_string("localhost:1521/orclpdb")?;

let connection = oracledb::connect(config)?;
let row = connection.query_row(user_query, &[])?;
let proxy_user: String = row.get(0)?;
let session_user: String = row.get(1)?;
println!("PROXY_USER:   {}", proxy_user);   // PROXY_USER:   MYPROXYUSER
println!("SESSION_USER: {}", session_user); // SESSION_USER: MYSESSIONUSER
```

Pooled connection examples:

```rust
// Basic authentication without a proxy
let pool_config = PoolConfig::default()
    .set_credentials("myproxyuser", "myproxyuserpw")
    .set_connect_string("localhost:1521/orclpdb")?;

let pool = oracledb::create_pool(pool_config)?;

let connection = pool.acquire()?;
let row = connection.query_row(user_query, &[])?;
let proxy_user: String = row.get(0)?;
let session_user: String = row.get(1)?;
println!("PROXY_USER:   {}", proxy_user);   // PROXY_USER:   None
println!("SESSION_USER: {}", session_user); // SESSION_USER: MYPROXYUSER

// Basic authentication with a proxy
let pool_config = PoolConfig::default()
    .set_credentials("myproxyuser[mysessionuser]", "myproxyuserpw")
    .set_connect_string("localhost:1521/orclpdb")?;

let pool = oracledb::create_pool(pool_config)?;

let connection = pool.acquire()?;
let row = connection.query_row(user_query, &[])?;
let proxy_user: String = row.get(0)?;
let session_user: String = row.get(1)?;
println!("PROXY_USER:   {}", proxy_user);   // PROXY_USER:   MYPROXYUSER
println!("SESSION_USER: {}", session_user); // SESSION_USER: MYSESSIONUSER
```

## <a name="tokenauth"></a> 3.3 Token-Based Authentication

Token Authentication allows users to connect to a database by using an
authentication token without having to enter a database username and password.
The authentication token must be valid for the connection to be successful.

The two token authentication methods supported by rust-oracledb are
[Oracle Cloud Infrastructure (OCI) Identity and Access Management (IAM)](#ociiamtokenauth)
and [Open Authorization (OAuth) 2.0](#oauthtokenauth).

### <a name="ociiamtokenauth"></a> 3.3.1 OCI IAM Token-Based Authentication

Token-based authentication allows Oracle Cloud Infrastructure (OCI) users to
authenticate to Oracle Database with Oracle Identity Access Management (IAM)
tokens.

Your application must obtain a valid security token and its associated
PEM-encoded private key through your OCI IAM authentication setup whenever it
needs to create a connection.

Rust-oracledb can use OCI IAM tokens to create standalone connections and
connection pools.

To create a standalone connection, set the OCI IAM token and the PEM-encoded
private key in
[Config::set_token_and_private_key()](crate::Config::set_token_and_private_key).
For example:

```rust
let config = Config::default()
    .set_token_and_private_key(iam_token, private_key_pem)
    .set_connect_string("localhost:1521/orclpdb")?;

let connection = oracledb::connect(config)?;
```

The token and private key must be non-empty. Rust-oracledb uses the private key
to sign the authentication request.

To create a connection pool, set the OCI IAM token and the PEM-encoded
private key in
[PoolConfig::set_token_and_private_key()](crate::PoolConfig::set_token_and_private_key).
For example:

```rust
let pool_config = PoolConfig::default()
    .set_token_and_private_key(iam_token, private_key_pem)
    .set_connect_string("localhost:1521/orclpdb")?;

let pool = oracledb::create_pool(pool_config)?;
```

### <a name="oauthtokenauth"></a> 3.3.2 OAuth 2.0 Token-Based Authentication

Oracle Cloud Infrastructure (OCI) users can be centrally managed in a Microsoft
Entra ID service. Open Authorization (OAuth 2.0) token authentication allows
users to authenticate to Oracle Database using Entra ID OAuth2 tokens. Ensure
that you have a Microsoft Azure account and your Oracle Database is registered
with Microsoft Entra ID. See
[Configuring the Oracle Database for Microsoft Entra ID Integration](#entraid)
for more information.

Your application must obtain a valid OAuth 2.0 access token from your identity
provider whenever it needs to create a connection.

Rust-oracledb can use OAuth 2.0 tokens to create standalone connections and
connection pools.

To create a standalone connection, set the OAuth 2.0 token in
[Config::set_token()](crate::Config::set_token). For example:

```rust
let config = Config::default()
    .set_token(&oauth_token)
    .set_connect_string("localhost:1521/orclpdb")?;

let connection = oracledb::connect(config)?;
```

To create a connection pool, set the OAuth 2.0 token in
[PoolConfig::set_token_and_private_key()](crate::PoolConfig::set_token_and_private_key).
For example:

```rust
let pool_config = PoolConfig::default()
    .set_token(&oauth_token)
    .set_connect_string("localhost:1521/orclpdb")?;

let pool = oracledb::create_pool(pool_config)?;
```

[client access through a proxy]: https://www.oracle.com/pls/topic/lookup?ctx=dblatest&id=GUID-D77D0D4A-7483-423A-9767-CBB5854A15CC
[Database Authentication of Users]: https://www.oracle.com/pls/topic/lookup?ctx=dblatest&id=GUID-1F783131-CD1C-4EA0-9300-C132651B0700
[entraid]: https://www.oracle.com/pls/topic/lookup?ctx=dblatest&id=GUID-0A60F22D-56A3-408D-8EC8-852C38C159C0
