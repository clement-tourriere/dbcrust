# DBCrust patch to `oracledb` 26.0.0-beta.7

This directory is a vendored copy of [`oracledb`](https://github.com/oracle/rust-oracledb)
(Oracle Database thin client, UPL-1.0 OR Apache-2.0, by Oracle and/or its
affiliates) with **three changes: rustls uses `ring` instead of `aws-lc-rs`,
a running call can be interrupted from another thread, and a listener redirect
cannot leave TLS**. It is a path
dependency of `crates/driver-oracle` (feature `oracle`, opt-in); it is excluded
from the workspace (`exclude` in the root `Cargo.toml`) and from the
formatting/lint hooks (`hk.pkl` skips `third_party/`).

| | |
|---|---|
| Upstream version | `oracledb 26.0.0-beta.7` (published 2026-12-17, not yanked) |
| Original archive | `https://static.crates.io/crates/oracledb/oracledb-26.0.0-beta.7.crate` |
| sha256 of the original `.crate` | `4ecc27de77428684ccbe236394838a5caf93d8c60f5c96f9ac22570d3e4efddb` (matches the `cksum` in the crates.io index) |
| Upstream commit | `fca611c868ecf537ea686143fcea6242179830a0` (from the archive's `.cargo_vcs_info.json`, not kept) |
| License files | `LICENSE.txt`, `NOTICE.txt` (unchanged) |

Versions 0.8.x and 0.9.x of the crate name belong to a previous owner and are
yanked: pin exactly.

## Why

**P1, ring.** DBCrust uses ring as its single rustls crypto provider (installed
once by `dbcrust_core::tls`) and keeps `aws-lc-rs`/`aws-lc-sys` and OpenSSL out
of the dependency tree. Upstream declares `rustls = "0.23.49"` with its default
features, which compile and link aws-lc whatever the caller does, and uses
`aws_lc_rs::default_provider()` as the fallback in two places
(`src/transport.rs`, `src/messages/auth.rs`).

**P2, interrupt.** Upstream has no way to stop a running statement from another
thread (issue [#24](https://github.com/oracle/rust-oracledb/issues/24)): only
`set_call_timeout`, which has to be armed before the call. DBCrust needs Ctrl-C
and `--timeout` to stop a query and keep the session. The design is the one
proposed in that issue: the waiting thread reads in slices of at most 100 ms,
looks at an atomic request, and sends the interrupt marker itself (so a TLS
stream is never used by two threads), then runs the reset exchange the crate
already runs after a call timeout. Differences from upstream behaviour:

- Nothing changes until `Connection::break_handle()` is called, so the connect
  and authentication path is the published one.
- After that, the call timeout still means "longest wait for data", as before.
- While the markers are exchanged, the reads have a deadline (the grace period
  given with the interrupt, 10 s after a call timeout), so a server that never
  answers closes the connection instead of hanging.
- New error kind `ErrorKind::CallInterrupted`, and the exported type
  `BreakHandle`.

The offline tests of this patch are in `crates/driver-oracle/src/peer_tests.rs`
(a scripted TNS peer): interrupt and reuse, a server that ignores the
interrupt, a call timeout with a break handle, and a packet that arrives in two
parts.

**P3, redirects.** A listener can redirect the client to another address.
Upstream takes that address as it comes: one without `PROTOCOL=TCPS` turned a
TCPS connection into a plain TCP one, and a host that no certificate can name
panicked (`try_into().unwrap()`; release builds abort). Both are errors now.
Offline tests: `a_redirect_never_leaves_tls` and
`a_redirect_to_an_unusable_name_is_an_error` in `peer_tests.rs`, against a TLS
peer with the throwaway certificate in `crates/driver-oracle/testdata`.

## What was removed from the published crate

`tests/`, `examples/`, `src/bin/`, `doc/images/`, `.github/`, `CONTRIBUTING.md`,
`SECURITY.md`, `rustfmt.toml`, `Cargo.lock`, `Cargo.toml.orig`, `.gitignore`,
`.gitattributes`, `.cargo_vcs_info.json`; and in `Cargo.toml` the `[[bin]]`,
`[[example]]`, `[[test]]` and `[dev-dependencies]` sections that named them.
`doc/*.md` stays because `src/lib.rs` includes it.

## The patch (everything else that differs from the published crate)

`Cargo.toml`:

```diff
 [dependencies.rustls]
 version = "0.23.49"
+default-features = false
+features = [
+    "ring",
+    "std",
+    "tls12",
+    "logging",
+]
```

New file `src/break_handle.rs`:

```diff
--- /dev/null
+++ b/src/break_handle.rs
@@ -0,0 +1,55 @@
+//-----------------------------------------------------------------------------
+// break_handle.rs
+//
+// Added by DBCrust (see DBCRUST_PATCH.md); not part of the upstream crate.
+//
+// Interrupts the call that is running on a connection from another thread.
+//-----------------------------------------------------------------------------
+
+use std::sync::Arc;
+use std::sync::atomic::AtomicU64;
+use std::sync::atomic::Ordering;
+use std::time::Duration;
+
+/// How often a waiting read looks at the handle.
+pub(crate) const BREAK_POLL_INTERVAL: Duration = Duration::from_millis(100);
+
+/// How long the server has to acknowledge an interrupt sent because the call
+/// timeout expired.
+pub(crate) const DEFAULT_RECOVERY_GRACE: Duration = Duration::from_secs(10);
+
+/// Interrupts the call that is running on one connection, obtained from
+/// [Connection::break_handle()](`crate::Connection::break_handle`).
+///
+/// The handle never touches the socket and never takes the connection's lock:
+/// it only leaves a request that the thread waiting for the server picks up.
+/// That thread sends the interrupt marker itself, so a TLS stream is used by
+/// one thread only. The call fails with
+/// [ErrorKind::CallInterrupted](`crate::ErrorKind::CallInterrupted`) and the
+/// connection stays usable; if the server does not answer the interrupt within
+/// the grace period, the connection is closed.
+#[derive(Clone, Debug, Default)]
+pub struct BreakHandle(Arc<AtomicU64>);
+
+impl BreakHandle {
+    /// Asks for the running call to be interrupted. A request made while no
+    /// call is waiting for the server applies to the next one, so
+    /// [clear()](`BreakHandle::clear`) it before starting unrelated work.
+    pub fn interrupt(&self, grace: Duration) {
+        let millis = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX);
+        self.0.store(millis.max(1), Ordering::SeqCst);
+    }
+
+    /// Drops a request that has not been picked up.
+    pub fn clear(&self) {
+        self.0.store(0, Ordering::SeqCst);
+    }
+
+    /// Takes a pending request, returning its grace period.
+    pub(crate) fn take(&self) -> Option<Duration> {
+        match self.0.swap(0, Ordering::SeqCst) {
+            0 => None,
+            millis => Some(Duration::from_millis(millis)),
+        }
+    }
+}
```

Changes to upstream files (formatted with upstream's `rustfmt.toml`:
`max_width = 79`, `use_small_heuristics = "Max"`):

```diff
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -40,6 +40,7 @@
 #[cfg(feature = "arrow")]
 mod arrow;
 mod bind_params;
+mod break_handle;
 mod client;
 mod column_index;
 mod config;
@@ -79,6 +80,7 @@
 // public structs
 #[cfg(feature = "arrow")]
 pub use crate::arrow::ArrowBatchReader;
+pub use crate::break_handle::BreakHandle;
 pub use crate::config::Config;
 pub use crate::config::PoolConfig;
 pub use crate::connection::Connection;
--- a/src/error.rs
+++ b/src/error.rs
@@ -43,6 +43,7 @@
 pub enum ErrorKind {
     ArrowOperation,
     AuthRequiresTcps,
+    CallInterrupted,
     CallTimeoutExceeded,
     CannotConvertToArrowDecimal(String, u8, i8),
     ColumnTruncated(usize, usize),
@@ -236,6 +237,9 @@
             ErrorKind::AuthRequiresTcps => fmt.write_str(
                 "authentication requires use of the tcps protocol",
             )?,
+            ErrorKind::CallInterrupted => {
+                fmt.write_str("the call was interrupted")?
+            }
             ErrorKind::CallTimeoutExceeded => {
                 fmt.write_str("the configured call timeout was exceeded")?
             }
@@ -552,6 +556,10 @@
         Self::new(ErrorKind::AuthRequiresTcps, None)
     }
 
+    pub(crate) fn call_interrupted() -> Self {
+        Self::new(ErrorKind::CallInterrupted, None)
+    }
+
     #[cfg(feature = "arrow")]
     pub(crate) fn cannot_convert_to_arrow_decimal(
         num: String,
@@ -732,6 +740,10 @@
 
     /// Returns a boolean indicating if the error is a call timeout exceeded
     /// error.
+    pub(crate) fn is_call_interrupted(&self) -> bool {
+        self.kind() == &ErrorKind::CallInterrupted
+    }
+
     pub(crate) fn is_call_timeout_exceeded(&self) -> bool {
         self.kind() == &ErrorKind::CallTimeoutExceeded
     }
--- a/src/transport.rs
+++ b/src/transport.rs
@@ -44,6 +44,8 @@
 use std::net::TcpStream;
 use std::path::Path;
 use std::sync::Arc;
+use std::time::Duration;
+use std::time::Instant;
 
 use pkcs8::DecodePrivateKey;
 use rustls::ClientConfig as TlsClientConfig;
@@ -55,6 +57,9 @@
 use rustls::pki_types::pem::PemObject;
 use rustls::sign::CertifiedKey;
 
+use crate::break_handle::BREAK_POLL_INTERVAL;
+use crate::break_handle::BreakHandle;
+use crate::break_handle::DEFAULT_RECOVERY_GRACE;
 use crate::config::Address;
 use crate::config::Config;
 use crate::constants;
@@ -150,6 +155,18 @@
         }
     }
 
+    /// Sets the read timeout only.
+    fn set_read_timeout(
+        &self,
+        duration: Option<std::time::Duration>,
+    ) -> Result<(), Error> {
+        let stream = match self {
+            Self::Tcp(s) => s,
+            Self::Tls(s) => &s.sock,
+        };
+        Ok(stream.set_read_timeout(duration)?)
+    }
+
     /// Sets the read and write timeouts for the low level transport.
     fn set_timeout(
         &self,
@@ -197,6 +214,12 @@
     full_packet_size: bool,
     print_packets: bool,
     op_num: usize,
+    // set once the caller asks for a break handle: only then are reads sliced
+    break_handle: Option<BreakHandle>,
+    // the grace period of the interrupt that is being recovered from
+    interrupt_grace: Option<Duration>,
+    // while recovering, reads ignore the handle and end at this instant
+    recovery_deadline: Option<Instant>,
 }
 
 // a custom client certificate resolver is required because the client
@@ -313,11 +336,16 @@
     /// Attempts to read a packet from the stream, if it is connected. The
     /// number of bytes read is returned.
     fn read_packet(&mut self) -> Result<(), Error> {
-        let buf = &mut self.read_buf[self.available_bytes..];
-        let num_bytes =
-            LowLevelTransport::check_op(&mut self.low_level_transport, |t| {
-                t.read(buf)
-            })?;
+        let num_bytes = match self.break_handle.clone() {
+            Some(handle) => self.read_interruptible(&handle)?,
+            None => {
+                let buf = &mut self.read_buf[self.available_bytes..];
+                LowLevelTransport::check_op(
+                    &mut self.low_level_transport,
+                    |t| t.read(buf),
+                )?
+            }
+        };
         if num_bytes == 0 {
             self.low_level_transport = None;
             Err(Error::dead_connection())
@@ -327,6 +355,94 @@
         }
     }
 
+    /// Reads like `read_packet` does, but in short slices, so that a break
+    /// handle is noticed while the server is silent. The call timeout keeps
+    /// its meaning (the longest wait for data), and the socket's read timeout
+    /// is restored afterwards.
+    fn read_interruptible(
+        &mut self,
+        handle: &BreakHandle,
+    ) -> Result<usize, Error> {
+        let call_timeout = self.get_read_timeout()?;
+        let deadline = self.recovery_deadline.or_else(|| {
+            call_timeout.and_then(|t| Instant::now().checked_add(t))
+        });
+        let result = self.poll_read(handle, deadline);
+        if let Some(t) = &self.low_level_transport {
+            t.set_read_timeout(call_timeout)?;
+        }
+        result
+    }
+
+    /// Waits for data until it arrives, the deadline passes or (outside a
+    /// recovery) the break handle asks for the call to stop.
+    fn poll_read(
+        &mut self,
+        handle: &BreakHandle,
+        deadline: Option<Instant>,
+    ) -> Result<usize, Error> {
+        loop {
+            if self.recovery_deadline.is_none()
+                && let Some(grace) = handle.take()
+            {
+                self.interrupt_grace = Some(grace);
+                return Err(Error::call_interrupted());
+            }
+            let mut slice = BREAK_POLL_INTERVAL;
+            if let Some(deadline) = deadline {
+                let left = deadline.saturating_duration_since(Instant::now());
+                if left.is_zero() {
+                    let kind = std::io::ErrorKind::TimedOut;
+                    return Err(std::io::Error::from(kind).into());
+                }
+                slice = slice.min(left);
+            }
+            let t = self
+                .low_level_transport
+                .as_mut()
+                .ok_or_else(Error::not_connected)?;
+            t.set_read_timeout(Some(slice))?;
+            match t.read(&mut self.read_buf[self.available_bytes..]) {
+                Ok(num_bytes) => return Ok(num_bytes),
+                Err(err)
+                    if matches!(
+                        err.kind(),
+                        std::io::ErrorKind::WouldBlock
+                            | std::io::ErrorKind::TimedOut
+                            | std::io::ErrorKind::Interrupted
+                    ) => {}
+                Err(err) => {
+                    let out_err: Error = err.into();
+                    if matches!(out_err.kind(), ErrorKind::DeadConnection) {
+                        self.low_level_transport = None;
+                    }
+                    return Err(out_err);
+                }
+            }
+        }
+    }
+
+    /// Returns the break handle of this transport, creating it on first use.
+    pub(crate) fn break_handle(&mut self) -> BreakHandle {
+        self.break_handle.get_or_insert_default().clone()
+    }
+
+    /// Starts the exchange of markers after a break, a reset or a timeout:
+    /// until it ends, the server has a bounded time to answer and a new
+    /// interrupt waits for the next call.
+    pub(crate) fn begin_recovery(&mut self) {
+        let grace =
+            self.interrupt_grace.take().unwrap_or(DEFAULT_RECOVERY_GRACE);
+        if self.break_handle.is_some() {
+            self.recovery_deadline = Instant::now().checked_add(grace);
+        }
+    }
+
+    /// Ends the recovery started by `begin_recovery`.
+    pub(crate) fn end_recovery(&mut self) {
+        self.recovery_deadline = None;
+    }
+
     /// Writes a packet to the stream, if the stream is currently connected.
     fn write_packet(&mut self) -> Result<(), Error> {
         let data = &self.write_buf[..];
@@ -411,6 +527,9 @@
             full_packet_size: false,
             print_packets: env::var_os("RSO_DEBUG_PACKETS").is_some(),
             op_num: 0,
+            break_handle: None,
+            interrupt_grace: None,
+            recovery_deadline: None,
         }
     }
 
@@ -532,7 +651,7 @@
     fn new() -> Self {
         Self {
             provider: CryptoProvider::get_default().cloned().unwrap_or_else(
-                || Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
+                || Arc::new(rustls::crypto::ring::default_provider()),
             ),
             key: None,
             root_store: Some(rustls::RootCertStore {
--- a/src/client/mod.rs
+++ b/src/client/mod.rs
@@ -37,6 +37,7 @@
 use std::sync::Arc;
 
 use crate::bind_params::BindParameters;
+use crate::break_handle::BreakHandle;
 use crate::config::Address;
 use crate::config::Config;
 use crate::config::Description;
@@ -202,8 +203,10 @@
                     }
                     constants::PACKET_TYPE_MARKER => {
                         let has_reset_marker = packet.has_reset_marker();
-                        self.reset(has_reset_marker, buf, resp)
-                            .map_err(|_| self.unrecoverable_error())?;
+                        self.transport.begin_recovery();
+                        let result = self.reset(has_reset_marker, buf, resp);
+                        self.transport.end_recovery();
+                        result.map_err(|_| self.unrecoverable_error())?;
                         break;
                     }
                     _ => {
@@ -217,7 +220,9 @@
                     }
                 },
                 Err(err) => {
-                    return if err.is_call_timeout_exceeded() {
+                    return if err.is_call_timeout_exceeded()
+                        || err.is_call_interrupted()
+                    {
                         self.recover_from_error(err, buf, resp)
                     } else {
                         Err(err)
@@ -301,10 +306,12 @@
         buf: &mut Vec<u8>,
         resp: &mut Response,
     ) -> Result<(), Error> {
-        self.send_marker(constants::MARKER_TYPE_INTERRUPT)
-            .and_then(|_| self.reset(false, buf, resp))
-            .map_err(|_| self.unrecoverable_error())
-            .and_then(|_| Err(err))
+        self.transport.begin_recovery();
+        let result = self
+            .send_marker(constants::MARKER_TYPE_INTERRUPT)
+            .and_then(|_| self.reset(false, buf, resp));
+        self.transport.end_recovery();
+        result.map_err(|_| self.unrecoverable_error()).and_then(|_| Err(err))
     }
 
     /// Recycle the buffer used for the last request or response. The buffer is
@@ -707,6 +714,11 @@
         self.caps.adjust_for_server_runtime_caps(caps);
     }
 
+    /// Returns the handle that interrupts the running call.
+    pub(crate) fn break_handle(&mut self) -> BreakHandle {
+        self.transport.break_handle()
+    }
+
     /// Changes the password of the currently logged on user.
     pub(crate) fn change_password(
         &mut self,
--- a/src/connection/mod.rs
+++ b/src/connection/mod.rs
@@ -37,6 +37,7 @@
 use std::sync::Arc;
 
 use crate::bind_params::BindParameters;
+use crate::break_handle::BreakHandle;
 use crate::config::Config;
 use crate::cursor::Cursor;
 use crate::db_object::DbObjectType;
@@ -102,6 +103,14 @@
         }
     }
 
+    /// Returns a handle that interrupts the call running on this connection
+    /// from another thread (added by DBCrust, see DBCRUST_PATCH.md). Ask for
+    /// it before the call: it takes the connection's lock, the handle does
+    /// not. From then on, waiting reads wake up every 100 ms to look at it.
+    pub fn break_handle(&self) -> Result<BreakHandle, Error> {
+        self.get_impl()?.break_handle()
+    }
+
     /// Returns the "call timeout" value currently in effect by the connection
     /// or an error if the connection is closed. A value of None means that
     /// there is no timeout on socket reads or writes and is the initial
--- a/src/connection/conn_impl.rs
+++ b/src/connection/conn_impl.rs
@@ -35,6 +35,7 @@
 use std::time::Instant;
 
 use crate::bind_params::BindParameters;
+use crate::break_handle::BreakHandle;
 use crate::client::Client;
 use crate::client::ClientRef;
 use crate::config::Config;
@@ -65,6 +66,11 @@
 }
 
 impl ConnImpl {
+    /// Returns the handle that interrupts the running call.
+    pub(crate) fn break_handle(&self) -> Result<BreakHandle, Error> {
+        Ok(self.client_ref.lock()?.break_handle())
+    }
+
     /// Changes the password of the logged on user.
     pub(crate) fn change_password(
         &self,
--- a/src/messages/auth.rs
+++ b/src/messages/auth.rs
@@ -162,7 +162,7 @@
             .map_err(|e| Error::private_key_invalid(e.to_string()))?;
         let provider =
             CryptoProvider::get_default().cloned().unwrap_or_else(|| {
-                Arc::new(rustls::crypto::aws_lc_rs::default_provider())
+                Arc::new(rustls::crypto::ring::default_provider())
             });
         let signing_key = provider
             .key_provider
```

P3, on top of P1 and P2:

```diff
--- a/third_party/oracledb/src/client/mod.rs
+++ b/third_party/oracledb/src/client/mod.rs
@@ -843,7 +843,16 @@ impl Client {
                 if let Some((before, after)) =
                     redirect_data.split_once('\u{0}')
                 {
-                    address = parse_redirect_data(before)?;
+                    let next = parse_redirect_data(before)?;
+                    // never from TLS to plain text
+                    if address.protocol() == "tcps"
+                        && next.protocol() != "tcps"
+                    {
+                        return Err(Error::invalid_redirect(
+                            "a TCPS connection is redirected to plain TCP",
+                        ));
+                    }
+                    address = next;
                     connect_data = after.to_string();
                     let new_stream =
                         TcpStream::connect((address.host(), address.port()))?;
--- a/third_party/oracledb/src/transport.rs
+++ b/third_party/oracledb/src/transport.rs
@@ -120,8 +120,14 @@ impl LowLevelTransport {
             )?;
         }
         let tls_config = resolver.get_tls_config()?;
+        // a redirect can name a host that no certificate can
         let tls_server_name: rustls::pki_types::ServerName =
-            server_name.to_string().try_into().unwrap();
+            server_name.to_string().try_into().map_err(|_| {
+                std::io::Error::new(
+                    std::io::ErrorKind::InvalidInput,
+                    "the host is not a name a TLS certificate can carry",
+                )
+            })?;
         let conn = rustls::ClientConnection::new(
             Arc::new(tls_config),
             tls_server_name,
```

## Re-vendoring

1. Download the new `.crate`, check its sha256 against the crates.io index, and
   extract it into an empty directory.
2. Replace `src/`, `doc/*.md`, `Cargo.toml`, `LICENSE.txt`, `NOTICE.txt` and
   `README.md`, applying the removals above.
3. Apply the three changes again (drop P2 if the release has its own break
   handle, and use it in `crates/driver-oracle/src/conn.rs`; drop P3 if the
   release refuses both cases itself: the tests say).
4. Update this file, then run the dependency cooldown script, `cargo audit`
   (both lockfiles), `cargo tree --locked --workspace --target all -i aws-lc-rs`
   (must be empty) and `cargo test -p dbcrust-driver-oracle`.

## What would let us drop this copy

A release with (a) a feature that selects ring without compiling aws-lc, and
(b) a public way to interrupt a running call. Both are worth proposing
upstream: the first is the same request as in `third_party/tiberius`, the
second is what issue #24 asks for.

## Known upstream limits the patch does not touch

The driver works around them where it can (`crates/driver-oracle`); they are
listed so a re-vendoring can check them again:

- The crate can panic on malformed input, and release builds abort on panic:
  some malformed authentication data, `todo!()` for batch errors.
- Easy Connect strings are truncated at `-` (issue #115) and non-ASCII input
  panics (#116): DBCrust only passes full `(DESCRIPTION=…)` descriptors.
- `connect()` has no overall time limit (#107): the driver bounds it from
  outside.
- 64-bit only, Oracle Database 12.1 or later, no Native Network Encryption.
