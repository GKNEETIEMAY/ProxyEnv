use super::{
    connections::{self, ManualAuthentication},
    mobaxterm,
    target_os::{linux, TargetOs},
    BridgeResult, RemoteTarget, RemoteTargetCompatibility, RemoteTargetSource, Request,
    SshAuthMethod,
};
use std::{
    collections::HashMap,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const PLATFORM_CACHE_TTL: Duration = Duration::from_secs(60);

struct PlatformObservationEntry {
    seq: u64,
    fingerprint: String,
    platform: Option<super::TargetPlatform>,
    recorded_at: Instant,
}

const MAX_PRE_CANCELLED_PROBES: usize = 64;

#[derive(Default)]
struct ProbeRegistry {
    active: HashMap<u64, (String, Option<String>, Arc<AtomicBool>)>,
    pre_cancelled_tokens: std::collections::VecDeque<String>,
}

type VerifiedPlatformMap = HashMap<String, PlatformObservationEntry>;

static ACTIVE_PROBES: OnceLock<Mutex<ProbeRegistry>> = OnceLock::new();
static NEXT_PROBE_ID: AtomicU64 = AtomicU64::new(1);
static VERIFIED_PLATFORMS: OnceLock<Mutex<VerifiedPlatformMap>> = OnceLock::new();
static NEXT_PLATFORM_OBSERVATION_SEQ: AtomicU64 = AtomicU64::new(1);

fn active_probes() -> &'static Mutex<ProbeRegistry> {
    ACTIVE_PROBES.get_or_init(|| Mutex::new(ProbeRegistry::default()))
}

fn verified_platforms() -> &'static Mutex<VerifiedPlatformMap> {
    VERIFIED_PLATFORMS.get_or_init(|| Mutex::new(HashMap::new()))
}

struct ActiveProbeRegistration {
    id: u64,
    flag: Arc<AtomicBool>,
}

impl ActiveProbeRegistration {
    fn register(
        target_id: &str,
        probe_id: Option<&str>,
        external: Option<Arc<AtomicBool>>,
    ) -> Self {
        let id = NEXT_PROBE_ID.fetch_add(1, Ordering::Relaxed);
        let flag = external.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let token = probe_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if let Ok(mut registry) = active_probes().lock() {
            if let Some(ref probe_token) = token {
                if let Some(position) = registry
                    .pre_cancelled_tokens
                    .iter()
                    .position(|existing| existing == probe_token)
                {
                    registry.pre_cancelled_tokens.remove(position);
                    flag.store(true, Ordering::Release);
                }
            }
            registry
                .active
                .insert(id, (target_id.to_owned(), token, Arc::clone(&flag)));
        }
        Self { id, flag }
    }
}

impl Drop for ActiveProbeRegistration {
    fn drop(&mut self) {
        if let Ok(mut registry) = active_probes().lock() {
            registry.active.remove(&self.id);
        }
    }
}

pub(super) fn cancel_probes(target_id: Option<&str>, probe_id: Option<&str>) {
    let token = probe_id.map(str::trim).filter(|value| !value.is_empty());
    if let Ok(mut registry) = active_probes().lock() {
        if let Some(probe_token) = token {
            let mut matched = false;
            for (registered_target, registered_token, flag) in registry.active.values() {
                let target_matches = target_id.is_none_or(|target| target == registered_target);
                if target_matches && registered_token.as_deref() == Some(probe_token) {
                    flag.store(true, Ordering::Release);
                    matched = true;
                }
            }
            if !matched
                && !registry
                    .pre_cancelled_tokens
                    .iter()
                    .any(|existing| existing == probe_token)
            {
                if registry.pre_cancelled_tokens.len() >= MAX_PRE_CANCELLED_PROBES {
                    registry.pre_cancelled_tokens.pop_front();
                }
                registry
                    .pre_cancelled_tokens
                    .push_back(probe_token.to_owned());
            }
            return;
        }
        for (registered_target, _, flag) in registry.active.values() {
            if target_id.is_none_or(|target| target == registered_target) {
                flag.store(true, Ordering::Release);
            }
        }
        if target_id.is_none() {
            registry.pre_cancelled_tokens.clear();
        }
    }
}

fn begin_platform_observation() -> u64 {
    NEXT_PLATFORM_OBSERVATION_SEQ.fetch_add(1, Ordering::AcqRel)
}

/// Records an advisory UI platform observation or failure tombstone only if no
/// newer observation (`entry.seq > seq`) has already committed for `target_id`.
/// Advisory observations must never substitute for fresh same-operation
/// `VerifiedLinuxTarget` proof when authorizing Linux-specific payloads.
fn record_platform_observation(
    target_id: &str,
    seq: u64,
    fingerprint: Option<&str>,
    platform: Option<super::TargetPlatform>,
) {
    if let Ok(mut map) = verified_platforms().lock() {
        if map
            .get(target_id)
            .is_some_and(|existing| existing.seq > seq)
        {
            return;
        }
        let valid_platform = platform.filter(|value| *value != super::TargetPlatform::Unknown);
        let (stored_fingerprint, stored_platform) = match (fingerprint, valid_platform) {
            (Some(fp), Some(platform)) => (fp.to_owned(), Some(platform)),
            (fp, _) => (fp.unwrap_or_default().to_owned(), None),
        };
        map.insert(
            target_id.to_owned(),
            PlatformObservationEntry {
                seq,
                fingerprint: stored_fingerprint,
                platform: stored_platform,
                recorded_at: Instant::now(),
            },
        );
    }
}

#[cfg(test)]
pub(super) fn record_verified_platform(
    target_id: &str,
    fingerprint: &str,
    platform: super::TargetPlatform,
) {
    let seq = begin_platform_observation();
    record_platform_observation(
        target_id,
        seq,
        Some(fingerprint),
        (platform != super::TargetPlatform::Unknown).then_some(platform),
    );
}

pub(super) fn verified_platform(
    target_id: &str,
    fingerprint: &str,
) -> Option<super::TargetPlatform> {
    let mut map = verified_platforms().lock().ok()?;
    let entry = map.get_mut(target_id)?;
    let platform = entry.platform?;
    if entry.fingerprint != fingerprint || entry.recorded_at.elapsed() >= PLATFORM_CACHE_TTL {
        // Keep the sequence watermark so older in-flight probes cannot resurrect
        // stale observations, while clearing the expired/mismatched platform value.
        entry.platform = None;
        return None;
    }
    Some(platform)
}

pub(super) fn clear_verified_platforms() {
    if let Ok(mut map) = verified_platforms().lock() {
        map.clear();
    }
}

pub(super) fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    super::is_stopping() || cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

#[derive(Clone, Copy)]
enum CommandMode {
    InspectConfig,
    Batch,
    Interactive,
    CachedPassword,
    ManagedTerminal,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum RawHostKeyPolicy {
    StrictYes,
    Ask,
    AcceptNew,
    No,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HostKeyPolicy {
    StrictYes,
    Ask,
}

impl RawHostKeyPolicy {
    fn from_ssh_g(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "yes" | "true" => Self::StrictYes,
            "ask" => Self::Ask,
            "accept-new" => Self::AcceptNew,
            "no" | "false" | "off" => Self::No,
            _ => Self::Unknown,
        }
    }

    /// Derive RouteSpan's interactive execution policy from the raw effective
    /// OpenSSH policy without ever weakening strict user/org settings or
    /// adopting `no` / `accept-new`.
    pub(super) fn interactive_execution_policy(self) -> HostKeyPolicy {
        match self {
            Self::Ask | Self::AcceptNew | Self::No => HostKeyPolicy::Ask,
            Self::StrictYes | Self::Unknown => HostKeyPolicy::StrictYes,
        }
    }
}

#[cfg(windows)]
pub(super) fn system_ssh_path() -> BridgeResult<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buffer = [0u16; 32768];
    // SAFETY: the system API receives a live, writable UTF-16 buffer.
    let count = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    if count == 0 || count >= buffer.len() {
        return Err("sshMissing".into());
    }
    Ok(PathBuf::from(std::ffi::OsString::from_wide(&buffer[..count])).join("OpenSSH/ssh.exe"))
}

#[cfg(test)]
fn command_with_mode(mode: CommandMode) -> BridgeResult<Command> {
    command_with_mode_and_policy(mode, HostKeyPolicy::Ask)
}

fn command_with_mode_and_policy(
    mode: CommandMode,
    host_key_policy: HostKeyPolicy,
) -> BridgeResult<Command> {
    #[cfg(windows)]
    let mut command = Command::new(system_ssh_path()?);
    #[cfg(not(windows))]
    let mut command = Command::new("ssh");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    command.arg(if matches!(mode, CommandMode::ManagedTerminal) {
        "-tt"
    } else {
        "-T"
    });
    command.args([
        "-oConnectTimeout=8",
        "-oConnectionAttempts=1",
        "-oServerAliveInterval=5",
        "-oServerAliveCountMax=2",
        "-oForwardAgent=no",
        "-oForwardX11=no",
        "-oPermitLocalCommand=no",
        "-oRemoteCommand=none",
        "-oControlMaster=no",
        "-oControlPath=none",
        "-oExitOnForwardFailure=yes",
        "-oForkAfterAuthentication=no",
    ]);
    match mode {
        CommandMode::InspectConfig => {
            // Leave StrictHostKeyChecking and BatchMode unset so `ssh -G` exposes
            // the user's and organization's true effective trust policy.
        }
        CommandMode::Batch => {
            command.args(["-oStrictHostKeyChecking=yes", "-oBatchMode=yes"]);
        }
        CommandMode::CachedPassword => {
            command.args([
                "-oStrictHostKeyChecking=yes",
                "-oBatchMode=no",
                "-oPasswordAuthentication=yes",
                "-oKbdInteractiveAuthentication=yes",
                "-oNumberOfPasswordPrompts=1",
                "-oPreferredAuthentications=publickey,keyboard-interactive,password",
            ]);
        }
        CommandMode::Interactive | CommandMode::ManagedTerminal => {
            let strict_option = match host_key_policy {
                HostKeyPolicy::StrictYes => "-oStrictHostKeyChecking=yes",
                HostKeyPolicy::Ask => "-oStrictHostKeyChecking=ask",
            };
            command.args([
                strict_option,
                "-oBatchMode=no",
                "-oPasswordAuthentication=yes",
                "-oKbdInteractiveAuthentication=yes",
                "-oNumberOfPasswordPrompts=3",
                "-oPreferredAuthentications=publickey,keyboard-interactive,password",
            ]);
        }
    }
    Ok(command)
}

#[cfg(test)]
pub fn command() -> Command {
    command_with_mode(CommandMode::Batch).unwrap()
}

pub fn safe_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

pub fn safe_ssh_user(value: &str) -> bool {
    if safe_name(value) {
        return true;
    }
    if value.is_empty() || value.len() > 253 {
        return false;
    }
    let Some((domain, account)) = value.split_once('\\') else {
        return false;
    };
    !account.contains('\\') && safe_name(domain) && safe_name(account)
}

pub fn safe_host(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && (value.parse::<std::net::IpAddr>().is_ok()
            || (value.as_bytes()[0].is_ascii_alphanumeric()
                && value.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')
                })))
}

pub fn aliases_from(text: &str) -> Vec<String> {
    let mut aliases = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let mut words = line
            .split(|c: char| c.is_whitespace() || c == '=')
            .filter(|s| !s.is_empty());
        if words.next().is_some_and(|s| s.eq_ignore_ascii_case("host")) {
            for alias in words {
                let alias = alias.trim_matches('"');
                if safe_name(alias)
                    && !aliases
                        .iter()
                        .any(|a: &String| a.eq_ignore_ascii_case(alias))
                {
                    aliases.push(alias.to_owned());
                }
            }
        }
    }
    aliases
}

fn config_text_at(path: &Path) -> BridgeResult<String> {
    if !path.exists() {
        return Ok(String::new());
    }
    let metadata = std::fs::metadata(path).map_err(|_| "sshConfigMissing")?;
    if metadata.len() > 1024 * 1024 {
        return Err("sshConfigUnsafe".into());
    }
    std::fs::read_to_string(path).map_err(|_| "sshConfigMissing".into())
}

#[derive(Debug, Clone)]
enum Connection {
    Config {
        alias: String,
        config: Option<PathBuf>,
    },
    Direct {
        host: String,
        user: Option<String>,
        port: u16,
        authentication: ManualAuthentication,
        identity_file: Option<PathBuf>,
    },
}

#[derive(Debug, Clone)]
struct ResolvedTarget {
    public: RemoteTarget,
    connection: Connection,
    config_path: PathBuf,
}

fn path_key(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(path.to_string_lossy().as_bytes()))[..16].to_owned()
}

fn target_id(source: RemoteTargetSource, path: &Path, name: &str) -> String {
    let source = match source {
        RemoteTargetSource::Openssh => "openssh",
        RemoteTargetSource::Vscode => "vscode",
        RemoteTargetSource::Mobaxterm => "mobaxterm",
        RemoteTargetSource::Manual => "manual",
    };
    format!("{source}|{}|{name}", path_key(path))
}

fn display_path(path: &Path) -> String {
    if let Some(home) = dirs::home_dir() {
        if let Ok(suffix) = path.strip_prefix(&home) {
            return format!("~{}{}", std::path::MAIN_SEPARATOR, suffix.display());
        }
    }
    path.to_string_lossy().into_owned()
}

#[derive(Debug, Default)]
struct EffectiveTargetMetadata {
    host: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    identity_file: Option<String>,
    authentication_method: SshAuthMethod,
    raw_host_key_policy: RawHostKeyPolicy,
    user_known_hosts_files: Vec<PathBuf>,
}

fn expand_ssh_config_path(raw: &str) -> Option<PathBuf> {
    let value = raw.trim().trim_matches('"');
    if value.is_empty() || value.eq_ignore_ascii_case("none") || value.chars().any(char::is_control)
    {
        return None;
    }
    if let Some(suffix) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
        .or_else(|| value.strip_prefix("%d/"))
        .or_else(|| value.strip_prefix("%d\\"))
    {
        Some(dirs::home_dir()?.join(suffix))
    } else {
        Some(PathBuf::from(value))
    }
}

fn parse_ssh_g_known_hosts_list(value: &str) -> Vec<PathBuf> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    // Split tokens while preserving paths that contain spaces (e.g.
    // `C:\Users\My Name/.ssh/known_hosts C:\Users\My Name/.ssh/known_hosts2`).
    let mut raw_tokens: Vec<String> = Vec::new();
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    let is_path_start = |slice: &str| -> bool {
        slice.starts_with("~/")
            || slice.starts_with("~\\")
            || slice.starts_with("%d/")
            || slice.starts_with("%d\\")
            || slice.starts_with('/')
            || (slice.len() >= 3
                && slice.as_bytes()[0].is_ascii_alphabetic()
                && slice.as_bytes()[1] == b':'
                && matches!(slice.as_bytes()[2], b'\\' | b'/'))
    };
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'"' {
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            raw_tokens.push(trimmed[start..i].to_owned());
            if i < bytes.len() {
                i += 1;
            }
        } else {
            let start = i;
            let mut end = i;
            while i < bytes.len() {
                if bytes[i].is_ascii_whitespace() {
                    let mut next = i;
                    while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                        next += 1;
                    }
                    if next >= bytes.len() || bytes[next] == b'"' || is_path_start(&trimmed[next..])
                    {
                        end = i;
                        i = next;
                        break;
                    }
                    i = next;
                } else {
                    i += 1;
                    end = i;
                }
            }
            if end > start {
                raw_tokens.push(trimmed[start..end].to_owned());
            }
        }
    }
    raw_tokens
        .into_iter()
        .filter_map(|tok| expand_ssh_config_path(&tok))
        .collect()
}

