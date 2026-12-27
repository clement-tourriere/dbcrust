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
// auth_type.rs
//
// Defines the enumeration used for defining the types of authentication
// supported by the driver.
//-----------------------------------------------------------------------------

use crate::constants;
use crate::error::Error;
use crate::secret_value::SecretValue;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AuthType {
    Unspecified,
    Password {
        user: String,
        password: SecretValue,
        new_password: Option<SecretValue>,
    },
    Token(SecretValue),
    TokenAndPrivateKey {
        token: SecretValue,
        private_key: SecretValue,
    },
}

impl AuthType {
    /// Returns the base auth mode to use when authenticating.
    pub(crate) fn auth_mode(&self) -> u32 {
        match self {
            Self::Password { new_password, .. } => {
                let base_auth_mode = constants::TTC_AUTH_MODE_WITH_PASSWORD;
                if new_password.is_some() {
                    base_auth_mode | constants::TTC_AUTH_MODE_CHANGE_PASSWORD
                } else {
                    base_auth_mode | constants::TTC_AUTH_MODE_LOGON
                }
            }
            Self::TokenAndPrivateKey { .. } => {
                constants::TTC_AUTH_MODE_IAM_TOKEN
                    | constants::TTC_AUTH_MODE_LOGON
            }
            _ => constants::TTC_AUTH_MODE_LOGON,
        }
    }

    /// Returns the bytes of the password, if applicable.
    pub(crate) fn get_new_password_bytes(&self) -> Option<Vec<u8>> {
        match self {
            Self::Password { new_password: Some(new_password), .. } => {
                Some(new_password.get_value())
            }
            _ => None,
        }
    }

    /// Returns the bytes of the password, if applicable.
    pub(crate) fn get_password_bytes(&self) -> Vec<u8> {
        match self {
            Self::Password { password, .. } => password.get_value(),
            _ => Vec::new(),
        }
    }

    /// Returns whether the authentication type is the password authentication
    /// type.
    pub(crate) fn is_password(&self) -> bool {
        matches!(self, Self::Password { .. })
    }

    /// Returns an authentication type using password authentication which also
    /// changes the password after successful authentication.
    pub(crate) fn new_password(
        user: &str,
        old_password: &str,
        new_password: &str,
    ) -> Self {
        Self::Password {
            user: user.into(),
            password: SecretValue::new(old_password.as_bytes()),
            new_password: Some(SecretValue::new(new_password.as_bytes())),
        }
    }

    /// Returns an authentication type using password authentication.
    pub(crate) fn password(user: &str, password: &str) -> Self {
        Self::Password {
            user: user.into(),
            password: SecretValue::new(password.as_bytes()),
            new_password: None,
        }
    }

    /// Returns whether the authentication type requires use of the TCPS
    /// protocol.
    pub(crate) fn requires_tcps(&self) -> bool {
        matches!(self, Self::Token(_) | Self::TokenAndPrivateKey { .. })
    }

    /// Returns an authentication type using a token.
    pub(crate) fn token(token: &str) -> Self {
        Self::Token(SecretValue::new(token.as_bytes()))
    }

    /// Returns an authentication type using a token and a private key (IAM).
    pub(crate) fn token_and_private_key(
        token: &str,
        private_key: &str,
    ) -> Self {
        Self::TokenAndPrivateKey {
            token: SecretValue::new(token.as_bytes()),
            private_key: SecretValue::new(private_key.as_bytes()),
        }
    }

    /// Returns the user associated with the authentication type, if
    /// applicable.
    pub(crate) fn user(&self) -> Option<&str> {
        match self {
            Self::Password { user, .. } => Some(user),
            _ => None,
        }
    }

    /// Validates the authentication configuration.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        match self {
            Self::Unspecified => Err(Error::no_credentials()),
            Self::Password { user, password, new_password } => {
                if user.is_empty() || password.is_empty() {
                    Err(Error::no_credentials())
                } else if let Some(value) = new_password
                    && value.is_empty()
                {
                    Err(Error::no_credentials())
                } else {
                    Ok(())
                }
            }
            Self::Token(token) => {
                if token.is_empty() {
                    Err(Error::no_credentials())
                } else {
                    Ok(())
                }
            }
            Self::TokenAndPrivateKey { token, private_key } => {
                if token.is_empty() || private_key.is_empty() {
                    Err(Error::no_credentials())
                } else {
                    Ok(())
                }
            }
        }
    }
}
