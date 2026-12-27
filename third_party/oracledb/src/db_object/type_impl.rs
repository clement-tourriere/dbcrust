//-----------------------------------------------------------------------------
// Copyright (c) 2026, Oracle and/or its affiliates.
//
// This software is dual-licensed to you under the Universal Permissive License
// (UPL) 1.0 as shown at https://oss.oracle.com/licenses/upl and Apache License
// 2.0 as shown at http://www.apache.org/licenses/LICENSE-2.0. You may choose
// either license.
//
// If you elect to accept the software under the Apache License, Version 2.0,
// the following applies:
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//-----------------------------------------------------------------------------

//-----------------------------------------------------------------------------
// type_impl.rs
//
// Implementation details for database object types.
//-----------------------------------------------------------------------------

use std::fmt;
use std::sync::Arc;
use std::sync::OnceLock;

use super::AssociativeArray;
use super::DbObject;
use super::NestedTable;
use super::Varray;

use crate::bind_params::BindParameters;
use crate::client::Client;
use crate::client::ClientRef;
use crate::constants;
use crate::cursor::Cursor;
use crate::db_type::DbType;
use crate::db_value::ToDbValue;
use crate::error::Error;
use crate::metadata::Metadata;
use crate::read_buffer::ReadBuffer;
use crate::row::Row;
use crate::row_sink::DefaultRowSink;
use crate::row_sink::RowSink;

const TTC_OBJ_ASSOCIATIVE_ARRAY: u8 = 1;
const TTC_OBJ_NESTED_TABLE: u8 = 2;
const TTC_OBJ_VARRAY: u8 = 3;

const SQL_GET_COLUMNS: &str = r#"
    select
        column_name as "name",
        data_type as "type_name",
        data_type_owner as "type_owner",
        case
            when data_type in
                    ('CHAR', 'NCHAR', 'VARCHAR2', 'NVARCHAR2', 'RAW')
                then data_length
            else 0
        end as "max_size",
        case
            when data_precision is null and data_scale is null
                then 0
            when data_precision is null and data_type = 'NUMBER'
                then 38
            when data_precision is null and data_type != 'NUMBER'
                then 0
            else data_precision
        end as "precision",
        case
            when data_precision is null and data_scale is null
                    and data_type = 'NUMBER'
                then -127
            when data_scale is null
                then 0
            else data_scale
        end as "scale"
    from all_tab_cols
    where owner = :owner
      and table_name = substr(:name, 1, length(:name) - 8)
      and hidden_column != 'YES'
    order by column_id"#;

const SQL_GET_ELEMENT_OBJECT_TYPE_NO_PACKAGE: &str = r#"
    select
        elem_type_owner as "schema",
        null as "package_name",
        elem_type_name as "name"
    from all_coll_types
    where owner = :owner and type_name = :name"#;

const SQL_GET_ELEMENT_OBJECT_TYPE_WITH_PACKAGE: &str = r#"
    select
        elem_type_owner as "schema",
        elem_type_package as "package_name",
        elem_type_name as "name"
    from all_plsql_coll_types
    where owner = :owner
      and package_name = :package_name
      and type_name = :name"#;

const SQL_GET_ELEMENT_TYPE_NO_PACKAGE: &str = r#"
    select elem_type_name
    from all_coll_types
    where owner = :owner and type_name = :name"#;

const SQL_GET_ELEMENT_TYPE_WITH_PACKAGE: &str = r#"
    select elem_type_name
    from all_plsql_coll_types
    where owner = :owner
      and package_name = :package_name
      and type_name = :name"#;

const SQL_GET_SHAPE: &str = r#"
    declare
        t_Instantiable              varchar2(3);
        t_SuperTypeOwner            varchar2(128);
        t_SuperTypeName             varchar2(128);
        t_SubTypeRefCursor          sys_refcursor;
        t_Pos                       pls_integer;
    begin
        :ret_val := dbms_pickler.get_type_shape(:full_name, :oid,
            :version, :tds, t_Instantiable, t_SuperTypeOwner,
            t_SuperTypeName, :attrs_rc, t_SubTypeRefCursor);
        :package_name := null;
        if substr(:full_name, length(:full_name) - 7) = '%ROWTYPE' then
            t_Pos := instr(:full_name, '.');
            :schema := substr(:full_name, 1, t_Pos - 1);
            :name := substr(:full_name, t_Pos + 1);
        else
            begin
                select owner, type_name
                into :schema, :name
                from all_types
                where type_oid = :oid;
            exception
            when no_data_found then
                begin
                    select owner, package_name, type_name
                    into :schema, :package_name, :name
                    from all_plsql_types
                    where type_oid = :oid;
                exception
                when no_data_found then
                    null;
                end;
            end;
        end if;
    end;"#;

