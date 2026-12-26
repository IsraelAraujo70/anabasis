//! Isolated loopback `redis-server` for live tests; falls back to `ANABASIS_TEST_REDIS_PORT`.
#![allow(dead_code)]

use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub struct LiveRedis {
    pub port: u16,
    pub password: Option<String>,
    child: Option<Child>,
}

impl Drop for LiveRedis {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

pub fn start_or_env(port_fn: impl FnOnce() -> u16, password: Option<String>) -> Option<LiveRedis> {
    let port = port_fn();
    let port_str = port.to_string();
    let mut cmd = Command::new("redis-server");
    cmd.args(["--bind", "127.0.0.1", "--port", &port_str, "--save", ""])
        .args(["--appendonly", "no", "--protected-mode", "no"])
        .args(["--loglevel", "warning"])
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(pw) = &password {
        cmd.args(["--requirepass", pw]);
    }
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let env_port = std::env::var("ANABASIS_TEST_REDIS_PORT").ok()?;
            let port = env_port.trim().parse().ok()?;
            return Some(LiveRedis {
                port,
                password,
                child: None,
            });
        }
        Err(e) => panic!("failed to spawn redis-server on 127.0.0.1:{port}: {e}"),
    };
    let mut live = LiveRedis {
        port,
        password,
        child: Some(child),
    };
    let child = live.child.as_mut().unwrap();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut buf = [0u8; 32];
    while Instant::now() < deadline {
        if let Some(st) = child.try_wait().expect("poll redis-server") {
            let mut err = String::new();
            let _ = child.stderr.take().map(|mut s| s.read_to_string(&mut err));
            panic!("redis-server on 127.0.0.1:{port} exited ({st}): {err}");
        }
        if let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(50)) {
            let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
            if s.write_all(b"*1\r\n$4\r\nPING\r\n").is_ok()
                && let Ok(n) = s.read(&mut buf)
                && (buf[..n].starts_with(b"+PONG") || buf[..n].starts_with(b"-NOAUTH"))
            {
                return Some(live);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("redis-server on 127.0.0.1:{port} did not answer PING within 5s");
}
