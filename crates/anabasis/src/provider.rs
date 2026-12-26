//! Local loopback-only fake provider process manager.
//!
//! Resolves provider scripts strictly inside `ProvidersConfig.search_paths`
//! (rejecting `..`, path escapes, and symlinks pointing outside allowed roots),
//! allocates deterministic loopback ports from `port_base`, spawns children
//! with a sanitized environment + dead proxy, waits for TCP readiness on
//! `127.0.0.1:<port>`, and tears down every child on [`Drop`].

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::{EnvGuardConfig, ProvidersConfig};
use crate::env_guard;
use crate::redact::RawLog;
use crate::spec::FakeProvider;

/// Maximum time to wait for a fake provider to start listening on its port.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);

/// Default bounded wait for a loopback port to be released (a previous provider or service
/// still shutting down) before giving up with an environment error.
pub const DEFAULT_PORT_FREE_WAIT: Duration = Duration::from_secs(10);

/// How long dropping [`RunningProviders`] waits for its ports to close after the processes
/// were killed and reaped, so the next run never races a socket that is still closing.
const PORT_RELEASE_ON_DROP: Duration = Duration::from_secs(5);

/// Waits until nothing has `127.0.0.1:port`, polling every 50 ms.
/// Returns `false` when the port is still busy after `timeout`.
pub fn wait_port_free(port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !is_port_busy(port) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Waits until `what` accepts connections on `127.0.0.1:port`, or its process `child` ends.
pub(crate) fn wait_port_open(
    what: &str,
    port: u16,
    timeout: Duration,
    mut child: Option<&mut Child>,
) -> Result<()> {
    let start = Instant::now();
    loop {
        if let Some(child) = child.as_deref_mut()
            && let Some(status) = child.try_wait()?
        {
            bail!("{what} exited with {status} before listening on 127.0.0.1:{port}");
        }
        if port_answers(port) {
            return Ok(());
        }
        if start.elapsed() >= timeout {
            bail!(
                "{what} did not listen on 127.0.0.1:{port} within {}s",
                timeout.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Metadata for one running fake provider, persisted to `providers.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderRecord {
    pub name: String,
    pub script: String,
    pub port: u16,
    pub pid: u32,
    /// Optional env var injected into services as `http://127.0.0.1:<port>`.
    pub env_var: Option<String>,
    pub url: String,
    /// Listening socket addresses observed when the provider came up. Empty when the system does
    /// not say them.
    pub listen_addrs: Vec<String>,
    pub log: PathBuf,
}

/// Active fake provider processes for one run. Dropping terminates every child
/// process and removes the PID tracking directory.
pub struct RunningProviders {
    pub records: Vec<ProviderRecord>,
    children: Vec<Child>,
    /// Every port a child was spawned for (including a child that never became ready).
    ports: Vec<u16>,
    pids_dir: PathBuf,
    /// What they write, redacted once they ended.
    logs: Vec<RawLog>,
}

impl RunningProviders {
    /// Returns the `env_var -> http://127.0.0.1:<port>` bindings to inject
    /// into target services.
    pub fn env_vars(&self) -> BTreeMap<String, String> {
        self.records
            .iter()
            .filter_map(|r| Some((r.env_var.clone()?, r.url.clone())))
            .collect()
    }

    /// Looks up the loopback base URL of a running provider by name.
    pub fn url(&self, name: &str) -> Option<&str> {
        self.records
            .iter()
            .find(|r| r.name == name)
            .map(|r| r.url.as_str())
    }
}

impl Drop for RunningProviders {
    fn drop(&mut self) {
        for child in &mut self.children {
            end_child(child, || {});
        }
        // The processes are dead and reaped; only reuse the ports once the sockets closed too.
        for port in &self.ports {
            let _ = wait_port_free(*port, PORT_RELEASE_ON_DROP);
        }
        let _ = std::fs::remove_dir_all(&self.pids_dir);
    }
}

/// Starts all declared fake providers for a run.
///
/// - `port_base`: first loopback port for this run/slot (already offset by slot).
/// - `search_roots`: ordered candidate base directories (e.g. worktree, config dir)
///   used to resolve `providers_cfg.search_paths`.
/// - `pids_dir`: state directory where provider PIDs are written for crash cleanup.
/// - `evidence_dir`: run directory where `provider-<name>.{log.jsonl,out}` and
///   `providers.json` are written.
#[allow(clippy::too_many_arguments)]
pub fn start_providers(
    providers: &[FakeProvider],
    providers_cfg: &ProvidersConfig,
    env_guard_cfg: &EnvGuardConfig,
    port_base: u16,
    search_roots: &[&Path],
    pids_dir: &Path,
    evidence_dir: &Path,
) -> Result<RunningProviders> {
    start_providers_waiting(
        providers,
        providers_cfg,
        env_guard_cfg,
        port_base,
        search_roots,
        pids_dir,
        evidence_dir,
        DEFAULT_PORT_FREE_WAIT,
    )
}

/// Like [`start_providers`], waiting up to `port_wait` for a busy provider port to be
/// released before failing (the previous owner may still be shutting down).
#[allow(clippy::too_many_arguments)]
pub fn start_providers_waiting(
    providers: &[FakeProvider],
    providers_cfg: &ProvidersConfig,
    env_guard_cfg: &EnvGuardConfig,
    port_base: u16,
    search_roots: &[&Path],
    pids_dir: &Path,
    evidence_dir: &Path,
    port_wait: Duration,
) -> Result<RunningProviders> {
    cleanup_leftovers(pids_dir)?;
    std::fs::create_dir_all(pids_dir)
        .with_context(|| format!("failed to create provider pids dir {}", pids_dir.display()))?;
    std::fs::create_dir_all(evidence_dir)
        .with_context(|| format!("failed to create evidence dir {}", evidence_dir.display()))?;

    let mut running = RunningProviders {
        records: Vec::new(),
        children: Vec::new(),
        ports: Vec::new(),
        pids_dir: pids_dir.to_path_buf(),
        logs: Vec::new(),
    };

    if providers.len() > providers_cfg.max_per_run {
        bail!(
            "requested {} fake providers, exceeding providers.max_per_run ({})",
            providers.len(),
            providers_cfg.max_per_run
        );
    }

    for (idx, provider) in providers.iter().enumerate() {
        let script = resolve_script(&provider.script, &providers_cfg.search_paths, search_roots)
            .with_context(|| format!("provider '{}'", provider.name))?;
        let offset = u16::try_from(idx)
            .map_err(|_| anyhow::anyhow!("provider index {idx} overflows u16"))?;
        let port = port_base.checked_add(offset).ok_or_else(|| {
            anyhow::anyhow!(
                "provider '{}' port {port_base} + {idx} overflows u16",
                provider.name
            )
        })?;
        if !wait_port_free(port, port_wait) {
            bail!(
                "provider '{}' loopback port 127.0.0.1:{port} is already in use \
                 (still busy after waiting {}s)",
                provider.name,
                port_wait.as_secs_f32()
            );
        }

        let log_path = evidence_dir.join(format!("provider-{}.log.jsonl", provider.name));
        std::fs::write(&log_path, "")?;
        let out_path = evidence_dir.join(format!("provider-{}.out", provider.name));
        let out_file = std::fs::File::create(&out_path)?;
        let err_file = out_file.try_clone()?;
        running.logs.push(RawLog(log_path.clone()));
        running.logs.push(RawLog(out_path.clone()));

        // It runs in the folder of the evidence, where a path from ours is of nothing.
        let whole_log = crate::lifecycle::absolutize_path(&log_path)?;
        let substitute = |val: &str| match val {
            "{port}" => port.to_string(),
            "{log}" => whole_log.display().to_string(),
            other => other.to_string(),
        };

        let mut args = Vec::with_capacity(provider.args.len());
        for raw_arg in &provider.args {
            env_guard::validate_provider_arg(raw_arg)
                .with_context(|| format!("provider '{}'", provider.name))?;
            args.push(substitute(raw_arg));
        }

        let mut env_pairs = Vec::with_capacity(provider.env.len());
        for (k, v) in &provider.env {
            env_guard::validate_provider_env(k, v, env_guard_cfg)
                .with_context(|| format!("provider '{}'", provider.name))?;
            env_pairs.push((k.clone(), substitute(v)));
        }

        let mut cmd = Command::new(&providers_cfg.runtime);
        if is_node_runtime(&providers_cfg.runtime) {
            cmd.arg("--title=anabasis-provider");
        }
        cmd.arg(&script)
            .args(&args)
            .current_dir(evidence_dir)
            .env_clear();

        // Minimal execution environment so the configured runtime can launch.
        if let Some(path) = std::env::var_os("PATH") {
            cmd.env("PATH", path);
        }
        #[cfg(unix)]
        {
            if let Some(home) = std::env::var_os("HOME") {
                cmd.env("HOME", home);
            }
            if let Some(tmpdir) = std::env::var_os("TMPDIR") {
                cmd.env("TMPDIR", tmpdir);
            }
        }
        #[cfg(windows)]
        {
            for key in [
                "SYSTEMROOT",
                "COMSPEC",
                "PATHEXT",
                "TEMP",
                "TMP",
                "USERPROFILE",
            ] {
                if let Some(val) = std::env::var_os(key) {
                    cmd.env(key, val);
                }
            }
        }

        // Dead proxy defaults block external egress from fake providers.
        for (k, v) in env_guard::dead_proxy_env(env_guard_cfg) {
            cmd.env(k, v);
        }
        for (k, v) in env_pairs {
            cmd.env(k, v);
        }

        cmd.stdin(Stdio::null())
            .stdout(Stdio::from(out_file))
            .stderr(Stdio::from(err_file));

        let child = cmd.spawn().with_context(|| {
            format!(
                "failed to spawn provider '{}' with runtime '{}'",
                provider.name, providers_cfg.runtime
            )
        })?;
        let pid = child.id();
        running.children.push(child);
        running.ports.push(port);

        let script_marker = script
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("anabasis-provider");
        std::fs::write(
            pids_dir.join(&provider.name),
            match started_at(pid) {
                Some(started) => format!("{pid}\n{script_marker}\n{started}\n"),
                None => format!("{pid}\n{script_marker}\n"),
            },
        )?;

        let child_ref = running.children.last_mut().expect("just pushed child");
        let listen_addrs = wait_for_ready(child_ref, pid, port, &out_path)
            .with_context(|| format!("provider '{}'", provider.name))?;

        running.records.push(ProviderRecord {
            name: provider.name.clone(),
            script: provider.script.clone(),
            port,
            pid,
            env_var: provider.env_var.clone(),
            url: format!("http://127.0.0.1:{port}"),
            listen_addrs,
            log: log_path,
        });
    }

    if !running.records.is_empty() {
        std::fs::write(
            evidence_dir.join("providers.json"),
            serde_json::to_string_pretty(&running.records)?,
        )?;
    }

    Ok(running)
}

/// Resolves a provider script path strictly inside `search_paths` rooted at
/// `search_roots`. Rejects empty paths, absolute paths, `..` segments, and
/// symlinks escaping the allowed base directory.
pub fn resolve_script(
    script: &str,
    search_paths: &[String],
    search_roots: &[&Path],
) -> Result<PathBuf> {
    if script.trim().is_empty() {
        bail!("provider script path cannot be empty");
    }
    let rel = Path::new(script);
    if rel.is_absolute()
        || script.starts_with('/')
        || script.starts_with('\\')
        || rel.components().any(|c| matches!(c, Component::ParentDir))
    {
        bail!("provider script '{script}' must be a relative path without '..'");
    }

    let mut checked_bases = Vec::new();

    for entry in search_paths {
        let (alias, dir_spec) = split_search_path(entry);
        let dir_path = Path::new(dir_spec);
        if dir_path
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            bail!("providers.search_paths entry '{entry}' cannot contain '..'");
        }

        let stripped_for_alias = match alias {
            Some(prefix) => {
                let Some(rest) = script
                    .strip_prefix(prefix)
                    .and_then(|s| s.strip_prefix('/').or_else(|| s.strip_prefix('\\')))
                else {
                    continue;
                };
                Some(rest)
            }
            None => None,
        };

        for root in search_roots {
            let base_candidate = if dir_path.is_absolute() {
                dir_path.to_path_buf()
            } else {
                root.join(dir_path)
            };
            let Ok(base_real) = base_candidate.canonicalize() else {
                checked_bases.push(base_candidate.display().to_string());
                continue;
            };

            let mut script_candidates = Vec::new();
            if let Some(rest) = stripped_for_alias {
                script_candidates.push(base_real.join(rest));
            } else {
                // Support both `providers/mock.mjs` (prefixed with search_path) and `mock.mjs`.
                let normalized_dir = dir_spec.trim_end_matches(['/', '\\']);
                if let Some(after) = script
                    .strip_prefix(normalized_dir)
                    .and_then(|s| s.strip_prefix('/').or_else(|| s.strip_prefix('\\')))
                {
                    script_candidates.push(base_real.join(after));
                }
                script_candidates.push(base_real.join(script));
            }

            for candidate in script_candidates {
                if !candidate.exists() && std::fs::symlink_metadata(&candidate).is_err() {
                    continue;
                }
                let real = candidate.canonicalize().with_context(|| {
                    format!(
                        "failed to resolve provider script '{}'",
                        candidate.display()
                    )
                })?;
                if !real.starts_with(&base_real) {
                    bail!(
                        "provider script '{script}' resolves outside allowed directory {}",
                        base_real.display()
                    );
                }
                if !real.is_file() {
                    bail!("provider script '{script}' is not a regular file");
                }
                return Ok(real);
            }
        }
    }

    bail!(
        "provider script '{script}' not found in configured search_paths ({:?}; checked {:?})",
        search_paths,
        checked_bases
    )
}

/// Splits `"alias:dir"` into `(Some("alias"), "dir")`, ignoring single-letter
/// Windows drive prefixes like `"C:\\..."`.
fn split_search_path(entry: &str) -> (Option<&str>, &str) {
    if let Some((prefix, rest)) = entry.split_once(':')
        && prefix.len() > 1
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return (Some(prefix), rest);
    }
    (None, entry)
}

fn is_node_runtime(runtime: &str) -> bool {
    let base = Path::new(runtime)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(runtime)
        .to_ascii_lowercase();
    matches!(base.as_str(), "node" | "node.exe")
}

fn connect(port: u16) -> std::io::Result<TcpStream> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(200))
}