// TDS types
const TTC_OBJ_TDS_TYPE_BINARY_DOUBLE: u8 = 45;
const TTC_OBJ_TDS_TYPE_BINARY_FLOAT: u8 = 37;
const TTC_OBJ_TDS_TYPE_BLOB: u8 = 30;
const TTC_OBJ_TDS_TYPE_BOOLEAN: u8 = 8;
const TTC_OBJ_TDS_TYPE_CHAR: u8 = 1;
const TTC_OBJ_TDS_TYPE_CLOB: u8 = 29;
const TTC_OBJ_TDS_TYPE_COLLECTION: u8 = 28;
const TTC_OBJ_TDS_TYPE_DATE: u8 = 2;
const TTC_OBJ_TDS_TYPE_EMBED_ADT_INFO: u8 = 44;
const TTC_OBJ_TDS_TYPE_END_EMBED_ADT: u8 = 40;
const TTC_OBJ_TDS_TYPE_FLOAT: u8 = 5;
const TTC_OBJ_TDS_TYPE_INTERVAL: u8 = 24;
const TTC_OBJ_TDS_TYPE_NUMBER: u8 = 6;
const TTC_OBJ_TDS_TYPE_OBJECT: u8 = 27;
const TTC_OBJ_TDS_TYPE_RAW: u8 = 19;
const TTC_OBJ_TDS_TYPE_START_EMBED_ADT: u8 = 39;
const TTC_OBJ_TDS_TYPE_SUBTYPE_MARKER: u8 = 43;
const TTC_OBJ_TDS_TYPE_TIMESTAMP: u8 = 21;
const TTC_OBJ_TDS_TYPE_TIMESTAMP_LTZ: u8 = 33;
const TTC_OBJ_TDS_TYPE_TIMESTAMP_TZ: u8 = 23;
const TTC_OBJ_TDS_TYPE_VARCHAR: u8 = 7;

/// Identifies a database object type by its qualified name.
#[derive(Clone, Debug)]
pub(crate) struct DbObjectTypeIdentity {
    pub(crate) name: String,
    pub(crate) package_name: Option<String>,
    pub(crate) schema: String,
}

impl DbObjectTypeIdentity {
    /// Reports whether the identity refers to the built-in XML type.
    pub(crate) fn is_xmltype(&self) -> bool {
        self.schema == "SYS"
            && self.package_name.is_none()
            && self.name == "XMLTYPE"
    }

    /// Returns a quoted name suitable for database type discovery.
    pub(crate) fn lookup_name(&self) -> String {
        let (name, suffix) = match self.name.strip_suffix("%ROWTYPE") {
            Some(name) => (name, "%ROWTYPE"),
            None => (self.name.as_str(), ""),
        };
        let schema = self.schema.replace('"', "\"\"");
        let name = name.replace('"', "\"\"");
        match &self.package_name {
            Some(package) => {
                let package = package.replace('"', "\"\"");
                format!("\"{schema}\".\"{package}\".\"{name}\"{suffix}")
            }
            None => format!("\"{schema}\".\"{name}\"{suffix}"),
        }
    }

    /// Returns the fully qualified database object type name.
    pub(crate) fn fqn(&self) -> String {
        match &self.package_name {
            Some(package) => {
                format!("{}.{package}.{}", self.schema, self.name)
            }
            None => format!("{}.{}", self.schema, self.name),
        }
    }
}

/// Descriptor read from an attribute in a TDS packed data structure.
struct DbObjectTypeDescriptorAttr {
    db_type: &'static DbType,
    max_size: u32,
    precision: u8,
    scale: i8,
}

