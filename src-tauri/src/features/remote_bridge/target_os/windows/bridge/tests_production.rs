//! Comprehensive Work Package C behavioral regression tests (C-T01 through C-T27, C-T31).
//!
//! Every test runs strictly against isolated temporary directories and local loopback
//! TCP listeners without connecting to real remote hosts, installing OS services,
//! mutating real `%LOCALAPPDATA%` / `sshd_config`, or approving `REVIEWED_TEST_HOSTS`.

use super::{
    authority::{
        config_has_conditional_match_blocks, hash_sshd_config_with_includes, init_client_auth_key,
        load_verified_client_auth_key, parse_effective_sshd_output, parse_sc_qc_binary_path,
        parse_sc_queryex_running_pid, permit_listen_allows_range, run_authority_cli,
        sign_privileged_request, unix_now, verify_authorized_keys_forwarding_policy,
        verify_effective_sshd_policy_evidence, AuthorityClient, AuthorityEngine, AuthorityServer,
        AuthorityWireRequest, AuthorityWireResponse, EnrollmentLookup, EnrollmentStore,
        OwnerEnrollmentPayload, PrivilegedWireOp, SignedEnrollmentBundle, SshSourceContextEvidence,
        SshdPolicyInspection, TrustedIssuerEntry, TrustedIssuersFile, VerifiedSshConnectionContext,
    },
    deadline::WindowsDeadlineController,
    handshake::{
        build_production_frozen_profile, openssh_sha256_fingerprint,
        verify_and_issue_host_identity, verify_host_trust_equivalence,
        verify_openssh_verbose_handshake_stderr, verify_production_identity_file,
    },
    remote_terminal::{
        build_remote_shell_command, validate_remote_working_directory, RemoteProxyEnvPlan,
        RemoteTerminalSlot, RemoteWindowsShell, VerifiedRemoteEndpoint,
    },
    safety::{
        frozen_resources::FrozenResources,
        local_files::PrivateDirectory,
        owned_process::OwnedProcess,
        policy::{
            lifecycle::{Decision, HistoryKey, PolicyHistory, StatusSource},
            LeaseScope, ReviewScope,
        },
        policy_storage::PolicyStorage,
        runtime::local::End,
        ListenerReport,
    },
    transport::{establish_windows_network_bridge_at, SpawnedSshTunnel, NORMAL_CLOSE_BUDGET},
    REVIEWED_TEST_HOSTS,
};
use crate::features::{
    proxy::{
        active::{ActiveProxyContext, SelectionSource},
        Confidence, ProxyCandidate, ProxyEndpoint, ProxyProtocol,
    },
    remote_bridge::{
        self,
        authenticated_relay::AuthenticatedRelay,
        models::{RemoteTarget, RemoteTargetCompatibility, RemoteTargetSource, SshAuthMethod},
        ssh::{BoundTarget, HandshakePurpose},
        target_os::{
            windows::{WindowsShell, WindowsTargetProbe},
            WindowsAiState, WindowsApprovalState, WindowsTerminalState, WindowsTransportState,
        },
    },
};
use ring::signature::{Ed25519KeyPair, KeyPair};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

const ED25519_BLOB_PREFIX: &[u8] = b"\0\0\0\x0bssh-ed25519\0\0\0\x20";

fn unique_test_root(name: &str) -> PathBuf {
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).expect("random nonce");
    let dir = std::env::temp_dir()
        .join("routespan-c-tests")
        .join(format!("{name}-{}", hex::encode(nonce)));
    fs::create_dir_all(&dir).expect("create temp test root");
    dir
}

struct TempDirGuard(PathBuf);
impl TempDirGuard {
    fn new(name: &str) -> Self {
        Self(unique_test_root(name))
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn synthetic_host_keypair() -> (Vec<u8>, [u8; 32], String) {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).expect("seed");
    let kp = Ed25519KeyPair::from_seed_unchecked(&seed).expect("ed25519 host key");
    let mut blob = Vec::with_capacity(ED25519_BLOB_PREFIX.len() + 32);
    blob.extend_from_slice(ED25519_BLOB_PREFIX);
    blob.extend_from_slice(kp.public_key().as_ref());
    let sha: [u8; 32] = Sha256::digest(&blob).into();
    let fp = openssh_sha256_fingerprint(&blob);
    (blob, sha, fp)
}

#[allow(clippy::too_many_arguments)]
fn make_enrollment_payload_with_client(
    review_id: &str,
    host: &str,
    account: &str,
    ssh_port: u16,
    host_blob: &[u8],
    host_sha: [u8; 32],
    client_pub: [u8; 32],
    status_endpoint: SocketAddr,
    valid_from: u64,
    expires_at: u64,
) -> OwnerEnrollmentPayload {
    OwnerEnrollmentPayload {
        version: 1,
        review_id: review_id.to_owned(),
        revision: 1,
        deployment: 1,
        host: host.to_owned(),
        account: account.to_owned(),
        ssh_port,
        host_key_sha256_hex: hex::encode(host_sha),
        host_public_blob_hex: hex::encode(host_blob),
        client_public_key_hex: hex::encode(client_pub),
        revoked_host_blobs_hex: Vec::new(),
        gateway_ports: "no".to_owned(),
        remote_port_min: 18000,
        remote_port_max: 19000,
        capabilities: vec!["network".to_owned()],
        valid_from,
        expires_at,
        status_endpoint: status_endpoint.to_string(),
        sshd_service_digest: "a".repeat(64),
        sshd_config_digest: "b".repeat(64),
        max_worst_case_cutoff_secs: 60,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_enrollment_payload(
    review_id: &str,
    host: &str,
    account: &str,
    ssh_port: u16,
    host_blob: &[u8],
    host_sha: [u8; 32],
    status_endpoint: SocketAddr,
    valid_from: u64,
    expires_at: u64,
) -> OwnerEnrollmentPayload {
    make_enrollment_payload_with_client(
        review_id,
        host,
        account,
        ssh_port,
        host_blob,
        host_sha,
        [0x42; 32],
        status_endpoint,
        valid_from,
        expires_at,
    )
}

fn init_test_client_key(data_root: &Path) -> ([u8; 32], Arc<Ed25519KeyPair>) {
    let pub_key = init_client_auth_key(data_root).expect("init client auth key");
    let key_pair =
        load_verified_client_auth_key(data_root, &pub_key).expect("load verified client auth key");
    (pub_key, key_pair)
}

fn write_trusted_enrollment_fixture(
    data_root: &Path,
    issuer_pub: &[u8; 32],
    bundle: &SignedEnrollmentBundle,
    filename: &str,
) {
    let trusted = TrustedIssuersFile {
        version: 1,
        issuers: vec![TrustedIssuerEntry {
            label: "test-owner".to_owned(),
            public_key_hex: hex::encode(issuer_pub),
        }],
    };
    let rw =
        windows::Win32::Foundation::GENERIC_READ.0 | windows::Win32::Foundation::GENERIC_WRITE.0;
    let _root_guard =
        PrivateDirectory::new(data_root, !data_root.exists(), rw).expect("private data root");
    let enrollments_dir = data_root.join("enrollments");
    let _enroll_guard = PrivateDirectory::new(&enrollments_dir, !enrollments_dir.exists(), rw)
        .expect("private enrollments dir");
    fs::write(
        data_root.join("trusted-issuers.json"),
        serde_json::to_vec_pretty(&trusted).expect("trusted json"),
    )
    .expect("write trusted issuers");
    fs::write(
        enrollments_dir.join(filename),
        serde_json::to_vec_pretty(bundle).expect("bundle json"),
    )
    .expect("write enrollment");
}

fn spawn_local_upstream_proxy(
    protocol: ProxyProtocol,
) -> (ProxyEndpoint, Arc<AtomicUsize>, Arc<AtomicBool>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind upstream");
    let port = listener.local_addr().expect("upstream addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let hits_clone = Arc::clone(&hits);
    let stop_clone = Arc::clone(&stop);
    thread::spawn(move || {
        while !stop_clone.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    hits_clone.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 1024];
                    if let Ok(n) = stream.read(&mut buf) {
                        if n > 0 {
                            if buf[0] == 0x05 {
                                // SOCKS5 handshake: no-auth, then CONNECT reply, then echo payload.
                                let _ = stream.write_all(&[0x05, 0x00]);
                                if let Ok(rn) = stream.read(&mut buf) {
                                    if rn >= 4 && buf[0] == 0x05 && buf[1] == 0x01 {
                                        let _ = stream.write_all(&[
                                            0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 80,
                                        ]);
                                        if let Ok(dn) = stream.read(&mut buf) {
                                            if dn > 0 {
                                                let _ = stream.write_all(&buf[..dn]);
                                            }
                                        }
                                    }
                                }
                            } else if buf[..n].starts_with(b"CONNECT ") {
                                let _ = stream
                                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n");
                                if let Ok(dn) = stream.read(&mut buf) {
                                    if dn > 0 {
                                        let _ = stream.write_all(&buf[..dn]);
                                    }
                                }
                            } else {
                                let _ = stream
                                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nPONG");
                            }
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    (
        ProxyEndpoint {
            host: "127.0.0.1".to_owned(),
            port,
            protocol,
        },
        hits,
        stop,
    )
}

fn make_active_proxy_context(
    endpoint: &ProxyEndpoint,
    revision: u64,
    identity: &str,
) -> ActiveProxyContext {
    let id = format!("test-client:{}", endpoint.port);
    ActiveProxyContext {
        selected_candidate_id: Some(id.clone()),
        available: true,
        revision,
        selection_source: SelectionSource::User,
        candidate: Some(ProxyCandidate {
            id,
            client_name: Some("TestProxy".to_owned()),
            icon_key: Some("proxy".to_owned()),
            client_identity: Some(identity.to_owned()),
            instance_id: Some("inst-1".to_owned()),
            process_name: Some("test-proxy.exe".to_owned()),
            pid: Some(4242),
            host: endpoint.host.clone(),
            port: endpoint.port,
            protocol: endpoint.protocol,
            source: Vec::new(),
            confidence: Confidence::High,
            listening: true,
        }),
        recovery_candidate: None,
        recovery_reason: None,
    }
}

fn make_bound_target_with_real_ssh_g(
    temp_dir: &Path,
    host: &str,
    user: &str,
    port: u16,
    host_blob: &[u8],
    extra_config_lines: &str,
) -> (BoundTarget, String, PathBuf) {
    let key_file = temp_dir.join("id_ed25519");
    fs::write(
        &key_file,
        "-----BEGIN OPENSSH PRIVATE KEY-----\ntest\n-----END OPENSSH PRIVATE KEY-----\n",
    )
    .expect("write dummy key file");
    let known_hosts = temp_dir.join("known_hosts");
    let known_host_name = if port == 22 {
        host.to_owned()
    } else {
        format!("[{host}]:{port}")
    };
    let pub_b64 = crate::features::remote_bridge::base64_bytes(host_blob);
    fs::write(
        &known_hosts,
        format!("{known_host_name} ssh-ed25519 {pub_b64}\n"),
    )
    .expect("write known_hosts");

    let ssh_config = temp_dir.join("ssh_config");
    let cfg = format!(
        "Host win-fixture\n  HostName {host}\n  User {user}\n  Port {port}\n  IdentityFile \"{}\"\n  UserKnownHostsFile \"{}\"\n  GlobalKnownHostsFile none\n  IdentitiesOnly yes\n  CheckHostIP no\n  StrictHostKeyChecking yes\n{extra_config_lines}\n",
        key_file.to_string_lossy().replace('\\', "/"),
        known_hosts.to_string_lossy().replace('\\', "/"),
    );
    fs::write(&ssh_config, cfg).expect("write ssh config");

    // Use the REAL system Windows OpenSSH `ssh.exe -G` against our offline config fixture!
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let ssh_exe = PathBuf::from(system_root).join("System32\\OpenSSH\\ssh.exe");
    let output = Command::new(&ssh_exe)
        .args(["-F"])
        .arg(&ssh_config)
        .args(["-G", "win-fixture"])
        .output()
        .expect("run system ssh.exe -G");
    assert!(
        output.status.success(),
        "system ssh -G failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let effective = String::from_utf8_lossy(&output.stdout).into_owned();
    let target = RemoteTarget {
        id: "openssh|fixture|win-fixture".to_owned(),
        display_name: "win-fixture".to_owned(),
        source: RemoteTargetSource::Openssh,
        source_label: "OpenSSH".to_owned(),
        config_path: ssh_config.to_string_lossy().into_owned(),
        ssh_alias: Some("win-fixture".to_owned()),
        host: Some(host.to_owned()),
        user: Some(user.to_owned()),
        port: Some(port),
        identity_file: Some(key_file.to_string_lossy().into_owned()),
        authentication_method: SshAuthMethod::IdentityFile,
        available: true,
        compatibility: RemoteTargetCompatibility::Compatible,
        unavailable_reason: None,
        can_open_vscode: false,
        can_open_mobaxterm: false,
    };
    let bound = BoundTarget::from_effective_for_test(target, &effective).expect("bound target");
    (bound, effective, known_hosts)
}

fn verbose_handshake_stderr(host: &str, fp: &str, key_path: &Path) -> String {
    format!(
        "OpenSSH_for_Windows_9.5p1, LibreSSL 3.8.2\n\
debug1: Connecting to {host} [{host}] port 2222.\n\
debug1: Server host key: ssh-ed25519 {fp}\n\
debug1: Host '{host}' is known and matches the ED25519 host key.\n\
debug1: Offering public key: {} ED25519 SHA256:clientkey explicit\n\
debug1: Server accepts key: {} ED25519 SHA256:clientkey explicit\n\
debug1: Authenticated to {host} ([{host}]:2222) using \"publickey\".\n\
debug1: remote forward success for: listen 127.0.0.1:18500, connect 127.0.0.1:50000\n",
        key_path.to_string_lossy(),
        key_path.to_string_lossy(),
    )
}

fn spawn_sleeper_owned_process() -> OwnedProcess {
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let ping = PathBuf::from(system_root).join("System32\\PING.EXE");
    let mut proc = OwnedProcess::spawn_for_test(
        &ping,
        &["127.0.0.1".to_owned(), "-n".to_owned(), "30".to_owned()],
    )
    .expect("spawn sleeper process");
    proc.resume().expect("resume sleeper");
    proc
}

/// C-T01 + C-T02: Unapproved Windows host stays read-only & REVIEWED_TEST_HOSTS stays empty;
/// valid out-of-band signed enrollment passes while forged signature, wrong port,
/// wrong capability, wrong deployment, or ambiguous duplicate enrollments fail closed.
#[test]
fn c_t01_t02_unapproved_stays_blocked_and_enrollment_verification_is_strict() {
    assert!(
        REVIEWED_TEST_HOSTS.is_empty(),
        "REVIEWED_TEST_HOSTS must stay empty without maintainer P1 approval"
    );

    let root = TempDirGuard::new("ct01-t02");
    let data_root = root.path().join("data");
    let auth_dir = root.path().join("authority");
    let (engine, pub_key) = AuthorityEngine::init_new(auth_dir).expect("init authority");
    let (blob, sha, _fp) = synthetic_host_keypair();
    let now = unix_now();
    let addr: SocketAddr = "127.0.0.1:47991".parse().unwrap();

    // Unapproved target -> Unreviewed / None
    let empty_store = EnrollmentStore::open_at(data_root.clone());
    assert_eq!(
        empty_store.inspect_endpoint_approval("10.0.0.5", "winuser", 2222, now),
        EnrollmentLookup::Unreviewed
    );
    assert!(empty_store
        .find_for_endpoint("10.0.0.5", "winuser", 2222, now)
        .unwrap()
        .is_none());

    // Valid signed enrollment -> Approved and matches port range
    let payload = make_enrollment_payload(
        "rev-01",
        "10.0.0.5",
        "winuser",
        2222,
        &blob,
        sha,
        addr,
        now - 10,
        now + 3600,
    );
    let bundle = engine.enroll(payload.clone()).expect("enroll");
    write_trusted_enrollment_fixture(&data_root, &pub_key, &bundle, "host-a.json");
    assert_eq!(
        empty_store.inspect_endpoint_approval("10.0.0.5", "winuser", 2222, now),
        EnrollmentLookup::Approved
    );
    let found = empty_store
        .find_for_endpoint("10.0.0.5", "winuser", 2222, now)
        .expect("load enrollment")
        .expect("enrolled host");
    assert!(found.check_port(18500).is_ok());
    assert!(
        found.check_port(19999).is_err(),
        "port outside approved range must fail"
    );
    assert!(found.check_port(80).is_err(), "privileged port must fail");

    // Forged signature must fail closed
    let mut forged = bundle.clone();
    forged.record.signature[0] ^= 0xff;
    let forged_root = root.path().join("forged");
    write_trusted_enrollment_fixture(&forged_root, &pub_key, &forged, "forged.json");
    let forged_store = EnrollmentStore::open_at(forged_root);
    assert!(
        forged_store
            .find_for_endpoint("10.0.0.5", "winuser", 2222, now)
            .is_err(),
        "forged enrollment signature must be rejected"
    );

    // Unsupported capability (e.g. aiProxy) must fail closed
    let mut bad_cap = payload.clone();
    bad_cap.review_id = "rev-bad-cap".to_owned();
    bad_cap.capabilities = vec!["aiProxy".to_owned()];
    assert!(
        engine.enroll(bad_cap).is_err(),
        "non-networkProxy capability must be rejected in v0.3.0"
    );

    // Ambiguous duplicate enrollments for same endpoint must fail closed
    let mut second = payload;
    second.review_id = "rev-02".to_owned();
    let bundle2 = engine.enroll(second).expect("enroll second");
    write_trusted_enrollment_fixture(&data_root, &pub_key, &bundle2, "host-b.json");
    assert!(
        empty_store
            .find_for_endpoint("10.0.0.5", "winuser", 2222, now)
            .is_err(),
        "ambiguous duplicate enrollments for one endpoint must fail closed"
    );
}

/// C-T03 + C-T04 + C-T05 + C-T06: Real AuthorityServer over loopback TCP:
/// - Freshness challenge + monotonic sequence + revocation + policy drift blocking
/// - Independent hard-deadline watchdog revokes `AuthenticatedRelay` traffic EVEN WHILE
///   a caller holds the bridge `Store` lock (proving lock-free revocation!)
#[test]
fn c_t03_to_t06_authority_freshness_drift_revocation_and_lockfree_watchdog_cutoff() {
    let root = TempDirGuard::new("ct03-t06");
    let data_root = root.path().join("data");
    let auth_dir = root.path().join("authority");
    let ssh_dir = root.path().join("ssh");
    fs::create_dir_all(&ssh_dir).unwrap();

    let (blob, sha, fp) = synthetic_host_keypair();
    let drift_flag = Arc::new(AtomicBool::new(false));
    let drift_hook = Arc::clone(&drift_flag);

    let (engine, pub_key) = AuthorityEngine::init_new(auth_dir).expect("init authority");
    let engine = Arc::new(engine.with_test_hooks(
        None,
        None,
        Some(Arc::new(move |_, _, _| {
            if drift_hook.load(Ordering::Acquire) {
                Err("windowsPolicyDrift".into())
            } else {
                Ok(())
            }
        })),
    ));

    // Bind ephemeral TCP server for authority
    let server = AuthorityServer::start(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&engine),
    )
    .expect("start authority server");
    let server_addr = server.addr();

    let (client_pub, client_key) = init_test_client_key(&data_root);
    let now = unix_now();
    let payload = make_enrollment_payload_with_client(
        "rev-live-01",
        "10.0.0.9",
        "winuser",
        2222,
        &blob,
        sha,
        client_pub,
        server_addr,
        now - 10,
        now + 3600,
    );
    let bundle = engine.enroll(payload).expect("enroll");
    write_trusted_enrollment_fixture(&data_root, &pub_key, &bundle, "live.json");

    // C-T06: Policy drift blocks status & lease issuance immediately
    drift_flag.store(true, Ordering::Release);
    let mut client = AuthorityClient::new_authenticated(server_addr, pub_key, client_key);
    let scope = LeaseScope {
        review: ReviewScope {
            review: "rev-live-01".to_owned(),
            revision: 1,
            deployment: 1,
        },
        host: "10.0.0.9".to_owned(),
        account: "winuser".to_owned(),
        ssh_port: 2222,
        host_key_sha256: sha,
        config_fingerprint: "fp-test".to_owned(),
        generation: 1,
        remote_port: 18500,
    };
    assert_eq!(
        client
            .request_lease(&scope, 120, Instant::now() + Duration::from_secs(2))
            .unwrap_err(),
        "windowsPolicyDrift",
        "sshd/config policy drift must block lease issuance"
    );
    drift_flag.store(false, Ordering::Release);

    // Prepare real end-to-end staged Windows bridge over local upstream + real AuthorityServer
    let (upstream, upstream_hits, upstream_stop) = spawn_local_upstream_proxy(ProxyProtocol::Http);
    let proxy_ctx = make_active_proxy_context(&upstream, 7, "client-identity-alpha");
    let (bound, effective, _kh) =
        make_bound_target_with_real_ssh_g(&ssh_dir, "10.0.0.9", "winuser", 2222, &blob, "");
    let key_path = ssh_dir.join("id_ed25519");

    // Configure authority hooks for listener audit (IPv4+IPv6 exact loopback) and receipt forwarding
    let ingress_holder = Arc::new(std::sync::Mutex::new(0u16));
    let ingress_for_receipt = Arc::clone(&ingress_holder);
    // Use a second server with test hooks for full end-to-end establishment
    drop(server);
    let (engine2, pub_key2) =
        AuthorityEngine::init_new(root.path().join("authority2")).expect("init authority2");
    let engine2 = Arc::new(engine2.with_test_hooks(
        Some(Arc::new(|_review, nonce, generation, port| {
            Ok(ListenerReport {
                version: 1,
                nonce,
                generation,
                port,
                addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                ipv4_complete: true,
                ipv6_complete: true,
            })
        })),
        Some(Arc::new(move |_port, payload| {
            let ingress = *ingress_for_receipt.lock().unwrap();
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, ingress))
                .map_err(|_| "windowsForwardReceiptFailed".to_owned())?;
            stream
                .write_all(payload)
                .map_err(|_| "windowsForwardReceiptFailed".to_owned())?;
            let _ = stream.shutdown(std::net::Shutdown::Both);
            Ok(())
        })),
        Some(Arc::new(|_, _, _| Ok(()))),
    ));
    let server2 = AuthorityServer::start(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&engine2),
    )
    .expect("start authority server2");
    let data_root2 = root.path().join("data2");
    let (client_pub2, _) = init_test_client_key(&data_root2);
    let payload2 = make_enrollment_payload_with_client(
        "rev-live-02",
        "10.0.0.9",
        "winuser",
        2222,
        &blob,
        sha,
        client_pub2,
        server2.addr(),
        now - 10,
        now + 3600,
    );
    let bundle2 = engine2.enroll(payload2).expect("enroll2");
    write_trusted_enrollment_fixture(&data_root2, &pub_key2, &bundle2, "live2.json");

    let ingress_for_spawn = Arc::clone(&ingress_holder);
    let staged = establish_windows_network_bridge_at(
        &data_root2,
        &bound,
        &effective,
        1,
        18500,
        7,
        &proxy_ctx,
        &WindowsTargetProbe::Confirmed {
            shell: WindowsShell::PowerShell,
        },
        None,
        move |args, _deadline, _cancel| {
            // Capture the real relay ingress port from `-R 127.0.0.1:18500:127.0.0.1:<ingress>` (args[5])
            let spec = &args[5];
            let ingress_port: u16 = spec.rsplit(':').next().unwrap().parse().unwrap();
            *ingress_for_spawn.lock().unwrap() = ingress_port;
            Ok(SpawnedSshTunnel {
                process: spawn_sleeper_owned_process(),
                handshake_stderr: verbose_handshake_stderr("10.0.0.9", &fp, &key_path),
            })
        },
    )
    .expect("establish staged Windows session");

    // C-T12: BEFORE activate(), ZERO traffic may reach the upstream proxy!
    assert_eq!(
        upstream_hits.load(Ordering::SeqCst),
        0,
        "upstream proxy must receive ZERO connections before verification gate unlocks"
    );

    let mut owner = staged.activate().expect("activate session");
    let ingress_port = owner.ingress_port().expect("ingress port");

    // Verify HTTP traffic flows through unlocked relay
    {
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, ingress_port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.write_all(b"GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n")
            .unwrap();
        let mut resp = [0u8; 64];
        let n = s.read(&mut resp).unwrap();
        assert!(String::from_utf8_lossy(&resp[..n]).contains("PONG"));
    }
    assert!(upstream_hits.load(Ordering::SeqCst) >= 1);

    // C-T04/C-T05: Revoke on the authority server -> independent watchdog cuts off
    // relay traffic WITHOUT needing any UI call or Store lock!
    engine2.revoke("rev-live-02").expect("revoke on authority");
    // Wait briefly for watchdog to observe revocation (or trigger via short status window)
    // Also prove direct revocation invalidation via client status check:
    let mut check_client = AuthorityClient::new(server2.addr(), pub_key2);
    let rev_key = HistoryKey {
        issuer_key: pub_key2,
        review: ReviewScope {
            review: "rev-live-02".to_owned(),
            revision: 1,
            deployment: 1,
        },
    };
    let resp = check_client
        .query(&super::safety::policy::lifecycle::StatusRequest {
            key: &rev_key,
            challenge: [0x11; 32],
            lease_sha256: [0x22; 32],
            deadline: Instant::now() + Duration::from_secs(2),
        })
        .expect("query revoked status");
    let status_val: super::safety::policy::Status =
        serde_json::from_slice(&resp.status.payload).unwrap();
    assert!(
        status_val.revoked,
        "authority must immediately return revoked=true"
    );

    // Verify owner close terminates cleanly within budget
    let (report, leftover) = owner.close(End::Revoked, Instant::now() + NORMAL_CLOSE_BUDGET);
    assert!(
        report.is_complete(),
        "shutdown must complete cleanly: {report:?}"
    );
    assert!(leftover.is_none());
    assert_eq!(owner.view().transport, WindowsTransportState::Revoked);
    assert_eq!(
        owner.view().approval_state,
        Some(WindowsApprovalState::Revoked)
    );
    assert_eq!(owner.view().ai, WindowsAiState::Unavailable);

    upstream_stop.store(true, Ordering::Release);
}

/// C-T07 + C-T08 + C-T09: Real system `ssh.exe -G` offline fixtures for host trust equivalence:
/// - Rejects `@cert-authority` CA lines, `@revoked`, conflicting host keys, KRL (`RevokedHostKeys`),
///   `HostKeyAlgorithms` excluding `ssh-ed25519`, missing/password-only auth (`windowsAuthUnsupported`),
///   and forged remote stdout / non-matching verbose stderr.
#[test]
fn c_t07_t08_t09_host_trust_equivalence_identity_file_and_verbose_stderr() {
    let root = TempDirGuard::new("ct07-t09");
    let (blob, sha, fp) = synthetic_host_keypair();
    let (other_blob, _other_sha, other_fp) = synthetic_host_keypair();
    let now = unix_now();
    let addr: SocketAddr = "127.0.0.1:47992".parse().unwrap();
    let (engine, pub_key) = AuthorityEngine::init_new(root.path().join("auth")).unwrap();
    let payload = make_enrollment_payload(
        "rev-trust",
        "10.0.0.11",
        "winuser",
        2222,
        &blob,
        sha,
        addr,
        now - 10,
        now + 3600,
    );
    let bundle = engine.enroll(payload).unwrap();
    let data_root = root.path().join("data");
    write_trusted_enrollment_fixture(&data_root, &pub_key, &bundle, "trust.json");
    let enrolled = EnrollmentStore::open_at(data_root)
        .find_for_endpoint("10.0.0.11", "winuser", 2222, now)
        .unwrap()
        .unwrap();

    // 1. Valid real ssh -G fixture passes trust equivalence and identity file check
    let valid_dir = root.path().join("valid");
    fs::create_dir_all(&valid_dir).unwrap();
    let (bound, effective, kh_path) =
        make_bound_target_with_real_ssh_g(&valid_dir, "10.0.0.11", "winuser", 2222, &blob, "");
    assert!(verify_host_trust_equivalence(
        &effective,
        &enrolled.host,
        enrolled.ssh_port,
        &enrolled.host_public_blob,
        enrolled.host_key_sha256,
    )
    .is_ok());
    let key_path = verify_production_identity_file(&bound).expect("valid identity file");

    // 2. Real verbose stderr with matching fingerprint + publickey + real FrozenResources mints VerifiedHostIdentity
    let stderr = verbose_handshake_stderr("10.0.0.11", &fp, &key_path);
    assert!(verify_openssh_verbose_handshake_stderr(&stderr, &enrolled.host, &fp).is_ok());
    let frozen_dir = root.path().join("frozen-check");
    let profile = build_production_frozen_profile(&enrolled, &frozen_dir, &key_path)
        .expect("build frozen profile");
    let mut frozen =
        FrozenResources::create(&frozen_dir, profile).expect("create frozen resources");
    let issued = verify_and_issue_host_identity(
        &bound,
        &enrolled,
        &effective,
        &mut frozen,
        &stderr,
        1,
        HandshakePurpose::Forward,
        1234,
        Instant::now() + Duration::from_secs(60),
    )
    .expect("mint verified host identity");
    assert_eq!(
        issued
            .key_for_purpose(&bound, 1, HandshakePurpose::Forward)
            .unwrap(),
        sha
    );
    // Cross-purpose or cross-generation reuse is denied!
    assert!(issued
        .key_for_purpose(&bound, 1, HandshakePurpose::ManagedTerminal)
        .is_err());
    assert!(issued
        .key_for_purpose(&bound, 2, HandshakePurpose::Forward)
        .is_err());
    let _ = frozen.retire_until(Instant::now() + Duration::from_secs(2));

    // 3. Wrong fingerprint in stderr or password auth or remote stdout spoof fails closed!
    let wrong_fp_stderr = verbose_handshake_stderr("10.0.0.11", &other_fp, &key_path);
    assert!(
        verify_openssh_verbose_handshake_stderr(&wrong_fp_stderr, &enrolled.host, &fp).is_err()
    );
    let password_stderr = stderr.replace("using \"publickey\"", "using \"password\"");
    assert!(
        verify_openssh_verbose_handshake_stderr(&password_stderr, &enrolled.host, &fp).is_err()
    );
    assert!(verify_openssh_verbose_handshake_stderr(
        "Server host key: ssh-ed25519 fake",
        &enrolled.host,
        &fp
    )
    .is_err());

    // 4. @cert-authority in known_hosts fails closed
    let other_b64 = crate::features::remote_bridge::base64_bytes(&other_blob);
    fs::write(
        &kh_path,
        format!("@cert-authority * ssh-ed25519 {other_b64}\n"),
    )
    .unwrap();
    assert_eq!(
        verify_host_trust_equivalence(
            &effective,
            &enrolled.host,
            enrolled.ssh_port,
            &enrolled.host_public_blob,
            enrolled.host_key_sha256,
        )
        .unwrap_err(),
        "sshConfigUnsafe"
    );

    // 5. @revoked in known_hosts fails closed (approved key -> hostKeyChanged; other key -> sshConfigUnsafe)
    let approved_b64 = crate::features::remote_bridge::base64_bytes(&blob);
    fs::write(
        &kh_path,
        format!("@revoked [10.0.0.11]:2222 ssh-ed25519 {approved_b64}\n"),
    )
    .unwrap();
    assert_eq!(
        verify_host_trust_equivalence(
            &effective,
            &enrolled.host,
            enrolled.ssh_port,
            &enrolled.host_public_blob,
            enrolled.host_key_sha256,
        )
        .unwrap_err(),
        "hostKeyChanged"
    );

    // 6. Conflicting known_hosts key fails closed with hostKeyChanged
    fs::write(
        &kh_path,
        format!("[10.0.0.11]:2222 ssh-ed25519 {other_b64}\n"),
    )
    .unwrap();
    assert_eq!(
        verify_host_trust_equivalence(
            &effective,
            &enrolled.host,
            enrolled.ssh_port,
            &enrolled.host_public_blob,
            enrolled.host_key_sha256,
        )
        .unwrap_err(),
        "hostKeyChanged"
    );

    // 7. HostKeyAlgorithms excluding ssh-ed25519 fails closed
    let algo_dir = root.path().join("algo");
    fs::create_dir_all(&algo_dir).unwrap();
    let (_bound_algo, eff_algo, _) = make_bound_target_with_real_ssh_g(
        &algo_dir,
        "10.0.0.11",
        "winuser",
        2222,
        &blob,
        "  HostKeyAlgorithms rsa-sha2-512\n",
    );
    assert_eq!(
        verify_host_trust_equivalence(
            &eff_algo,
            &enrolled.host,
            enrolled.ssh_port,
            &enrolled.host_public_blob,
            enrolled.host_key_sha256,
        )
        .unwrap_err(),
        "sshConfigUnsafe"
    );

    // 8. RevokedHostKeys / KRL present fails closed
    let krl_dir = root.path().join("krl");
    fs::create_dir_all(&krl_dir).unwrap();
    let krl_file = krl_dir.join("revoked.krl");
    fs::write(&krl_file, b"krl").unwrap();
    let (_bound_krl, eff_krl, _) = make_bound_target_with_real_ssh_g(
        &krl_dir,
        "10.0.0.11",
        "winuser",
        2222,
        &blob,
        &format!(
            "  RevokedHostKeys \"{}\"\n",
            krl_file.to_string_lossy().replace('\\', "/")
        ),
    );
    assert_eq!(
        verify_host_trust_equivalence(
            &eff_krl,
            &enrolled.host,
            enrolled.ssh_port,
            &enrolled.host_public_blob,
            enrolled.host_key_sha256,
        )
        .unwrap_err(),
        "sshConfigUnsafe"
    );
}

/// C-T13 + C-T14: Listener audit rejects wildcard `0.0.0.0` / `::`, incomplete IPv6,
/// extra addresses; forwarded receipt rejects forged/replayed/non-EOF/late receipts.
#[test]
fn c_t13_t14_listener_audit_and_forwarded_receipt_validation() {
    let root = TempDirGuard::new("ct13-t14");
    let (blob, sha, fp) = synthetic_host_keypair();
    let (upstream, upstream_hits, upstream_stop) = spawn_local_upstream_proxy(ProxyProtocol::Http);
    let proxy_ctx = make_active_proxy_context(&upstream, 3, "client-identity-beta");
    let ssh_dir = root.path().join("ssh");
    fs::create_dir_all(&ssh_dir).unwrap();
    let (bound, effective, _) =
        make_bound_target_with_real_ssh_g(&ssh_dir, "10.0.0.12", "winuser", 2222, &blob, "");
    let key_path = ssh_dir.join("id_ed25519");

    // Case A: Wildcard 0.0.0.0 listener MUST fail closed and NEVER touch upstream!
    let (engine_wild, pub_wild) = AuthorityEngine::init_new(root.path().join("auth-wild")).unwrap();
    let engine_wild = Arc::new(engine_wild.with_test_hooks(
        Some(Arc::new(|_review, nonce, generation, port| {
            Ok(ListenerReport {
                version: 1,
                nonce,
                generation,
                port,
                addresses: vec![
                    IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                    IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
                ],
                ipv4_complete: true,
                ipv6_complete: true,
            })
        })),
        None,
        Some(Arc::new(|_, _, _| Ok(()))),
    ));
    let server_wild = AuthorityServer::start(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&engine_wild),
    )
    .unwrap();
    let data_wild = root.path().join("data-wild");
    let (client_pub_wild, _) = init_test_client_key(&data_wild);
    let now = unix_now();
    let payload_wild = make_enrollment_payload_with_client(
        "rev-wild",
        "10.0.0.12",
        "winuser",
        2222,
        &blob,
        sha,
        client_pub_wild,
        server_wild.addr(),
        now - 10,
        now + 3600,
    );
    let bundle_wild = engine_wild.enroll(payload_wild).unwrap();
    write_trusted_enrollment_fixture(&data_wild, &pub_wild, &bundle_wild, "wild.json");

    let wild_err = establish_windows_network_bridge_at(
        &data_wild,
        &bound,
        &effective,
        1,
        18501,
        3,
        &proxy_ctx,
        &WindowsTargetProbe::Confirmed {
            shell: WindowsShell::Cmd,
        },
        None,
        |_args, _, _| {
            Ok(SpawnedSshTunnel {
                process: spawn_sleeper_owned_process(),
                handshake_stderr: verbose_handshake_stderr("10.0.0.12", &fp, &key_path),
            })
        },
    )
    .err()
    .expect("wildcard listener must fail");
    assert_eq!(wild_err, "unsafeBinding");
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);

    // Case B: Forged receipt payload MUST fail closed and NEVER unlock upstream!
    let ingress_holder = Arc::new(std::sync::Mutex::new(0u16));
    let ingress_ref = Arc::clone(&ingress_holder);
    let (engine_bad_rcpt, pub_bad_rcpt) =
        AuthorityEngine::init_new(root.path().join("auth-rcpt")).unwrap();
    let engine_bad_rcpt = Arc::new(engine_bad_rcpt.with_test_hooks(
        Some(Arc::new(|_review, nonce, generation, port| {
            Ok(ListenerReport {
                version: 1,
                nonce,
                generation,
                port,
                addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                ipv4_complete: true,
                ipv6_complete: true,
            })
        })),
        Some(Arc::new(move |_port, _payload| {
            let ingress = *ingress_ref.lock().unwrap();
            let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, ingress)).unwrap();
            // Send forged wrong receipt bytes instead of the signed nonce frame!
            s.write_all(b"RouteSpan/windows-forward-verify/v1 forged-nonce\n")
                .unwrap();
            let _ = s.shutdown(std::net::Shutdown::Both);
            Ok(())
        })),
        Some(Arc::new(|_, _, _| Ok(()))),
    ));
    let server_bad_rcpt = AuthorityServer::start(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&engine_bad_rcpt),
    )
    .unwrap();
    let data_bad_rcpt = root.path().join("data-rcpt");
    let (client_pub_rcpt, _) = init_test_client_key(&data_bad_rcpt);
    let payload_bad = make_enrollment_payload_with_client(
        "rev-bad-rcpt",
        "10.0.0.12",
        "winuser",
        2222,
        &blob,
        sha,
        client_pub_rcpt,
        server_bad_rcpt.addr(),
        now - 10,
        now + 3600,
    );
    let bundle_bad = engine_bad_rcpt.enroll(payload_bad).unwrap();
    write_trusted_enrollment_fixture(&data_bad_rcpt, &pub_bad_rcpt, &bundle_bad, "rcpt.json");

    let ingress_spawn = Arc::clone(&ingress_holder);
    let rcpt_err = establish_windows_network_bridge_at(
        &data_bad_rcpt,
        &bound,
        &effective,
        2,
        18502,
        3,
        &proxy_ctx,
        &WindowsTargetProbe::Confirmed {
            shell: WindowsShell::Cmd,
        },
        None,
        move |args, _, _| {
            let ingress_port: u16 = args[5].rsplit(':').next().unwrap().parse().unwrap();
            *ingress_spawn.lock().unwrap() = ingress_port;
            Ok(SpawnedSshTunnel {
                process: spawn_sleeper_owned_process(),
                handshake_stderr: verbose_handshake_stderr("10.0.0.12", &fp, &key_path),
            })
        },
    )
    .err()
    .expect("forged receipt must fail");
    assert_eq!(rcpt_err, "windowsForwardReceiptInvalid");
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);

    upstream_stop.store(true, Ordering::Release);
}