fn existing_identity_file(value: &str) -> Option<String> {
    let value = value.trim().trim_matches('"');
    if value.chars().any(char::is_control)
        || value.starts_with(r"\\?\")
        || value.starts_with("//?/")
        || value.starts_with(r"\\.\")
        || value.starts_with("//./")
    {
        return None;
    }
    let home = dirs::home_dir();
    let path = if let Some(suffix) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
        .or_else(|| value.strip_prefix("%d/"))
        .or_else(|| value.strip_prefix("%d\\"))
    {
        home?.join(suffix)
    } else {
        PathBuf::from(value)
    };
    if !path.is_file() {
        return None;
    }
    let canonical = path.canonicalize().unwrap_or(path);
    #[cfg(windows)]
    let canonical = {
        let value = canonical.to_str()?;
        if let Some(unc) = value.strip_prefix(r"\\?\UNC\") {
            PathBuf::from(format!(r"\\{unc}"))
        } else if let Some(drive) = value.strip_prefix(r"\\?\") {
            PathBuf::from(drive)
        } else {
            canonical
        }
    };
    Some(canonical.to_string_lossy().into_owned())
}

fn default_identity_file() -> Option<String> {
    let ssh = dirs::home_dir()?.join(".ssh");
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .into_iter()
        .find_map(|name| existing_identity_file(&ssh.join(name).to_string_lossy()))
}

fn effective_target_metadata(text: &str) -> BridgeResult<EffectiveTargetMetadata> {
    let mut metadata = EffectiveTargetMetadata::default();
    let mut pubkey_authentication = true;
    let mut password_authentication = true;
    let mut keyboard_interactive = true;
    let mut preferred_authentications: Option<Vec<String>> = None;

    for line in text.lines() {
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        let value = value.trim();
        match key {
            "user" if value.eq_ignore_ascii_case("root") => return Err("rootForbidden".into()),
            "user" if !safe_ssh_user(value) => return Err("sshConfigUnsafe".into()),
            "user" => metadata.user = Some(value.to_owned()),
            "hostname" if !(safe_name(value) || value.parse::<std::net::IpAddr>().is_ok()) => {
                return Err("sshConfigUnsafe".into());
            }
            "hostname" => metadata.host = Some(value.to_owned()),
            "port" => {
                metadata.port = Some(
                    value
                        .parse::<u16>()
                        .ok()
                        .filter(|port| *port > 0)
                        .ok_or("sshConfigUnsafe")?,
                );
            }
            "identityfile" if metadata.identity_file.is_none() => {
                metadata.identity_file = existing_identity_file(value);
            }
            "pubkeyauthentication" => pubkey_authentication = !value.eq_ignore_ascii_case("no"),
            "passwordauthentication" => password_authentication = !value.eq_ignore_ascii_case("no"),
            "kbdinteractiveauthentication" | "challengeresponseauthentication" => {
                keyboard_interactive = !value.eq_ignore_ascii_case("no");
            }
            "preferredauthentications" => {
                preferred_authentications = Some(
                    value
                        .split(',')
                        .map(|method| method.trim().to_ascii_lowercase())
                        .collect(),
                );
            }
            "localforward" | "remoteforward" | "dynamicforward" => {
                return Err("sshConfigUnsafe".into());
            }
            "stricthostkeychecking" => {
                metadata.raw_host_key_policy = RawHostKeyPolicy::from_ssh_g(value);
            }
            "userknownhostsfile" => {
                metadata.user_known_hosts_files = parse_ssh_g_known_hosts_list(value);
            }
            _ => (),
        }
    }

    metadata.authentication_method = if metadata.identity_file.is_some() {
        SshAuthMethod::IdentityFile
    } else if let Some(preferred) = preferred_authentications {
        if !preferred.iter().any(|method| method == "publickey")
            && preferred.iter().any(|method| method == "password")
        {
            SshAuthMethod::Password
        } else if !preferred.iter().any(|method| method == "publickey")
            && preferred
                .iter()
                .any(|method| method == "keyboard-interactive")
        {
            SshAuthMethod::KeyboardInteractive
        } else {
            SshAuthMethod::Unknown
        }
    } else if !pubkey_authentication && password_authentication {
        SshAuthMethod::Password
    } else if !pubkey_authentication && keyboard_interactive {
        SshAuthMethod::KeyboardInteractive
    } else if std::env::var_os("SSH_AUTH_SOCK").is_some() {
        SshAuthMethod::Agent
    } else {
        SshAuthMethod::Unknown
    };
    Ok(metadata)
}

fn host_pattern_matches(pattern: &str, alias: &str) -> bool {
    let pattern = pattern.as_bytes();
    let alias = alias.as_bytes();
    let mut matched = vec![false; alias.len() + 1];
    matched[0] = true;
    for byte in pattern {
        let mut next = vec![false; alias.len() + 1];
        match byte.to_ascii_lowercase() {
            b'*' => {
                next[0] = matched[0];
                for index in 1..=alias.len() {
                    next[index] = matched[index] || next[index - 1];
                }
            }
            b'?' => {
                next[1..].copy_from_slice(&matched[..alias.len()]);
            }
            expected => {
                for index in 1..=alias.len() {
                    next[index] =
                        matched[index - 1] && alias[index - 1].to_ascii_lowercase() == expected;
                }
            }
        }
        matched = next;
    }
    matched[alias.len()]
}

fn host_block_matches(value: &str, alias: &str) -> bool {
    let mut positive = false;
    for pattern in value.split_whitespace() {
        let (negated, pattern) = pattern
            .strip_prefix('!')
            .map_or((false, pattern), |pattern| (true, pattern));
        if host_pattern_matches(pattern.trim_matches('"'), alias) {
            if negated {
                return false;
            }
            positive = true;
        }
    }
    positive
}

fn config_line(line: &str) -> Option<(&str, &str)> {
    let line = line.split('#').next()?.trim();
    if line.is_empty() {
        return None;
    }
    let separator = line.find(|character: char| character.is_whitespace() || character == '=')?;
    let key = &line[..separator];
    let value = line[separator..]
        .trim_start_matches(|character: char| character.is_whitespace() || character == '=')
        .trim();
    (!key.is_empty() && !value.is_empty()).then_some((key, value))
}

fn config_target_metadata(text: &str, alias: &str) -> BridgeResult<EffectiveTargetMetadata> {
    let mut metadata = EffectiveTargetMetadata {
        host: Some(alias.to_owned()),
        port: Some(22),
        ..EffectiveTargetMetadata::default()
    };
    let mut active = true;
    let mut host_set = false;
    let mut port_set = false;
    let mut pubkey_authentication = None;
    let mut password_authentication = None;
    let mut keyboard_interactive = None;
    let mut preferred_authentications: Option<Vec<String>> = None;
    let mut identity_configured = false;

    for line in text.lines() {
        let Some((key, value)) = config_line(line) else {
            continue;
        };
        if key.eq_ignore_ascii_case("host") {
            active = host_block_matches(value, alias);
            continue;
        }
        if !active {
            continue;
        }
        if key.eq_ignore_ascii_case("hostname") && !host_set {
            let value = value.trim_matches('"');
            if !safe_host(value) {
                return Err("sshConfigUnsafe".into());
            }
            metadata.host = Some(value.to_owned());
            host_set = true;
        } else if key.eq_ignore_ascii_case("user") && metadata.user.is_none() {
            let value = value.trim_matches('"');
            if value.eq_ignore_ascii_case("root") {
                return Err("rootForbidden".into());
            }
            if !safe_ssh_user(value) {
                return Err("sshConfigUnsafe".into());
            }
            metadata.user = Some(value.to_owned());
        } else if key.eq_ignore_ascii_case("port") && !port_set {
            metadata.port = Some(
                value
                    .parse::<u16>()
                    .ok()
                    .filter(|port| *port > 0)
                    .ok_or("sshConfigUnsafe")?,
            );
            port_set = true;
        } else if key.eq_ignore_ascii_case("identityfile") && metadata.identity_file.is_none() {
            identity_configured = true;
            metadata.identity_file = existing_identity_file(value);
        } else if key.eq_ignore_ascii_case("pubkeyauthentication")
            && pubkey_authentication.is_none()
        {
            pubkey_authentication = Some(!value.eq_ignore_ascii_case("no"));
        } else if key.eq_ignore_ascii_case("passwordauthentication")
            && password_authentication.is_none()
        {
            password_authentication = Some(!value.eq_ignore_ascii_case("no"));
        } else if (key.eq_ignore_ascii_case("kbdinteractiveauthentication")
            || key.eq_ignore_ascii_case("challengeresponseauthentication"))
            && keyboard_interactive.is_none()
        {
            keyboard_interactive = Some(!value.eq_ignore_ascii_case("no"));
        } else if key.eq_ignore_ascii_case("preferredauthentications")
            && preferred_authentications.is_none()
        {
            preferred_authentications = Some(
                value
                    .split(',')
                    .map(|method| method.trim().to_ascii_lowercase())
                    .collect(),
            );
        }
    }

    if !identity_configured && pubkey_authentication != Some(false) {
        metadata.identity_file = default_identity_file();
    }

    metadata.authentication_method = if metadata.identity_file.is_some() {
        SshAuthMethod::IdentityFile
    } else if let Some(preferred) = preferred_authentications {
        if !preferred.iter().any(|method| method == "publickey")
            && preferred.iter().any(|method| method == "password")
        {
            SshAuthMethod::Password
        } else if !preferred.iter().any(|method| method == "publickey")
            && preferred
                .iter()
                .any(|method| method == "keyboard-interactive")
        {
            SshAuthMethod::KeyboardInteractive
        } else {
            SshAuthMethod::Unknown
        }
    } else if pubkey_authentication == Some(false) && password_authentication != Some(false) {
        SshAuthMethod::Password
    } else if pubkey_authentication == Some(false) && keyboard_interactive != Some(false) {
        SshAuthMethod::KeyboardInteractive
    } else if std::env::var_os("SSH_AUTH_SOCK").is_some() {
        SshAuthMethod::Agent
    } else {
        SshAuthMethod::Unknown
    };
    Ok(metadata)
}

fn config_targets(
    path: &Path,
    source: RemoteTargetSource,
    source_label: &str,
    can_open_vscode: bool,
    can_open_mobaxterm: bool,
) -> BridgeResult<Vec<ResolvedTarget>> {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let config_text = config_text_at(path)?;
    Ok(aliases_from(&config_text)
        .into_iter()
        .map(|alias| {
            let config = (source == RemoteTargetSource::Vscode).then_some(canonical.clone());
            let metadata = config_target_metadata(&config_text, &alias).unwrap_or_else(|_| {
                EffectiveTargetMetadata {
                    host: Some(alias.clone()),
                    port: Some(22),
                    ..EffectiveTargetMetadata::default()
                }
            });
            ResolvedTarget {
                public: RemoteTarget {
                    id: target_id(source, &canonical, &alias),
                    display_name: alias.clone(),
                    source,
                    source_label: source_label.into(),
                    config_path: display_path(&canonical),
                    ssh_alias: Some(alias.clone()),
                    host: metadata.host,
                    user: metadata.user,
                    port: metadata.port,
                    identity_file: metadata.identity_file,
                    authentication_method: metadata.authentication_method,
                    available: true,
                    compatibility: RemoteTargetCompatibility::Compatible,
                    unavailable_reason: None,
                    can_open_vscode,
                    can_open_mobaxterm,
                },
                connection: Connection::Config { alias, config },
                config_path: canonical.clone(),
            }
        })
        .collect())
}

fn discovered() -> BridgeResult<Vec<ResolvedTarget>> {
    let can_open_mobaxterm = mobaxterm::available();
    let default = dirs::home_dir()
        .ok_or("sshConfigMissing")?
        .join(".ssh/config");
    let vscode_setting = super::vscode::custom_ssh_config();
    let vscode_config = vscode_setting.as_ref().ok().and_then(|path| path.clone());
    let default_canonical = default.canonicalize().ok();
    let vscode_uses_default = vscode_setting.is_ok()
        && (vscode_config.is_none()
            || (default_canonical.is_some()
                && vscode_config.as_ref() == default_canonical.as_ref()));
    let mut result = config_targets(
        &default,
        RemoteTargetSource::Openssh,
        "OpenSSH",
        vscode_uses_default,
        can_open_mobaxterm,
    )?;
    if let Some(path) = vscode_config {
        if default_canonical.as_ref() != Some(&path) {
            result.extend(config_targets(
                &path,
                RemoteTargetSource::Vscode,
                "VS Code Remote",
                true,
                can_open_mobaxterm,
            )?);
        }
    }
    for path in mobaxterm::config_paths() {
        let Ok(sessions) = mobaxterm::sessions(&path) else {
            // MobaXterm is an optional source. A malformed or unreadable INI
            // must not hide otherwise valid OpenSSH or VS Code targets.
            continue;
        };
        for session in sessions {
            let compatible = session.compatible;
            let public = RemoteTarget {
                id: target_id(RemoteTargetSource::Mobaxterm, &path, &session.name),
                display_name: session.name.clone(),
                source: RemoteTargetSource::Mobaxterm,
                source_label: "MobaXterm".into(),
                config_path: display_path(&path),
                ssh_alias: None,
                host: session.host.clone(),
                user: session.user.clone(),
                port: session.port,
                identity_file: None,
                authentication_method: SshAuthMethod::Unknown,
                available: compatible,
                compatibility: if compatible {
                    RemoteTargetCompatibility::Compatible
                } else {
                    RemoteTargetCompatibility::Unsupported
                },
                unavailable_reason: (!compatible).then(|| "mobaSessionUnsupported".into()),
                can_open_vscode: false,
                can_open_mobaxterm,
            };
            if let (Some(host), Some(user), Some(port)) = (session.host, session.user, session.port)
            {
                result.push(ResolvedTarget {
                    public,
                    connection: Connection::Direct {
                        host,
                        user: Some(user),
                        port,
                        authentication: ManualAuthentication::Automatic,
                        identity_file: None,
                    },
                    config_path: path.clone(),
                });
            } else {
                result.push(ResolvedTarget {
                    public,
                    connection: Connection::Direct {
                        host: String::new(),
                        user: None,
                        port: 0,
                        authentication: ManualAuthentication::Automatic,
                        identity_file: None,
                    },
                    config_path: path.clone(),
                });
            }
        }
    }
    for connection in connections::all()? {
        let mut public = connections::target(&connection);
        public.can_open_mobaxterm = can_open_mobaxterm;
        // Remote - SSH accepts a structured direct authority. A non-default
        // identity or a different config cannot be silently dropped at launch.
        if let Some(alias) = result.iter().find(|candidate| {
            candidate.public.can_open_vscode
                && candidate.public.ssh_alias.is_some()
                && candidate.public.host == public.host
                && candidate.public.user == public.user
                && candidate.public.port == public.port
                && candidate.public.identity_file == public.identity_file
        }) {
            public.ssh_alias = alias.public.ssh_alias.clone();
            public.can_open_vscode = public.available;
        } else {
            public.can_open_vscode =
                super::vscode::supports_direct_target(&public, vscode_uses_default);
        }
        result.push(ResolvedTarget {
            public,
            connection: Connection::Direct {
                host: connection.host,
                user: connection.user,
                port: connection.port,
                authentication: connection.authentication,
                identity_file: connection.identity_file.map(PathBuf::from),
            },
            config_path: PathBuf::new(),
        });
    }
    Ok(result)
}

pub fn targets() -> BridgeResult<Vec<RemoteTarget>> {
    Ok(discovered()?
        .into_iter()
        .map(|target| target.public)
        .collect())
}

pub fn target(id: &str) -> BridgeResult<RemoteTarget> {
    discovered()?
        .into_iter()
        .find(|target| target.public.id == id)
        .map(|target| target.public)
        .ok_or_else(|| "invalidTarget".into())
}

pub fn target_config_path(id: &str) -> BridgeResult<PathBuf> {
    let path = resolve(id)?.config_path;
    if !path.is_absolute() || !path.is_file() {
        return Err("sshConfigMissing".into());
    }
    Ok(path)
}

fn resolve(id: &str) -> BridgeResult<ResolvedTarget> {
    discovered()?
        .into_iter()
        .find(|target| target.public.id == id)
        .ok_or_else(|| "invalidTarget".into())
}

fn resolved_target_command(
    target: &ResolvedTarget,
    mode: CommandMode,
) -> BridgeResult<(Command, String)> {
    resolved_target_command_with_policy(target, mode, HostKeyPolicy::Ask)
}

fn resolved_target_command_with_policy(
    target: &ResolvedTarget,
    mode: CommandMode,
    host_key_policy: HostKeyPolicy,
) -> BridgeResult<(Command, String)> {
    if !target.public.available
        || target.public.compatibility != RemoteTargetCompatibility::Compatible
    {
        return Err(target
            .public
            .unavailable_reason
            .clone()
            .unwrap_or_else(|| "targetUnsupported".into()));
    }
    let mut cmd = command_with_mode_and_policy(mode, host_key_policy)?;
    let destination = match &target.connection {
        Connection::Config { alias, config } => {
            if let Some(path) = config {
                cmd.arg("-F").arg(path);
            }
            alias.clone()
        }
        Connection::Direct {
            host,
            user,
            port,
            authentication,
            identity_file,
        } => {
            if !safe_host(host)
                || user.as_deref().is_some_and(|user| !safe_ssh_user(user))
                || *port == 0
            {
                return Err("mobaSessionUnsupported".into());
            }
            cmd.arg("-p").arg(port.to_string());
            if let Some(user) = user {
                cmd.arg("-l").arg(user);
            }
            if *authentication == ManualAuthentication::Password {
                cmd.args([
                    "-oPubkeyAuthentication=no",
                    "-oPreferredAuthentications=keyboard-interactive,password",
                ]);
            }
            if let Some(identity_file) = identity_file {
                let metadata =
                    std::fs::symlink_metadata(identity_file).map_err(|_| "identityFileInvalid")?;
                if !identity_file.is_absolute()
                    || !metadata.is_file()
                    || metadata.file_type().is_symlink()
                {
                    return Err("identityFileInvalid".into());
                }
                cmd.arg("-oIdentitiesOnly=yes").arg("-i").arg(identity_file);
            }
            host.clone()
        }
    };
    Ok((cmd, destination))
}

pub fn launch_mobaxterm_target(id: &str) -> BridgeResult<()> {
    let target = resolve(id)?;
    if !target.public.available
        || target.public.compatibility != RemoteTargetCompatibility::Compatible
    {
        return Err("mobaSessionUnsupported".into());
    }
    if target.public.source == RemoteTargetSource::Mobaxterm {
        mobaxterm::launch(&target.config_path, &target.public.display_name)
    } else {
        mobaxterm::launch_application()
    }
}

#[cfg(windows)]
fn remote_resolved_target_command(
    target: &ResolvedTarget,
    fingerprint: &str,
) -> BridgeResult<(Command, String)> {
    let Some((password, entropy)) = super::credential_cache::terminal_payload(fingerprint)? else {
        return resolved_target_command(target, CommandMode::Batch);
    };
    askpass_target_command(target, password, entropy)
}

#[cfg(windows)]
fn askpass_target_command(
    target: &ResolvedTarget,
    password: String,
    entropy: String,
) -> BridgeResult<(Command, String)> {
    let (mut command, destination) = resolved_target_command(target, CommandMode::CachedPassword)?;
    let askpass = std::env::current_exe().map_err(|_| "processFailed")?;
    command
        .env("PROXYENV_SSH_ASKPASS", "1")
        .env("PROXYENV_SSH_PASSWORD", password)
        .env("PROXYENV_SSH_PASSWORD_ENTROPY", entropy)
        .env("SSH_ASKPASS", askpass)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env("DISPLAY", "proxyenv:0");
    Ok((command, destination))
}

#[cfg(not(windows))]
fn remote_resolved_target_command(
    target: &ResolvedTarget,
    _fingerprint: &str,
) -> BridgeResult<(Command, String)> {
    resolved_target_command(target, CommandMode::Batch)
}

pub(super) struct InteractiveTargetSpec {
    pub(super) command: Command,
    pub(super) destination: String,
    pub(super) host_key_policy: HostKeyPolicy,
    pub(super) host: String,
    pub(super) user: String,
    pub(super) port: u16,
    pub(super) user_known_hosts_files: Vec<PathBuf>,
}

pub(super) fn interactive_target_command(
    id: &str,
    expected_fingerprint: Option<&str>,
) -> BridgeResult<InteractiveTargetSpec> {
    let resolved = resolve(id)?;
    let effective = effective_resolved_target(&resolved)?;
    let bound = BoundTarget::from_effective(resolved, &effective)?;
    if let Some(fingerprint) = expected_fingerprint {
        bound.check_fingerprint(fingerprint)?;
    }
    let (mut command, destination) = resolved_target_command_with_policy(
        &bound.target,
        CommandMode::Interactive,
        bound.host_key_policy,
    )?;
    bound.pin_endpoint(&mut command);
    Ok(InteractiveTargetSpec {
        command,
        destination,
        host_key_policy: bound.host_key_policy,
        host: bound.host,
        user: bound.user,
        port: bound.port,
        user_known_hosts_files: bound.user_known_hosts_files,
    })
}

#[cfg(windows)]
fn powershell_terminal_command(
    ssh_command: &Command,
    credential: Option<(String, String)>,
) -> BridgeResult<Command> {
    let launch = serde_json::json!({
        "program": ssh_command.get_program().to_string_lossy(),
        "arguments": ssh_command
            .get_args()
            .map(|argument| argument.to_string_lossy())
            .collect::<Vec<_>>(),
    });
    let payload = serde_json::to_string(&launch).map_err(|_| "stateUnavailable")?;
    let powershell = std::path::PathBuf::from(
        std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()),
    )
    .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let mut terminal = Command::new(powershell);
    terminal
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NoExit",
            "-Command",
            "$ErrorActionPreference='Stop'; $launch=ConvertFrom-Json -InputObject $env:PROXYENV_SSH_LAUNCH; Remove-Item Env:PROXYENV_SSH_LAUNCH -ErrorAction SilentlyContinue; $Host.UI.RawUI.WindowTitle='RouteSpan Proxy Terminal'; [string[]]$sshArguments=$launch.arguments; & ([string]$launch.program) @sshArguments; Remove-Item Env:PROXYENV_SSH_PASSWORD,Env:PROXYENV_SSH_PASSWORD_ENTROPY,Env:PROXYENV_SSH_ASKPASS,Env:SSH_ASKPASS,Env:SSH_ASKPASS_REQUIRE,Env:DISPLAY -ErrorAction SilentlyContinue; if ($LASTEXITCODE -ne 0) { Write-Host ''; Write-Host ('OpenSSH exited with code {0}.' -f $LASTEXITCODE) -ForegroundColor Red }",
        ])
        .env("PROXYENV_SSH_LAUNCH", payload);
    if let Some((password, entropy)) = credential {
        let askpass = std::env::current_exe().map_err(|_| "processFailed")?;
        terminal
            .env("PROXYENV_SSH_ASKPASS", "1")
            .env("PROXYENV_SSH_PASSWORD", password)
            .env("PROXYENV_SSH_PASSWORD_ENTROPY", entropy)
            .env("SSH_ASKPASS", askpass)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env("DISPLAY", "proxyenv:0");
    } else {
        for name in [
            "PROXYENV_SSH_ASKPASS",
            "PROXYENV_SSH_PASSWORD",
            "PROXYENV_SSH_PASSWORD_ENTROPY",
            "SSH_ASKPASS",
            "SSH_ASKPASS_REQUIRE",
            "DISPLAY",
        ] {
            terminal.env_remove(name);
        }
    }
    Ok(terminal)
}

