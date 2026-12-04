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

pub fn read() -> Option<ProxyEndpoint> {
    let key = open_internet_settings()?;
    if read_dword(key.0, "ProxyEnable").unwrap_or(0) != 0 {
        if let Some(server) = read_string(key.0, "ProxyServer") {
            if let Some(endpoint) = parse_proxy_server(&server) {
                return Some(endpoint);
            }
        }
    }
    if let Some(pac_url) = read_string(key.0, "AutoConfigURL") {
        if let Some(endpoint) = parse_single_endpoint(&pac_url) {
            return Some(endpoint);
        }
    }
    None
}

fn parse_single_endpoint(raw: &str) -> Option<ProxyEndpoint> {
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
    let authority = without_scheme.split('/').next()?.trim();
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

pub fn parse_proxy_server(value: &str) -> Option<ProxyEndpoint> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(endpoint) = parse_single_endpoint(trimmed) {
        return Some(endpoint);
    }
    if trimmed.contains('=') {
        let entries = trimmed
            .split(';')
            .filter_map(|part| part.split_once('='))
            .map(|(scheme, addr)| (scheme.trim().to_ascii_lowercase(), addr.trim()))
            .filter(|(_, addr)| !addr.is_empty())
            .collect::<Vec<_>>();
        for preferred in ["http", "https", "all", "socks", "socks5"] {
            if let Some(endpoint) = entries
                .iter()
                .filter(|(scheme, _)| scheme == preferred)
                .find_map(|(_, addr)| parse_single_endpoint(addr))
            {
                return Some(endpoint);
            }
        }
        return entries
            .iter()
            .find_map(|(_, addr)| parse_single_endpoint(addr));
    }
    trimmed.split(';').find_map(parse_single_endpoint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_and_protocol_specific_values() {
        assert_eq!(
            parse_proxy_server("127.0.0.1:7897"),
            Some(ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: 7897
            })
        );
        assert_eq!(
            parse_proxy_server("socks=127.0.0.1:10808;http=127.0.0.1:10809"),
            Some(ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: 10809
            })
        );
    }

    #[test]
    fn parses_diverse_client_formats_and_pac_urls() {
        assert_eq!(
            parse_proxy_server("socks://127.0.0.1:10808"),
            Some(ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: 10808
            })
        );
        assert_eq!(
            parse_proxy_server("HTTP://localhost:10809;"),
            Some(ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: 10809
            })
        );
        assert_eq!(
            parse_proxy_server(
                "ftp=;https = http://127.0.0.1:10809;socks=socks5h://127.0.0.1:10808"
            ),
            Some(ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: 10809
            })
        );
        assert_eq!(
            parse_proxy_server("http://127.0.0.1:10809/pac?t=12345"),
            Some(ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: 10809
            })
        );
        assert_eq!(parse_proxy_server("https://example.com/proxy.pac"), None);
        assert_eq!(parse_proxy_server("127.0.0.1:0"), None);
    }
}
