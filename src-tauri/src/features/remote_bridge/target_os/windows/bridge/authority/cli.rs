//! CLI entry point invoked by the standalone deployable
//! `routespan-win-authority` binary (C-F01 + C-F02 + C-F03).

use super::{
    client::{init_client_auth_key, AdminClient},
    policy::{inspect_local_sshd_policy_with_options, SshdInspectOptions},
    protocol::OwnerEnrollmentPayload,
    server::{AuthorityEngine, AuthorityServer},
    state::{write_external_atomic_file, OpenStateError},
};
use crate::features::remote_bridge::BridgeResult;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const HELP_TEXT: &str = "\
Usage: routespan-win-authority <command> [flags]

Commands:
  init-key        --state-dir <DIR>
  init-client-key --data-dir <DIR>
  inspect-sshd    --account <USER> --source-addr <CLIENT_IP> --target-addr <LISTEN_IP> [--ssh-port <PORT>] [--sshd-exe <PATH>] [--sshd-config <PATH>] [--authorized-keys <PATH>]
  enroll          --state-dir <DIR> --input <JSON> --output <BUNDLE_JSON>
  revoke          --state-dir <DIR> --review-id <ID>
  attest-source   --state-dir <DIR> --review-id <ID> --service-instance <ID> --target-addr <IP> --source-addr <IP> --account <USER> [--ssh-port <PORT>] [--generation <GEN>] [--ttl <SECS>]
  serve           --state-dir <DIR> [--bind <IP:PORT>]
  --help
";

fn parse_flags(args: &[String], allowed: &[&str]) -> BridgeResult<HashMap<String, String>> {
    let mut parsed = HashMap::new();
    let mut idx = 0;
    while idx < args.len() {
        let key = &args[idx];
        if !allowed.contains(&key.as_str()) {
            return Err(format!("unknownFlag:{key}"));
        }
        let value = args
            .get(idx + 1)
            .ok_or_else(|| format!("missingValue:{key}"))?;
        if value.is_empty() || value.starts_with("--") {
            return Err(format!("missingValue:{key}"));
        }
        if parsed.insert(key.clone(), value.clone()).is_some() {
            return Err(format!("duplicateFlag:{key}"));
        }
        idx += 2;
    }
    Ok(parsed)
}

