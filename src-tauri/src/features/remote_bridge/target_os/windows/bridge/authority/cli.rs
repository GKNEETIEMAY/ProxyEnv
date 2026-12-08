//! CLI entry point invoked by the standalone deployable
//! `routespan-win-authority` binary.

use super::{
    policy::inspect_local_sshd_policy,
    protocol::OwnerEnrollmentPayload,
    server::{AuthorityEngine, AuthorityServer},
    state::write_atomic_file,
};
use crate::features::remote_bridge::BridgeResult;
use sha2::{Digest, Sha256};
use std::{fs, net::SocketAddr, path::PathBuf, sync::Arc, thread, time::Duration};

pub fn run_authority_cli(args: &[String]) -> BridgeResult<()> {
    let flag = |name: &str| -> Option<String> {
        args.windows(2)
            .find(|pair| pair[0] == name)
            .map(|pair| pair[1].clone())
    };
    match args.first().map(String::as_str) {
        Some("init-key") => {
            let state_dir = PathBuf::from(flag("--state-dir").ok_or("missing --state-dir")?);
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
        Some("inspect-sshd") => {
            let account = flag("--account").ok_or("missing --account")?;
            let source_addr = flag("--source-addr").unwrap_or_else(|| "127.0.0.1".into());
            let inspection = inspect_local_sshd_policy(&account, &source_addr)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&inspection).map_err(|_| "stateUnavailable")?
            );
            Ok(())
        }
        Some("enroll") => {
            let state_dir = PathBuf::from(flag("--state-dir").ok_or("missing --state-dir")?);
            let input_path = PathBuf::from(flag("--input").ok_or("missing --input")?);
            let output_path = PathBuf::from(flag("--output").ok_or("missing --output")?);
            let bytes = fs::read(&input_path).map_err(|_| "sshConfigMissing")?;
            let payload: OwnerEnrollmentPayload =
                serde_json::from_slice(&bytes).map_err(|_| "invalidRequest")?;
            let engine = AuthorityEngine::open(state_dir)?;
            let bundle = engine.enroll(payload)?;
            let out = serde_json::to_vec_pretty(&bundle).map_err(|_| "stateUnavailable")?;
            write_atomic_file(&output_path, &out)?;
            println!(
                "{}",
                serde_json::json!({
                    "enrolled": true,
                    "issuerPublicKeyHex": bundle.issuer_public_key_hex,
                })
            );
            Ok(())
        }
        Some("revoke") => {
            let state_dir = PathBuf::from(flag("--state-dir").ok_or("missing --state-dir")?);
            let review_id = flag("--review-id").ok_or("missing --review-id")?;
            let engine = AuthorityEngine::open(state_dir)?;
            let sequence = engine.revoke(&review_id)?;
            println!(
                "{}",
                serde_json::json!({
                    "revoked": true,
                    "reviewId": review_id,
                    "sequence": sequence,
                })
            );
            Ok(())
        }
        Some("serve") => {
            let state_dir = PathBuf::from(flag("--state-dir").ok_or("missing --state-dir")?);
            let bind: SocketAddr = flag("--bind")
                .unwrap_or_else(|| "127.0.0.1:47891".into())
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
            loop {
                thread::sleep(Duration::from_secs(1));
            }
        }
        _ => Err(
            "usage: routespan-win-authority <init-key|inspect-sshd|enroll|revoke|serve> [flags]"
                .into(),
        ),
    }
}