impl DbObjectTypeDescriptorAttr {
    /// Parses a single TDS descriptor attribute.
    fn parse(buf: &mut ReadBuffer) -> Result<Option<Self>, Error> {
        let attr_type = loop {
            let attr_type = buf.read_u8()?;
            if attr_type == TTC_OBJ_TDS_TYPE_EMBED_ADT_INFO {
                buf.read_u8()?;
            } else if attr_type != TTC_OBJ_TDS_TYPE_SUBTYPE_MARKER {
                break attr_type;
            }
        };
        let mut csfrm = 0;
        let mut max_size = 0;
        let mut precision = 0;
        let mut scale = 0;
        let ora_type_num = match attr_type {
            TTC_OBJ_TDS_TYPE_NUMBER => {
                precision = buf.read_i8()? as u8;
                scale = buf.read_i8()?;
                constants::ORA_TYPE_NUM_NUMBER
            }
            TTC_OBJ_TDS_TYPE_FLOAT => {
                buf.read_bytes(1)?;
                constants::ORA_TYPE_NUM_NUMBER
            }
            TTC_OBJ_TDS_TYPE_VARCHAR | TTC_OBJ_TDS_TYPE_CHAR => {
                max_size = buf.read_u16be()?.into();
                csfrm = buf.read_u8()? & 0x7f;
                buf.read_bytes(2)?;
                if attr_type == TTC_OBJ_TDS_TYPE_VARCHAR {
                    constants::ORA_TYPE_NUM_VARCHAR
                } else {
                    constants::ORA_TYPE_NUM_CHAR
                }
            }
            TTC_OBJ_TDS_TYPE_RAW => {
                max_size = buf.read_u16be()?.into();
                constants::ORA_TYPE_NUM_RAW
            }
            TTC_OBJ_TDS_TYPE_BINARY_FLOAT => {
                constants::ORA_TYPE_NUM_BINARY_FLOAT
            }
            TTC_OBJ_TDS_TYPE_BINARY_DOUBLE => {
                constants::ORA_TYPE_NUM_BINARY_DOUBLE
            }
            TTC_OBJ_TDS_TYPE_DATE => constants::ORA_TYPE_NUM_DATE,
            TTC_OBJ_TDS_TYPE_TIMESTAMP => {
                scale = buf.read_i8()?;
                constants::ORA_TYPE_NUM_TIMESTAMP
            }
            TTC_OBJ_TDS_TYPE_TIMESTAMP_LTZ => {
                scale = buf.read_i8()?;
                constants::ORA_TYPE_NUM_TIMESTAMP_LTZ
            }
            TTC_OBJ_TDS_TYPE_TIMESTAMP_TZ => {
                scale = buf.read_i8()?;
                constants::ORA_TYPE_NUM_TIMESTAMP_TZ
            }
            TTC_OBJ_TDS_TYPE_BOOLEAN => constants::ORA_TYPE_NUM_BOOLEAN,
            TTC_OBJ_TDS_TYPE_CLOB => {
                csfrm = constants::CS_FORM_IMPLICIT;
                constants::ORA_TYPE_NUM_CLOB
            }
            TTC_OBJ_TDS_TYPE_BLOB => constants::ORA_TYPE_NUM_BLOB,
            TTC_OBJ_TDS_TYPE_OBJECT => {
                buf.read_bytes(5)?;
                constants::ORA_TYPE_NUM_OBJECT
            }
            TTC_OBJ_TDS_TYPE_INTERVAL => {
                let interval_type = buf.read_u8()?;
                scale = buf.read_i8()?;
                precision = buf.read_u8()?;
                match interval_type {
                    7 => constants::ORA_TYPE_NUM_INTERVAL_YM,
                    10 => constants::ORA_TYPE_NUM_INTERVAL_DS,
                    _ => return Err(Error::unsupported_tds_type(attr_type)),
                }
            }
            TTC_OBJ_TDS_TYPE_START_EMBED_ADT => {
                while Self::parse(buf)?.is_some() {}
                constants::ORA_TYPE_NUM_OBJECT
            }
            TTC_OBJ_TDS_TYPE_END_EMBED_ADT => return Ok(None),
            _ => {
                return Err(Error::unsupported_tds_type(attr_type));
            }
        };
        let db_type = DbType::from_ora_type_and_csfrm(ora_type_num, csfrm);
        Ok(Some(Self { db_type, max_size, precision, scale }))
    }
}

/// A set of descriptors read from a TDS packed data structure.
struct DbObjectTypeDescriptor {
    attrs: Vec<DbObjectTypeDescriptorAttr>,
    element_attr: Option<DbObjectTypeDescriptorAttr>,
    collection_type: Option<u8>,
    max_elements: u32,
}