#[cfg(windows)]
fn quote_windows_argument(argument: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;

    let argument = argument.encode_wide().collect::<Vec<_>>();
    let must_quote = argument.is_empty()
        || argument
            .iter()
            .any(|character| matches!(*character, 0x20 | 0x09 | 0x22));
    if !must_quote {
        return argument;
    }
    let mut quoted = vec![b'"' as u16];
    let mut backslashes = 0usize;
    for character in argument {
        if character == b'\\' as u16 {
            backslashes += 1;
        } else if character == b'"' as u16 {
            quoted.extend(std::iter::repeat_n(b'\\' as u16, backslashes * 2 + 1));
            quoted.push(character);
            backslashes = 0;
        } else {
            quoted.extend(std::iter::repeat_n(b'\\' as u16, backslashes));
            quoted.push(character);
            backslashes = 0;
        }
    }
    quoted.extend(std::iter::repeat_n(b'\\' as u16, backslashes * 2));
    quoted.push(b'"' as u16);
    quoted
}

#[cfg(windows)]
fn command_line(command: &Command) -> Vec<u16> {
    let mut line = quote_windows_argument(command.get_program());
    for argument in command.get_args() {
        line.push(b' ' as u16);
        line.extend(quote_windows_argument(argument));
    }
    line.push(0);
    line
}

#[cfg(windows)]
fn environment_block(command: &Command) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;

    let mut environment = std::env::vars_os().collect::<Vec<_>>();
    for (name, value) in command.get_envs() {
        environment.retain(|(existing, _)| {
            !existing
                .to_string_lossy()
                .eq_ignore_ascii_case(&name.to_string_lossy())
        });
        if let Some(value) = value {
            environment.push((name.to_os_string(), value.to_os_string()));
        }
    }
    environment.sort_by(|left, right| {
        left.0
            .to_string_lossy()
            .to_lowercase()
            .cmp(&right.0.to_string_lossy().to_lowercase())
    });
    let mut block = Vec::new();
    for (name, value) in environment {
        block.extend(name.encode_wide());
        block.push(b'=' as u16);
        block.extend(value.encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}

#[cfg(windows)]
fn spawn_new_console(command: &Command) -> BridgeResult<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        core::{PCWSTR, PWSTR},
        Win32::{
            Foundation::CloseHandle,
            System::Threading::{
                CreateProcessW, CREATE_NEW_CONSOLE, CREATE_UNICODE_ENVIRONMENT,
                PROCESS_INFORMATION, STARTUPINFOW,
            },
        },
    };

    let mut program = command.get_program().encode_wide().collect::<Vec<_>>();
    program.push(0);
    let mut command_line = command_line(command);
    let environment = environment_block(command);
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..STARTUPINFOW::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessW(
            PCWSTR(program.as_ptr()),
            Some(PWSTR(command_line.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NEW_CONSOLE | CREATE_UNICODE_ENVIRONMENT,
            Some(environment.as_ptr().cast()),
            PCWSTR::null(),
            &startup,
            &mut process,
        )
        .map_err(|_| "processFailed")?;
        let _ = CloseHandle(process.hThread);
        let _ = CloseHandle(process.hProcess);
    }
    Ok(())
}

pub fn launch_managed_terminal(
    target_id: &str,
    session_id: &str,
    fingerprint: &str,
) -> BridgeResult<()> {
    launch_terminal(
        target_id,
        fingerprint,
        Some(linux::managed_terminal_remote_command(session_id)?),
    )
}

pub fn launch_manual_terminal(target_id: &str, fingerprint: &str) -> BridgeResult<()> {
    launch_terminal(target_id, fingerprint, None)
}

fn launch_terminal(
    target_id: &str,
    fingerprint: &str,
    remote_command: Option<String>,
) -> BridgeResult<()> {
    #[cfg(windows)]
    {
        let bound = BoundTarget::capture_connected(target_id, fingerprint)?;
        let (mut command, destination) = resolved_target_command_with_policy(
            &bound.target,
            CommandMode::ManagedTerminal,
            bound.host_key_policy,
        )?;
        bound.pin_endpoint(&mut command);
        command.arg("-oClearAllForwardings=yes").arg(destination);
        if let Some(remote_command) = remote_command {
            command.arg(remote_command);
        }
        let credential = super::credential_cache::terminal_payload(fingerprint)?;
        let terminal = powershell_terminal_command(&command, credential)?;
        spawn_new_console(&terminal)
    }
    #[cfg(not(windows))]
    {
        let _ = (target_id, fingerprint, remote_command);
        Err("processFailed".into())
    }
}

// Reuse OpenSSH's resolution for IdentityFile, ProxyJump and ssh-agent. Refuse
// preconfigured forwards so a bridge can only open the reviewed endpoints.
pub fn validate_target(target_id: &str) -> BridgeResult<()> {
    effective_target(target_id).map(|_| ())
}
pub fn fingerprint(target_id: &str) -> BridgeResult<String> {
    fingerprint_cancellable(target_id, None)
}

pub(super) fn fingerprint_cancellable(
    target_id: &str,
    cancelled: Option<&AtomicBool>,
) -> BridgeResult<String> {
    if is_cancelled(cancelled) {
        return Err("operationCancelled".into());
    }
    let effective = effective_resolved_target_before_cancellable(
        &resolve(target_id)?,
        Instant::now() + Duration::from_secs(12),
        cancelled,
    )?;
    Ok(config_fingerprint(target_id, &effective))
}

fn config_fingerprint(target_id: &str, effective: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(format!("{target_id}\n{effective}")))
}

pub fn non_interactive_auth_method(target_id: &str) -> SshAuthMethod {
    let Ok(effective) = effective_target(target_id) else {
        return SshAuthMethod::Unknown;
    };
    effective_target_metadata(&effective)
        .map(|metadata| metadata.authentication_method)
        .unwrap_or_default()
}
fn effective_target(target_id: &str) -> BridgeResult<String> {
    effective_resolved_target(&resolve(target_id)?)
}

fn effective_resolved_target(target: &ResolvedTarget) -> BridgeResult<String> {
    effective_resolved_target_before(target, Instant::now() + Duration::from_secs(12))
}

fn effective_resolved_target_before(
    target: &ResolvedTarget,
    deadline: Instant,
) -> BridgeResult<String> {
    effective_resolved_target_before_cancellable(target, deadline, None)
}

fn effective_resolved_target_before_cancellable(
    target: &ResolvedTarget,
    deadline: Instant,
    cancelled: Option<&AtomicBool>,
) -> BridgeResult<String> {
    let (mut cmd, destination) = resolved_target_command(target, CommandMode::InspectConfig)?;
    cmd.args(["-G", &destination]);
    let text = output_before_cancellable(cmd, None, deadline, cancelled)?;
    effective_target_metadata(&text)?;
    Ok(text)
}

pub(super) struct BoundTarget {
    target: ResolvedTarget,
    fingerprint: String,
    host: String,
    user: String,
    port: u16,
    host_key_policy: HostKeyPolicy,
    identity_file: Option<String>,
    user_known_hosts_files: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(super) enum HandshakePurpose {
    Forward,
    ListenerProbe,
    ManagedTerminal,
}

/// Proof of an actual controlled OpenSSH handshake bound to the exact target,
/// generation, approved Ed25519 host key, operation purpose, owned process PID,
/// and expiry deadline. Only the trusted SSH handshake boundary (or tests) may
/// construct this value.
pub(super) struct VerifiedHostIdentity<'a> {
    binding: &'a BoundTarget,
    generation: u64,
    key_sha256: [u8; 32],
    purpose: HandshakePurpose,
    process_id: u32,
    expires_at: Instant,
}

impl<'a> VerifiedHostIdentity<'a> {
    pub(super) fn key_for(&self, target: &BoundTarget, generation: u64) -> BridgeResult<[u8; 32]> {
        if self.binding.fingerprint != target.fingerprint
            || self.generation != generation
            || Instant::now() >= self.expires_at
        {
            return Err("hostKey".into());
        }
        Ok(self.key_sha256)
    }

    pub(super) fn key_for_purpose(
        &self,
        target: &BoundTarget,
        generation: u64,
        purpose: HandshakePurpose,
    ) -> BridgeResult<[u8; 32]> {
        if self.purpose != purpose || self.process_id == 0 {
            return Err("hostKey".into());
        }
        self.key_for(target, generation)
    }

    #[cfg(windows)]
    pub(super) fn issue_from_verified_handshake(
        binding: &'a BoundTarget,
        generation: u64,
        key_sha256: [u8; 32],
        purpose: HandshakePurpose,
        process_id: u32,
        expires_at: Instant,
    ) -> BridgeResult<Self> {
        if process_id == 0 || Instant::now() >= expires_at {
            return Err("hostKey".into());
        }
        Ok(Self {
            binding,
            generation,
            key_sha256,
            purpose,
            process_id,
            expires_at,
        })
    }

    #[cfg(test)]
    pub(super) fn fixture(binding: &'a BoundTarget, generation: u64, key_sha256: [u8; 32]) -> Self {
        Self {
            binding,
            generation,
            key_sha256,
            purpose: HandshakePurpose::Forward,
            process_id: 1,
            expires_at: Instant::now() + Duration::from_secs(300),
        }
    }
}

impl BoundTarget {
    pub(super) fn capture_connected(id: &str, fingerprint: &str) -> BridgeResult<Self> {
        Self::capture_connected_cancellable(id, fingerprint, None)
    }

    pub(super) fn capture_connected_cancellable(
        id: &str,
        fingerprint: &str,
        cancelled: Option<&AtomicBool>,
    ) -> BridgeResult<Self> {
        if is_cancelled(cancelled) {
            return Err("operationCancelled".into());
        }
        let resolved = resolve(id)?;
        let effective = effective_resolved_target_before_cancellable(
            &resolved,
            Instant::now() + Duration::from_secs(12),
            cancelled,
        )?;
        let target = Self::from_effective(resolved, &effective)?;
        target.check_fingerprint(fingerprint)?;
        Ok(target)
    }

    pub(super) fn checked_config_fingerprint(&self, effective: &str) -> BridgeResult<&str> {
        self.check_fingerprint(&config_fingerprint(&self.target.public.id, effective))?;
        Ok(&self.fingerprint)
    }

    pub(super) fn capture_with_effective(
        id: &str,
        cancelled: Option<&AtomicBool>,
    ) -> BridgeResult<(Self, String)> {
        if is_cancelled(cancelled) {
            return Err("operationCancelled".into());
        }
        let resolved = resolve(id)?;
        let effective = effective_resolved_target_before_cancellable(
            &resolved,
            Instant::now() + Duration::from_secs(12),
            cancelled,
        )?;
        let target = Self::from_effective(resolved, &effective)?;
        Ok((target, effective))
    }

    pub(super) fn identity_file(&self) -> Option<&str> {
        self.identity_file.as_deref()
    }

    pub(super) fn config_fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub(super) fn public_target(&self) -> &RemoteTarget {
        &self.target.public
    }

    pub(super) fn endpoint_identity(&self) -> (&str, &str, u16) {
        (&self.host, &self.user, self.port)
    }

    #[cfg(test)]
    pub(super) fn from_effective_for_test(
        public: RemoteTarget,
        effective: &str,
    ) -> BridgeResult<Self> {
        let resolved = ResolvedTarget {
            config_path: PathBuf::from(&public.config_path),
            connection: Connection::Config {
                alias: public.ssh_alias.clone().unwrap_or_else(|| "fixture".into()),
                config: Some(PathBuf::from(&public.config_path)),
            },
            public,
        };
        Self::from_effective(resolved, effective)
    }