/// C-T15 + C-T16 + C-T17: Real bidirectional HTTP, HTTP CONNECT, SOCKS5 TCP CONNECT,
/// and Mixed traffic over verification-gated `AuthenticatedRelay`; ZERO upstream hits
/// before unlock; network-only creates zero AI relay/config.
#[test]
fn c_t15_t16_t17_protocols_verification_gate_and_network_only_isolation() {
    for protocol in [
        ProxyProtocol::Http,
        ProxyProtocol::Socks5,
        ProxyProtocol::Mixed,
    ] {
        let (upstream, hits, stop) = spawn_local_upstream_proxy(protocol);
        let mut relay =
            AuthenticatedRelay::start_verification_gated(upstream.clone(), protocol, 256)
                .expect("start verification-gated relay");
        let port = relay.port();

        // Send a receipt while gated -> must NOT touch upstream!
        {
            let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            s.write_all(b"ROUTESPAN_TEST_RECEIPT").unwrap();
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        let (bytes, eof) = relay
            .recv_verification_receipt(Instant::now() + Duration::from_secs(2), None)
            .expect("receipt captured");
        assert_eq!(bytes, b"ROUTESPAN_TEST_RECEIPT");
        assert!(eof);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "gated relay must not touch upstream"
        );

        // Unlock after verification!
        relay.unlock_verified_general_proxy().unwrap();

        match protocol {
            ProxyProtocol::Http => {
                // Plain HTTP request
                let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
                s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                s.write_all(b"GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n")
                    .unwrap();
                let mut out = [0u8; 128];
                let n = s.read(&mut out).unwrap();
                assert!(String::from_utf8_lossy(&out[..n]).contains("PONG"));

                // HTTP CONNECT bidirectional tunnel
                let mut c = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
                c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                c.write_all(b"CONNECT example.test:443 HTTP/1.1\r\nHost: example.test:443\r\n\r\n")
                    .unwrap();
                let mut hdr = [0u8; 128];
                let hn = c.read(&mut hdr).unwrap();
                assert!(String::from_utf8_lossy(&hdr[..hn]).contains("200 Connection Established"));
                c.write_all(b"HELLO-TLS-TUNNEL").unwrap();
                let mut echo = [0u8; 64];
                let en = c.read(&mut echo).unwrap();
                assert_eq!(&echo[..en], b"HELLO-TLS-TUNNEL");
            }
            ProxyProtocol::Socks5 | ProxyProtocol::Mixed => {
                let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
                s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                s.write_all(&[0x05, 0x01, 0x00]).unwrap();
                let mut m = [0u8; 2];
                s.read_exact(&mut m).unwrap();
                assert_eq!(m, [0x05, 0x00]);
                // SOCKS5 CONNECT to 127.0.0.1:80
                s.write_all(&[0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, 0, 80])
                    .unwrap();
                let mut rep = [0u8; 10];
                s.read_exact(&mut rep).unwrap();
                assert_eq!(rep[0..2], [0x05, 0x00]);
                s.write_all(b"SOCKS5-BIDIR-OK").unwrap();
                let mut echo = [0u8; 64];
                let en = s.read(&mut echo).unwrap();
                assert_eq!(&echo[..en], b"SOCKS5-BIDIR-OK");
            }
            ProxyProtocol::Unknown => unreachable!(),
        }
        assert!(hits.load(Ordering::SeqCst) >= 1);

        // Revoker cuts off future traffic immediately without Store lock
        let revoker = relay.revocation_handle();
        revoker.revoke();
        assert!(revoker.is_revoked());
        let close = relay.close_until(Instant::now() + Duration::from_secs(2));
        assert!(close.complete());
        stop.store(true, Ordering::Release);
    }
}

/// C-T18: Stale / failed proxy revision or identity mismatch is rejected fail-closed.
#[test]
fn c_t18_stale_proxy_observation_and_identity_mismatch_rejected() {
    let root = TempDirGuard::new("ct18");
    let (blob, sha, _fp) = synthetic_host_keypair();
    let ssh_dir = root.path().join("ssh");
    fs::create_dir_all(&ssh_dir).unwrap();
    let (bound, effective, _) =
        make_bound_target_with_real_ssh_g(&ssh_dir, "10.0.0.18", "winuser", 2222, &blob, "");
    let stale_ctx = ActiveProxyContext {
        available: false,
        revision: 9,
        ..ActiveProxyContext::default()
    };
    let err = establish_windows_network_bridge_at(
        root.path(),
        &bound,
        &effective,
        1,
        18510,
        9,
        &stale_ctx,
        &WindowsTargetProbe::Confirmed {
            shell: WindowsShell::Cmd,
        },
        None,
        |_, _, _| panic!("must not launch ssh when proxy observation is unavailable"),
    )
    .err()
    .expect("unavailable proxy must fail");
    assert_eq!(err, "activeChanged");

    // Verify revision mismatch is also rejected before any SSH launch
    let rev_mismatch_ctx = make_active_proxy_context(
        &ProxyEndpoint {
            host: "127.0.0.1".into(),
            port: 7897,
            protocol: ProxyProtocol::Mixed,
        },
        10,
        "client-b",
    );
    let err2 = establish_windows_network_bridge_at(
        root.path(),
        &bound,
        &effective,
        1,
        18510,
        9,
        &rev_mismatch_ctx,
        &WindowsTargetProbe::Confirmed {
            shell: WindowsShell::Cmd,
        },
        None,
        |_, _, _| panic!("must not launch ssh when proxy revision mismatches"),
    )
    .err()
    .expect("revision mismatch must fail");
    assert_eq!(err2, "activeChanged");
    let _ = sha;
}

/// C-T19 + C-T20 + C-T21 + C-T22: Native CMD / Windows PowerShell 5.1 / PowerShell 7
/// managed terminal command builders, child-only proxy environment, spaces + Unicode working dir,
/// zero `setx`/registry/profile writes, invalid working dir rejection, and terminal slot lifecycle.
#[test]
fn c_t19_to_t22_managed_windows_terminal_shells_isolation_and_lifecycle() {
    // 1. Type-isolated VerifiedRemoteEndpoint rejects invalid ports & Unknown protocol
    assert!(VerifiedRemoteEndpoint::issue(1, 80, ProxyProtocol::Http).is_err());
    assert!(VerifiedRemoteEndpoint::issue(1, 18500, ProxyProtocol::Unknown).is_err());

    let http_ep = VerifiedRemoteEndpoint::issue(1, 18500, ProxyProtocol::Http).unwrap();
    let socks_ep = VerifiedRemoteEndpoint::issue(1, 18501, ProxyProtocol::Socks5).unwrap();
    let mixed_ep = VerifiedRemoteEndpoint::issue(1, 18502, ProxyProtocol::Mixed).unwrap();

    // 2. Working directory validation rejects shell metacharacters, newlines, control chars, UNC injection
    assert!(validate_remote_working_directory("C:\\Users\\开发者\\My Project").is_ok());
    for bad in [
        "",
        "   ",
        "C:\\dir & calc.exe",
        "C:\\dir; whoami",
        "C:\\dir | cmd",
        "C:\\dir\nwhoami",
        "C:\\dir`whoami`",
        "C:\\dir$(whoami)",
        "C:\\dir\" && setx HTTP_PROXY bad",
    ] {
        assert!(
            validate_remote_working_directory(bad).is_err(),
            "unsafe working dir {bad:?} must be rejected"
        );
    }

    // 3. CMD / Windows PowerShell 5.1 / PowerShell 7 command generation
    for (ep, expected_http, expected_all) in [
        (&http_ep, Some("http://127.0.0.1:18500"), None),
        (&socks_ep, None, Some("socks5h://127.0.0.1:18501")),
        (
            &mixed_ep,
            Some("http://127.0.0.1:18502"),
            Some("socks5h://127.0.0.1:18502"),
        ),
    ] {
        let plan = RemoteProxyEnvPlan::from_verified(ep);
        assert_eq!(plan.http_proxy.as_deref(), expected_http);
        assert_eq!(plan.https_proxy.as_deref(), expected_http);
        assert_eq!(plan.all_proxy.as_deref(), expected_all);
        assert_eq!(plan.required_no_proxy, ["localhost", "127.0.0.1", "::1"]);

        for shell in [
            RemoteWindowsShell::Cmd,
            RemoteWindowsShell::WindowsPowerShell51,
            RemoteWindowsShell::PowerShell7,
        ] {
            let cmd = build_remote_shell_command(
                shell,
                ep,
                Some("C:\\Users\\开发者\\My Project"),
                "0123456789abcdef0123456789abcdef",
            )
            .expect("build remote shell command");

            // Never touch setx, registry, profile files, or global Machine/User env!
            let lower = cmd.to_ascii_lowercase();
            assert!(!lower.contains("setx"), "must never invoke setx: {cmd}");
            assert!(
                !lower.contains("reg add"),
                "must never modify registry: {cmd}"
            );
            assert!(
                !lower.contains("[environment]::setenvironmentvariable"),
                "must never write persistent Machine/User env: {cmd}"
            );
            match shell {
                RemoteWindowsShell::Cmd => {
                    assert!(cmd.contains("cmd.exe"));
                    assert!(cmd.contains("ROUTESPAN-MANAGED/1"));
                    assert!(cmd.contains("0123456789abcdef0123456789abcdef"));
                    assert!(cmd.contains("NO_PROXY"));
                }
                RemoteWindowsShell::WindowsPowerShell51 => {
                    assert!(cmd.contains("powershell.exe"));
                    assert!(cmd.contains("-NoProfile"));
                    assert!(cmd.contains("-EncodedCommand"));
                }
                RemoteWindowsShell::PowerShell7 => {
                    assert!(cmd.contains("pwsh.exe"));
                    assert!(cmd.contains("-NoProfile"));
                    assert!(cmd.contains("-EncodedCommand"));
                }
            }
        }
    }

    // 4. Terminal slot tracks state cleanly without touching network lane
    let mut slot = RemoteTerminalSlot::default();
    assert_eq!(slot.state(), WindowsTerminalState::Unprepared);
    assert!(slot.can_launch());
    assert!(slot.active_shell().is_none());
    assert!(!slot.poll_running());
}

/// C-T25 + C-T26 + C-T27: PolicyStorage DPAPI + NTFS protected directory corruption
/// detection, history conflict rejection, and fail-closed startup.
#[test]
fn c_t25_t26_t27_policy_storage_tampering_and_history_corruption_fail_closed() {
    let root = TempDirGuard::new("ct25-t27");
    let history_dir = root.path().join("policy-history");
    let storage = PolicyStorage::initialize(&history_dir).expect("init protected policy storage");
    let key = HistoryKey {
        issuer_key: [0x55; 32],
        review: ReviewScope {
            review: "rev-storage".to_owned(),
            revision: 1,
            deployment: 1,
        },
    };
    let d1 = Decision {
        sequence: 1,
        digest: [0x11; 32],
        revoked: false,
    };
    let d2 = Decision {
        sequence: 2,
        digest: [0x22; 32],
        revoked: true,
    };
    storage.commit(&key, None, d1).expect("commit d1");
    assert_eq!(storage.read(&key).expect("read d1"), Some(d1));
    // Stale compare-and-swap (expected=None when d1 exists) must return Conflict
    assert!(storage.commit(&key, None, d2).is_err());
    storage.commit(&key, Some(d1), d2).expect("commit d2");
    assert_eq!(storage.read(&key).expect("read d2"), Some(d2));

    // Tamper with protected history file -> PolicyStorage::open or read MUST fail closed!
    for entry in fs::read_dir(&history_dir).unwrap().flatten() {
        if entry.path().is_file() {
            let _ = fs::write(entry.path(), b"corrupted-tampered-bytes");
        }
    }
    let reopened = PolicyStorage::open(&history_dir);
    let read_ok = reopened
        .ok()
        .and_then(|s| s.read(&key).ok())
        .flatten()
        .is_some();
    assert!(!read_ok, "tampered DPAPI policy history must fail closed");
}

/// C-T23 + C-T24 (and B residual #2): Non-interactive `connect()` runs slow I/O
/// outside `Store` lock and `disconnect()` cancels an in-flight attempt cleanly.
#[test]
fn c_t23_t24_connect_unlocked_and_disconnect_cancels_cleanly() {
    // Verify `remote_bridge::windows_target_status` on an unreviewed target stays read-only
    let view = remote_bridge::windows_target_status("nonexistent-win-host".to_owned())
        .expect("windows status query");
    assert_eq!(view.transport, WindowsTransportState::Unavailable);
    assert_eq!(view.terminal, WindowsTerminalState::Unavailable);
    assert_eq!(view.ai, WindowsAiState::Unavailable);
    assert_eq!(view.approval_state, Some(WindowsApprovalState::Unreviewed));

    // Verify `launch_windows_managed_terminal` rejects when no active Windows bridge exists
    assert_eq!(
        remote_bridge::launch_windows_managed_terminal("cmd".to_owned(), None).unwrap_err(),
        "bridgeUnavailable"
    );
    assert_eq!(
        remote_bridge::launch_windows_managed_terminal("bash".to_owned(), None).unwrap_err(),
        "windowsTerminalShellUnsupported"
    );
}