impl DbObjectTypeDescriptor {
    /// Parses the TDS packed data structure.
    fn parse(bytes: &[u8], num_expected_attrs: usize) -> Result<Self, Error> {
        let mut buf = ReadBuffer::new(bytes);
        let _end_offset = buf.read_bytes(4)?;
        let _version_opcode_and_version = buf.read_bytes(2)?;
        let _unknown = buf.read_bytes(2)?;
        let num_attrs = buf.read_u16be()? as usize;
        let _tds_attributes = buf.read_bytes(1)?;
        let _start_adt_opcode = buf.read_bytes(1)?;
        let _adt_number = buf.read_bytes(2)?;
        let _index_table_offset = buf.read_bytes(4)?;
        let pos = buf.get_pos();
        let is_collection =
            num_attrs == 1 && buf.read_u8()? == TTC_OBJ_TDS_TYPE_COLLECTION;
        if is_collection {
            let element_pos = buf.read_u32be()? as usize;
            let max_elements = buf.read_u32be()?;
            let collection_type = buf.read_u8()?;
            buf.set_pos(element_pos);
            let element_attr = DbObjectTypeDescriptorAttr::parse(&mut buf)?;
            Ok(Self {
                attrs: Vec::new(),
                element_attr,
                collection_type: Some(collection_type),
                max_elements,
            })
        } else {
            buf.set_pos(pos);
            let mut attrs = Vec::with_capacity(num_expected_attrs);
            for _ in 0..num_expected_attrs {
                let attr = DbObjectTypeDescriptorAttr::parse(&mut buf)?
                    .ok_or_else(Error::unexpected_result)?;
                attrs.push(attr);
            }
            Ok(Self {
                attrs,
                element_attr: None,
                collection_type: None,
                max_elements: 0,
            })
        }
    }
}

/// Identifies type metadata found by calling dbms_pickler.get_type_shape().
struct DbObjectTypeBody {
    attrs: Arc<Vec<Metadata>>,
    element_metadata: Option<Metadata>,
    collection_type: Option<u8>,
    max_elements: u32,
    oid: Vec<u8>,
    version: u16,
}

