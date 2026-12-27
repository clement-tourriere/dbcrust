Rust-oracledb Driver Documentation.

# Table of Contents

The rust-oracledb driver is an open source Rust module that enables quick and
easy access to Oracle Database for Rust applications without the use of Oracle
Client libraries. It is lightweight and high-performance. The module is
maintained by Oracle.

This is a pre-release of rust-oracledb, intended to provide early access to
the driver and gather user feedback. The APIs and functionalities are subject
to change as development continues.

You can use assistive technology products, such as screen readers, while you
work with the rust-oracledb documentation. You can also use the keyboard
instead of the mouse.

**User Guide**

1. [Rust-oracledb Driver for Oracle Database](#introduction)

   1.1 [Architecture](#architecture)

   1.2 [Installing rust-oracledb](#installing)
   - 1.2.1 [Installation Requirements](#instreq)
   - 1.2.2 [Installation](#installation)

   1.3 [Feature Highlights of rust-oracledb](#featurehighlights)

2. [Connecting to Oracle Database](#connhandling)

   2.1 [Create a Basic Configuration](#basicconfig)

   2.2 [Oracle Net Services Connection Strings](#connstr)
   - 2.2.1 [Easy Connect Syntax for Connection Strings](#easyconnect)
   - 2.2.2 [Connect Descriptors](#conndescriptor)
   - 2.2.3 [TNS Aliases for Connection Strings](#netservice)
   - 2.2.4 [Optional Oracle Net Configuration File](#optnetfile)
   - 2.2.5 [JDBC and Oracle SQL Developer Connection Strings](#jdbcconnstring)

   2.3 [Standalone Connections](#standaloneconnection)
   - 2.3.1 [Creating a Standalone Connection](#createstandaloneconnection)
   - 2.3.2 [Closing Connections](#closeconnection)

   2.4 [Authenticating to Oracle Database](#authentication)
   - 2.4.1 [Database Authentication](#dbauthentication)
   - 2.4.2 [Proxy Authentication](#proxyauth)
   - 2.4.3 [Token-Based Authentication](#tokenauth)
     - 2.4.3.1 [OCI IAM Token-Based Authentication](#ociiamtokenauth)
     - 2.4.3.2 [OAuth 2.0 Token-Based Authentication](#oauthtokenauth)

   2.5 [Connection Pooling](#connpooling)
   - 2.5.1 [Create a Basic Pool Configuration](#basicpoolconfig)
   - 2.5.2 [Creating a Connection Pool](#createconnpool)
   - 2.5.3 [Getting Connections from a Pool](#getconnpool)
   - 2.5.4 [Returning Connections to a Pool](#returnconnpool)
   - 2.5.5 [Closing a Connection Pool](#closeconnpool)
   - 2.5.6 [Connection Pool Sizing](#connpoolsize)
     - 2.5.6.1 [Connection Pool Growth](#connpoolgrowth)
   - 2.5.7 [Pool Connection Health](#poolhealth)

   2.6 [Database Resident Connection Pooling (DRCP)](#drcp)
   - 2.6.1 [Enabling DRCP in Oracle Database](#enabledrcp)
   - 2.6.2 [Configuring Applications to Use DRCP](#configuredrcp)

   2.7 [Deep Data Security](#deepdatasecurity)
   - 2.7.1 [Creating an End-User Security Context Payload](#createendusersecctx)
   - 2.7.2 [Setting an End-User Security Context Payload](#setendusersecctx)
   - 2.7.3 [Clearing an End-User Security Context Payload](#clearendusersecctx)

   2.8 [Privileged Connections](#privilegedconn)

   2.9 [Securely Encrypting Network Traffic to Oracle Database](#netencrypt)

   2.10 [Resetting Passwords](#resetpassword)

   2.11 [Connecting to Oracle Cloud Autonomous Databases](#autonomousdb)
   - 2.11.1 [One-way TLS Connection to Oracle Autonomous Database](#onewaytls)
     - 2.11.1.1 [Allowing One-way TLS Access to Oracle Autonomous Database](#allowonewaytls)
     - 2.11.1.2 [Connecting with One-way TLS](#connectonewaytls)
   - 2.11.2 [Mutual TLS (mTLS) Connection to Oracle Autonomous Database](#twowaytls)
     - 2.11.2.1 [Allowing mTLS Access to Oracle Autonomous Database](#allowmtls)
     - 2.11.2.2 [Downloading the Database Wallet](#getwallet)
     - 2.11.2.3 [Connecting with mTLS](#connectmtls)
     - 2.11.2.4 [Using the Easy Connect Syntax with Oracle Autonomous Database](#easyconnectadb)
     - 2.11.2.5 [Creating a PEM File](#createpem)

3. [Authentication Options](#authentication_methods)

   3.1 [Database Authentication](#dbauthentication)

   3.2 [Proxy Authentication](#proxyauth)

   3.3 [Token-Based Authentication](#tokenauth)
   - 3.3.1 [OCI IAM Token-Based Authentication](#ociiamtokenauth)
   - 3.3.2 [OAuth 2.0 Token-Based Authentication](#oauthtokenauth)

4. [Executing SQL](#sqlexecution)

   4.1 [SELECT Statements](#sqlqueries)
   - 4.1.1 [Fetching a Single Row](#fetchsinglerow)
   - 4.1.2 [Fetching Multiple Rows](#fetchmultiplerows)
   - 4.1.3 [Getting Row Values](#gettingrowvalues)
   - 4.1.4 [Fetch Data Types](#defaultfetchtypes)
   - 4.1.5 [Limiting Rows](#rowlimit)

   4.2 [INSERT and UPDATE Statements](#dml)

   4.3 [Building and Inspecting Statements](#statementbuilding)
   - 4.3.1 [Inspecting a Statement](#statementinspecting)

   4.4 [Dynamic SQL Construction and Validation](#validatingsql)
   - 4.4.1 [Quoting SQL Identifiers](#quotenames)
   - 4.4.2 [Quoting Literals](#quoteliterals)
   - 4.4.3 [Validating Simple SQL Names](#validatesimplesqlnames)
   - 4.4.4 [Validating Qualified SQL Names](#validatequalifiedsqlnames)

5. [Executing PL/SQL](#plsqlexecution)

   5.1 [PL/SQL Stored Procedures](#plsqlproc)

   5.2 [PL/SQL Stored Functions](#plsqlfunc)

   5.3 [Anonymous PL/SQL Blocks](#anonplsql)

   5.4 [REF CURSORs](#refcursor)

   5.5 [Passing NULL values to PL/SQL](#plsqlnull)

   5.6 [Creating Stored Procedures and Packages](#storedprocpkg)
   - 5.6.1 [PL/SQL Compilation Warnings](#plsqlwarning)

   5.7 [Using DBMS_OUTPUT](#dbmsoutput)

   5.8 [Edition-Based Redefinition (EBR)](#ebr)

6. [Using Bind Variables](#bind)

   6.1 [Binding by Name or Position](#binding)
   - 6.1.1 [Bind by Name](#bindbyname)
   - 6.1.2 [Bind by Position](#bindbyposition)

   6.2 [Duplicate Bind Variable Placeholders](#dupbindplaceholders)

   6.3 [Bind Direction](#binddir)

   6.4 [Binding OUT Values by Database Type](#outbindtypes)

   6.5 [Binding Null Values](#bindnull)

   6.6 [Binding ROWID Values](#bindrowid)

   6.7 [Binding UROWID Values](#bindurowid)

   6.8 [DML RETURNING Bind Variables](#dml-returning-bind)

   6.9 [Binding Multiple Values to a SQL WHERE IN Clause](#multiplevalueswherein)
   - 6.9.1 [Binding a Large Number of Items in an IN List](#bindinlist)

   6.10 [Binding Column and Table Names](#bindcoltblnames)

7. [Executing Batch Statements and Bulk Loading](#batchstmnt)

   7.1 [Batch Statement Execution](#batchstmntexec)
   - 7.1.1 [Batch Execution of SQL](#batchstmntexecsql)
   - 7.1.2 [Batch Execution of PL/SQL](#batchplsql)

   7.2 [Identifying Affected Rows](#identifyaffectedrows)

   7.3 [DML RETURNING](#dmlreturning)

8. [Managing Transactions](#txnmgmnt)

9. [Tuning rust-oracledb](#tuning)

   9.1 [Tuning Fetch Performance](#tuningfetch)

   9.2 [Database Round-trips](#roundtrips)
   - 9.2.1 [Finding the Number of Round-Trips](#numroundtrips)

   9.3 [Statement Caching](#stmtcache)
   - 9.3.1 [Setting the Statement Cache](#setstmtcache)
   - 9.3.2 [Tuning the Statement Cache](#tunestmtcache)
   - 9.3.3 [Disabling the Statement Cache](#disablestmtcache)

10. [Using CLOB, NCLOB, and BLOB](#lob)

    10.1 [Simple Inserting and Querying of LOBs](#simplelobs)

    10.2 [Inserting and Querying Using LOB Locator](#loblocator)

11. [Using JSON Data](#jsondatatype)

    11.1 [Inserting Oracle Database JSON Type](#insertjsondatatype)

    11.2 [Fetching Oracle Database JSON Type](#fetchjsondatatype)

    11.3 [IN Bind Type Mapping](#inbindtypemapping)

    11.4 [Query and OUT Bind Type Mapping](#outbindtypemapping)

    11.5 [SQL/JSON Path Expressions](#pathexpr)

    11.6 [Accessing Relational Data as JSON](#accessrelationaldata)

    11.7 [JSON-Relational Duality Views](#jsondualityviews)

12. [Using INTERVAL Data](#intervaldatatype)

    12.1 [Using INTERVAL YEAR TO MONTH Data](#intervalym)
    - 12.1.1 [Inserting INTERVAL YEAR TO MONTH Data](#insertintervalym)
    - 12.1.2 [Fetching INTERVAL YEAR TO MONTH Data](#fetchintervalym)

    12.2 [Using INTERVAL DAY TO SECOND Data](#intervalds)
    - 12.2.1 [Inserting INTERVAL DAY TO SECOND Data](#insertintervalds)
    - 12.2.2 [Fetching INTERVAL DAY TO SECOND Data](#fetchintervalds)

13. [Using VECTOR Data](#vectors)

    13.1 [Using FLOAT32, FLOAT64, and INT8 Vectors](#intfloatformat)
     - 13.1.1 [Inserting FLOAT32, FLOAT64, and INT8 Vectors](#insertintfloatformat)
     - 13.1.2 [Fetching FLOAT32, FLOAT64, and INT8 Vectors](#fetchintfloatformat)

    13.2 [Using BINARY Vectors](#binaryformat)
    - 13.2.1 [Inserting BINARY Vectors](#insertbinaryvector)
    - 13.2.2 [Fetching BINARY Vectors](#fetchbinaryvector)

    13.3 [Using SPARSE Vectors](#sparsevectors)
    - 13.3.1 [Inserting SPARSE Vectors](#insertsparsevectors)
    - 13.3.2 [Fetching Sparse Vectors](#fetchsparsevectors)

14. [Using Database Objects and Collections](#dbobjects)

    14.1 [Inserting Database Objects and Collections](#insertobject)

    14.2 [Fetching Database Objects and Collections](#fetchobject)

15. [Using Apache Arrow Data](#arrowdata)

    15.1 [Inserting Arrow Data](#insertingarrowdata)
    - 15.1.1 [Arrow Bind Type Mapping](#arrowbindtypemapping)

    15.2 [Fetching Arrow Data](#fetchingarrowdata)
    - 15.2.1 [Arrow Fetch Type Mapping](#arrowfetchtypemapping)
    - 15.2.2 [Requesting an Arrow Schema](#arrowrequestedschema)

16. [High Availability with rust-oracledb](#highavailability)

    16.1 [General HA Recommendations](#harecommend)

    16.2 [Network Configuration](#hanetwork)

17. [Character Sets and Globalization](#globalization)

    17.1 [Database Character Set](#dbcharset)

    17.2 [Database National Character Set](#dbnationalcharset)

    17.3 [Setting the Client Character Set](#setclientcharset)

18. [Tracing rust-oracledb](#tracingsql)

    18.1 [Application Tracing](#applntracing)
    - 18.1.1 [Oracle Database End-to-End Tracing](#endtoendtracing)
    - 18.1.2 [Using Connection Identifiers](#connectionid)
    - 18.1.3 [Tracing Bind Values](#tracingbind)
    - 18.1.4 [Database Views for Tracing rust-oracledb](#dbviews)
      - 18.1.4.1 [V$SESSION](#vsession)
      - 18.1.4.2 [V$SESSION_CONNECT_INFO](#vsessionconninfo)

    18.2 [Low Level Rust-oracledb Driver Tracing](#lowleveltracing)

19. [Appendix A: Oracle Database Features Supported by rust-oracledb](#appendixa)

**Release Notes**

[rust-oracledb Release Notes](#releasenotes)

**API Manual**

The API reference is generated by rustdoc from the public Rust items exported by
the crate and includes the following sections:

- [Structs](../index.html#structs)
- [Enums](../index.html#enums)
- [Traits](../index.html#traits)
- [Functions](../index.html#functions)
- [Constants](../index.html#constants)
