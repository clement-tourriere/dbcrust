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
// bind_info.rs
//
// Defines the structure representing bind information.
//-----------------------------------------------------------------------------

use std::sync::Arc;

use crate::ToDbValue;
use crate::constants;
use crate::db_object::DbObjectType;
use crate::db_type::DbType;
use crate::error::Error;
use crate::metadata::Metadata;

/// Defines the structure representing bind information.
#[derive(Clone)]
pub(crate) struct BindInfo {
    pub(crate) name: String,
    pub(crate) is_return_bind: bool,
    pub(crate) metadata: Option<Metadata>,
    pub(crate) bind_direction: u8,
    pub(crate) param_index: usize,
}

impl BindInfo {
    /// Validates the value and sets its bind metadata. The replace flag allows
    /// the type to change between executions; rows within a batch must agree
    /// on type, but the maximum size can be increased.
    pub(crate) fn check_and_set_metadata(
        &mut self,
        replace: bool,
        value: &dyn ToDbValue,
        param_index: usize,
        binds_changed: &mut bool,
    ) -> Result<(), Error> {
        if let Some(metadata) = self.metadata.as_ref() {
            let ok = if replace {
                metadata.is_type_compatible_with(value)
            } else {
                metadata.check_type_compatibility(value)?;
                true
            };
            if ok {
                let max_size = metadata.max_size() as usize;
                if value.max_size() <= max_size {
                    self.param_index = param_index;
                    return Ok(());
                }
            }
        }
        self.set_metadata(
            value.db_type(),
            value.max_size(),
            value.db_object_type(),
            param_index,
            binds_changed,
        );
        Ok(())
    }

    /// Returns whether or not the bind is an input bind.
    pub(crate) fn is_input_bind(&self) -> bool {
        !self.is_return_bind
            && self.bind_direction & constants::TTC_BIND_DIR_INPUT != 0
    }

    /// Returns whether or not the bind is an output bind.
    pub(crate) fn is_output_bind(&self) -> bool {
        self.is_return_bind
            || self.bind_direction & constants::TTC_BIND_DIR_OUTPUT != 0
    }

    /// Sets the metadata to use for the bind. If the metadata has changed,
    /// the flag is set so that the driver can determine if re-execution of SQL
    /// is possible or not.
    pub(crate) fn set_metadata(
        &mut self,
        db_type: &'static DbType,
        max_size: usize,
        db_object_type: Option<&Arc<DbObjectType>>,
        param_index: usize,
        binds_changed: &mut bool,
    ) {
        self.param_index = param_index;
        let matches = if let Some(metadata) = self.metadata.as_ref() {
            let current_max_size = metadata.max_size() as usize;
            metadata.db_type() == db_type
                && current_max_size == max_size
                && metadata.db_object_type() == db_object_type
        } else {
            false
        };
        if !matches {
            *binds_changed = true;
            let mut metadata =
                Metadata::new_scalar(&self.name, db_type, max_size);
            if self.is_return_bind {
                metadata.set_is_array(true);
            }
            if let Some(db_object_type) = db_object_type {
                metadata.set_db_object_type(Arc::clone(db_object_type));
            }
            self.metadata = Some(metadata);
        }
    }
}