impl DbObjectTypeBody {
    /// Returns the driver datatype corresponding to a dictionary type name.
    fn db_type_from_name(name: &str) -> Result<&'static DbType, Error> {
        let db_type = match name {
            "BFILE" => crate::DB_TYPE_BFILE,
            "BINARY_DOUBLE" => crate::DB_TYPE_BINARY_DOUBLE,
            "BINARY_FLOAT" => crate::DB_TYPE_BINARY_FLOAT,
            "BINARY_INTEGER"
            | "PL/SQL BINARY INTEGER"
            | "PL/SQL PLS INTEGER" => crate::DB_TYPE_BINARY_INTEGER,
            "BLOB" => crate::DB_TYPE_BLOB,
            "BOOLEAN" | "PL/SQL BOOLEAN" => crate::DB_TYPE_BOOLEAN,
            "CHAR" => crate::DB_TYPE_CHAR,
            "CLOB" => crate::DB_TYPE_CLOB,
            "DATE" => crate::DB_TYPE_DATE,
            "INTERVAL DAY TO SECOND" => crate::DB_TYPE_INTERVAL_DS,
            "INTERVAL YEAR TO MONTH" => crate::DB_TYPE_INTERVAL_YM,
            "NCHAR" => crate::DB_TYPE_NCHAR,
            "NCLOB" => crate::DB_TYPE_NCLOB,
            "NUMBER" => crate::DB_TYPE_NUMBER,
            "NVARCHAR2" => crate::DB_TYPE_NVARCHAR,
            "RAW" => crate::DB_TYPE_RAW,
            "ROWID" => crate::DB_TYPE_ROWID,
            "TIMESTAMP" => crate::DB_TYPE_TIMESTAMP,
            "TIMESTAMP WITH LOCAL TIME ZONE" | "TIMESTAMP WITH LOCAL TZ" => {
                crate::DB_TYPE_TIMESTAMP_LTZ
            }
            "TIMESTAMP WITH TIME ZONE" | "TIMESTAMP WITH TZ" => {
                crate::DB_TYPE_TIMESTAMP_TZ
            }
            "UROWID" => crate::DB_TYPE_UROWID,
            "VARCHAR2" => crate::DB_TYPE_VARCHAR,
            _ => {
                return Err(Error::unsupported_object_metadata_type(name));
            }
        };
        Ok(db_type)
    }

    /// Returns the data type of a collection that is CLOB or NCLOB as this
    /// information is not provided in the TDS.
    fn get_element_clob_type(
        client: &mut Client,
        client_ref: &ClientRef,
        identity: &DbObjectTypeIdentity,
    ) -> Result<&'static DbType, Error> {
        let sql = if identity.package_name.is_some() {
            SQL_GET_ELEMENT_TYPE_WITH_PACKAGE
        } else {
            SQL_GET_ELEMENT_TYPE_NO_PACKAGE
        };
        let mut named_params: Vec<(&str, &dyn ToDbValue)> =
            vec![("owner", &identity.schema), ("name", &identity.name)];
        if let Some(package_name) = identity.package_name.as_ref() {
            named_params.push(("package_name", package_name));
        }
        let rows = client.fetch_all_rows_internal(
            client_ref,
            sql,
            BindParameters::SingleRowNamed(&named_params),
        )?;
        let name: &str =
            rows.first().ok_or_else(Error::no_data_found)?.get(0)?;
        Self::db_type_from_name(name)
    }

    /// Returns element metadata.
    fn get_element_metadata(
        client: &mut Client,
        client_ref: &ClientRef,
        identity: &DbObjectTypeIdentity,
        tds_descriptor: &DbObjectTypeDescriptor,
    ) -> Result<Option<Metadata>, Error> {
        if let Some(ref attr) = tds_descriptor.element_attr {
            let mut db_type = attr.db_type;
            if attr.db_type == crate::DB_TYPE_CLOB {
                db_type =
                    Self::get_element_clob_type(client, client_ref, identity)?;
            }
            let mut metadata = Metadata::new_object_field(
                client,
                String::new(),
                db_type,
                attr.max_size,
                attr.precision,
                attr.scale,
            );
            if db_type == crate::DB_TYPE_OBJECT {
                let element_identity = Self::get_element_object_identity(
                    client, client_ref, identity,
                )?;
                let mut row_sink = DefaultRowSink::new();
                metadata.set_db_object_type_from_identity(
                    client,
                    element_identity,
                    &mut row_sink,
                );
                row_sink
                    .populate_pending_db_object_types(client, client_ref)?;
            }
            Ok(Some(metadata))
        } else {
            Ok(None)
        }
    }

    /// Returns the object identity of the element type.
    fn get_element_object_identity(
        client: &mut Client,
        client_ref: &ClientRef,
        identity: &DbObjectTypeIdentity,
    ) -> Result<DbObjectTypeIdentity, Error> {
        let sql = if identity.package_name.is_some() {
            SQL_GET_ELEMENT_OBJECT_TYPE_WITH_PACKAGE
        } else {
            SQL_GET_ELEMENT_OBJECT_TYPE_NO_PACKAGE
        };
        let mut named_params: Vec<(&str, &dyn ToDbValue)> =
            vec![("owner", &identity.schema), ("name", &identity.name)];
        if let Some(package_name) = identity.package_name.as_ref() {
            named_params.push(("package_name", package_name));
        }
        let rows = client.fetch_all_rows_internal(
            client_ref,
            sql,
            BindParameters::SingleRowNamed(&named_params),
        )?;
        let row = rows.first().ok_or_else(Error::no_data_found)?;
        Ok(DbObjectTypeIdentity {
            schema: row.get("schema")?,
            package_name: row.get("package_name")?,
            name: row.get("name")?,
        })
    }

    /// Returns the metadata for all object attributes.
    fn get_object_attrs(
        client: &mut Client,
        client_ref: &ClientRef,
        rows: Vec<Row>,
        tds_descriptor: &DbObjectTypeDescriptor,
    ) -> Result<Vec<Metadata>, Error> {
        let mut attrs = Vec::with_capacity(rows.len());
        let mut row_sink = DefaultRowSink::new();
        for (mut row, tds_attr) in rows.into_iter().zip(&tds_descriptor.attrs)
        {
            let name: Option<String> = row.take(1)?;
            let Some(name) = name else {
                continue;
            };
            let type_owner: Option<String> = row.take(4)?;
            let metadata = if let Some(schema) = type_owner {
                let identity = DbObjectTypeIdentity {
                    schema,
                    package_name: row.take(5)?,
                    name: row.take(3)?,
                };
                let mut metadata = Metadata::new_object_field(
                    client,
                    name,
                    crate::DB_TYPE_OBJECT,
                    0,
                    0,
                    0,
                );
                metadata.set_db_object_type_from_identity(
                    client,
                    identity,
                    &mut row_sink,
                );
                metadata
            } else {
                let type_name: String = row.get(3)?;
                Self::metadata_from_name(
                    client,
                    name,
                    &type_name,
                    tds_attr.max_size,
                    tds_attr.precision,
                    tds_attr.scale,
                )?
            };
            attrs.push(metadata);
        }
        row_sink.populate_pending_db_object_types(client, client_ref)?;
        Ok(attrs)
    }

    /// Returns the metadata for all columns matching the table name supplied
    /// in the identity structure.
    fn get_row_type_attrs(
        client: &mut Client,
        client_ref: &ClientRef,
        identity: &DbObjectTypeIdentity,
    ) -> Result<Vec<Metadata>, Error> {
        let params = BindParameters::SingleRowNamed(&[
            ("owner", &identity.schema),
            ("name", &identity.name),
        ]);
        let rows = client.fetch_all_rows_internal(
            client_ref,
            SQL_GET_COLUMNS,
            params,
        )?;
        let mut attrs = Vec::with_capacity(rows.len());
        let mut row_sink = DefaultRowSink::new();
        for mut row in rows {
            let attr_name: String = row.take("name")?;
            let mut type_name: String = row.take("type_name")?;
            let type_owner: Option<String> = row.take("type_owner")?;
            let max_size: u32 = row.get("max_size")?;
            let precision: u8 = row.get("precision")?;
            let scale: i8 = row.get("scale")?;
            let metadata = if let Some(schema) = type_owner {
                let object_identity = DbObjectTypeIdentity {
                    schema,
                    package_name: None,
                    name: type_name,
                };
                let mut metadata = Metadata::new_object_field(
                    client,
                    attr_name,
                    crate::DB_TYPE_OBJECT,
                    0,
                    0,
                    0,
                );
                metadata.set_db_object_type_from_identity(
                    client,
                    object_identity,
                    &mut row_sink,
                );
                metadata
            } else {
                if let Some(start_pos) = type_name.find('(')
                    && let Some(end_pos) = type_name.find(')')
                    && end_pos > start_pos
                {
                    type_name.replace_range(start_pos..=end_pos, "");
                }
                Self::metadata_from_name(
                    client, attr_name, &type_name, max_size, precision, scale,
                )?
            };
            attrs.push(metadata);
        }
        row_sink.populate_pending_db_object_types(client, client_ref)?;
        Ok(attrs)
    }

    /// Get shape information from the database. This is returned as a Row
    /// containing all of the key information.
    fn get_shape_info(
        client: &mut Client,
        client_ref: &ClientRef,
        full_name: &str,
    ) -> Result<Row, Error> {
        let params = BindParameters::SingleRowNamed(&[
            ("ret_val", &crate::DB_TYPE_BINARY_INTEGER),
            ("full_name", &full_name),
            ("oid", &crate::DB_TYPE_RAW),
            ("version", &crate::DB_TYPE_BINARY_INTEGER),
            ("tds", &crate::DB_TYPE_RAW),
            ("attrs_rc", &crate::DB_TYPE_CURSOR),
            ("package_name", &crate::DB_TYPE_VARCHAR),
            ("schema", &crate::DB_TYPE_VARCHAR),
            ("name", &crate::DB_TYPE_VARCHAR),
        ]);
        client.execute_internal(SQL_GET_SHAPE, params, client_ref)
    }

    /// Looks up the shape by calling dbms_pickler.get_type_shape().
    fn lookup(
        client: &mut Client,
        client_ref: &ClientRef,
        full_name: &str,
    ) -> Result<(DbObjectTypeIdentity, Self), Error> {
        let mut row = Self::get_shape_info(client, client_ref, full_name)?;
        let attr_rows = row
            .take::<Option<Cursor>>("attrs_rc")?
            .map(|mut c| c.fetch_all_rows(client))
            .transpose()?
            .unwrap_or_default();
        Self::process_shape_info(client, client_ref, attr_rows, row, full_name)
    }

    /// Returns scalar metadata from dictionary names, preserving numeric
    /// aliases.
    fn metadata_from_name(
        client: &Client,
        name: String,
        type_name: &str,
        max_size: u32,
        precision: u8,
        scale: i8,
    ) -> Result<Metadata, Error> {
        let (db_type, precision, scale) = match type_name {
            "INTEGER" | "SMALLINT" => (crate::DB_TYPE_NUMBER, 38, 0),
            "REAL" => (crate::DB_TYPE_NUMBER, 63, -127),
            "DOUBLE PRECISION" | "FLOAT" => (
                crate::DB_TYPE_NUMBER,
                if precision == 0 { 126 } else { precision },
                -127,
            ),
            value if value.starts_with("INTERVAL DAY TO SECOND") => {
                (crate::DB_TYPE_INTERVAL_DS, precision, scale)
            }
            _ => (Self::db_type_from_name(type_name)?, precision, scale),
        };
        Ok(Metadata::new_object_field(
            client, name, db_type, max_size, precision, scale,
        ))
    }

    /// Processes the shape information returned by the database. The cursor
    /// that is returned must be handled separately to ensure that it is
    /// closed, even upon error; otherwise, it will be leaked.
    fn process_shape_info(
        client: &mut Client,
        client_ref: &ClientRef,
        attr_rows: Vec<Row>,
        mut row: Row,
        full_name: &str,
    ) -> Result<(DbObjectTypeIdentity, Self), Error> {
        let return_value: i32 = row.take("ret_val")?;
        let oid: Option<Vec<u8>> = row.take("oid")?;
        let version: Option<u16> = row.take("version")?;
        let tds: Option<Vec<u8>> = row.take("tds")?;
        let package_name: Option<String> = row.take("package_name")?;
        let schema: Option<String> = row.take("schema")?;
        let name: Option<String> = row.take("name")?;
        if return_value != 0 || name.is_none() || schema.is_none() {
            return Err(Error::invalid_db_object_type_name(full_name));
        }
        let identity = DbObjectTypeIdentity {
            name: name.unwrap(),
            package_name,
            schema: schema.unwrap(),
        };
        let body = if full_name.ends_with("%ROWTYPE") {
            let attrs =
                Self::get_row_type_attrs(client, client_ref, &identity)?;
            Self {
                attrs: Arc::new(attrs),
                collection_type: None,
                element_metadata: None,
                max_elements: 0,
                oid: oid.unwrap_or_default(),
                version: version.unwrap_or_default(),
            }
        } else {
            let tds_bytes = tds.ok_or_else(Error::unexpected_result)?;
            let tds_descriptor =
                DbObjectTypeDescriptor::parse(&tds_bytes, attr_rows.len())?;
            let attrs = Self::get_object_attrs(
                client,
                client_ref,
                attr_rows,
                &tds_descriptor,
            )?;
            let element_metadata = Self::get_element_metadata(
                client,
                client_ref,
                &identity,
                &tds_descriptor,
            )?;
            Self {
                attrs: Arc::new(attrs),
                collection_type: tds_descriptor.collection_type,
                element_metadata,
                max_elements: tds_descriptor.max_elements,
                oid: oid.unwrap_or_default(),
                version: version.unwrap_or_default(),
            }
        };
        Ok((identity, body))
    }
}