/// Whether something on `127.0.0.1:<port>` takes connections. When in doubt, it does not.
fn port_answers(port: u16) -> bool {
    connect(port).is_ok()
}

/// Whether nobody else can listen on `127.0.0.1:<port>`. When in doubt, it is busy: a server that
/// hangs has the port, and connections to it time out once its queue is full.
pub fn is_port_busy(port: u16) -> bool {
    match connect(port) {
        Ok(_) => true,
        // Windows takes longer than this to refuse, and refuses when the queue is full.
        Err(e) => cfg!(unix) && e.kind() != std::io::ErrorKind::ConnectionRefused,
    }
}

/// Verifies that every recorded provider is still listening, and only on loopback. The addresses
/// of one are empty when the system does not say them.
pub fn verify_providers_alive(records: &[ProviderRecord]) -> Result<BTreeMap<String, Vec<String>>> {
    Ok(look_at_providers(records)?.0)
}

/// [`verify_providers_alive`], and what could not be looked at.
#[allow(clippy::type_complexity)]
pub(crate) fn look_at_providers(
    records: &[ProviderRecord],
) -> Result<(BTreeMap<String, Vec<String>>, Vec<String>)> {
    let (mut out, mut unseen) = (BTreeMap::new(), Vec::new());
    for rec in records {
        let name = &rec.name;
        // Whoever has its port now is another program.
        if pid_alive(rec.pid) == Some(false) {
            bail!("fake provider '{name}' (pid {}) has ended", rec.pid);
        }
        let seen = listening(rec.pid, Some(rec.port));
        ensure_loopback_addrs(name, &seen.addrs)?;
        if seen.is_said && seen.addrs.is_empty() {
            bail!(
                "fake provider '{name}' (pid {}) is no longer listening",
                rec.pid
            );
        }
        if !seen.is_said && !port_answers(rec.port) {
            bail!(
                "fake provider '{name}' is no longer accepting connections on 127.0.0.1:{}",
                rec.port
            );
        }
        if !seen.is_said {
            unseen.push(format!(
                "nobody looked at whether provider '{name}' listens only on loopback: this system \
                 does not say where a process listens"
            ));
        } else if let Some(why) = seen.unseen {
            unseen.push(format!("provider '{name}' listens on loopback, but {why}"));
        }
        let addrs = seen.addrs.iter().map(SocketAddr::to_string).collect();
        out.insert(name.clone(), addrs);
    }
    Ok((out, unseen))
}

