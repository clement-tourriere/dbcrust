//! The patched client against a scripted TNS peer: enough of the protocol to
//! log on (without checking the password) and to answer pings, commits and
//! rollbacks. These are the offline tests of the interrupt patch in
//! `third_party/oracledb` (see its `DBCRUST_PATCH.md`).

use crate::backend::FailureKind;
use crate::target::Target;
use crate::thin;
use dbcrust_core::database::ConnectionInfo;
use oracledb::{Config, Connection, ErrorKind};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const CONNECT: u8 = 1;
const ACCEPT: u8 = 2;
const REDIRECT: u8 = 5;
const DATA: u8 = 6;
const MARKER: u8 = 12;
const RESET: u8 = 2;
const INTERRUPT: u8 = 3;

/// A test authority and a certificate for 127.0.0.1 that it signed, valid
/// until 2126; they protect nothing.
const CA: &str = include_str!("../testdata/ca.pem");
const SERVER_CERTIFICATE: &str = include_str!("../testdata/server.pem");
const SERVER_KEY: &str = include_str!("../testdata/server.key");

trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

struct Peer {
    stream: Box<dyn Stream>,
    /// Packet lengths are four bytes once the connection is accepted.
    accepted: bool,
}

/// An encoded unsigned integer: its length, then its bytes.
fn number(value: u32) -> Vec<u8> {
    let bytes: Vec<u8> = value
        .to_be_bytes()
        .into_iter()
        .skip_while(|byte| *byte == 0)
        .collect();
    let mut out = vec![u8::try_from(bytes.len()).expect("at most 4")];
    out.extend(bytes);
    out
}

/// The end of a call.
fn status() -> Vec<u8> {
    [vec![9], number(0), number(0)].concat()
}

/// Return parameters of a log on step.
fn parameters(pairs: &[(&str, &str, u32)]) -> Vec<u8> {
    let text = |value: &str| {
        let length = u32::try_from(value.len()).expect("short");
        let mut out = number(length);
        out.push(u8::try_from(value.len()).expect("short"));
        out.extend(value.as_bytes());
        out
    };
    let mut out = vec![8];
    out.extend(number(u32::try_from(pairs.len()).expect("few")));
    for (key, value, flags) in pairs {
        out.extend(text(key));
        out.extend(text(value));
        out.extend(number(*flags));
    }
    out.extend(status());
    out
}

impl Peer {
    /// The type and content of the next packet; `None` once the client left.
    fn read(&mut self) -> Option<(u8, Vec<u8>)> {
        let mut header = [0; 8];
        self.stream.read_exact(&mut header).ok()?;
        let length = if self.accepted {
            u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize
        } else {
            usize::from(u16::from_be_bytes([header[0], header[1]]))
        };
        let mut body = vec![0; length - header.len()];
        self.stream.read_exact(&mut body).ok()?;
        Some((header[4], body))
    }

    fn expect(&mut self, packet_type: u8) -> Vec<u8> {
        let (found, body) = self.read().expect("the client left");
        assert_eq!(found, packet_type, "unexpected packet {body:?}");
        body
    }

    fn expect_marker(&mut self, marker: u8) {
        assert_eq!(self.expect(MARKER), [1, 0, marker]);
    }

    fn packet(&self, packet_type: u8, body: &[u8]) -> Vec<u8> {
        let length = body.len() + 8;
        let mut packet = if self.accepted {
            u32::try_from(length).expect("small").to_be_bytes().to_vec()
        } else {
            let length = u16::try_from(length).expect("small").to_be_bytes();
            vec![length[0], length[1], 0, 0]
        };
        packet.extend([packet_type, 0, 0, 0]);
        packet.extend(body);
        packet
    }

    fn send(&mut self, packet_type: u8, body: &[u8]) {
        let packet = self.packet(packet_type, body);
        self.stream.write_all(&packet).expect("write");
    }

    /// A data packet: two bytes of data flags, then the messages.
    fn data(&mut self, messages: &[u8]) {
        self.send(DATA, &[&[0, 0], messages].concat());
    }