/// Describes a named object or collection type.
///
/// Discovery completes the metadata before returning a shared type handle.
/// Metadata retains shared handles to nested types after the connection
/// closes.
pub struct DbObjectType {
    body: OnceLock<DbObjectTypeBody>,
    identity: DbObjectTypeIdentity,
}

impl fmt::Debug for DbObjectType {
    /// Formats the identity without traversing nested metadata.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbObjectType").field("fqn", &self.fqn()).finish()
    }
}

impl DbObjectType {
    /// Returns the body which should be completed before the database object
    /// type is available to callers.
    fn body(&self) -> &DbObjectTypeBody {
        self.body.get().expect("object type should be populated")
    }

    /// Sets the body of the object type.
    fn set_body(&self, body: DbObjectTypeBody) -> Result<(), Error> {
        self.body.set(body).map_err(|_| Error::unexpected_result())
    }

    /// Reports whether discovery has populated this type's own metadata.
    pub(crate) fn is_fully_populated(&self) -> bool {
        self.body.get().is_some()
    }

    /// Performs a lookup of the database object type given its name.
    pub(crate) fn lookup_by_name(
        client: &mut Client,
        client_ref: &ClientRef,
        name: &str,
    ) -> Result<Arc<DbObjectType>, Error> {
        let (identity, body) =
            DbObjectTypeBody::lookup(client, client_ref, name)?;
        let db_object_type = Self::new_pending(identity);
        db_object_type.set_body(body)?;
        Ok(Arc::new(db_object_type))
    }

