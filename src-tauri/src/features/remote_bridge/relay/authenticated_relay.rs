use super::BridgeResult;
use crate::features::proxy::{ProxyEndpoint, ProxyProtocol};
use futures_util::future::{AbortHandle, AbortRegistration};
use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const SHUTDOWN_BUDGET: Duration = Duration::from_secs(5);
pub(super) const SESSION_HEADER: &str = "x-proxyenv-session";

pub(super) use super::ai_policy::{AiRoutePolicy, AiToolScope};
pub(super) use super::route_state::{
    protocols_compatible_for_hot_migration, unix_now_secs, AiRouteMetadata, AuthorizationCutoff,
    RelayGateState, RelayMode, RouteBinding, RouteDrainReport,
};
use super::tool_adapter::RemoteToolId;

// Only the active AI relay can issue this route. It holds ONLY the live AI
// Session handle (zero static upstream copy) so both direct AI ingress and
// General-worker AI routing always observe the exact same active RouteBinding,
// route_generation, RelayGateState, and AiRoutePolicy (D05).
#[derive(Clone)]
pub(super) struct AiRoute {
    remote_port: u16,
    session: Arc<Session>,
}

impl AiRoute {
    fn request_line(&self, line: &str) -> Option<String> {
        let mut parts = line.split(' ');
        let method = parts.next()?;
        let target = parts.next()?;
        let version = parts.next()?;
        if parts.next().is_some()
            || !matches!(method, "GET" | "HEAD" | "POST")
            || !matches!(version, "HTTP/1.0" | "HTTP/1.1")
        {
            return None;
        }
        for host in ["127.0.0.1", "localhost", "[::1]"] {
            let prefix = format!("http://{host}:{}/", self.remote_port);
            if let Some(path) = target.strip_prefix(&prefix) {
                return Some(format!("{method} /{path} {version}"));
            }
        }
        None
    }
}

struct SessionConnections {
    binding: RouteBinding,
    gate_state: RelayGateState,
    entries: HashMap<u64, TrackedConnection>,
}

struct Session {
    secret: Zeroizing<[u8; 32]>,
    revoked: AtomicBool,
    enabled: AtomicBool,
    /// `(cutoff, propagate_revoke)`: primary session lanes propagate revocation
    /// to the shared cutoff; independent child lanes (such as the Windows AI
    /// lane) observe parent expiry/revocation fail-closed without revoking
    /// sibling lanes when hot-unplugged individually (D-F09).
    cutoff: OnceLock<(Arc<AuthorizationCutoff>, bool)>,
    next_connection: AtomicU64,
    connections: Mutex<SessionConnections>,
}

struct TrackedConnection {
    route_generation: u64,
    downstream: TcpStream,
    upstream: Option<TcpStream>,
    request: AbortHandle,
}

struct Registration {
    session: Arc<Session>,
    id: u64,
    route_generation: u64,
}

impl Registration {
    fn attach_upstream(&self, upstream: &TcpStream) -> Result<(), &'static str> {
        let socket = upstream.try_clone().map_err(|_| "relayUnavailable")?;
        let mut state = self
            .session
            .connections
            .lock()
            .map_err(|_| "relayUnavailable")?;
        if !self.session.available()
            || !state.gate_state.allows_traffic()
            || state.binding.route_generation != self.route_generation
        {
            let _ = upstream.shutdown(Shutdown::Both);
            return Err("relayUnauthorized");
        }
        let connection = state.entries.get_mut(&self.id).ok_or_else(|| {
            let _ = upstream.shutdown(Shutdown::Both);
            "relayUnavailable"
        })?;
        if connection.route_generation != self.route_generation || connection.request.is_aborted() {
            let _ = upstream.shutdown(Shutdown::Both);
            return Err("relayUnauthorized");
        }
        connection.upstream = Some(socket);
        Ok(())
    }

    /// Re-verifies under `Session::connections` that this connection's
    /// `route_generation` is STILL the active generation and the gate allows
    /// traffic (D-T17 pre-attach / pre-dispatch generation isolation).
    fn ensure_generation_active(&self) -> bool {
        let Ok(state) = self.session.connections.lock() else {
            return false;
        };
        if !self.session.available()
            || !state.gate_state.allows_traffic()
            || state.binding.route_generation != self.route_generation
        {
            return false;
        }
        state.entries.get(&self.id).is_some_and(|entry| {
            entry.route_generation == self.route_generation && !entry.request.is_aborted()
        })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.session.untrack(self.id);
    }
}

fn abort_all_tracked(entries: &HashMap<u64, TrackedConnection>) {
    for connection in entries.values() {
        connection.request.abort();
        let _ = connection.downstream.shutdown(Shutdown::Both);
        if let Some(upstream) = &connection.upstream {
            let _ = upstream.shutdown(Shutdown::Both);
        }
    }
}

impl Session {
    fn new(initial_binding: RouteBinding, initial_gate: RelayGateState) -> BridgeResult<Self> {
        let mut secret = Zeroizing::new([0u8; 32]);
        getrandom::fill(secret.as_mut()).map_err(|_| "stateUnavailable")?;
        Ok(Self {
            secret,
            revoked: AtomicBool::new(initial_gate == RelayGateState::Revoked),
            enabled: AtomicBool::new(initial_gate.allows_traffic()),
            cutoff: OnceLock::new(),
            next_connection: AtomicU64::new(1),
            connections: Mutex::new(SessionConnections {
                binding: initial_binding,
                gate_state: initial_gate,
                entries: HashMap::new(),
            }),
        })
    }

    fn token(&self) -> Zeroizing<String> {
        Zeroizing::new(hex::encode(self.secret.as_ref()))
    }

    fn accepts(&self, candidate: &[u8]) -> bool {
        if !self.available() || candidate.len() != 64 {
            return false;
        }
        let expected = self.token();
        expected
            .as_bytes()
            .iter()
            .zip(candidate)
            .fold(0u8, |difference, (left, right)| difference | (left ^ right))
            == 0
    }