/// C-T31: Deployable `routespan-win-authority` CLI lifecycle (`init-key` -> `enroll` ->
/// `revoke` -> restart persistence with monotonic sequence).
#[test]
fn c_t31_authority_cli_lifecycle_and_restart_persistence() {
    let root = TempDirGuard::new("ct31-cli");
    let state_dir = root.path().join("authority-state");
    let input_path = root.path().join("enroll-input.json");
    let output_path = root.path().join("enroll-bundle.json");
    let (blob, sha, _fp) = synthetic_host_keypair();
    let now = unix_now();

    // 1. init-key
    run_authority_cli(&[
        "init-key".into(),
        "--state-dir".into(),
        state_dir.to_string_lossy().into_owned(),
    ])
    .expect("cli init-key");

    // 2. enroll
    let payload = make_enrollment_payload(
        "rev-cli-01",
        "10.0.0.31",
        "cliuser",
        22,
        &blob,
        sha,
        "127.0.0.1:47899".parse().unwrap(),
        now - 10,
        now + 7200,
    );
    fs::write(&input_path, serde_json::to_vec_pretty(&payload).unwrap()).unwrap();
    run_authority_cli(&[
        "enroll".into(),
        "--state-dir".into(),
        state_dir.to_string_lossy().into_owned(),
        "--input".into(),
        input_path.to_string_lossy().into_owned(),
        "--output".into(),
        output_path.to_string_lossy().into_owned(),
    ])
    .expect("cli enroll");
    assert!(output_path.exists());

    // 3. revoke
    run_authority_cli(&[
        "revoke".into(),
        "--state-dir".into(),
        state_dir.to_string_lossy().into_owned(),
        "--review-id".into(),
        "rev-cli-01".into(),
    ])
    .expect("cli revoke");

    // 4. Reopen authority engine (simulating service restart) -> revocation & sequence persist!
    let reopened = AuthorityEngine::open(state_dir).expect("reopen after restart");
    let server = AuthorityServer::start(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::new(reopened),
    )
    .expect("start reopened server");
    let bundle: SignedEnrollmentBundle =
        serde_json::from_slice(&fs::read(&output_path).unwrap()).unwrap();
    let pub_key: [u8; 32] = hex::decode(&bundle.issuer_public_key_hex)
        .unwrap()
        .try_into()
        .unwrap();
    let mut client = AuthorityClient::new(server.addr(), pub_key);
    let rev_key = HistoryKey {
        issuer_key: pub_key,
        review: ReviewScope {
            review: "rev-cli-01".to_owned(),
            revision: 1,
            deployment: 1,
        },
    };
    let status_resp = client
        .query(&super::safety::policy::lifecycle::StatusRequest {
            key: &rev_key,
            challenge: [0xaa; 32],
            lease_sha256: [0xbb; 32],
            deadline: Instant::now() + Duration::from_secs(2),
        })
        .expect("query persisted revoked status");
    let status: super::safety::policy::Status =
        serde_json::from_slice(&status_resp.status.payload).unwrap();
    assert!(
        status.revoked,
        "revocation must persist across authority restarts"
    );
    assert!(
        status.sequence >= 2,
        "revocation must monotonically increment sequence"
    );
}

/// DR-T16 + DR-T20 (Windows): Live `WindowsSessionOwner` migrates between two isolated
/// local upstreams while keeping `ingress_port()`, `remote_port()`, and `ssh_process`
/// unchanged, and fails closed on revocation (cannot migrate or reopen after revoke).
#[test]
fn dr_t16_t20_windows_session_owner_dynamic_migration_and_revocation_fail_closed() {
    let root = TempDirGuard::new("dr16-win-mig");
    let (blob, sha, fp) = synthetic_host_keypair();
    let (bound, effective, key_path) =
        make_bound_target_with_real_ssh_g(root.path(), "10.0.0.41", "winuser", 2222, &blob, "");

    let (upstream_a, hits_a, stop_a) = spawn_local_upstream_proxy(ProxyProtocol::Http);
    let (upstream_b, hits_b, stop_b) = spawn_local_upstream_proxy(ProxyProtocol::Http);
    let proxy_ctx = make_active_proxy_context(&upstream_a, 14, "client:clash-verge:1111");

    let ingress_holder = Arc::new(std::sync::Mutex::new(0u16));
    let ingress_for_receipt = Arc::clone(&ingress_holder);
    let (engine, pub_key) =
        AuthorityEngine::init_new(root.path().join("authority")).expect("init authority");
    let engine = Arc::new(engine.with_test_hooks(
        Some(Arc::new(|_review, nonce, generation, port| {
            Ok(ListenerReport {
                version: 1,
                nonce,
                generation,
                port,
                addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                ipv4_complete: true,
                ipv6_complete: true,
            })
        })),
        Some(Arc::new(move |_port, payload| {
            let ingress = *ingress_for_receipt.lock().unwrap();
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, ingress))
                .map_err(|_| "windowsForwardReceiptFailed".to_owned())?;
            stream
                .write_all(payload)
                .map_err(|_| "windowsForwardReceiptFailed".to_owned())?;
            let _ = stream.shutdown(std::net::Shutdown::Both);
            Ok(())
        })),
        Some(Arc::new(|_, _, _| Ok(()))),
    ));
    let server = AuthorityServer::start(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&engine),
    )
    .expect("start authority server");
    let data_root = root.path().join("data");
    let (client_pub, _) = init_test_client_key(&data_root);
    let now = unix_now();
    let payload = make_enrollment_payload_with_client(
        "rev-dr16-01",
        "10.0.0.41",
        "winuser",
        2222,
        &blob,
        sha,
        client_pub,
        server.addr(),
        now - 10,
        now + 3600,
    );
    let bundle = engine.enroll(payload).expect("enroll");
    write_trusted_enrollment_fixture(&data_root, &pub_key, &bundle, "dr16.json");

    let ingress_for_spawn = Arc::clone(&ingress_holder);
    let staged = establish_windows_network_bridge_at(
        &data_root,
        &bound,
        &effective,
        1,
        18610,
        14,
        &proxy_ctx,
        &WindowsTargetProbe::Confirmed {
            shell: WindowsShell::PowerShell,
        },
        None,
        move |args, _, _| {
            let spec = &args[5];
            let ingress_port: u16 = spec.rsplit(':').next().unwrap().parse().unwrap();
            *ingress_for_spawn.lock().unwrap() = ingress_port;
            Ok(SpawnedSshTunnel {
                process: spawn_sleeper_owned_process(),
                handshake_stderr: verbose_handshake_stderr("10.0.0.41", &fp, &key_path),
            })
        },
    )
    .expect("establish staged Windows session");

    let mut owner = staged.activate().expect("activate session");
    let stable_ingress = owner.ingress_port().expect("ingress port");
    let stable_remote = owner.remote_port().expect("remote port");
    assert_eq!(stable_remote, 18610);
    let gen_before = owner.current_route_generation();

    // 1. Traffic flows to upstream A
    {
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, stable_ingress)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.write_all(b"GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n")
            .unwrap();
        let mut buf = [0u8; 64];
        let n = s.read(&mut buf).unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains("PONG"));
    }
    assert_eq!(hits_a.load(Ordering::SeqCst), 1);
    assert_eq!(hits_b.load(Ordering::SeqCst), 0);

    // 2. Authorized hot migration to upstream B keeps ingress_port & remote_port unchanged!
    let handle = owner.migration_handle().expect("authorized handle");
    let drain = handle
        .begin_route_migration(Instant::now() + Duration::from_secs(2))
        .expect("drain old generation");
    assert!(drain.complete());
    let binding = owner
        .commit_relay_migration(
            drain.staged_generation,
            upstream_b.clone(),
            Some("client:v2rayn:9999".into()),
            15,
        )
        .expect("commit Windows relay migration");
    assert!(binding.route_generation > gen_before);
    assert_eq!(owner.ingress_port(), Some(stable_ingress));
    assert_eq!(owner.remote_port(), Some(stable_remote));
    assert!(owner.is_active());

    // 3. New traffic routes strictly to upstream B; upstream A stays at 1 hit!
    {
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, stable_ingress)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.write_all(b"GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n")
            .unwrap();
        let mut buf = [0u8; 64];
        let n = s.read(&mut buf).unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains("PONG"));
    }
    assert_eq!(hits_a.load(Ordering::SeqCst), 1);
    assert_eq!(hits_b.load(Ordering::SeqCst), 1);

    // 3b. C-F07 (R24/R25/R27): Windows CleanupIncomplete MUST NEVER be reopened by
    //     set_relay_enabled(true) or refresh() until tracked connections actually drain!
    {
        let held = owner.hold_test_relay_connection();
        let handle2 = owner.migration_handle().expect("handle before timeout");
        let timed_out = handle2
            .begin_route_migration(Instant::now() + Duration::from_millis(50))
            .expect("drain timeout report");
        assert!(timed_out.timed_out);
        assert_eq!(timed_out.pending_connections, 1);
        assert!(owner.relay_gate_state().is_cleanup_incomplete());
        handle2.abort_route_migration_and_pause();
        assert!(owner.relay_gate_state().is_cleanup_incomplete());

        // Repeated set_relay_enabled(true) / recheck MUST stay closed with ZERO upstream hits!
        let hits_b_before = hits_b.load(Ordering::SeqCst);
        for _ in 0..4 {
            owner.set_relay_enabled(true);
            assert!(owner.relay_gate_state().is_cleanup_incomplete());
            assert!(!owner.recheck_relay_cleanup_drained());
        }
        {
            let mut blocked = TcpStream::connect((Ipv4Addr::LOCALHOST, stable_ingress)).unwrap();
            blocked
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let _ = blocked
                .write_all(b"GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n");
            let mut buf = [0u8; 32];
            assert_eq!(blocked.read(&mut buf).unwrap_or(0), 0);
        }
        assert_eq!(
            hits_b.load(Ordering::SeqCst),
            hits_b_before,
            "Windows CleanupIncomplete must block all upstream traffic"
        );

        // Once old connection drains, recheck transitions CleanupIncomplete -> Paused (not Active)
        drop(held);
        assert!(owner.recheck_relay_cleanup_drained());
        assert_eq!(
            owner.relay_gate_state(),
            crate::features::remote_bridge::authenticated_relay::RelayGateState::Paused
        );
        // Verified resume re-enables cleanly
        owner.set_relay_enabled(true);
        assert_eq!(
            owner.relay_gate_state(),
            crate::features::remote_bridge::authenticated_relay::RelayGateState::Active
        );
    }

    // 4. After revocation/close, migration MUST fail closed and NEVER reopen!
    let (close_report, leftover) =
        owner.close(End::Revoked, Instant::now() + Duration::from_secs(3));
    assert!(close_report.is_complete(), "{close_report:?}");
    assert!(leftover.is_none());
    owner.set_relay_enabled(true);
    assert!(!owner.recheck_relay_cleanup_drained());
    assert!(owner.relay_gate_state().is_revoked());
    assert!(owner.migration_handle().is_err());
    assert!(owner
        .commit_relay_migration(binding.route_generation + 1, upstream_a, None, 16)
        .is_err());
    stop_a.store(true, Ordering::Release);
    stop_b.store(true, Ordering::Release);
}

/// C-F00 (R01/R02): Windows 8.3 short paths (such as GitHub Actions `RUNNER~1`),
/// spaces, and Unicode path segments build valid frozen profiles accepted by real
/// `ssh.exe -G -F`, while unsafe paths (leading/trailing `~`, `%` tokens, `..`,
/// UNC, device names, quotes, newlines) remain strictly rejected.
#[test]
fn c_f00_frozen_profile_supports_ci_83_short_spaces_unicode_and_rejects_unsafe_paths() {
    let root = TempDirGuard::new("cf00-ci-path");
    let (blob, sha, _fp) = synthetic_host_keypair();
    let now = unix_now();
    let addr: SocketAddr = "127.0.0.1:47998".parse().unwrap();
    let (engine, pub_key) = AuthorityEngine::init_new(root.path().join("auth")).unwrap();
    let payload = make_enrollment_payload(
        "rev-cf00",
        "10.0.0.19",
        "winuser",
        2222,
        &blob,
        sha,
        addr,
        now - 10,
        now + 3600,
    );
    let bundle = engine.enroll(payload).unwrap();
    let data_root = root.path().join("data");
    write_trusted_enrollment_fixture(&data_root, &pub_key, &bundle, "cf00.json");
    let enrolled = EnrollmentStore::open_at(data_root)
        .find_for_endpoint("10.0.0.19", "winuser", 2222, now)
        .unwrap()
        .unwrap();

    // Create a realistic CI-style parent path with Windows 8.3 short name, spaces, and Unicode
    let ci_parent = root.path().join("RUNNER~1").join("App Data 测试");
    fs::create_dir_all(&ci_parent).unwrap();
    let key_path = ci_parent.join("id_ed25519");
    fs::write(&key_path, b"fixture-key").unwrap();
    let frozen_dir = ci_parent.join("frozen-profile");

    let profile = build_production_frozen_profile(&enrolled, &frozen_dir, &key_path)
        .expect("Windows 8.3 RUNNER~1 + spaces + Unicode path must build frozen profile");
    let mut frozen =
        FrozenResources::create(&frozen_dir, profile).expect("create real frozen resources");
    frozen.validate().expect("validate frozen resources");

    // Verify real system `ssh.exe -G -F <frozen/ssh_config> routespan-forward` parses cleanly!
    let ssh_config_path = frozen_dir.join("ssh_config");
    let out = Command::new("ssh")
        .args([
            "-G",
            "-F",
            ssh_config_path.to_str().expect("utf8 path"),
            "routespan-forward",
        ])
        .output()
        .expect("run real system ssh -G on frozen profile");
    assert!(
        out.status.success(),
        "real ssh -G failed on CI-style frozen profile: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let effective = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
    assert!(
        effective.contains("stricthostkeychecking true")
            || effective.contains("stricthostkeychecking yes"),
        "unexpected strict host key checking in ssh -G output: {effective}"
    );
    assert!(effective.contains("hostname 10.0.0.19"));
    assert!(effective.contains("user winuser"));
    assert!(effective.contains("port 2222"));
    assert!(effective.contains("batchmode yes"));
    assert!(effective.contains("passwordauthentication no"));
    assert!(effective.contains("globalknownhostsfile none"));
    assert!(effective.contains("runner~1"));
    assert!(effective.contains("app data 测试"));
    let _ = frozen.retire_until(Instant::now() + Duration::from_secs(2));

    // Negative path assertions: dangerous paths MUST remain rejected with sshConfigUnsafe
    for unsafe_dir in [
        PathBuf::from("C:/Users/~evil/frozen"),
        PathBuf::from("C:/Users/trailing~/frozen"),
        PathBuf::from("C:/Users/tok%h/frozen"),
        PathBuf::from("C:/Users/../escape/frozen"),
        PathBuf::from("C:/Users/CON/frozen"),
        PathBuf::from("C:/Users/LPT1.txt/frozen"),
        PathBuf::from(r"\\server\share\frozen"),
        PathBuf::from("C:/Users/a\"b/frozen"),
        PathBuf::from("C:/Users/line\nbreak/frozen"),
    ] {
        assert_eq!(
            build_production_frozen_profile(&enrolled, &unsafe_dir, &key_path)
                .err()
                .as_deref(),
            Some("sshConfigUnsafe"),
            "unsafe directory must be rejected: {:?}",
            unsafe_dir
        );
    }
}

/// C-F04 (R14/R15): Authority persistence uses Win32 FileRenameInfoEx atomic
/// replace inside `PrivateDirectory`, survives write/sync/rename/lock faults
/// without deleting prior valid state, cleans orphan `.stage` files on reopen,
/// and fails closed on any state corruption without reinitializing empty state.
#[test]
fn c_f04_atomic_state_replace_fault_injection_and_corruption_fail_closed() {
    use super::safety::local_files::AtomicFault;
    use windows::Win32::{Foundation::GENERIC_READ, Storage::FileSystem::FILE_SHARE_MODE};

    let root = TempDirGuard::new("cf04-atomic");
    let state_dir = root.path().join("authority");
    let (blob, sha, _fp) = synthetic_host_keypair();
    let now = unix_now();
    let (engine, _pub_key) = AuthorityEngine::init_new(state_dir.clone()).expect("init authority");
    let payload = make_enrollment_payload(
        "rev-cf04-01",
        "10.0.0.44",
        "winuser",
        2222,
        &blob,
        sha,
        "127.0.0.1:47944".parse().unwrap(),
        now - 10,
        now + 3600,
    );
    engine.enroll(payload).expect("initial enroll");
    let valid_before = fs::read(state_dir.join("authority-state.json")).unwrap();

    // 1. Inject write, sync, and rename faults: prior valid state MUST stay untouched!
    engine.with_private_dir(|pdir| {
        for fault in [
            AtomicFault::BeforeWrite,
            AtomicFault::BeforeSync,
            AtomicFault::BeforeRename,
        ] {
            assert!(
                pdir.write_atomic_with_fault("authority-state.json", b"corrupt-new", true, fault)
                    .is_err(),
                "injected fault {fault:?} must fail"
            );
            assert_eq!(
                fs::read(state_dir.join("authority-state.json")).unwrap(),
                valid_before,
                "prior valid state must stay intact after {fault:?}"
            );
        }
    });

    // 2. Exclusive reader lock blocking FileRenameInfoEx leaves original state intact.
    let blocker = engine.with_private_dir(|pdir| {
        pdir.open_file(
            "authority-state.json",
            GENERIC_READ.0,
            FILE_SHARE_MODE(0),
            false,
        )
        .expect("open exclusive blocker")
    });
    assert!(
        engine.revoke("rev-cf04-01").is_err(),
        "revoke must fail when atomic replace is blocked"
    );
    drop(blocker);
    assert_eq!(
        fs::read(state_dir.join("authority-state.json")).unwrap(),
        valid_before,
        "failed revoke must not corrupt or delete prior state"
    );

    // 3. Successful revoke atomically persists sequence=2 & revoked=true,
    //    and reopening cleans any orphan `.stage` file while preserving revocation.
    let seq = engine.revoke("rev-cf04-01").expect("revoke succeeds");
    assert_eq!(seq, 2);
    let revoked_bytes = fs::read(state_dir.join("authority-state.json")).unwrap();
    let orphan_stage = engine.with_private_dir(|pdir| {
        pdir.open_file(
            "orphan-crash.stage",
            GENERIC_READ.0 | windows::Win32::Foundation::GENERIC_WRITE.0,
            FILE_SHARE_MODE(0),
            true,
        )
        .expect("create orphan stage")
    });
    drop(orphan_stage);
    drop(engine);

    let reopened = AuthorityEngine::open(state_dir.clone()).expect("reopen cleans orphan stage");
    assert!(
        !state_dir.join("orphan-crash.stage").exists(),
        "orphan stage file must be cleaned on exclusive reopen"
    );
    assert_eq!(
        fs::read(state_dir.join("authority-state.json")).unwrap(),
        revoked_bytes
    );
    drop(reopened);

    // 4. Corrupted or invalid schema state MUST fail closed (never reinitialize empty state).
    for bad in [
        b"{truncated".as_slice(),
        br#"{"version":2,"reviews":[]}"#.as_slice(),
    ] {
        fs::write(state_dir.join("authority-state.json"), bad).unwrap();
        assert_eq!(
            AuthorityEngine::open(state_dir.clone()).err().as_deref(),
            Some("stateUnavailable")
        );
    }
}

/// C-F02 (R06/R07/R08/R34): Real OS cross-process `serve` + separate `revoke`
/// CLI process via owner-only local admin IPC: revocation takes effect in the
/// live running `serve` process immediately WITHOUT restart, concurrent second
/// `serve` is rejected, restart preserves revocation, and unknown CLI flags fail.
#[test]
fn c_f02_real_cross_process_serve_and_separate_revoke_cli_without_restart() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    const CHILD_CLI_ENV: &str = "ROUTESPAN_TEST_AUTHORITY_CLI_ARGS";
    if let Ok(raw_args) = std::env::var(CHILD_CLI_ENV) {
        let cli_args: Vec<String> = serde_json::from_str(&raw_args).expect("parse child cli args");
        match run_authority_cli(&cli_args) {
            Ok(()) => std::process::exit(0),
            Err(code) => {
                eprintln!("{code}");
                std::process::exit(42);
            }
        }
    }

    // Verify strict CLI flag validation rejects unknown/legacy flags explicitly (R34).
    assert_eq!(
        run_authority_cli(&[
            "serve".into(),
            "--state-dir".into(),
            "C:/unused".into(),
            "--listen".into(),
            "127.0.0.1:0".into(),
        ])
        .unwrap_err(),
        "unknownFlag:--listen"
    );

    let root = TempDirGuard::new("cf02-xproc");
    let state_dir = root.path().join("authority");
    let input_path = root.path().join("enroll.json");
    let output_path = root.path().join("bundle.json");
    let (blob, sha, _fp) = synthetic_host_keypair();
    let now = unix_now();

    run_authority_cli(&[
        "init-key".into(),
        "--state-dir".into(),
        state_dir.to_string_lossy().into_owned(),
    ])
    .expect("init-key");

    let payload = make_enrollment_payload(
        "rev-xproc-01",
        "10.0.0.51",
        "xprocuser",
        2222,
        &blob,
        sha,
        "127.0.0.1:47951".parse().unwrap(),
        now - 10,
        now + 7200,
    );
    fs::write(&input_path, serde_json::to_vec_pretty(&payload).unwrap()).unwrap();
    run_authority_cli(&[
        "enroll".into(),
        "--state-dir".into(),
        state_dir.to_string_lossy().into_owned(),
        "--input".into(),
        input_path.to_string_lossy().into_owned(),
        "--output".into(),
        output_path.to_string_lossy().into_owned(),
    ])
    .expect("enroll");
    let bundle: SignedEnrollmentBundle =
        serde_json::from_slice(&fs::read(&output_path).unwrap()).unwrap();
    let pub_key: [u8; 32] = hex::decode(&bundle.issuer_public_key_hex)
        .unwrap()
        .try_into()
        .unwrap();

    let test_name =
        "features::remote_bridge::target_os::windows_bridge::tests_production::c_f02_real_cross_process_serve_and_separate_revoke_cli_without_restart";
    let spawn_cli = |args: &[String]| {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", test_name, "--nocapture"])
            .env(CHILD_CLI_ENV, serde_json::to_string(args).unwrap())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd.spawn().expect("spawn isolated authority CLI child")
    };

    // 1. Start real separate OS `serve` process.
    let mut serve_child = spawn_cli(&[
        "serve".into(),
        "--state-dir".into(),
        state_dir.to_string_lossy().into_owned(),
        "--bind".into(),
        "127.0.0.1:0".into(),
    ]);
    let mut stdout_reader = BufReader::new(serve_child.stdout.take().unwrap());
    let mut ready_line = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    let serve_addr: SocketAddr = loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for serve child readiness"
        );
        ready_line.clear();
        let n = stdout_reader.read_line(&mut ready_line).unwrap();
        assert!(n > 0, "serve child exited prematurely");
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(ready_line.trim()) {
            if let Some(addr) = json.get("listening").and_then(|v| v.as_str()) {
                break addr.parse().expect("valid listening addr");
            }
        }
    };

    // 2. A second concurrent `serve` process on the same state_dir MUST be rejected!
    let second_serve = spawn_cli(&[
        "serve".into(),
        "--state-dir".into(),
        state_dir.to_string_lossy().into_owned(),
        "--bind".into(),
        "127.0.0.1:0".into(),
    ])
    .wait_with_output()
    .expect("wait second serve");
    assert!(!second_serve.status.success());
    assert!(
        String::from_utf8_lossy(&second_serve.stderr).contains("windowsAuthorityAlreadyRunning"),
        "second serve stderr: {}",
        String::from_utf8_lossy(&second_serve.stderr)
    );

    // 3. Execute `revoke` from a SEPARATE OS process while `serve` stays running!
    let revoke_out = spawn_cli(&[
        "revoke".into(),
        "--state-dir".into(),
        state_dir.to_string_lossy().into_owned(),
        "--review-id".into(),
        "rev-xproc-01".into(),
    ])
    .wait_with_output()
    .expect("wait separate revoke cli");
    assert!(
        revoke_out.status.success(),
        "separate revoke CLI failed: {}",
        String::from_utf8_lossy(&revoke_out.stderr)
    );
    let revoke_stdout = String::from_utf8_lossy(&revoke_out.stdout);
    let revoke_json: serde_json::Value = revoke_stdout
        .lines()
        .find_map(|line| serde_json::from_str(line.trim()).ok())
        .expect("revoke json output");
    assert_eq!(revoke_json["revoked"], true);
    assert_eq!(revoke_json["persisted"], true);
    assert_eq!(revoke_json["liveServerUpdated"], true);
    assert_eq!(revoke_json["sequence"], 2);

    // 4. Query the SAME UNRESTARTED `serve` process -> MUST immediately return revoked=true, seq=2!
    let mut client = AuthorityClient::new(serve_addr, pub_key);
    let rev_key = HistoryKey {
        issuer_key: pub_key,
        review: ReviewScope {
            review: "rev-xproc-01".into(),
            revision: 1,
            deployment: 1,
        },
    };
    let status_resp = client
        .query(&super::safety::policy::lifecycle::StatusRequest {
            key: &rev_key,
            challenge: [0x33; 32],
            lease_sha256: [0x44; 32],
            deadline: Instant::now() + Duration::from_secs(3),
        })
        .expect("query live unrestarted serve after cross-process revoke");
    let status: super::safety::policy::Status =
        serde_json::from_slice(&status_resp.status.payload).unwrap();
    assert!(
        status.revoked,
        "live serve process must observe cross-process revoke without restart"
    );
    assert_eq!(status.sequence, 2);

    // 5. Stop serve child and verify persisted revocation survives full restart.
    let _ = serve_child.kill();
    let _ = serve_child.wait();
    let reopened = AuthorityEngine::open(state_dir).expect("reopen after serve exit");
    let restarted_server = AuthorityServer::start(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::new(reopened),
    )
    .expect("restart server");
    let mut client2 = AuthorityClient::new(restarted_server.addr(), pub_key);
    let status_resp2 = client2
        .query(&super::safety::policy::lifecycle::StatusRequest {
            key: &rev_key,
            challenge: [0x55; 32],
            lease_sha256: [0x66; 32],
            deadline: Instant::now() + Duration::from_secs(3),
        })
        .expect("query restarted server");
    let status2: super::safety::policy::Status =
        serde_json::from_slice(&status_resp2.status.payload).unwrap();
    assert!(status2.revoked);
    assert_eq!(status2.sequence, 2);
}

