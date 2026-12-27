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
// cache.rs
//
// Caches database object types and parses their type descriptor (TDS).
//-----------------------------------------------------------------------------

use std::collections::HashMap;
use std::sync::Arc;

use super::DbObjectType;

/// Owns discovered types under the client lock.
#[derive(Default)]
pub(crate) struct DbObjectTypeCache {
    types_by_name: HashMap<String, Arc<DbObjectType>>,
}

impl DbObjectTypeCache {
    /// Removes all types discovered for the client.
    pub(crate) fn clear(&mut self) {
        self.types_by_name.clear();
    }

    /// Adds the type into the cache.
    pub(crate) fn insert_type(
        &mut self,
        name: String,
        db_object_type: Arc<DbObjectType>,
    ) {
        self.types_by_name.insert(name, db_object_type);
    }

    /// Looks up a type in the cache and returns it, if found.
    pub(crate) fn lookup_type(&self, name: &str) -> Option<Arc<DbObjectType>> {
        self.types_by_name.get(name).cloned()
    }
}