    #[cfg(test)]
    fn track(
        self: &Arc<Self>,
        downstream: &TcpStream,
        request: AbortHandle,
    ) -> Result<Registration, &'static str> {
        self.track_for_current_route(downstream, request)
            .map(|(registration, _)| registration)
    }

    /// Atomically checks availability + authoritative `RelayGateState`, snapshots
    /// the current indivisible `RouteBinding`, and registers the connection under
    /// that `route_generation`.
    fn track_for_current_route(
        self: &Arc<Self>,
        downstream: &TcpStream,
        request: AbortHandle,
    ) -> Result<(Registration, RouteBinding), &'static str> {
        let id = self.next_connection.fetch_add(1, Ordering::Relaxed);
        let cloned = downstream.try_clone().map_err(|_| "relayUnavailable")?;
        let mut state = self.connections.lock().map_err(|_| "relayUnavailable")?;
        if !self.available() || !state.gate_state.allows_traffic() {
            return Err("relayUnauthorized");
        }
        let binding = state.binding.clone();
        let route_generation = binding.route_generation;
        state.entries.insert(
            id,
            TrackedConnection {
                route_generation,
                downstream: cloned,
                upstream: None,
                request,
            },
        );
        Ok((
            Registration {
                session: Arc::clone(self),
                id,
                route_generation,
            },
            binding,
        ))
    }

    fn untrack(&self, id: u64) {
        if let Ok(mut state) = self.connections.lock() {
            state.entries.remove(&id);
        }
    }

    fn gate_state(&self) -> RelayGateState {
        if self.revoked.load(Ordering::Acquire) {
            return RelayGateState::Revoked;
        }
        self.connections
            .lock()
            .map_or(RelayGateState::Revoked, |state| state.gate_state)
    }

    fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
        self.enabled.store(false, Ordering::Release);
        if let Some((cutoff, propagate_revoke)) = self.cutoff.get() {
            if *propagate_revoke {
                cutoff.revoke();
            }
        }
        if let Ok(mut state) = self.connections.lock() {
            state.gate_state = RelayGateState::Revoked;
            abort_all_tracked(&state.entries);
        }
    }

    fn available(&self) -> bool {
        !self.revoked.load(Ordering::Acquire)
            && self.enabled.load(Ordering::Acquire)
            && self
                .cutoff
                .get()
                .is_none_or(|(cutoff, _)| cutoff.is_allowed_now(unix_now_secs(), Instant::now()))
    }

    fn has_cutoff(&self) -> bool {
        self.cutoff.get().is_some()
    }

    #[cfg(windows)]
    fn attach_authorization_cutoff(
        &self,
        cutoff: Arc<AuthorizationCutoff>,
        propagate_revoke: bool,
    ) -> BridgeResult<()> {
        self.cutoff
            .set((cutoff, propagate_revoke))
            .map_err(|_| "stateUnavailable".into())
    }

    /// Unlocks a verification-gated Windows general proxy ONLY from
    /// `VerificationPending -> Active` while unrevoked (C-F07).
    #[cfg(windows)]
    fn unlock_verified_general_proxy(&self) -> BridgeResult<()> {
        let mut state = self.connections.lock().map_err(|_| "stateUnavailable")?;
        if self.revoked.load(Ordering::Acquire)
            || state.gate_state != RelayGateState::VerificationPending
        {
            return Err("windowsForwardVerificationClosed".into());
        }
        state.gate_state = RelayGateState::Active;
        self.enabled.store(true, Ordering::Release);
        Ok(())
    }

    /// Strictly enforces the authoritative `RelayGateState` machine (C-F07):
    /// - `set_enabled(true)` ONLY transitions `Paused -> Active` when unrevoked.
    ///   It NEVER reopens `VerificationPending`, `Migrating`, `CleanupIncomplete`,
    ///   or `Revoked`.
    /// - `set_enabled(false)` transitions `Active -> Paused` (keeping stricter
    ///   closed states intact) and aborts all tracked sockets.
    fn set_enabled(&self, enabled: bool) {
        if let Ok(mut state) = self.connections.lock() {
            if self.revoked.load(Ordering::Acquire) || state.gate_state == RelayGateState::Revoked {
                state.gate_state = RelayGateState::Revoked;
                self.enabled.store(false, Ordering::Release);
                abort_all_tracked(&state.entries);
                return;
            }
            if enabled {
                if state.gate_state == RelayGateState::Paused {
                    state.gate_state = RelayGateState::Active;
                    self.enabled.store(true, Ordering::Release);
                }
                return;
            }
            if state.gate_state == RelayGateState::Active {
                state.gate_state = RelayGateState::Paused;
            }
            self.enabled.store(false, Ordering::Release);
            abort_all_tracked(&state.entries);
        }
    }

    /// Transitions `CleanupIncomplete -> Paused` ONLY once every tracked
    /// connection has exited (`entries.is_empty()`) and the session is still
    /// unrevoked (C-F07). Does NOT auto-enable traffic; caller must still
    /// re-verify live proxy / authorization before resuming or migrating.
    fn recheck_cleanup_drained(&self) -> bool {
        let Ok(mut state) = self.connections.lock() else {
            return false;
        };
        if self.revoked.load(Ordering::Acquire) || state.gate_state == RelayGateState::Revoked {
            state.gate_state = RelayGateState::Revoked;
            self.enabled.store(false, Ordering::Release);
            return false;
        }
        if state.gate_state.is_cleanup_incomplete() && state.entries.is_empty() {
            state.gate_state = RelayGateState::Paused;
            self.enabled.store(false, Ordering::Release);
            return true;
        }
        false
    }

    /// Aborts an in-flight migration and pauses the relay, or keeps/enters
    /// `CleanupIncomplete` if any tracked connection is still alive (C-F07).
    fn abort_route_migration_and_pause(&self) {
        if let Ok(mut state) = self.connections.lock() {
            self.enabled.store(false, Ordering::Release);
            if self.revoked.load(Ordering::Acquire) || state.gate_state == RelayGateState::Revoked {
                state.gate_state = RelayGateState::Revoked;
                abort_all_tracked(&state.entries);
                return;
            }
            abort_all_tracked(&state.entries);
            match state.gate_state {
                RelayGateState::Migrating { staged_generation } => {
                    if state.entries.is_empty() {
                        state.gate_state = RelayGateState::Paused;
                    } else {
                        state.gate_state = RelayGateState::CleanupIncomplete { staged_generation };
                    }
                }
                RelayGateState::CleanupIncomplete { .. } => {}
                RelayGateState::Active => {
                    state.gate_state = RelayGateState::Paused;
                }
                RelayGateState::VerificationPending
                | RelayGateState::Paused
                | RelayGateState::Revoked => {}
            }
        }
    }

    fn begin_route_migration(&self, deadline: Instant) -> BridgeResult<RouteDrainReport> {
        if self.revoked.load(Ordering::Acquire) {
            return Err("relayUnavailable".into());
        }
        let (staged_generation, closed_count) = {
            let mut state = self.connections.lock().map_err(|_| "stateUnavailable")?;
            if self.revoked.load(Ordering::Acquire) || state.gate_state == RelayGateState::Revoked {
                return Err("relayUnavailable".into());
            }
            if !matches!(
                state.binding.mode,
                RelayMode::General(_) | RelayMode::AiHttp
            ) {
                return Err("invalidRequest".into());
            }
            match state.gate_state {
                RelayGateState::Active | RelayGateState::Paused => {}
                RelayGateState::CleanupIncomplete { .. } => {
                    if !state.entries.is_empty() {
                        abort_all_tracked(&state.entries);
                        return Err("relayCleanupPending".into());
                    }
                }
                RelayGateState::Migrating { .. } => return Err("migrationInProgress".into()),
                RelayGateState::VerificationPending => {
                    return Err("windowsForwardVerificationClosed".into());
                }
                RelayGateState::Revoked => return Err("relayUnavailable".into()),
            }
            self.enabled.store(false, Ordering::Release);
            state.binding.route_generation = state.binding.route_generation.wrapping_add(1);
            let staged_generation = state.binding.route_generation;
            state.gate_state = RelayGateState::Migrating { staged_generation };
            let mut closed_count = 0usize;
            for connection in state.entries.values() {
                if connection.route_generation < staged_generation {
                    closed_count += 1;
                    connection.request.abort();
                    let _ = connection.downstream.shutdown(Shutdown::Both);
                    if let Some(upstream) = &connection.upstream {
                        let _ = upstream.shutdown(Shutdown::Both);
                    }
                }
            }
            (staged_generation, closed_count)
        };
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            {
                let mut state = self.connections.lock().map_err(|_| "stateUnavailable")?;
                let pending_connections = state
                    .entries
                    .values()
                    .filter(|entry| entry.route_generation < staged_generation)
                    .count();
                if pending_connections == 0 {
                    return Ok(RouteDrainReport {
                        staged_generation,
                        closed_count,
                        pending_connections: 0,
                        timed_out: false,
                    });
                }
                if remaining.is_zero() {
                    if !self.revoked.load(Ordering::Acquire)
                        && state.gate_state != RelayGateState::Revoked
                    {
                        state.gate_state = RelayGateState::CleanupIncomplete { staged_generation };
                    }
                    self.enabled.store(false, Ordering::Release);
                    return Ok(RouteDrainReport {
                        staged_generation,
                        closed_count,
                        pending_connections,
                        timed_out: true,
                    });
                }
            }
            thread::sleep(remaining.min(Duration::from_millis(5)));
        }
    }

    fn commit_route_migration(
        &self,
        expected_staged_generation: u64,
        next_upstream: ProxyEndpoint,
        next_mode: RelayMode,
        proxy_identity: Option<String>,
        active_proxy_revision: u64,
    ) -> BridgeResult<RouteBinding> {
        let ip = next_upstream
            .host
            .parse::<IpAddr>()
            .map_err(|_| "relayUnavailable")?;
        if !ip.is_loopback()
            || next_upstream.protocol == ProxyProtocol::Unknown
            || !matches!(next_mode, RelayMode::General(_))
        {
            return Err("relayUnavailable".into());
        }
        let mut state = self.connections.lock().map_err(|_| "stateUnavailable")?;
        if self.revoked.load(Ordering::Acquire) || state.gate_state == RelayGateState::Revoked {
            return Err("relayUnavailable".into());
        }
        if !state.entries.is_empty() || state.gate_state.is_cleanup_incomplete() {
            return Err("relayCleanupPending".into());
        }
        if state.binding.route_generation != expected_staged_generation
            || state.gate_state
                != (RelayGateState::Migrating {
                    staged_generation: expected_staged_generation,
                })
        {
            return Err("activeChanged".into());
        }
        let next_binding = RouteBinding {
            route_generation: expected_staged_generation.wrapping_add(1),
            upstream: next_upstream,
            mode: next_mode,
            proxy_identity,
            active_proxy_revision,
            ai_binding: None,
        };
        state.binding = next_binding.clone();
        state.gate_state = RelayGateState::Active;
        self.enabled.store(true, Ordering::Release);
        Ok(next_binding)
    }

    /// Atomically publishes a verified CC Switch AI upstream on an active
    /// `RelayMode::AiHttp` session while keeping ingress port, SSH tunnel, and
    /// session authentication material stable (D04 + D05).
    /// NEVER allows cross-mode switching from `General` to `AiHttp`.
    fn commit_ai_route_migration(
        &self,
        expected_staged_generation: u64,
        next_upstream: ProxyEndpoint,
        metadata: AiRouteMetadata,
    ) -> BridgeResult<RouteBinding> {
        let ip = next_upstream
            .host
            .parse::<IpAddr>()
            .map_err(|_| "relayUnavailable")?;
        if !matches!(ip, IpAddr::V4(v4) if v4.is_loopback())
            || next_upstream.protocol != ProxyProtocol::Http
        {
            return Err("relayUnavailable".into());
        }
        let mut state = self.connections.lock().map_err(|_| "stateUnavailable")?;
        if self.revoked.load(Ordering::Acquire) || state.gate_state == RelayGateState::Revoked {
            return Err("relayUnavailable".into());
        }
        if state.binding.mode != RelayMode::AiHttp {
            return Err("invalidRequest".into());
        }
        if !state.entries.is_empty() || state.gate_state.is_cleanup_incomplete() {
            return Err("relayCleanupPending".into());
        }
        if state.binding.route_generation != expected_staged_generation
            || state.gate_state
                != (RelayGateState::Migrating {
                    staged_generation: expected_staged_generation,
                })
        {
            return Err("activeChanged".into());
        }
        let install_identity = metadata.install_identity.clone();
        let next_binding = RouteBinding {
            route_generation: expected_staged_generation.wrapping_add(1),
            upstream: next_upstream,
            mode: RelayMode::AiHttp,
            proxy_identity: install_identity,
            active_proxy_revision: 0,
            ai_binding: Some(metadata),
        };
        state.binding = next_binding.clone();
        state.gate_state = RelayGateState::Active;
        self.enabled.store(true, Ordering::Release);
        Ok(next_binding)
    }

    fn update_ai_tool_scope(&self, tool: RemoteToolId, enabled: bool) -> BridgeResult<AiToolScope> {
        let mut state = self.connections.lock().map_err(|_| "stateUnavailable")?;
        if self.revoked.load(Ordering::Acquire) || state.gate_state == RelayGateState::Revoked {
            return Err("relayUnavailable".into());
        }
        if state.binding.mode != RelayMode::AiHttp {
            return Err("invalidRequest".into());
        }
        let fallback_identity = state.binding.proxy_identity.clone();
        let meta = state
            .binding
            .ai_binding
            .get_or_insert_with(|| AiRouteMetadata {
                instance_id: None,
                install_identity: fallback_identity,
                cc_service_revision: 0,
                policy: AiRoutePolicy::default(),
            });
        meta.policy.tool_scope.set_enabled(tool, enabled);
        Ok(meta.policy.tool_scope)
    }

    fn current_binding(&self) -> BridgeResult<RouteBinding> {
        self.connections
            .lock()
            .map(|state| state.binding.clone())
            .map_err(|_| "stateUnavailable".into())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RelayClose {
    pub listener_stopped: bool,
    pub pending_connections: usize,
    pub failed: bool,
}

impl RelayClose {
    pub(super) fn complete(self) -> bool {
        self.listener_stopped && self.pending_connections == 0 && !self.failed
    }
}

/// Lock-free-to-Store migration handle allowing old-generation drain outside
/// `remote_bridge::Store` lock while preserving the single `Session` mutex
/// linearization point for generation transitions.
#[derive(Clone)]
pub(crate) struct RouteMigrationHandle {
    session: Arc<Session>,
}

impl RouteMigrationHandle {
    pub(crate) fn begin_route_migration(
        &self,
        deadline: Instant,
    ) -> BridgeResult<RouteDrainReport> {
        self.session.begin_route_migration(deadline)
    }

    pub(crate) fn abort_route_migration_and_pause(&self) {
        self.session.abort_route_migration_and_pause();
    }

    /// Immediately closes traffic ingress without waiting for candidate discovery
    /// (used when the previously bound CC Switch port is already dead/replaced, D04).
    pub(crate) fn pause_immediately(&self) {
        self.session.set_enabled(false);
    }

    pub(crate) fn gate_state(&self) -> RelayGateState {
        self.session.gate_state()
    }
}

/// Lock-free revocation handle for independent hard-deadline watchdogs.
#[derive(Clone)]
pub(crate) struct RelayRevoker {
    session: Arc<Session>,
    worker_thread: Option<thread::Thread>,
}

impl RelayRevoker {
    pub(crate) fn revoke(&self) {
        self.session.revoke();
        if let Some(worker) = &self.worker_thread {
            worker.unpark();
        }
    }

    pub(crate) fn is_revoked(&self) -> bool {
        self.session.revoked.load(Ordering::Acquire)
    }
}

type ReceiptReceiver = Mutex<std::sync::mpsc::Receiver<(Vec<u8>, bool)>>;

struct VerificationGate {
    unlocked: AtomicBool,
    max_bytes: usize,
    sender: Mutex<std::sync::mpsc::Sender<(Vec<u8>, bool)>>,
}

pub(crate) struct AuthenticatedRelay {
    port: u16,
    session_id: String,
    session: Arc<Session>,
    ai_route: Arc<Mutex<Option<AiRoute>>>,
    verification_gate: Option<Arc<VerificationGate>>,
    receipt_rx: Option<ReceiptReceiver>,
    worker: Option<JoinHandle<()>>,
    worker_failed: bool,
}

impl AuthenticatedRelay {
    pub(super) fn start(upstream: ProxyEndpoint, mode: RelayMode) -> BridgeResult<Self> {
        Self::start_inner(upstream, mode, None, None, None, None)
    }

    pub(super) fn start_ai_with_metadata(
        upstream: ProxyEndpoint,
        metadata: AiRouteMetadata,
    ) -> BridgeResult<Self> {
        Self::start_inner(
            upstream,
            RelayMode::AiHttp,
            None,
            Some(metadata),
            None,
            None,
        )
    }

    /// Starts a general-proxy relay with its upstream ingress strictly gated
    /// behind verification: before `unlock_verified_general_proxy()` is called,
    /// accepted sockets are routed ONLY to the bounded verification receipt
    /// collector and NEVER contact the local upstream proxy.
    #[cfg(windows)]
    pub(super) fn start_verification_gated(
        upstream: ProxyEndpoint,
        protocol: ProxyProtocol,
        max_receipt_bytes: usize,
    ) -> BridgeResult<Self> {
        let (tx, rx) = std::sync::mpsc::channel();
        let gate = Arc::new(VerificationGate {
            unlocked: AtomicBool::new(false),
            max_bytes: max_receipt_bytes.clamp(1, 512),
            sender: Mutex::new(tx),
        });
        Self::start_inner(
            upstream,
            RelayMode::General(protocol),
            None,
            None,
            Some(gate),
            Some(rx),
        )
    }

    /// Starts an AI HTTP relay with its upstream ingress strictly gated behind
    /// end-to-end forward verification (DF-E R01 / F31 / F32): accepted sockets
    /// route ONLY to the bounded verification receipt collector and NEVER reach
    /// CC Switch until `unlock_verified_general_proxy()` unlocks the gate.
    #[cfg(windows)]
    pub(super) fn start_ai_verification_gated(
        upstream: ProxyEndpoint,
        metadata: AiRouteMetadata,
        max_receipt_bytes: usize,
    ) -> BridgeResult<Self> {
        let (tx, rx) = std::sync::mpsc::channel();
        let gate = Arc::new(VerificationGate {
            unlocked: AtomicBool::new(false),
            max_bytes: max_receipt_bytes.clamp(1, 512),
            sender: Mutex::new(tx),
        });
        Self::start_inner(
            upstream,
            RelayMode::AiHttp,
            None,
            Some(metadata),
            Some(gate),
            Some(rx),
        )
    }

    pub(super) fn start_with_ai_route(
        upstream: ProxyEndpoint,
        mode: RelayMode,
        ai_route: Option<AiRoute>,
    ) -> BridgeResult<Self> {
        Self::start_inner(upstream, mode, ai_route, None, None, None)
    }

    fn start_inner(
        upstream: ProxyEndpoint,
        mode: RelayMode,
        ai_route: Option<AiRoute>,
        ai_metadata: Option<AiRouteMetadata>,
        verification_gate: Option<Arc<VerificationGate>>,
        receipt_rx: Option<std::sync::mpsc::Receiver<(Vec<u8>, bool)>>,
    ) -> BridgeResult<Self> {
        let upstream_ip = upstream
            .host
            .parse::<IpAddr>()
            .map_err(|_| "relayUnavailable")?;
        if !upstream_ip.is_loopback() || upstream.protocol == ProxyProtocol::Unknown {
            return Err("relayUnavailable".into());
        }
        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .map_err(|_| "relayUnavailable")?;
        let port = listener
            .local_addr()
            .map_err(|_| "relayUnavailable")?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|_| "relayUnavailable")?;
        let ai_binding = if mode == RelayMode::AiHttp {
            Some(ai_metadata.unwrap_or_else(|| AiRouteMetadata {
                instance_id: None,
                install_identity: None,
                cc_service_revision: 0,
                policy: AiRoutePolicy::default(),
            }))
        } else {
            None
        };
        let initial_binding = RouteBinding {
            route_generation: 1,
            upstream,
            mode,
            proxy_identity: ai_binding
                .as_ref()
                .and_then(|meta| meta.install_identity.clone()),
            active_proxy_revision: 0,
            ai_binding,
        };
        let initial_gate = if verification_gate.is_some() {
            RelayGateState::VerificationPending
        } else {
            RelayGateState::Active
        };
        let session = Arc::new(Session::new(initial_binding, initial_gate)?);
        let mut session_id = [0u8; 16];
        getrandom::fill(&mut session_id).map_err(|_| "stateUnavailable")?;
        let worker_session = Arc::clone(&session);
        let ai_route = Arc::new(Mutex::new(ai_route));
        let worker_route = Arc::clone(&ai_route);
        let worker_gate = verification_gate.clone();
        let worker = thread::Builder::new()
            .name("proxyenv-authenticated-relay".into())
            .spawn(move || {
                while !worker_session.revoked.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut downstream, _)) => {
                            // Windows inherits the listener's nonblocking mode.
                            // Protocol handlers and tunnel copies use blocking IO.
                            if downstream.set_nonblocking(false).is_err() {
                                let _ = downstream.shutdown(Shutdown::Both);
                                continue;
                            }
                            if let Some(gate) = worker_gate.as_ref() {
                                if !gate.unlocked.load(Ordering::Acquire) {
                                    let _ =
                                        downstream.set_read_timeout(Some(Duration::from_secs(3)));
                                    let max = gate.max_bytes;
                                    let mut data = Vec::with_capacity(max + 1);
                                    let mut buf = [0u8; 256];
                                    let mut eof = false;
                                    loop {
                                        match downstream.read(&mut buf) {
                                            Ok(0) => {
                                                eof = true;
                                                break;
                                            }
                                            Ok(n) => {
                                                let take =
                                                    n.min((max + 1).saturating_sub(data.len()));
                                                data.extend_from_slice(&buf[..take]);
                                                if data.len() > max {
                                                    break;
                                                }
                                            }
                                            Err(_) => break,
                                        }
                                    }
                                    let _ = downstream.shutdown(Shutdown::Both);
                                    if let Ok(sender) = gate.sender.lock() {
                                        let _ = sender.send((data, eof));
                                    }
                                    continue;
                                }
                            }
                            // Atomically register connection and capture its indivisible RouteBinding.
                            let (abort, registration) = AbortHandle::new_pair();
                            let Ok((owned, binding)) =
                                worker_session.track_for_current_route(&downstream, abort.clone())
                            else {
                                let _ = downstream.shutdown(Shutdown::Both);
                                continue;
                            };
                            let route = worker_route.lock().ok().and_then(|route| route.clone());
                            let _ = thread::Builder::new()
                                .name("proxyenv-authenticated-connection".into())
                                .spawn(move || {
                                    let _ = handle(
                                        downstream,
                                        binding,
                                        &owned,
                                        route,
                                        abort,
                                        registration,
                                    );
                                });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::park_timeout(Duration::from_millis(20));
                        }
                        Err(_) => break,
                    }
                }
            })
            .map_err(|_| "relayUnavailable")?;
        Ok(Self {
            port,
            session_id: hex::encode(session_id),
            session,
            ai_route,
            verification_gate,
            receipt_rx: receipt_rx.map(Mutex::new),
            worker: Some(worker),
            worker_failed: false,
        })
    }

    #[cfg(windows)]
    pub(super) fn recv_verification_receipt(
        &self,
        deadline: Instant,
        cancelled: Option<&AtomicBool>,
    ) -> BridgeResult<(Vec<u8>, bool)> {
        let rx = self
            .receipt_rx
            .as_ref()
            .ok_or("windowsForwardReceiptInvalid")?;
        let guard = rx.lock().map_err(|_| "windowsForwardReceiptInvalid")?;
        loop {
            if super::is_stopping() || cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err("operationCancelled".into());
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err("windowsForwardReceiptInvalid".into());
            };
            match guard.recv_timeout(remaining.min(Duration::from_millis(25))) {
                Ok(receipt) => return Ok(receipt),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("windowsForwardReceiptInvalid".into());
                }
            }
        }
    }

    #[cfg(windows)]
    #[allow(dead_code)]
    pub(super) fn attach_authorization_cutoff(
        &self,
        cutoff: Arc<AuthorizationCutoff>,
    ) -> BridgeResult<()> {
        self.session.attach_authorization_cutoff(cutoff, true)
    }

    /// Attaches a shared session `AuthorizationCutoff` in observer-only mode so
    /// parent revocation/expiry immediately cuts off this lane fail-closed,
    /// while closing this lane independently never revokes sibling lanes (D-F09).
    #[cfg(windows)]
    pub(super) fn attach_observed_authorization_cutoff(
        &self,
        cutoff: Arc<AuthorizationCutoff>,
    ) -> BridgeResult<()> {
        self.session.attach_authorization_cutoff(cutoff, false)
    }

    #[cfg(windows)]
    pub(super) fn unlock_verified_general_proxy(&self) -> BridgeResult<()> {
        self.session.unlock_verified_general_proxy()?;
        if let Some(gate) = self.verification_gate.as_ref() {
            gate.unlocked.store(true, Ordering::Release);
        }
        Ok(())
    }

    #[cfg(windows)]
    pub(super) fn revocation_handle(&self) -> RelayRevoker {
        RelayRevoker {
            session: Arc::clone(&self.session),
            worker_thread: self.worker.as_ref().map(|handle| handle.thread().clone()),
        }
    }

    pub(super) fn port(&self) -> u16 {
        self.port
    }

    pub(super) fn ai_route(&self, remote_port: u16) -> AiRoute {
        AiRoute {
            remote_port,
            session: Arc::clone(&self.session),
        }
    }

    pub(super) fn token(&self) -> Zeroizing<String> {
        self.session.token()
    }

    pub(super) fn session_id(&self) -> &str {
        &self.session_id
    }

    pub(super) fn set_enabled(&self, enabled: bool) {
        self.session.set_enabled(enabled);
    }

    pub(super) fn gate_state(&self) -> RelayGateState {
        self.session.gate_state()
    }

    pub(super) fn recheck_cleanup_drained(&self) -> bool {
        self.session.recheck_cleanup_drained()
    }

    /// Stage 1 of controlled dynamic upstream migration (DR02 + DR06):
    /// closes the old route generation entrance, aborts & shuts down all
    /// old-generation connections without closing the stable ingress listener,
    /// and waits up to `deadline` for them to untrack.
    pub(super) fn migration_handle(&self) -> RouteMigrationHandle {
        RouteMigrationHandle {
            session: Arc::clone(&self.session),
        }
    }

    #[cfg(test)]
    pub(super) fn begin_route_migration(
        &self,
        deadline: Instant,
    ) -> BridgeResult<RouteDrainReport> {
        self.session.begin_route_migration(deadline)
    }

    /// Stage 2 of controlled dynamic upstream migration (DR01 + DR02):
    /// atomically publishes the verified next upstream under the single
    /// linearization mutex, advancing `route_generation` and re-opening ingress
    /// ONLY if the relay is unrevoked, matches `expected_staged_generation`,
    /// and has zero remaining old-generation connections.
    pub(super) fn commit_route_migration(
        &self,
        expected_staged_generation: u64,
        next_upstream: ProxyEndpoint,
        proxy_identity: Option<String>,
        active_proxy_revision: u64,
    ) -> BridgeResult<RouteBinding> {
        let next_mode = RelayMode::General(next_upstream.protocol);
        self.session.commit_route_migration(
            expected_staged_generation,
            next_upstream,
            next_mode,
            proxy_identity,
            active_proxy_revision,
        )
    }

    #[cfg(test)]
    pub(super) fn abort_route_migration_and_pause(&self) {
        self.session.abort_route_migration_and_pause();
    }

    pub(super) fn commit_ai_route_migration(
        &self,
        expected_staged_generation: u64,
        next_upstream: ProxyEndpoint,
        metadata: AiRouteMetadata,
    ) -> BridgeResult<RouteBinding> {
        self.session
            .commit_ai_route_migration(expected_staged_generation, next_upstream, metadata)
    }

    pub(super) fn update_ai_tool_scope(
        &self,
        tool: RemoteToolId,
        enabled: bool,
    ) -> BridgeResult<AiToolScope> {
        self.session.update_ai_tool_scope(tool, enabled)
    }

    pub(super) fn current_binding(&self) -> BridgeResult<RouteBinding> {
        self.session.current_binding()
    }

    pub(super) fn route_generation(&self) -> u64 {
        self.session
            .current_binding()
            .map_or(0, |binding| binding.route_generation)
    }

    #[cfg(test)]
    pub(super) fn is_enabled(&self) -> bool {
        self.session.enabled.load(Ordering::Acquire)
    }

    pub(super) fn set_ai_route(&self, route: Option<AiRoute>) {
        if let Ok(mut current) = self.ai_route.lock() {
            *current = route;
        }
    }

    #[cfg(test)]
    pub(in crate::features::remote_bridge) fn hold_test_connection(&self) -> TestConnectionGuard {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind test pair");
        let _peer = TcpStream::connect(listener.local_addr().unwrap()).expect("connect test pair");
        let (downstream, _) = listener.accept().expect("accept test pair");
        let registration = self
            .session
            .track(&downstream, AbortHandle::new_pair().0)
            .expect("track test connection");
        TestConnectionGuard {
            _registration: registration,
            _peer,
        }
    }

    pub(super) fn is_running(&self) -> bool {
        !self.session.revoked.load(Ordering::Acquire)
            && self
                .worker
                .as_ref()
                .is_some_and(|worker| !worker.is_finished())
    }
    pub(super) fn revoke(&self) {
        self.session.revoke();
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }

    pub(super) fn retirement_failed(&self) -> bool {
        self.worker_failed || self.session.connections.is_poisoned()
    }

    pub(super) fn close_until(&mut self, deadline: Instant) -> RelayClose {
        self.revoke();
        loop {
            if self.worker.as_ref().is_some_and(JoinHandle::is_finished) {
                self.worker_failed |= self
                    .worker
                    .take()
                    .is_some_and(|worker| worker.join().is_err());
            }
            let connections = self.session.connections.lock();
            let report = RelayClose {
                listener_stopped: self.worker.is_none(),
                pending_connections: connections.as_ref().map_or(0, |state| state.entries.len()),
                failed: self.worker_failed || connections.is_err(),
            };
            drop(connections);
            let remaining = deadline.saturating_duration_since(Instant::now());
            if report.complete() || report.failed || remaining.is_zero() {
                return report;
            }
            thread::sleep(remaining.min(Duration::from_millis(2)));
        }
    }
}