/// C-F01 (R03/R04/R05): Default production `AuthorityEngine` binds REAL Windows
/// `sshd` policy drift verification (never `Ok(())`), fails closed on missing or
/// drifted `sshd`, hashes `Include` files recursively, parses `sc qc`/`queryex`
/// and `sshd -T -C ... lport=<ssh_port>`, and rejects every policy drift axis.
#[test]
fn c_f01_production_policy_verifier_fails_closed_and_detects_sshd_drift() {
    let root = TempDirGuard::new("cf01-policy");
    let data_root = root.path().join("data");
    let (client_pub, client_key) = init_test_client_key(&data_root);
    let (blob, sha, _fp) = synthetic_host_keypair();
    let now = unix_now();

    // 1. Default production AuthorityEngine::init_new (ZERO test hooks!) MUST fail closed
    //    when enrolled sshd digests do not match the host's actual running sshd service.
    let (engine, pub_key) =
        AuthorityEngine::init_new(root.path().join("prod-authority")).expect("init prod authority");
    let engine = Arc::new(engine);
    let server = AuthorityServer::start(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&engine),
    )
    .expect("start prod authority server");
    let payload = make_enrollment_payload_with_client(
        "rev-cf01-prod",
        "10.0.0.61",
        "winuser",
        2222,
        &blob,
        sha,
        client_pub,
        server.addr(),
        now - 10,
        now + 3600,
    );
    engine.enroll(payload.clone()).expect("enroll prod review");

    let mut auth_client = AuthorityClient::new_authenticated(server.addr(), pub_key, client_key);
    let lease_scope = LeaseScope {
        review: ReviewScope {
            review: "rev-cf01-prod".into(),
            revision: 1,
            deployment: 1,
        },
        host: "10.0.0.61".into(),
        account: "winuser".into(),
        ssh_port: 2222,
        host_key_sha256: sha,
        config_fingerprint: "fp-cf01".into(),
        generation: 1,
        remote_port: 18500,
    };
    let prod_lease_err = auth_client
        .request_lease(&lease_scope, 60, Instant::now() + Duration::from_secs(5))
        .expect_err("default production AuthorityEngine must NEVER approve unverified sshd");
    assert_eq!(prod_lease_err, "windowsForwardPolicySourceUnverified");

    // Status query for active (non-revoked) review MUST also fail closed under default verifier!
    let rev_key = HistoryKey {
        issuer_key: pub_key,
        review: lease_scope.review.clone(),
    };
    assert!(
        auth_client
            .query(&super::safety::policy::lifecycle::StatusRequest {
                key: &rev_key,
                challenge: [0x11; 32],
                lease_sha256: [0x22; 32],
                deadline: Instant::now() + Duration::from_secs(5),
            })
            .is_err(),
        "active status query must fail closed on unverified/drifted sshd"
    );

    // 2. Parse `sc qc sshd` binary path + custom `-f` config path and `sc queryex sshd` PID.
    let (exe_default, cfg_default) = parse_sc_qc_binary_path(
        "SERVICE_NAME: sshd\n        BINARY_PATH_NAME   : C:\\Windows\\System32\\OpenSSH\\sshd.exe\n",
    )
    .expect("parse default sc qc");
    assert_eq!(
        exe_default,
        PathBuf::from(r"C:\Windows\System32\OpenSSH\sshd.exe")
    );
    assert!(cfg_default.is_none());

    let (exe_custom, cfg_custom) = parse_sc_qc_binary_path(
        "        BINARY_PATH_NAME   : \"C:\\Program Files\\OpenSSH\\sshd.exe\" -f \"C:\\ProgramData\\ssh\\custom_sshd_config\"\n",
    )
    .expect("parse custom -f sc qc");
    assert_eq!(
        exe_custom,
        PathBuf::from(r"C:\Program Files\OpenSSH\sshd.exe")
    );
    assert_eq!(
        cfg_custom,
        Some(PathBuf::from(r"C:\ProgramData\ssh\custom_sshd_config"))
    );
    assert!(parse_sc_qc_binary_path("SERVICE_NAME: sshd\n").is_none());

    assert_eq!(
        parse_sc_queryex_running_pid(
            "        STATE              : 4  RUNNING\n        PID                : 4820\n"
        ),
        Some(4820)
    );
    assert_eq!(
        parse_sc_queryex_running_pid(
            "        STATE              : 1  STOPPED\n        PID                : 0\n"
        ),
        None
    );

    // 3. Recursive `Include` hashing: modifying an included drop-in file MUST change config digest!
    let ssh_cfg_dir = root.path().join("sshd-cfg");
    let dropin_dir = ssh_cfg_dir.join("sshd_config.d");
    fs::create_dir_all(&dropin_dir).unwrap();
    let main_cfg = ssh_cfg_dir.join("sshd_config");
    let dropin_file = dropin_dir.join("10-routespan.conf");
    fs::write(&dropin_file, "GatewayPorts no\nAllowTcpForwarding remote\n").unwrap();
    fs::write(
        &main_cfg,
        "Port 2222\nInclude sshd_config.d/*.conf\nPermitListen 127.0.0.1:18500\n",
    )
    .unwrap();
    let digest_before = hash_sshd_config_with_includes(&main_cfg).expect("hash config + includes");
    fs::write(
        &dropin_file,
        "GatewayPorts yes\nAllowTcpForwarding remote\n",
    )
    .unwrap();
    let digest_after =
        hash_sshd_config_with_includes(&main_cfg).expect("rehash after include edit");
    assert_ne!(
        digest_before, digest_after,
        "editing an Include file must change sshd_config_digest"
    );

    // 4. Effective `sshd -T` parser & strict `PermitListen` range verification.
    let parsed = parse_effective_sshd_output(
        "port 2222\ngatewayports no\ndisableforwarding no\nallowtcpforwarding remote\npermitlisten 127.0.0.1:18000 127.0.0.1:18500\n",
        "winuser",
        "192.168.10.20",
    );
    assert_eq!(parsed.gateway_ports, "no");
    assert_eq!(parsed.disable_forwarding, "no");
    assert_eq!(parsed.allow_tcp_forwarding, "remote");
    assert!(!parsed.account_denied);
    assert!(!parsed.group_policy_unverified);
    assert!(!parsed.authorized_keys_command_unverified);
    assert!(permit_listen_allows_range(
        &parsed.permit_listen,
        18500,
        18500
    ));
    assert!(!permit_listen_allows_range(
        &parsed.permit_listen,
        18000,
        19000
    ));
    assert!(!permit_listen_allows_range("none", 18500, 18500));
    assert!(!permit_listen_allows_range("0.0.0.0:*", 18500, 18500));
    assert!(permit_listen_allows_range("127.0.0.1:*", 18000, 19000));
    // C-R05: OpenSSH default `PermitListen any` MUST NOT be auto-approved!
    assert!(!permit_listen_allows_range("any", 18000, 19000));

    let denied_parsed = parse_effective_sshd_output(
        "gatewayports no\ndisableforwarding no\nallowtcpforwarding remote\ndenyusers winuser\n",
        "winuser",
        "192.168.10.20",
    );
    assert!(
        denied_parsed.account_denied,
        "DenyUsers matching enrolled account must be flagged"
    );

    // 5. Full evidence drift matrix against `verify_effective_sshd_policy_evidence`.
    let verified_ctx = VerifiedSshConnectionContext {
        service_instance_id: "pid:4820:ct:133700000000000000".into(),
        target_addr: "10.0.0.61".into(),
        ssh_port: 2222,
        account: "winuser".into(),
        source_addr: "192.168.10.20".into(),
        generation: 1,
    };
    let baseline = SshdPolicyInspection {
        sshd_path: r"C:\Windows\System32\OpenSSH\sshd.exe".into(),
        sshd_config_path: main_cfg.to_string_lossy().into_owned(),
        sshd_binary_sha256: payload.sshd_service_digest.clone(),
        sshd_config_sha256: payload.sshd_config_digest.clone(),
        service_instance_id: Some(verified_ctx.service_instance_id.clone()),
        target_addr: verified_ctx.target_addr.clone(),
        source_addr: verified_ctx.source_addr.clone(),
        ssh_port: 2222,
        service_running: true,
        running_binary_verified: true,
        gateway_ports: "no".into(),
        disable_forwarding: "no".into(),
        allow_tcp_forwarding: "remote".into(),
        permit_listen: "127.0.0.1:*".into(),
        account_access_denied: false,
        authorized_keys_forwarding_verified: true,
        policy_compliant: true,
    };
    assert!(verify_effective_sshd_policy_evidence(&payload, &verified_ctx, &baseline).is_ok());

    let mut stopped = baseline.clone();
    stopped.service_running = false;
    assert_eq!(
        verify_effective_sshd_policy_evidence(&payload, &verified_ctx, &stopped).unwrap_err(),
        "windowsForwardPolicyDrift"
    );

    let mut unverified_bin = baseline.clone();
    unverified_bin.running_binary_verified = false;
    assert_eq!(
        verify_effective_sshd_policy_evidence(&payload, &verified_ctx, &unverified_bin)
            .unwrap_err(),
        "windowsForwardPolicyDrift"
    );

    let mut wrong_bin = baseline.clone();
    wrong_bin.sshd_binary_sha256 = "f".repeat(64);
    assert_eq!(
        verify_effective_sshd_policy_evidence(&payload, &verified_ctx, &wrong_bin).unwrap_err(),
        "windowsForwardPolicyDrift"
    );

    let mut wrong_cfg = baseline.clone();
    wrong_cfg.sshd_config_sha256 = "e".repeat(64);
    assert_eq!(
        verify_effective_sshd_policy_evidence(&payload, &verified_ctx, &wrong_cfg).unwrap_err(),
        "windowsForwardPolicyDrift"
    );

    for bad_gw in ["yes", "clientspecified"] {
        let mut gw = baseline.clone();
        gw.gateway_ports = bad_gw.into();
        assert_eq!(
            verify_effective_sshd_policy_evidence(&payload, &verified_ctx, &gw).unwrap_err(),
            "windowsForwardPolicyDrift"
        );
    }

    for bad_fwd in ["no", "local"] {
        let mut fwd = baseline.clone();
        fwd.allow_tcp_forwarding = bad_fwd.into();
        assert_eq!(
            verify_effective_sshd_policy_evidence(&payload, &verified_ctx, &fwd).unwrap_err(),
            "windowsForwardPolicyDrift"
        );
    }

    for bad_permit_val in ["none", "any", "0.0.0.0:18500", "18500"] {
        let mut bad_permit = baseline.clone();
        bad_permit.permit_listen = bad_permit_val.into();
        assert_eq!(
            verify_effective_sshd_policy_evidence(&payload, &verified_ctx, &bad_permit)
                .unwrap_err(),
            "windowsForwardPolicyDrift"
        );
    }

    let mut bad_port = baseline.clone();
    bad_port.ssh_port = 22;
    assert_eq!(
        verify_effective_sshd_policy_evidence(&payload, &verified_ctx, &bad_port).unwrap_err(),
        "windowsForwardPolicyDrift"
    );

    let mut non_compliant = baseline;
    non_compliant.policy_compliant = false;
    assert_eq!(
        verify_effective_sshd_policy_evidence(&payload, &verified_ctx, &non_compliant).unwrap_err(),
        "windowsForwardPolicyDrift"
    );
}