    fn log_on(&mut self) {
        let connect = self.expect(CONNECT);
        // a long descriptor follows in a packet of its own
        if !connect.windows(12).any(|w| w == b"(DESCRIPTION") {
            self.expect(DATA);
        }
        let mut accept = 318_u16.to_be_bytes().to_vec(); // protocol version
        accept.extend([0; 12]);
        accept.push(0); // no native network encryption
        accept.extend([0; 9]);
        accept.extend(8192_u32.to_be_bytes()); // packet size
        accept.extend([0; 5]);
        accept.extend(0_u32.to_be_bytes()); // no fast authentication
        self.send(ACCEPT, &accept);
        self.accepted = true;

        self.expect(DATA);
        let mut protocol = vec![1, 0, 0]; // two empty banners
        protocol.extend(873_u16.to_le_bytes()); // UTF-8
        protocol.push(0);
        protocol.extend(0_u16.to_le_bytes());
        protocol.extend(11_u16.to_be_bytes());
        protocol.extend([0; 5 + 2 + 2]);
        protocol.extend(2000_u16.to_be_bytes()); // national character set
        protocol.push(8); // compile time capabilities: TTC 12.2
        protocol.extend([0, 0, 0, 0, 0, 0, 0, 8]);
        protocol.push(7); // run time capabilities
        protocol.extend([0; 7]);
        self.data(&protocol);

        self.expect(DATA);
        let mut types = vec![2];
        // the database time zone: UTC
        types.extend(0x8000_0000_u32.to_be_bytes());
        types.extend([60, 60, 60]);
        types.extend(0x8000_0000_u32.to_be_bytes());
        types.extend([0, 0]);
        self.data(&types);

        self.expect(DATA);
        let hex32 = "11".repeat(32);
        self.data(&parameters(&[
            ("AUTH_VFR_DATA", &"22".repeat(16), 0x4815),
            ("AUTH_PBKDF2_VGEN_COUNT", "1", 0),
            ("AUTH_SESSKEY", &hex32, 0),
            ("AUTH_PBKDF2_SDER_COUNT", "1", 0),
            ("AUTH_PBKDF2_CSK_SALT", &"33".repeat(16), 0),
        ]));

        self.expect(DATA);
        self.data(&parameters(&[
            ("AUTH_SESSION_ID", "1", 0),
            ("AUTH_SERIAL_NUM", "2", 0),
            ("AUTH_VERSION_NO", "318767104", 0),
        ]));
    }

    /// Acknowledge the interrupt of the call that is running.
    fn acknowledge_interrupt(&mut self) {
        self.expect_marker(INTERRUPT);
        self.expect_marker(RESET);
        self.send(MARKER, &[1, 0, RESET]);
        self.data(&status());
    }

    fn answer_one_call(&mut self) {
        self.expect(DATA);
        self.data(&status());
    }

    /// Answer every call until the client goes away.
    fn answer_until_closed(&mut self) {
        while let Some((packet_type, _)) = self.read() {
            if packet_type == DATA {
                let packet = self.packet(DATA, &[vec![0, 0], status()].concat());
                if self.stream.write_all(&packet).is_err() {
                    break;
                }
            }
        }
    }
}

/// Serve one connection with `script`; returns the port.
fn peer(script: impl FnOnce(&mut Peer) + Send + 'static) -> (u16, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    let thread = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("timeout");
        let mut peer = Peer {
            stream: Box::new(stream),
            accepted: false,
        };
        peer.log_on();
        script(&mut peer);
    });
    (port, thread)
}

fn descriptor(port: u16) -> String {
    format!(
        "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)(HOST=127.0.0.1)(PORT={port}))\
         (CONNECT_DATA=(SERVICE_NAME=XE)))"
    )
}

fn connect(port: u16) -> Connection {
    let config = Config::default()
        .set_credentials("scott", "tiger")
        .set_connect_string(&descriptor(port))
        .expect("descriptor");
    oracledb::connect(config).expect("connect to the peer")
}

#[test]
fn an_interrupted_call_leaves_the_session_usable() {
    let (port, server) = peer(|peer| {
        peer.expect(DATA); // the commit that is not answered
        peer.acknowledge_interrupt();
        peer.answer_until_closed();
    });
    let url = format!("oracle://scott:tiger@127.0.0.1:{port}/XE");
    let target = Target::from_info(&ConnectionInfo::parse_url(&url).expect("url")).expect("target");
    let mut opened = thin::connect(&target).expect("connect to the peer");
    assert_eq!(opened.server_version, "19.0.0.0.0");

    let interrupt = opened.interrupt.clone();
    let trigger = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        interrupt.interrupt(Duration::from_secs(5));
    });
    let failure = opened.backend.commit().expect_err("interrupted");
    assert_eq!(failure.kind, FailureKind::Interrupted, "{failure:?}");
    trigger.join().expect("trigger");

    opened.backend.rollback().expect("the session still works");
    opened.backend.close();
    drop(opened);
    server.join().expect("peer");
}

#[test]
fn a_server_that_ignores_the_interrupt_loses_the_connection() {
    let (port, server) = peer(|peer| while peer.read().is_some() {});
    let connection = connect(port);
    let handle = connection.break_handle().expect("handle");
    let trigger = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        handle.interrupt(Duration::from_millis(300));
    });
    let started = Instant::now();
    let error = connection.ping().expect_err("no answer");
    assert_eq!(error.kind(), &ErrorKind::UnableToRecover, "{error}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(connection.ping().is_err(), "the connection is closed");
    trigger.join().expect("trigger");
    drop(connection);
    server.join().expect("peer");
}