    #[cfg(test)]
    pub(super) fn fixture(id: &str, effective: &str) -> BridgeResult<Self> {
        let test_connection = connections::ManualConnection {
            id: id.to_owned(),
            display_name: "Windows plan fixture".into(),
            host: "fixture.example".into(),
            user: None,
            port: 22,
            authentication: ManualAuthentication::Automatic,
            identity_file: None,
        };
        Self::from_effective(
            ResolvedTarget {
                public: connections::target(&test_connection),
                connection: Connection::Config {
                    alias: id.to_owned(),
                    config: None,
                },
                config_path: PathBuf::new(),
            },
            effective,
        )
    }

    fn from_resolved(target: ResolvedTarget) -> BridgeResult<Self> {
        let effective = effective_resolved_target(&target)?;
        Self::from_effective(target, &effective)
    }

    fn from_effective(target: ResolvedTarget, effective: &str) -> BridgeResult<Self> {
        let metadata = effective_target_metadata(effective)?;
        Ok(Self {
            fingerprint: config_fingerprint(&target.public.id, effective),
            target,
            host: metadata.host.ok_or("sshConfigUnsafe")?,
            user: metadata.user.ok_or("sshConfigUnsafe")?,
            port: metadata.port.ok_or("sshConfigUnsafe")?,
            host_key_policy: metadata.raw_host_key_policy.interactive_execution_policy(),
            identity_file: metadata.identity_file,
            user_known_hosts_files: metadata.user_known_hosts_files,
        })
    }

    fn map_host_key_error(&self, code: String) -> String {
        if code == "hostKey" && self.host_key_policy == HostKeyPolicy::StrictYes {
            "hostKeyStrict".into()
        } else {
            code
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn check_resolved(&self, current: &ResolvedTarget, deadline: Instant) -> BridgeResult<()> {
        self.check_resolved_cancellable(current, deadline, None)
    }

    fn check_resolved_cancellable(
        &self,
        current: &ResolvedTarget,
        deadline: Instant,
        cancelled: Option<&AtomicBool>,
    ) -> BridgeResult<()> {
        if current.public.id != self.target.public.id {
            return Err("sshConfigChanged".into());
        }
        self.checked_config_fingerprint(&effective_resolved_target_before_cancellable(
            current, deadline, cancelled,
        )?)
        .map(|_| ())
    }

    fn check_fingerprint(&self, fingerprint: &str) -> BridgeResult<()> {
        if self.fingerprint != fingerprint {
            return Err("sshConfigChanged".into());
        }
        Ok(())
    }

    fn check_current(&self) -> BridgeResult<()> {
        self.check_current_before_cancellable(Instant::now() + Duration::from_secs(12), None)
    }

    fn check_current_cancellable(&self, cancelled: Option<&AtomicBool>) -> BridgeResult<()> {
        self.check_current_before_cancellable(Instant::now() + Duration::from_secs(12), cancelled)
    }

    fn check_current_before_cancellable(
        &self,
        deadline: Instant,
        cancelled: Option<&AtomicBool>,
    ) -> BridgeResult<()> {
        if is_cancelled(cancelled) {
            return Err("operationCancelled".into());
        }
        let current = resolve(&self.target.public.id).map_err(|code| {
            if code == "invalidTarget" {
                "sshConfigChanged".into()
            } else {
                code
            }
        })?;
        self.check_resolved_cancellable(&current, deadline, cancelled)
    }

    fn pin_endpoint(&self, command: &mut Command) {
        if matches!(&self.target.connection, Connection::Config { .. }) {
            // Keep the alias for its SSH options, but do not let a late edit
            // of HostName, User, or Port redirect a command after verification.
            let (host, user, port) = self.endpoint_identity();
            command.args([
                format!("-oHostName={host}"),
                format!("-oUser={user}"),
                format!("-oPort={port}"),
            ]);
        }
    }

    fn remote_command(&self) -> BridgeResult<(Command, String)> {
        self.check_current()?;
        self.build_remote_command()
    }

    fn build_remote_command(&self) -> BridgeResult<(Command, String)> {
        let (mut command, destination) =
            remote_resolved_target_command(&self.target, &self.fingerprint)?;
        self.pin_endpoint(&mut command);
        Ok((command, destination))
    }
}

#[cfg(windows)]
pub(super) fn probe_target_platform(
    id: String,
    probe_id: Option<String>,
) -> BridgeResult<super::TargetPlatformProbe> {
    probe_with_login_cancellable_and_id(id, probe_id.as_deref(), None, None)
}

#[cfg(windows)]
pub(super) fn probe_with_login_cancellable(
    id: String,
    login: Option<(&str, Option<&super::credential_cache::ProtectedPassword>)>,
    cancel: Option<Arc<AtomicBool>>,
) -> BridgeResult<super::TargetPlatformProbe> {
    probe_with_login_cancellable_and_id(id, None, login, cancel)
}

#[cfg(windows)]
fn probe_with_login_cancellable_and_id(
    id: String,
    probe_id: Option<&str>,
    login: Option<(&str, Option<&super::credential_cache::ProtectedPassword>)>,
    cancel: Option<Arc<AtomicBool>>,
) -> BridgeResult<super::TargetPlatformProbe> {
    use super::target_os::windows::{self, WindowsProbeReason, WindowsTargetProbe};
    use super::{TargetPlatform, TargetPlatformProbe};

    let registration = ActiveProbeRegistration::register(&id, probe_id, cancel);
    let cancel_flag = Arc::clone(&registration.flag);
    let obs_seq = begin_platform_observation();
    let deadline = Instant::now() + windows::PROBE_BUDGET;
    let detect = || -> BridgeResult<(TargetPlatform, WindowsTargetProbe, Option<String>)> {
        if is_cancelled(Some(cancel_flag.as_ref())) {
            return Err("operationCancelled".into());
        }
        let target = resolve(&id)?;
        let effective =
            effective_resolved_target_before_cancellable(&target, deadline, Some(&cancel_flag))?;
        if !windows::allows_direct_probe(&effective) {
            return Ok((
                TargetPlatform::Unknown,
                WindowsTargetProbe::Unknown {
                    reason: WindowsProbeReason::SshConfigUnsupported,
                },
                None,
            ));
        }
        let target = BoundTarget::from_effective(target, &effective)?;
        if let Some((fingerprint, _)) = login {
            target.check_fingerprint(fingerprint)?;
        }
        let mut first_remote_call = true;
        let mut run = |remote_command: &str| {
            if is_cancelled(Some(cancel_flag.as_ref())) {
                return Err("operationCancelled".into());
            }
            if first_remote_call {
                first_remote_call = false;
            } else {
                target.check_current_before_cancellable(deadline, Some(&cancel_flag))?;
            }
            let (mut command, destination) = match login {
                Some((fingerprint, Some(password))) => {
                    let (cipher, entropy) = password.askpass_payload(fingerprint);
                    let (mut command, destination) =
                        askpass_target_command(&target.target, cipher, entropy)?;
                    target.pin_endpoint(&mut command);
                    (command, destination)
                }
                Some((_, None)) => {
                    let (mut command, destination) =
                        resolved_target_command(&target.target, CommandMode::Batch)?;
                    target.pin_endpoint(&mut command);
                    (command, destination)
                }
                None => target.build_remote_command()?,
            };
            command
                .args(windows::SSH_READ_ONLY_OPTIONS)
                .arg(destination)
                .arg(remote_command);
            super::target_os::windows_bridge::capture_ssh_probe_cancellable(
                command,
                deadline,
                Some(&cancel_flag),
            )
        };
        let platform = run(TargetOs::PROBE_COMMAND)
            .and_then(|reply| reply.uname())
            .map_err(|code| target.map_host_key_error(code))?;
        if platform != TargetPlatform::Unknown {
            target.check_current_before_cancellable(deadline, Some(&cancel_flag))?;
            return Ok((
                platform,
                WindowsTargetProbe::Unknown {
                    reason: WindowsProbeReason::NoReply,
                },
                Some(target.fingerprint.clone()),
            ));
        }
        let result = windows::probe(run).map_err(|code| target.map_host_key_error(code))?;
        let platform = if matches!(result, WindowsTargetProbe::Confirmed { .. }) {
            target.check_current_before_cancellable(deadline, Some(&cancel_flag))?;
            TargetPlatform::Windows
        } else {
            TargetPlatform::Unknown
        };
        if is_cancelled(Some(cancel_flag.as_ref())) {
            return Err("operationCancelled".into());
        }
        if Instant::now() >= deadline {
            return Err("sshTimeout".into());
        }
        Ok((platform, result, Some(target.fingerprint.clone())))
    };
    let outcome = detect().or_else(|code| match code.as_str() {
        "sshTimeout" => Ok((
            TargetPlatform::Unknown,
            WindowsTargetProbe::Unknown {
                reason: WindowsProbeReason::Timeout,
            },
            None,
        )),
        "targetProbeOutputLimit" => Ok((
            TargetPlatform::Unknown,
            WindowsTargetProbe::Unknown {
                reason: WindowsProbeReason::OutputLimit,
            },
            None,
        )),
        _ => Err(code),
    });
    match outcome {
        Ok((platform, windows_probe, fingerprint)) => {
            record_platform_observation(
                &id,
                obs_seq,
                fingerprint.as_deref(),
                (platform != TargetPlatform::Unknown).then_some(platform),
            );
            if platform == TargetPlatform::Windows {
                let view =
                    super::target_os::windows_bridge::transport::inspect_target_windows_view(&id);
                Ok(TargetPlatformProbe::with_windows_view(
                    id,
                    windows_probe,
                    view,
                ))
            } else {
                Ok(TargetPlatformProbe::new(id, platform, windows_probe))
            }
        }
        Err(code) => {
            record_platform_observation(&id, obs_seq, None, None);
            Err(code)
        }
    }
}

#[cfg(windows)]
pub(super) fn probe_login_command(
    id: &str,
    fingerprint: &str,
) -> BridgeResult<InteractiveTargetSpec> {
    let resolved = resolve(id)?;
    let effective = effective_resolved_target(&resolved)?;
    if !super::target_os::windows::allows_direct_probe(&effective) {
        return Err("sshConfigUnsafe".into());
    }
    let target = BoundTarget::from_effective(resolved, &effective)?;
    target.check_fingerprint(fingerprint)?;
    // Respect stricter user/org StrictHostKeyChecking policies: only open
    // `-oStrictHostKeyChecking=ask` when the raw effective config permits it.
    let (mut command, destination) = resolved_target_command_with_policy(
        &target.target,
        CommandMode::Interactive,
        target.host_key_policy,
    )?;
    target.pin_endpoint(&mut command);
    command.args(super::target_os::windows::SSH_READ_ONLY_OPTIONS);
    Ok(InteractiveTargetSpec {
        command,
        destination,
        host_key_policy: target.host_key_policy,
        host: target.host,
        user: target.user,
        port: target.port,
        user_known_hosts_files: target.user_known_hosts_files,
    })
}

/// Runs a bounded, non-interactive EncodedCommand PowerShell script on a bound
/// Windows SSH target (strictly checking `target_fingerprint` + `allows_direct_probe`,
/// with `SSH_READ_ONLY_OPTIONS` so no port forwards or agent forwarding can run).
/// Used by `SshWindowsAuthorizedKeysTransport` for real remote `authorized_keys`
/// inspection and atomic CAS updates (DF-CLOSE-02 / R-01 / R-02 / R-03).
#[cfg(windows)]
pub(in crate::features::remote_bridge) fn run_bound_windows_powershell(
    target_id: &str,
    target_fingerprint: &str,
    encoded_command_b64: &str,
    timeout_secs: u64,
) -> BridgeResult<String> {
    if encoded_command_b64.is_empty()
        || !encoded_command_b64
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
    {
        return Err("invalidRequest".into());
    }
    let resolved = resolve(target_id)?;
    let effective = effective_resolved_target(&resolved)?;
    if !super::target_os::windows::allows_direct_probe(&effective) {
        return Err("sshConfigUnsafe".into());
    }
    let bound = BoundTarget::from_effective(resolved, &effective)?;
    if !target_fingerprint.is_empty() {
        bound.check_fingerprint(target_fingerprint)?;
    }
    let (mut command, destination) = bound.build_remote_command()?;
    command.args(super::target_os::windows::SSH_READ_ONLY_OPTIONS);
    command.arg(destination);
    command.arg(format!(
        "powershell.exe -NoLogo -NoProfile -NonInteractive -EncodedCommand {encoded_command_b64}"
    ));
    output(command, None, timeout_secs).map_err(|code| bound.map_host_key_error(code))
}

pub struct OwnedChild {
    pub child: Child,
    stderr_tail: Option<Arc<Mutex<Vec<u8>>>>,
    #[cfg(windows)]
    job: windows::Win32::Foundation::HANDLE,
}

const MAX_TUNNEL_STDERR_BYTES: usize = 4096;

pub trait ManagedSsh: Send {
    fn is_running(&mut self) -> BridgeResult<bool>;
}

impl ManagedSsh for OwnedChild {
    fn is_running(&mut self) -> BridgeResult<bool> {
        self.child
            .try_wait()
            .map(|status| status.is_none())
            .map_err(|_| "processFailed".into())
    }
}
// HANDLE is only owned and closed here; all child access is serialized.
#[cfg(windows)]
unsafe impl Send for OwnedChild {}
impl OwnedChild {
    pub fn spawn(cmd: &mut Command) -> BridgeResult<Self> {
        Self::spawn_internal(cmd, false)
    }

    pub fn spawn_with_bounded_stderr(cmd: &mut Command) -> BridgeResult<Self> {
        Self::spawn_internal(cmd, true)
    }

    fn spawn_internal(cmd: &mut Command, capture_stderr: bool) -> BridgeResult<Self> {
        let mut child = cmd.spawn().map_err(|_| "sshMissing")?;
        let stderr_tail = if capture_stderr {
            child.stderr.take().map(|mut reader| {
                let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
                let writer = Arc::clone(&buffer);
                std::thread::spawn(move || {
                    use std::io::Read;
                    let mut chunk = [0u8; 512];
                    while let Ok(read) = reader.read(&mut chunk) {
                        if read == 0 {
                            break;
                        }
                        if let Ok(mut guard) = writer.lock() {
                            let remaining = MAX_TUNNEL_STDERR_BYTES.saturating_sub(guard.len());
                            if remaining > 0 {
                                guard.extend_from_slice(&chunk[..read.min(remaining)]);
                            }
                        }
                    }
                });
                buffer
            })
        } else {
            None
        };
        #[cfg(windows)]
        unsafe {
            use std::os::windows::io::AsRawHandle;
            use windows::Win32::{
                Foundation::{CloseHandle, HANDLE},
                System::JobObjects::*,
            };
            let job = match CreateJobObjectW(None, None) {
                Ok(job) => job,
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("processFailed".into());
                }
            };
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of_val(&info) as u32,
            )
            .is_err()
                || AssignProcessToJobObject(job, HANDLE(child.as_raw_handle())).is_err()
            {
                let _ = child.kill();
                let _ = child.wait();
                let _ = CloseHandle(job);
                return Err("processFailed".into());
            }
            Ok(Self {
                child,
                stderr_tail,
                job,
            })
        }
        #[cfg(not(windows))]
        Ok(Self { child, stderr_tail })
    }

    /// Classifies an early SSH tunnel exit from its bounded stderr capture
    /// without ever exposing raw stderr bytes or credentials.
    pub(super) fn classify_exit_error(&self, fallback: &str, policy: HostKeyPolicy) -> String {
        let Some(buffer) = self.stderr_tail.as_ref() else {
            return fallback.into();
        };
        // Give the background pipe drain a brief moment to finish reading EOF.
        std::thread::sleep(Duration::from_millis(30));
        let text = buffer
            .lock()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        if text.trim().is_empty() {
            return fallback.into();
        }
        let lower = text.to_ascii_lowercase();
        if lower.contains("remote port forwarding failed")
            || lower.contains("administratively prohibited")
            || lower.contains("cannot assign requested address")
        {
            return "forwardDenied".into();
        }
        if lower.contains("connection timed out") || lower.contains("operation timed out") {
            return "sshTimeout".into();
        }
        let classified = classify_ssh_error(&text);
        if classified == "hostKey" && policy == HostKeyPolicy::StrictYes {
            "hostKeyStrict".into()
        } else if classified == "sshFailed" {
            fallback.into()
        } else {
            classified
        }
    }
}
impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        #[cfg(windows)]
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.job);
        }
    }
}

pub fn output(
    cmd: Command,
    input: Option<Zeroizing<String>>,
    seconds: u64,
) -> BridgeResult<String> {
    output_before_cancellable(
        cmd,
        input,
        Instant::now() + Duration::from_secs(seconds),
        None,
    )
}