pub fn run_authority_cli(args: &[String]) -> BridgeResult<()> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(HELP_TEXT.into());
    };
    if matches!(cmd, "--help" | "-h" | "help") {
        println!("{HELP_TEXT}");
        return Ok(());
    }
    let tail = &args[1..];
    match cmd {
        "init-key" => {
            let flags = parse_flags(tail, &["--state-dir"])?;
            let state_dir = PathBuf::from(flags.get("--state-dir").ok_or("missing --state-dir")?);
            let (_engine, pub_key) = AuthorityEngine::init_new(state_dir)?;
            let pub_hex = hex::encode(pub_key);
            let fp = hex::encode(Sha256::digest(pub_key));
            println!(
                "{}",
                serde_json::json!({
                    "issuerPublicKeyHex": pub_hex,
                    "issuerFingerprintSha256": fp,
                })
            );
            Ok(())
        }
        "init-client-key" => {
            let flags = parse_flags(tail, &["--data-dir"])?;
            let data_dir = PathBuf::from(flags.get("--data-dir").ok_or("missing --data-dir")?);
            let pub_key = init_client_auth_key(&data_dir)?;
            let pub_hex = hex::encode(pub_key);
            let fp = hex::encode(Sha256::digest(pub_key));
            println!(
                "{}",
                serde_json::json!({
                    "clientPublicKeyHex": pub_hex,
                    "clientFingerprintSha256": fp,
                })
            );
            Ok(())
        }
        "inspect-sshd" => {
            let flags = parse_flags(
                tail,
                &[
                    "--account",
                    "--source-addr",
                    "--target-addr",
                    "--ssh-port",
                    "--sshd-exe",
                    "--sshd-config",
                    "--authorized-keys",
                ],
            )?;
            let account = flags.get("--account").ok_or("missing --account")?;
            let source_addr = flags.get("--source-addr").ok_or("missing --source-addr")?;
            let target_addr = flags.get("--target-addr").ok_or("missing --target-addr")?;
            let ssh_port = match flags.get("--ssh-port") {
                Some(raw) => raw.parse::<u16>().map_err(|_| "invalidPort")?,
                None => 22,
            };
            let exe_override = flags.get("--sshd-exe").map(PathBuf::from);
            let cfg_override = flags.get("--sshd-config").map(PathBuf::from);
            let auth_keys_override = flags.get("--authorized-keys").map(PathBuf::from);
            let inspection = inspect_local_sshd_policy_with_options(SshdInspectOptions {
                account,
                source_addr,
                target_addr,
                ssh_port,
                sshd_exe_override: exe_override.as_deref(),
                sshd_config_override: cfg_override.as_deref(),
                authorized_keys_override: auth_keys_override.as_deref(),
                remote_port_range: None,
            })?;
            println!(
                "{}",
                serde_json::to_string_pretty(&inspection).map_err(|_| "stateUnavailable")?
            );
            Ok(())
        }
        "enroll" => {
            let flags = parse_flags(tail, &["--state-dir", "--input", "--output"])?;
            let state_dir = PathBuf::from(flags.get("--state-dir").ok_or("missing --state-dir")?);
            let input_path = PathBuf::from(flags.get("--input").ok_or("missing --input")?);
            let output_path = PathBuf::from(flags.get("--output").ok_or("missing --output")?);
            let bytes = fs::read(&input_path).map_err(|_| "sshConfigMissing")?;
            let payload: OwnerEnrollmentPayload =
                serde_json::from_slice(&bytes).map_err(|_| "invalidRequest")?;
            let (bundle, live_server_updated) =
                match AuthorityEngine::try_open_exclusive(state_dir.clone()) {
                    Ok(engine) => (engine.enroll(payload)?, false),
                    Err(OpenStateError::LockedByRunningServer) => {
                        let admin = AdminClient::open(&state_dir)?;
                        (
                            admin.enroll(payload, Instant::now() + Duration::from_secs(5))?,
                            true,
                        )
                    }
                    Err(OpenStateError::Failed(code)) => return Err(code),
                };
            let out = serde_json::to_vec_pretty(&bundle).map_err(|_| "stateUnavailable")?;
            write_external_atomic_file(&output_path, &out)?;
            println!(
                "{}",
                serde_json::json!({
                    "enrolled": true,
                    "liveServerUpdated": live_server_updated,
                    "issuerPublicKeyHex": bundle.issuer_public_key_hex,
                })
            );
            Ok(())
        }
        "revoke" => {
            let flags = parse_flags(tail, &["--state-dir", "--review-id"])?;
            let state_dir = PathBuf::from(flags.get("--state-dir").ok_or("missing --state-dir")?);
            let review_id = flags.get("--review-id").ok_or("missing --review-id")?;
            let (sequence, persisted, termination_outcome, live_server_updated) =
                match AuthorityEngine::try_open_exclusive(state_dir.clone()) {
                    Ok(engine) => {
                        let outcome = engine.revoke_with_outcome(review_id)?;
                        (
                            outcome.sequence,
                            outcome.persisted,
                            outcome.termination_outcome,
                            false,
                        )
                    }
                    Err(OpenStateError::LockedByRunningServer) => {
                        let admin = AdminClient::open(&state_dir)?;
                        let reply =
                            admin.revoke(review_id, Instant::now() + Duration::from_secs(5))?;
                        (
                            reply.sequence,
                            reply.persisted,
                            reply.termination_outcome,
                            true,
                        )
                    }
                    Err(OpenStateError::Failed(code)) => return Err(code),
                };
            println!(
                "{}",
                serde_json::json!({
                    "revoked": true,
                    "persisted": persisted,
                    "liveServerUpdated": live_server_updated,
                    "reviewId": review_id,
                    "sequence": sequence,
                    "terminationOutcome": termination_outcome,
                })
            );
            Ok(())
        }
        "attest-source" => {
            let flags = parse_flags(
                tail,
                &[
                    "--state-dir",
                    "--review-id",
                    "--service-instance",
                    "--target-addr",
                    "--source-addr",
                    "--account",
                    "--ssh-port",
                    "--generation",
                    "--ttl",
                ],
            )?;
            let state_dir = PathBuf::from(flags.get("--state-dir").ok_or("missing --state-dir")?);
            let review_id = flags.get("--review-id").ok_or("missing --review-id")?;
            let service_instance = flags
                .get("--service-instance")
                .ok_or("missing --service-instance")?;
            let target_addr = flags.get("--target-addr").ok_or("missing --target-addr")?;
            let source_addr = flags.get("--source-addr").ok_or("missing --source-addr")?;
            let account = flags.get("--account").ok_or("missing --account")?;
            let ssh_port = match flags.get("--ssh-port") {
                Some(raw) => raw.parse::<u16>().map_err(|_| "invalidPort")?,
                None => 22,
            };
            let generation = match flags.get("--generation") {
                Some(raw) => raw.parse::<u64>().map_err(|_| "invalidRequest")?,
                None => 0,
            };
            let ttl = match flags.get("--ttl") {
                Some(raw) => raw.parse::<u64>().map_err(|_| "invalidRequest")?,
                None => 20,
            };
            let admin = AdminClient::open(&state_dir)?;
            let expires_unix = admin.attest_ssh_source(
                review_id,
                service_instance,
                target_addr,
                ssh_port,
                account,
                source_addr,
                generation,
                ttl,
                Instant::now() + Duration::from_secs(5),
            )?;
            println!(
                "{}",
                serde_json::json!({
                    "attested": true,
                    "reviewId": review_id,
                    "generation": generation,
                    "expiresUnix": expires_unix,
                })
            );
            Ok(())
        }
        "serve" => {
            let flags = parse_flags(tail, &["--state-dir", "--bind"])?;
            let state_dir = PathBuf::from(flags.get("--state-dir").ok_or("missing --state-dir")?);
            let bind: SocketAddr = flags
                .get("--bind")
                .map(String::as_str)
                .unwrap_or("127.0.0.1:47891")
                .parse()
                .map_err(|_| "invalidRequest")?;
            let engine = Arc::new(AuthorityEngine::open(state_dir)?);
            let server = AuthorityServer::start(bind, engine)?;
            println!(
                "{}",
                serde_json::json!({
                    "listening": server.addr().to_string(),
                    "status": "ready",
                })
            );
            let _ = std::io::stdout().flush();
            loop {
                thread::sleep(Duration::from_secs(1));
            }
        }
        _ => Err(format!("unknownCommand:{cmd}")),
    }
}
