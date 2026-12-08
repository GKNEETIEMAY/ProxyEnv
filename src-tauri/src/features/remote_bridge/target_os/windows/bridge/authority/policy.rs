//! Independent Windows OpenSSH server policy inspection and local loopback
//! TCP listener enumeration executed under the owner's authority context.

#[cfg(windows)]
use super::super::safety::ListenerReport;
#[cfg(windows)]
use crate::features::remote_bridge::{ssh, BridgeResult};
use serde::Serialize;
#[cfg(windows)]
use sha2::{Digest, Sha256};
#[cfg(windows)]
use std::{fs, path::PathBuf};

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SshdPolicyInspection {
    pub sshd_path: String,
    pub sshd_binary_sha256: String,
    pub sshd_config_sha256: String,
    pub service_running: bool,
    pub gateway_ports: String,
    pub allow_tcp_forwarding: String,
    pub permit_listen: String,
    pub policy_compliant: bool,
}

/// Independent Windows OpenSSH server policy inspection run under the owner's
/// administrative context (never trusted from ordinary SSH login output).
#[cfg(windows)]
pub fn inspect_local_sshd_policy(
    account: &str,
    source_addr: &str,
) -> BridgeResult<SshdPolicyInspection> {
    use std::process::Command;

    if !ssh::safe_ssh_user(account) || !ssh::safe_host(source_addr) {
        return Err("sshConfigUnsafe".into());
    }
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let sshd_path = PathBuf::from(&system_root).join("System32\\OpenSSH\\sshd.exe");
    let binary_bytes = fs::read(&sshd_path).map_err(|_| "sshMissing")?;
    let sshd_binary_sha256 = hex::encode(Sha256::digest(&binary_bytes));

    let program_data = std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into());
    let config_path = PathBuf::from(&program_data).join("ssh\\sshd_config");
    let config_bytes = fs::read(&config_path).map_err(|_| "sshConfigMissing")?;
    let sshd_config_sha256 = hex::encode(Sha256::digest(&config_bytes));

    let sc_output = Command::new(PathBuf::from(&system_root).join("System32\\sc.exe"))
        .args(["queryex", "sshd"])
        .output()
        .map_err(|_| "processFailed")?;
    let sc_text = String::from_utf8_lossy(&sc_output.stdout).to_ascii_uppercase();
    let service_running = sc_output.status.success() && sc_text.contains("RUNNING");

    let effective = Command::new(&sshd_path)
        .args([
            "-T",
            "-C",
            &format!("user={account},addr={source_addr},laddr=127.0.0.1,lport=22"),
        ])
        .output()
        .map_err(|_| "sshConfigUnsafe")?;
    if !effective.status.success() {
        return Err("sshConfigUnsafe".into());
    }
    let text = String::from_utf8_lossy(&effective.stdout);
    let mut gateway_ports = String::from("unknown");
    let mut allow_tcp_forwarding = String::from("unknown");
    let mut permit_listen = String::from("any");
    for line in text.lines() {
        if let Some((key, value)) = line.split_once(' ') {
            match key.trim().to_ascii_lowercase().as_str() {
                "gatewayports" => gateway_ports = value.trim().to_ascii_lowercase(),
                "allowtcpforwarding" => allow_tcp_forwarding = value.trim().to_ascii_lowercase(),
                "permitlisten" => permit_listen = value.trim().to_owned(),
                _ => {}
            }
        }
    }
    let policy_compliant = service_running
        && gateway_ports == "no"
        && matches!(allow_tcp_forwarding.as_str(), "yes" | "remote");
    Ok(SshdPolicyInspection {
        sshd_path: sshd_path.to_string_lossy().into_owned(),
        sshd_binary_sha256,
        sshd_config_sha256,
        service_running,
        gateway_ports,
        allow_tcp_forwarding,
        permit_listen,
        policy_compliant,
    })
}

/// Complete IPv4 + IPv6 loopback TCP listener enumeration executed on the
/// target host under owner authority context.
#[cfg(windows)]
pub fn enumerate_local_loopback_listeners(
    nonce_hex: String,
    generation: u64,
    port: u16,
) -> ListenerReport {
    use netstat2::{
        get_sockets_info, AddressFamilyFlags, ProtocolFlags, ProtocolSocketInfo, TcpState,
    };

    let mut addresses = Vec::new();
    let ipv4_complete = match get_sockets_info(AddressFamilyFlags::IPV4, ProtocolFlags::TCP) {
        Ok(sockets) => {
            for socket in sockets {
                if let ProtocolSocketInfo::Tcp(tcp) = socket.protocol_socket_info {
                    if tcp.state == TcpState::Listen && tcp.local_port == port {
                        let ip = tcp.local_addr;
                        if !addresses.contains(&ip) {
                            addresses.push(ip);
                        }
                    }
                }
            }
            true
        }
        Err(_) => false,
    };
    let ipv6_complete = match get_sockets_info(AddressFamilyFlags::IPV6, ProtocolFlags::TCP) {
        Ok(sockets) => {
            for socket in sockets {
                if let ProtocolSocketInfo::Tcp(tcp) = socket.protocol_socket_info {
                    if tcp.state == TcpState::Listen && tcp.local_port == port {
                        let ip = tcp.local_addr;
                        if !addresses.contains(&ip) {
                            addresses.push(ip);
                        }
                    }
                }
            }
            true
        }
        Err(_) => false,
    };
    ListenerReport {
        version: 1,
        nonce: nonce_hex,
        generation,
        port,
        ipv4_complete,
        ipv6_complete,
        addresses,
    }
}