fn output_before_cancellable(
    mut cmd: Command,
    input: Option<Zeroizing<String>>,
    deadline: Instant,
    cancelled: Option<&AtomicBool>,
) -> BridgeResult<String> {
    if is_cancelled(cancelled) {
        return Err("operationCancelled".into());
    }
    if Instant::now() >= deadline {
        return Err("sshTimeout".into());
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut process = OwnedChild::spawn(&mut cmd)?;
    let stdout = process.child.stdout.take().ok_or("processFailed")?;
    let stderr = process.child.stderr.take().ok_or("processFailed")?;
    let read = |mut stream: Box<dyn Read + Send>| {
        let mut data = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(n) = stream.read(&mut chunk) {
            if n == 0 {
                break;
            }
            if data.len() < 65536 {
                data.extend_from_slice(&chunk[..n.min(65536 - data.len())]);
            }
        }
        data
    };
    let out = thread::spawn(move || read(Box::new(stdout)));
    let err = thread::spawn(move || read(Box::new(stderr)));
    let mut stdin = process.child.stdin.take().ok_or("processFailed")?;
    let writer = thread::spawn(move || {
        if let Some(input) = input {
            let _ = stdin.write_all(input.as_bytes());
        }
    });
    let wait_result: BridgeResult<std::process::ExitStatus> = loop {
        if is_cancelled(cancelled) {
            break Err("operationCancelled".into());
        }
        match process.child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(_) => break Err("processFailed".into()),
        }
        if Instant::now() >= deadline {
            break Err("sshTimeout".into());
        }
        thread::sleep(Duration::from_millis(25));
    };
    // Close the owned process/Job before joining pipes so descendants cannot
    // keep output readers alive after exit, timeout, or cancellation.
    drop(process);
    let _ = writer.join();
    let output = out.join().map_err(|_| "processFailed")?;
    let error = err.join().map_err(|_| "processFailed")?;
    let status = wait_result?;
    if output.len() >= 65536 {
        return Err("sshConfigUnsafe".into());
    }
    if !status.success() {
        return Err(classify_ssh_error(&String::from_utf8_lossy(&error)));
    }
    String::from_utf8(output).map_err(|_| "remoteFailed".into())
}

pub(super) fn classify_ssh_error(transcript: &str) -> String {
    let text = transcript.to_ascii_lowercase();
    if text.contains("remote host identification has changed")
        || (text.contains("offending") && text.contains("known_hosts"))
        || (text.contains("revoked")
            && (text.contains("host key") || text.contains("certificate") || text.contains("key")))
    {
        "hostKeyChanged"
    } else if text.contains("host key") {
        "hostKey"
    } else if text.contains("connection timed out")
        || text.contains("operation timed out")
        || text.contains("timed out")
    {
        "sshTimeout"
    } else if text.contains("connection refused") {
        "sshConnectionRefused"
    } else if text.contains("could not resolve hostname")
        || text.contains("name or service not known")
        || text.contains("no such host")
        || text.contains("no route to host")
        || text.contains("network is unreachable")
        || text.contains("host is unreachable")
    {
        "sshHostUnreachable"
    } else if text.contains("forward") {
        "forwardDenied"
    } else if text.contains("permission denied")
        || text.contains("authentication failed")
        || text.contains("too many authentication failures")
        || text.contains("password")
    {
        "sshAuth"
    } else {
        "sshFailed"
    }
    .into()
}

pub fn remote(alias: &str, mut request: serde_json::Value) -> BridgeResult<serde_json::Value> {
    // Runtime evidence can only come from our checked SSH extension probe.
    // Preview, apply and each background profile update re-probe independently.
    if let Some(object) = request.as_object_mut() {
        object.remove("extensionVersion");
    }
    let result = remote_execute(alias, &request);
    if matches!(request["operation"].as_str(), Some("preview" | "apply"))
        && result
            .as_ref()
            .err()
            .is_some_and(|error| matches!(error.as_str(), "cliMissing" | "cliUnsupported"))
    {
        let tool =
            super::tool_adapter::by_name(request["tool"].as_str().ok_or("invalidRequest")?)?.id();
        let inspection = super::extension::discover(alias)?;
        request["extensionVersion"] =
            serde_json::json!(super::extension::profile_version(&inspection, tool)?);
        return remote_execute(alias, &request);
    }
    result
}

fn remote_execute(alias: &str, request: &serde_json::Value) -> BridgeResult<serde_json::Value> {
    let (source, operation) = linux::remote_payload(request)?;
    let timeout_seconds = if operation == "tool-verify" { 90 } else { 25 };
    linux::parse_remote_output(
        operation,
        &run_linux_script(alias, source, timeout_seconds)?,
    )
}

fn run_linux_script(alias: &str, source: Zeroizing<String>, seconds: u64) -> BridgeResult<String> {
    let target = BoundTarget::from_resolved(resolve(alias)?)?;
    require_linux(&target)?;
    execute_linux_script(target.remote_command()?, source, seconds)
}

fn require_linux(target: &BoundTarget) -> BridgeResult<()> {
    require_linux_cancellable(target, None)
}

fn require_linux_cancellable(
    target: &BoundTarget,
    cancelled: Option<&AtomicBool>,
) -> BridgeResult<()> {
    let obs_seq = begin_platform_observation();
    let result: BridgeResult<super::TargetPlatform> = (|| {
        target.check_current_cancellable(cancelled)?;
        let (mut command, destination) = target.build_remote_command()?;
        command
            .args([
                "-oClearAllForwardings=yes",
                "-oUpdateHostKeys=no",
                "-oAddKeysToAgent=no",
            ])
            .arg(destination)
            .arg(TargetOs::PROBE_COMMAND);
        #[cfg(windows)]
        let platform = super::target_os::windows::capture_cancellable(
            command,
            Instant::now() + Duration::from_secs(25),
            cancelled,
        )
        .and_then(|reply| reply.uname())
        .map_err(|code| target.map_host_key_error(code))?;
        #[cfg(not(windows))]
        let platform = super::TargetPlatform::from_uname(
            &output_before_cancellable(
                command,
                None,
                Instant::now() + Duration::from_secs(25),
                cancelled,
            )
            .map_err(|code| target.map_host_key_error(code))?,
        );
        Ok(platform)
    })();
    match result {
        Ok(platform) => {
            record_platform_observation(
                &target.target.public.id,
                obs_seq,
                Some(&target.fingerprint),
                (platform != super::TargetPlatform::Unknown).then_some(platform),
            );
            platform.require_linux()
        }
        Err(code) => {
            record_platform_observation(
                &target.target.public.id,
                obs_seq,
                Some(&target.fingerprint),
                None,
            );
            Err(code)
        }
    }
}

/// A BoundTarget that has passed positive Linux platform verification (`uname -s == Linux`)
/// within the current operation. Reusing it inside a single check/allocation/connect
/// sequence avoids redundant `uname -s` SSH logins while re-verifying target config
/// fingerprint before every SSH command and keeping all 26 frozen Linux payloads intact.
pub(super) struct VerifiedLinuxTarget {
    target: BoundTarget,
    session_password: Option<super::credential_cache::ProtectedPassword>,
}

impl VerifiedLinuxTarget {
    fn build_command(&self) -> BridgeResult<(Command, String)> {
        #[cfg(windows)]
        if let Some(password) = self.session_password.as_ref() {
            let (cipher, entropy) = password.askpass_payload(&self.target.fingerprint);
            let (mut cmd, dest) = askpass_target_command(&self.target.target, cipher, entropy)?;
            self.target.pin_endpoint(&mut cmd);
            return Ok((cmd, dest));
        }
        self.target.build_remote_command()
    }

    /// Verifies that the target is Linux (`uname -s == Linux`) for the current
    /// operation using either a freshly entered interactive session password
    /// (not yet stored globally) or, when `allow_cached_password` is true, the
    /// verified `credential_cache` entry for this exact target fingerprint.
    ///
    /// Unlike the Windows read-only platform detector (`probe_with_login_cancellable`),
    /// this preserves valid Linux SSH options such as `ProxyCommand` (e.g.
    /// `gcloud compute start-iap-tunnel`), `ProxyJump`, and `CheckHostIP`.
    pub(super) fn verify_with_session_password(
        id: &str,
        fingerprint: &str,
        session_password: Option<&super::credential_cache::ProtectedPassword>,
        allow_cached_password: bool,
        cancelled: Option<Arc<AtomicBool>>,
    ) -> BridgeResult<Self> {
        let target =
            BoundTarget::capture_connected_cancellable(id, fingerprint, cancelled.as_deref())?;
        let obs_seq = begin_platform_observation();
        let result: BridgeResult<super::TargetPlatform> = (|| {
            target.check_current_cancellable(cancelled.as_deref())?;
            #[cfg(windows)]
            let (mut command, destination) = if let Some(password) = session_password {
                let (cipher, entropy) = password.askpass_payload(&target.fingerprint);
                let (mut cmd, dest) = askpass_target_command(&target.target, cipher, entropy)?;
                target.pin_endpoint(&mut cmd);
                (cmd, dest)
            } else if allow_cached_password {
                target.build_remote_command()?
            } else {
                let (mut cmd, dest) = resolved_target_command(&target.target, CommandMode::Batch)?;
                target.pin_endpoint(&mut cmd);
                (cmd, dest)
            };
            #[cfg(not(windows))]
            let (mut command, destination) = {
                let _ = (session_password, allow_cached_password);
                target.build_remote_command()?
            };
            command
                .args([
                    "-oClearAllForwardings=yes",
                    "-oUpdateHostKeys=no",
                    "-oAddKeysToAgent=no",
                ])
                .arg(destination)
                .arg(TargetOs::PROBE_COMMAND);
            #[cfg(windows)]
            let platform = super::target_os::windows::capture_cancellable(
                command,
                Instant::now() + Duration::from_secs(25),
                cancelled.as_deref(),
            )
            .and_then(|reply| reply.uname())
            .map_err(|code| target.map_host_key_error(code))?;
            #[cfg(not(windows))]
            let platform = super::TargetPlatform::from_uname(
                &output_before_cancellable(
                    command,
                    None,
                    Instant::now() + Duration::from_secs(25),
                    cancelled.as_deref(),
                )
                .map_err(|code| target.map_host_key_error(code))?,
            );
            Ok(platform)
        })();
        match result {
            Ok(platform) => {
                record_platform_observation(
                    &target.target.public.id,
                    obs_seq,
                    Some(&target.fingerprint),
                    (platform != super::TargetPlatform::Unknown).then_some(platform),
                );
                #[cfg(windows)]
                if platform == super::TargetPlatform::Unknown {
                    // Only run the Windows-specific read-only probe as a secondary
                    // diagnostic when the SSH config allows direct probe; it can
                    // distinguish Windows from Unknown but never upgrade to Linux.
                    if let Ok(probed) = probe_with_login_cancellable(
                        id.to_owned(),
                        Some((fingerprint, session_password)),
                        cancelled.clone(),
                    ) {
                        if probed.platform == super::TargetPlatform::Windows {
                            return Err(
                                super::target_os::windows_bridge::transport::classify_windows_post_login_block(
                                    &target,
                                ),
                            );
                        }
                    }
                }
                platform.require_linux()?;
                Ok(Self {
                    target,
                    session_password: session_password.cloned(),
                })
            }
            Err(code) => {
                record_platform_observation(
                    &target.target.public.id,
                    obs_seq,
                    Some(&target.fingerprint),
                    None,
                );
                Err(code)
            }
        }
    }

    pub(super) fn verify(
        id: &str,
        fingerprint: &str,
        cancelled: Option<Arc<AtomicBool>>,
    ) -> BridgeResult<Self> {
        let target =
            BoundTarget::capture_connected_cancellable(id, fingerprint, cancelled.as_deref())?;
        require_bridge_platform_cancellable(&target, cancelled)?;
        Ok(Self {
            target,
            session_password: None,
        })
    }

    pub(super) fn host_key_policy(&self) -> HostKeyPolicy {
        self.target.host_key_policy
    }

    pub(super) fn fingerprint(&self) -> &str {
        &self.target.fingerprint
    }

    pub(super) fn public_target(&self) -> &RemoteTarget {
        &self.target.target.public
    }

    pub(super) fn check_ports(
        &self,
        ports: &[u16],
        cancelled: Option<&AtomicBool>,
    ) -> BridgeResult<()> {
        self.check_ports_before(ports, Instant::now() + Duration::from_secs(25), cancelled)
    }

    pub(super) fn check_ports_before(
        &self,
        ports: &[u16],
        deadline: Instant,
        cancelled: Option<&AtomicBool>,
    ) -> BridgeResult<()> {
        let (source, operation) =
            linux::remote_payload(&serde_json::json!({"operation":"check","ports":ports}))?;
        self.target.check_current_cancellable(cancelled)?;
        let raw = execute_linux_script_before(self.build_command()?, source, deadline, cancelled)
            .map_err(|code| self.target.map_host_key_error(code))?;
        linux::parse_remote_output(operation, &raw)?;
        Ok(())
    }

    pub(super) fn verify_ports_before(
        &self,
        ports: &[u16],
        deadline: Instant,
        cancelled: Option<&AtomicBool>,
    ) -> BridgeResult<()> {
        let (source, operation) =
            linux::remote_payload(&serde_json::json!({"operation":"verify","ports":ports}))?;
        self.target.check_current_cancellable(cancelled)?;
        let raw = execute_linux_script_before(self.build_command()?, source, deadline, cancelled)
            .map_err(|code| self.target.map_host_key_error(code))?;
        linux::parse_remote_output(operation, &raw)?;
        Ok(())
    }

    pub(super) fn spawn_tunnel(
        &self,
        endpoints: &[(u16, String, u16)],
        cancelled: Option<&AtomicBool>,
    ) -> BridgeResult<OwnedChild> {
        if is_cancelled(cancelled) {
            return Err("operationCancelled".into());
        }
        self.target.check_current_cancellable(cancelled)?;
        let (mut cmd, destination) = self.build_command()?;
        cmd.args(["-N", "-oClearAllForwardings=no"]);
        for (remote, host, local) in endpoints {
            let host = if host.contains(':') {
                format!("[{host}]")
            } else {
                host.clone()
            };
            cmd.arg("-R")
                .arg(reverse_forward_spec(*remote, &host, *local));
        }
        cmd.arg(destination)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if is_cancelled(cancelled) {
            return Err("operationCancelled".into());
        }
        let child = OwnedChild::spawn_with_bounded_stderr(&mut cmd)?;
        if is_cancelled(cancelled) {
            drop(child);
            return Err("operationCancelled".into());
        }
        Ok(child)
    }
}

fn require_bridge_platform_cancellable(
    target: &BoundTarget,
    cancelled: Option<Arc<AtomicBool>>,
) -> BridgeResult<()> {
    let result = require_linux_cancellable(target, cancelled.as_deref());
    #[cfg(windows)]
    if matches!(&result, Err(code) if code == "remoteUnsupported") {
        // A second observation may explain a denial. It cannot upgrade the
        // original result to permission to execute a Linux payload.
        let id = target.target.public.id.clone();
        if probe_with_login_cancellable(id, Some((&target.fingerprint, None)), cancelled)?.platform
            == super::TargetPlatform::Windows
        {
            return Err("windowsBridgeUnavailable".into());
        }
    }
    result
}

fn execute_linux_script(
    command: (Command, String),
    source: Zeroizing<String>,
    seconds: u64,
) -> BridgeResult<String> {
    execute_linux_script_before(
        command,
        source,
        Instant::now() + Duration::from_secs(seconds),
        None,
    )
}

fn execute_linux_script_before(
    (mut cmd, destination): (Command, String),
    source: Zeroizing<String>,
    deadline: Instant,
    cancelled: Option<&AtomicBool>,
) -> BridgeResult<String> {
    if is_cancelled(cancelled) {
        return Err("operationCancelled".into());
    }
    if Instant::now() >= deadline {
        return Err("sshTimeout".into());
    }
    cmd.arg("-oClearAllForwardings=yes")
        .arg(destination)
        .arg(linux::SCRIPT_COMMAND);
    output_before_cancellable(cmd, Some(source), deadline, cancelled)
}

pub(super) fn skill_remote(
    target: &BoundTarget,
    request: &serde_json::Value,
) -> BridgeResult<serde_json::Value> {
    if !matches!(request["operation"].as_str(), Some("status" | "remove")) {
        return Err("invalidRequest".into());
    }
    execute_bound_skill(target, request)
}

fn execute_bound_skill(
    target: &BoundTarget,
    request: &serde_json::Value,
) -> BridgeResult<serde_json::Value> {
    let source = linux::skill_payload(request)?;
    require_linux(target)?;
    linux::parse_skill_output(&execute_linux_script(target.remote_command()?, source, 30)?)
}

