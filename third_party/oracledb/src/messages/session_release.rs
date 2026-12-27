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
// session_release.rs
//
// Defines the structure used for sending the DRCP session release message to
// the database.
// -----------------------------------------------------------------------------

use crate::client::Client;
use crate::constants;
use crate::error::Error;
use crate::messages::Message;
use crate::write_buffer::WriteBuffer;

pub(crate) struct SessionReleaseMessage {
    release_mode: u32,
}

impl SessionReleaseMessage {
    pub(crate) fn new(deauthenticate: bool) -> Self {
        let release_mode: u32 = if deauthenticate { 2 } else { 0 };
        Self { release_mode }
    }
}

impl Message for SessionReleaseMessage {
    fn serialize(
        &self,
        client: &Client,
        buf: &mut WriteBuffer,
    ) -> Result<(), Error> {
        buf.write_rpc_header(
            client,
            constants::TTC_MSG_TYPE_ONEWAY_FN,
            constants::TTC_RPC_SESSION_RELEASE,
        );
        buf.write_u8(0); // tag name pointer
        buf.write_u8(0); // tag name length
        buf.write_ub4(self.release_mode);
        Ok(())
    }
}