#[cfg(test)]
pub(in crate::features::remote_bridge) struct TestConnectionGuard {
    _registration: Registration,
    _peer: TcpStream,
}

impl Drop for AuthenticatedRelay {
    fn drop(&mut self) {
        let now = Instant::now();
        let deadline = if self.session.revoked.load(Ordering::Acquire) {
            now
        } else {
            now + SHUTDOWN_BUDGET
        };
        let report = self.close_until(deadline);
        if !report.complete() {
            tracing::warn!(?report, "relay cleanup incomplete");
        }
    }
}

#[cfg(test)]
#[test]
fn permanent_relay_retirement_failure_stays_owned_and_reported() {
    use super::{project_report, require_drained_relays, ShutdownOutcome, Store};
    let mut relay = AuthenticatedRelay::start(
        ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: 7897,
            protocol: ProxyProtocol::Http,
        },
        RelayMode::AiHttp,
    )
    .unwrap();
    relay.revoke();
    relay.worker_failed = true;
    let mut state = Store {
        retiring_relays: vec![relay],
        ..Store::default()
    };
    for _ in 0..2 {
        assert_eq!(
            require_drained_relays(&mut state).unwrap_err(),
            "relayCleanupFailed"
        );
        assert_eq!(
            project_report(&state).relay_cleanup,
            Some(ShutdownOutcome::Failed)
        );
        assert_eq!(state.retiring_relays.len(), 1);
    }
}

fn handle(
    downstream: TcpStream,
    binding: RouteBinding,
    owned: &Registration,
    ai_route: Option<AiRoute>,
    abort: AbortHandle,
    registration: AbortRegistration,
) -> Result<(), &'static str> {
    downstream
        .set_read_timeout(Some(IO_TIMEOUT))
        .map_err(|_| "relayUnavailable")?;
    downstream
        .set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|_| "relayUnavailable")?;
    let upstream = binding.upstream;
    match binding.mode {
        RelayMode::AiHttp => {
            let policy = binding
                .ai_binding
                .map_or_else(AiRoutePolicy::default, |meta| meta.policy);
            super::codex_relay::handle_authenticated(
                downstream,
                upstream,
                policy,
                registration,
                |token| owned.session.accepts(token),
                || owned.ensure_generation_active(),
            )
        }
        #[cfg(test)]
        RelayMode::FixtureHttp => {
            super::codex_relay::handle_fixture(downstream, upstream, registration)
        }
        RelayMode::General(protocol) => {
            let mut first = [0u8; 1];
            let count = downstream.peek(&mut first).map_err(|_| "invalidRequest")?;
            if count == 1 && first[0] == 5 {
                if matches!(protocol, ProxyProtocol::Socks5 | ProxyProtocol::Mixed) {
                    handle_socks5(downstream, upstream, owned)
                } else {
                    Err("invalidRequest")
                }
            } else if matches!(protocol, ProxyProtocol::Http | ProxyProtocol::Mixed) {
                handle_http(downstream, upstream, owned, ai_route, abort, registration)
            } else {
                Err("invalidRequest")
            }
        }
    }
}

fn read_head(stream: &mut TcpStream) -> Result<Zeroizing<Vec<u8>>, &'static str> {
    let mut received = Zeroizing::new(Vec::new());
    loop {
        if received.len() >= MAX_HEADER_BYTES {
            return Err("invalidRequest");
        }
        let mut chunk = [0u8; 2048];
        let count = stream.read(&mut chunk).map_err(|_| "invalidRequest")?;
        if count == 0 {
            return Err("invalidRequest");
        }
        received.extend_from_slice(&chunk[..count]);
        if received.windows(4).any(|window| window == b"\r\n\r\n") {
            return Ok(received);
        }
    }
}

