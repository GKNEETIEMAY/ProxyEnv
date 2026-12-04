use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
        System::Registry::{
            RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
            REG_DWORD, REG_VALUE_TYPE,
        },
    },
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyEndpoint {
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemProxyKind {
    DirectEndpoint,
    ProtocolList,
    PacScript,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemProxyObservation {
    pub endpoint: ProxyEndpoint,
    pub kind: SystemProxyKind,
}

struct RegistryKey(HKEY);

impl Drop for RegistryKey {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open_internet_settings() -> Option<RegistryKey> {
    let path = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings");
    let mut key = HKEY::default();
    let result = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(path.as_ptr()),
            None,
            KEY_READ,
            &mut key,
        )
    };
    (result == ERROR_SUCCESS).then_some(RegistryKey(key))
}

fn read_raw(key: HKEY, name: &str) -> Option<(REG_VALUE_TYPE, Vec<u8>)> {
    let name = wide(name);
    let mut kind = REG_VALUE_TYPE::default();
    let mut size = 0_u32;
    let result = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(name.as_ptr()),
            None,
            Some(&mut kind),
            None,
            Some(&mut size),
        )
    };
    if result == ERROR_FILE_NOT_FOUND || result != ERROR_SUCCESS {
        return None;
    }
    let mut data = vec![0_u8; size as usize];
    let result = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(name.as_ptr()),
            None,
            Some(&mut kind),
            Some(data.as_mut_ptr()),
            Some(&mut size),
        )
    };
    (result == ERROR_SUCCESS).then_some((kind, data))
}

fn read_dword(key: HKEY, name: &str) -> Option<u32> {
    let (kind, data) = read_raw(key, name)?;
    if kind != REG_DWORD || data.len() < 4 {
        return None;
    }
    Some(u32::from_le_bytes(data[..4].try_into().ok()?))
}

fn read_string(key: HKEY, name: &str) -> Option<String> {
    let (_, data) = read_raw(key, name)?;
    let words = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .take_while(|word| *word != 0)
        .collect::<Vec<_>>();
    Some(String::from_utf16_lossy(&words))
}

pub fn observe() -> Option<SystemProxyObservation> {
    let key = open_internet_settings()?;
    if read_dword(key.0, "ProxyEnable").unwrap_or(0) != 0 {
        if let Some(server) = read_string(key.0, "ProxyServer") {
            if let Some(obs) = observe_proxy_server(&server) {
                return Some(obs);
            }
        }
    }
    if let Some(pac_url) = read_string(key.0, "AutoConfigURL") {
        if let Some(obs) = observe_pac_url(&pac_url) {
            return Some(obs);
        }
    }
    None
}

pub fn read() -> Option<ProxyEndpoint> {
    observe().map(|obs| obs.endpoint)
}

fn parse_single_endpoint(raw: &str, allow_path: bool) -> Option<ProxyEndpoint> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_scheme = if let Some((scheme, rest)) = trimmed.split_once("://") {
        let scheme = scheme.trim().to_ascii_lowercase();
        if matches!(
            scheme.as_str(),
            "http" | "https" | "socks" | "socks4" | "socks4a" | "socks5" | "socks5h"
        ) {
            rest
        } else {
            return None;
        }
    } else {
        trimmed
    };
    if !allow_path && (without_scheme.contains(';') || without_scheme.contains('=')) {
        return None;
    }
    let authority = if allow_path {
        without_scheme.split('/').next()?.trim()
    } else {
        let authority = without_scheme.split('/').next()?.trim();
        if without_scheme.contains('?') {
            return None;
        }
        authority
    };
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host_port)| host_port);
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, port) = rest.split_once("]:")?;
        (host, port)
    } else {
        authority.rsplit_once(':')?
    };
    let host = match host.trim().to_ascii_lowercase().as_str() {
        "localhost" | "0.0.0.0" => "127.0.0.1".into(),
        "::" => "::1".into(),
        host => host.into(),
    };
    if host != "127.0.0.1" && host != "::1" {
        return None;
    }
    let port = port.trim().parse::<u16>().ok()?;
    if port == 0 {
        return None;
    }
    Some(ProxyEndpoint { host, port })
}

pub fn observe_pac_url(raw: &str) -> Option<SystemProxyObservation> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return None;
    }
    let endpoint = parse_single_endpoint(trimmed, true)?;
    Some(SystemProxyObservation {
        endpoint,
        kind: SystemProxyKind::PacScript,
    })
}