    /// Returns the maximum number of elements declared for a VARRAY.
    pub(crate) fn max_elements(&self) -> u32 {
        self.body().max_elements
    }

    /// Creates an identity whose body will be populated during discovery.
    pub(crate) fn new_pending(identity: DbObjectTypeIdentity) -> Self {
        Self { identity, body: OnceLock::new() }
    }

    /// Returns the type OID used in metadata descriptors.
    pub(crate) fn oid(&self) -> &[u8] {
        &self.body().oid
    }

    /// Populate the body of the object type that already has a known identity.
    pub(crate) fn populate(
        &self,
        client: &mut Client,
        client_ref: &ClientRef,
    ) -> Result<(), Error> {
        let (_, body) = DbObjectTypeBody::lookup(
            client,
            client_ref,
            &self.identity.lookup_name(),
        )?;
        self.set_body(body)
    }

    /// Returns shared attribute metadata for object rows.
    pub(super) fn shared_attributes(&self) -> &Arc<Vec<Metadata>> {
        &self.body().attrs
    }

    /// Returns the type version used in metadata descriptors.
    pub(crate) fn version(&self) -> u16 {
        self.body().version
    }

    /// Returns the attributes in declaration order.
    pub fn attributes(&self) -> &[Metadata] {
        &self.body().attrs
    }