fn handle_http(
    mut downstream: TcpStream,
    upstream: ProxyEndpoint,
    owned: &Registration,
    ai_route: Option<AiRoute>,
    abort: AbortHandle,
    registration: AbortRegistration,
) -> Result<(), &'static str> {
    let received = read_head(&mut downstream)?;
    let header_end = received
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("invalidRequest")?
        + 4;
    let head = std::str::from_utf8(&received[..header_end]).map_err(|_| "invalidRequest")?;
    let mut output = Zeroizing::new(String::new());
    let mut lines = head[..head.len() - 4].split("\r\n");
    let request_line = lines.next().ok_or("invalidRequest")?;
    if request_line.contains(['\r', '\n']) {
        return Err("invalidRequest");
    }
    let ai_request_line = ai_route
        .as_ref()
        .and_then(|route| route.request_line(request_line));
    output.push_str(ai_request_line.as_deref().unwrap_or(request_line));
    output.push_str("\r\n");
    for line in lines {
        if line.starts_with([' ', '\t']) {
            return Err("invalidRequest");
        }
        let (name, _) = line.split_once(':').ok_or("invalidRequest")?;
        if name.trim().eq_ignore_ascii_case("proxy-authorization") {
            // General proxy access is intentionally credential-free. Never
            // forward stale or user-supplied proxy credentials upstream.
            continue;
        }
        // Never leak the AI session token to a general proxy/upstream site.
        if ai_request_line.is_none() && name.trim().eq_ignore_ascii_case(SESSION_HEADER) {
            continue;
        }
        output.push_str(line);
        output.push_str("\r\n");
    }
    if !owned.session.available() || abort.is_aborted() {
        return Err("relayUnauthorized");
    }
    output.push_str("\r\n");
    if ai_request_line.is_some() {
        let route = ai_route.as_ref().ok_or("relayUnavailable")?;
        // Atomically acquire the live AI RouteBinding, generation, and gate state
        // from the shared AI Session (zero static upstream copy, D05).
        let (ai_owned, ai_binding) = match route.session.track_for_current_route(&downstream, abort)
        {
            Ok(tracked) => tracked,
            Err(_) => {
                downstream
                    .write_all(
                        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .map_err(|_| "relayUnavailable")?;
                return Err("relayUnavailable");
            }
        };
        let policy = ai_binding
            .ai_binding
            .map_or_else(AiRoutePolicy::default, |meta| meta.policy);
        // Reuse the AI parser/authenticator, not a second connection to an
        // ephemeral listener whose port could be reused after revocation.
        let mut buffered = Zeroizing::new(output.as_bytes().to_vec());
        buffered.extend_from_slice(&received[header_end..]);
        return super::codex_relay::handle_authenticated_buffered(
            downstream,
            ai_binding.upstream,
            policy,
            |token| route.session.accepts(token) && owned.session.available(),
            || ai_owned.ensure_generation_active() && owned.session.available(),
            buffered,
            registration,
        );
    }
    let mut upstream_stream = connect_upstream(&upstream)?;
    owned.attach_upstream(&upstream_stream)?;
    upstream_stream
        .write_all(output.as_bytes())
        .and_then(|_| upstream_stream.write_all(&received[header_end..]))
        .map_err(|_| "relayUnavailable")?;
    tunnel(downstream, upstream_stream, &owned.session)
}

fn handle_socks5(
    mut downstream: TcpStream,
    upstream: ProxyEndpoint,
    owned: &Registration,
) -> Result<(), &'static str> {
    let methods = read_socks_frame(&mut downstream, 2, |head| usize::from(head[1]))?;
    if methods[0] != 5 || !methods[2..].contains(&0) {
        downstream
            .write_all(&[5, 0xff])
            .map_err(|_| "relayUnavailable")?;
        return Err("invalidRequest");
    }
    downstream
        .write_all(&[5, 0])
        .map_err(|_| "relayUnavailable")?;
    if !owned.session.available() {
        return Err("relayUnauthorized");
    }
    let request = read_socks_request(&mut downstream)?;
    // Only SOCKS5 TCP CONNECT (0x01) is supported; reject BIND/UDP ASSOCIATE explicitly.
    if request.get(1) != Some(&1) {
        let _ = downstream.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]);
        return Err("invalidRequest");
    }
    let mut upstream_stream = connect_upstream(&upstream)?;
    owned.attach_upstream(&upstream_stream)?;
    upstream_stream
        .write_all(&[5, 1, 0])
        .map_err(|_| "relayUnavailable")?;
    let mut method = [0u8; 2];
    upstream_stream
        .read_exact(&mut method)
        .map_err(|_| "relayUnavailable")?;
    if method != [5, 0] {
        return Err("relayUnavailable");
    }
    upstream_stream
        .write_all(&request)
        .map_err(|_| "relayUnavailable")?;
    let response = read_socks_request(&mut upstream_stream)?;
    downstream
        .write_all(&response)
        .map_err(|_| "relayUnavailable")?;
    if response.get(1) != Some(&0) {
        return Err("relayUnavailable");
    }
    tunnel(downstream, upstream_stream, &owned.session)
}

fn connect_upstream(upstream: &ProxyEndpoint) -> Result<TcpStream, &'static str> {
    let stream =
        TcpStream::connect((&*upstream.host, upstream.port)).map_err(|_| "relayUnavailable")?;
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .map_err(|_| "relayUnavailable")?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|_| "relayUnavailable")?;
    Ok(stream)
}

fn read_socks_frame<F>(
    stream: &mut TcpStream,
    head_len: usize,
    payload_len: F,
) -> Result<Vec<u8>, &'static str>
where
    F: Fn(&[u8]) -> usize,
{
    let mut frame = vec![0u8; head_len];
    stream
        .read_exact(&mut frame)
        .map_err(|_| "invalidRequest")?;
    let length = payload_len(&frame);
    if length == 0 || length > 255 {
        return Err("invalidRequest");
    }
    frame.resize(head_len + length, 0);
    stream
        .read_exact(&mut frame[head_len..])
        .map_err(|_| "invalidRequest")?;
    Ok(frame)
}

fn read_socks_request(stream: &mut TcpStream) -> Result<Vec<u8>, &'static str> {
    let mut head = [0u8; 4];
    stream.read_exact(&mut head).map_err(|_| "invalidRequest")?;
    if head[0] != 5 {
        return Err("invalidRequest");
    }
    let address_len = match head[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut length = [0u8; 1];
            stream
                .read_exact(&mut length)
                .map_err(|_| "invalidRequest")?;
            let mut request = head.to_vec();
            request.push(length[0]);
            let mut tail = vec![0u8; usize::from(length[0]) + 2];
            stream.read_exact(&mut tail).map_err(|_| "invalidRequest")?;
            request.extend_from_slice(&tail);
            return Ok(request);
        }
        _ => return Err("invalidRequest"),
    };
    let mut request = head.to_vec();
    let mut tail = vec![0u8; address_len + 2];
    stream.read_exact(&mut tail).map_err(|_| "invalidRequest")?;
    request.extend_from_slice(&tail);
    Ok(request)
}

fn copy_while_authorized(
    reader: &mut TcpStream,
    writer: &mut TcpStream,
    session: &Session,
) -> std::io::Result<u64> {
    let mut buf = [0u8; 8192];
    let mut total = 0u64;
    loop {
        if !session.available() {
            let _ = reader.shutdown(Shutdown::Both);
            let _ = writer.shutdown(Shutdown::Both);
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "authorizationCutoff",
            ));
        }
        match reader.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => {
                if !session.available() {
                    let _ = reader.shutdown(Shutdown::Both);
                    let _ = writer.shutdown(Shutdown::Both);
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "authorizationCutoff",
                    ));
                }
                writer.write_all(&buf[..n])?;
                total += n as u64;
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
}