pub fn observe_proxy_server(value: &str) -> Option<SystemProxyObservation> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let looks_like_url = trimmed
        .split_once("://")
        .is_some_and(|(scheme, _)| !scheme.contains('=') && !scheme.contains(';'));
    if looks_like_url && trimmed.contains('?') {
        // Query-bearing URLs belong to PAC scripts, not manual ProxyServer entries.
        return None;
    }
    if !looks_like_url && trimmed.contains('=') {
        let entries = trimmed
            .split(';')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .filter_map(|part| part.split_once('='))
            .map(|(scheme, addr)| (scheme.trim().to_ascii_lowercase(), addr.trim()))
            .filter(|(scheme, addr)| !scheme.is_empty() && !addr.is_empty())
            .collect::<Vec<_>>();
        for preferred in ["http", "https", "all", "socks", "socks5"] {
            if let Some(endpoint) = entries
                .iter()
                .filter(|(scheme, _)| scheme == preferred)
                .find_map(|(_, addr)| parse_single_endpoint(addr, false))
            {
                return Some(SystemProxyObservation {
                    endpoint,
                    kind: SystemProxyKind::ProtocolList,
                });
            }
        }
        return entries
            .iter()
            .find_map(|(_, addr)| parse_single_endpoint(addr, false))
            .map(|endpoint| SystemProxyObservation {
                endpoint,
                kind: SystemProxyKind::ProtocolList,
            });
    }
    let parts = trimmed
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if parts.len() > 1 {
        return parts
            .into_iter()
            .find_map(|part| parse_single_endpoint(part, false))
            .map(|endpoint| SystemProxyObservation {
                endpoint,
                kind: SystemProxyKind::ProtocolList,
            });
    }
    let single = parts.into_iter().next()?;
    parse_single_endpoint(single, false).map(|endpoint| SystemProxyObservation {
        endpoint,
        kind: SystemProxyKind::DirectEndpoint,
    })
}

#[cfg(test)]
pub fn parse_proxy_server(value: &str) -> Option<ProxyEndpoint> {
    observe_proxy_server(value).map(|obs| obs.endpoint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_and_protocol_specific_values() {
        assert_eq!(
            observe_proxy_server("127.0.0.1:7897"),
            Some(SystemProxyObservation {
                endpoint: ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port: 7897
                },
                kind: SystemProxyKind::DirectEndpoint,
            })
        );
        assert_eq!(
            observe_proxy_server("socks=127.0.0.1:10808;http=127.0.0.1:10809"),
            Some(SystemProxyObservation {
                endpoint: ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port: 10809
                },
                kind: SystemProxyKind::ProtocolList,
            })
        );
    }

    #[test]
    fn distinguishes_direct_protocol_list_and_pac_urls() {
        assert_eq!(
            observe_proxy_server("socks://127.0.0.1:10808"),
            Some(SystemProxyObservation {
                endpoint: ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port: 10808
                },
                kind: SystemProxyKind::DirectEndpoint,
            })
        );
        assert_eq!(
            observe_proxy_server("HTTP://localhost:10809;"),
            Some(SystemProxyObservation {
                endpoint: ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port: 10809
                },
                kind: SystemProxyKind::DirectEndpoint,
            })
        );
        assert_eq!(
            observe_proxy_server(
                "ftp=;https = http://127.0.0.1:10809;socks=socks5h://127.0.0.1:10808"
            ),
            Some(SystemProxyObservation {
                endpoint: ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port: 10809
                },
                kind: SystemProxyKind::ProtocolList,
            })
        );
        // Complex list with non-loopback HTTP falls back only to a valid loopback protocol entry.
        assert_eq!(
            observe_proxy_server("http=proxy.corp.example:8080;socks=127.0.0.1:10808"),
            Some(SystemProxyObservation {
                endpoint: ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port: 10808
                },
                kind: SystemProxyKind::ProtocolList,
            })
        );
        // IPv6 loopback preserved.
        assert_eq!(
            observe_proxy_server("[::1]:7897"),
            Some(SystemProxyObservation {
                endpoint: ProxyEndpoint {
                    host: "::1".into(),
                    port: 7897
                },
                kind: SystemProxyKind::DirectEndpoint,
            })
        );
        // PAC URLs are classified distinctly as PacScript and rejected by manual ProxyServer parsing.
        assert_eq!(
            observe_proxy_server("http://127.0.0.1:10809/pac?t=12345"),
            None
        );
        assert_eq!(
            observe_pac_url("http://127.0.0.1:10809/pac?t=12345"),
            Some(SystemProxyObservation {
                endpoint: ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port: 10809
                },
                kind: SystemProxyKind::PacScript,
            })
        );
        assert_eq!(observe_pac_url("socks://127.0.0.1:10808/pac"), None);
        assert_eq!(observe_pac_url("https://example.com/proxy.pac"), None);
        assert_eq!(parse_proxy_server("127.0.0.1:0"), None);
    }
}