    /// Returns collection element metadata, or None for a record type.
    pub fn element_metadata(&self) -> Option<&Metadata> {
        self.body().element_metadata.as_ref()
    }

    /// Returns the fully qualified database object type name.
    pub fn fqn(&self) -> String {
        self.identity.fqn()
    }

    /// Returns whether this type is a PL/SQL index-by table.
    pub fn is_associative_array(&self) -> bool {
        self.body().collection_type == Some(TTC_OBJ_ASSOCIATIVE_ARRAY)
    }

    /// Reports whether the resolved type is a collection.
    pub fn is_collection(&self) -> bool {
        self.body().element_metadata.is_some()
    }

    /// Reports whether this type is a nested table.
    pub fn is_nested_table(&self) -> bool {
        self.body().collection_type == Some(TTC_OBJ_NESTED_TABLE)
    }

    /// Reports whether this type is an object or record.
    pub fn is_object(&self) -> bool {
        !self.is_collection()
    }

    /// Returns whether this type is a VARRAY.
    pub fn is_varray(&self) -> bool {
        self.body().collection_type == Some(TTC_OBJ_VARRAY)
    }

    /// Returns the database type name.
    pub fn name(&self) -> &str {
        &self.identity.name
    }

    /// Creates an empty associative array of this type.
    pub fn new_associative_array(
        self: &Arc<Self>,
    ) -> Result<AssociativeArray, Error> {
        if self.is_associative_array() {
            Ok(AssociativeArray::new_empty(self))
        } else {
            Err(Error::unsupported_conversion(&self.fqn(), "AssociativeArray"))
        }
    }

    /// Creates an empty nested table of this type.
    pub fn new_nested_table(self: &Arc<Self>) -> Result<NestedTable, Error> {
        if self.is_nested_table() {
            Ok(NestedTable::new_empty(self))
        } else {
            Err(Error::unsupported_conversion(&self.fqn(), "NestedTable"))
        }
    }

    /// Creates a new object with NULL attributes.
    pub fn new_object(self: &Arc<Self>) -> Result<DbObject, Error> {
        if self.is_collection() {
            Err(Error::unsupported_conversion("collection", "object"))
        } else {
            Ok(DbObject::new_empty(self))
        }
    }

    /// Creates an empty VARRAY of this type.
    pub fn new_varray(self: &Arc<Self>) -> Result<Varray, Error> {
        if self.is_varray() {
            Ok(Varray::new_empty(self))
        } else {
            Err(Error::unsupported_conversion(&self.fqn(), "Varray"))
        }
    }

    /// Returns the owning package name, when applicable.
    pub fn package_name(&self) -> Option<&str> {
        self.identity.package_name.as_deref()
    }

    /// Returns the owning schema name.
    pub fn schema(&self) -> &str {
        &self.identity.schema
    }
}

impl PartialEq for DbObjectType {
    /// Compares the identity of cached type instances.
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}