fn scp_target_command(target: &BoundTarget) -> BridgeResult<(Command, String)> {
    target.check_current()?;
    #[cfg(windows)]
    let mut command = Command::new(
        PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()))
            .join("System32/OpenSSH/scp.exe"),
    );
    #[cfg(not(windows))]
    let mut command = Command::new("scp");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command.args([
        "-q",
        "-O",
        "-oConnectTimeout=8",
        "-oConnectionAttempts=1",
        "-oForwardAgent=no",
        "-oForwardX11=no",
        "-oPermitLocalCommand=no",
        "-oControlMaster=no",
        "-oControlPath=none",
        "-oClearAllForwardings=yes",
    ]);
    target.pin_endpoint(&mut command);
    let destination = match &target.target.connection {
        Connection::Config { alias, config } => {
            if let Some(path) = config {
                command.arg("-F").arg(path);
            }
            alias.clone()
        }
        Connection::Direct {
            host,
            user,
            port,
            authentication,
            identity_file,
        } => {
            if !safe_host(host)
                || user.as_deref().is_some_and(|user| !safe_ssh_user(user))
                || *port == 0
            {
                return Err("targetUnsupported".into());
            }
            command.arg("-P").arg(port.to_string());
            if *authentication == ManualAuthentication::Password {
                command.args([
                    "-oPubkeyAuthentication=no",
                    "-oPreferredAuthentications=keyboard-interactive,password",
                ]);
            }
            if let Some(identity_file) = identity_file {
                let metadata =
                    fs::symlink_metadata(identity_file).map_err(|_| "identityFileInvalid")?;
                if !identity_file.is_absolute()
                    || !metadata.is_file()
                    || metadata.file_type().is_symlink()
                {
                    return Err("identityFileInvalid".into());
                }
                command
                    .arg("-oIdentitiesOnly=yes")
                    .arg("-i")
                    .arg(identity_file);
            }
            let host = if host.contains(':') {
                format!("[{host}]")
            } else {
                host.clone()
            };
            user.as_ref()
                .map_or(host.clone(), |user| format!("{user}@{host}"))
        }
    };
    #[cfg(windows)]
    {
        if let Some((password, entropy)) =
            super::credential_cache::terminal_payload(&target.fingerprint)?
        {
            let askpass = std::env::current_exe().map_err(|_| "processFailed")?;
            command
                .args([
                    "-oStrictHostKeyChecking=yes",
                    "-oBatchMode=no",
                    "-oPasswordAuthentication=yes",
                    "-oKbdInteractiveAuthentication=yes",
                    "-oNumberOfPasswordPrompts=1",
                ])
                .env("PROXYENV_SSH_ASKPASS", "1")
                .env("PROXYENV_SSH_PASSWORD", password)
                .env("PROXYENV_SSH_PASSWORD_ENTROPY", entropy)
                .env("SSH_ASKPASS", askpass)
                .env("SSH_ASKPASS_REQUIRE", "force")
                .env("DISPLAY", "proxyenv:0");
        } else {
            command.args(["-oStrictHostKeyChecking=yes", "-oBatchMode=yes"]);
        }
    }
    #[cfg(not(windows))]
    command.args(["-oStrictHostKeyChecking=yes", "-oBatchMode=yes"]);
    Ok((command, destination))
}

pub(super) struct LinuxSkillStage<'a> {
    target: &'a BoundTarget,
    request: serde_json::Value,
}

pub(super) fn prepare_skill_upload(
    target: &BoundTarget,
    request: serde_json::Value,
) -> BridgeResult<LinuxSkillStage<'_>> {
    if request["operation"] != "prepare" {
        return Err("invalidRequest".into());
    }
    let source = linux::skill_payload(&request)?;
    let (mut command, destination) = target.remote_command()?;
    command
        .arg("-oClearAllForwardings=yes")
        .arg(destination)
        .arg(TargetOs::PROBE_COMMAND);
    let evidence = output(command, None, 25)?;
    TargetOs::from_uname(&evidence).require_linux()?;
    let prepared =
        linux::parse_skill_output(&execute_linux_script(target.remote_command()?, source, 30)?)?;
    if prepared["prepared"] != true {
        return Err("skillVerifyFailed".into());
    }
    Ok(LinuxSkillStage { target, request })
}

pub(super) enum SkillStageFinish {
    Apply,
    Cleanup,
}

pub(super) fn finish_skill_upload(
    stage: &LinuxSkillStage<'_>,
    finish: SkillStageFinish,
) -> BridgeResult<serde_json::Value> {
    let mut request = stage.request.clone();
    request["operation"] = match finish {
        SkillStageFinish::Apply => "apply",
        SkillStageFinish::Cleanup => "cleanup",
    }
    .into();
    execute_bound_skill(stage.target, &request)
}

pub(super) fn skill_upload(
    stage: &LinuxSkillStage<'_>,
    local_path: &Path,
    relative_path: &str,
) -> BridgeResult<()> {
    if !local_path.is_absolute() {
        return Err("invalidRequest".into());
    }
    let field = |name: &str| stage.request[name].as_str().ok_or("invalidRequest");
    let path = linux::skill_upload_path(
        field("tool")?,
        field("skillName")?,
        field("skillHash")?,
        relative_path,
    )?;
    let metadata = fs::symlink_metadata(local_path).map_err(|_| "localSkillChanged")?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err("localSkillUnsafe".into());
    }
    let (mut command, destination) = scp_target_command(stage.target)?;
    let remote = format!("{destination}:{path}");
    command
        .arg("--")
        .arg(scp_local_path(local_path)?)
        .arg(remote);
    output(command, None, 30).map(|_| ())
}

#[cfg(windows)]
fn scp_local_path(path: &Path) -> BridgeResult<PathBuf> {
    let path = path.to_str().ok_or("localSkillUnsafe")?;
    // Rust canonicalization returns \\?\C:\..., which Windows scp treats as
    // a remote host because it sees the drive colon after an unrecognized prefix.
    let ordinary = if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(drive) = path.strip_prefix(r"\\?\") {
        if drive.len() < 3
            || !drive.as_bytes()[0].is_ascii_alphabetic()
            || drive.as_bytes()[1] != b':'
            || drive.as_bytes()[2] != b'\\'
        {
            return Err("localSkillUnsafe".into());
        }
        drive.to_owned()
    } else {
        path.to_owned()
    };
    let ordinary = PathBuf::from(ordinary);
    if !ordinary.is_absolute() {
        return Err("localSkillUnsafe".into());
    }
    Ok(ordinary)
}

#[cfg(not(windows))]
fn scp_local_path(path: &Path) -> BridgeResult<PathBuf> {
    Ok(path.to_path_buf())
}

pub fn tunnel(request: &Request, endpoints: &[(u16, String, u16)]) -> BridgeResult<OwnedChild> {
    // The preflight and the persistent reverse-forward process must use the
    // same session authentication source. Otherwise a password-only target
    // can pass preflight through the protected bridge cache, then fail here
    // when the tunnel silently falls back to BatchMode=yes.
    let target = BoundTarget::from_resolved(resolve(&request.target_id)?)?;
    require_linux(&target)?;
    let (mut cmd, destination) = target.remote_command()?;
    cmd.args(["-N", "-oClearAllForwardings=no"]);
    for (remote, host, local) in endpoints {
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        };
        cmd.arg("-R")
            .arg(reverse_forward_spec(*remote, &host, *local));
    }
    cmd.arg(destination)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    OwnedChild::spawn(&mut cmd)
}

pub(super) fn reverse_forward_spec(remote: u16, host: &str, local: u16) -> String {
    format!("127.0.0.1:{remote}:{host}:{local}")
}