#[test]
fn a_call_timeout_still_recovers_with_a_break_handle() {
    let (port, server) = peer(|peer| {
        peer.expect(DATA);
        peer.acknowledge_interrupt();
        peer.answer_until_closed();
    });
    let connection = connect(port);
    let _handle = connection.break_handle().expect("handle");
    connection
        .set_call_timeout(Some(Duration::from_millis(300)))
        .expect("timeout");
    let error = connection.ping().expect_err("no answer");
    assert_eq!(error.kind(), &ErrorKind::CallTimeoutExceeded, "{error}");
    connection.ping().expect("the session still works");
    drop(connection);
    server.join().expect("peer");
}

#[test]
fn a_response_in_two_parts_is_read_whole() {
    let (port, server) = peer(|peer| {
        peer.expect(DATA);
        let packet = peer.packet(DATA, &[vec![0, 0], status()].concat());
        let (first, rest) = packet.split_at(6);
        peer.stream.write_all(first).expect("write");
        // longer than one slice of the interruptible read
        std::thread::sleep(Duration::from_millis(350));
        peer.stream.write_all(rest).expect("write");
        peer.answer_one_call();
        peer.answer_until_closed();
    });
    let connection = connect(port);
    let _handle = connection.break_handle().expect("handle");
    connection.ping().expect("first");
    connection.ping().expect("second");
    drop(connection);
    server.join().expect("peer");
}

#[test]
fn a_refused_connection_says_why() {
    // a port nothing listens on: bound, then closed
    let port = TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("address")
        .port();
    let info =
        ConnectionInfo::parse_url(&format!("oracle://scott:pw@127.0.0.1:{port}/XE")).expect("url");
    let target = Target::from_info(&info).expect("target");
    let Err(failure) = thin::connect(&target) else {
        panic!("nothing listens");
    };
    assert_eq!(failure.kind, FailureKind::Lost);
    assert!(
        failure.message.to_ascii_lowercase().contains("refused"),
        "{}",
        failure.message
    );
}

/// A listener over TLS that answers the connect with a redirect to `to`.
fn redirecting_peer(to: String) -> (u16, JoinHandle<()>) {
    let provider = rustls::crypto::CryptoProvider::get_default().expect("installed");
    let config = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from_pem_slice(SERVER_CERTIFICATE.as_bytes()).expect("cert")],
            PrivateKeyDer::from_pem_slice(SERVER_KEY.as_bytes()).expect("key"),
        )
        .expect("config");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    let thread = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("timeout");
        let session = rustls::ServerConnection::new(Arc::new(config)).expect("tls");
        let mut peer = Peer {
            stream: Box::new(rustls::StreamOwned::new(session, stream)),
            accepted: false,
        };
        let connect = peer.expect(CONNECT);
        if !connect.windows(12).any(|w| w == b"(DESCRIPTION") {
            peer.expect(DATA);
        }
        let redirect = format!("{to}\0(DESCRIPTION=(CONNECT_DATA=(SERVICE_NAME=XE)))");
        let length = u16::try_from(redirect.len()).expect("short");
        peer.send(REDIRECT, &length.to_be_bytes());
        peer.data(redirect.as_bytes());
        // until the client hangs up
        while peer.read().is_some() {}
    });
    (port, thread)
}

/// Connect over TLS to a listener that redirects to `address` (its port that
/// of a second listener); the error, and whether the second one was called.
fn follow_redirect(protocol: &str, host: &str) -> (String, bool) {
    dbcrust_core::tls::install_default_crypto_provider();
    let second = TcpListener::bind("127.0.0.1:0").expect("bind");
    second.set_nonblocking(true).expect("nonblocking");
    let target = second.local_addr().expect("address").port();
    let (port, server) = redirecting_peer(format!(
        "(ADDRESS=(PROTOCOL={protocol})(HOST={host})(PORT={target}))"
    ));
    let wallet = tempfile::tempdir().expect("wallet");
    std::fs::write(wallet.path().join("ewallet.pem"), CA).expect("write");
    let config = Config::default()
        .set_credentials("scott", "tiger")
        .set_connect_string(&format!(
            "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCPS)(HOST=127.0.0.1)(PORT={port}))\
             (CONNECT_DATA=(SERVICE_NAME=XE)))"
        ))
        .expect("descriptor")
        .set_wallet_location(wallet.path().to_str().expect("utf-8"));
    let Err(error) = oracledb::connect(config) else {
        panic!("the redirect leads nowhere");
    };
    server.join().expect("peer");
    let called = second.accept().is_ok();
    let mut message = error.to_string();
    let mut cause = std::error::Error::source(&error);
    while let Some(next) = cause {
        message = format!("{message}: {next}");
        cause = next.source();
    }
    (message, called)
}

#[test]
fn a_redirect_never_leaves_tls() {
    let (message, called) = follow_redirect("TCP", "127.0.0.1");
    assert!(message.contains("plain TCP"), "{message}");
    assert!(!called, "nothing was sent in plain text");
}

/// Release builds abort on a panic: a redirected host that no certificate can
/// name is an error.
#[test]
fn a_redirect_to_an_unusable_name_is_an_error() {
    let (message, called) = follow_redirect("TCPS", "127.1");
    assert!(message.contains("TLS certificate"), "{message}");
    assert!(called, "the redirect was followed");
}