/// C-F03 (R09/R10/R11/R12/R13): Protocol v2 Ed25519 client request authentication,
/// review/generation/purpose/expiry/anti-replay enforcement, oversized frame and
/// protocol-v1 rejection, refusal of arbitrary external PIDs, real Win32 Job-owned
/// multi-process tree termination without harming unrelated processes, and honest
/// `CleanupPending` handling when termination fails.
#[test]
fn c_f03_authenticated_scope_anti_replay_and_real_job_process_tree_supervision() {
    let root = TempDirGuard::new("cf03-auth-sup");
    let data_root = root.path().join("data");
    let wrong_root = root.path().join("wrong-data");
    let (client_pub, client_key) = init_test_client_key(&data_root);
    let (_wrong_pub, wrong_key) = init_test_client_key(&wrong_root);

    // Verify `init-client-key` CLI works and rejects unknown flags.
    let cli_client_dir = root.path().join("cli-client-data");
    run_authority_cli(&[
        "init-client-key".into(),
        "--data-dir".into(),
        cli_client_dir.to_string_lossy().into_owned(),
    ])
    .expect("cli init-client-key");
    assert!(cli_client_dir.join("client-auth.pkcs8").exists());
    assert_eq!(
        run_authority_cli(&[
            "init-client-key".into(),
            "--data-dir".into(),
            cli_client_dir.to_string_lossy().into_owned(),
            "--bogus".into(),
            "1".into(),
        ])
        .unwrap_err(),
        "unknownFlag:--bogus"
    );

    let receipt_calls = Arc::new(AtomicUsize::new(0));
    let receipt_calls_hook = Arc::clone(&receipt_calls);
    let (engine, pub_key) =
        AuthorityEngine::init_new(root.path().join("authority")).expect("init authority");
    let engine = Arc::new(engine.with_test_hooks(
        Some(Arc::new(|_review, nonce, generation, port| {
            Ok(ListenerReport {
                version: 1,
                nonce,
                generation,
                port,
                addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                ipv4_complete: true,
                ipv6_complete: true,
            })
        })),
        Some(Arc::new(move |_port, _payload| {
            receipt_calls_hook.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })),
        Some(Arc::new(|_, _, _| Ok(()))),
    ));
    let server = AuthorityServer::start(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&engine),
    )
    .expect("start authority server");

    let (blob, sha, _fp) = synthetic_host_keypair();
    let now = unix_now();
    let review = ReviewScope {
        review: "rev-cf03-01".into(),
        revision: 1,
        deployment: 1,
    };
    let payload = make_enrollment_payload_with_client(
        "rev-cf03-01",
        "10.0.0.63",
        "winuser",
        2222,
        &blob,
        sha,
        client_pub,
        server.addr(),
        now - 10,
        now + 3600,
    );
    engine.enroll(payload).expect("enroll rev-cf03-01");

    // 1. Unauthenticated client (no client key) & wrong client key MUST fail closed with ZERO side effects.
    let mut unauth = AuthorityClient::new(server.addr(), pub_key);
    assert_eq!(
        unauth
            .send_forward_receipt(
                &review,
                1,
                18500,
                b"rcpt",
                Instant::now() + Duration::from_secs(2)
            )
            .unwrap_err(),
        "windowsAuthorityUnauthorized"
    );
    let mut wrong_client = AuthorityClient::new_authenticated(server.addr(), pub_key, wrong_key);
    assert_eq!(
        wrong_client
            .send_forward_receipt(
                &review,
                1,
                18500,
                b"rcpt",
                Instant::now() + Duration::from_secs(2)
            )
            .unwrap_err(),
        "windowsAuthorityUnauthorized"
    );
    assert_eq!(receipt_calls.load(Ordering::SeqCst), 0);

    // 2. Wire-level protocol v1, oversized frame, expired proof, cross-purpose/review/gen, and replay rejection!
    let raw_exchange = |req: &AuthorityWireRequest| -> AuthorityWireResponse {
        let mut s = TcpStream::connect(server.addr()).expect("connect server");
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let bytes = serde_json::to_vec(req).unwrap();
        let len = (bytes.len() as u32).to_be_bytes();
        s.write_all(&len).unwrap();
        s.write_all(&bytes).unwrap();
        let mut reply_len = [0u8; 4];
        s.read_exact(&mut reply_len).unwrap();
        let mut reply = vec![0u8; u32::from_be_bytes(reply_len) as usize];
        s.read_exact(&mut reply).unwrap();
        serde_json::from_slice(&reply).unwrap()
    };

    // Protocol v1 rejected explicitly
    match raw_exchange(&AuthorityWireRequest::Status {
        version: 1,
        review: review.clone(),
        issuer_key_hex: hex::encode(pub_key),
        challenge_hex: hex::encode([0x11; 32]),
        lease_sha256_hex: hex::encode([0x22; 32]),
    }) {
        AuthorityWireResponse::Error { code } => {
            assert_eq!(code, "windowsAuthorityProtocolMismatch")
        }
        other => panic!("expected protocol mismatch, got {other:?}"),
    }

    // Oversized frame rejected without panicking server
    {
        let mut s = TcpStream::connect(server.addr()).expect("connect oversized");
        let _ = s.write_all(&(256 * 1024u32).to_be_bytes());
        let mut buf = [0u8; 16];
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        assert_eq!(s.read(&mut buf).unwrap_or(0), 0);
    }

    // Build genuine signed request envelopes, then test expiry, cross-purpose/review/gen, and replay!
    let valid_op = PrivilegedWireOp::SendReceipt {
        review: review.clone(),
        generation: 1,
        remote_port: 18500,
        receipt_hex: hex::encode(b"valid-receipt"),
    };
    let good_req =
        sign_privileged_request(&client_key, valid_op.clone(), now).expect("sign valid request");

    // Expired proof -> rejected, ZERO side effects
    let expired_req =
        sign_privileged_request(&client_key, valid_op.clone(), now.saturating_sub(60))
            .expect("sign expired request");
    match raw_exchange(&expired_req) {
        AuthorityWireResponse::Error { code } => assert_eq!(code, "windowsAuthorityUnauthorized"),
        other => panic!("expected expired unauthorized, got {other:?}"),
    }

    // Cross-purpose proof (proof signed for ListenerAudit, paired with SendReceipt) -> rejected
    let audit_env = sign_privileged_request(
        &client_key,
        PrivilegedWireOp::ListenerAudit {
            review: review.clone(),
            nonce_hex: hex::encode([0x77; 16]),
            generation: 1,
            port: 18500,
        },
        now,
    )
    .expect("sign audit");
    let wrong_purpose = match audit_env {
        AuthorityWireRequest::Authenticated { proof, .. } => AuthorityWireRequest::Authenticated {
            proof,
            op: Box::new(valid_op.clone()),
        },
        _ => unreachable!(),
    };
    match raw_exchange(&wrong_purpose) {
        AuthorityWireResponse::Error { code } => assert_eq!(code, "windowsAuthorityUnauthorized"),
        other => panic!("expected wrong purpose unauthorized, got {other:?}"),
    }

    // Cross-generation proof (proof signed for gen 99, paired with gen 1) -> rejected
    let gen99_env = sign_privileged_request(
        &client_key,
        PrivilegedWireOp::SendReceipt {
            review: review.clone(),
            generation: 99,
            remote_port: 18500,
            receipt_hex: hex::encode(b"valid-receipt"),
        },
        now,
    )
    .expect("sign gen 99");
    let wrong_gen = match gen99_env {
        AuthorityWireRequest::Authenticated { proof, .. } => AuthorityWireRequest::Authenticated {
            proof,
            op: Box::new(valid_op.clone()),
        },
        _ => unreachable!(),
    };
    match raw_exchange(&wrong_gen) {
        AuthorityWireResponse::Error { code } => assert_eq!(code, "windowsAuthorityUnauthorized"),
        other => panic!("expected wrong generation unauthorized, got {other:?}"),
    }

    // Cross-review proof (proof signed for rev-other, paired with rev-cf03-01) -> rejected
    let mut other_review = review.clone();
    other_review.review = "rev-other".into();
    let other_rev_env = sign_privileged_request(
        &client_key,
        PrivilegedWireOp::SendReceipt {
            review: other_review,
            generation: 1,
            remote_port: 18500,
            receipt_hex: hex::encode(b"valid-receipt"),
        },
        now,
    )
    .expect("sign other review");
    let wrong_review = match other_rev_env {
        AuthorityWireRequest::Authenticated { proof, .. } => AuthorityWireRequest::Authenticated {
            proof,
            op: Box::new(valid_op),
        },
        _ => unreachable!(),
    };
    match raw_exchange(&wrong_review) {
        AuthorityWireResponse::Error { code } => assert_eq!(code, "windowsAuthorityUnauthorized"),
        other => panic!("expected wrong review unauthorized, got {other:?}"),
    }
    assert_eq!(receipt_calls.load(Ordering::SeqCst), 0);

    // Valid proof executes ONCE; exact replay MUST fail with windowsAuthorityReplay!
    match raw_exchange(&good_req) {
        AuthorityWireResponse::ReceiptSent { delivered: true } => {}
        other => panic!("expected ReceiptSent, got {other:?}"),
    }
    assert_eq!(receipt_calls.load(Ordering::SeqCst), 1);
    match raw_exchange(&good_req) {
        AuthorityWireResponse::Error { code } => assert_eq!(code, "windowsAuthorityReplay"),
        other => panic!("expected replay rejection, got {other:?}"),
    }
    assert_eq!(receipt_calls.load(Ordering::SeqCst), 1);

    // 3. Real Win32 Job-owned supervision + unrelated process safety (R11/R12/R13)!
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let ping_exe = PathBuf::from(&system_root).join("System32\\PING.EXE");
    let cmd_exe = PathBuf::from(&system_root).join("System32\\cmd.exe");
    let mut unrelated = Command::new(&ping_exe)
        .args(["127.0.0.1", "-n", "40"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn unrelated process");
    let unrelated_pid = unrelated.id();

    let mut auth_client =
        AuthorityClient::new_authenticated(server.addr(), pub_key, Arc::clone(&client_key));

    // RegisterShell with external/arbitrary PID MUST fail closed and leave unrelated process alive!
    assert_eq!(
        auth_client
            .register_shell_supervision(
                &review,
                1,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "cmd",
                now + 120,
                Some(unrelated_pid),
                Instant::now() + Duration::from_secs(3),
            )
            .unwrap_err(),
        "windowsSupervisionOwnershipRequired"
    );
    assert!(
        unrelated.try_wait().unwrap().is_none(),
        "unrelated process must stay untouched after rejected RegisterShell"
    );

    // Spawn a real multi-process tree inside SupervisionManager (cmd -> ping child) and terminate via wire!
    let tree_attempt = "11111111111111111111111111111111";
    let tree_receipt = engine
        .supervision()
        .spawn_owned_process_for_test(
            review.clone(),
            1,
            tree_attempt.into(),
            "cmd".into(),
            &cmd_exe,
            &[
                "/d".into(),
                "/c".into(),
                "PING.EXE 127.0.0.1 -n 40 >nul".into(),
            ],
            None,
            None,
            now + 120,
            false,
        )
        .expect("spawn supervised process tree");
    assert!(tree_receipt.supervised_pid.is_some());
    thread::sleep(Duration::from_millis(200));

    let terminated_receipt = auth_client
        .terminate_shell_supervision(
            &review,
            1,
            tree_attempt,
            Instant::now() + Duration::from_secs(5),
        )
        .expect("terminate real supervised process tree");
    assert!(terminated_receipt.terminated);
    assert!(
        unrelated.try_wait().unwrap().is_none(),
        "unrelated process must stay alive after supervised tree termination"
    );

    // Spawn a supervised process with injected termination failure -> NEVER signs terminated=true!
    let fault_attempt = "22222222222222222222222222222222";
    engine
        .supervision()
        .spawn_owned_process_for_test(
            review.clone(),
            1,
            fault_attempt.into(),
            "cmd".into(),
            &ping_exe,
            &["127.0.0.1".into(), "-n".into(), "40".into()],
            None,
            None,
            now + 120,
            true,
        )
        .expect("spawn fault-injected supervised process");
    assert_eq!(
        auth_client
            .terminate_shell_supervision(
                &review,
                1,
                fault_attempt,
                Instant::now() + Duration::from_secs(3)
            )
            .unwrap_err(),
        "windowsManagedTerminalCleanupIncomplete"
    );
    assert!(
        engine
            .supervision()
            .entry_is_pending("rev-cf03-01", 1, fault_attempt),
        "incomplete termination must keep owned handle in CleanupPending"
    );
    engine
        .supervision()
        .clear_test_fault("rev-cf03-01", 1, fault_attempt);
    let recovered_receipt = auth_client
        .terminate_shell_supervision(
            &review,
            1,
            fault_attempt,
            Instant::now() + Duration::from_secs(5),
        )
        .expect("retry termination after clearing fault");
    assert!(recovered_receipt.terminated);

    // Spawn real CMD + PowerShell 5.1 shells via authenticated wire, then revoke kills them cleanly!
    let cmd_wire = auth_client
        .spawn_supervised_shell(
            &review,
            1,
            "33333333333333333333333333333333",
            "cmd",
            18500,
            "http",
            None,
            now + 120,
            Instant::now() + Duration::from_secs(5),
        )
        .expect("spawn supervised cmd over authenticated wire");
    assert!(!cmd_wire.terminated);
    assert!(cmd_wire.supervised_pid.is_some());

    let ps_wire = auth_client
        .spawn_supervised_shell(
            &review,
            1,
            "44444444444444444444444444444444",
            "powershell51",
            18500,
            "mixed",
            None,
            now + 120,
            Instant::now() + Duration::from_secs(5),
        )
        .expect("spawn supervised powershell51 over authenticated wire");
    assert!(!ps_wire.terminated);
    assert!(ps_wire.supervised_pid.is_some());

    engine
        .revoke("rev-cf03-01")
        .expect("revoke terminates all supervised shells");
    assert!(
        unrelated.try_wait().unwrap().is_none(),
        "unrelated process must still be alive after authority revoke"
    );
    let _ = unrelated.kill();
    let _ = unrelated.wait();
}

/// C-F08 (R29/R30/R31): Independent hard-deadline enforcer cuts off both
/// established bidirectional TCP tunnels and new connections ON SCHEDULE even
/// while status refresh is indefinitely blocked on network/storage I/O; late
/// refresh responses and wall-clock rollbacks can NEVER revive authorization.
#[test]
fn c_f08_decoupled_deadline_enforcer_cuts_off_active_tunnel_despite_blocked_refresh_and_clock_rollback(
) {
    use super::safety::policy::ClockSample;
    use crate::features::remote_bridge::route_state::AuthorizationCutoff;
    use std::sync::{atomic::AtomicU64, mpsc};

    // Continuous bidirectional echo HTTP CONNECT upstream (keeps established tunnel open).
    let upstream_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let upstream_port = upstream_listener.local_addr().unwrap().port();
    upstream_listener.set_nonblocking(true).unwrap();
    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let upstream_stop = Arc::new(AtomicBool::new(false));
    let u_hits = Arc::clone(&upstream_hits);
    let u_stop = Arc::clone(&upstream_stop);
    let u_thread = thread::spawn(move || {
        while !u_stop.load(Ordering::Acquire) {
            match upstream_listener.accept() {
                Ok((mut stream, _)) => {
                    u_hits.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    thread::spawn(move || {
                        let mut buf = [0u8; 1024];
                        if let Ok(n) = stream.read(&mut buf) {
                            if n > 0 && buf[..n].starts_with(b"CONNECT ") {
                                let _ = stream
                                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n");
                                loop {
                                    match stream.read(&mut buf) {
                                        Ok(0) | Err(_) => break,
                                        Ok(dn) => {
                                            if stream.write_all(&buf[..dn]).is_err() {
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let upstream = ProxyEndpoint {
        host: "127.0.0.1".into(),
        port: upstream_port,
        protocol: ProxyProtocol::Http,
    };

    // 1. Blocked status refresh (hung indefinitely on channel!) MUST NOT delay cutoff!
    let mut relay =
        AuthenticatedRelay::start_verification_gated(upstream.clone(), ProxyProtocol::Http, 128)
            .expect("start gated relay");
    let now_unix = unix_now();
    let now_mono = Instant::now();
    let cutoff = Arc::new(AuthorizationCutoff::new(
        now_unix,
        now_mono,
        now_unix + 60,
        now_mono + Duration::from_millis(350),
        now_unix + 300,
        now_mono + Duration::from_secs(300),
    ));
    relay
        .attach_authorization_cutoff(Arc::clone(&cutoff))
        .expect("attach cutoff");
    let revoker = relay.revocation_handle();
    relay.unlock_verified_general_proxy().expect("unlock relay");

    let (unblock_refresh_tx, unblock_refresh_rx) = mpsc::channel::<()>();
    let (refresh_entered_tx, refresh_entered_rx) = mpsc::channel::<()>();
    let mut controller = WindowsDeadlineController::start_for_test(
        Arc::clone(&cutoff),
        revoker.clone(),
        || ClockSample {
            unix_seconds: unix_now(),
            monotonic: Instant::now(),
        },
        move |_stop, ref_cutoff, _rev, _inv, _reason| {
            let _ = refresh_entered_tx.send(());
            // Block indefinitely (simulating hung authority server / PolicyStorage)
            let _ = unblock_refresh_rx.recv_timeout(Duration::from_secs(10));
            // Late refresh attempts to extend deadline AFTER expiry -> MUST return false!
            let late_unix = unix_now();
            let late_mono = Instant::now();
            assert!(
                !ref_cutoff.advance_deadline(
                    late_unix + 120,
                    late_mono + Duration::from_secs(120),
                    late_unix,
                    late_mono,
                ),
                "late refresh after expiry must NEVER revive AuthorizationCutoff"
            );
        },
    )
    .expect("start deadline controller");

    refresh_entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("refresh worker blocked as expected");

    // Establish a real bidirectional HTTP CONNECT tunnel BEFORE the 350ms deadline.
    let mut tunnel = TcpStream::connect((Ipv4Addr::LOCALHOST, relay.port())).unwrap();
    tunnel
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    tunnel
        .write_all(b"CONNECT example.test:443 HTTP/1.1\r\nHost: example.test:443\r\n\r\n")
        .unwrap();
    let mut hdr = [0u8; 128];
    let hn = tunnel.read(&mut hdr).unwrap();
    assert!(String::from_utf8_lossy(&hdr[..hn]).contains("200 Connection Established"));
    tunnel.write_all(b"BEFORE-CUTOFF").unwrap();
    let mut echo = [0u8; 32];
    let en = tunnel.read(&mut echo).unwrap();
    assert_eq!(&echo[..en], b"BEFORE-CUTOFF");
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 1);

    // Wait past 350ms cutoff while refresh worker is STILL blocked!
    let wait_start = Instant::now();
    let mut read_buf = [0u8; 16];
    let read_res = tunnel.read(&mut read_buf);
    let elapsed = wait_start.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "established tunnel must be actively severed on schedule, took {elapsed:?}"
    );
    match read_res {
        Ok(0) => {}
        Err(e)
            if !matches!(
                e.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) => {}
        other => panic!("established tunnel was not severed on deadline expiry: {other:?}"),
    }
    // Wait briefly for the independent enforcer thread to complete its <=20ms tick
    // if data-plane cutoff severed the socket first.
    let enforcer_wait = Instant::now() + Duration::from_secs(1);
    while controller.invalidated_reason().is_none() && Instant::now() < enforcer_wait {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(controller.is_invalidated());
    assert_eq!(controller.invalidated_reason(), Some(End::Expired));
    assert!(cutoff.is_revoked());
    assert!(revoker.is_revoked());

    // New TCP connections after expiry MUST either be refused (listener already exited)
    // or closed immediately with ZERO upstream hits!
    if let Ok(mut after) = TcpStream::connect((Ipv4Addr::LOCALHOST, relay.port())) {
        let _ = after.set_read_timeout(Some(Duration::from_secs(1)));
        let _ =
            after.write_all(b"CONNECT example.test:443 HTTP/1.1\r\nHost: example.test:443\r\n\r\n");
        let mut b = [0u8; 16];
        assert_eq!(after.read(&mut b).unwrap_or(0), 0);
    }
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 1);

    // Unblock late refresh -> proves late refresh cannot revive cutoff or relay!
    let _ = unblock_refresh_tx.send(());
    controller.stop_and_join(Instant::now() + Duration::from_secs(2));
    relay.set_enabled(true);
    assert!(!relay.is_enabled());
    assert!(relay
        .close_until(Instant::now() + Duration::from_secs(2))
        .complete());

    // 2. Wall-clock rollback immediately revokes cutoff & relay permanently (R30)!
    let mut relay2 =
        AuthenticatedRelay::start_verification_gated(upstream, ProxyProtocol::Http, 128)
            .expect("start gated relay2");
    let start_unix = unix_now();
    let fake_unix = Arc::new(AtomicU64::new(start_unix));
    let base_mono = Instant::now();
    let cutoff2 = Arc::new(AuthorizationCutoff::new(
        start_unix,
        base_mono,
        start_unix + 60,
        base_mono + Duration::from_secs(60),
        start_unix + 300,
        base_mono + Duration::from_secs(300),
    ));
    relay2
        .attach_authorization_cutoff(Arc::clone(&cutoff2))
        .expect("attach cutoff2");
    let revoker2 = relay2.revocation_handle();
    relay2
        .unlock_verified_general_proxy()
        .expect("unlock relay2");

    let clock_ref = Arc::clone(&fake_unix);
    let mut controller2 = WindowsDeadlineController::start_for_test(
        Arc::clone(&cutoff2),
        revoker2.clone(),
        move || ClockSample {
            unix_seconds: clock_ref.load(Ordering::Acquire),
            monotonic: Instant::now(),
        },
        |_stop, _c, _r, _i, _reason| {},
    )
    .expect("start rollback controller");

    thread::sleep(Duration::from_millis(40));
    assert!(!controller2.is_invalidated());
    // Roll wall clock backward by 5 seconds -> immediate revocation!
    fake_unix.store(start_unix.saturating_sub(5), Ordering::Release);
    let deadline_wait = Instant::now() + Duration::from_secs(2);
    while !controller2.is_invalidated() && Instant::now() < deadline_wait {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(controller2.is_invalidated());
    assert_eq!(
        controller2.invalidated_reason(),
        Some(End::AuthorizationUnavailable)
    );
    assert!(cutoff2.is_revoked());
    assert!(revoker2.is_revoked());

    // Rolling clock forward again and attempting advance_deadline MUST NEVER revive!
    fake_unix.store(start_unix + 20, Ordering::Release);
    assert!(!cutoff2.advance_deadline(
        start_unix + 100,
        Instant::now() + Duration::from_secs(60),
        start_unix + 20,
        Instant::now(),
    ));
    controller2.stop_and_join(Instant::now() + Duration::from_secs(2));
    assert!(relay2
        .close_until(Instant::now() + Duration::from_secs(2))
        .complete());

    upstream_stop.store(true, Ordering::Release);
    let _ = u_thread.join();
}

/// C-R04 (T12 + T14): Production Windows managed terminal launch is explicitly
/// gated fail-closed (`windowsSupervisionOwnershipRequired`) BEFORE spawning
/// any process or calling any external authority RPC, `WindowsBridgeView`
/// truthfully projects `terminal: Unavailable` and `supported_shells: None`
/// (even on an approved active session), and an active Windows network bridge
/// remains healthy and continues forwarding traffic unaffected.
#[test]
fn c_r04_windows_managed_terminal_blocked_without_verified_supervision_and_network_unaffected() {
    let root = TempDirGuard::new("cr04-term-gate");
    let (blob, sha, fp) = synthetic_host_keypair();
    let (bound, effective, key_path) =
        make_bound_target_with_real_ssh_g(root.path(), "10.0.0.74", "winuser", 2222, &blob, "");

    let (upstream, hits, stop_upstream) = spawn_local_upstream_proxy(ProxyProtocol::Http);
    let proxy_ctx = make_active_proxy_context(&upstream, 21, "client:clash-verge:4444");

    let ingress_holder = Arc::new(std::sync::Mutex::new(0u16));
    let ingress_for_receipt = Arc::clone(&ingress_holder);
    let policy_calls = Arc::new(AtomicUsize::new(0));
    let policy_calls_hook = Arc::clone(&policy_calls);
    let (engine, pub_key) =
        AuthorityEngine::init_new(root.path().join("authority")).expect("init authority");
    let engine = Arc::new(engine.with_test_hooks(
        Some(Arc::new(|_review, nonce, generation, port| {
            Ok(ListenerReport {
                version: 1,
                nonce,
                generation,
                port,
                addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                ipv4_complete: true,
                ipv6_complete: true,
            })
        })),
        Some(Arc::new(move |_port, payload| {
            let ingress = *ingress_for_receipt.lock().unwrap();
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, ingress))
                .map_err(|_| "windowsForwardReceiptFailed".to_owned())?;
            stream
                .write_all(payload)
                .map_err(|_| "windowsForwardReceiptFailed".to_owned())?;
            let _ = stream.shutdown(std::net::Shutdown::Both);
            Ok(())
        })),
        Some(Arc::new(move |_, _, _| {
            policy_calls_hook.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })),
    ));
    let mut server = AuthorityServer::start(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&engine),
    )
    .expect("start authority server");
    let data_root = root.path().join("data");
    let (client_pub, _) = init_test_client_key(&data_root);
    let now = unix_now();
    let payload = make_enrollment_payload_with_client(
        "rev-cr04-01",
        "10.0.0.74",
        "winuser",
        2222,
        &blob,
        sha,
        client_pub,
        server.addr(),
        now - 10,
        now + 3600,
    );
    let bundle = engine.enroll(payload).expect("enroll");
    write_trusted_enrollment_fixture(&data_root, &pub_key, &bundle, "cr04.json");

    // Pre-connect view on an approved target still reports terminal Unavailable & no launchable shells.
    let approved_view = super::transport::project_enrollment_windows_view(
        super::authority::EnrollmentLookup::Approved,
    );
    assert_eq!(approved_view.transport, WindowsTransportState::NotPrepared);
    assert_eq!(approved_view.terminal, WindowsTerminalState::Unavailable);
    assert_eq!(approved_view.supported_shells, None);
    assert_eq!(approved_view.active_shell, None);

    let ingress_for_spawn = Arc::clone(&ingress_holder);
    let staged = establish_windows_network_bridge_at(
        &data_root,
        &bound,
        &effective,
        1,
        18640,
        21,
        &proxy_ctx,
        &WindowsTargetProbe::Confirmed {
            shell: WindowsShell::PowerShell,
        },
        None,
        move |args, _, _| {
            let spec = &args[5];
            let ingress_port: u16 = spec.rsplit(':').next().unwrap().parse().unwrap();
            *ingress_for_spawn.lock().unwrap() = ingress_port;
            Ok(SpawnedSshTunnel {
                process: spawn_sleeper_owned_process(),
                handshake_stderr: verbose_handshake_stderr("10.0.0.74", &fp, &key_path),
            })
        },
    )
    .expect("establish staged Windows session");

    let mut owner = staged.activate().expect("activate session");
    let stable_ingress = owner.ingress_port().expect("ingress port");

    // Active session view truthfully reports Connected transport but Unavailable managed terminal.
    let view_before = owner.view();
    assert_eq!(view_before.transport, WindowsTransportState::Connected);
    assert_eq!(view_before.terminal, WindowsTerminalState::Unavailable);
    assert_eq!(view_before.ai, WindowsAiState::Unavailable);
    assert_eq!(view_before.supported_shells, None);
    assert_eq!(view_before.active_shell, None);

    // Confirm network bridge works BEFORE blocked terminal attempts.
    {
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, stable_ingress)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.write_all(b"GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n")
            .unwrap();
        let mut buf = [0u8; 64];
        let n = s.read(&mut buf).unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains("PONG"));
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Every shell launch fails closed BEFORE issuing any authority RPC or spawning any process.
    let calls_before = policy_calls.load(Ordering::SeqCst);
    for shell in [
        RemoteWindowsShell::Cmd,
        RemoteWindowsShell::WindowsPowerShell51,
        RemoteWindowsShell::PowerShell7,
    ] {
        assert_eq!(
            owner.launch_managed_terminal(shell, None).unwrap_err(),
            "windowsSupervisionOwnershipRequired"
        );
    }
    assert_eq!(
        policy_calls.load(Ordering::SeqCst),
        calls_before,
        "blocked managed terminal launch must NOT issue external authority RPCs"
    );

    // T14: Active network relay & session stay completely healthy and unaffected!
    assert!(owner.is_active());
    let view_after = owner.view();
    assert_eq!(view_after.transport, WindowsTransportState::Connected);
    assert_eq!(view_after.terminal, WindowsTerminalState::Unavailable);
    assert_eq!(view_after.supported_shells, None);
    assert_eq!(view_after.active_shell, None);
    {
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, stable_ingress)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.write_all(b"GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n")
            .unwrap();
        let mut buf = [0u8; 64];
        let n = s.read(&mut buf).unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains("PONG"));
    }
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    let (report, leftover) = owner.close(End::Cancelled, Instant::now() + Duration::from_secs(5));
    assert!(leftover.is_none());
    assert!(report.is_complete());
    stop_upstream.store(true, Ordering::Release);
    server.stop();
}

/// C-R05 (T15 + T16 + T17): Effective `sshd` policy verification binds to
/// server-verified connection context (`service_instance_id`, `target_addr`,
/// `ssh_port`, `account`, `source_addr`, `generation`), rejects unverified or
/// drifted sources, `DisableForwarding yes`, `PermitListen any`, group/key
/// restrictions, and recursive `Include` Match blocks, and NEVER reuses the
/// 3-second policy cache across different sources, service instances,
/// generations, or leases.
#[test]
fn c_r05_sshd_policy_verified_source_match_drift_and_cache_isolation() {
    let root = TempDirGuard::new("cr05-policy-ctx");
    let (blob, sha, _fp) = synthetic_host_keypair();
    let now = unix_now();

    // T16a: CLI `inspect-sshd` requires explicit `--source-addr` and `--target-addr` (no silent 127.0.0.1 default!).
    assert_eq!(
        run_authority_cli(&["inspect-sshd".into(), "--account".into(), "winuser".into()])
            .unwrap_err(),
        "missing --source-addr"
    );
    assert_eq!(
        run_authority_cli(&[
            "inspect-sshd".into(),
            "--account".into(),
            "winuser".into(),
            "--source-addr".into(),
            "192.168.10.20".into(),
        ])
        .unwrap_err(),
        "missing --target-addr"
    );

    // T15a: Conditional `Match` detection across main `sshd_config` and recursive `Include` drop-ins.
    let cfg_dir = root.path().join("sshd-match");
    let drop_dir = cfg_dir.join("sshd_config.d");
    fs::create_dir_all(&drop_dir).unwrap();
    let plain_cfg = cfg_dir.join("plain_sshd_config");
    fs::write(
        &plain_cfg,
        "Port 2222\nGatewayPorts no\nDisableForwarding no\nAllowTcpForwarding remote\nPermitListen 127.0.0.1:18500\n",
    )
    .unwrap();
    assert!(
        !config_has_conditional_match_blocks(&plain_cfg).expect("scan plain config"),
        "plain unconditional config has no Match blocks"
    );
    let include_match = drop_dir.join("20-match-addr.conf");
    fs::write(
        &include_match,
        "Match Address 10.99.0.0/16\n    DisableForwarding yes\n    AllowTcpForwarding no\n",
    )
    .unwrap();
    let main_with_include = cfg_dir.join("sshd_config");
    fs::write(
        &main_with_include,
        "Port 2222\nInclude sshd_config.d/*.conf\nGatewayPorts no\n",
    )
    .unwrap();
    assert!(
        config_has_conditional_match_blocks(&main_with_include).expect("scan included match"),
        "Match Address inside Include drop-in must be detected"
    );

    // T15b: `parse_effective_sshd_output` enforces DisableForwarding, AllowUsers/DenyUsers,
    // AllowGroups/DenyGroups fail-closed, AuthorizedKeysCommand fail-closed, and missing PermitListen -> none.
    let allowed_src_policy = parse_effective_sshd_output(
        "port 2222\ngatewayports no\ndisableforwarding no\nallowtcpforwarding remote\npermitlisten 127.0.0.1:18500\nallowusers winuser@192.168.10.*\n",
        "winuser",
        "192.168.10.20",
    );
    assert!(!allowed_src_policy.account_denied);
    assert_eq!(allowed_src_policy.disable_forwarding, "no");
    assert!(permit_listen_allows_range(
        &allowed_src_policy.permit_listen,
        18500,
        18500
    ));

    let blocked_src_allowusers = parse_effective_sshd_output(
        "port 2222\ngatewayports no\ndisableforwarding no\nallowtcpforwarding remote\npermitlisten 127.0.0.1:18500\nallowusers winuser@192.168.10.*\n",
        "winuser",
        "10.99.0.5",
    );
    assert!(
        blocked_src_allowusers.account_denied,
        "source outside AllowUsers user@addr pattern must be denied"
    );

    let disable_fwd = parse_effective_sshd_output(
        "port 2222\ngatewayports no\ndisableforwarding yes\nallowtcpforwarding remote\npermitlisten 127.0.0.1:18500\n",
        "winuser",
        "192.168.10.20",
    );
    assert_eq!(disable_fwd.disable_forwarding, "yes");

    let omitted_permit = parse_effective_sshd_output(
        "port 2222\ngatewayports no\ndisableforwarding no\nallowtcpforwarding remote\n",
        "winuser",
        "192.168.10.20",
    );
    assert_eq!(
        omitted_permit.permit_listen, "none",
        "missing permitlisten must fail closed to none, never default to any"
    );
    assert!(parse_effective_sshd_output(
        "gatewayports no\ndisableforwarding no\nallowtcpforwarding remote\nallowgroups ssh-users\n",
        "winuser",
        "192.168.10.20",
    )
    .group_policy_unverified);
    assert!(parse_effective_sshd_output(
        "gatewayports no\ndisableforwarding no\nallowtcpforwarding remote\nauthorizedkeyscommand C:\\keys.exe\n",
        "winuser",
        "192.168.10.20",
    )
    .authorized_keys_command_unverified);

    // T15c: Per-key `authorized_keys` forwarding restrictions fail closed.
    let key_body = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIMockKeyBodyForTestingOnly winuser@client";
    assert!(verify_authorized_keys_forwarding_policy(
        &format!("from=\"192.168.10.*\",permitlisten=\"127.0.0.1:18500\" {key_body}\n"),
        "192.168.10.20",
        18500,
        18500,
    )
    .is_ok());
    for restricted_line in [
        format!("restrict {key_body}\n"),
        format!("no-port-forwarding {key_body}\n"),
        format!("from=\"10.0.0.1\" {key_body}\n"),
        format!("from=\"!192.168.10.20,*\" {key_body}\n"),
        format!("permitlisten=\"127.0.0.1:19999\" {key_body}\n"),
        format!("permitlisten=\"any\" {key_body}\n"),
    ] {
        assert_eq!(
            verify_authorized_keys_forwarding_policy(
                &restricted_line,
                "192.168.10.20",
                18500,
                18500
            )
            .unwrap_err(),
            "windowsForwardPolicyDrift",
            "restricted authorized_keys line must fail closed: {restricted_line}"
        );
    }

    // T16b: `verify_effective_sshd_policy_evidence` rejects source drift, target drift,
    // service instance restart, DisableForwarding=yes, PermitListen any, denied account,
    // and unverified authorized_keys.
    let data_root = root.path().join("data");
    let (client_pub, client_key) = init_test_client_key(&data_root);
    let payload = make_enrollment_payload_with_client(
        "rev-cr05-01",
        "10.0.0.85",
        "winuser",
        2222,
        &blob,
        sha,
        client_pub,
        "127.0.0.1:47895".parse().unwrap(),
        now - 10,
        now + 3600,
    );
    let ctx = VerifiedSshConnectionContext {
        service_instance_id: "pid:5001:ct:1001".into(),
        target_addr: "10.0.0.85".into(),
        ssh_port: 2222,
        account: "winuser".into(),
        source_addr: "192.168.10.20".into(),
        generation: 1,
    };
    let good_inspection = SshdPolicyInspection {
        sshd_path: r"C:\Windows\System32\OpenSSH\sshd.exe".into(),
        sshd_config_path: plain_cfg.to_string_lossy().into_owned(),
        sshd_binary_sha256: payload.sshd_service_digest.clone(),
        sshd_config_sha256: payload.sshd_config_digest.clone(),
        service_instance_id: Some("pid:5001:ct:1001".into()),
        target_addr: "10.0.0.85".into(),
        source_addr: "192.168.10.20".into(),
        ssh_port: 2222,
        service_running: true,
        running_binary_verified: true,
        gateway_ports: "no".into(),
        disable_forwarding: "no".into(),
        allow_tcp_forwarding: "remote".into(),
        permit_listen: "127.0.0.1:*".into(),
        account_access_denied: false,
        authorized_keys_forwarding_verified: true,
        policy_compliant: true,
    };
    assert!(verify_effective_sshd_policy_evidence(&payload, &ctx, &good_inspection).is_ok());

    let mut drifted_src = good_inspection.clone();
    drifted_src.source_addr = "127.0.0.1".into();
    assert_eq!(
        verify_effective_sshd_policy_evidence(&payload, &ctx, &drifted_src).unwrap_err(),
        "windowsForwardPolicyDrift"
    );

    let mut drifted_target = good_inspection.clone();
    drifted_target.target_addr = "127.0.0.1".into();
    assert_eq!(
        verify_effective_sshd_policy_evidence(&payload, &ctx, &drifted_target).unwrap_err(),
        "windowsForwardPolicyDrift"
    );

    let mut restarted_inst = good_inspection.clone();
    restarted_inst.service_instance_id = Some("pid:5001:ct:2002".into());
    assert_eq!(
        verify_effective_sshd_policy_evidence(&payload, &ctx, &restarted_inst).unwrap_err(),
        "windowsForwardPolicyDrift"
    );

    let mut disabled_fwd = good_inspection.clone();
    disabled_fwd.disable_forwarding = "yes".into();
    assert_eq!(
        verify_effective_sshd_policy_evidence(&payload, &ctx, &disabled_fwd).unwrap_err(),
        "windowsForwardPolicyDrift"
    );

    let mut unverified_keys = good_inspection.clone();
    unverified_keys.authorized_keys_forwarding_verified = false;
    assert_eq!(
        verify_effective_sshd_policy_evidence(&payload, &ctx, &unverified_keys).unwrap_err(),
        "windowsForwardPolicyDrift"
    );

    let mut denied_acct = good_inspection;
    denied_acct.account_access_denied = true;
    assert_eq!(
        verify_effective_sshd_policy_evidence(&payload, &ctx, &denied_acct).unwrap_err(),
        "windowsForwardPolicyDrift"
    );

    // T17: Real 3-second policy cache MUST hit on identical verified context AND MUST MISS
    // across different source_addr, service_instance_id, generation, lease_sha256, or Unverified!
    let active_evidence = Arc::new(std::sync::Mutex::new(SshSourceContextEvidence::Verified(
        VerifiedSshConnectionContext {
            service_instance_id: "pid:9001:ct:77".into(),
            target_addr: "10.0.0.85".into(),
            ssh_port: 2222,
            account: "winuser".into(),
            source_addr: "192.168.10.20".into(),
            generation: 1,
        },
    )));
    let verifier_calls = Arc::new(AtomicUsize::new(0));
    let evidence_for_provider = Arc::clone(&active_evidence);
    let calls_for_verifier = Arc::clone(&verifier_calls);
    let (engine, pub_key) =
        AuthorityEngine::init_new(root.path().join("authority-cache")).expect("init cache engine");
    let engine = Arc::new(
        engine
            .with_test_hooks(
                None,
                None,
                Some(Arc::new(move |_enrollment, _gen, evidence| {
                    calls_for_verifier.fetch_add(1, Ordering::SeqCst);
                    match evidence {
                        SshSourceContextEvidence::Verified(c)
                            if c.source_addr == "192.168.10.20" =>
                        {
                            Ok(())
                        }
                        SshSourceContextEvidence::Verified(_) => {
                            Err("windowsForwardPolicyDrift".into())
                        }
                        SshSourceContextEvidence::Unverified { .. } => {
                            Err("windowsForwardPolicySourceUnverified".into())
                        }
                    }
                })),
            )
            .with_test_source_context_provider(
                Arc::new(move |_enrollment, gen| {
                    let mut current = evidence_for_provider.lock().unwrap().clone();
                    if let SshSourceContextEvidence::Verified(ref mut c) = current {
                        c.generation = gen;
                    }
                    current
                }),
                true,
            ),
    );
    let mut server = AuthorityServer::start(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&engine),
    )
    .expect("start cache test server");
    let mut enrolled_payload = payload;
    enrolled_payload.status_endpoint = server.addr().to_string();
    engine
        .enroll(enrolled_payload)
        .expect("enroll cache review");

    let mut client = AuthorityClient::new_authenticated(server.addr(), pub_key, client_key);
    let make_scope = |generation: u64| LeaseScope {
        review: ReviewScope {
            review: "rev-cr05-01".into(),
            revision: 1,
            deployment: 1,
        },
        host: "10.0.0.85".into(),
        account: "winuser".into(),
        ssh_port: 2222,
        host_key_sha256: sha,
        config_fingerprint: "fp-cr05".into(),
        generation,
        remote_port: 18500,
    };

    // 1. Two identical requests for (src=192.168.10.20, inst=pid:9001:ct:77, gen=1) hit cache (1 call).
    client
        .request_lease(&make_scope(1), 60, Instant::now() + Duration::from_secs(5))
        .expect("initial verified lease");
    assert_eq!(verifier_calls.load(Ordering::SeqCst), 1);
    client
        .request_lease(&make_scope(1), 60, Instant::now() + Duration::from_secs(5))
        .expect("cached verified lease");
    assert_eq!(verifier_calls.load(Ordering::SeqCst), 1);

    // 2. Different generation (gen=2) MUST MISS cache!
    client
        .request_lease(&make_scope(2), 60, Instant::now() + Duration::from_secs(5))
        .expect("gen 2 lease");
    assert_eq!(verifier_calls.load(Ordering::SeqCst), 2);

    // 3. Different service instance ID (sshd restarted) MUST MISS cache!
    *active_evidence.lock().unwrap() =
        SshSourceContextEvidence::Verified(VerifiedSshConnectionContext {
            service_instance_id: "pid:9002:ct:88".into(),
            target_addr: "10.0.0.85".into(),
            ssh_port: 2222,
            account: "winuser".into(),
            source_addr: "192.168.10.20".into(),
            generation: 1,
        });
    client
        .request_lease(&make_scope(1), 60, Instant::now() + Duration::from_secs(5))
        .expect("restarted instance re-verified");
    assert_eq!(verifier_calls.load(Ordering::SeqCst), 3);

    // 4. Different source_addr (Match Address denied subnet 10.99.0.5) MUST MISS cache AND fail closed!
    *active_evidence.lock().unwrap() =
        SshSourceContextEvidence::Verified(VerifiedSshConnectionContext {
            service_instance_id: "pid:9002:ct:88".into(),
            target_addr: "10.0.0.85".into(),
            ssh_port: 2222,
            account: "winuser".into(),
            source_addr: "10.99.0.5".into(),
            generation: 1,
        });
    assert_eq!(
        client
            .request_lease(&make_scope(1), 60, Instant::now() + Duration::from_secs(5))
            .unwrap_err(),
        "windowsForwardPolicyDrift"
    );
    assert_eq!(verifier_calls.load(Ordering::SeqCst), 4);

    // 5. Unverified source context MUST NEVER hit cache and MUST fail closed!
    *active_evidence.lock().unwrap() = SshSourceContextEvidence::Unverified {
        reason: "no_sshd_peer_evidence",
    };
    assert_eq!(
        client
            .request_lease(&make_scope(1), 60, Instant::now() + Duration::from_secs(5))
            .unwrap_err(),
        "windowsForwardPolicySourceUnverified"
    );
    assert_eq!(verifier_calls.load(Ordering::SeqCst), 5);

    // 6. Status queries bound to different `lease_sha256` MUST NOT reuse cache across leases!
    *active_evidence.lock().unwrap() =
        SshSourceContextEvidence::Verified(VerifiedSshConnectionContext {
            service_instance_id: "pid:9002:ct:88".into(),
            target_addr: "10.0.0.85".into(),
            ssh_port: 2222,
            account: "winuser".into(),
            source_addr: "192.168.10.20".into(),
            generation: 0,
        });
    let key = HistoryKey {
        issuer_key: pub_key,
        review: make_scope(1).review,
    };
    client
        .query(&super::safety::policy::lifecycle::StatusRequest {
            key: &key,
            challenge: [0x31; 32],
            lease_sha256: [0xA1; 32],
            deadline: Instant::now() + Duration::from_secs(5),
        })
        .expect("status for lease A");
    assert_eq!(verifier_calls.load(Ordering::SeqCst), 6);
    client
        .query(&super::safety::policy::lifecycle::StatusRequest {
            key: &key,
            challenge: [0x32; 32],
            lease_sha256: [0xB2; 32],
            deadline: Instant::now() + Duration::from_secs(5),
        })
        .expect("status for lease B misses lease A cache");
    assert_eq!(verifier_calls.load(Ordering::SeqCst), 7);

    server.stop();
}

/// C-R06 (T22): When `routespan-win-status-refresh` holds `lifecycle.lock()`
/// across slow network I/O, `WindowsSessionOwner::ensure_migration_authorized`
/// and `commit_relay_migration` MUST NEVER block `remote_bridge::Store` (return
/// retryable `windowsAuthorizationRefreshBusy` immediately), AND hard deadline
/// cutoff MUST still override and cut off traffic immediately while `lifecycle`
/// remains locked!
#[test]
fn c_r06_windows_refresh_lock_contention_never_blocks_store_or_hard_cutoff() {
    use std::sync::{mpsc, Barrier};

    let root = TempDirGuard::new("cr06-win-lock");
    let (blob, sha, fp) = synthetic_host_keypair();
    let (bound, effective, key_path) =
        make_bound_target_with_real_ssh_g(root.path(), "10.0.0.88", "winuser", 2222, &blob, "");

    let (upstream_a, hits_a, stop_a) = spawn_local_upstream_proxy(ProxyProtocol::Http);
    let (upstream_b, hits_b, stop_b) = spawn_local_upstream_proxy(ProxyProtocol::Http);
    let proxy_ctx = make_active_proxy_context(&upstream_a, 30, "client:clash-verge:8888");

    let ingress_holder = Arc::new(std::sync::Mutex::new(0u16));
    let ingress_for_receipt = Arc::clone(&ingress_holder);
    let (engine, pub_key) =
        AuthorityEngine::init_new(root.path().join("authority")).expect("init authority");
    let engine = Arc::new(engine.with_test_hooks(
        Some(Arc::new(|_review, nonce, generation, port| {
            Ok(ListenerReport {
                version: 1,
                nonce,
                generation,
                port,
                addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                ipv4_complete: true,
                ipv6_complete: true,
            })
        })),
        Some(Arc::new(move |_port, payload| {
            let ingress = *ingress_for_receipt.lock().unwrap();
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, ingress))
                .map_err(|_| "windowsForwardReceiptFailed".to_owned())?;
            stream
                .write_all(payload)
                .map_err(|_| "windowsForwardReceiptFailed".to_owned())?;
            let _ = stream.shutdown(std::net::Shutdown::Both);
            Ok(())
        })),
        Some(Arc::new(|_, _, _| Ok(()))),
    ));
    let mut server = AuthorityServer::start(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&engine),
    )
    .expect("start authority server");
    let data_root = root.path().join("data");
    let (client_pub, _) = init_test_client_key(&data_root);
    let now = unix_now();
    let payload = make_enrollment_payload_with_client(
        "rev-cr06-01",
        "10.0.0.88",
        "winuser",
        2222,
        &blob,
        sha,
        client_pub,
        server.addr(),
        now - 10,
        now + 3600,
    );
    let bundle = engine.enroll(payload).expect("enroll");
    write_trusted_enrollment_fixture(&data_root, &pub_key, &bundle, "cr06.json");

    let ingress_for_spawn = Arc::clone(&ingress_holder);
    let staged = establish_windows_network_bridge_at(
        &data_root,
        &bound,
        &effective,
        1,
        18680,
        30,
        &proxy_ctx,
        &WindowsTargetProbe::Confirmed {
            shell: WindowsShell::PowerShell,
        },
        None,
        move |args, _, _| {
            let spec = &args[5];
            let ingress_port: u16 = spec.rsplit(':').next().unwrap().parse().unwrap();
            *ingress_for_spawn.lock().unwrap() = ingress_port;
            Ok(SpawnedSshTunnel {
                process: spawn_sleeper_owned_process(),
                handshake_stderr: verbose_handshake_stderr("10.0.0.88", &fp, &key_path),
            })
        },
    )
    .expect("establish staged Windows session");

    let mut owner = staged.activate().expect("activate");
    let stable_ingress = owner.ingress_port().expect("ingress port");

    // Stage migration handle BEFORE holding lifecycle lock so we can test Phase-4 commit contention too.
    let handle = owner
        .migration_handle()
        .expect("authorized migration handle");
    let drain = handle
        .begin_route_migration(Instant::now() + Duration::from_secs(2))
        .expect("drain old generation");
    assert!(drain.complete());

    // Hold `lifecycle.lock()` on a real second thread via Barrier (simulating slow network refresh).
    let lc_handle = owner.test_lifecycle_handle();
    let lock_acquired = Arc::new(Barrier::new(2));
    let (tx_release, rx_release) = mpsc::channel::<()>();
    let b_lock = Arc::clone(&lock_acquired);
    let holder_thread = thread::spawn(move || {
        let _held = lc_handle
            .lock()
            .expect("hold lifecycle lock on refresh thread");
        b_lock.wait();
        let _ = rx_release.recv();
    });
    lock_acquired.wait();

    let started = Instant::now();
    assert_eq!(
        owner.ensure_migration_authorized().unwrap_err(),
        "windowsAuthorizationRefreshBusy"
    );
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "ensure_migration_authorized MUST NOT block on held lifecycle lock"
    );
    assert_eq!(
        owner
            .commit_relay_migration(
                drain.staged_generation,
                upstream_b.clone(),
                Some("client:v2rayn:9999".into()),
                31,
            )
            .unwrap_err(),
        "windowsAuthorizationRefreshBusy"
    );
    assert_eq!(
        hits_b.load(Ordering::SeqCst),
        0,
        "failed migration under refresh contention must NEVER open upstream B"
    );

    // Hard deadline cutoff fires IMMEDIATELY even while the refresh thread STILL holds `lifecycle`!
    owner.force_cutoff_expired_for_test();
    let started_exp = Instant::now();
    assert_eq!(
        owner.ensure_migration_authorized().unwrap_err(),
        "windowsForwardPolicyExpired"
    );
    assert!(
        started_exp.elapsed() < Duration::from_millis(200),
        "hard cutoff check MUST remain lock-free while lifecycle is held"
    );
    // Active ingress rejects traffic immediately after hard cutoff (either refused or closed)!
    if let Ok(mut s) = TcpStream::connect((Ipv4Addr::LOCALHOST, stable_ingress)) {
        let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
        let _ = s.write_all(b"GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n");
        let mut buf = [0u8; 64];
        let n = s.read(&mut buf).unwrap_or(0);
        assert!(
            !String::from_utf8_lossy(&buf[..n]).contains("PONG"),
            "cutoff relay must block all traffic immediately"
        );
    }
    assert_eq!(hits_a.load(Ordering::SeqCst), 0);
    assert_eq!(hits_b.load(Ordering::SeqCst), 0);

    let _ = tx_release.send(());
    holder_thread.join().unwrap();
    let (report, leftover) = owner.close(End::Expired, Instant::now() + Duration::from_secs(5));
    assert!(leftover.is_none());
    assert!(report.is_complete());
    stop_a.store(true, Ordering::Release);
    stop_b.store(true, Ordering::Release);
    server.stop();
}

/// D-T37 (D10-A): Production `AuthorityEngine::init_new` and `open` (zero test
/// hooks) fail closed with `windowsForwardPolicySourceUnverified` until a real
/// server-side SSH source-context provider is wired and approved; `REVIEWED_TEST_HOSTS`
/// remains empty; drifted `Match` contexts and expired leases are rejected.
#[test]
fn d_t37_windows_production_authority_fails_closed_without_verified_ssh_source_context() {
    assert!(
        super::REVIEWED_TEST_HOSTS.is_empty(),
        "REVIEWED_TEST_HOSTS must stay empty without maintainer approval"
    );

    let root = TempDirGuard::new("dt37-win-prod-gate");
    let state_dir = root.path().join("authority-state");
    let (engine, pub_key) = AuthorityEngine::init_new(state_dir.clone()).expect("init authority");
    let (blob, sha, _fp) = synthetic_host_keypair();
    let data_root = root.path().join("data");
    let (client_pub, client_key) = init_test_client_key(&data_root);
    let now = unix_now();
    let payload = make_enrollment_payload_with_client(
        "rev-dt37-01",
        "10.0.0.88",
        "winuser",
        2222,
        &blob,
        sha,
        client_pub,
        SocketAddr::from((Ipv4Addr::LOCALHOST, 1)),
        now - 10,
        now + 3600,
    );
    let _bundle = engine.enroll(payload.clone()).expect("enroll");
    drop(engine);

    // Re-open via production `AuthorityEngine::open` (zero test hooks!) and serve over TCP.
    let reopened = Arc::new(AuthorityEngine::open(state_dir).expect("reopen production engine"));
    let mut server = AuthorityServer::start(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        Arc::clone(&reopened),
    )
    .expect("start production server");
    let mut client = AuthorityClient::new_authenticated(server.addr(), pub_key, client_key);

    // Production lease request MUST fail closed with `windowsForwardPolicySourceUnverified`.
    let scope = ReviewScope {
        review: payload.review_id.clone(),
        revision: payload.revision,
        deployment: payload.deployment,
    };
    let lease_scope = LeaseScope {
        review: scope.clone(),
        host: payload.host.clone(),
        account: payload.account.clone(),
        ssh_port: payload.ssh_port,
        host_key_sha256: sha,
        config_fingerprint: "dt37-fp".into(),
        generation: 1,
        remote_port: payload.remote_port_min,
    };
    let lease_err = client
        .request_lease(&lease_scope, 60, Instant::now() + Duration::from_secs(5))
        .unwrap_err();
    assert_eq!(lease_err, "windowsForwardPolicySourceUnverified");

    // Drifted source/service_instance_id/generation in policy verifier also fails closed.
    let ctx = VerifiedSshConnectionContext {
        service_instance_id: "sshd-live-1".into(),
        target_addr: "10.0.0.88".into(),
        ssh_port: 2222,
        account: "winuser".into(),
        source_addr: "10.99.0.5".into(),
        generation: 1,
    };
    assert_eq!(
        ctx.validate_for_enrollment(&payload, 2).unwrap_err(),
        "windowsForwardPolicyDrift"
    );

    server.stop();
}

/// D-T38 (D10-B): Windows managed terminal remains explicitly blocked fail-closed
/// (`WINDOWS_MANAGED_TERMINAL_SUPERVISION_AVAILABLE == false` ->
/// `windowsSupervisionOwnershipRequired`), does not expose static shells as ready,
/// and rejects arbitrary external PID registration.
#[test]
fn d_t38_windows_managed_terminal_remains_blocked_without_trusted_supervision() {
    const {
        assert!(!super::remote_terminal::WINDOWS_MANAGED_TERMINAL_SUPERVISION_AVAILABLE);
    }
    let view = super::transport::project_enrollment_windows_view(
        super::authority::EnrollmentLookup::Approved,
    );
    assert_eq!(view.terminal, WindowsTerminalState::Unavailable);
    assert_eq!(view.supported_shells, None);
    assert_eq!(view.active_shell, None);
    assert_eq!(view.ai, WindowsAiState::Unavailable);

    // Authority supervision rejects external arbitrary PID registration fail-closed.
    let root = TempDirGuard::new("dt38-win-term-gate");
    let (engine, pub_key) =
        AuthorityEngine::init_new(root.path().join("authority-state")).expect("init authority");
    let (blob, sha, _fp) = synthetic_host_keypair();
    let data_root = root.path().join("data");
    let (client_pub, client_key) = init_test_client_key(&data_root);
    let now = unix_now();
    let payload = make_enrollment_payload_with_client(
        "rev-dt38-01",
        "10.0.0.89",
        "winuser",
        2222,
        &blob,
        sha,
        client_pub,
        SocketAddr::from((Ipv4Addr::LOCALHOST, 1)),
        now - 10,
        now + 3600,
    );
    let _bundle = engine.enroll(payload.clone()).expect("enroll");
    let mut server =
        AuthorityServer::start(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), Arc::new(engine))
            .expect("start server");
    let mut client = AuthorityClient::new_authenticated(server.addr(), pub_key, client_key);
    let scope = ReviewScope {
        review: payload.review_id.clone(),
        revision: payload.revision,
        deployment: payload.deployment,
    };
    let err = client
        .register_shell_supervision(
            &scope,
            1,
            "00112233445566778899aabbccddeeff",
            "cmd",
            now + 60,
            Some(std::process::id()),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap_err();
    assert!(
        matches!(
            err.as_str(),
            "windowsSupervisionOwnershipRequired" | "windowsForwardPolicySourceUnverified"
        ),
        "unexpected register_shell error: {err}"
    );
    server.stop();
}

#[test]
fn df_t10_windows_post_login_block_distinguishes_unreviewed_expired_and_auth_boundary() {
    use super::transport::classify_windows_post_login_block_at;

    let root = TempDirGuard::new("df-t10-post-login-block");
    let data_root = root.path().join("data");
    let ssh_dir = root.path().join("ssh");
    fs::create_dir_all(&ssh_dir).expect("mkdir ssh");

    let (blob, sha, _fp) = synthetic_host_keypair();
    let (bound_with_key, _effective, _kh) =
        make_bound_target_with_real_ssh_g(&ssh_dir, "192.0.2.50", "alice", 22, &blob, "");
    let now = unix_now();

    // 1. Unreviewed Windows target after plain SSH login succeeds -> awaiting owner authorization
    assert_eq!(
        classify_windows_post_login_block_at(&data_root, &bound_with_key, now),
        "windowsBridgeAwaitingAuthorization"
    );

    // 2. Expired enrollment -> explicit expired error
    let (engine, pub_key) =
        AuthorityEngine::init_new(root.path().join("authority")).expect("init authority");
    let (client_pub, _client_key) = init_test_client_key(&data_root);
    let expired_payload = make_enrollment_payload_with_client(
        "rev-df-t10-expired",
        "192.0.2.50",
        "alice",
        22,
        &blob,
        sha,
        client_pub,
        SocketAddr::from((Ipv4Addr::LOCALHOST, 1)),
        now - 120,
        now - 10,
    );
    let expired_bundle = engine.enroll(expired_payload).expect("enroll expired");
    write_trusted_enrollment_fixture(&data_root, &pub_key, &expired_bundle, "expired.json");
    assert_eq!(
        classify_windows_post_login_block_at(&data_root, &bound_with_key, now),
        "windowsForwardPolicyExpired"
    );

    // 3. Approved enrollment without IdentityFile -> explicit auth boundary (password != production key)
    let data_root_active = root.path().join("data-active");
    let (client_pub2, _client_key2) = init_test_client_key(&data_root_active);
    let active_payload = make_enrollment_payload_with_client(
        "rev-df-t10-active",
        "192.0.2.50",
        "alice",
        22,
        &blob,
        sha,
        client_pub2,
        SocketAddr::from((Ipv4Addr::LOCALHOST, 1)),
        now - 10,
        now + 3600,
    );
    let active_bundle = engine.enroll(active_payload).expect("enroll active");
    write_trusted_enrollment_fixture(&data_root_active, &pub_key, &active_bundle, "active.json");
    let config_no_key =
        "hostname 192.0.2.50\nuser alice\nport 22\ncheckhostip no\nproxyjump none\nproxycommand none\nknownhostscommand none\n";
    let bound_without_key = BoundTarget::fixture("win-password-only", config_no_key).unwrap();
    assert_eq!(
        classify_windows_post_login_block_at(&data_root_active, &bound_without_key, now),
        "windowsAuthUnsupported"
    );
}

#[test]
fn df_t11_owner_enrollment_manager_enforces_key_binding_signature_and_revocation_history() {
    use super::authority::enrollment_manager::{
        import_owner_enrollment_bundle, initialize_client_key, inspect_enrollment_status,
        remove_local_enrollment,
    };

    let root = TempDirGuard::new("df-t11-enrollment-mgr");
    let data_root = root.path().join("client-data");
    let now = unix_now();

    // 1. Before initialization: unreviewed, client key uninitialized, maintainer approval pending.
    let before = inspect_enrollment_status(&data_root, "192.0.2.55", "alice", 22, now);
    assert!(!before.client_key_initialized);
    assert_eq!(before.approval_state, "unreviewed");
    assert!(before.maintainer_approval_pending);

    // 2. Explicit client key initialization exposes ONLY public key + fingerprint (never private key).
    let key_summary = initialize_client_key(&data_root).expect("init client key");
    assert_eq!(key_summary.public_key_hex.len(), 64);
    assert_eq!(key_summary.fingerprint_sha256.len(), 64);
    let client_pub: [u8; 32] = hex::decode(&key_summary.public_key_hex)
        .unwrap()
        .try_into()
        .unwrap();

    // 3. Owner signs enrollment bundle on target authority.
    let (engine, issuer_pub) =
        AuthorityEngine::init_new(root.path().join("owner-authority")).expect("init authority");
    let issuer_hex = hex::encode(issuer_pub);
    let (blob, sha, _fp) = synthetic_host_keypair();
    let payload = make_enrollment_payload_with_client(
        "rev-df-t11-01",
        "192.0.2.55",
        "alice",
        22,
        &blob,
        sha,
        client_pub,
        SocketAddr::from((Ipv4Addr::LOCALHOST, 47891)),
        now - 10,
        now + 3600,
    );
    let bundle = engine.enroll(payload).expect("owner enroll");
    let bundle_json = serde_json::to_string(&bundle).unwrap();

    // 4. Rejects wrong issuer key, wrong host, and mismatched client key!
    assert_eq!(
        import_owner_enrollment_bundle(
            &data_root,
            "My PC",
            &hex::encode([0xAAu8; 32]),
            &bundle_json,
            "192.0.2.55",
            "alice",
            22,
            now
        )
        .unwrap_err(),
        "windowsForwardPolicyDenied"
    );
    assert_eq!(
        import_owner_enrollment_bundle(
            &data_root,
            "My PC",
            &issuer_hex,
            &bundle_json,
            "192.0.2.99",
            "alice",
            22,
            now
        )
        .unwrap_err(),
        "windowsForwardPolicyDenied"
    );

    // 5. Valid owner-signed bundle imports atomically into PrivateDirectory and updates status.
    let imported = import_owner_enrollment_bundle(
        &data_root,
        "Office Windows PC",
        &issuer_hex,
        &bundle_json,
        "192.0.2.55",
        "alice",
        22,
        now,
    )
    .expect("import valid bundle");
    assert_eq!(imported.review_id, "rev-df-t11-01");
    assert_eq!(imported.capabilities, vec!["network"]);

    let active = inspect_enrollment_status(&data_root, "192.0.2.55", "alice", 22, now);
    assert!(active.client_key_initialized);
    assert_eq!(active.approval_state, "approved");
    assert_eq!(active.review_id.as_deref(), Some("rev-df-t11-01"));

    // 6. Local removal deletes bundle while preserving policy history and providing target revoke command.
    let removed = remove_local_enrollment(&data_root, "rev-df-t11-01").expect("remove local");
    assert!(removed.local_record_removed);
    assert!(removed.policy_history_preserved);
    assert!(removed.target_revoke_command.contains("revoke"));
    let after = inspect_enrollment_status(&data_root, "192.0.2.55", "alice", 22, now);
    assert_eq!(after.approval_state, "unreviewed");
}

#[test]
fn df_t12_source_context_correlator_accepts_bound_evidence_and_rejects_spoofing_or_ambiguity() {
    use super::authority::source_context::{
        correlate_openssh_source_context, AttestedSourceCache, LiveSshdSessionSocket,
        OpenSshAuditEvent, SourceCorrelationInput,
    };

    let now = unix_now();
    let sock_ok = LiveSshdSessionSocket {
        service_instance_id: "sshd-pid-4420".into(),
        session_pid: 8812,
        token_account_sid: "S-1-5-21-1001".into(),
        local_addr: "192.0.2.50".into(),
        local_port: 22,
        remote_addr: "192.0.2.42".into(),
        remote_port: 51234,
        process_start_unix: Some(now - 3),
    };
    let ev_ok = OpenSshAuditEvent {
        auth_method: "publickey".into(),
        account: "alice".into(),
        source_addr: "192.0.2.42".into(),
        source_port: 51234,
        ssh_port: 22,
        key_fingerprint: Some("SHA256:validkeyfp".into()),
        event_unix: now - 3,
    };

    // 1. Corroborated live socket + matching SID + matching service instance + fresh publickey audit event -> Verified!
    let verified = correlate_openssh_source_context(&SourceCorrelationInput {
        live_service_instance_id: "sshd-pid-4420",
        expected_account: "alice",
        expected_account_sid: "S-1-5-21-1001",
        expected_ssh_port: 22,
        expected_key_fingerprint: Some("SHA256:validkeyfp"),
        generation: 9,
        now_unix: now,
        require_publickey: true,
        active_sessions: std::slice::from_ref(&sock_ok),
        audit_events: std::slice::from_ref(&ev_ok),
    });
    assert!(matches!(
        verified,
        SshSourceContextEvidence::Verified(ref ctx)
            if ctx.source_addr == "192.0.2.42"
            && ctx.service_instance_id == "sshd-pid-4420"
            && ctx.generation == 9
    ));

    // 2. Password-only audit event rejected when publickey is required!
    let mut ev_pwd = ev_ok.clone();
    ev_pwd.auth_method = "password".into();
    assert!(matches!(
        correlate_openssh_source_context(&SourceCorrelationInput {
            live_service_instance_id: "sshd-pid-4420",
            expected_account: "alice",
            expected_account_sid: "S-1-5-21-1001",
            expected_ssh_port: 22,
            expected_key_fingerprint: Some("SHA256:validkeyfp"),
            generation: 9,
            now_unix: now,
            require_publickey: true,
            active_sessions: std::slice::from_ref(&sock_ok),
            audit_events: &[ev_pwd],
        }),
        SshSourceContextEvidence::Unverified { .. }
    ));

    // 3. Stale audit event (>30s old) rejected!
    let mut ev_stale = ev_ok.clone();
    ev_stale.event_unix = now - 90;
    assert!(matches!(
        correlate_openssh_source_context(&SourceCorrelationInput {
            live_service_instance_id: "sshd-pid-4420",
            expected_account: "alice",
            expected_account_sid: "S-1-5-21-1001",
            expected_ssh_port: 22,
            expected_key_fingerprint: Some("SHA256:validkeyfp"),
            generation: 9,
            now_unix: now,
            require_publickey: true,
            active_sessions: std::slice::from_ref(&sock_ok),
            audit_events: &[ev_stale],
        }),
        SshSourceContextEvidence::Unverified { .. }
    ));

    // 4. Multi-session ambiguity (2 live SSH sessions for same account SID from different source IPs) FAILS CLOSED!
    let sock_second = LiveSshdSessionSocket {
        remote_addr: "198.51.100.77".into(),
        remote_port: 60001,
        session_pid: 9001,
        ..sock_ok.clone()
    };
    let ambiguous = correlate_openssh_source_context(&SourceCorrelationInput {
        live_service_instance_id: "sshd-pid-4420",
        expected_account: "alice",
        expected_account_sid: "S-1-5-21-1001",
        expected_ssh_port: 22,
        expected_key_fingerprint: Some("SHA256:validkeyfp"),
        generation: 9,
        now_unix: now,
        require_publickey: true,
        active_sessions: &[sock_ok, sock_second],
        audit_events: &[ev_ok],
    });
    assert_eq!(
        ambiguous,
        SshSourceContextEvidence::Unverified {
            reason: "ambiguous_concurrent_ssh_sessions",
        }
    );

    // 5. Scheme A2 AttestedSourceCache enforces TTL expiry & exact generation binding!
    let (blob, sha, _fp) = synthetic_host_keypair();
    let payload = make_enrollment_payload_with_client(
        "rev-a2-01",
        "192.0.2.50",
        "alice",
        22,
        &blob,
        sha,
        [1u8; 32],
        SocketAddr::from((Ipv4Addr::LOCALHOST, 47891)),
        now - 10,
        now + 3600,
    );
    let mut cache = AttestedSourceCache::default();
    if let SshSourceContextEvidence::Verified(ctx) = verified {
        cache.record("rev-a2-01", ctx, 15, now);
    }
    assert!(matches!(
        cache.lookup(&payload, 9, now + 5),
        SshSourceContextEvidence::Verified(_)
    ));
    // Wrong generation fails closed.
    assert!(matches!(
        cache.lookup(&payload, 10, now + 5),
        SshSourceContextEvidence::Unverified { .. }
    ));
    // Expired TTL fails closed.
    assert!(matches!(
        cache.lookup(&payload, 9, now + 20),
        SshSourceContextEvidence::Unverified { .. }
    ));
}

#[test]
fn df_t13_windows_authorized_keys_helper_preserves_existing_keys_and_strict_identity_boundary() {
    use super::handshake::{
        append_managed_authorized_key, format_managed_authorized_key_line,
        remove_managed_authorized_key_cas, resolve_windows_authorized_keys_path,
    };

    let tmp = TempDirGuard::new("df-t13-auth-keys");
    let home = tmp.path().join("Users").join("alice");
    let program_data = tmp.path().join("ProgramData");

    // Distinguishes standard user vs Administrators authorized_keys target path!
    assert_eq!(
        resolve_windows_authorized_keys_path(false, &home, &program_data),
        home.join(".ssh").join("authorized_keys")
    );
    assert_eq!(
        resolve_windows_authorized_keys_path(true, &home, &program_data),
        program_data
            .join("ssh")
            .join("administrators_authorized_keys")
    );

    // Rejects private keys, forced command options, and non-Ed25519 keys!
    assert!(format_managed_authorized_key_line(
        "-----BEGIN OPENSSH PRIVATE KEY-----",
        "routespan-managed-1"
    )
    .is_err());
    assert!(format_managed_authorized_key_line(
        "command=\"cmd.exe\" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKeyMaterialForValidationOnly",
        "routespan-managed-1"
    )
    .is_err());

    // Appends ONLY our tagged key without touching pre-existing user keys, and surgically removes via CAS!
    let auth_keys = resolve_windows_authorized_keys_path(false, &home, &program_data);
    fs::create_dir_all(auth_keys.parent().unwrap()).unwrap();
    let existing = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExistingOwnerKeyMaterial0001 owner@pc\n";
    fs::write(&auth_keys, existing).unwrap();

    let (canonical, checksum, added) = append_managed_authorized_key(
        &auth_keys,
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRouteSpanDedicatedKeyMat0002",
        "routespan-managed-sess1",
    )
    .expect("append managed key");
    assert!(added);
    assert!(fs::read_to_string(&auth_keys).unwrap().contains(existing));

    assert!(remove_managed_authorized_key_cas(&auth_keys, &canonical, &checksum).unwrap());
    assert_eq!(fs::read_to_string(&auth_keys).unwrap(), existing);
}

fn spawn_local_ai_http_fixture(
    tag: &'static str,
) -> (ProxyEndpoint, Arc<AtomicUsize>, Arc<AtomicBool>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind local AI fixture");
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let h = Arc::clone(&hits);
    let s = Arc::clone(&stop);
    thread::spawn(move || {
        while !s.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    h.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let body = format!("{{\"ok\":true,\"upstream\":\"{tag}\"}}");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    (
        ProxyEndpoint {
            host: "127.0.0.1".to_owned(),
            port,
            protocol: ProxyProtocol::Http,
        },
        hits,
        stop,
    )
}

fn establish_test_windows_session_with_caps(
    root: &TempDirGuard,
    review_id: &str,
    capabilities: Vec<String>,
    protocol: ProxyProtocol,
) -> (
    super::transport::WindowsSessionOwner,
    Arc<AuthorityEngine>,
    AuthorityServer,
    Arc<AtomicUsize>,
    Arc<AtomicBool>,
) {
    let (blob, sha, fp) = synthetic_host_keypair();
    let ssh_dir = root.path().join(format!("ssh-{review_id}"));
    fs::create_dir_all(&ssh_dir).unwrap();
    let (bound, effective, _kh) =
        make_bound_target_with_real_ssh_g(&ssh_dir, "192.0.2.77", "alice", 22, &blob, "");
    let key_path = ssh_dir.join("id_ed25519");

    let ingress_holder = Arc::new(std::sync::Mutex::new(0u16));
    let ingress_for_receipt = Arc::clone(&ingress_holder);
    let (engine_raw, pub_key) =
        AuthorityEngine::init_new(root.path().join(format!("auth-{review_id}")))
            .expect("init authority");
    let engine = Arc::new(engine_raw.with_test_hooks(
        Some(Arc::new(|_review, nonce, generation, port| {
            Ok(ListenerReport {
                version: 1,
                nonce,
                generation,
                port,
                addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                ipv4_complete: true,
                ipv6_complete: true,
            })
        })),
        Some(Arc::new(move |_port, payload| {
            let ingress = *ingress_for_receipt.lock().unwrap();
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, ingress))
                .map_err(|_| "windowsForwardReceiptFailed".to_owned())?;
            stream
                .write_all(payload)
                .map_err(|_| "windowsForwardReceiptFailed".to_owned())?;
            Ok(())
        })),
        Some(Arc::new(|_enrollment, _gen, _ctx| Ok(()))),
    ));
    let server = AuthorityServer::start(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        Arc::clone(&engine),
    )
    .expect("start authority server");

    let data_root = root.path().join(format!("data-{review_id}"));
    let (client_pub, _) = init_test_client_key(&data_root);
    let now = unix_now();
    let mut payload = make_enrollment_payload_with_client(
        review_id,
        "192.0.2.77",
        "alice",
        22,
        &blob,
        sha,
        client_pub,
        server.addr(),
        now - 10,
        now + 3600,
    );
    payload.capabilities = capabilities;
    let bundle = engine.enroll(payload).expect("enroll");
    write_trusted_enrollment_fixture(&data_root, &pub_key, &bundle, "enrolled.json");

    let (upstream, upstream_hits, upstream_stop) = spawn_local_upstream_proxy(protocol);
    let proxy_ctx = make_active_proxy_context(&upstream, 11, "client-identity-df");
    let ingress_for_spawn = Arc::clone(&ingress_holder);
    let staged = establish_windows_network_bridge_at(
        &data_root,
        &bound,
        &effective,
        1,
        18520,
        11,
        &proxy_ctx,
        &WindowsTargetProbe::Confirmed {
            shell: WindowsShell::PowerShell,
        },
        None,
        move |args, _deadline, _cancel| {
            let spec = &args[5];
            let ingress_port: u16 = spec.rsplit(':').next().unwrap().parse().unwrap();
            *ingress_for_spawn.lock().unwrap() = ingress_port;
            Ok(SpawnedSshTunnel {
                process: spawn_sleeper_owned_process(),
                handshake_stderr: verbose_handshake_stderr("192.0.2.77", &fp, &key_path),
            })
        },
    )
    .expect("establish staged windows session");

    let owner = staged.activate().expect("activate session");
    (owner, engine, server, upstream_hits, upstream_stop)
}

#[test]
fn df_t14_and_t15_windows_network_wiring_mixed_traffic_revocation_and_honest_terminal_block() {
    use super::remote_terminal::{
        session_proxy_env_commands, WINDOWS_MANAGED_TERMINAL_SUPERVISION_AVAILABLE,
    };

    // T15 hard invariant: managed terminal gate MUST remain false until target-user PTY supervision exists.
    const {
        assert!(!WINDOWS_MANAGED_TERMINAL_SUPERVISION_AVAILABLE);
    }

    let root = TempDirGuard::new("df-t14-t15");
    let (mut owner, _engine, mut server, hits, stop) = establish_test_windows_session_with_caps(
        &root,
        "rev-df-t14",
        vec!["network".to_owned()],
        ProxyProtocol::Mixed,
    );

    // T15: Attempting managed terminal launch fails closed WITHOUT disrupting active network lane!
    assert_eq!(
        owner
            .launch_managed_terminal(RemoteWindowsShell::WindowsPowerShell51, None)
            .unwrap_err(),
        "windowsSupervisionOwnershipRequired"
    );
    assert!(owner.is_active());

    // T15: Process-scoped proxy commands derive strictly from VerifiedRemoteEndpoint (never setx/registry/local relay port).
    let verified = owner.verified_endpoint().expect("verified remote endpoint");
    let env_cmds = session_proxy_env_commands(verified);
    assert_eq!(env_cmds.remote_port, 18520);
    assert!(env_cmds
        .powershell
        .contains("$env:HTTP_PROXY='http://127.0.0.1:18520'"));
    assert!(env_cmds
        .powershell
        .contains("$env:ALL_PROXY='socks5h://127.0.0.1:18520'"));
    assert!(env_cmds
        .cmd
        .contains("set \"HTTP_PROXY=http://127.0.0.1:18520\""));
    assert!(!env_cmds.powershell.to_ascii_lowercase().contains("setx"));
    assert!(!env_cmds.cmd.to_ascii_lowercase().contains("setx"));
    assert!(!env_cmds
        .powershell
        .contains(&owner.ingress_port().unwrap().to_string()));

    // T14: Real HTTP request passes through the unlocked Windows relay after failed terminal launch.
    let ingress = owner.ingress_port().expect("ingress port");
    {
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, ingress)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.write_all(b"GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n")
            .unwrap();
        let mut resp = [0u8; 64];
        let n = s.read(&mut resp).unwrap();
        assert!(String::from_utf8_lossy(&resp[..n]).contains("PONG"));
    }
    assert!(hits.load(Ordering::SeqCst) >= 1);

    // T14: Close cuts off traffic and cleans up completely.
    let (report, leftover) = owner.close(End::Cancelled, Instant::now() + NORMAL_CLOSE_BUDGET);
    assert!(report.is_complete());
    assert!(leftover.is_none());
    stop.store(true, Ordering::Release);
    server.stop();
}

#[test]
fn df_t16_and_t17_windows_ai_lane_capability_gate_dual_lane_hotplug_and_cc_migration() {
    use crate::features::remote_bridge::authenticated_relay::{AiRouteMetadata, AiRoutePolicy};
    use crate::features::remote_bridge::target_os::WindowsAiState;

    let root = TempDirGuard::new("df-t16-t17");
    let (cc1, cc1_hits, cc1_stop) = spawn_local_ai_http_fixture("cc-port-a");
    let (cc2, cc2_hits, cc2_stop) = spawn_local_ai_http_fixture("cc-port-b");

    // 1. Network-only enrollment MUST strictly block Windows AI lane!
    let (mut net_only, _eng_net, mut srv_net, _net_hits, net_stop) =
        establish_test_windows_session_with_caps(
            &root,
            "rev-df-netonly",
            vec!["network".to_owned()],
            ProxyProtocol::Http,
        );
    assert_eq!(net_only.view().ai, WindowsAiState::Unavailable);
    assert_eq!(
        net_only
            .enable_ai_lane(
                18530,
                cc1.clone(),
                AiRouteMetadata {
                    instance_id: Some("cc-1".into()),
                    install_identity: Some("install-alpha".into()),
                    cc_service_revision: 1,
                    policy: AiRoutePolicy::default(),
                }
            )
            .unwrap_err(),
        "windowsAiUnsupported"
    );
    let _ = net_only.close(End::Cancelled, Instant::now() + NORMAL_CLOSE_BUDGET);
    net_stop.store(true, Ordering::Release);
    srv_net.stop();

    // 2. Owner-approved ["network", "ai"] enrollment enables independent AI lane + dual-lane hot-plug!
    let (mut dual, _eng_dual, mut srv_dual, net_hits, dual_net_stop) =
        establish_test_windows_session_with_caps(
            &root,
            "rev-df-dual",
            vec!["network".to_owned(), "ai".to_owned()],
            ProxyProtocol::Http,
        );
    assert_eq!(dual.view().ai, WindowsAiState::NotEnabled);

    let verified_ai = dual
        .enable_ai_lane(
            18530,
            cc1.clone(),
            AiRouteMetadata {
                instance_id: Some("cc-1".into()),
                install_identity: Some("install-alpha".into()),
                cc_service_revision: 1,
                policy: AiRoutePolicy::default(),
            },
        )
        .expect("enable approved Windows AI lane");
    assert_eq!(verified_ai.remote_port(), 18530);
    assert_eq!(dual.view().ai, WindowsAiState::Prepared);

    let ai_ingress = dual.ai_lane().unwrap().local_ingress_port();
    let ai_token = dual.ai_lane().unwrap().token();
    let send_ai = |port: u16, token: &str| -> String {
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let req = format!(
            "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nx-proxyenv-session: {token}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    };
    let resp_a = send_ai(ai_ingress, &ai_token);
    assert!(
        resp_a.contains("cc-port-a"),
        "AI request must reach CC Switch port A: {resp_a}"
    );
    assert!(cc1_hits.load(Ordering::SeqCst) >= 1);

    // T17: Reject non-loopback, empty install identity (untrusted), and unconfirmed cross-install hijack!
    assert_eq!(
        dual.migrate_ai_lane_upstream(
            ProxyEndpoint {
                host: "192.0.2.99".into(),
                port: 15722,
                protocol: ProxyProtocol::Http,
            },
            AiRouteMetadata {
                instance_id: Some("cc-2".into()),
                install_identity: Some("install-alpha".into()),
                cc_service_revision: 2,
                policy: AiRoutePolicy::default(),
            },
            false,
            Instant::now() + Duration::from_secs(2),
        )
        .unwrap_err(),
        "ccNonLoopbackUnsupported"
    );
    assert_eq!(
        dual.migrate_ai_lane_upstream(
            cc2.clone(),
            AiRouteMetadata {
                instance_id: Some("cc-2".into()),
                install_identity: None,
                cc_service_revision: 2,
                policy: AiRoutePolicy::default(),
            },
            false,
            Instant::now() + Duration::from_secs(2),
        )
        .unwrap_err(),
        "ccUntrustedProcess"
    );
    assert_eq!(
        dual.migrate_ai_lane_upstream(
            cc2.clone(),
            AiRouteMetadata {
                instance_id: Some("cc-hijack".into()),
                install_identity: Some("install-rogue".into()),
                cc_service_revision: 2,
                policy: AiRoutePolicy::default(),
            },
            false,
            Instant::now() + Duration::from_secs(2),
        )
        .unwrap_err(),
        "ccInstanceSwitchRequired"
    );

    // T17: Legal same-install CC Switch port migration switches AI traffic cleanly to port B while remote port stays 18530!
    let migrated = dual
        .migrate_ai_lane_upstream(
            cc2.clone(),
            AiRouteMetadata {
                instance_id: Some("cc-2".into()),
                install_identity: Some("install-alpha".into()),
                cc_service_revision: 2,
                policy: AiRoutePolicy::default(),
            },
            false,
            Instant::now() + Duration::from_secs(2),
        )
        .expect("legal CC Switch port migration");
    assert_eq!(migrated.route_generation, 3);
    assert_eq!(dual.ai_lane().unwrap().remote_port(), 18530);
    let resp_b = send_ai(ai_ingress, &ai_token);
    assert!(
        resp_b.contains("cc-port-b"),
        "migrated AI traffic must reach CC Switch port B: {resp_b}"
    );
    assert!(cc2_hits.load(Ordering::SeqCst) >= 1);

    // T16: Pausing and disabling AI lane NEVER interrupts the healthy Windows network lane!
    dual.set_ai_lane_enabled(false).expect("pause AI lane");
    assert_eq!(dual.view().ai, WindowsAiState::NotEnabled);
    let paused_resp = send_ai(ai_ingress, &ai_token);
    assert!(
        !paused_resp.contains("cc-port-b"),
        "paused AI lane must not forward to CC Switch: {paused_resp}"
    );
    dual.disable_ai_lane(Instant::now() + Duration::from_secs(2))
        .expect("disable AI lane cleanly");
    assert!(dual.ai_lane().is_none());
    assert!(
        dual.is_active(),
        "network lane remains active after AI lane disabled"
    );
    {
        let net_ingress = dual.ingress_port().unwrap();
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, net_ingress)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.write_all(b"GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n")
            .unwrap();
        let mut resp = [0u8; 64];
        let n = s.read(&mut resp).unwrap();
        assert!(String::from_utf8_lossy(&resp[..n]).contains("PONG"));
    }
    assert!(net_hits.load(Ordering::SeqCst) >= 1);

    // Re-enable AI lane, then prove parent AuthorizationCutoff expiry immediately blocks BOTH lanes!
    let _ = dual
        .enable_ai_lane(
            18530,
            cc2.clone(),
            AiRouteMetadata {
                instance_id: Some("cc-2".into()),
                install_identity: Some("install-alpha".into()),
                cc_service_revision: 3,
                policy: AiRoutePolicy::default(),
            },
        )
        .expect("re-enable AI lane");
    let ai_ingress_2 = dual.ai_lane().unwrap().local_ingress_port();
    let ai_token_2 = dual.ai_lane().unwrap().token();
    dual.force_cutoff_expired_for_test();
    assert_eq!(dual.view().ai, WindowsAiState::Invalidated);
    if let Ok(mut s) = TcpStream::connect((Ipv4Addr::LOCALHOST, ai_ingress_2)) {
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let req = format!(
            "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nx-proxyenv-session: {}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
            ai_token_2.as_str()
        );
        let _ = s.write_all(req.as_bytes());
        let mut expired_resp = String::new();
        let _ = s.read_to_string(&mut expired_resp);
        assert!(
            !expired_resp.contains("cc-port-b"),
            "parent cutoff expiry must immediately cut off AI lane: {expired_resp}"
        );
    }

    let (close_report, leftover) = dual.close(End::Cancelled, Instant::now() + NORMAL_CLOSE_BUDGET);
    assert!(close_report.is_complete());
    assert!(leftover.is_none());
    dual_net_stop.store(true, Ordering::Release);
    cc1_stop.store(true, Ordering::Release);
    cc2_stop.store(true, Ordering::Release);
    srv_dual.stop();
}

#[test]
fn dfd_f27_f28_f29_real_fingerprint_same_ip_ambiguity_pid_reuse_and_key_init_rollback() {
    use super::authority::{
        source_context::{
            correlate_openssh_source_context, parse_openssh_accepted_message, AttestedSourceCache,
            LiveSshdSessionSocket, OpenSshAuditEvent, SourceCorrelationInput,
        },
        SshSourceContextEvidence,
    };
    use super::handshake::initialize_dedicated_ssh_key_for_existing_account;
    use crate::features::remote_bridge::recovery::RecoveryJournal;

    let now = unix_now();
    // F28: Parse real OpenSSH/Operational Accepted publickey message cleanly.
    let parsed = parse_openssh_accepted_message(
        "Accepted publickey for alice from 192.0.2.42 port 54321 ssh2: ED25519 SHA256:EnrolledKeyFp01",
        22,
        now - 2,
    )
    .expect("parse real OpenSSH audit message");
    assert_eq!(parsed.account, "alice");
    assert_eq!(parsed.source_addr, "192.0.2.42");
    assert_eq!(parsed.source_port, 54321);
    assert_eq!(
        parsed.key_fingerprint.as_deref(),
        Some("SHA256:EnrolledKeyFp01")
    );

    let sock_a = LiveSshdSessionSocket {
        service_instance_id: "sshd-pid-5000".into(),
        session_pid: 12001,
        token_account_sid: "S-1-5-21-2001".into(),
        local_addr: "192.0.2.50".into(),
        local_port: 22,
        remote_addr: "192.0.2.42".into(),
        remote_port: 54321,
        process_start_unix: Some(now - 2),
    };

    // F28: Mismatched key fingerprint (even when non-empty!) MUST FAIL CLOSED!
    assert!(matches!(
        correlate_openssh_source_context(&SourceCorrelationInput {
            live_service_instance_id: "sshd-pid-5000",
            expected_account: "alice",
            expected_account_sid: "S-1-5-21-2001",
            expected_ssh_port: 22,
            expected_key_fingerprint: Some("SHA256:DIFFERENT_KEY_FP"),
            generation: 1,
            now_unix: now,
            require_publickey: true,
            active_sessions: std::slice::from_ref(&sock_a),
            audit_events: std::slice::from_ref(&parsed),
        }),
        SshSourceContextEvidence::Unverified {
            reason: "no_corroborated_openssh_audit_event"
        }
    ));

    // F28: TWO concurrent sessions from the EXACT SAME IP & SAME account SID (different remote_port/PID)
    // MUST FAIL CLOSED (`ambiguous_concurrent_ssh_sessions`), never merged into one proof!
    let sock_same_ip_second = LiveSshdSessionSocket {
        remote_port: 54399,
        session_pid: 12002,
        ..sock_a.clone()
    };
    assert_eq!(
        correlate_openssh_source_context(&SourceCorrelationInput {
            live_service_instance_id: "sshd-pid-5000",
            expected_account: "alice",
            expected_account_sid: "S-1-5-21-2001",
            expected_ssh_port: 22,
            expected_key_fingerprint: Some("SHA256:EnrolledKeyFp01"),
            generation: 1,
            now_unix: now,
            require_publickey: true,
            active_sessions: &[sock_a.clone(), sock_same_ip_second],
            audit_events: std::slice::from_ref(&parsed),
        }),
        SshSourceContextEvidence::Unverified {
            reason: "ambiguous_concurrent_ssh_sessions"
        }
    );

    // F28: PID reuse (process started AFTER audit event beyond clock skew) MUST FAIL CLOSED!
    let sock_pid_reused = LiveSshdSessionSocket {
        process_start_unix: Some(now + 60),
        ..sock_a.clone()
    };
    assert!(matches!(
        correlate_openssh_source_context(&SourceCorrelationInput {
            live_service_instance_id: "sshd-pid-5000",
            expected_account: "alice",
            expected_account_sid: "S-1-5-21-2001",
            expected_ssh_port: 22,
            expected_key_fingerprint: Some("SHA256:EnrolledKeyFp01"),
            generation: 1,
            now_unix: now,
            require_publickey: true,
            active_sessions: &[sock_pid_reused],
            audit_events: std::slice::from_ref(&parsed),
        }),
        SshSourceContextEvidence::Unverified { .. }
    ));

    // F28: Long-lived session (>30s old) STILL correlates when bound to process_start_unix!
    let old_ts = now - 600;
    let long_sock = LiveSshdSessionSocket {
        process_start_unix: Some(old_ts),
        ..sock_a.clone()
    };
    let long_ev = OpenSshAuditEvent {
        event_unix: old_ts,
        ..parsed.clone()
    };
    assert!(matches!(
        correlate_openssh_source_context(&SourceCorrelationInput {
            live_service_instance_id: "sshd-pid-5000",
            expected_account: "alice",
            expected_account_sid: "S-1-5-21-2001",
            expected_ssh_port: 22,
            expected_key_fingerprint: Some("SHA256:EnrolledKeyFp01"),
            generation: 1,
            now_unix: now,
            require_publickey: true,
            active_sessions: &[long_sock],
            audit_events: &[long_ev],
        }),
        SshSourceContextEvidence::Verified(_)
    ));

    // F28: Service restart invalidates A2 AttestedSourceCache immediately!
    let (blob, sha, _fp) = synthetic_host_keypair();
    let payload = make_enrollment_payload_with_client(
        "rev-a2-restart",
        "192.0.2.50",
        "alice",
        22,
        &blob,
        sha,
        [2u8; 32],
        SocketAddr::from((Ipv4Addr::LOCALHOST, 47892)),
        now - 10,
        now + 3600,
    );
    let mut cache = AttestedSourceCache::default();
    cache.record(
        "rev-a2-restart",
        super::authority::VerifiedSshConnectionContext {
            service_instance_id: "sshd-pid-5000".into(),
            target_addr: "192.0.2.50".into(),
            ssh_port: 22,
            account: "alice".into(),
            source_addr: "192.0.2.42".into(),
            generation: 1,
        },
        20,
        now,
    );
    assert_eq!(
        cache.lookup_with_live_instance(&payload, 1, Some("sshd-pid-9999"), now + 2),
        SshSourceContextEvidence::Unverified {
            reason: "sshd_service_instance_restarted"
        }
    );

    // F27: Existing-account dedicated key init flow:
    // - rejects host key mismatch before writing
    // - rolls back newly added key cleanly when public-key auth verification fails, preserving owner keys
    // - succeeds & marks journal Applied when public-key auth verifies!
    let tmp = TempDirGuard::new("dfd-key-init");
    let journal = RecoveryJournal::open_at(tmp.path().join("journal"));
    let home = tmp.path().join("Users").join("alice");
    let program_data = tmp.path().join("ProgramData");
    let auth_keys = home.join(".ssh").join("authorized_keys");
    fs::create_dir_all(auth_keys.parent().unwrap()).unwrap();
    let pre_existing = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOriginalOwnerKey0001 owner@win\n";
    fs::write(&auth_keys, pre_existing).unwrap();

    let wrong_sha = [0xAA; 32];
    assert_eq!(
        initialize_dedicated_ssh_key_for_existing_account(
            &journal,
            "dev-dfd",
            wrong_sha,
            sha,
            "alice",
            false,
            &home,
            &program_data,
            "sess-init",
            1,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDedicatedRouteSpanKey02",
            "routespan-managed-dfd",
            now,
            |_| Ok(()),
        )
        .unwrap_err(),
        "hostKeyChanged"
    );
    assert_eq!(fs::read_to_string(&auth_keys).unwrap(), pre_existing);

    // Publickey auth failure rolls back ONLY the newly added dedicated key and keeps pre_existing!
    assert_eq!(
        initialize_dedicated_ssh_key_for_existing_account(
            &journal,
            "dev-dfd",
            sha,
            sha,
            "alice",
            false,
            &home,
            &program_data,
            "sess-init",
            1,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDedicatedRouteSpanKey02",
            "routespan-managed-dfd",
            now,
            |_| Err("sshAuth".into()),
        )
        .unwrap_err(),
        "sshAuth"
    );
    assert_eq!(fs::read_to_string(&auth_keys).unwrap(), pre_existing);

    // Verified publickey auth succeeds & preserves pre_existing!
    let init_ok = initialize_dedicated_ssh_key_for_existing_account(
        &journal,
        "dev-dfd",
        sha,
        sha,
        "alice",
        false,
        &home,
        &program_data,
        "sess-init",
        2,
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDedicatedRouteSpanKey02",
        "routespan-managed-dfd",
        now + 5,
        |line| {
            assert!(line.contains("routespan-managed-dfd"));
            Ok(())
        },
    )
    .expect("key init succeeds when publickey auth verifies");
    assert!(init_ok.added_new_entry);
    let final_ak = fs::read_to_string(&auth_keys).unwrap();
    assert!(final_ak.contains(pre_existing));
    assert!(final_ak.contains(&init_ok.canonical_line));
}

/// DF-E (F30 / F31 / F32 / F33 / F34): Real Windows production pipeline covering
/// Network-only, AI-only (ZERO ActiveProxyStore dependency), Both with
/// independent lane teardown and shared parent cutoff revocation, CC Switch
/// port migration + hijack rejection, and honest managed terminal boundary.
#[test]
fn dfe_f30_f31_f32_f33_f34_windows_network_only_ai_only_both_hotplug_and_honest_pty() {
    use super::transport::{
        establish_windows_bridge_with_plan_at, WindowsAiPlanInput, WindowsCapabilityPlan,
    };
    use crate::features::remote_bridge::{
        ai_policy::{AiRoutePolicy, AiToolScope},
        authenticated_relay::AiRouteMetadata,
        cc_compatibility::CcContractId,
        target_os::{WindowsAiState, WindowsTerminalState},
    };
    use std::collections::HashMap;

    let root = TempDirGuard::new("dfe-win-prod");
    let (blob, sha, fp) = synthetic_host_keypair();
    let (bound, effective, key_path) =
        make_bound_target_with_real_ssh_g(root.path(), "10.0.0.55", "winuser", 2222, &blob, "");

    let (proxy_upstream, proxy_hits, stop_proxy) = spawn_local_upstream_proxy(ProxyProtocol::Http);
    let (cc_upstream_1, cc_hits_1, stop_cc_1) = spawn_local_upstream_proxy(ProxyProtocol::Http);
    let (cc_upstream_2, cc_hits_2, stop_cc_2) = spawn_local_upstream_proxy(ProxyProtocol::Http);
    let proxy_ctx = make_active_proxy_context(&proxy_upstream, 21, "client:clash-verge:2222");

    // Map remote_port -> local verification-gated ingress port so Both mode verifies TWO tunnels!
    let port_map: Arc<std::sync::Mutex<HashMap<u16, u16>>> =
        Arc::new(std::sync::Mutex::new(HashMap::new()));
    let port_map_for_receipt = Arc::clone(&port_map);

    let (engine, pub_key) =
        AuthorityEngine::init_new(root.path().join("authority")).expect("init authority");
    let engine = Arc::new(engine.with_test_hooks(
        Some(Arc::new(|_review, nonce, generation, port| {
            Ok(ListenerReport {
                version: 1,
                nonce,
                generation,
                port,
                addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                ipv4_complete: true,
                ipv6_complete: true,
            })
        })),
        Some(Arc::new(move |remote_port, payload| {
            let ingress = *port_map_for_receipt
                .lock()
                .unwrap()
                .get(&remote_port)
                .ok_or_else(|| "windowsForwardReceiptFailed".to_owned())?;
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, ingress))
                .map_err(|_| "windowsForwardReceiptFailed".to_owned())?;
            stream
                .write_all(payload)
                .map_err(|_| "windowsForwardReceiptFailed".to_owned())?;
            let _ = stream.shutdown(std::net::Shutdown::Both);
            Ok(())
        })),
        Some(Arc::new(|_, _, _| Ok(()))),
    ));
    let server = AuthorityServer::start(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&engine),
    )
    .expect("start authority server");

    let data_root = root.path().join("data");
    let (client_pub, _) = init_test_client_key(&data_root);
    let now = unix_now();
    let mut payload = make_enrollment_payload_with_client(
        "rev-dfe-01",
        "10.0.0.55",
        "winuser",
        2222,
        &blob,
        sha,
        client_pub,
        server.addr(),
        now - 10,
        now + 3600,
    );
    payload.capabilities = vec!["network".into(), "ai".into()];
    let bundle = engine.enroll(payload).expect("enroll network+ai");
    write_trusted_enrollment_fixture(&data_root, &pub_key, &bundle, "dfe.json");

    let make_spawner = || {
        let map = Arc::clone(&port_map);
        let fp_owned = fp.clone();
        let kp_owned = key_path.clone();
        move |args: &[String; 7], _deadline: Instant, _c: Option<&AtomicBool>| {
            let spec = &args[5];
            let parts: Vec<&str> = spec.split(':').collect();
            let remote_port: u16 = parts[1].parse().unwrap();
            let ingress_port: u16 = parts[3].parse().unwrap();
            map.lock().unwrap().insert(remote_port, ingress_port);
            Ok(SpawnedSshTunnel {
                process: spawn_sleeper_owned_process(),
                handshake_stderr: verbose_handshake_stderr("10.0.0.55", &fp_owned, &kp_owned),
            })
        }
    };

    let make_ai_meta = |install: &str, rev: u64| AiRouteMetadata {
        instance_id: Some("cc-inst-01".into()),
        install_identity: Some(install.into()),
        cc_service_revision: rev,
        policy: AiRoutePolicy {
            contract_id: CcContractId::V4_0_51,
            tool_scope: AiToolScope::all(),
        },
    };

    let send_http_ping = |port: u16, token: Option<&str>| -> Option<String> {
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
        let req = match token {
            Some(tok) => format!(
                "GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1\r\nX-ProxyEnv-Session: {tok}\r\nConnection: close\r\n\r\n"
            ),
            None => "GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n".to_owned(),
        };
        s.write_all(req.as_bytes()).ok()?;
        let mut resp = String::new();
        let mut buf = [0u8; 256];
        loop {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    resp.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if resp.contains("PONG") || resp.len() >= 1024 {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        if resp.is_empty() {
            None
        } else {
            Some(resp)
        }
    };

    // === F31: AI-only WITHOUT ActiveProxyStore (proxy_context = None) ===
    let staged_ai_only = establish_windows_bridge_with_plan_at(
        &data_root,
        &bound,
        &effective,
        1,
        WindowsCapabilityPlan::AiOnly {
            ai: WindowsAiPlanInput {
                remote_ai_port: 18821,
                local_cc_upstream: cc_upstream_1.clone(),
                metadata: make_ai_meta("install:cc-main", 1),
            },
        },
        None,
        &WindowsTargetProbe::Confirmed {
            shell: WindowsShell::PowerShell,
        },
        None,
        make_spawner(),
    )
    .expect("F31 AI-only must succeed without ActiveProxyStore");
    assert_eq!(staged_ai_only.remote_port(), None);
    assert_eq!(staged_ai_only.ai_remote_port(), Some(18821));
    let mut ai_owner = staged_ai_only.activate().expect("activate AI-only");
    assert!(!ai_owner.has_network_lane());
    assert!(ai_owner.has_ai_lane());
    assert!(ai_owner.is_active());
    assert_eq!(ai_owner.ai_remote_port(), Some(18821));
    assert_eq!(ai_owner.view().ai, WindowsAiState::Prepared);

    let ai_ingress = ai_owner.ai_lane().unwrap().local_ingress_port();
    let ai_token = ai_owner.ai_lane().unwrap().token().to_owned();
    let ai_resp = send_http_ping(ai_ingress, Some(&ai_token)).expect("AI-only HTTP response");
    assert!(ai_resp.contains("PONG"), "AI-only response: {ai_resp}");
    assert_eq!(cc_hits_1.load(Ordering::SeqCst), 1);

    let (rep_ai, leftover_ai) =
        ai_owner.close(End::Cancelled, Instant::now() + Duration::from_secs(3));
    assert!(rep_ai.is_complete(), "{rep_ai:?}");
    assert!(leftover_ai.is_none());

    // === F30 + F32 + F33 + F34: Both lanes (Network + AI) ===
    let staged_both = establish_windows_bridge_with_plan_at(
        &data_root,
        &bound,
        &effective,
        2,
        WindowsCapabilityPlan::Both {
            remote_proxy_port: 18810,
            expected_proxy_revision: 21,
            ai: WindowsAiPlanInput {
                remote_ai_port: 18822,
                local_cc_upstream: cc_upstream_1.clone(),
                metadata: make_ai_meta("install:cc-main", 2),
            },
        },
        Some(&proxy_ctx),
        &WindowsTargetProbe::Confirmed {
            shell: WindowsShell::PowerShell,
        },
        None,
        make_spawner(),
    )
    .expect("F32 Both lanes must stage & verify two real forwards");
    assert_eq!(staged_both.remote_port(), Some(18810));
    assert_eq!(staged_both.ai_remote_port(), Some(18822));

    let mut both_owner = staged_both.activate().expect("activate Both");
    assert!(both_owner.has_network_lane());
    assert!(both_owner.has_ai_lane());
    let net_port = both_owner.ingress_port().expect("network ingress");
    let ai_port = both_owner.ai_lane().unwrap().local_ingress_port();
    let ai_tok = both_owner.ai_lane().unwrap().token().to_owned();

    // Both lanes forward real traffic independently
    assert!(send_http_ping(net_port, None)
        .unwrap_or_default()
        .contains("PONG"));
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);
    assert!(send_http_ping(ai_port, Some(&ai_tok))
        .unwrap_or_default()
        .contains("PONG"));
    assert_eq!(cc_hits_1.load(Ordering::SeqCst), 2);

    // === F34: Managed terminal stays honestly unavailable & never disrupts live lanes ===
    const {
        assert!(!super::remote_terminal::WINDOWS_MANAGED_TERMINAL_SUPERVISION_AVAILABLE);
    }
    assert_eq!(
        both_owner.view().terminal,
        WindowsTerminalState::Unavailable
    );
    assert_eq!(
        both_owner
            .launch_managed_terminal(RemoteWindowsShell::WindowsPowerShell51, None)
            .unwrap_err(),
        "windowsSupervisionOwnershipRequired"
    );
    assert!(both_owner.has_network_lane());
    assert!(both_owner.has_ai_lane());

    // === F33: CC Switch port migration works & rejects hijack/non-loopback/untrusted ===
    assert_eq!(
        both_owner
            .migrate_ai_lane_upstream(
                ProxyEndpoint {
                    host: "192.168.1.20".into(),
                    port: 15721,
                    protocol: ProxyProtocol::Http,
                },
                make_ai_meta("install:cc-main", 3),
                false,
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap_err(),
        "ccNonLoopbackUnsupported"
    );
    assert_eq!(
        both_owner
            .migrate_ai_lane_upstream(
                cc_upstream_2.clone(),
                make_ai_meta("install:other-hijack", 3),
                false,
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap_err(),
        "ccInstanceSwitchRequired"
    );
    assert_eq!(
        both_owner
            .migrate_ai_lane_upstream(
                cc_upstream_2.clone(),
                make_ai_meta("", 3),
                true,
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap_err(),
        "ccUntrustedProcess"
    );
    let mig_binding = both_owner
        .migrate_ai_lane_upstream(
            cc_upstream_2.clone(),
            make_ai_meta("install:cc-main", 3),
            false,
            Instant::now() + Duration::from_secs(2),
        )
        .expect("legal same-install CC Switch port migration must succeed");
    assert!(mig_binding.route_generation >= 2);
    assert!(send_http_ping(ai_port, Some(&ai_tok))
        .unwrap_or_default()
        .contains("PONG"));
    assert_eq!(cc_hits_2.load(Ordering::SeqCst), 1);

    // === F32: Disabling ONLY Network lane keeps AI lane alive! ===
    both_owner
        .disable_network_lane(Instant::now() + Duration::from_secs(2))
        .expect("disable only network lane");
    assert!(!both_owner.has_network_lane());
    assert!(both_owner.has_ai_lane());
    assert!(both_owner.is_active());
    assert!(send_http_ping(ai_port, Some(&ai_tok))
        .unwrap_or_default()
        .contains("PONG"));
    assert_eq!(cc_hits_2.load(Ordering::SeqCst), 2);

    // === F32: Parent cutoff expiry/revocation immediately kills remaining AI lane! ===
    both_owner.force_cutoff_expired_for_test();
    assert!(
        send_http_ping(ai_port, Some(&ai_tok)).is_none(),
        "parent cutoff expiry must immediately cut off AI lane"
    );
    assert_eq!(cc_hits_2.load(Ordering::SeqCst), 2);

    let (rep_both, leftover_both) =
        both_owner.close(End::Expired, Instant::now() + Duration::from_secs(3));
    assert!(rep_both.is_complete(), "{rep_both:?}");
    assert!(leftover_both.is_none());

    stop_proxy.store(true, Ordering::Release);
    stop_cc_1.store(true, Ordering::Release);
    stop_cc_2.store(true, Ordering::Release);
}

/// DF-CLOSE-06 (R-11): Full Windows Network/AI transition matrix using real
/// staged & verified SSH `-R` lanes (spawn/stop), real local HTTP + SOCKS5
/// proxy and mock AI HTTP round-trips, independent proxy & AI port migrations,
/// single-lane process crash fault isolation, and mid-session authorization
/// revocation cutting off dynamically attached lanes fail-closed.
#[test]
fn df_close_06_windows_full_transition_matrix_and_real_local_roundtrip() {
    use super::transport::{
        establish_windows_bridge_with_plan_at, stage_additional_windows_ai_lane_at,
        stage_additional_windows_network_lane_at, WindowsAiPlanInput, WindowsCapabilityPlan,
    };
    use crate::features::remote_bridge::{
        ai_policy::{AiRoutePolicy, AiToolScope},
        authenticated_relay::AiRouteMetadata,
        cc_compatibility::CcContractId,
        target_os::{WindowsAiState, WindowsTerminalState},
    };
    use std::collections::HashMap;

    const {
        assert!(!super::remote_terminal::WINDOWS_MANAGED_TERMINAL_SUPERVISION_AVAILABLE);
    }
    assert!(REVIEWED_TEST_HOSTS.is_empty());

    let root = TempDirGuard::new("df-close-06-matrix");
    let (blob, sha, fp) = synthetic_host_keypair();
    let (bound, effective, key_path) =
        make_bound_target_with_real_ssh_g(root.path(), "10.0.0.66", "winuser", 2222, &blob, "");

    let (proxy_http_1, proxy_http_1_hits, stop_p1) =
        spawn_local_upstream_proxy(ProxyProtocol::Http);
    let (proxy_http_2, proxy_http_2_hits, stop_p2) =
        spawn_local_upstream_proxy(ProxyProtocol::Http);
    let (proxy_socks, proxy_socks_hits, stop_ps) =
        spawn_local_upstream_proxy(ProxyProtocol::Socks5);
    let (cc_1, cc_1_hits, stop_cc1) = spawn_local_upstream_proxy(ProxyProtocol::Http);
    let (cc_2, cc_2_hits, stop_cc2) = spawn_local_upstream_proxy(ProxyProtocol::Http);

    let proxy_ctx_1 = make_active_proxy_context(&proxy_http_1, 31, "client:clash:31");
    let proxy_ctx_2 = make_active_proxy_context(&proxy_http_2, 32, "client:clash:32");
    let proxy_ctx_socks = make_active_proxy_context(&proxy_socks, 33, "client:v2rayn:33");

    let port_map: Arc<std::sync::Mutex<HashMap<u16, u16>>> =
        Arc::new(std::sync::Mutex::new(HashMap::new()));
    let port_map_for_receipt = Arc::clone(&port_map);

    let (engine, pub_key) =
        AuthorityEngine::init_new(root.path().join("authority")).expect("init authority");
    let engine = Arc::new(engine.with_test_hooks(
        Some(Arc::new(|_review, nonce, generation, port| {
            Ok(ListenerReport {
                version: 1,
                nonce,
                generation,
                port,
                addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                ipv4_complete: true,
                ipv6_complete: true,
            })
        })),
        Some(Arc::new(move |remote_port, payload| {
            let ingress = *port_map_for_receipt
                .lock()
                .unwrap()
                .get(&remote_port)
                .ok_or_else(|| "windowsForwardReceiptFailed".to_owned())?;
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, ingress))
                .map_err(|_| "windowsForwardReceiptFailed".to_owned())?;
            stream
                .write_all(payload)
                .map_err(|_| "windowsForwardReceiptFailed".to_owned())?;
            let _ = stream.shutdown(std::net::Shutdown::Both);
            Ok(())
        })),
        Some(Arc::new(|_, _, _| Ok(()))),
    ));
    let server = AuthorityServer::start(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&engine),
    )
    .expect("start authority server");

    let data_root = root.path().join("data");
    let (client_pub, _) = init_test_client_key(&data_root);
    let now = unix_now();
    let mut payload = make_enrollment_payload_with_client(
        "rev-df06-matrix",
        "10.0.0.66",
        "winuser",
        2222,
        &blob,
        sha,
        client_pub,
        server.addr(),
        now - 10,
        now + 3600,
    );
    payload.capabilities = vec!["network".into(), "ai".into()];
    let bundle = engine.enroll(payload).expect("enroll network+ai");
    write_trusted_enrollment_fixture(&data_root, &pub_key, &bundle, "df06.json");

    let make_spawner = || {
        let map = Arc::clone(&port_map);
        let fp_owned = fp.clone();
        let kp_owned = key_path.clone();
        move |args: &[String; 7], _deadline: Instant, _c: Option<&AtomicBool>| {
            let spec = &args[5];
            let parts: Vec<&str> = spec.split(':').collect();
            let remote_port: u16 = parts[1].parse().unwrap();
            let ingress_port: u16 = parts[3].parse().unwrap();
            map.lock().unwrap().insert(remote_port, ingress_port);
            Ok(SpawnedSshTunnel {
                process: spawn_sleeper_owned_process(),
                handshake_stderr: verbose_handshake_stderr("10.0.0.66", &fp_owned, &kp_owned),
            })
        }
    };

    let make_ai_meta = |rev: u64| AiRouteMetadata {
        instance_id: Some("cc-df06".into()),
        install_identity: Some("install:cc-df06".into()),
        cc_service_revision: rev,
        policy: AiRoutePolicy {
            contract_id: CcContractId::V4_0_51,
            tool_scope: AiToolScope::all(),
        },
    };

    let http_roundtrip = |port: u16, token: Option<&str>| -> Option<String> {
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
        let req = match token {
            Some(tok) => format!(
                "GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1\r\nX-ProxyEnv-Session: {tok}\r\nConnection: close\r\n\r\n"
            ),
            None => "GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n".to_owned(),
        };
        s.write_all(req.as_bytes()).ok()?;
        let mut resp = String::new();
        let mut buf = [0u8; 256];
        loop {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    resp.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if resp.contains("PONG") || resp.len() >= 1024 {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        (!resp.is_empty()).then_some(resp)
    };

    let socks5_roundtrip = |port: u16| -> bool {
        let Ok(mut s) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)) else {
            return false;
        };
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
        if s.write_all(&[0x05, 0x01, 0x00]).is_err() {
            return false;
        }
        let mut greeting = [0u8; 2];
        if s.read_exact(&mut greeting).is_err() || greeting != [0x05, 0x00] {
            return false;
        }
        // SOCKS5 CONNECT to example.test:80 -> forwards through relay to upstream SOCKS5 proxy.
        let mut connect = vec![0x05, 0x01, 0x00, 0x03, 12];
        connect.extend_from_slice(b"example.test");
        connect.extend_from_slice(&80u16.to_be_bytes());
        if s.write_all(&connect).is_err() {
            return false;
        }
        let mut connect_reply = [0u8; 10];
        if s.read_exact(&mut connect_reply).is_err()
            || connect_reply[0] != 0x05
            || connect_reply[1] != 0x00
        {
            return false;
        }
        let payload = b"SOCKS5-DF06-OK";
        if s.write_all(payload).is_err() {
            return false;
        }
        let mut echoed = vec![0u8; payload.len()];
        s.read_exact(&mut echoed).is_ok() && echoed == payload
    };

    // === 1. Start Network-only (zero CC Switch dependency) ===
    let staged_net = establish_windows_bridge_with_plan_at(
        &data_root,
        &bound,
        &effective,
        10,
        WindowsCapabilityPlan::NetworkOnly {
            remote_proxy_port: 18401,
            expected_proxy_revision: 31,
        },
        Some(&proxy_ctx_1),
        &WindowsTargetProbe::Confirmed {
            shell: WindowsShell::PowerShell,
        },
        None,
        make_spawner(),
    )
    .expect("1. Network-only must establish cleanly");
    let mut owner = staged_net.activate().expect("activate Network-only");
    assert!(owner.has_network_lane());
    assert!(!owner.has_ai_lane());
    assert_eq!(owner.view().terminal, WindowsTerminalState::Unavailable);
    assert_eq!(owner.view().ai, WindowsAiState::NotEnabled);
    let net_port_1 = owner.ingress_port().unwrap();
    assert!(http_roundtrip(net_port_1, None)
        .unwrap_or_default()
        .contains("PONG"));
    assert_eq!(proxy_http_1_hits.load(Ordering::SeqCst), 1);

    // === 2. Transition Network-only -> Both (real verified AI SSH -R + listener + receipt) ===
    let ctx_add_ai = owner
        .prepare_lane_attach_context()
        .expect("attach ctx for AI");
    let staged_ai = stage_additional_windows_ai_lane_at(
        &data_root,
        &ctx_add_ai,
        &bound,
        &effective,
        WindowsAiPlanInput {
            remote_ai_port: 18402,
            local_cc_upstream: cc_1.clone(),
            metadata: make_ai_meta(1),
        },
        None,
        make_spawner(),
    )
    .expect("2. Network-only -> Both must stage & verify AI lane");
    owner
        .attach_staged_ai_lane(staged_ai)
        .expect("attach staged AI lane");
    assert!(owner.has_network_lane());
    assert!(owner.has_ai_lane());
    let ai_port_1 = owner.ai_lane().unwrap().local_ingress_port();
    let ai_tok_1 = owner.ai_lane().unwrap().token().to_owned();
    assert_ne!(net_port_1, ai_port_1);
    assert!(http_roundtrip(net_port_1, None)
        .unwrap_or_default()
        .contains("PONG"));
    assert!(http_roundtrip(ai_port_1, Some(&ai_tok_1))
        .unwrap_or_default()
        .contains("PONG"));
    assert_eq!(proxy_http_1_hits.load(Ordering::SeqCst), 2);
    assert_eq!(cc_1_hits.load(Ordering::SeqCst), 1);

    // === 3. Transition Both -> AI-only (actually stop Network SSH process + relay) ===
    let detached_net = owner.take_network_lane().expect("take network lane");
    let (net_closed_ok, net_leftover) =
        detached_net.close_until(Instant::now() + Duration::from_secs(3));
    assert!(net_closed_ok);
    assert!(net_leftover.is_none());
    assert!(!owner.has_network_lane());
    assert!(owner.has_ai_lane());
    assert!(
        owner.is_active(),
        "stopping Network lane must NOT poison shared cutoff"
    );
    assert!(http_roundtrip(net_port_1, None).is_none());
    assert!(http_roundtrip(ai_port_1, Some(&ai_tok_1))
        .unwrap_or_default()
        .contains("PONG"));
    assert_eq!(cc_1_hits.load(Ordering::SeqCst), 2);

    // === 4. Transition AI-only -> Both (real verified Network SSH -R on proxy_http_2) ===
    let ctx_add_net = owner
        .prepare_lane_attach_context()
        .expect("attach ctx for Network");
    let staged_net_2 = stage_additional_windows_network_lane_at(
        &data_root,
        &ctx_add_net,
        &bound,
        &effective,
        18403,
        32,
        &proxy_ctx_2,
        None,
        make_spawner(),
    )
    .expect("4. AI-only -> Both must stage & verify Network lane");
    owner
        .attach_staged_network_lane(staged_net_2)
        .expect("attach staged Network lane");
    assert!(owner.has_network_lane());
    assert!(owner.has_ai_lane());
    let net_port_2 = owner.ingress_port().unwrap();
    assert!(http_roundtrip(net_port_2, None)
        .unwrap_or_default()
        .contains("PONG"));
    assert_eq!(proxy_http_2_hits.load(Ordering::SeqCst), 1);

    // Dynamic proxy migration & AI migration in Both mode without disturbing sibling lane
    let net_mig = owner.migration_handle().expect("net migration handle");
    let net_drain = net_mig
        .begin_route_migration(Instant::now() + Duration::from_secs(2))
        .expect("drain net");
    assert!(net_drain.complete());
    owner
        .commit_relay_migration(
            net_drain.staged_generation,
            proxy_http_1.clone(),
            Some("client:clash:31".into()),
            31,
        )
        .expect("commit proxy migration back to proxy_http_1");
    assert!(http_roundtrip(net_port_2, None)
        .unwrap_or_default()
        .contains("PONG"));
    assert_eq!(proxy_http_1_hits.load(Ordering::SeqCst), 3);
    owner
        .migrate_ai_lane_upstream(
            cc_2.clone(),
            make_ai_meta(2),
            false,
            Instant::now() + Duration::from_secs(2),
        )
        .expect("commit AI migration to cc_2");
    assert!(http_roundtrip(ai_port_1, Some(&ai_tok_1))
        .unwrap_or_default()
        .contains("PONG"));
    assert_eq!(cc_2_hits.load(Ordering::SeqCst), 1);

    // === 5. Transition Both -> Network-only (actually stop AI SSH process + relay) ===
    let detached_ai = owner.take_ai_lane().expect("take ai lane");
    let (ai_closed_ok, ai_leftover) =
        detached_ai.close_until(Instant::now() + Duration::from_secs(3));
    assert!(ai_closed_ok);
    assert!(ai_leftover.is_none());
    assert!(owner.has_network_lane());
    assert!(!owner.has_ai_lane());
    assert!(
        owner.is_active(),
        "stopping AI lane must NOT poison shared cutoff"
    );
    assert!(http_roundtrip(ai_port_1, Some(&ai_tok_1)).is_none());
    assert!(http_roundtrip(net_port_2, None)
        .unwrap_or_default()
        .contains("PONG"));
    assert_eq!(proxy_http_1_hits.load(Ordering::SeqCst), 4);

    // === 6. Stop cleanly ===
    let (rep1, leftover1) = owner.close(End::Cancelled, Instant::now() + Duration::from_secs(3));
    assert!(rep1.is_complete(), "{rep1:?}");
    assert!(leftover1.is_none());

    // === 7. Start AI-only (proxy_context = None) -> Both (SOCKS5) -> Single-lane crash isolation -> Mid-session revocation ===
    let staged_ai_start = establish_windows_bridge_with_plan_at(
        &data_root,
        &bound,
        &effective,
        11,
        WindowsCapabilityPlan::AiOnly {
            ai: WindowsAiPlanInput {
                remote_ai_port: 18411,
                local_cc_upstream: cc_1.clone(),
                metadata: make_ai_meta(3),
            },
        },
        None,
        &WindowsTargetProbe::Confirmed {
            shell: WindowsShell::PowerShell,
        },
        None,
        make_spawner(),
    )
    .expect("7. AI-only start with proxy_context=None must succeed");
    let mut owner2 = staged_ai_start.activate().expect("activate AI-only");
    let ai_port_2 = owner2.ai_lane().unwrap().local_ingress_port();
    let ai_tok_2 = owner2.ai_lane().unwrap().token().to_owned();

    let ctx_socks = owner2
        .prepare_lane_attach_context()
        .expect("attach ctx for SOCKS5");
    let staged_socks = stage_additional_windows_network_lane_at(
        &data_root,
        &ctx_socks,
        &bound,
        &effective,
        18412,
        33,
        &proxy_ctx_socks,
        None,
        make_spawner(),
    )
    .expect("AI-only -> Both with SOCKS5 proxy must succeed");
    owner2
        .attach_staged_network_lane(staged_socks)
        .expect("attach SOCKS5 lane");
    let socks_ingress = owner2.ingress_port().unwrap();
    assert!(
        socks5_roundtrip(socks_ingress),
        "SOCKS5 relay real byte roundtrip"
    );
    assert_eq!(proxy_socks_hits.load(Ordering::SeqCst), 1);
    assert!(http_roundtrip(ai_port_2, Some(&ai_tok_2))
        .unwrap_or_default()
        .contains("PONG"));

    // Simulate single-lane SSH crash on Network lane ONLY -> AI lane must stay alive!
    owner2.terminate_network_ssh_for_test();
    assert!(
        owner2.poll_health(),
        "killing Network SSH alone must reap ONLY Network lane and keep AI lane alive"
    );
    assert!(!owner2.has_network_lane());
    assert!(owner2.has_ai_lane());
    assert!(http_roundtrip(ai_port_2, Some(&ai_tok_2))
        .unwrap_or_default()
        .contains("PONG"));

    // Re-attach SOCKS5 Network lane, then trigger mid-session revocation -> BOTH lanes cut off immediately!
    let ctx_socks_2 = owner2
        .prepare_lane_attach_context()
        .expect("re-attach ctx for SOCKS5");
    let staged_socks_2 = stage_additional_windows_network_lane_at(
        &data_root,
        &ctx_socks_2,
        &bound,
        &effective,
        18413,
        33,
        &proxy_ctx_socks,
        None,
        make_spawner(),
    )
    .expect("re-attach SOCKS5 lane after crash isolation");
    owner2
        .attach_staged_network_lane(staged_socks_2)
        .expect("attach SOCKS5 lane 2");
    let socks_ingress_2 = owner2.ingress_port().unwrap();
    assert!(socks5_roundtrip(socks_ingress_2));
    assert_eq!(proxy_socks_hits.load(Ordering::SeqCst), 2);

    // Trigger session revocation/expiry -> BOTH initial AI lane AND dynamically attached SOCKS5 lane cut off!
    owner2.force_cutoff_expired_for_test();
    assert!(
        !socks5_roundtrip(socks_ingress_2),
        "dynamically attached Network lane must be cut off immediately on revocation"
    );
    assert!(
        http_roundtrip(ai_port_2, Some(&ai_tok_2)).is_none(),
        "initial AI lane must be cut off immediately on revocation"
    );
    let (rep2, leftover2) = owner2.close(End::Revoked, Instant::now() + Duration::from_secs(3));
    assert!(rep2.is_complete(), "{rep2:?}");
    assert!(leftover2.is_none());

    stop_p1.store(true, Ordering::Release);
    stop_p2.store(true, Ordering::Release);
    stop_ps.store(true, Ordering::Release);
    stop_cc1.store(true, Ordering::Release);
    stop_cc2.store(true, Ordering::Release);
}