pub(super) fn extension_remote(
    alias: &str,
    request: &serde_json::Value,
) -> BridgeResult<serde_json::Value> {
    let source = linux::extension_payload(request);
    linux::parse_extension_output(&run_linux_script(alias, source, 30)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use linux::{
        managed_terminal_remote_command, parse_remote_output, remote_payload, skill_payload,
    };

    #[test]
    fn new_host_key_can_request_confirmation_but_changed_keys_remain_blocked() {
        assert_eq!(
            classify_ssh_error("No ED25519 host key is known; Host key verification failed."),
            "hostKey"
        );
        assert_eq!(
            classify_ssh_error(
                "WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! Host key verification failed."
            ),
            "hostKeyChanged"
        );
        assert_eq!(
            classify_ssh_error("Offending ED25519 key in C:/test/known_hosts:1"),
            "hostKeyChanged"
        );
        assert_eq!(
            classify_ssh_error("Permission denied (publickey,password)."),
            "sshAuth"
        );
        assert_eq!(
            classify_ssh_error("remote port forwarding failed for listen port"),
            "forwardDenied"
        );
        assert_eq!(
            classify_ssh_error("Connection refused"),
            "sshConnectionRefused"
        );
        assert_eq!(
            classify_ssh_error("ssh: connect to host 192.0.2.10 port 22: Connection timed out"),
            "sshTimeout"
        );
        assert_eq!(
            classify_ssh_error(
                "ssh: Could not resolve hostname bad.invalid: No such host is known."
            ),
            "sshHostUnreachable"
        );
        assert_eq!(
            classify_ssh_error("ssh: connect to host 192.0.2.10 port 22: No route to host"),
            "sshHostUnreachable"
        );
        assert_eq!(
            classify_ssh_error("kex_exchange_identification: banner error"),
            "sshFailed"
        );
    }
    #[cfg(windows)]
    #[test]
    fn skill_upload_uses_a_windows_path_scp_recognizes_as_local() {
        assert_eq!(
            scp_local_path(Path::new(
                r"\\?\C:\Users\demo\.cc-switch\skills\example\SKILL.md"
            ))
            .unwrap(),
            PathBuf::from(r"C:\Users\demo\.cc-switch\skills\example\SKILL.md")
        );
        assert_eq!(
            scp_local_path(Path::new(r"\\?\UNC\server\share\SKILL.md")).unwrap(),
            PathBuf::from(r"\\server\share\SKILL.md")
        );
        assert!(scp_local_path(Path::new(r"\\?\GLOBALROOT\Device\example")).is_err());
    }

    #[test]
    fn skills_stage_rejects_alias_retargeting_and_requires_a_fresh_binding_for_the_new_host() {
        let mut nonce = [0u8; 8];
        getrandom::fill(&mut nonce).unwrap();
        let alias = format!("routespan-stage-{}", hex::encode(nonce));
        let path = std::env::temp_dir().join(&alias);
        let fixture = |host: &str, user: &str, port: u16| {
            fs::write(
                &path,
                format!("Host {alias}\n  HostName {host}\n  User {user}\n  Port {port}\n"),
            )
            .unwrap();
            let mut target =
                config_targets(&path, RemoteTargetSource::Vscode, "test", false, false)
                    .unwrap()
                    .pop()
                    .unwrap();
            target.connection = Connection::Config {
                alias: alias.clone(),
                config: Some(path.clone()),
            };
            target
        };

        let first = fixture("first.example", "alice", 2201);
        let binding = BoundTarget::from_resolved(first.clone()).unwrap();
        let stage = LinuxSkillStage {
            target: &binding,
            request: serde_json::json!({
                "operation":"prepare", "tool":"codex", "skillName":"valid-skill",
                "skillHash":"a".repeat(64), "fileCount":1, "totalSize":8,
                "manifestBase64":"YWJjCg==", "directoriesBase64":""
            }),
        };
        let deadline = || Instant::now() + Duration::from_secs(12);
        stage.target.check_resolved(&first, deadline()).unwrap();
        let second = fixture("second.example", "bob", 2202);
        assert_eq!(first.public.id, second.public.id);
        assert_eq!(
            stage
                .target
                .check_resolved(&second, deadline())
                .unwrap_err(),
            "sshConfigChanged"
        );

        // With the alias already retargeted, read back the launch options of
        // the original command. Host, login and port must still point to A.
        let (mut command, destination) =
            resolved_target_command(&stage.target.target, CommandMode::Batch).unwrap();
        stage.target.pin_endpoint(&mut command);
        command.args(["-G", &destination]);
        let effective = effective_target_metadata(&output(command, None, 8).unwrap()).unwrap();
        assert_eq!(effective.host.as_deref(), Some("first.example"));
        assert_eq!(effective.user.as_deref(), Some("alice"));
        assert_eq!(effective.port, Some(2201));

        // The temporary alias is absent from application discovery. Apply and
        // error-path cleanup both fail without launching a remote command.
        for finish in [SkillStageFinish::Apply, SkillStageFinish::Cleanup] {
            assert_eq!(
                finish_skill_upload(&stage, finish).unwrap_err(),
                "sshConfigChanged"
            );
        }
        let retry = BoundTarget::from_resolved(second.clone()).unwrap();
        assert_eq!(
            retry.check_fingerprint(&binding.fingerprint).unwrap_err(),
            "sshConfigChanged"
        );
        retry.check_resolved(&second, deadline()).unwrap();
        let restored = fixture("first.example", "alice", 2201);
        stage.target.check_resolved(&restored, deadline()).unwrap();
        assert_eq!(
            retry.check_resolved(&restored, deadline()).unwrap_err(),
            "sshConfigChanged"
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn aliases_reject_patterns_options_and_shell_syntax() {
        assert_eq!(
            aliases_from(
                "Host gpu dev-vm\nHost * !bad x;id x|id $(id) -oFoo\nHost=gpu\nHost \"lab\""
            ),
            vec!["gpu", "dev-vm", "lab"]
        );
        for value in ["a\nb", "a&&b", "a`id`", "a@b", "a b", "-R", "a/b"] {
            assert!(!safe_name(value));
            assert!(!safe_ssh_user(value));
        }
        for valid_user in [
            "alice",
            "CONTOSO\\alice",
            "corp.example\\dev_01",
            "AzureAD\\AliceWang",
        ] {
            assert!(safe_ssh_user(valid_user), "rejected {valid_user}");
        }
        for invalid_user in [
            "\\alice",
            "CONTOSO\\",
            "CONTOSO\\\\alice",
            "CONTOSO\\TEAM\\alice",
            "CONTOSO\\-alice",
            "-CONTOSO\\alice",
            "CONTOSO\\alice@corp",
            "CONTOSO\\alice;id",
        ] {
            assert!(!safe_ssh_user(invalid_user), "accepted {invalid_user}");
        }
        assert!(!safe_name("CONTOSO\\alice"));
        assert!(!safe_host("bad host"));
    }
    #[test]
    fn general_proxy_operations_do_not_require_ai_session_material() {
        assert!(remote_payload(&serde_json::json!({
            "operation": "test",
            "port": 17897,
            "protocol": "http"
        }))
        .is_ok());
        assert!(remote_payload(&serde_json::json!({
            "operation": "test",
            "port": 17897,
            "protocol": "http",
            "sessionToken": "not-a-token"
        }))
        .is_err());
        let token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert!(remote_payload(&serde_json::json!({
            "operation": "test",
            "port": 17897,
            "protocol": "http",
            "sessionToken": token
        }))
        .is_ok());
        assert!(remote_payload(&serde_json::json!({
            "operation": "session-env-apply",
            "port": 17897,
            "protocol": "mixed",
            "sessionId": "0123456789abcdef0123456789abcdef"
        }))
        .is_ok());
        assert_eq!(
            remote_payload(&serde_json::json!({
                "operation": "status",
                "tool": "codex",
                "port": 25721
            }))
            .unwrap_err(),
            "invalidRequest"
        );
    }
    #[test]
    fn read_only_probes_do_not_upload_configuration_helpers() {
        let (source, _) =
            remote_payload(&serde_json::json!({"operation":"tool-discover"})).unwrap();
        assert!(source.contains("discover_version codex"));
        assert!(source.contains("discover_version claude"));
        assert!(!source.contains("claude_json"));
        assert!(!source.contains("profile_decode"));
        assert!(!source.contains("# PROXYENV_CONFIG_DEPENDENCIES"));
        assert!(source.len() < 12000);
        for text in ["{", "{\"HOME\":\"private\"}", &" ".repeat(4097)] {
            assert!(parse_remote_output("tool-discover", text).is_err());
        }
        for operation in ["check", "verify", "internet", "test"] {
            let (source, _) = remote_payload(&serde_json::json!({
                "operation": operation, "ports": [17897]
            }))
            .unwrap();
            assert!(
                source.len() < 4096,
                "{operation} should remain a compact probe"
            );
            assert!(source.contains("check_ports()"));
            assert!(source.contains("fail rootForbidden"));
            assert!(!source.contains("claude_json"));
            assert!(!source.contains("umask 077"));
        }
        let (source, _) = remote_payload(&serde_json::json!({
            "operation": "session-env-apply",
            "sessionId": "0123456789abcdef0123456789abcdef"
        }))
        .unwrap();
        assert!(source.contains("umask 077"));
        assert!(source.contains("claude_json"));
    }
    #[test]
    fn extension_profile_payload_accepts_only_compatible_normalized_versions() {
        let valid = serde_json::json!({"operation":"preview","tool":"claude","port":25721,"sessionToken":"a".repeat(64),"profileHash":"b".repeat(64),"profileSettingsBase64":"e30=","extensionVersion":"2.1.227"});
        assert!(remote_payload(&valid)
            .unwrap()
            .0
            .contains("extension_version='2.1.227'"));
        for version in [
            "2.1.226",
            "3.0.0",
            "2.1.227;id",
            "2.1.227\nsecret",
            "/home/private",
            "2.1.227-alpha",
        ] {
            let mut invalid = valid.clone();
            invalid["extensionVersion"] = serde_json::json!(version);
            assert!(remote_payload(&invalid).is_err());
        }
        let mut invalid = valid;
        invalid["operation"] = serde_json::json!("tool-verify");
        assert!(
            remote_payload(&invalid).is_err(),
            "Plugin proof cannot invent an executable CLI"
        );
    }
    #[test]
    fn openssh_parameters_keep_security_overrides_and_have_no_shell() {
        let command = command();
        let args: Vec<_> = command
            .get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        for required in [
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=yes",
            "-oForwardAgent=no",
            "-oPermitLocalCommand=no",
            "-oExitOnForwardFailure=yes",
            "-oControlPath=none",
        ] {
            assert!(args.iter().any(|arg| arg == required));
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_probe_preserves_strict_host_keys_without_ssh_writes_or_forwarding() {
        let mut command = command_with_mode(CommandMode::Batch).unwrap();
        command
            .args(super::super::target_os::windows::SSH_READ_ONLY_OPTIONS)
            .args(["-F", "none", "-G", "localhost"]);
        let effective = output(command, None, 8).unwrap();
        for (key, values) in [
            ("stricthostkeychecking", ["true", "yes"]),
            ("updatehostkeys", ["false", "no"]),
            ("checkhostip", ["false", "no"]),
            ("addkeystoagent", ["false", "no"]),
            ("clearallforwardings", ["true", "yes"]),
            ("tunnel", ["false", "no"]),
        ] {
            assert!(
                effective.lines().any(|line| {
                    let (option, value) = line.split_once(' ').unwrap_or((line, ""));
                    option == key && values.contains(&value)
                }),
                "{key}"
            );
        }
    }
    #[test]
    fn interactive_openssh_parameters_enable_prompts_without_weakening_hardening() {
        let command = command_with_mode(CommandMode::Interactive).unwrap();
        let args: Vec<_> = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        for required in [
            "-oBatchMode=no",
            "-oPasswordAuthentication=yes",
            "-oKbdInteractiveAuthentication=yes",
            "-oStrictHostKeyChecking=ask",
            "-oForwardAgent=no",
            "-oForwardX11=no",
            "-oPermitLocalCommand=no",
            "-oExitOnForwardFailure=yes",
            "-oControlPath=none",
        ] {
            assert!(args.iter().any(|argument| argument == required));
        }
        assert!(!args.iter().any(|argument| argument == "-oBatchMode=yes"));
        assert!(!args
            .iter()
            .any(|argument| argument == "-oStrictHostKeyChecking=no"));
    }
    #[test]
    fn cached_password_mode_keeps_host_key_strict_and_limits_password_prompts() {
        let command = command_with_mode(CommandMode::CachedPassword).unwrap();
        let args: Vec<_> = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        for required in [
            "-oStrictHostKeyChecking=yes",
            "-oBatchMode=no",
            "-oPasswordAuthentication=yes",
            "-oKbdInteractiveAuthentication=yes",
            "-oNumberOfPasswordPrompts=1",
            "-oPreferredAuthentications=publickey,keyboard-interactive,password",
        ] {
            assert!(args.iter().any(|argument| argument == required));
        }
        assert!(!args
            .iter()
            .any(|argument| argument == "-oStrictHostKeyChecking=ask"));
    }
    #[test]
    fn tool_verification_output_accepts_only_public_status_values() {
        for verification in [
            "verified",
            "authenticationRequired",
            "routeUnavailable",
            "timedOut",
            "failed",
        ] {
            let text = format!(r#"{{"verification":"{verification}"}}"#);
            let value = parse_remote_output("tool-verify", &text).unwrap();
            assert_eq!(value["verification"], verification);
        }
        for invalid in [
            r#"{"verification":"verifyPending"}"#,
            r#"{"verification":"secret remote output"}"#,
            r#"{"message":"PROXYENV_VERIFY_OK"}"#,
        ] {
            assert!(parse_remote_output("tool-verify", invalid).is_err());
        }
        let sanitized = parse_remote_output(
            "tool-verify",
            r#"{"verification":"verified","remoteOutput":"secret"}"#,
        )
        .unwrap();
        assert_eq!(sanitized, serde_json::json!({"verification":"verified"}));
    }
    #[test]
    fn managed_terminal_is_interactive_and_does_not_modify_shell_startup_files() {
        let command = command_with_mode(CommandMode::ManagedTerminal).unwrap();
        let args: Vec<_> = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        for required in [
            "-tt",
            "-oBatchMode=no",
            "-oStrictHostKeyChecking=ask",
            "-oForwardAgent=no",
            "-oPermitLocalCommand=no",
        ] {
            assert!(args.iter().any(|argument| argument == required));
        }
        assert!(!args.iter().any(|argument| argument == "-T"));

        let session_id = "0123456789abcdef0123456789abcdef";
        let script = managed_terminal_remote_command(session_id).unwrap();
        for expected in [
            ".proxyenv/sessions/0123456789abcdef0123456789abcdef/env.sh",
            ". \"$proxyenv_session\"",
            "exec \"${SHELL:-/bin/sh}\" -i",
        ] {
            assert!(script.contains(expected));
        }
        for forbidden in [
            ".bashrc",
            ".profile",
            "/etc/environment",
            "sudo",
            "proxyenv:",
        ] {
            assert!(!script.contains(forbidden));
        }
    }
    #[cfg(windows)]
    #[test]
    fn managed_terminal_uses_powershell_and_passes_ssh_arguments_as_data() {
        let mut ssh = command_with_mode(CommandMode::ManagedTerminal).unwrap();
        ssh.args(["example", "printf 'safe'"]);
        let terminal = powershell_terminal_command(
            &ssh,
            Some(("encrypted-value".into(), "target-entropy".into())),
        )
        .unwrap();
        assert!(terminal
            .get_program()
            .to_string_lossy()
            .ends_with("powershell.exe"));
        let arguments = terminal
            .get_args()
            .map(|argument| argument.to_string_lossy())
            .collect::<Vec<_>>();
        for required in ["-NoProfile", "-NoExit", "-Command"] {
            assert!(arguments.iter().any(|argument| argument == required));
        }
        let payload = terminal
            .get_envs()
            .find_map(|(name, value)| {
                if name == "PROXYENV_SSH_LAUNCH" {
                    value.map(|value| value.to_string_lossy().into_owned())
                } else {
                    None
                }
            })
            .unwrap();
        let launch: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(
            launch["arguments"].as_array().unwrap().last().unwrap(),
            "printf 'safe'"
        );
        let environment = terminal
            .get_envs()
            .filter_map(|(name, value)| {
                value.map(|value| {
                    (
                        name.to_string_lossy().into_owned(),
                        value.to_string_lossy().into_owned(),
                    )
                })
            })
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(environment["SSH_ASKPASS_REQUIRE"], "force");
        assert_eq!(environment["PROXYENV_SSH_PASSWORD"], "encrypted-value");
        assert!(!environment.values().any(|value| value == "plain-password"));
    }
    #[cfg(windows)]
    #[test]
    fn detached_console_arguments_follow_windows_quoting_rules() {
        let quote =
            |value: &str| String::from_utf16(&quote_windows_argument(value.as_ref())).unwrap();
        assert_eq!(quote("plain"), "plain");
        assert_eq!(quote("two words"), "\"two words\"");
        assert_eq!(quote("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote("C:\\Program Files\\"), "\"C:\\Program Files\\\\\"");
    }
    #[test]
    fn reverse_forward_keeps_remote_consumer_and_local_upstream_ports_separate() {
        for (remote, local) in [(7897, 10809), (10809, 10809)] {
            assert_eq!(
                reverse_forward_spec(remote, "127.0.0.1", local),
                format!("127.0.0.1:{remote}:127.0.0.1:{local}")
            );
        }
    }
    #[test]
    fn target_ids_separate_sources_paths_and_aliases_without_exposing_paths() {
        let first = Path::new("C:/Users/example/.ssh/config");
        let second = Path::new("D:/SSH/config");
        let open_ssh = target_id(RemoteTargetSource::Openssh, first, "dev");
        let vscode = target_id(RemoteTargetSource::Vscode, first, "dev");
        let other_path = target_id(RemoteTargetSource::Openssh, second, "dev");
        let other_alias = target_id(RemoteTargetSource::Openssh, first, "prod");

        assert_ne!(open_ssh, vscode);
        assert_ne!(open_ssh, other_path);
        assert_ne!(open_ssh, other_alias);
        assert!(!open_ssh.contains("Users"));
        assert!(!other_path.contains("D:/SSH"));
    }

    #[test]
    fn effective_target_metadata_exposes_endpoint_and_explicit_password_authentication() {
        let metadata = effective_target_metadata(
            "user student\nhostname lab.example.edu\nport 2222\n\
             pubkeyauthentication no\npasswordauthentication yes\n\
             kbdinteractiveauthentication yes\n\
             preferredauthentications keyboard-interactive,password\n",
        )
        .unwrap();
        assert_eq!(metadata.user.as_deref(), Some("student"));
        assert_eq!(metadata.host.as_deref(), Some("lab.example.edu"));
        assert_eq!(metadata.port, Some(2222));
        assert_eq!(metadata.authentication_method, SshAuthMethod::Password);
    }

    #[test]
    fn effective_target_metadata_rejects_forwarding_from_imported_config() {
        assert_eq!(
            effective_target_metadata(
                "user student\nhostname lab.example.edu\nport 22\nlocalforward 8080 localhost:80\n"
            )
            .unwrap_err(),
            "sshConfigUnsafe"
        );
    }

    #[test]
    fn config_target_metadata_reads_endpoint_and_auth_without_executing_ssh() {
        let metadata = config_target_metadata(
            "Host lab\n  HostName lab.example.edu\n  User student\n  Port 2222\n  PubkeyAuthentication no\n  PreferredAuthentications keyboard-interactive,password\nHost *\n  Port 22\n",
            "lab",
        )
        .unwrap();
        assert_eq!(metadata.user.as_deref(), Some("student"));
        assert_eq!(metadata.host.as_deref(), Some("lab.example.edu"));
        assert_eq!(metadata.port, Some(2222));
        assert_eq!(metadata.authentication_method, SshAuthMethod::Password);
    }

    #[test]
    fn config_target_metadata_applies_safe_wildcard_defaults() {
        let metadata = config_target_metadata(
            "Host lab\n  HostName 10.0.0.8\nHost *\n  User student\n  Port 2200\n",
            "lab",
        )
        .unwrap();
        assert_eq!(metadata.host.as_deref(), Some("10.0.0.8"));
        assert_eq!(metadata.user.as_deref(), Some("student"));
        assert_eq!(metadata.port, Some(2200));
    }
    #[test]
    fn skill_projection_payload_accepts_only_bounded_allowlisted_metadata() {
        let valid = serde_json::json!({
            "operation":"prepare",
            "tool":"codex",
            "skillName":"safe-skill",
            "skillHash":"a".repeat(64),
            "fileCount":1,
            "totalSize":8,
            "manifestBase64":"YWJjCg==",
            "directoriesBase64":""
        });
        let payload = skill_payload(&valid).unwrap();
        assert!(!payload.contains('\r'), "Linux shell payload must use LF");
        assert!(payload.contains("skill_name='safe-skill'"));
        assert!(payload.contains("skills_staging=\"$staging_root/skills\""));
        for (field, value) in [
            ("skillName", "../escape"),
            ("skillName", ".proxyenv-owner"),
            ("tool", "other"),
            ("operation", "execute"),
        ] {
            let mut invalid = valid.clone();
            invalid[field] = serde_json::json!(value);
            assert!(skill_payload(&invalid).is_err(), "accepted {field}={value}");
        }
        let mut oversized = valid;
        oversized["totalSize"] = serde_json::json!(8 * 1024 * 1024 + 1);
        assert!(skill_payload(&oversized).is_err());
    }
    #[test]
    fn skill_projection_script_uses_staging_ownership_and_atomic_activation() {
        let script = linux::SKILL_SCRIPT;
        for required in [
            "skills_staging=\"$staging_root/skills\"",
            ".proxyenv-owner",
            ".proxyenv-manifest",
            "sha256sum",
            "mv \"$stage\" \"$destination\"",
            "owner_matches \"$destination\"",
        ] {
            assert!(script.contains(required), "missing {required}");
        }
        for forbidden in ["scp -r", ".bashrc", ".profile", "sudo "] {
            assert!(!script.contains(forbidden), "found {forbidden}");
        }
    }
    #[cfg(windows)]
    #[test]
    #[ignore = "executed as an owned subprocess by owned_process_ends_on_drop"]
    fn owned_sleep_child() {
        std::thread::sleep(Duration::from_secs(30));
    }
    #[cfg(windows)]
    #[test]
    fn owned_process_ends_on_drop() {
        use windows::Win32::{
            Foundation::{CloseHandle, WAIT_OBJECT_0},
            System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
        };
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "features::remote_bridge::ssh::tests::owned_sleep_child",
                "--ignored",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut owned = OwnedChild::spawn(&mut command).unwrap();
        assert!(owned.child.try_wait().unwrap().is_none());
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, owned.child.id()).unwrap() };
        drop(owned);
        unsafe {
            assert_eq!(WaitForSingleObject(handle, 2000), WAIT_OBJECT_0);
            let _ = CloseHandle(handle);
        }
    }

    #[test]
    fn revoked_host_key_and_changed_host_key_are_blocked_while_unknown_stays_confirmable() {
        assert_eq!(
            classify_ssh_error("Host key for [host]:22 has been revoked."),
            "hostKeyChanged"
        );
        assert_eq!(
            classify_ssh_error("Certificate key has been revoked; Host key verification failed."),
            "hostKeyChanged"
        );
        assert_eq!(
            classify_ssh_error("WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!"),
            "hostKeyChanged"
        );
        assert_eq!(
            classify_ssh_error("No ED25519 host key is known; Host key verification failed."),
            "hostKey"
        );
    }

    #[test]
    fn interactive_mode_enables_strict_ask_while_batch_stays_yes() {
        let interactive_args: Vec<_> = command_with_mode(CommandMode::Interactive)
            .unwrap()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(interactive_args.contains(&"-oStrictHostKeyChecking=ask".to_owned()));
        assert!(interactive_args.contains(&"-oBatchMode=no".to_owned()));
        assert!(interactive_args.contains(&"-oControlMaster=no".to_owned()));

        let batch_args: Vec<_> = command_with_mode(CommandMode::Batch)
            .unwrap()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(batch_args.contains(&"-oStrictHostKeyChecking=yes".to_owned()));
        assert!(batch_args.contains(&"-oBatchMode=yes".to_owned()));
    }

    #[test]
    fn probe_registry_cancels_matching_target_without_affecting_other_targets() {
        let target_a = ActiveProbeRegistration::register("target-a", None, None);
        let target_b = ActiveProbeRegistration::register("target-b", None, None);
        cancel_probes(Some("target-a"), None);
        assert!(target_a.flag.load(Ordering::Acquire));
        assert!(!target_b.flag.load(Ordering::Acquire));
        cancel_probes(None, None);
        assert!(target_b.flag.load(Ordering::Acquire));
    }

    #[test]
    fn probe_registry_scopes_cancellation_by_probe_id_and_handles_early_cancel_race() {
        // Same device cancel followed immediately by re-probe: old cancel must NOT cancel new probe.
        let old_probe = ActiveProbeRegistration::register("target-same", Some("probe-1"), None);
        let new_probe = ActiveProbeRegistration::register("target-same", Some("probe-2"), None);
        cancel_probes(Some("target-same"), Some("probe-1"));
        assert!(old_probe.flag.load(Ordering::Acquire));
        assert!(
            !new_probe.flag.load(Ordering::Acquire),
            "delayed cancel for probe-1 must not cancel probe-2 on the same target"
        );

        // Cancel arriving BEFORE probe registration must still cancel that exact probe_id.
        cancel_probes(Some("target-race"), Some("probe-early"));
        let early_cancelled =
            ActiveProbeRegistration::register("target-race", Some("probe-early"), None);
        let unaffected =
            ActiveProbeRegistration::register("target-race", Some("probe-fresh"), None);
        assert!(early_cancelled.flag.load(Ordering::Acquire));
        assert!(!unaffected.flag.load(Ordering::Acquire));

        // App shutdown (`None, None`) cancels all remaining active probes.
        cancel_probes(None, None);
        assert!(new_probe.flag.load(Ordering::Acquire));
        assert!(unaffected.flag.load(Ordering::Acquire));
    }

    #[test]
    fn verified_platform_cache_is_fingerprint_bound_and_never_caches_unknown() {
        clear_verified_platforms();
        record_verified_platform("target-b06", "fp-1", super::super::TargetPlatform::Windows);
        assert_eq!(
            verified_platform("target-b06", "fp-1"),
            Some(super::super::TargetPlatform::Windows)
        );
        assert_eq!(verified_platform("target-b06", "fp-2"), None);
        record_verified_platform("target-b06", "fp-2", super::super::TargetPlatform::Unknown);
        assert_eq!(verified_platform("target-b06", "fp-2"), None);
        clear_verified_platforms();
    }

    #[test]
    fn platform_observation_cache_rejects_stale_out_of_order_writes_and_invalidates_on_failure() {
        clear_verified_platforms();
        let target = "target-bf02-ordering";
        // Probe 1 starts first (older), Probe 2 starts second (newer).
        let seq_old = begin_platform_observation();
        let seq_new = begin_platform_observation();

        // Older probe succeeds first with Linux.
        record_platform_observation(
            target,
            seq_old,
            Some("fp-a"),
            Some(super::super::TargetPlatform::Linux),
        );
        assert_eq!(
            verified_platform(target, "fp-a"),
            Some(super::super::TargetPlatform::Linux)
        );

        // Newer probe fails / returns Unknown / times out / is cancelled -> invalidates cache.
        record_platform_observation(target, seq_new, None, None);
        assert_eq!(verified_platform(target, "fp-a"), None);

        // Another older in-flight probe (seq_old) finishing late MUST NOT resurrect Linux.
        record_platform_observation(
            target,
            seq_old,
            Some("fp-a"),
            Some(super::super::TargetPlatform::Linux),
        );
        assert_eq!(verified_platform(target, "fp-a"), None);

        // Only a strictly newer observation can establish a new advisory entry.
        let seq_latest = begin_platform_observation();
        record_platform_observation(
            target,
            seq_latest,
            Some("fp-a"),
            Some(super::super::TargetPlatform::Linux),
        );
        assert_eq!(
            verified_platform(target, "fp-a"),
            Some(super::super::TargetPlatform::Linux)
        );
        // Config fingerprint change clears cached platform without letting older seq resurrect it.
        assert_eq!(verified_platform(target, "fp-b"), None);
        record_platform_observation(
            target,
            seq_old,
            Some("fp-a"),
            Some(super::super::TargetPlatform::Linux),
        );
        assert_eq!(verified_platform(target, "fp-a"), None);
        clear_verified_platforms();
    }

    #[cfg(windows)]
    #[test]
    fn output_before_cancellable_terminates_owned_child_promptly_when_cancelled() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "features::remote_bridge::ssh::tests::owned_sleep_child",
            "--ignored",
        ]);
        let cancel = Arc::new(AtomicBool::new(false));
        let trigger = Arc::clone(&cancel);
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            trigger.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let result = output_before_cancellable(
            command,
            None,
            started + Duration::from_secs(10),
            Some(&cancel),
        );
        handle.join().unwrap();
        assert_eq!(result.unwrap_err(), "operationCancelled");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "cancelled child did not terminate promptly"
        );
    }

    #[test]
    fn raw_strict_host_key_checking_policy_is_never_weakened_by_interactive_mode() {
        let mut nonce = [0u8; 8];
        getrandom::fill(&mut nonce).unwrap();
        let suffix = hex::encode(nonce);
        let config_path = std::env::temp_dir().join(format!("routespan-bf01-{suffix}.conf"));
        fs::write(
            &config_path,
            "Host strict-host\n  HostName strict.example\n  User alice\n  Port 2222\n  StrictHostKeyChecking yes\n\nHost ask-host\n  HostName ask.example\n  User alice\n  Port 2222\n  StrictHostKeyChecking ask\n\nHost lax-no\n  HostName laxno.example\n  User alice\n  Port 2222\n  StrictHostKeyChecking no\n\nHost lax-accept-new\n  HostName laxnew.example\n  User alice\n  Port 2222\n  StrictHostKeyChecking accept-new\n",
        )
        .unwrap();

        let resolved_for = |alias: &str| {
            let mut target = config_targets(
                &config_path,
                RemoteTargetSource::Vscode,
                "bf01-test",
                false,
                false,
            )
            .unwrap()
            .into_iter()
            .find(|item| item.public.display_name == alias)
            .unwrap();
            target.connection = Connection::Config {
                alias: alias.to_owned(),
                config: Some(config_path.clone()),
            };
            target
        };

        // 1. StrictHostKeyChecking yes -> raw StrictYes, interactive execution stays StrictYes
        let strict_target = resolved_for("strict-host");
        let strict_effective = effective_resolved_target(&strict_target).unwrap();
        let strict_meta = effective_target_metadata(&strict_effective).unwrap();
        assert_eq!(strict_meta.raw_host_key_policy, RawHostKeyPolicy::StrictYes);
        let strict_bound = BoundTarget::from_effective(strict_target, &strict_effective).unwrap();
        assert_eq!(strict_bound.host_key_policy, HostKeyPolicy::StrictYes);
        assert_eq!(
            strict_bound.map_host_key_error("hostKey".into()),
            "hostKeyStrict"
        );
        assert_eq!(
            strict_bound.map_host_key_error("hostKeyChanged".into()),
            "hostKeyChanged"
        );

        let (mut strict_interactive, strict_dest) = resolved_target_command_with_policy(
            &strict_bound.target,
            CommandMode::Interactive,
            strict_bound.host_key_policy,
        )
        .unwrap();
        let strict_args: Vec<_> = strict_interactive
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(strict_args.contains(&"-oStrictHostKeyChecking=yes".to_owned()));
        assert!(!strict_args.contains(&"-oStrictHostKeyChecking=ask".to_owned()));
        // Verify with real system `ssh -G` that the built interactive command resolves to strict yes/true.
        strict_interactive.args(["-G", &strict_dest]);
        let strict_exec_effective = output(strict_interactive, None, 8).unwrap();
        assert_eq!(
            effective_target_metadata(&strict_exec_effective)
                .unwrap()
                .raw_host_key_policy,
            RawHostKeyPolicy::StrictYes
        );

        // 2. StrictHostKeyChecking ask -> permits interactive confirmation (`ask`), batch stays `yes`
        let ask_target = resolved_for("ask-host");
        let ask_effective = effective_resolved_target(&ask_target).unwrap();
        let ask_meta = effective_target_metadata(&ask_effective).unwrap();
        assert_eq!(ask_meta.raw_host_key_policy, RawHostKeyPolicy::Ask);
        let ask_bound = BoundTarget::from_effective(ask_target, &ask_effective).unwrap();
        assert_eq!(ask_bound.host_key_policy, HostKeyPolicy::Ask);
        assert_eq!(ask_bound.map_host_key_error("hostKey".into()), "hostKey");

        let (mut ask_interactive, ask_dest) = resolved_target_command_with_policy(
            &ask_bound.target,
            CommandMode::Interactive,
            ask_bound.host_key_policy,
        )
        .unwrap();
        ask_interactive.args(["-G", &ask_dest]);
        let ask_exec_effective = output(ask_interactive, None, 8).unwrap();
        assert_eq!(
            effective_target_metadata(&ask_exec_effective)
                .unwrap()
                .raw_host_key_policy,
            RawHostKeyPolicy::Ask
        );

        // 3. Lax policies (`no` / `accept-new`) are NEVER adopted; interactive hardens to `ask`, batch to `yes`.
        for (alias, expected_raw) in [
            ("lax-no", RawHostKeyPolicy::No),
            ("lax-accept-new", RawHostKeyPolicy::AcceptNew),
        ] {
            let lax_target = resolved_for(alias);
            let lax_effective = effective_resolved_target(&lax_target).unwrap();
            let lax_meta = effective_target_metadata(&lax_effective).unwrap();
            assert_eq!(lax_meta.raw_host_key_policy, expected_raw);
            let lax_bound = BoundTarget::from_effective(lax_target, &lax_effective).unwrap();
            assert_eq!(lax_bound.host_key_policy, HostKeyPolicy::Ask);

            let (mut lax_interactive, lax_dest) = resolved_target_command_with_policy(
                &lax_bound.target,
                CommandMode::Interactive,
                lax_bound.host_key_policy,
            )
            .unwrap();
            let lax_args: Vec<_> = lax_interactive
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            assert!(lax_args.contains(&"-oStrictHostKeyChecking=ask".to_owned()));
            assert!(!lax_args
                .iter()
                .any(|a| a.contains("=no") && a.contains("StrictHostKey")));
            assert!(!lax_args.iter().any(|a| a.contains("accept-new")));
            lax_interactive.args(["-G", &lax_dest]);
            let lax_exec_effective = output(lax_interactive, None, 8).unwrap();
            assert_eq!(
                effective_target_metadata(&lax_exec_effective)
                    .unwrap()
                    .raw_host_key_policy,
                RawHostKeyPolicy::Ask
            );

            let (mut lax_batch, lax_batch_dest) =
                resolved_target_command(&lax_bound.target, CommandMode::Batch).unwrap();
            lax_batch.args(["-G", &lax_batch_dest]);
            let lax_batch_effective = output(lax_batch, None, 8).unwrap();
            assert_eq!(
                effective_target_metadata(&lax_batch_effective)
                    .unwrap()
                    .raw_host_key_policy,
                RawHostKeyPolicy::StrictYes
            );
        }

        fs::remove_file(config_path).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn tunnel_bounded_stderr_classifies_real_exit_causes_without_pipe_blocking() {
        let cases = [
            (
                "Permission denied (publickey,password).",
                HostKeyPolicy::Ask,
                "sshAuth",
            ),
            (
                "Host key verification failed.",
                HostKeyPolicy::Ask,
                "hostKey",
            ),
            (
                "Host key verification failed.",
                HostKeyPolicy::StrictYes,
                "hostKeyStrict",
            ),
            (
                "WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!",
                HostKeyPolicy::Ask,
                "hostKeyChanged",
            ),
            (
                "Warning: remote port forwarding failed for listen port 18000",
                HostKeyPolicy::Ask,
                "forwardDenied",
            ),
            (
                "ssh: connect to host 34.1.2.3 port 22: Connection timed out",
                HostKeyPolicy::Ask,
                "sshTimeout",
            ),
        ];
        for (stderr_line, policy, expected_code) in cases {
            let mut cmd = Command::new("cmd.exe");
            cmd.args([
                "/d",
                "/c",
                &format!("echo {stderr_line} 1>&2 & exit /b 255"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
            let mut owned = OwnedChild::spawn_with_bounded_stderr(&mut cmd).unwrap();
            let _ = owned.child.wait();
            assert_eq!(
                owned.classify_exit_error("forwardDenied", policy),
                expected_code,
                "stderr={stderr_line}"
            );
        }
        // Flood >8 KiB of stderr to verify bounded 4 KiB capture drains without deadlocking.
        let mut flood = Command::new("cmd.exe");
        flood
            .args([
                "/d",
                "/c",
                "for /L %i in (1,1,200) do @echo 0123456789abcdef0123456789abcdef0123456789abcdef 1>&2",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut owned = OwnedChild::spawn_with_bounded_stderr(&mut flood).unwrap();
        let status = owned.child.wait().unwrap();
        assert!(status.success());
        assert_eq!(
            owned.classify_exit_error("forwardDenied", HostKeyPolicy::Ask),
            "forwardDenied"
        );
    }

    #[cfg(windows)]
    #[test]
    fn linux_remote_command_preserves_proxy_command_and_uses_cached_password_when_allowed() {
        let mut nonce = [0u8; 8];
        getrandom::fill(&mut nonce).unwrap();
        let config_path =
            std::env::temp_dir().join(format!("routespan-gcp-proxycmd-{}.ssh", hex::encode(nonce)));
        fs::write(
            &config_path,
            "Host gcp-iap\n  HostName 34.100.200.1\n  User gcpuser\n  Port 22\n  ProxyCommand gcloud compute start-iap-tunnel %h %p\n  CheckHostIP yes\n",
        )
        .unwrap();
        let resolved = ResolvedTarget {
            public: RemoteTarget {
                id: "openssh|test|gcp-iap".into(),
                display_name: "gcp-iap".into(),
                source: RemoteTargetSource::Openssh,
                source_label: "OpenSSH".into(),
                config_path: config_path.to_string_lossy().into_owned(),
                ssh_alias: Some("gcp-iap".into()),
                host: Some("34.100.200.1".into()),
                user: Some("gcpuser".into()),
                port: Some(22),
                identity_file: None,
                authentication_method: SshAuthMethod::Unknown,
                available: true,
                compatibility: RemoteTargetCompatibility::Compatible,
                unavailable_reason: None,
                can_open_vscode: false,
                can_open_mobaxterm: false,
            },
            connection: Connection::Config {
                alias: "gcp-iap".into(),
                config: Some(config_path.clone()),
            },
            config_path: config_path.clone(),
        };
        let effective = effective_resolved_target(&resolved).unwrap();
        // Windows read-only direct probe rightly refuses ProxyCommand/CheckHostIP=yes...
        assert!(
            !crate::features::remote_bridge::target_os::windows::allows_direct_probe(&effective)
        );
        // ...while Linux BoundTarget::from_effective + build_remote_command MUST allow it
        // without injecting `-oProxyCommand=none` or `-oProxyJump=none`!
        let bound = BoundTarget::from_effective(resolved, &effective).unwrap();
        let (cmd, destination) = bound.build_remote_command().unwrap();
        assert_eq!(destination, "gcp-iap");
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!args.iter().any(|a| a == "-oProxyCommand=none"));
        assert!(!args.iter().any(|a| a == "-oProxyJump=none"));
        fs::remove_file(config_path).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn c_f05_shared_deadline_and_cancellation_bound_linux_script_execution() {
        // 1. An already-expired shared deadline fails immediately with sshTimeout.
        let started = Instant::now();
        let err = execute_linux_script_before(
            (Command::new("cmd.exe"), "/c".into()),
            Zeroizing::new("echo ok\n".into()),
            Instant::now() - Duration::from_millis(10),
            None,
        )
        .unwrap_err();
        assert_eq!(err, "sshTimeout");
        assert!(started.elapsed() < Duration::from_millis(250));

        // 2. Pre-cancelled token immediately fails with operationCancelled.
        let cancel = AtomicBool::new(true);
        let err = execute_linux_script_before(
            (Command::new("cmd.exe"), "/c".into()),
            Zeroizing::new("echo ok\n".into()),
            Instant::now() + Duration::from_secs(5),
            Some(&cancel),
        )
        .unwrap_err();
        assert_eq!(err, "operationCancelled");

        // 3. A slow process respects the remaining absolute deadline (not 25s).
        let mut slow = Command::new("cmd.exe");
        slow.args(["/d", "/c", "ping -n 10 127.0.0.1 >nul"]);
        let started = Instant::now();
        let err = output_before_cancellable(
            slow,
            None,
            Instant::now() + Duration::from_millis(250),
            None,
        )
        .unwrap_err();
        assert_eq!(err, "sshTimeout");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "shared deadline must bound child execution instead of waiting 25s"
        );

        // 4. Active cancellation terminates an in-flight process promptly.
        let live_cancel = Arc::new(AtomicBool::new(false));
        let trigger = Arc::clone(&live_cancel);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            trigger.store(true, Ordering::Release);
        });
        let mut slow_cancel = Command::new("cmd.exe");
        slow_cancel.args(["/d", "/c", "ping -n 10 127.0.0.1 >nul"]);
        let started = Instant::now();
        let err = output_before_cancellable(
            slow_cancel,
            None,
            Instant::now() + Duration::from_secs(10),
            Some(live_cancel.as_ref()),
        )
        .unwrap_err();
        handle.join().unwrap();
        assert_eq!(err, "operationCancelled");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn c_f05_platform_observation_tombstone_and_out_of_order_protection() {
        use crate::features::remote_bridge::TargetPlatform;

        let target_id = "cf05-tombstone-target";
        let fp = "cf05-fingerprint-1";
        let seq1 = begin_platform_observation();
        let seq2 = begin_platform_observation();
        record_platform_observation(target_id, seq1, Some(fp), Some(TargetPlatform::Linux));
        assert_eq!(
            verified_platform(target_id, fp),
            Some(TargetPlatform::Linux)
        );
        // Newer failure writes a None tombstone and clears cached Linux observation.
        record_platform_observation(target_id, seq2, Some(fp), None);
        assert_eq!(verified_platform(target_id, fp), None);
        // Out-of-order stale seq1 result MUST NOT revive Linux over newer seq2 tombstone.
        record_platform_observation(target_id, seq1, Some(fp), Some(TargetPlatform::Linux));
        assert_eq!(verified_platform(target_id, fp), None);
        // Newer Windows observation is recorded and blocks require_linux().
        let seq3 = begin_platform_observation();
        record_platform_observation(target_id, seq3, Some(fp), Some(TargetPlatform::Windows));
        assert_eq!(
            verified_platform(target_id, fp),
            Some(TargetPlatform::Windows)
        );
        assert_eq!(
            TargetPlatform::Windows.require_linux().unwrap_err(),
            "windowsBridgeUnavailable"
        );
    }
}
