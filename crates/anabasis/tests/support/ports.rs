//! Ports for the services that the tests start.
//!
//! A test writes a port in a file and its service takes it later, some more than once. Until then
//! nothing may take it, and two things did: the system, which gives the ports of its ephemeral
//! range (from 32768 in Linux) to whoever asks for any port, and another run of the tests, which
//! looked for a free one from the same number. These are out of that range, and a lock keeps each
//! one for this process until it ends.
#![allow(dead_code)]

use std::fs::File;
use std::net::Ipv4Addr;
#[cfg(not(unix))]
use std::net::TcpListener;
#[cfg(unix)]
use std::net::{SocketAddr, TcpStream};
use std::sync::Mutex;
#[cfg(unix)]
use std::time::Duration;

const FIRST: u16 = 20_000;
const LAST: u16 = 32_000;
/// Ports of one lock.
const BLOCK: u16 = 10;

/// The locks of this process. The system lets them go when it ends, however it ends.
static HELD: Mutex<Vec<File>> = Mutex::new(Vec::new());

fn lock_file(port: u16) -> File {
    let dir = std::env::temp_dir().join("anabasis-test-ports");
    std::fs::create_dir_all(&dir).unwrap();
    File::create(dir.join(port.to_string())).unwrap()
}

/// Checks whether `127.0.0.1:port` has no listener without binding the port itself.
///
/// Probing with `TcpListener::bind` briefly creates a listening socket on `port`. Under
/// multi-threaded `cargo test`, a sibling thread calling `Command::spawn` (`fork` + `exec`)
/// can inherit that listening FD until `exec` closes it (`SOCK_CLOEXEC`), causing the
/// caller's immediate `TcpListener::bind` on `port` to fail with `EADDRINUSE`.
#[cfg(unix)]
fn port_is_free(port: u16) -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    matches!(
        TcpStream::connect_timeout(&addr, Duration::from_millis(50)),
        Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused
    )
}

#[cfg(not(unix))]
fn port_is_free(port: u16) -> bool {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok()
}

/// The first of `count` ports in a row that nobody else has.
pub fn free_ports(count: u16) -> u16 {
    let step = count.div_ceil(BLOCK) * BLOCK;
    let places = (LAST - FIRST) / step;
    // Runs at the same time do not begin at the same place.
    let begin = (std::process::id() % u32::from(places)) as u16;
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    for n in 0..places {
        let port = FIRST + (begin + n) % places * step;
        let locks: Vec<File> = (port..port + step)
            .step_by(BLOCK.into())
            .map(lock_file)
            .take_while(|file| file.try_lock().is_ok())
            .collect();
        if locks.len() == usize::from(step / BLOCK) && (port..port + count).all(port_is_free) {
            held.extend(locks);
            return port;
        }
    }
    panic!("no {count} free ports in a row between {FIRST} and {LAST}");
}

pub fn free_port() -> u16 {
    free_ports(1)
}

/// The ports of `api` and of the providers of slot 0, when each slot is 30 ports after the last.
pub fn slot_ports() -> (u16, u16) {
    let port = free_ports(40);
    (port, port + 5)
}

/// Waits for a port that is written in an example, which any run of the tests may want.
pub fn fixed_port(port: u16) -> File {
    let file = lock_file(port);
    file.lock().unwrap();
    file
}
