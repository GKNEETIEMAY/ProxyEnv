use std::{net::IpAddr, thread, time::Duration};

use netstat2::{get_sockets_info, AddressFamilyFlags, ProtocolFlags, ProtocolSocketInfo, TcpState};

use crate::error::{ProxyEnvError, Result};

#[derive(Debug, Clone)]
pub struct TcpListener {
    pub host: String,
    pub port: u16,
    pub pids: Vec<u32>,
}

/// Exact OS TCP listening socket address without rewriting wildcard `0.0.0.0` /
/// `::` bindings to loopback. Used by CC Switch identity checks so wildcard or
/// LAN listeners are never misclassified as loopback-only (D03).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawTcpListener {
    pub addr: IpAddr,
    pub port: u16,
    pub pids: Vec<u32>,
}

fn is_local(address: IpAddr) -> bool {
    address.is_loopback() || address.is_unspecified()
}

pub fn enumerate_raw() -> Result<Vec<RawTcpListener>> {
    let address_family = AddressFamilyFlags::IPV4 | AddressFamilyFlags::IPV6;
    let mut last_error = None;
    for attempt in 0..3 {
        match get_sockets_info(address_family, ProtocolFlags::TCP) {
            Ok(sockets) => {
                return Ok(sockets
                    .into_iter()
                    .filter_map(|socket| match socket.protocol_socket_info {
                        ProtocolSocketInfo::Tcp(tcp) if tcp.state == TcpState::Listen => {
                            Some(RawTcpListener {
                                addr: tcp.local_addr,
                                port: tcp.local_port,
                                pids: socket.associated_pids,
                            })
                        }
                        _ => None,
                    })
                    .collect());
            }
            Err(error) => {
                last_error = Some(error);
                if attempt < 2 {
                    thread::sleep(Duration::from_millis(15));
                }
            }
        }
    }
    Err(ProxyEnvError::Detection(last_error.map_or_else(
        || "socket enumeration failed".into(),
        |error| error.to_string(),
    )))
}

pub fn enumerate() -> Result<Vec<TcpListener>> {
    let address_family = AddressFamilyFlags::IPV4 | AddressFamilyFlags::IPV6;
    let mut last_error = None;
    for attempt in 0..3 {
        match get_sockets_info(address_family, ProtocolFlags::TCP) {
            Ok(sockets) => {
                return Ok(sockets
                    .into_iter()
                    .filter_map(|socket| match socket.protocol_socket_info {
                        ProtocolSocketInfo::Tcp(tcp)
                            if tcp.state == TcpState::Listen && is_local(tcp.local_addr) =>
                        {
                            Some(TcpListener {
                                host: match tcp.local_addr {
                                    IpAddr::V4(address) if address.is_unspecified() => {
                                        "127.0.0.1".into()
                                    }
                                    IpAddr::V6(address) if address.is_unspecified() => "::1".into(),
                                    address => address.to_string(),
                                },
                                port: tcp.local_port,
                                pids: socket.associated_pids,
                            })
                        }
                        _ => None,
                    })
                    .collect());
            }
            Err(error) => {
                last_error = Some(error);
                if attempt < 2 {
                    thread::sleep(Duration::from_millis(15));
                }
            }
        }
    }
    Err(ProxyEnvError::Detection(last_error.map_or_else(
        || "socket enumeration failed".into(),
        |error| error.to_string(),
    )))
}