fn tunnel(
    mut left: TcpStream,
    mut right: TcpStream,
    session: &Arc<Session>,
) -> Result<(), &'static str> {
    let poll_cutoff = session.has_cutoff();
    let timeout = poll_cutoff.then_some(Duration::from_millis(80));
    left.set_read_timeout(timeout)
        .map_err(|_| "relayUnavailable")?;
    right
        .set_read_timeout(timeout)
        .map_err(|_| "relayUnavailable")?;
    let mut left_reader = left.try_clone().map_err(|_| "relayUnavailable")?;
    let mut right_writer = right.try_clone().map_err(|_| "relayUnavailable")?;
    let upload_session = Arc::clone(session);
    let upload = thread::spawn(move || {
        let result = if poll_cutoff {
            copy_while_authorized(&mut left_reader, &mut right_writer, &upload_session)
        } else {
            std::io::copy(&mut left_reader, &mut right_writer)
        };
        // EOF closes only this direction; the peer can still send a response.
        let _ = right_writer.shutdown(Shutdown::Write);
        if result.is_err() {
            let _ = left_reader.shutdown(Shutdown::Both);
            let _ = right_writer.shutdown(Shutdown::Both);
        }
        result
    });
    let download = if poll_cutoff {
        copy_while_authorized(&mut right, &mut left, session)
    } else {
        std::io::copy(&mut right, &mut left)
    }
    .map_err(|_| "relayUnavailable");
    let _ = left.shutdown(Shutdown::Write);
    if download.is_err() {
        let _ = left.shutdown(Shutdown::Both);
        let _ = right.shutdown(Shutdown::Both);
    }
    let upload = upload.join().map_err(|_| "relayUnavailable")?;
    let _ = left.shutdown(Shutdown::Both);
    let _ = right.shutdown(Shutdown::Both);
    download?;
    upload.map(|_| ()).map_err(|_| "relayUnavailable")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn assert_connection_closed(result: std::io::Result<usize>) {
        match result {
            Ok(count) => assert_eq!(count, 0),
            Err(error) => assert!(
                !matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ),
                "Paused connection was not closed: {error}"
            ),
        }
    }

    #[test]
    fn pause_shuts_down_both_sides_of_an_established_connection() {
        let pair = || {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            (listener.accept().unwrap().0, peer)
        };
        let (downstream, mut client) = pair();
        let (upstream, mut server) = pair();
        let session = Arc::new(
            Session::new(
                RouteBinding {
                    route_generation: 1,
                    upstream: ProxyEndpoint {
                        host: "127.0.0.1".into(),
                        port: 7897,
                        protocol: ProxyProtocol::Http,
                    },
                    mode: RelayMode::General(ProxyProtocol::Http),
                    proxy_identity: None,
                    active_proxy_revision: 1,
                    ai_binding: None,
                },
                RelayGateState::Active,
            )
            .unwrap(),
        );
        let owned = session
            .track(&downstream, AbortHandle::new_pair().0)
            .unwrap();
        owned.attach_upstream(&upstream).unwrap();
        session.set_enabled(false);
        let mut byte = [0];
        assert_connection_closed(client.read(&mut byte));
        assert_connection_closed(server.read(&mut byte));
        assert_eq!(session.connections.lock().unwrap().entries.len(), 1);
        assert!(session
            .track(&downstream, AbortHandle::new_pair().0)
            .is_err());
        session.set_enabled(true);
        assert_eq!(owned.attach_upstream(&upstream), Err("relayUnauthorized"));
        drop(owned);
        assert!(session.connections.lock().unwrap().entries.is_empty());
    }

    #[test]
    fn newly_added_ai_route_is_used_by_the_existing_general_worker() {
        let (endpoint, receiver) = upstream();
        let ai = AuthenticatedRelay::start(endpoint, RelayMode::AiHttp).unwrap();
        let (proxy, unused) = routed_proxy(&ai, 15721);
        proxy.set_ai_route(None);
        let original_port = proxy.port();
        proxy.set_ai_route(Some(ai.ai_route(31472)));
        let request = format!("POST http://127.0.0.1:31472/v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 0\r\n\r\n", ai.token().as_str());
        assert!(exchange(proxy.port(), &request).starts_with("HTTP/1.1 200"));
        assert_eq!(proxy.port(), original_port);
        assert!(receiver.recv_timeout(Duration::from_secs(5)).is_ok());
        assert!(unused.accept().is_err());
    }

    #[test]
    fn pause_closes_pending_handshakes_and_resume_retains_port_and_session() {
        let (endpoint, receiver) = upstream();
        let relay = AuthenticatedRelay::start(endpoint, RelayMode::AiHttp).unwrap();
        let port = relay.port();
        let token = relay.token();
        let session_id = relay.session_id().to_owned();
        let mut pending = test_relay_client(&relay);
        pending
            .write_all(b"POST /v1/responses HTTP/1.1\r\n")
            .unwrap();
        for _ in 0..100 {
            if !relay.session.connections.lock().unwrap().entries.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!relay.session.connections.lock().unwrap().entries.is_empty());
        relay.set_enabled(false);
        let mut byte = [0];
        assert_connection_closed(pending.read(&mut byte));
        assert!(!relay.session.accepts(token.as_bytes()));
        assert!(relay.is_running());
        assert_eq!(relay.port(), port);
        relay.set_enabled(true);
        assert_eq!(relay.session_id(), session_id);
        assert_eq!(*relay.token(), *token);
        assert!(relay.session.accepts(token.as_bytes()));
        let response = exchange(port, &format!("POST /v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 0\r\n\r\n", token.as_str()));
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(receiver.recv_timeout(Duration::from_secs(5)).is_ok());
        relay.session.revoke();
        relay.set_enabled(true);
        assert!(
            !relay.session.accepts(token.as_bytes()),
            "Resume must never revive a revoked session"
        );
    }

    #[test]
    fn paused_ai_cannot_be_bypassed_through_general_proxy() {
        let (endpoint, receiver) = upstream();
        let ai = AuthenticatedRelay::start(endpoint, RelayMode::AiHttp).unwrap();
        let (proxy, unused) = routed_proxy(&ai, 15721);
        ai.set_enabled(false);
        let request = format!("POST http://127.0.0.1:15721/v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 0\r\n\r\n", ai.token().as_str());
        assert!(exchange(proxy.port(), &request).starts_with("HTTP/1.1 502"));
        assert!(
            unused.accept().is_err(),
            "Paused AI must not leak to the general upstream"
        );
        ai.set_enabled(true);
        proxy.set_enabled(false);
        // Pausing the general proxy leaves the direct authenticated AI lane usable.
        let direct = request.replace("http://127.0.0.1:15721", "");
        assert!(exchange(ai.port(), &direct).starts_with("HTTP/1.1 200"));
        assert!(receiver.recv_timeout(Duration::from_secs(5)).is_ok());
        assert!(!proxy.session.available());
    }

    #[test]
    fn paused_general_lane_rejects_new_clients_and_resumes_without_ai() {
        let (endpoint, receiver) = upstream();
        let proxy =
            AuthenticatedRelay::start(endpoint, RelayMode::General(ProxyProtocol::Http)).unwrap();
        proxy.set_enabled(false);
        let mut denied = test_relay_client(&proxy);
        let mut byte = [0];
        assert_connection_closed(denied.read(&mut byte));
        assert!(receiver.try_recv().is_err());
        proxy.set_enabled(true);
        assert!(exchange(
            proxy.port(),
            "GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n"
        )
        .starts_with("HTTP/1.1 200"));
        assert!(receiver.recv_timeout(Duration::from_secs(5)).is_ok());
    }

    fn accept_test_upstream(listener: TcpListener) -> TcpStream {
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    // The fake upstream must not reproduce the Relay's socket
                    // mode bug itself when this test runs on Windows.
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    return stream;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "Relay did not connect upstream"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("Fake upstream accept failed: {error}"),
            }
        }
    }

    fn test_relay_client(relay: &AuthenticatedRelay) -> TcpStream {
        let client = TcpStream::connect((Ipv4Addr::LOCALHOST, relay.port())).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client
    }

    // Opaque TLS-record-shaped bytes prove CONNECT payloads are forwarded as
    // bytes, not parsed or buffered as HTTP. Real HTTPS is checked separately.
    const CLIENT_RECORD: &[u8] = b"\x16\x03\x03\x00\x05hello";
    const SERVER_RECORD: &[u8] = b"\x17\x03\x03\x00\x05world";

    fn test_upstream_payload(mut stream: TcpStream) {
        for _ in 0..2 {
            let mut received = vec![0; CLIENT_RECORD.len()];
            stream.read_exact(&mut received).unwrap();
            assert_eq!(received, CLIENT_RECORD);
            thread::sleep(Duration::from_millis(100));
            stream.write_all(SERVER_RECORD).unwrap();
        }
        let mut tail = Vec::new();
        stream.read_to_end(&mut tail).unwrap();
        assert!(tail.is_empty());
        stream.shutdown(Shutdown::Write).unwrap();
    }

    fn test_client_payload(client: &mut TcpStream) {
        for _ in 0..2 {
            thread::sleep(Duration::from_millis(100));
            client.write_all(CLIENT_RECORD).unwrap();
            let mut received = vec![0; SERVER_RECORD.len()];
            client.read_exact(&mut received).unwrap();
            assert_eq!(received, SERVER_RECORD);
        }
        client.shutdown(Shutdown::Write).unwrap();
        let mut tail = Vec::new();
        client.read_to_end(&mut tail).unwrap();
        assert!(tail.is_empty());
    }

    fn assert_http_relay_idle_tunnel(delay_first_request: bool) {
        const REQUEST: &[u8] = b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n";
        const RESPONSE: &[u8] = b"HTTP/1.1 200 Connection established\r\n\r\n";
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let relay = AuthenticatedRelay::start(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
                protocol: ProxyProtocol::Mixed,
            },
            RelayMode::General(ProxyProtocol::Mixed),
        )
        .unwrap();
        let upstream = thread::spawn(move || {
            let mut stream = accept_test_upstream(listener);
            assert_eq!(read_head(&mut stream).unwrap().as_slice(), REQUEST);
            stream.write_all(RESPONSE).unwrap();
            test_upstream_payload(stream);
        });
        let mut client = test_relay_client(&relay);
        if delay_first_request {
            thread::sleep(Duration::from_millis(100));
            client.write_all(&REQUEST[..16]).unwrap();
            thread::sleep(Duration::from_millis(100));
            client.write_all(&REQUEST[16..]).unwrap();
        } else {
            client.write_all(REQUEST).unwrap();
        }
        let mut response = vec![0; RESPONSE.len()];
        client.read_exact(&mut response).unwrap();
        assert_eq!(response, RESPONSE);
        test_client_payload(&mut client);
        upstream.join().unwrap();
    }

    #[test]
    fn accepted_relay_waits_for_delayed_and_fragmented_http_connect() {
        assert_http_relay_idle_tunnel(true);
    }

    #[test]
    fn accepted_relay_http_connect_preserves_bidirectional_payload_after_idle() {
        assert_http_relay_idle_tunnel(false);
    }

    #[test]
    fn accepted_relay_socks_connect_preserves_bidirectional_payload_after_idle() {
        const CONNECT: &[u8] = b"\x05\x01\x00\x03\x0bexample.com\x01\xbb";
        const RESPONSE: &[u8] = b"\x05\x00\x00\x01\x7f\x00\x00\x01\x00\x00";
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let relay = AuthenticatedRelay::start(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
                protocol: ProxyProtocol::Mixed,
            },
            RelayMode::General(ProxyProtocol::Mixed),
        )
        .unwrap();
        let upstream = thread::spawn(move || {
            let mut stream = accept_test_upstream(listener);
            let mut greeting = [0; 3];
            stream.read_exact(&mut greeting).unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            stream.write_all(&[5, 0]).unwrap();
            assert_eq!(read_socks_request(&mut stream).unwrap(), CONNECT);
            stream.write_all(RESPONSE).unwrap();
            test_upstream_payload(stream);
        });
        let mut client = test_relay_client(&relay);
        thread::sleep(Duration::from_millis(100));
        client.write_all(&[5, 1]).unwrap();
        thread::sleep(Duration::from_millis(100));
        client.write_all(&[0]).unwrap();
        let mut greeting = [0; 2];
        client.read_exact(&mut greeting).unwrap();
        assert_eq!(greeting, [5, 0]);
        thread::sleep(Duration::from_millis(100));
        client.write_all(CONNECT).unwrap();
        let mut response = vec![0; RESPONSE.len()];
        client.read_exact(&mut response).unwrap();
        assert_eq!(response, RESPONSE);
        test_client_payload(&mut client);
        upstream.join().unwrap();
    }

    #[test]
    fn accepted_relay_ai_waits_for_fragmented_authenticated_headers() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let relay = AuthenticatedRelay::start(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
                protocol: ProxyProtocol::Http,
            },
            RelayMode::AiHttp,
        )
        .unwrap();
        let upstream = thread::spawn(move || {
            let mut stream = accept_test_upstream(listener);
            let head = read_head(&mut stream).unwrap();
            assert!(!String::from_utf8_lossy(&head)
                .to_ascii_lowercase()
                .contains(SESSION_HEADER));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
        });
        let request = format!(
            "POST /v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 0\r\n\r\n",
            relay.token().as_str()
        );
        let mut client = test_relay_client(&relay);
        thread::sleep(Duration::from_millis(100));
        client.write_all(&request.as_bytes()[..24]).unwrap();
        thread::sleep(Duration::from_millis(100));
        client.write_all(&request.as_bytes()[24..]).unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response.ends_with("ok"));
        upstream.join().unwrap();
    }

    fn tunnel_pair() -> (TcpStream, TcpStream, JoinHandle<Result<(), &'static str>>) {
        let left_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let right_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client = TcpStream::connect(left_listener.local_addr().unwrap()).unwrap();
        let (left, _) = left_listener.accept().unwrap();
        let right = TcpStream::connect(right_listener.local_addr().unwrap()).unwrap();
        let (server, _) = right_listener.accept().unwrap();
        for stream in [&client, &server] {
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
        }
        let session = Arc::new(
            Session::new(
                RouteBinding {
                    route_generation: 1,
                    upstream: ProxyEndpoint {
                        host: "127.0.0.1".into(),
                        port: 7897,
                        protocol: ProxyProtocol::Http,
                    },
                    mode: RelayMode::General(ProxyProtocol::Http),
                    proxy_identity: None,
                    active_proxy_revision: 1,
                    ai_binding: None,
                },
                RelayGateState::Active,
            )
            .unwrap(),
        );
        (
            client,
            server,
            thread::spawn(move || tunnel(left, right, &session)),
        )
    }

    #[test]
    fn proxy_tunnel_propagates_upload_eof_without_losing_the_response() {
        let (mut client, mut server, relay) = tunnel_pair();
        client.write_all(b"request").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut request = Vec::new();
        server.read_to_end(&mut request).unwrap();
        assert_eq!(request, b"request");
        server.write_all(b"response").unwrap();
        server.shutdown(Shutdown::Write).unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        assert_eq!(response, b"response");
        assert!(relay.join().unwrap().is_ok());
    }

    #[test]
    fn proxy_tunnel_preserves_upload_after_the_response_eof() {
        let (mut client, mut server, relay) = tunnel_pair();
        server.write_all(b"response").unwrap();
        server.shutdown(Shutdown::Write).unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        assert_eq!(response, b"response");
        client.write_all(b"remaining upload").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut request = Vec::new();
        server.read_to_end(&mut request).unwrap();
        assert_eq!(request, b"remaining upload");
        assert!(relay.join().unwrap().is_ok());
    }

    fn upstream() -> (ProxyEndpoint, mpsc::Receiver<Vec<u8>>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            let count = stream.read(&mut request).unwrap();
            sender.send(request[..count].to_vec()).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .unwrap();
        });
        (
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port,
                protocol: ProxyProtocol::Http,
            },
            receiver,
        )
    }

    fn exchange(port: u16, request: &str) -> String {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }

    fn routed_proxy(
        ai: &AuthenticatedRelay,
        remote_port: u16,
    ) -> (AuthenticatedRelay, TcpListener) {
        // Keeping this socket unaccepted lets tests prove the general upstream
        // is never used for AI requests (even after the AI route is revoked).
        let unused = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        unused.set_nonblocking(true).unwrap();
        let proxy = AuthenticatedRelay::start_with_ai_route(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: unused.local_addr().unwrap().port(),
                protocol: ProxyProtocol::Http,
            },
            RelayMode::General(ProxyProtocol::Http),
            Some(ai.ai_route(remote_port)),
        )
        .unwrap();
        (proxy, unused)
    }

    #[test]
    fn ai_route_matches_only_explicit_active_loopback_authority() {
        let (endpoint, _receiver) = upstream();
        let ai = AuthenticatedRelay::start(endpoint, RelayMode::AiHttp).unwrap();
        let route = ai.ai_route(15721);
        for host in ["127.0.0.1", "localhost", "[::1]"] {
            assert_eq!(
                route.request_line(&format!("POST http://{host}:15721/v1/responses HTTP/1.1")),
                Some("POST /v1/responses HTTP/1.1".into())
            );
        }
        for line in [
            "POST http://127.0.0.1:15722/v1/responses HTTP/1.1",
            "POST http://127.0.0.1:157210/v1/responses HTTP/1.1",
            "POST http://127.0.0.1:15721@evil.example/v1/responses HTTP/1.1",
            "POST http://user@127.0.0.1:15721/v1/responses HTTP/1.1",
            "POST http://127.0.0.1.evil.example:15721/v1/responses HTTP/1.1",
            "POST https://127.0.0.1:15721/v1/responses HTTP/1.1",
            "POST /v1/responses HTTP/1.1",
            "CONNECT 127.0.0.1:15721 HTTP/1.1",
            "POST http://127.0.0.1:15721/v1/responses HTTP/1.1 extra",
        ] {
            assert!(route.request_line(line).is_none(), "{line}");
        }
    }

    #[test]
    fn misrouted_ai_requires_ai_token_not_proxy_credentials() {
        let (endpoint, receiver) = upstream();
        let ai = AuthenticatedRelay::start(endpoint, RelayMode::AiHttp).unwrap();
        let (proxy, unused) = routed_proxy(&ai, 15721);
        for headers in [
            String::new(),
            "Proxy-Authorization: Basic ignored\r\n".into(),
            format!("X-ProxyEnv-Session: {}\r\n", proxy.token().as_str()),
        ] {
            let response = exchange(proxy.port(), &format!(
                "POST http://127.0.0.1:15721/v1/responses HTTP/1.1\r\n{headers}Content-Length: 0\r\n\r\n"));
            assert!(response.starts_with("HTTP/1.1 401"), "{response}");
        }
        let response = exchange(proxy.port(), &format!(
            "POST http://127.0.0.1:15721/v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 0\r\n\r\n", ai.token().as_str()));
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let request =
            String::from_utf8(receiver.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
        assert!(request.starts_with("POST /v1/responses HTTP/1.1"));
        assert!(!request.to_ascii_lowercase().contains(SESSION_HEADER));
        assert!(unused.accept().is_err());
    }

    #[test]
    fn revoked_ai_route_fails_closed_even_when_general_proxy_remains_available() {
        let (endpoint, _receiver) = upstream();
        let ai = AuthenticatedRelay::start(endpoint, RelayMode::AiHttp).unwrap();
        let (proxy, unused) = routed_proxy(&ai, 15721);
        let token = ai.token();
        drop(ai);
        let response = exchange(proxy.port(), &format!(
            "POST http://127.0.0.1:15721/v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 0\r\n\r\n", token.as_str()));
        assert!(response.starts_with("HTTP/1.1 502"), "{response}");
        assert!(unused.accept().is_err());
    }

    #[test]
    fn general_proxy_strips_ai_credentials_on_unrelated_requests() {
        let (endpoint, receiver) = upstream();
        let proxy =
            AuthenticatedRelay::start(endpoint, RelayMode::General(ProxyProtocol::Http)).unwrap();
        let response = exchange(
            proxy.port(),
            "GET http://example.com/ HTTP/1.1\r\nProxy-Authorization: Basic ignored\r\nX-ProxyEnv-Session: private-ai-token\r\n\r\n",
        );
        assert!(response.starts_with("HTTP/1.1 200"));
        let request =
            String::from_utf8(receiver.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
        assert!(!request.to_ascii_lowercase().contains(SESSION_HEADER));
        assert!(!request.contains("private-ai-token"));
        assert!(!request.to_ascii_lowercase().contains("proxy-authorization"));
    }

    #[test]
    fn codex_request_through_http_proxy_preserves_body_and_streams_before_completion() {
        use std::io::{BufRead, BufReader};
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let endpoint = ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            protocol: ProxyProtocol::Http,
        };
        let (continue_tx, continue_rx) = mpsc::channel();
        let body = r#"{"model":"unchanged","stream":true,"tools":[{"type":"function","name":"exec_command"}]}"#;
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                head.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            let mut actual = vec![0; body.len()];
            reader.read_exact(&mut actual).unwrap();
            assert_eq!(actual, body.as_bytes());
            assert!(!head.to_ascii_lowercase().contains(SESSION_HEADER));
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: first\n\n").unwrap();
            // The second event cannot be sent until the client has received the
            // first: this catches accidental buffering of the entire response.
            continue_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            stream.write_all(b"data: {\"type\":\"response.function_call_arguments.done\",\"arguments\":\"{}\"}\n\n").unwrap();
        });
        let ai = AuthenticatedRelay::start(endpoint, RelayMode::AiHttp).unwrap();
        let (proxy, unused) = routed_proxy(&ai, 15721);
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{}", proxy.port())).unwrap())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let response = client
            .post("http://127.0.0.1:15721/v1/responses")
            .header(SESSION_HEADER, ai.token().as_str())
            .body(body)
            .send()
            .unwrap();
        assert_eq!(response.status(), 200);
        let mut reader = BufReader::new(response);
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        assert_eq!(first, "data: first\n");
        continue_tx.send(()).unwrap();
        let mut tail = String::new();
        reader.read_to_string(&mut tail).unwrap();
        assert!(tail.contains("response.function_call_arguments.done"));
        worker.join().unwrap();
        assert!(unused.accept().is_err());
    }

    #[test]
    fn ai_relay_rejects_missing_token_and_strips_valid_token() {
        let (endpoint, receiver) = upstream();
        let relay = AuthenticatedRelay::start(endpoint, RelayMode::AiHttp).unwrap();
        let mut denied = TcpStream::connect((Ipv4Addr::LOCALHOST, relay.port())).unwrap();
        denied
            .write_all(b"POST /v1/responses HTTP/1.1\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        denied.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 401"));

        let mut allowed = TcpStream::connect((Ipv4Addr::LOCALHOST, relay.port())).unwrap();
        let request = format!(
            "POST /v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 0\r\n\r\n",
            relay.token().as_str()
        );
        allowed.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        allowed.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"));
        let upstream_request = String::from_utf8(receiver.recv().unwrap()).unwrap();
        assert!(!upstream_request
            .to_ascii_lowercase()
            .contains(SESSION_HEADER));
    }

    #[test]
    fn ai_relay_repeated_unauthorized_requests_receive_http_responses() {
        let unused_upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let relay = AuthenticatedRelay::start(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: unused_upstream.local_addr().unwrap().port(),
                protocol: ProxyProtocol::Http,
            },
            RelayMode::AiHttp,
        )
        .unwrap();
        for _ in 0..20 {
            let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, relay.port())).unwrap();
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 401"), "{response}");
        }
    }

    #[test]
    fn ai_relay_reports_upstream_failure_instead_of_closing_silently() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let relay = AuthenticatedRelay::start(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port,
                protocol: ProxyProtocol::Http,
            },
            RelayMode::AiHttp,
        )
        .unwrap();
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, relay.port())).unwrap();
        let request = format!(
            "POST /v1/messages HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 2\r\n\r\n{{}}",
            relay.token().as_str()
        );
        client.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 502"), "{response}");
    }

    #[test]
    fn general_http_relay_accepts_requests_without_credentials() {
        let (endpoint, receiver) = upstream();
        let relay =
            AuthenticatedRelay::start(endpoint, RelayMode::General(ProxyProtocol::Http)).unwrap();
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, relay.port())).unwrap();
        client
            .write_all(b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"));
        let upstream_request = String::from_utf8(receiver.recv().unwrap()).unwrap();
        assert!(upstream_request.starts_with("CONNECT example.com:443 HTTP/1.1"));
    }

    #[test]
    fn configured_proxy_url_needs_no_username_or_password() {
        let (endpoint, receiver) = upstream();
        let relay =
            AuthenticatedRelay::start(endpoint, RelayMode::General(ProxyProtocol::Http)).unwrap();
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{}", relay.port())).unwrap())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let response = client.get("http://example.test/").send().unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let request =
            String::from_utf8(receiver.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
        assert!(!request.to_ascii_lowercase().contains("proxy-authorization"));
    }

    #[test]
    fn general_socks_relay_negotiates_no_authentication() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let relay = AuthenticatedRelay::start(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port,
                protocol: ProxyProtocol::Socks5,
            },
            RelayMode::General(ProxyProtocol::Socks5),
        )
        .unwrap();
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, relay.port())).unwrap();
        client.write_all(&[5, 1, 0]).unwrap();
        let mut method = [0u8; 2];
        client.read_exact(&mut method).unwrap();
        assert_eq!(method, [5, 0]);
        drop(client);
        drop(listener);
    }

    #[test]
    fn ai_relay_forwards_http_response_after_authentication() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let upstream = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut received = Vec::new();
            let header_end = loop {
                let mut chunk = [0u8; 1024];
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                received.extend_from_slice(&chunk[..count]);
                if let Some(index) = received.windows(4).position(|part| part == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            while received.len() < header_end + 11 {
                let mut chunk = [0u8; 11];
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                received.extend_from_slice(&chunk[..count]);
            }
            let headers = String::from_utf8_lossy(&received[..header_end]).to_ascii_lowercase();
            assert!(headers.starts_with("post /v1/responses http/1.1"));
            assert!(!headers.contains(SESSION_HEADER));
            assert_eq!(&received[header_end..header_end + 11], b"{\"ok\":true}");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\ndata:\r\n")
                .unwrap();
            stream.write_all(b"4\r\nnext\r\n0\r\n\r\n").unwrap();
        });
        let relay = AuthenticatedRelay::start(
            ProxyEndpoint {
                host: "127.0.0.1".into(),
                port,
                protocol: ProxyProtocol::Http,
            },
            RelayMode::AiHttp,
        )
        .unwrap();
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, relay.port())).unwrap();
        let head = format!(
            "POST /v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n",
            relay.token().as_str()
        );
        client.write_all(head.as_bytes()).unwrap();
        client.write_all(b"{\"ok\":true}").unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(response.ends_with(b"\r\n\r\ndata:next"));
        upstream.join().unwrap();
    }

    #[test]
    fn session_tokens_rotate_and_drop_revokes_the_listener() {
        let (first_endpoint, _first_receiver) = upstream();
        let first =
            AuthenticatedRelay::start(first_endpoint, RelayMode::General(ProxyProtocol::Http))
                .unwrap();
        let first_token = first.token();
        let first_session_id = first.session_id().to_owned();
        let first_port = first.port();
        drop(first);
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, first_port)).is_err());

        let (second_endpoint, _second_receiver) = upstream();
        let second =
            AuthenticatedRelay::start(second_endpoint, RelayMode::General(ProxyProtocol::Http))
                .unwrap();
        assert_ne!(first_token.as_str(), second.token().as_str());
        assert_ne!(first_session_id, second.session_id());
    }
    #[test]
    fn relay_close_cancels_pending_headers_and_partial_response_streams() {
        use std::sync::mpsc;

        for streaming in [false, true] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let endpoint = ProxyEndpoint {
                host: Ipv4Addr::LOCALHOST.to_string(),
                port: listener.local_addr().unwrap().port(),
                protocol: ProxyProtocol::Http,
            };
            let (received, request) = mpsc::channel();
            let upstream = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(3);
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => {
                            panic!("synthetic upstream did not receive the request: {error}")
                        }
                    }
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                read_head(&mut socket).unwrap();
                if streaming {
                    socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nfirst")
                        .unwrap();
                }
                received.send(()).unwrap();
                assert_connection_closed(socket.read(&mut [0]));
            });
            let mut relay = AuthenticatedRelay::start(endpoint, RelayMode::AiHttp).unwrap();
            let mut client = test_relay_client(&relay);
            client.write_all(format!(
                "POST /v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 0\r\n\r\n",
                relay.token().as_str()
            ).as_bytes()).unwrap();
            request.recv_timeout(Duration::from_secs(3)).unwrap();
            if streaming {
                let mut bytes = Vec::new();
                while !bytes.ends_with(b"first") {
                    let mut byte = [0];
                    client.read_exact(&mut byte).unwrap();
                    bytes.push(byte[0]);
                    assert!(bytes.len() <= MAX_HEADER_BYTES);
                }
            }
            relay.revoke();
            assert!(!relay.session.accepts(relay.token().as_bytes()));
            let report = relay.close_until(Instant::now() + Duration::from_secs(2));
            assert!(report.complete(), "{report:?}");
            assert_eq!(report, relay.close_until(Instant::now()));
            upstream.join().unwrap();
        }
    }

    #[test]
    fn relay_close_identifies_connections_still_owned_when_budget_expires() {
        let mut relay = AuthenticatedRelay::start(
            ProxyEndpoint {
                host: Ipv4Addr::LOCALHOST.to_string(),
                port: 15721,
                protocol: ProxyProtocol::Http,
            },
            RelayMode::AiHttp,
        )
        .unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (downstream, _) = listener.accept().unwrap();
        let held = relay
            .session
            .track(&downstream, AbortHandle::new_pair().0)
            .unwrap();
        let first = relay.close_until(Instant::now());
        assert!(!first.complete());
        assert_eq!(first.pending_connections, 1);
        assert!(!relay.session.available());
        drop(held);
        assert!(relay
            .close_until(Instant::now() + Duration::from_secs(1))
            .complete());
    }

    fn spawn_tagged_http_upstream(tag: &'static str) -> (ProxyEndpoint, Arc<AtomicU64>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&hits);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                counter.fetch_add(1, Ordering::SeqCst);
                let mut stream = stream;
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let Ok(head) = read_head(&mut stream) else {
                    continue;
                };
                let head_str = String::from_utf8_lossy(&head);
                if head_str.starts_with("CONNECT ") {
                    let _ = stream.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n");
                    let mut buf = [0u8; 256];
                    if let Ok(n) = stream.read(&mut buf) {
                        if n > 0 {
                            let mut reply = format!("{tag}:").into_bytes();
                            reply.extend_from_slice(&buf[..n]);
                            let _ = stream.write_all(&reply);
                        }
                    }
                } else {
                    let body = format!("upstream={tag}");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });
        (
            ProxyEndpoint {
                host: Ipv4Addr::LOCALHOST.to_string(),
                port,
                protocol: ProxyProtocol::Http,
            },
            hits,
        )
    }

    fn spawn_tagged_socks5_upstream(
        tag: &'static str,
        protocol: ProxyProtocol,
    ) -> (ProxyEndpoint, Arc<AtomicU64>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&hits);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                counter.fetch_add(1, Ordering::SeqCst);
                let mut stream = stream;
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let mut peek = [0u8; 1];
                if stream.peek(&mut peek).unwrap_or(0) == 1 && peek[0] == 5 {
                    let Ok(_) = read_socks_frame(&mut stream, 2, |h| usize::from(h[1])) else {
                        continue;
                    };
                    if stream.write_all(&[5, 0]).is_err() {
                        continue;
                    }
                    let Ok(req) = read_socks_request(&mut stream) else {
                        continue;
                    };
                    if req.get(1) != Some(&1) {
                        let _ = stream.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]);
                        continue;
                    }
                    let _ = stream.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 80]);
                    let mut buf = [0u8; 256];
                    if let Ok(n) = stream.read(&mut buf) {
                        if n > 0 {
                            let mut reply = format!("{tag}:").into_bytes();
                            reply.extend_from_slice(&buf[..n]);
                            let _ = stream.write_all(&reply);
                        }
                    }
                } else if protocol == ProxyProtocol::Mixed && read_head(&mut stream).is_ok() {
                    let body = format!("mixed-http={tag}");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });
        (
            ProxyEndpoint {
                host: Ipv4Addr::LOCALHOST.to_string(),
                port,
                protocol,
            },
            hits,
        )
    }

    fn socks5_connect_echo(relay_port: u16, payload: &[u8]) -> Vec<u8> {
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, relay_port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        client.write_all(&[5, 1, 0]).unwrap();
        let mut method = [0u8; 2];
        client.read_exact(&mut method).unwrap();
        assert_eq!(method, [5, 0]);
        // CONNECT 127.0.0.1:443
        client
            .write_all(&[5, 1, 0, 1, 127, 0, 0, 1, 0x01, 0xbb])
            .unwrap();
        let mut reply = [0u8; 10];
        client.read_exact(&mut reply).unwrap();
        assert_eq!(reply[0], 5);
        assert_eq!(reply[1], 0);
        client.write_all(payload).unwrap();
        let _ = client.shutdown(Shutdown::Write);
        let mut out = Vec::new();
        client.read_to_end(&mut out).unwrap();
        out
    }

    #[test]
    fn dr_t01_t02_dynamic_relay_migrates_http_and_connect_on_stable_ingress_port() {
        let (upstream_a, hits_a) = spawn_tagged_http_upstream("A");
        let (upstream_b, hits_b) = spawn_tagged_http_upstream("B");
        let relay =
            AuthenticatedRelay::start(upstream_a.clone(), RelayMode::General(ProxyProtocol::Http))
                .unwrap();
        let stable_port = relay.port();
        assert_eq!(relay.route_generation(), 1);

        // Plain HTTP goes to A
        let resp_a = exchange(
            stable_port,
            "GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n",
        );
        assert!(resp_a.ends_with("upstream=A"), "{resp_a}");
        assert_eq!(hits_a.load(Ordering::SeqCst), 1);
        assert_eq!(hits_b.load(Ordering::SeqCst), 0);

        // CONNECT bidirectional tunnel goes to A
        let mut connect_a = TcpStream::connect((Ipv4Addr::LOCALHOST, stable_port)).unwrap();
        connect_a
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        connect_a
            .write_all(b"CONNECT example.test:443 HTTP/1.1\r\nHost: example.test:443\r\n\r\n")
            .unwrap();
        let head_a = read_head(&mut connect_a).unwrap();
        assert!(String::from_utf8_lossy(&head_a).starts_with("HTTP/1.1 200"));
        connect_a.write_all(b"ping-a").unwrap();
        let _ = connect_a.shutdown(Shutdown::Write);
        let mut echo_a = Vec::new();
        connect_a.read_to_end(&mut echo_a).unwrap();
        assert_eq!(echo_a, b"A:ping-a");

        // Controlled hot migration A -> B without closing the stable ingress listener
        let drain = relay
            .begin_route_migration(Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert!(drain.complete(), "{drain:?}");
        assert_eq!(relay.port(), stable_port);
        assert!(relay.is_running());

        let binding = relay
            .commit_route_migration(
                drain.staged_generation,
                upstream_b.clone(),
                Some("v2rayn".into()),
                2,
            )
            .unwrap();
        assert_eq!(relay.port(), stable_port);
        assert_eq!(binding.upstream, upstream_b);
        assert_eq!(binding.active_proxy_revision, 2);
        assert!(binding.route_generation > 1);

        let hits_a_before = hits_a.load(Ordering::SeqCst);
        // New plain HTTP request goes strictly to B
        let resp_b = exchange(
            stable_port,
            "GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n",
        );
        assert!(resp_b.ends_with("upstream=B"), "{resp_b}");
        assert_eq!(hits_a.load(Ordering::SeqCst), hits_a_before);
        assert_eq!(hits_b.load(Ordering::SeqCst), 1);

        // New CONNECT bidirectional tunnel goes strictly to B
        let mut connect_b = TcpStream::connect((Ipv4Addr::LOCALHOST, stable_port)).unwrap();
        connect_b
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        connect_b
            .write_all(b"CONNECT example.test:443 HTTP/1.1\r\nHost: example.test:443\r\n\r\n")
            .unwrap();
        let head_b = read_head(&mut connect_b).unwrap();
        assert!(String::from_utf8_lossy(&head_b).starts_with("HTTP/1.1 200"));
        connect_b.write_all(b"ping-b").unwrap();
        let _ = connect_b.shutdown(Shutdown::Write);
        let mut echo_b = Vec::new();
        connect_b.read_to_end(&mut echo_b).unwrap();
        assert_eq!(echo_b, b"B:ping-b");
        assert_eq!(hits_a.load(Ordering::SeqCst), hits_a_before);
    }

    #[test]
    fn dr_t03_t04_socks5_tcp_connect_and_mixed_migration_rejects_udp_associate() {
        let (socks_a, hits_a) = spawn_tagged_socks5_upstream("SA", ProxyProtocol::Socks5);
        let (mixed_b, hits_b) = spawn_tagged_socks5_upstream("MB", ProxyProtocol::Mixed);
        let relay =
            AuthenticatedRelay::start(socks_a.clone(), RelayMode::General(ProxyProtocol::Socks5))
                .unwrap();
        let stable_port = relay.port();

        assert_eq!(
            socks5_connect_echo(stable_port, b"hello-sa"),
            b"SA:hello-sa"
        );
        assert_eq!(hits_a.load(Ordering::SeqCst), 1);

        // UDP ASSOCIATE (0x03) must be rejected without forwarding upstream
        let mut udp_client = TcpStream::connect((Ipv4Addr::LOCALHOST, stable_port)).unwrap();
        udp_client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        udp_client.write_all(&[5, 1, 0]).unwrap();
        let mut m = [0u8; 2];
        udp_client.read_exact(&mut m).unwrap();
        assert_eq!(m, [5, 0]);
        udp_client
            .write_all(&[5, 3, 0, 1, 0, 0, 0, 0, 0, 0])
            .unwrap();
        let mut udp_reply = [0u8; 10];
        udp_client.read_exact(&mut udp_reply).unwrap();
        assert_eq!(
            udp_reply[1], 7,
            "UDP ASSOCIATE must be rejected with command-not-supported"
        );
        assert_eq!(hits_a.load(Ordering::SeqCst), 1);

        // Migrate Socks5 -> Mixed on the exact same stable port
        assert!(protocols_compatible_for_hot_migration(
            ProxyProtocol::Socks5,
            ProxyProtocol::Mixed
        ));
        let drain = relay
            .begin_route_migration(Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert!(drain.complete());
        relay
            .commit_route_migration(
                drain.staged_generation,
                mixed_b,
                Some("clash-verge".into()),
                3,
            )
            .unwrap();

        // Both SOCKS5 and HTTP now route through Mixed upstream B on the same port
        assert_eq!(
            socks5_connect_echo(stable_port, b"hello-mb"),
            b"MB:hello-mb"
        );
        let http_resp = exchange(
            stable_port,
            "GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n",
        );
        assert!(http_resp.ends_with("mixed-http=MB"), "{http_resp}");
        assert_eq!(hits_a.load(Ordering::SeqCst), 1);
        assert_eq!(hits_b.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn dr_t08_protocol_compatibility_matrix_blocks_unsafe_conversions() {
        assert!(protocols_compatible_for_hot_migration(
            ProxyProtocol::Http,
            ProxyProtocol::Http
        ));
        assert!(protocols_compatible_for_hot_migration(
            ProxyProtocol::Http,
            ProxyProtocol::Mixed
        ));
        assert!(!protocols_compatible_for_hot_migration(
            ProxyProtocol::Http,
            ProxyProtocol::Socks5
        ));
        assert!(!protocols_compatible_for_hot_migration(
            ProxyProtocol::Http,
            ProxyProtocol::Unknown
        ));

        assert!(protocols_compatible_for_hot_migration(
            ProxyProtocol::Socks5,
            ProxyProtocol::Socks5
        ));
        assert!(protocols_compatible_for_hot_migration(
            ProxyProtocol::Socks5,
            ProxyProtocol::Mixed
        ));
        assert!(!protocols_compatible_for_hot_migration(
            ProxyProtocol::Socks5,
            ProxyProtocol::Http
        ));
        assert!(!protocols_compatible_for_hot_migration(
            ProxyProtocol::Socks5,
            ProxyProtocol::Unknown
        ));

        assert!(protocols_compatible_for_hot_migration(
            ProxyProtocol::Mixed,
            ProxyProtocol::Mixed
        ));
        assert!(!protocols_compatible_for_hot_migration(
            ProxyProtocol::Mixed,
            ProxyProtocol::Http
        ));
        assert!(!protocols_compatible_for_hot_migration(
            ProxyProtocol::Mixed,
            ProxyProtocol::Socks5
        ));
        assert!(!protocols_compatible_for_hot_migration(
            ProxyProtocol::Mixed,
            ProxyProtocol::Unknown
        ));

        assert!(!protocols_compatible_for_hot_migration(
            ProxyProtocol::Unknown,
            ProxyProtocol::Mixed
        ));
    }

    #[test]
    fn dr_t11_t12_t17_old_generation_aborted_late_attach_rejected_and_revoked_cannot_commit() {
        // Blocking upstream so an in-flight connection stays open during migration
        let blocker = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let blocker_port = blocker.local_addr().unwrap().port();
        let (accepted_tx, accepted_rx) = mpsc::channel();
        let server_thread = thread::spawn(move || {
            if let Ok((mut stream, _)) = blocker.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let _ = read_head(&mut stream);
                let _ = accepted_tx.send(());
                let mut byte = [0u8; 1];
                assert_connection_closed(stream.read(&mut byte));
            }
        });
        let (upstream_b, _) = spawn_tagged_http_upstream("B");
        let relay = AuthenticatedRelay::start(
            ProxyEndpoint {
                host: Ipv4Addr::LOCALHOST.to_string(),
                port: blocker_port,
                protocol: ProxyProtocol::Http,
            },
            RelayMode::General(ProxyProtocol::Http),
        )
        .unwrap();

        // 1. Live in-flight connection is aborted and drained by begin_route_migration
        let mut inflight = test_relay_client(&relay);
        inflight
            .write_all(b"GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n")
            .unwrap();
        accepted_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let drain = relay
            .begin_route_migration(Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert!(drain.complete(), "{drain:?}");
        assert!(drain.closed_count >= 1);
        let mut byte = [0u8; 1];
        assert_connection_closed(inflight.read(&mut byte));
        server_thread.join().unwrap();

        // 2. Stale generation and non-loopback commits fail closed
        assert_eq!(
            relay
                .commit_route_migration(drain.staged_generation + 99, upstream_b.clone(), None, 2,)
                .unwrap_err(),
            "activeChanged"
        );
        assert_eq!(
            relay
                .commit_route_migration(
                    drain.staged_generation,
                    ProxyEndpoint {
                        host: "198.51.100.10".into(),
                        port: 8080,
                        protocol: ProxyProtocol::Http,
                    },
                    None,
                    2,
                )
                .unwrap_err(),
            "relayUnavailable"
        );

        // 3. Commit succeeds for exact staged generation, then late old-gen attach fails
        relay
            .commit_route_migration(drain.staged_generation, upstream_b.clone(), None, 2)
            .unwrap();
        let pair_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let _peer = TcpStream::connect(pair_listener.local_addr().unwrap()).unwrap();
        let (held_down, _) = pair_listener.accept().unwrap();
        let held = relay
            .session
            .track(&held_down, AbortHandle::new_pair().0)
            .unwrap();
        let timed_out = relay.begin_route_migration(Instant::now()).unwrap();
        assert!(timed_out.timed_out);
        assert_eq!(timed_out.pending_connections, 1);
        assert_eq!(
            relay
                .commit_route_migration(timed_out.staged_generation, upstream_b.clone(), None, 3)
                .unwrap_err(),
            "relayCleanupPending"
        );
        assert_eq!(held.attach_upstream(&held_down), Err("relayUnauthorized"));
        relay.abort_route_migration_and_pause();
        assert!(!relay.is_enabled());
        assert_eq!(
            relay.current_binding().unwrap().route_generation,
            timed_out.staged_generation
        );
        drop(held);

        // 4. Revoked relay can NEVER commit or reopen
        relay.revoke();
        assert_eq!(
            relay
                .commit_route_migration(timed_out.staged_generation, upstream_b, None, 4)
                .unwrap_err(),
            "relayUnavailable"
        );
        assert!(!relay.is_enabled());
    }

    #[test]
    fn dr_t19_ai_route_isolation_holds_across_general_proxy_dynamic_migration() {
        let (ai_upstream, ai_rx) = upstream();
        let ai = AuthenticatedRelay::start(ai_upstream, RelayMode::AiHttp).unwrap();
        let (gen_a, hits_a) = spawn_tagged_http_upstream("GA");
        let (gen_b, hits_b) = spawn_tagged_http_upstream("GB");
        let proxy = AuthenticatedRelay::start_with_ai_route(
            gen_a,
            RelayMode::General(ProxyProtocol::Http),
            Some(ai.ai_route(15721)),
        )
        .unwrap();
        let stable_port = proxy.port();

        // Migrate general proxy GA -> GB
        let drain = proxy
            .begin_route_migration(Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert!(drain.complete());
        proxy
            .commit_route_migration(drain.staged_generation, gen_b, Some("v2rayn".into()), 2)
            .unwrap();

        // General traffic now routes to GB
        let gen_resp = exchange(
            stable_port,
            "GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n",
        );
        assert!(gen_resp.ends_with("upstream=GB"), "{gen_resp}");
        assert_eq!(hits_a.load(Ordering::SeqCst), 0);
        assert_eq!(hits_b.load(Ordering::SeqCst), 1);

        // Valid AI route still works through the migrated general proxy without leaking to GB
        let ai_req = format!(
            "POST http://127.0.0.1:15721/v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 0\r\n\r\n",
            ai.token().as_str()
        );
        assert!(exchange(stable_port, &ai_req).starts_with("HTTP/1.1 200"));
        assert!(ai_rx.recv_timeout(Duration::from_secs(3)).is_ok());
        assert_eq!(hits_b.load(Ordering::SeqCst), 1);

        // Paused AI lane still returns 502 and NEVER leaks to migrated GB
        ai.set_enabled(false);
        assert!(exchange(stable_port, &ai_req).starts_with("HTTP/1.1 502"));
        assert_eq!(hits_b.load(Ordering::SeqCst), 1);

        // Invalid/stale AI token still returns 401 after AI resumes
        ai.set_enabled(true);
        let bad_ai_req = format!(
            "POST http://127.0.0.1:15721/v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 0\r\n\r\n",
            "0".repeat(64)
        );
        assert!(exchange(stable_port, &bad_ai_req).starts_with("HTTP/1.1 401"));
        assert_eq!(hits_b.load(Ordering::SeqCst), 1);
    }

    /// C-F07 (R24/R25/R26/R27/R28): Authoritative `RelayGateState` state machine
    /// blocks reopening `VerificationPending`, `CleanupIncomplete`, `Migrating`,
    /// and `Revoked` via `set_enabled(true)`, rejects late old-gen `attach_upstream`,
    /// recovers cleanly ONLY once tracked entries drain, and never revives `Revoked`.
    #[test]
    fn c_f07_relay_gate_state_machine_enforces_cleanup_verification_and_revocation() {
        let (upstream_a, hits_a) = spawn_tagged_http_upstream("CF07-A");
        let (upstream_b, hits_b) = spawn_tagged_http_upstream("CF07-B");

        // 1. VerificationPending relay: set_enabled(true) MUST NOT unlock or touch upstream!
        #[cfg(windows)]
        {
            let gated = AuthenticatedRelay::start_verification_gated(
                upstream_a.clone(),
                ProxyProtocol::Http,
                128,
            )
            .unwrap();
            assert_eq!(gated.gate_state(), RelayGateState::VerificationPending);
            assert!(!gated.is_enabled());
            gated.set_enabled(true);
            assert_eq!(
                gated.gate_state(),
                RelayGateState::VerificationPending,
                "set_enabled(true) must never bypass VerificationPending"
            );
            assert!(!gated.is_enabled());
            assert_eq!(
                gated
                    .begin_route_migration(Instant::now() + Duration::from_secs(1))
                    .unwrap_err(),
                "windowsForwardVerificationClosed"
            );
            assert_eq!(hits_a.load(Ordering::SeqCst), 0);
            gated.unlock_verified_general_proxy().unwrap();
            assert_eq!(gated.gate_state(), RelayGateState::Active);
            assert!(gated.is_enabled());
        }

        // 2. Active -> drain timeout -> CleanupIncomplete: set_enabled(true) NEVER reopens!
        let relay =
            AuthenticatedRelay::start(upstream_a.clone(), RelayMode::General(ProxyProtocol::Http))
                .unwrap();
        let port = relay.port();
        assert_eq!(relay.gate_state(), RelayGateState::Active);
        assert!(exchange(
            port,
            "GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n"
        )
        .ends_with("upstream=CF07-A"));
        assert_eq!(hits_a.load(Ordering::SeqCst), 1);
        for _ in 0..200 {
            if relay.session.connections.lock().unwrap().entries.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }

        let held = relay.hold_test_connection();
        let timed_out = relay.begin_route_migration(Instant::now()).unwrap();
        assert!(timed_out.timed_out);
        assert_eq!(timed_out.pending_connections, 1);
        assert!(relay.gate_state().is_cleanup_incomplete());
        assert!(!relay.is_enabled());

        // Repeated set_enabled(true) / recheck while held MUST stay CleanupIncomplete with ZERO upstream hits!
        for _ in 0..5 {
            relay.set_enabled(true);
            assert!(relay.gate_state().is_cleanup_incomplete());
            assert!(!relay.is_enabled());
            assert!(!relay.recheck_cleanup_drained());
        }
        assert_eq!(
            relay
                .begin_route_migration(Instant::now() + Duration::from_secs(1))
                .unwrap_err(),
            "relayCleanupPending"
        );
        // Attempt real TCP request during CleanupIncomplete -> immediately closed, ZERO upstream traffic!
        {
            let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let _ = client
                .write_all(b"GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n");
            let mut buf = [0u8; 16];
            assert_connection_closed(client.read(&mut buf));
        }
        assert_eq!(hits_a.load(Ordering::SeqCst), 1);
        assert_eq!(hits_b.load(Ordering::SeqCst), 0);

        // 3. Drop held connection -> recheck transitions CleanupIncomplete -> Paused (still NOT Active!)
        drop(held);
        assert!(relay.recheck_cleanup_drained());
        assert_eq!(relay.gate_state(), RelayGateState::Paused);
        assert!(!relay.is_enabled());

        // Now a fresh authorized migration succeeds and routes strictly to B!
        let drained = relay
            .begin_route_migration(Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert!(drained.complete());
        relay
            .commit_route_migration(drained.staged_generation, upstream_b.clone(), None, 5)
            .unwrap();
        assert_eq!(relay.gate_state(), RelayGateState::Active);
        assert!(exchange(
            port,
            "GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n"
        )
        .ends_with("upstream=CF07-B"));
        assert_eq!(hits_a.load(Ordering::SeqCst), 1);
        assert_eq!(hits_b.load(Ordering::SeqCst), 1);

        // 4. Revoked is permanently terminal!
        relay.revoke();
        assert!(relay.gate_state().is_revoked());
        relay.set_enabled(true);
        assert!(relay.gate_state().is_revoked());
        assert!(!relay.is_enabled());
        assert!(!relay.recheck_cleanup_drained());
        assert_eq!(
            relay
                .begin_route_migration(Instant::now() + Duration::from_secs(1))
                .unwrap_err(),
            "relayUnavailable"
        );
    }

    #[test]
    fn d_t13_t14_t15_t16_t17_t18_dynamic_ai_relay_auth_allowlist_sse_preattach_and_cleanup() {
        use std::sync::atomic::AtomicUsize;

        fn spawn_counting_http(
            tag: &'static str,
            sse_hold: Option<Arc<std::sync::Barrier>>,
        ) -> (ProxyEndpoint, Arc<AtomicUsize>) {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_bg = Arc::clone(&hits);
            thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let mut stream = stream;
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        continue;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    assert!(
                        !req.to_ascii_lowercase().contains(SESSION_HEADER),
                        "session token must NEVER leak to upstream"
                    );
                    hits_bg.fetch_add(1, Ordering::SeqCst);
                    if let Some(barrier) = sse_hold.as_ref() {
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: chunk-1\n\n",
                        );
                        let _ = stream.flush();
                        barrier.wait();
                        // Keep stream open so migration must abort this old SSE stream.
                        thread::sleep(Duration::from_millis(600));
                        let _ = stream.write_all(b"data: chunk-after-abort\n\n");
                    } else {
                        let body = format!("{{\"tag\":\"{tag}\"}}");
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                }
            });
            (
                ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port,
                    protocol: ProxyProtocol::Http,
                },
                hits,
            )
        }

        let sse_started = Arc::new(std::sync::Barrier::new(2));
        let (ep_a, hits_a) = spawn_counting_http("AI-A", Some(Arc::clone(&sse_started)));
        let (ep_b, hits_b) = spawn_counting_http("AI-B", None);
        let ai = AuthenticatedRelay::start(ep_a.clone(), RelayMode::AiHttp).unwrap();
        let (proxy, unused) = routed_proxy(&ai, 15721);
        let token = ai.token();

        // D-T14: Missing, wrong, stale, and duplicate X-ProxyEnv-Session headers -> ZERO upstream hits!
        for bad_req in [
            "POST /v1/responses HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}".to_owned(),
            format!(
                "POST /v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 2\r\n\r\n{{}}",
                "0".repeat(64)
            ),
            format!(
                "POST /v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 2\r\n\r\n{{}}",
                token.as_str(),
                token.as_str()
            ),
        ] {
            let resp = exchange(ai.port(), &bad_req);
            assert!(
                resp.starts_with("HTTP/1.1 401") || resp.starts_with("HTTP/1.1 400"),
                "unexpected response: {resp}"
            );
            assert!(!resp.contains(token.as_str()), "response must not echo token");
        }
        assert_eq!(hits_a.load(Ordering::SeqCst), 0);

        // D-T15: Management /status, /health, arbitrary URLs, and forbidden methods rejected with 403/400!
        for forbidden in [
            format!("GET /status HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\n\r\n", token.as_str()),
            format!("GET /health HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\n\r\n", token.as_str()),
            format!("POST /v1/../status HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 0\r\n\r\n", token.as_str()),
            format!("POST http://example.invalid/v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 0\r\n\r\n", token.as_str()),
        ] {
            let resp = exchange(ai.port(), &forbidden);
            assert!(
                resp.starts_with("HTTP/1.1 403") || resp.starts_with("HTTP/1.1 400"),
                "expected 403/400 for forbidden AI route, got: {resp}"
            );
        }
        assert_eq!(hits_a.load(Ordering::SeqCst), 0);

        // D-T16: Start a real streaming SSE request on generation 1, read chunk-1,
        // then migrate to AI-B -> old SSE stream is aborted (never replayed on B)!
        let mut sse_client = TcpStream::connect((Ipv4Addr::LOCALHOST, ai.port())).unwrap();
        sse_client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        sse_client
            .write_all(
                format!(
                    "POST /v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 2\r\n\r\n{{}}",
                    token.as_str()
                )
                .as_bytes(),
            )
            .unwrap();
        sse_started.wait();
        let mut received_sse = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline
            && !received_sse
                .windows(b"data: chunk-1".len())
                .any(|w| w == b"data: chunk-1")
        {
            let mut first_buf = [0u8; 256];
            let n = sse_client.read(&mut first_buf).unwrap();
            assert!(n > 0, "SSE closed before chunk-1 arrived");
            received_sse.extend_from_slice(&first_buf[..n]);
        }
        assert!(String::from_utf8_lossy(&received_sse).contains("data: chunk-1"));

        // D-T17: Register an old-generation connection that has NOT yet attached/dispatched.
        let pre_attach_pair = || {
            let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
            (l.accept().unwrap().0, c)
        };
        let (stale_down, _stale_peer) = pre_attach_pair();
        let (stale_abort, _) = AbortHandle::new_pair();
        let stale_reg = ai.session.track(&stale_down, stale_abort).unwrap();

        // D-T18: Drain with immediate deadline times out -> CleanupIncomplete blocks refresh/traffic!
        let timed_out = ai.begin_route_migration(Instant::now()).unwrap();
        assert!(timed_out.timed_out);
        assert!(ai.gate_state().is_cleanup_incomplete());
        ai.set_enabled(true);
        assert!(ai.gate_state().is_cleanup_incomplete());
        assert!(!ai.recheck_cleanup_drained());

        // Old SSE stream received abort/close (not chunk-after-abort), and stale_reg fails pre-dispatch!
        let mut tail = String::new();
        let _ = sse_client.read_to_string(&mut tail);
        assert!(!tail.contains("chunk-after-abort"));
        assert!(!stale_reg.ensure_generation_active());
        drop(stale_reg);
        drop(sse_client);

        // Wait briefly for worker thread to untrack SSE socket, then drain completes -> Paused.
        let mut drained_cleanup = false;
        for _ in 0..100 {
            if ai.recheck_cleanup_drained() {
                drained_cleanup = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(drained_cleanup);
        assert_eq!(ai.gate_state(), RelayGateState::Paused);

        // Now complete migration to AI-B (same ingress port, same token, zero replay to B).
        let drain = ai
            .begin_route_migration(Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert!(drain.complete());
        let committed = ai
            .commit_ai_route_migration(
                drain.staged_generation,
                ep_b.clone(),
                AiRouteMetadata {
                    instance_id: Some("ccrun:b".into()),
                    install_identity: Some("ccinst:a".into()),
                    cc_service_revision: 2,
                    policy: AiRoutePolicy::default(),
                },
            )
            .unwrap();
        assert!(committed.route_generation > 1);
        assert_eq!(
            hits_b.load(Ordering::SeqCst),
            0,
            "aborted SSE must NEVER auto-replay on B"
        );

        // D-T13: BOTH direct AI ingress AND General-worker AiRoute hit AI-B (zero static upstream copy)!
        let ok_direct = exchange(
            ai.port(),
            &format!(
                "POST /v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 2\r\n\r\n{{}}",
                token.as_str()
            ),
        );
        assert!(
            ok_direct.contains("AI-B"),
            "direct AI did not migrate: {ok_direct}"
        );
        let ok_via_general = exchange(
            proxy.port(),
            &format!(
                "POST http://127.0.0.1:15721/v1/messages HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 2\r\n\r\n{{}}",
                token.as_str()
            ),
        );
        assert!(
            ok_via_general.contains("AI-B"),
            "General-worker AiRoute still used stale upstream: {ok_via_general}"
        );
        assert_eq!(hits_b.load(Ordering::SeqCst), 2);
        assert!(unused.accept().is_err());

        // D-T25: Revoking Claude tool scope blocks /v1/messages while keeping Codex /v1/responses active!
        ai.update_ai_tool_scope(RemoteToolId::Claude, false)
            .unwrap();
        let claude_blocked = exchange(
            ai.port(),
            &format!(
                "POST /v1/messages HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 2\r\n\r\n{{}}",
                token.as_str()
            ),
        );
        assert!(claude_blocked.starts_with("HTTP/1.1 403"));
        let codex_still_ok = exchange(
            ai.port(),
            &format!(
                "POST /v1/responses HTTP/1.1\r\nX-ProxyEnv-Session: {}\r\nContent-Length: 2\r\n\r\n{{}}",
                token.as_str()
            ),
        );
        assert!(codex_still_ok.contains("AI-B"));
        assert_eq!(hits_b.load(Ordering::SeqCst), 3);
    }
}
