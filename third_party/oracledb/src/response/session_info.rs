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
// session_info.rs
//
// Defines the structure representing DRCP session information returned by the
// database.
//-----------------------------------------------------------------------------

use crate::error::Error;
use crate::read_buffer::ReadBuffer;

const SESSGET_FLAGS_SESSION_CHANGED: u32 = 4;

pub(crate) struct SessionInfo {
    pub(crate) session_id: u32,
    pub(crate) serial_num: u16,
    pub(crate) changed: bool,
}

impl SessionInfo {
    /// Deserializes the session information from the database response.
    pub fn deserialize(buf: &mut ReadBuffer) -> Result<Self, Error> {
        buf.read_ub2()?;
        buf.read_u8()?;
        let num_elements = buf.read_ub2()?;
        if num_elements > 0 {
            buf.read_u8()?;
            for _ in 0..num_elements {
                if buf.read_ub2()? > 0 {
                    let _key = buf.read_bytes_with_length()?;
                }
                if buf.read_ub2()? > 0 {
                    let _value = buf.read_bytes_with_length()?;
                }
                let _flags = buf.read_ub2()?;
            }
        }
        let flags = buf.read_ub4()?;
        let changed = flags & SESSGET_FLAGS_SESSION_CHANGED != 0;
        let session_id = buf.read_ub4()?;
        let serial_num = buf.read_ub2()?;
        Ok(Self { session_id, serial_num, changed })
    }
}