fn wait_for_ready(child: &mut Child, pid: u32, port: u16, out_path: &Path) -> Result<Vec<String>> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            let output = std::fs::read_to_string(out_path).unwrap_or_default();
            let trimmed = output.trim();
            if trimmed.is_empty() {
                bail!("exited early with status {status} before listening on 127.0.0.1:{port}");
            }
            bail!(
                "exited early with status {status} before listening on 127.0.0.1:{port}: {trimmed}"
            );
        }

        let seen = listening(pid, Some(port));
        let is_up = seen.addrs.iter().any(|a| a.port() == port);
        if is_up || (!seen.is_said && port_answers(port)) {
            ensure_loopback_addrs("provider", &seen.addrs)?;
            return Ok(seen.addrs.iter().map(SocketAddr::to_string).collect());
        }

        if start.elapsed() > STARTUP_TIMEOUT {
            bail!(
                "did not start listening on 127.0.0.1:{port} within {}s",
                STARTUP_TIMEOUT.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn ensure_loopback_addrs(label: &str, addrs: &[SocketAddr]) -> Result<()> {
    let is_local = |addr: &SocketAddr| match addr.ip().to_canonical() {
        IpAddr::V4(ip) => ip == Ipv4Addr::LOCALHOST,
        IpAddr::V6(ip) => ip == Ipv6Addr::LOCALHOST,
    };
    if let Some(non_loopback) = addrs.iter().find(|addr| !is_local(addr)) {
        bail!("{label} listens on {non_loopback}, outside loopback (127.0.0.1 / [::1])");
    }
    Ok(())
}

/// The TCP and UDP addresses where `pid` listens. `None` when the system does not say them: only
/// Linux does, and not for a process that it hides.
pub fn listen_addrs_for_pid(pid: u32) -> Option<Vec<String>> {
    let seen = listening(pid, None);
    (seen.is_said && seen.unseen.is_none())
        .then(|| seen.addrs.iter().map(SocketAddr::to_string).collect())
}

/// What the system says of where a provider listens.
struct Listening {
    /// Every one that was seen, also when others were not.
    addrs: Vec<SocketAddr>,
    /// Whether the system says where its processes listen.
    is_said: bool,
    /// What was not seen of this process, when the system says the rest.
    unseen: Option<&'static str>,
}

/// Where `pid` listens. When it does not listen on the TCP `port`, also who does, which may be a
/// process that `pid` started.
#[cfg(target_os = "linux")]
fn listening(pid: u32, port: Option<u16>) -> Listening {
    let of_port = |socket: &&Socket| socket.is_tcp && Some(socket.addr.port()) == port;
    let (mut sockets, mut is_said) = Socket::all();
    // The table first: a server that takes one connection and ends would not be in it after this.
    if !sockets.iter().any(|s| of_port(&s)) && port.is_some_and(port_answers) {
        // It may have come up in between. If not, the table is always empty, as in WSL 1.
        (sockets, is_said) = Socket::all();
        is_said &= sockets.iter().any(|s| of_port(&s));
    }

    let (own, is_whole) = sockets_of(pid);
    let mut seen: Vec<&Socket> = sockets.iter().filter(|s| own.contains(&s.inode)).collect();
    let mut unseen = (!is_whole).then_some(HIDDEN);
    if !seen.iter().any(of_port) {
        let (mut started, mut are_whole) = (Vec::new(), true);
        for (pid, _) in descendants(pid, Of::AnySession) {
            let (inodes, is_whole) = sockets_of(pid);
            started.extend(inodes);
            are_whole &= is_whole;
        }
        let have_port: Vec<&Socket> = sockets.iter().filter(of_port).collect();
        if !are_whole {
            unseen = Some(HIDDEN);
        } else if !have_port.is_empty() && !have_port.iter().any(|s| started.contains(&s.inode)) {
            unseen = unseen.or(Some(OF_ANOTHER));
        }
        // Whoever they are of: a server that lost its parent may be open next to one that is not.
        seen.extend(have_port);
    }
    Listening {
        addrs: seen.iter().map(|s| s.addr).collect(),
        is_said,
        unseen,
    }
}

#[cfg(target_os = "linux")]
const HIDDEN: &str = "the system hides whether its processes listen anywhere else";

/// Not refused: it may be the one of a container that the provider started.
#[cfg(target_os = "linux")]
const OF_ANOTHER: &str =
    "its port is of a process that it did not start, so it may be another program";

#[cfg(not(target_os = "linux"))]
fn listening(_pid: u32, _port: Option<u16>) -> Listening {
    Listening {
        addrs: Vec::new(),
        is_said: false,
        unseen: None,
    }
}

/// The inodes of the sockets of `pid`, and whether they are all.
#[cfg(target_os = "linux")]
fn sockets_of(pid: u32) -> (Vec<String>, bool) {
    let files = match std::fs::read_dir(format!("/proc/{pid}/fd")) {
        Ok(files) => files,
        // One that ended has none.
        Err(e) => return (Vec::new(), e.kind() == std::io::ErrorKind::NotFound),
    };
    let (mut inodes, mut is_whole) = (Vec::new(), true);
    for file in files.flatten() {
        match std::fs::read_link(file.path()) {
            Ok(link) => inodes.extend(link.to_str().and_then(|link| {
                let inode = link.strip_prefix("socket:[")?.strip_suffix(']')?;
                Some(inode.to_string())
            })),
            // It was closed in between.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => is_whole = false,
        }
    }
    (inodes, is_whole)
}

/// A row of `/proc/net/{tcp,udp}{,6}`.
#[cfg(target_os = "linux")]
struct Socket {
    is_tcp: bool,
    addr: SocketAddr,
    inode: String,
}

#[cfg(target_os = "linux")]
impl Socket {
    /// Every one that listens, and whether every table could be read.
    fn all() -> (Vec<Self>, bool) {
        let (mut sockets, mut is_said) = (Vec::new(), true);
        for (table, listens) in [("tcp", "0A"), ("tcp6", "0A"), ("udp", "07"), ("udp6", "07")] {
            let is_tcp = table.starts_with("tcp");
            match std::fs::read_to_string(format!("/proc/net/{table}")) {
                Ok(rows) => {
                    let rows = rows.lines();
                    sockets.extend(rows.filter_map(|row| Self::of_row(row, listens, is_tcp)));
                }
                // The ones of IPv6 are not there when the system has none.
                Err(e) if table.ends_with('6') && e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => is_said = false,
            }
        }
        (sockets, is_said)
    }

    /// The one of `row`, if its state is `listens`.
    fn of_row(row: &str, listens: &str, is_tcp: bool) -> Option<Self> {
        let columns: Vec<&str> = row.split_whitespace().collect();
        if *columns.get(3)? != listens {
            return None;
        }
        let (ip, port) = columns[1].split_once(':')?;
        // Each group of eight digits is four bytes of the address, as a number of this machine.
        let bytes: Vec<u8> = (0..ip.len() / 8)
            .map(|n| u32::from_str_radix(ip.get(n * 8..n * 8 + 8)?, 16).ok())
            .collect::<Option<Vec<u32>>>()?
            .into_iter()
            .flat_map(u32::to_ne_bytes)
            .collect();
        let ip = match *bytes {
            [a, b, c, d] => IpAddr::from([a, b, c, d]),
            _ => IpAddr::from(<[u8; 16]>::try_from(bytes).ok()?),
        };
        let addr = SocketAddr::new(ip, u16::from_str_radix(port, 16).ok()?);
        Some(Self {
            is_tcp,
            addr,
            inode: columns.get(9)?.to_string(),
        })
    }
}

/// Terminates leftover fake providers recorded in `pids_dir` from a previous
/// crashed run. Only removes a PID file once the process has exited.
pub fn cleanup_leftovers(pids_dir: &Path) -> Result<()> {
    cleanup_leftovers_with_grace(pids_dir, Duration::from_secs(5))
}

fn cleanup_leftovers_with_grace(pids_dir: &Path, grace: Duration) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(pids_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(text) = std::fs::read_to_string(&path) {
            let mut lines = text.lines();
            if let Some(pid) = lines.next().and_then(|l| l.trim().parse::<u32>().ok()) {
                let marker = lines.next().map(str::trim).filter(|s| !s.is_empty());
                let started = lines.next().and_then(|l| l.trim().parse::<u64>().ok());
                let is_it = match started {
                    Some(started) => started_at(pid) == Some(started),
                    // As in `down`: one that is newer than the file is another program.
                    None => is_process_of(pid, &path),
                };
                if is_it {
                    cleanup_pid_if_provider(pid, marker, grace)?;
                }
            }
        }
        let _ = std::fs::remove_file(&path);
    }
    let _ = std::fs::remove_dir(pids_dir);
    Ok(())
}

#[cfg(unix)]
fn cleanup_pid_if_provider(pid: u32, marker: Option<&str>, grace: Duration) -> Result<()> {
    if !is_pid_alive(pid) {
        return Ok(());
    }
    let cmdline = read_pid_cmdline(pid);
    let matches_provider =
        cmdline.contains("anabasis-provider") || marker.is_some_and(|m| cmdline.contains(m));
    if !matches_provider {
        return Ok(());
    }
    if terminate_tree(pid, grace) == Ended::No {
        bail!("leftover fake provider pid {pid} did not exit after SIGKILL");
    }
    Ok(())
}

/// Ends a process that this one started, after `ask` asked it to, and what it started.
pub(crate) fn end_child(child: &mut Child, ask: impl FnOnce()) {
    // Listed before: once it ends, nobody says any more that they are of it. And the number of one
    // that already ended may be of another program by now.
    let started = match child.try_wait() {
        Ok(None) => descendants(child.id(), Of::ItsSession),
        _ => Vec::new(),
    };
    ask();
    let _ = child.kill();
    let _ = child.wait();
    end_processes(&started);
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    Yes,
    No,
    /// This process runs under it.
    LeftAlone,
}

/// Asks a process of an earlier run to end, kills it after `grace`, and ends what it started.
pub(crate) fn terminate_tree(pid: u32, grace: Duration) -> Ended {
    if is_over_this_one(pid) {
        return Ended::LeftAlone;
    }
    if pid_alive(pid) == Some(false) {
        return Ended::Yes;
    }
    let started = descendants(pid, Of::ItsSession);
    if !terminate_pid(pid, grace) {
        // It may be of another user, and then what it started is not of the project either.
        return Ended::No;
    }
    end_processes(&started);
    Ended::Yes
}

/// Whether `pid` is this process, or one that has it under it. For `kill`, 0 is its whole group.
fn is_over_this_one(pid: u32) -> bool {
    let own = std::process::id();
    if pid == own || pid == 0 {
        return true;
    }
    #[cfg(target_os = "linux")]
    if is_own_proc() {
        let parent = |of: &u32| stat_of(*of)?.get(1)?.parse().ok();
        return std::iter::successors(Some(own), parent).any(|above| above == pid);
    }
    false
}

/// By the shell, which has its own `kill`: a small container may not have the program.
#[cfg(unix)]
fn signal(sig: &str, pid: u32) {
    let _ = Command::new("sh")
        .args(["-c", &format!("kill {sig} {pid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// A process and when it started: the system gives the number of one that ended to another one.
type Started = (u32, u64);

/// Which of the processes that another one started.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Of {
    /// The ones that end with it. One that opened a session of its own said that it goes on after
    /// it: the daemon that a build tool starts, and shares with other terminals.
    ItsSession,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    AnySession,
}

/// Not so with a `/proc` of other numbers, as one that a container got from outside.
#[cfg(target_os = "linux")]
fn is_own_proc() -> bool {
    let own = std::fs::read_link("/proc/self").ok();
    own == Some(PathBuf::from(std::process::id().to_string()))
}

/// The processes that `pid` started, and the ones that those started. Only Linux says them.
#[cfg(target_os = "linux")]
fn descendants(pid: u32, of: Of) -> Vec<Started> {
    if !is_own_proc() {
        return Vec::new();
    }
    let (Some(started), Some(session)) = (started_at(pid), session_of(pid)) else {
        return Vec::new();
    };
    let processes = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    let all: Vec<(u32, Started)> = processes
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse().ok()?;
            let stat = stat_of(pid)?;
            if of == Of::ItsSession && stat.get(3) != Some(&session) {
                return None;
            }
            Some((
                stat.get(1)?.parse().ok()?,
                (pid, stat.get(19)?.parse().ok()?),
            ))
        })
        .collect();
    tree_of((pid, started), &all, |(pid, at)| {
        started_at(*pid) == Some(*at)
    })
}

/// The ones of `all`, each with the number of its parent, that are under `root`. They are read one
/// by one, and a number may change hands meanwhile: nobody is older than its parent, and a parent
/// has to be `still_there` after all were read.
#[cfg(target_os = "linux")]
fn tree_of(
    root: Started,
    all: &[(u32, Started)],
    still_there: impl Fn(&Started) -> bool,
) -> Vec<Started> {
    let mut found = Vec::new();
    let mut parents = vec![root];
    while let Some(parent) = parents.pop() {
        if !still_there(&parent) {
            continue;
        }
        for (of, child) in all {
            if *of == parent.0 && child.1 >= parent.1 && !found.contains(child) {
                found.push(*child);
                parents.push(*child);
            }
        }
    }
    found
}

#[cfg(target_os = "linux")]
fn session_of(pid: u32) -> Option<String> {
    stat_of(pid)?.get(3).cloned()
}

/// When `pid` started, in hundredths of a second after the boot.
#[cfg(target_os = "linux")]
fn started_at(pid: u32) -> Option<u64> {
    stat_of(pid)?.get(19)?.parse().ok()
}

#[cfg(not(target_os = "linux"))]
fn started_at(_pid: u32) -> Option<u64> {
    None
}

#[cfg(not(target_os = "linux"))]
fn descendants(_pid: u32, _of: Of) -> Vec<Started> {
    Vec::new()
}

/// Kills the ones that are still the processes that were listed, and waits until they are gone, as
/// what comes next may want their ports.
fn end_processes(listed: &[Started]) {
    #[cfg(target_os = "linux")]
    {
        let is_there =
            |(pid, started): &&Started| started_at(*pid) == Some(*started) && is_pid_alive(*pid);
        for (pid, _) in listed.iter().filter(is_there) {
            signal("-KILL", *pid);
        }
        let deadline = Instant::now() + PORT_RELEASE_ON_DROP;
        while listed.iter().any(|process| is_there(&process)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = listed;
}

/// What `/proc/<pid>/stat` has after the name: the state, the parent and, in the places 3, 17
/// and 19, its session, how many threads it has and when it started.
#[cfg(target_os = "linux")]
fn stat_of(pid: u32) -> Option<Vec<String>> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, after_name) = stat.rsplit_once(')')?;
    Some(after_name.split_whitespace().map(str::to_string).collect())
}

/// Asks the process to end, and kills it after `grace`. Returns whether it is gone.
#[cfg(unix)]
fn terminate_pid(pid: u32, grace: Duration) -> bool {
    // Once it ends, its number may be of another program.
    let started = started_at(pid);
    let is_there = || is_pid_alive(pid) && started_at(pid) == started;
    for sig in ["-TERM", "-KILL"] {
        signal(sig, pid);
        let deadline = Instant::now() + grace;
        while is_there() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        if !is_there() {
            return true;
        }
    }
    false
}

#[cfg(not(unix))]
fn terminate_pid(_pid: u32, _grace: Duration) -> bool {
    false
}

#[cfg(not(unix))]
fn cleanup_pid_if_provider(_pid: u32, _marker: Option<&str>, _grace: Duration) -> Result<()> {
    Ok(())
}

/// How long ago the process `pid` started. `None` when the system does not say.
#[cfg(target_os = "linux")]
fn running_for(pid: u32) -> Option<Duration> {
    let started = started_at(pid)? as f64;
    let uptime = std::fs::read_to_string("/proc/uptime").ok()?;
    let uptime: f64 = uptime.split_whitespace().next()?.parse().ok()?;
    Duration::try_from_secs_f64(uptime - started / 100.0).ok()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn running_for(pid: u32) -> Option<Duration> {
    let ps = Command::new("ps")
        .args(["-o", "etime=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    // [[days-]hours:]minutes:seconds
    let text = String::from_utf8(ps.stdout).ok()?;
    let (days, time) = text.trim().split_once('-').unwrap_or(("0", text.trim()));
    let of_a_day = time
        .split(':')
        .try_fold(0, |sum, part| Some(sum * 60 + part.parse::<u64>().ok()?))?;
    Some(Duration::from_secs(
        days.parse::<u64>().ok()? * 86_400 + of_a_day,
    ))
}

#[cfg(not(unix))]
fn running_for(_pid: u32) -> Option<Duration> {
    None
}

/// Whether the live process `pid` is the one that `pid_file` was written for. The system gives
/// the number of a process that ended to another one, which then started after the file.
pub(crate) fn is_process_of(pid: u32, pid_file: &Path) -> bool {
    let written = std::fs::metadata(pid_file).and_then(|file| file.modified());
    let (Ok(written), Some(running_for)) = (written, running_for(pid)) else {
        return false;
    };
    let file_age = written.elapsed().unwrap_or_default();
    running_for + Duration::from_secs(2) >= file_age
}

/// Whether `pid` is a live (non-zombie) process. `None` where this cannot be checked.
pub(crate) fn pid_alive(pid: u32) -> Option<bool> {
    // Without `/proc`, nobody is seen, alive or not.
    #[cfg(target_os = "linux")]
    {
        Path::new("/proc/self/stat")
            .exists()
            .then(|| is_pid_alive(pid))
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        Some(is_pid_alive(pid))
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

#[cfg(target_os = "linux")]
fn is_pid_alive(pid: u32) -> bool {
    // The first thread may have ended while others still have the files and the ports.
    stat_of(pid).is_some_and(|stat| {
        let has_ended = stat
            .first()
            .is_some_and(|state| state == "Z" || state == "X");
        !has_ended || stat.get(17).is_some_and(|n| n != "0" && n != "1")
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
fn is_pid_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(target_os = "linux")]
fn read_pid_cmdline(pid: u32) -> String {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|b| String::from_utf8_lossy(&b).replace('\0', " "))
        .unwrap_or_default()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn read_pid_cmdline(pid: u32) -> String {
    Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    #[test]
    fn resolves_scripts_inside_search_paths_and_rejects_escapes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("providers")).unwrap();
        std::fs::create_dir_all(root.join(".skills/verify")).unwrap();
        std::fs::write(root.join("providers/mock.mjs"), "console.log('hi')").unwrap();
        std::fs::write(root.join(".skills/verify/hook.mjs"), "console.log('ok')").unwrap();
        std::fs::write(root.join("outside.mjs"), "nope").unwrap();

        let paths = vec!["providers".to_string(), "verify:.skills/verify".to_string()];

        let p1 = resolve_script("mock.mjs", &paths, &[root]).unwrap();
        assert!(p1.ends_with("providers/mock.mjs"));
        let p2 = resolve_script("providers/mock.mjs", &paths, &[root]).unwrap();
        assert_eq!(p1, p2);
        let p3 = resolve_script("verify/hook.mjs", &paths, &[root]).unwrap();
        assert!(p3.ends_with(".skills/verify/hook.mjs"));

        // Reject traversal & absolute paths.
        assert!(resolve_script("../outside.mjs", &paths, &[root]).is_err());
        assert!(resolve_script("providers/../outside.mjs", &paths, &[root]).is_err());
        assert!(resolve_script("/etc/passwd", &paths, &[root]).is_err());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("outside.mjs"), root.join("providers/escape.mjs"))
                .unwrap();
            let err = resolve_script("escape.mjs", &paths, &[root]).unwrap_err();
            assert!(
                format!("{err:#}").contains("outside allowed directory"),
                "{err:#}"
            );
        }
    }

    #[test]
    fn spawns_loopback_provider_with_clean_env_and_drops_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("providers")).unwrap();
        std::fs::write(
            root.join("providers/echo.mjs"),
            r#"
import http from 'node:http';
import fs from 'node:fs';
const e = process.env;
fs.writeFileSync(
  process.argv[3],
  JSON.stringify({
    portArg: process.argv[2],
    portEnv: e.PORT,
    mode: e.MOCK_MODE,
    user: e.MOCK_USER,
    proxy: e.HTTPS_PROXY,
    leakedParent: e.ANABASIS_TEST_PARENT_LEAK ?? null,
  }) + '\n'
);
const srv = http.createServer((req, res) => {
  res.writeHead(200, { 'content-type': 'application/json' });
  res.end(JSON.stringify({ ok: true, path: req.url }));
});
srv.listen(Number(e.PORT), '127.0.0.1');
"#,
        )
        .unwrap();

        let port = crate::test_ports::free_port();
        let provider = FakeProvider {
            name: "echo".into(),
            script: "echo.mjs".into(),
            args: vec!["{port}".into(), "{log}".into()],
            env: BTreeMap::from([
                ("PORT".into(), "{port}".into()),
                ("MOCK_MODE".into(), "fast".into()),
                ("MOCK_USER".into(), "qa-user".into()),
            ]),
            env_var: Some("ECHO_BASE_URL".into()),
        };

        let cfg = ProvidersConfig {
            search_paths: vec!["providers".into()],
            port_base: port,
            max_per_run: 6,
            runtime: "node".into(),
        };
        let guard = EnvGuardConfig::default();
        let pids_dir = root.join("pids");
        let ev_dir = root.join("ev");

        let running =
            start_providers(&[provider], &cfg, &guard, port, &[root], &pids_dir, &ev_dir).unwrap();
        assert_eq!(running.records.len(), 1);
        let rec = &running.records[0];
        assert_eq!(rec.port, port);
        assert_eq!(
            running.env_vars()["ECHO_BASE_URL"],
            format!("http://127.0.0.1:{port}")
        );
        assert!(ev_dir.join("providers.json").exists());

        let log_json: serde_json::Value =
            serde_json::from_str(std::fs::read_to_string(&rec.log).unwrap().trim()).unwrap();
        assert_eq!(log_json["portArg"], port.to_string());
        assert_eq!(log_json["portEnv"], port.to_string());
        assert_eq!(log_json["mode"], "fast");
        assert_eq!(log_json["user"], "qa-user");
        assert_eq!(log_json["proxy"], "http://127.0.0.1:9");
        assert_eq!(log_json["leakedParent"], serde_json::Value::Null);

        let body: serde_json::Value = ureq::get(&format!("http://127.0.0.1:{port}/ping"))
            .call()
            .unwrap()
            .into_json()
            .unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["path"], "/ping");

        verify_providers_alive(&running.records).unwrap();
        drop(running);
        std::thread::sleep(Duration::from_millis(100));
        assert!(!is_port_busy(port), "provider port stayed open after drop");
    }

    struct KillOnDrop(Option<Child>);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    /// Holds `port` for `hold` in a process of its own, from when this returns. The processes that
    /// other tests start would get a socket of this one, and keep it until they run their program.
    fn hold_port(port: u16, hold: Duration) -> KillOnDrop {
        let script = format!(
            "require('node:net').createServer().listen({port}, '127.0.0.1', () => {{\
               console.log('held'); setTimeout(() => process.exit(), {}); }})",
            hold.as_millis()
        );
        let mut holder = Command::new("node")
            .args(["-e", &script])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = [0; 4];
        holder
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut said)
            .unwrap();
        KillOnDrop(Some(holder))
    }

    fn listening_provider(root: &Path) -> (FakeProvider, ProvidersConfig) {
        std::fs::create_dir_all(root.join("providers")).unwrap();
        std::fs::write(
            root.join("providers/up.mjs"),
            "import http from 'node:http';\n\
             http.createServer((_q, r) => r.end('ok')).listen(Number(process.env.PORT), '127.0.0.1');\n",
        )
        .unwrap();
        let provider = FakeProvider {
            name: "up".into(),
            script: "up.mjs".into(),
            args: vec![],
            env: BTreeMap::from([("PORT".into(), "{port}".into())]),
            env_var: None,
        };
        let cfg = ProvidersConfig {
            search_paths: vec!["providers".into()],
            port_base: 0,
            max_per_run: 6,
            runtime: "node".into(),
        };
        (provider, cfg)
    }

    #[test]
    fn wait_port_free_returns_once_the_port_is_released() {
        let port = crate::test_ports::free_port();
        let _holder = hold_port(port, Duration::from_millis(300));
        assert!(is_port_busy(port));
        assert!(wait_port_free(port, Duration::from_secs(5)));
    }

    #[test]
    fn wait_port_free_gives_up_when_the_port_never_releases() {
        let port = crate::test_ports::free_port();
        let _holder = hold_port(port, Duration::from_secs(60));
        let started = Instant::now();
        assert!(!wait_port_free(port, Duration::from_millis(300)));
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "wait must stay bounded"
        );
    }

    /// A server that hangs: its socket listens, and nobody takes the connections.
    #[cfg(unix)]
    #[test]
    fn a_port_whose_server_does_not_answer_is_busy_and_not_ready() {
        let server = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        // Each one stays in the queue after this side closes it.
        let full = (0..10_000).find_map(|_| connect(port).err());
        assert_eq!(full.unwrap().kind(), std::io::ErrorKind::TimedOut);

        assert!(is_port_busy(port));
        assert!(!wait_port_free(port, Duration::from_millis(300)));
        let ready = wait_port_open("service", port, Duration::from_millis(300), None);
        let why = ready.unwrap_err().to_string();
        assert!(why.contains("did not listen"), "{why}");
    }

    #[test]
    fn provider_start_reuses_a_port_that_frees_up_while_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let (provider, cfg) = listening_provider(dir.path());
        let port = crate::test_ports::free_port();
        let _holder = hold_port(port, Duration::from_millis(500));
        let running = start_providers_waiting(
            &[provider],
            &cfg,
            &EnvGuardConfig::default(),
            port,
            &[dir.path()],
            &dir.path().join("pids"),
            &dir.path().join("ev"),
            Duration::from_secs(10),
        )
        .expect("the port frees up inside the wait budget");
        assert_eq!(running.records[0].port, port);
    }

    #[test]
    fn provider_start_fails_with_a_clear_error_when_the_port_never_frees() {
        let dir = tempfile::tempdir().unwrap();
        let (provider, cfg) = listening_provider(dir.path());
        let port = crate::test_ports::free_port();
        let _holder = hold_port(port, Duration::from_secs(60));
        let err = start_providers_waiting(
            &[provider],
            &cfg,
            &EnvGuardConfig::default(),
            port,
            &[dir.path()],
            &dir.path().join("pids"),
            &dir.path().join("ev"),
            Duration::from_millis(300),
        )
        .err()
        .expect("a port that stays busy must fail the start");
        let msg = format!("{err:#}");
        assert!(msg.contains("already in use"), "{msg}");
        assert!(msg.contains("still busy after waiting"), "{msg}");
    }

    #[test]
    fn dropping_providers_releases_their_ports_before_returning() {
        let dir = tempfile::tempdir().unwrap();
        let (provider, cfg) = listening_provider(dir.path());
        let port = crate::test_ports::free_port();
        let running = start_providers(
            std::slice::from_ref(&provider),
            &cfg,
            &EnvGuardConfig::default(),
            port,
            &[dir.path()],
            &dir.path().join("pids"),
            &dir.path().join("ev"),
        )
        .unwrap();
        drop(running);
        // No sleep: the drop itself must not return while the socket is still open.
        assert!(!is_port_busy(port));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sees_the_port_whoever_has_it_and_the_other_sockets_of_the_process() {
        let mapped = Ipv6Addr::from([0, 0, 0, 0, 0, 0xffff, 0x7f00, 1]);
        for (ip, is_local) in [
            (IpAddr::from(Ipv4Addr::LOCALHOST), true),
            (IpAddr::from(mapped), true),
            (IpAddr::from([127, 0, 0, 2]), false),
        ] {
            let server = match std::net::TcpListener::bind((ip, 0)) {
                Err(_) if ip.is_ipv6() => continue, // A system without IPv6.
                server => server.unwrap(),
            };
            let addr = server.local_addr().unwrap();
            let udp = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let udp = udp.local_addr().unwrap();

            let own = listening(std::process::id(), None);
            assert!(own.is_said && own.unseen.is_none());
            assert!(own.addrs.contains(&addr) && own.addrs.contains(&udp));

            // Of a process that does not have it, and did not start the one that has.
            let mut other = Command::new("sleep").arg("60").spawn().unwrap();
            let seen = listening(other.id(), Some(addr.port()));
            other.kill().unwrap();
            other.wait().unwrap();
            // Another program may have the same port in another address.
            assert!(seen.addrs.iter().all(|a| a.port() == addr.port()));
            assert!(seen.is_said && seen.addrs.contains(&addr));
            assert_eq!(seen.unseen, Some(OF_ANOTHER));
            assert_eq!(ensure_loopback_addrs("it", &[addr]).is_ok(), is_local);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_provider_that_ended_is_not_whoever_has_its_port() {
        let server = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut provider = Command::new("sleep").arg("60").spawn().unwrap();
        let port = server.local_addr().unwrap().port();
        let record = ProviderRecord {
            name: "bank".into(),
            script: "bank.mjs".into(),
            port,
            pid: provider.id(),
            env_var: None,
            url: format!("http://127.0.0.1:{port}"),
            listen_addrs: Vec::new(),
            log: PathBuf::new(),
        };
        let record = std::slice::from_ref(&record);
        let alive = verify_providers_alive(record);
        provider.kill().unwrap();
        provider.wait().unwrap();
        alive.unwrap();
        let why = verify_providers_alive(record).unwrap_err().to_string();
        assert!(why.contains("has ended"), "{why}");
    }

    /// A signal takes a moment.
    #[cfg(target_os = "linux")]
    fn wait_until_gone(pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while is_pid_alive(pid) {
            assert!(Instant::now() < deadline, "{pid} is still there");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// As `npm run` does: the process that has the port is not the one that was started.
    #[cfg(target_os = "linux")]
    #[test]
    fn what_a_provider_started_is_looked_at_and_ends_with_it() {
        for (host, is_local) in [("127.0.0.1", true), ("0.0.0.0", false)] {
            let dir = tempfile::tempdir().unwrap();
            let (mut provider, mut cfg) = listening_provider(dir.path());
            let up = dir.path().join("providers/up.mjs");
            let server = std::fs::read_to_string(&up).unwrap();
            std::fs::write(&up, server.replace("127.0.0.1", host)).unwrap();
            let (up, pid_file) = (up.display(), dir.path().join("server.pid"));
            let daemon_file = dir.path().join("daemon.pid");
            let shell = format!(
                "setsid sleep 60 &\necho $! > '{}'\nnode '{up}' &\necho $! > '{}'\nwait\n",
                daemon_file.display(),
                pid_file.display()
            );
            std::fs::write(dir.path().join("providers/up.sh"), shell).unwrap();
            provider.script = "up.sh".into();
            cfg.runtime = "sh".into();
            let port = crate::test_ports::free_port();

            let started = start_providers(
                &[provider],
                &cfg,
                &EnvGuardConfig::default(),
                port,
                &[dir.path()],
                &dir.path().join("pids"),
                &dir.path().join("ev"),
            );
            assert_eq!(started.is_ok(), is_local);
            let server = std::fs::read_to_string(&pid_file).unwrap();
            let server: u32 = server.trim().parse().unwrap();
            let daemon = std::fs::read_to_string(&daemon_file).unwrap();
            let daemon: u32 = daemon.trim().parse().unwrap();
            if let Ok(running) = started {
                let (addrs, unseen) = look_at_providers(&running.records).unwrap();
                assert_eq!(addrs["up"], [format!("127.0.0.1:{port}")]);
                assert_eq!(unseen, Vec::<String>::new());
                // The port in another address, which is not of the provider for sure.
                let _open = std::net::TcpListener::bind(("127.0.0.2", port)).unwrap();
                let why = look_at_providers(&running.records).unwrap_err();
                assert!(why.to_string().contains("outside loopback"), "{why}");
                assert!(is_pid_alive(server));
            }
            wait_until_gone(server);
            assert!(is_pid_alive(daemon), "it opened a session of its own");
            signal("-KILL", daemon);
            assert!(!is_port_busy(port));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_what_is_under_the_provider_for_sure_is_of_it() {
        // The number of the parent, and the process: its number and when it started.
        let all = [
            (1, (200, 50)),
            (200, (201, 60)),
            (201, (202, 60)),
            (200, (150, 40)), // Older than 200: it was of another one with that number.
            (200, (300, 70)), // Ended, and the number is of somebody else now.
            (300, (301, 80)),
            (1, (400, 90)),
        ];
        let mut found = tree_of((200, 50), &all, |process| *process != (300, 70));
        found.sort();
        assert_eq!(found, [(201, 60), (202, 60), (300, 70)]);
        assert!(tree_of((200, 50), &all, |process| *process != (200, 50)).is_empty());
    }

    /// A `sleep` that `/proc` already shows with its name. Right after `spawn`, the command line of a
    /// process may still be empty, and a leftover is only taken for a provider by it.
    #[cfg(target_os = "linux")]
    fn started_sleep() -> Child {
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !read_pid_cmdline(child.id()).contains("sleep") {
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("/proc did not show the command line of `sleep` in 5 s");
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        child
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_leftover_is_neither_a_newer_process_nor_this_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bank");
        let leave = |pid: u32, marker: &str, age: Duration| {
            std::fs::write(&file, format!("{pid}\n{marker}\n")).unwrap();
            let written = std::fs::File::options().write(true).open(&file).unwrap();
            let when = std::time::SystemTime::now() - age;
            written.set_modified(when).unwrap();
            cleanup_leftovers_with_grace(dir.path(), Duration::from_secs(5)).unwrap();
            std::fs::create_dir_all(dir.path()).unwrap();
        };
        let child = started_sleep();
        let pid = child.id();
        let _child = KillOnDrop(Some(child));
        leave(pid, "sleep", Duration::from_secs(3600));
        assert!(is_pid_alive(pid));
        leave(pid, "sleep", Duration::ZERO);
        assert!(!is_pid_alive(pid));

        // With the time when it started, the clock does not matter.
        let child = started_sleep();
        let (pid, started) = (child.id(), started_at(child.id()).unwrap());
        let _child = KillOnDrop(Some(child));
        leave(pid, &format!("sleep\n{}", started + 1), Duration::ZERO);
        assert!(is_pid_alive(pid));
        leave(pid, &format!("sleep\n{started}"), Duration::from_secs(3600));
        assert!(!is_pid_alive(pid));

        for pid in [0, std::process::id(), std::os::unix::process::parent_id()] {
            assert_eq!(terminate_tree(pid, Duration::ZERO), Ended::LeftAlone);
        }
        // The end of this process would be the end of the test.
        let own = std::env::args().next().unwrap();
        leave(std::process::id(), &own, Duration::ZERO);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_number_that_is_of_another_process_now_is_left_alone() {
        let child = Command::new("sleep").arg("60").spawn().unwrap();
        let pid = child.id();
        let _child = KillOnDrop(Some(child));
        let listed = descendants(std::process::id(), Of::ItsSession);
        let (_, started) = listed.iter().find(|(seen, _)| *seen == pid).unwrap();
        end_processes(&[(pid, started + 1)]);
        std::thread::sleep(Duration::from_millis(100));
        assert!(is_pid_alive(pid));
        end_processes(&[(pid, *started)]);
        wait_until_gone(pid);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn refuses_provider_listening_on_non_loopback() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("providers")).unwrap();
        std::fs::write(
            root.join("providers/open.mjs"),
            "import http from 'node:http'; http.createServer((q, r) => r.end('ok')).listen(Number(process.env.PORT), '0.0.0.0');\n",
        )
        .unwrap();

        let port = crate::test_ports::free_port();
        let provider = FakeProvider {
            name: "open".into(),
            script: "open.mjs".into(),
            args: vec![],
            env: BTreeMap::from([("PORT".into(), "{port}".into())]),
            env_var: None,
        };
        let cfg = ProvidersConfig::default();
        let guard = EnvGuardConfig::default();

        let err = start_providers(
            &[provider],
            &cfg,
            &guard,
            port,
            &[root],
            &root.join("pids"),
            &root.join("ev"),
        )
        .err()
        .expect("should refuse 0.0.0.0 listener");
        assert!(format!("{err:#}").contains("outside loopback"), "{err:#}");
        std::thread::sleep(Duration::from_millis(200));
        assert!(!is_port_busy(port), "refused provider stayed running");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cleanup_leftovers_terminates_stale_provider_process() {
        use std::os::unix::process::ExitStatusExt;

        let spawn_stale = |script: &str| -> KillOnDrop {
            let child = Command::new("bash").args(["-c", script]).spawn().unwrap();
            let pid = child.id();
            let guard = KillOnDrop(Some(child));
            // Wait until `exec -a anabasis-provider ...` has actually replaced bash.
            // Checking `.contains("anabasis-provider")` would match bash's own `-c`
            // argument before `trap`/`exec` run, racing with `execve` where
            // `/proc/<pid>/cmdline` briefly reads empty.
            let deadline = Instant::now() + Duration::from_secs(5);
            while !read_pid_cmdline(pid).starts_with("anabasis-provider ") {
                assert!(Instant::now() < deadline, "child did not reach exec");
                std::thread::sleep(Duration::from_millis(20));
            }
            guard
        };

        // 1. Public entry point terminates a normal stale provider on SIGTERM promptly.
        {
            let dir = tempfile::tempdir().unwrap();
            let pids_dir = dir.path().join("pids");
            std::fs::create_dir_all(&pids_dir).unwrap();

            let mut child = spawn_stale("exec -a anabasis-provider sleep 60");
            let pid = child.0.as_ref().unwrap().id();
            std::fs::write(
                pids_dir.join("stale"),
                format!("{pid}\nanabasis-provider\n"),
            )
            .unwrap();

            cleanup_leftovers(&pids_dir).unwrap();
            assert!(!is_pid_alive(pid), "leftover process survived SIGTERM");
            let status = child.0.take().unwrap().wait().unwrap();
            assert_eq!(status.signal(), Some(15), "expected SIGTERM, got {status}");
            assert!(!pids_dir.join("stale").exists());
        }

        // 2. A stale provider that ignores SIGTERM is escalated to SIGKILL after the grace window.
        {
            let dir = tempfile::tempdir().unwrap();
            let pids_dir = dir.path().join("pids");
            std::fs::create_dir_all(&pids_dir).unwrap();

            let mut child = spawn_stale("trap '' TERM; exec -a anabasis-provider sleep 60");
            let pid = child.0.as_ref().unwrap().id();
            std::fs::write(
                pids_dir.join("stale"),
                format!("{pid}\nanabasis-provider\n"),
            )
            .unwrap();

            cleanup_leftovers_with_grace(&pids_dir, Duration::from_millis(200)).unwrap();
            assert!(!is_pid_alive(pid), "leftover process survived SIGKILL");
            let status = child.0.take().unwrap().wait().unwrap();
            assert_eq!(status.signal(), Some(9), "expected SIGKILL, got {status}");
            assert!(!pids_dir.join("stale").exists());
        }
    }
}
