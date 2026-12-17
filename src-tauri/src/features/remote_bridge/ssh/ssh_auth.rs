use super::{
    credential_cache, ssh, target_os::linux, BridgeResult, PortAllocation, Request, SshAuthMethod,
    SshAuthMode, SshAuthState, Summary,
};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io::{Read, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;
type SharedTerminalOutput = Arc<Mutex<TerminalOutput>>;

const AUTH_MARKER_PREFIX: &str = "__PROXYENV_SSH_AUTH_";
const MAX_TERMINAL_BYTES: usize = 65_536;
const MAX_TRANSCRIPT_CHARS: usize = 8_192;
const MAX_CONTROL_BYTES: usize = 64;
const SESSION_TTL: Duration = Duration::from_secs(180);
const PROMPT_WAIT_TIMEOUT: Duration = Duration::from_secs(20);
const COMPLETION_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const EXIT_OUTPUT_DRAIN_WAIT: Duration = Duration::from_millis(200);
const EXIT_OUTPUT_FALLBACK_GRACE: Duration = Duration::from_millis(500);
const MARKER_ONLY_EXIT_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Operation {
    Check,
    ProbePlatform,
    Connect,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SessionStatus {
    Starting,
    WaitingPrompt,
    WaitingUser,
    Submitting,
    WaitingServer,
    Authenticated,
    Succeeded,
    PromptUnavailable,
    Failed,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PromptType {
    Password,
    KeyPassphrase,
    HostKeyConfirmation,
    VerificationCode,
    KeyboardInteractive,
    Unknown,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthPrompt {
    pub id: String,
    #[serde(rename = "type")]
    pub prompt_type: PromptType,
    pub message: String,
    pub secret: bool,
    pub attempt: u16,
    pub target: Option<String>,
    pub fingerprint: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PtyDiagnostic {
    pub bytes_received: u64,
    pub printable_bytes: u64,
    pub cpr_requests: u32,
    pub prompt_detected: bool,
    pub auth_marker_detected: bool,
    pub remote_result_detected: bool,
    pub output_closed: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub session_id: String,
    pub operation: Operation,
    pub status: SessionStatus,
    pub auth: SshAuthState,
    pub prompt: Option<AuthPrompt>,
    pub diagnostic: PtyDiagnostic,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Outcome {
    pub operation: Operation,
    pub ports: Option<PortAllocation>,
    pub summary: Option<Summary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<super::TargetPlatformProbe>,
}

struct TerminalOutput {
    bytes: Vec<u8>,
    authenticated: bool,
    marker: Vec<u8>,
    pending_echo: Option<Zeroizing<Vec<u8>>>,
    echo_match_len: usize,
    bytes_received: u64,
    printable_bytes: u64,
    cpr_requests: u32,
    remote_result_detected: bool,
    closed: bool,
}

pub struct PtyProcess {
    child: Box<dyn Child + Send>,
    master: Option<Box<dyn MasterPty + Send>>,
    _writer: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl PtyProcess {
    fn close_master(&mut self) {
        // On Windows ConPTY, conhost keeps the output pipe open even after the
        // child exits until ClosePseudoConsole runs on MasterPty drop. Closing
        // master after child exit flushes buffered output and delivers EOF.
        drop(self.master.take());
    }
}

impl Drop for PtyProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.close_master();
    }
}

impl ssh::ManagedSsh for PtyProcess {
    fn is_running(&mut self) -> BridgeResult<bool> {
        self.child
            .try_wait()
            .map(|status| status.is_none())
            .map_err(|_| "processFailed".into())
    }
}

enum Completion {
    CheckUnknownPlatform,
    #[cfg(windows)]
    ProbePlatform,
    ConnectVerifyPlatform {
        request: Request,
        fingerprint: String,
        bound_proxy_client_identity: Option<String>,
    },
    Connect {
        request: Request,
        summary: Box<Summary>,
        fingerprint: String,
        bound_proxy_client_identity: Option<String>,
        proxy_relay: Box<Option<super::authenticated_relay::AuthenticatedRelay>>,
        ai_relay: Box<Option<super::authenticated_relay::AuthenticatedRelay>>,
    },
}

struct StagedKnownHostsGuard {
    path: std::path::PathBuf,
}

impl StagedKnownHostsGuard {
    fn create(session_id: &str) -> BridgeResult<Self> {
        let mut nonce = [0u8; 6];
        getrandom::fill(&mut nonce).map_err(|_| "stateUnavailable")?;
        let file_name = format!(
            "routespan-kh-{}-{}.tmp",
            &session_id[..8.min(session_id.len())],
            hex::encode(nonce)
        );
        let path = std::env::temp_dir().join(file_name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&path).map_err(|_| "writeFailed")?;
        Ok(Self { path })
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for StagedKnownHostsGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn format_user_known_hosts_option(
    staged: &std::path::Path,
    existing: &[std::path::PathBuf],
) -> BridgeResult<String> {
    let mut quoted = Vec::with_capacity(1 + existing.len());
    for path in std::iter::once(staged).chain(existing.iter().map(std::path::PathBuf::as_path)) {
        let normalized = path.to_string_lossy().replace('\\', "/");
        if normalized.is_empty()
            || normalized.contains('"')
            || normalized.chars().any(char::is_control)
        {
            return Err("unsafePath".into());
        }
        quoted.push(format!("\"{normalized}\""));
    }
    Ok(format!("UserKnownHostsFile={}", quoted.join(" ")))
}

struct Session {
    id: String,
    target_id: String,
    target_host: String,
    target_user: String,
    target_port: u16,
    operation: Operation,
    auth: SshAuthState,
    status: SessionStatus,
    error: Option<String>,
    output: SharedTerminalOutput,
    output_closed_notify: Arc<Condvar>,
    writer: SharedWriter,
    process: Option<PtyProcess>,
    exit_status: Option<portable_pty::ExitStatus>,
    exited_at: Option<Instant>,
    completion: Completion,
    created_at: Instant,
    attempt: u16,
    current_prompt: Option<AuthPrompt>,
    last_prompt: Option<(PromptType, String)>,
    prompt_generation: u32,
    prompt_consumed_at: usize,
    observed_output_len: usize,
    waiting_since: Instant,
    authenticated_at: Option<Instant>,
    target_fingerprint: String,
    host_key_policy: ssh::HostKeyPolicy,
    password_candidate: Option<credential_cache::ProtectedPassword>,
    password_cache_eligible: bool,
    cached_password_attempted: bool,
    non_reusable_auth: bool,
    staged_known_hosts: Option<StagedKnownHostsGuard>,
    global_known_hosts_path: Option<std::path::PathBuf>,
    host_key_confirmed: bool,
    confirmed_host_key_sha256: Option<String>,
}

static SESSIONS: OnceLock<Mutex<HashMap<String, Session>>> = OnceLock::new();
static FINISHING: OnceLock<Mutex<HashMap<String, Arc<AtomicBool>>>> = OnceLock::new();

fn sessions() -> &'static Mutex<HashMap<String, Session>> {
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn finishing() -> &'static Mutex<HashMap<String, Arc<AtomicBool>>> {
    FINISHING.get_or_init(|| Mutex::new(HashMap::new()))
}

struct FinishingGuard {
    id: String,
    flag: Arc<AtomicBool>,
}

impl FinishingGuard {
    fn register(id: &str) -> Self {
        let flag = Arc::new(AtomicBool::new(false));
        if let Ok(mut map) = finishing().lock() {
            map.insert(id.to_owned(), Arc::clone(&flag));
        }
        Self {
            id: id.to_owned(),
            flag,
        }
    }

    fn cancelled(&self) -> bool {
        super::is_stopping() || self.flag.load(Ordering::Acquire)
    }
}

impl Drop for FinishingGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = finishing().lock() {
            map.remove(&self.id);
        }
    }
}

pub(crate) fn update_busy() -> BridgeResult<bool> {
    let sessions_busy = !sessions().try_lock().map_err(|_| "updateBusy")?.is_empty();
    let finishing_busy = !finishing().try_lock().map_err(|_| "updateBusy")?.is_empty();
    Ok(sessions_busy || finishing_busy)
}

fn lock_sessions() -> BridgeResult<std::sync::MutexGuard<'static, HashMap<String, Session>>> {
    sessions().lock().map_err(|_| "stateUnavailable".into())
}

fn session_id() -> BridgeResult<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| "stateUnavailable")?;
    Ok(hex::encode(bytes))
}

fn command_builder(command: &std::process::Command) -> CommandBuilder {
    let mut builder = CommandBuilder::new(command.get_program());
    for argument in command.get_args() {
        builder.arg(argument);
    }
    builder
}

#[derive(Default)]
enum ControlState {
    #[default]
    Ground,
    Escape,
    Csi(Vec<u8>),
    Osc {
        escape: bool,
    },
}

#[derive(Default)]
struct TerminalControlParser {
    state: ControlState,
}

struct ParsedTerminalChunk {
    printable: Vec<u8>,
    cpr_requests: u32,
}

impl TerminalControlParser {
    fn push(&mut self, bytes: &[u8]) -> ParsedTerminalChunk {
        let mut printable = Vec::with_capacity(bytes.len());
        let mut cpr_requests = 0u32;
        for &byte in bytes {
            match &mut self.state {
                ControlState::Ground if byte == 0x1b => self.state = ControlState::Escape,
                ControlState::Ground => printable.push(byte),
                ControlState::Escape if byte == b'[' => self.state = ControlState::Csi(Vec::new()),
                ControlState::Escape if byte == b']' => {
                    self.state = ControlState::Osc { escape: false }
                }
                ControlState::Escape => self.state = ControlState::Ground,
                ControlState::Csi(sequence) => {
                    if sequence.len() >= MAX_CONTROL_BYTES {
                        self.state = ControlState::Ground;
                    } else if (0x40..=0x7e).contains(&byte) {
                        if byte == b'n' && sequence.as_slice() == b"6" {
                            cpr_requests = cpr_requests.saturating_add(1);
                        }
                        self.state = ControlState::Ground;
                    } else {
                        sequence.push(byte);
                    }
                }
                ControlState::Osc { .. } if byte == 0x07 => self.state = ControlState::Ground,
                ControlState::Osc { escape } if *escape && byte == b'\\' => {
                    self.state = ControlState::Ground
                }
                ControlState::Osc { escape } => *escape = byte == 0x1b,
            }
        }
        ParsedTerminalChunk {
            printable,
            cpr_requests,
        }
    }
}

fn suppress_confirmed_echo(output: &mut TerminalOutput, bytes: &[u8]) -> Vec<u8> {
    if output.pending_echo.is_none() {
        return bytes.to_vec();
    }
    let mut visible = Vec::with_capacity(bytes.len());
    for &byte in bytes {
        let Some((expected_byte, expected_len)) =
            output.pending_echo.as_ref().and_then(|expected| {
                expected
                    .get(output.echo_match_len)
                    .copied()
                    .map(|expected_byte| (expected_byte, expected.len()))
            })
        else {
            visible.push(byte);
            continue;
        };
        if byte == expected_byte {
            output.echo_match_len += 1;
            if output.echo_match_len == expected_len {
                output.pending_echo = None;
                output.echo_match_len = 0;
            }
        } else {
            output.pending_echo = None;
            output.echo_match_len = 0;
            visible.push(byte);
        }
    }
    visible
}

fn terminal_after_marker(bytes: &[u8], marker: &[u8]) -> Option<String> {
    let marker_end = bytes
        .windows(marker.len())
        .position(|window| window == marker)?
        .saturating_add(marker.len());
    Some(strip_terminal(&bytes[marker_end..], marker))
}

fn contains_remote_result(bytes: &[u8], marker: &[u8]) -> bool {
    terminal_after_marker(bytes, marker).is_some_and(|text| {
        text.lines().any(|line| {
            let line = line.trim();
            line.starts_with('{')
                && line.ends_with('}')
                && serde_json::from_str::<serde_json::Value>(line).is_ok()
        })
    })
}

struct SpawnedPty {
    process: PtyProcess,
    writer: SharedWriter,
    output: SharedTerminalOutput,
    closed_notify: Arc<Condvar>,
}

fn wait_for_output_close(output: &SharedTerminalOutput, notify: &Condvar, timeout: Duration) {
    let Ok(guard) = output.lock() else {
        return;
    };
    if guard.closed {
        return;
    }
    let _ = notify.wait_timeout_while(guard, timeout, |state| !state.closed);
}

fn spawn(
    mut command: std::process::Command,
    destination: String,
    remote_command: String,
    marker: String,
) -> BridgeResult<SpawnedPty> {
    command.arg(destination).arg(remote_command);
    spawn_raw(command, marker)
}

fn spawn_raw(command: std::process::Command, marker: String) -> BridgeResult<SpawnedPty> {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|_| "ptyUnavailable")?;
    let mut reader = pair
        .master
        .try_clone_reader()
        .map_err(|_| "ptyUnavailable")?;
    let writer = Arc::new(Mutex::new(
        pair.master.take_writer().map_err(|_| "ptyUnavailable")?,
    ));
    let child = pair
        .slave
        .spawn_command(command_builder(&command))
        .map_err(|_| "sshMissing")?;
    drop(pair.slave);
    let output = Arc::new(Mutex::new(TerminalOutput {
        bytes: Vec::new(),
        authenticated: false,
        marker: marker.into_bytes(),
        pending_echo: None,
        echo_match_len: 0,
        bytes_received: 0,
        printable_bytes: 0,
        cpr_requests: 0,
        remote_result_detected: false,
        closed: false,
    }));
    let closed_notify = Arc::new(Condvar::new());
    let reader_output = Arc::clone(&output);
    let reader_writer = Arc::clone(&writer);
    let reader_closed_notify = Arc::clone(&closed_notify);
    thread::spawn(move || {
        let mut chunk = [0u8; 2048];
        let mut control_parser = TerminalControlParser::default();
        while let Ok(count) = reader.read(&mut chunk) {
            if count == 0 {
                break;
            }
            let parsed = control_parser.push(&chunk[..count]);
            if parsed.cpr_requests > 0 {
                if let Ok(mut stream) = reader_writer.lock() {
                    for _ in 0..parsed.cpr_requests {
                        let _ = stream.write_all(b"\x1b[1;1R");
                    }
                    let _ = stream.flush();
                }
            }
            if let Ok(mut state) = reader_output.lock() {
                state.bytes_received = state.bytes_received.saturating_add(count as u64);
                state.printable_bytes = state
                    .printable_bytes
                    .saturating_add(parsed.printable.len() as u64);
                state.cpr_requests = state.cpr_requests.saturating_add(parsed.cpr_requests);
                let visible = suppress_confirmed_echo(&mut state, &parsed.printable);
                if state.bytes.len() < MAX_TERMINAL_BYTES {
                    let remaining = MAX_TERMINAL_BYTES - state.bytes.len();
                    state
                        .bytes
                        .extend_from_slice(&visible[..visible.len().min(remaining)]);
                }
                if !state.authenticated
                    && state.marker.len() <= state.bytes.len()
                    && state
                        .bytes
                        .windows(state.marker.len())
                        .any(|window| window == state.marker)
                {
                    state.authenticated = true;
                }
                state.remote_result_detected = contains_remote_result(&state.bytes, &state.marker);
            }
        }
        if let Ok(mut state) = reader_output.lock() {
            state.closed = true;
        }
        reader_closed_notify.notify_all();
    });
    Ok(SpawnedPty {
        process: PtyProcess {
            child,
            master: Some(pair.master),
            _writer: Arc::clone(&writer),
        },
        writer,
        output,
        closed_notify,
    })
}

fn strip_terminal(bytes: &[u8], marker: &[u8]) -> String {
    let mut clean = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            0x1b if bytes.get(index + 1) == Some(&b'[') => {
                index += 2;
                while index < bytes.len() {
                    let byte = bytes[index];
                    index += 1;
                    if (0x40..=0x7e).contains(&byte) {
                        break;
                    }
                }
            }
            0x1b if bytes.get(index + 1) == Some(&b']') => {
                index += 2;
                while index < bytes.len() {
                    if bytes[index] == 0x07 {
                        index += 1;
                        break;
                    }
                    if bytes[index] == 0x1b && bytes.get(index + 1) == Some(&b'\\') {
                        index += 2;
                        break;
                    }
                    index += 1;
                }
            }
            b'\r' => {
                if clean.last() != Some(&b'\n') {
                    clean.push(b'\n');
                }
                index += 1;
            }
            0x08 => {
                clean.pop();
                index += 1;
            }
            byte if byte == b'\n' || byte == b'\t' || byte >= 0x20 => {
                clean.push(byte);
                index += 1;
            }
            _ => index += 1,
        }
    }
    let text = String::from_utf8_lossy(&clean)
        .replace(std::str::from_utf8(marker).unwrap_or_default(), "");
    let chars: Vec<_> = text.chars().collect();
    let start = chars.len().saturating_sub(MAX_TRANSCRIPT_CHARS);
    chars[start..].iter().collect::<String>().trim().to_owned()
}

fn tail_lines(text: &str, count: usize) -> String {
    let lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    let start = lines.len().saturating_sub(count);
    let joined = lines[start..].join("\n");
    let chars = joined.chars().collect::<Vec<_>>();
    let start = chars.len().saturating_sub(512);
    chars[start..].iter().collect::<String>()
}

fn current_line(text: &str) -> &str {
    text.lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
        .unwrap_or("")
}

fn fingerprint(text: &str) -> Option<String> {
    let start = text.find("SHA256:")?;
    let value = text[start..]
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches(|character: char| matches!(character, '.' | ',' | ';' | ')' | ']'));
    (!value.is_empty() && value.len() <= 160).then(|| value.to_owned())
}

fn safe_passphrase_prompt(line: &str) -> String {
    let Some(start) = line.find(['\'', '"']) else {
        return "Enter passphrase for SSH key:".into();
    };
    let quote = line.as_bytes()[start] as char;
    let rest = &line[start + 1..];
    let Some(end) = rest.find(quote) else {
        return "Enter passphrase for SSH key:".into();
    };
    let name = std::path::Path::new(&rest[..end])
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("SSH key");
    format!("Enter passphrase for key '{name}':")
}

fn parse_ssh_prompt(text: &str, attempt: u16) -> Option<AuthPrompt> {
    if text.is_empty() {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    let line = current_line(text);
    let line_lower = line.to_ascii_lowercase();
    let make = |prompt_type, message: String, secret| AuthPrompt {
        id: String::new(),
        prompt_type,
        message,
        secret,
        attempt,
        target: None,
        fingerprint: None,
    };

    let host_key_compromised = lower.contains("remote host identification has changed")
        || (lower.contains("offending") && lower.contains("known_hosts"))
        || (lower.contains("revoked")
            && (lower.contains("host key")
                || lower.contains("certificate")
                || lower.contains("key")));
    if !host_key_compromised
        && lower.contains("are you sure you want to continue connecting")
        && (lower.contains("yes/no") || lower.contains("fingerprint"))
    {
        let mut prompt = make(PromptType::HostKeyConfirmation, tail_lines(text, 4), false);
        prompt.fingerprint = fingerprint(text);
        return Some(prompt);
    }
    if line_lower.contains("enter passphrase for key") {
        return Some(make(
            PromptType::KeyPassphrase,
            safe_passphrase_prompt(line),
            true,
        ));
    }
    if line_lower.contains("verification code")
        || line_lower == "otp:"
        || line_lower.contains("one-time password")
        || line_lower.contains("one time password")
    {
        return Some(make(PromptType::VerificationCode, line.to_owned(), true));
    }
    if line_lower.ends_with("password:") {
        return Some(make(PromptType::Password, line.to_owned(), true));
    }
    let password_like = line_lower.contains("password")
        || line_lower.contains("passcode")
        || line.contains("密码")
        || line.contains("口令");
    let prompt_terminated = line.ends_with(':') || line.ends_with('：');
    if password_like && (prompt_terminated || line_lower == "password") {
        // Arbitrary keyboard-interactive text must not become a reusable
        // account password merely because it contains a password-like word.
        return Some(make(PromptType::KeyboardInteractive, line.to_owned(), true));
    }
    if ["duo", "token:", "challenge:", "response:"]
        .iter()
        .any(|pattern| line_lower.contains(pattern))
    {
        return Some(make(
            PromptType::KeyboardInteractive,
            line.to_owned(),
            !line_lower.contains("yes/no"),
        ));
    }
    if line.ends_with(':') || line.ends_with('?') {
        return Some(make(PromptType::Unknown, line.to_owned(), false));
    }
    None
}

fn classify_error(transcript: &str) -> String {
    ssh::classify_ssh_error(transcript)
}

fn valid_response(response: &str) -> bool {
    !response.is_empty()
        && response.len() <= 4096
        && !response
            .as_bytes()
            .iter()
            .any(|byte| matches!(byte, b'\r' | b'\n' | 0))
}

fn matching_prompt<'a>(
    prompt: Option<&'a AuthPrompt>,
    prompt_id: &str,
) -> BridgeResult<&'a AuthPrompt> {
    prompt
        .filter(|prompt| prompt.id == prompt_id)
        .ok_or_else(|| "sshAuthPromptChanged".into())
}

fn transcript(output: &SharedTerminalOutput) -> BridgeResult<(String, bool, bool, usize)> {
    let output = output.lock().map_err(|_| "stateUnavailable")?;
    Ok((
        strip_terminal(&output.bytes, &output.marker),
        output.authenticated,
        output.closed,
        output.bytes.len(),
    ))
}

fn terminal_delta(output: &SharedTerminalOutput, start: usize) -> BridgeResult<String> {
    let output = output.lock().map_err(|_| "stateUnavailable")?;
    let bytes = output.bytes.get(start..).unwrap_or_default();
    Ok(strip_terminal(bytes, &output.marker))
}

fn diagnostic(output: &SharedTerminalOutput, prompt_detected: bool) -> BridgeResult<PtyDiagnostic> {
    let output = output.lock().map_err(|_| "stateUnavailable")?;
    Ok(PtyDiagnostic {
        bytes_received: output.bytes_received,
        printable_bytes: output.printable_bytes,
        cpr_requests: output.cpr_requests,
        prompt_detected,
        auth_marker_detected: output.authenticated,
        remote_result_detected: output.remote_result_detected,
        output_closed: output.closed,
    })
}

fn parse_json_result(output: &SharedTerminalOutput, operation: &str) -> BridgeResult<()> {
    let output = output.lock().map_err(|_| "stateUnavailable")?;
    let text = terminal_after_marker(&output.bytes, &output.marker).ok_or("remoteUnsupported")?;
    let json_line = text
        .lines()
        .rev()
        .find(|line| line.trim_start().starts_with('{'))
        .ok_or("remoteUnsupported")?;
    linux::parse_remote_output(operation, json_line).map(|_| ())
}

pub fn begin(
    operation: Operation,
    target_id: String,
    request: Option<Request>,
) -> BridgeResult<Snapshot> {
    cleanup();
    ssh::validate_target(&target_id)?;
    let id = session_id()?;
    if operation == Operation::Connect {
        if request.as_ref().ok_or("invalidRequest")?.target_id != target_id {
            return Err("invalidTarget".into());
        }
        super::mark_interactive_connecting(&id)?;
    }
    let result = begin_session(&id, operation, target_id, request);
    if operation == Operation::Connect && result.is_err() {
        super::cancel_interactive_connect(&id, None);
    }
    result
}

fn begin_session(
    id: &str,
    operation: Operation,
    target_id: String,
    request: Option<Request>,
) -> BridgeResult<Snapshot> {
    let target_fingerprint = ssh::fingerprint(&target_id)?;
    let marker = format!("{AUTH_MARKER_PREFIX}{id}__");
    let spec = match operation {
        #[cfg(windows)]
        Operation::ProbePlatform => ssh::probe_login_command(&target_id, &target_fingerprint)?,
        _ => ssh::interactive_target_command(&target_id, Some(&target_fingerprint))?,
    };
    let mut command = spec.command;
    let destination = spec.destination;
    let host_key_policy = spec.host_key_policy;
    let target_host = spec.host;
    let target_user = spec.user;
    let target_port = spec.port;
    let mut existing_known_hosts = spec.user_known_hosts_files;
    if existing_known_hosts.is_empty() {
        if let Some(default_path) = super::recovery::default_known_hosts_path() {
            existing_known_hosts.push(default_path);
        }
    }
    let global_known_hosts_path = existing_known_hosts.first().cloned();
    // DF-CLOSE-02 / R-04: When interactive host-key approval is allowed (`Ask`),
    // isolate newly confirmed host keys in a per-session staged file so OpenSSH
    // never mutates the shared global `known_hosts` before transactional target
    // verification and RecoveryJournal intent persistence.
    let staged_known_hosts = if host_key_policy == ssh::HostKeyPolicy::Ask {
        let guard = StagedKnownHostsGuard::create(id)?;
        let option = format_user_known_hosts_option(guard.path(), &existing_known_hosts)?;
        command.arg("-o").arg(option);
        Some(guard)
    } else {
        None
    };
    let (remote_command, completion) = match operation {
        #[cfg(windows)]
        Operation::ProbePlatform => (format!("echo {marker}"), Completion::ProbePlatform),
        #[cfg(not(windows))]
        Operation::ProbePlatform => return Err("targetUnsupported".into()),
        Operation::Check => {
            command.arg("-oClearAllForwardings=yes");
            // Advisory UI platform cache may only fail-fast on known non-Linux
            // targets; it must NEVER substitute for fresh same-operation Linux
            // verification before executing a Linux shell payload.
            match ssh::verified_platform(&target_id, &target_fingerprint) {
                Some(super::TargetPlatform::Windows) => {
                    return Err("windowsBridgeUnavailable".into());
                }
                Some(super::TargetPlatform::Unsupported) => {
                    return Err("remoteUnsupported".into());
                }
                Some(super::TargetPlatform::Linux)
                | Some(super::TargetPlatform::Unknown)
                | None => {
                    // Authenticate/confirm host key via platform-neutral `echo`, then
                    // obtain fresh positive OS evidence in this operation before
                    // storing credentials or running any Linux script.
                    (format!("echo {marker}"), Completion::CheckUnknownPlatform)
                }
            }
        }
        Operation::Connect => {
            let request = request.ok_or("invalidRequest")?;
            match super::prepare_interactive_connect(&request)? {
                super::InteractiveConnectPlan::VerifiedLinux(plan) => {
                    let super::VerifiedInteractiveConnectPlan {
                        summary,
                        fingerprint,
                        bound_proxy_client_identity,
                        endpoints,
                        proxy_relay,
                        ai_relay,
                    } = *plan;
                    if fingerprint != target_fingerprint {
                        return Err("sshConfigChanged".into());
                    }
                    command.arg("-oClearAllForwardings=no");
                    for (remote, host, local) in &endpoints {
                        let host = if host.contains(':') {
                            format!("[{host}]")
                        } else {
                            host.clone()
                        };
                        command
                            .arg("-R")
                            .arg(format!("127.0.0.1:{remote}:{host}:{local}"));
                    }
                    let ports = endpoints
                        .iter()
                        .map(|endpoint| endpoint.0)
                        .collect::<Vec<_>>();
                    (
                        linux::tunnel_remote_command(&ports, &marker),
                        Completion::Connect {
                            request,
                            summary,
                            fingerprint,
                            bound_proxy_client_identity,
                            proxy_relay: Box::new(proxy_relay),
                            ai_relay: Box::new(ai_relay),
                        },
                    )
                }
                super::InteractiveConnectPlan::VerifyPlatformFirst {
                    fingerprint,
                    bound_proxy_client_identity,
                } => {
                    if fingerprint != target_fingerprint {
                        return Err("sshConfigChanged".into());
                    }
                    command.arg("-oClearAllForwardings=yes");
                    (
                        format!("echo {marker}"),
                        Completion::ConnectVerifyPlatform {
                            request,
                            fingerprint,
                            bound_proxy_client_identity,
                        },
                    )
                }
            }
        }
    };
    if operation == Operation::Connect {
        super::ensure_interactive_connect(id)?;
    }
    let spawned = spawn(command, destination, remote_command, marker)?;
    let session = Session {
        id: id.into(),
        target_id,
        target_host,
        target_user,
        target_port,
        operation,
        auth: SshAuthState {
            mode: SshAuthMode::Interactive,
            method: SshAuthMethod::Unknown,
            authenticated: false,
            password_stored: operation != Operation::ProbePlatform
                && credential_cache::contains(&target_fingerprint),
        },
        status: SessionStatus::Starting,
        error: None,
        output: spawned.output,
        output_closed_notify: spawned.closed_notify,
        writer: spawned.writer,
        process: Some(spawned.process),
        exit_status: None,
        exited_at: None,
        completion,
        created_at: Instant::now(),
        attempt: 1,
        current_prompt: None,
        last_prompt: None,
        prompt_generation: 0,
        prompt_consumed_at: 0,
        observed_output_len: 0,
        waiting_since: Instant::now(),
        authenticated_at: None,
        target_fingerprint,
        host_key_policy,
        password_candidate: None,
        password_cache_eligible: true,
        cached_password_attempted: false,
        non_reusable_auth: false,
        staged_known_hosts,
        global_known_hosts_path,
        host_key_confirmed: false,
        confirmed_host_key_sha256: None,
    };
    lock_sessions()?.insert(id.into(), session);
    let result = (|| {
        if operation == Operation::Connect {
            super::ensure_interactive_connect(id)?;
        }
        state(id)
    })();
    if result.is_err() {
        let retired = lock_sessions()?.remove(id);
        drop(retired);
    }
    result
}

pub fn state(session_id: &str) -> BridgeResult<Snapshot> {
    let mut sessions = lock_sessions()?;
    let session = sessions
        .get_mut(session_id)
        .ok_or("sshAuthSessionMissing")?;
    if session.exit_status.is_none() {
        if let Some(status) = session
            .process
            .as_mut()
            .ok_or("sshAuthSessionMissing")?
            .child
            .try_wait()
            .map_err(|_| "processFailed")?
        {
            session.exit_status = Some(status);
            session.exited_at = Some(Instant::now());
        }
    }
    if session.exit_status.is_some() {
        if let Some(process) = session.process.as_mut() {
            process.close_master();
        }
        wait_for_output_close(
            &session.output,
            &session.output_closed_notify,
            EXIT_OUTPUT_DRAIN_WAIT,
        );
    }
    let (terminal_text, authenticated, output_closed, output_len) = transcript(&session.output)?;
    if output_len > session.observed_output_len {
        session.observed_output_len = output_len;
        session.waiting_since = Instant::now();
    }
    session.auth.authenticated = authenticated;
    if authenticated && session.authenticated_at.is_none() {
        session.authenticated_at = Some(Instant::now());
    }
    if authenticated && session.auth.method == SshAuthMethod::Unknown {
        session.auth.method = ssh::non_interactive_auth_method(&session.target_id);
    }
    let exit = session.exit_status.clone();
    let exit_drained = output_closed
        || session
            .exited_at
            .is_some_and(|exited| exited.elapsed() >= EXIT_OUTPUT_FALLBACK_GRACE);
    let remote_result_ready = session
        .output
        .lock()
        .map_err(|_| "stateUnavailable")?
        .remote_result_detected;
    if matches!(
        session.status,
        SessionStatus::PromptUnavailable | SessionStatus::Failed
    ) {
        // Preserve terminal failure/diagnostic state across subsequent polls.
    } else {
        let completion_timed_out = session
            .authenticated_at
            .is_some_and(|started| started.elapsed() >= COMPLETION_WAIT_TIMEOUT);
        let marker_only_settled = session
            .authenticated_at
            .is_some_and(|started| started.elapsed() >= MARKER_ONLY_EXIT_GRACE);
        match (&session.completion, exit.as_ref(), exit_drained) {
            #[cfg(windows)]
            (Completion::ProbePlatform, Some(status), true)
                if authenticated && status.success() =>
            {
                session.status = SessionStatus::Succeeded;
            }
            (
                Completion::CheckUnknownPlatform | Completion::ConnectVerifyPlatform { .. },
                Some(status),
                true,
            ) if authenticated && status.success() => {
                session.status = SessionStatus::Succeeded;
            }
            #[cfg(windows)]
            (Completion::ProbePlatform, None, _) if authenticated && marker_only_settled => {
                // Marker-only `echo` already proved interactive auth succeeded; do not
                // fail with sshAuthCompletionTimeout if a ProxyCommand lingers on exit.
                session.status = SessionStatus::Succeeded;
            }
            (
                Completion::CheckUnknownPlatform | Completion::ConnectVerifyPlatform { .. },
                None,
                _,
            ) if authenticated && marker_only_settled => {
                session.status = SessionStatus::Succeeded;
            }
            (Completion::Connect { .. }, None, _) if authenticated && remote_result_ready => {
                match parse_json_result(&session.output, "verify") {
                    Ok(()) => session.status = SessionStatus::Succeeded,
                    Err(code) => {
                        session.status = SessionStatus::Failed;
                        session.error = Some(code);
                    }
                }
            }
            (Completion::Connect { .. }, None, _) if authenticated => {
                // Frozen `tunnel_remote_command` prints the auth marker ONLY AFTER
                // `ss -H -ltn` verifies all forwarded 127.0.0.1 loopback listeners
                // and rejects wildcard bindings (exit 74) or forward failure (exit 73).
                session.status = SessionStatus::Succeeded;
            }
            (Completion::Connect { .. }, Some(status), true) => {
                session.status = SessionStatus::Failed;
                let code = match status.exit_code() {
                    74 => "unsafeBinding".into(),
                    73 => "forwardDenied".into(),
                    _ => classify_error(&terminal_text),
                };
                session.error = Some(
                    if code == "hostKey" && session.host_key_policy == ssh::HostKeyPolicy::StrictYes
                    {
                        "hostKeyStrict".into()
                    } else {
                        code
                    },
                );
            }
            (_, Some(_), true) => {
                session.status = SessionStatus::Failed;
                let code = classify_error(&terminal_text);
                session.error = Some(
                    if code == "hostKey" && session.host_key_policy == ssh::HostKeyPolicy::StrictYes
                    {
                        "hostKeyStrict".into()
                    } else {
                        code
                    },
                );
            }
            (_, _, _) if completion_timed_out => {
                session.status = SessionStatus::Failed;
                session.error = Some("sshAuthCompletionTimeout".into());
                let process = session.process.as_mut().ok_or("sshAuthSessionMissing")?;
                let _ = process.child.kill();
                process.close_master();
            }
            (_, _, _) if authenticated => session.status = SessionStatus::Authenticated,
            _ => {
                if session.current_prompt.is_none() && output_len > session.prompt_consumed_at {
                    let delta = terminal_delta(&session.output, session.prompt_consumed_at)?;
                    if let Some(mut prompt) = parse_ssh_prompt(&delta, session.attempt) {
                        if prompt.prompt_type == PromptType::HostKeyConfirmation
                            && session.host_key_policy != ssh::HostKeyPolicy::Ask
                        {
                            session.status = SessionStatus::Failed;
                            session.error = Some("hostKeyStrict".into());
                            let process =
                                session.process.as_mut().ok_or("sshAuthSessionMissing")?;
                            let _ = process.child.kill();
                            process.close_master();
                        } else {
                            let rejected = delta
                                .to_ascii_lowercase()
                                .contains("permission denied, please try again");
                            if rejected && session.cached_password_attempted {
                                credential_cache::clear_if_matches(&session.target_fingerprint);
                                session.auth.password_stored = false;
                                session.cached_password_attempted = false;
                            }
                            if !matches!(
                                prompt.prompt_type,
                                PromptType::Password | PromptType::HostKeyConfirmation
                            ) {
                                if session.operation != Operation::ProbePlatform {
                                    credential_cache::clear_if_matches(&session.target_fingerprint);
                                }
                                session.auth.password_stored = false;
                                session.password_cache_eligible = false;
                                session.password_candidate = None;
                            }
                            session.prompt_generation = session.prompt_generation.saturating_add(1);
                            prompt.id = format!("{}:{}", session.id, session.prompt_generation);
                            session.last_prompt =
                                Some((prompt.prompt_type, prompt.message.clone()));
                            let mut submitted_cached_password = false;
                            if prompt.prompt_type == PromptType::Password
                                && session.operation != Operation::ProbePlatform
                                && !rejected
                                && !session.cached_password_attempted
                            {
                                match credential_cache::reveal(&session.target_fingerprint) {
                                    Ok(Some(mut password)) => {
                                        session.cached_password_attempted = true;
                                        session.auth.password_stored = true;
                                        write_response(
                                            session,
                                            password.as_slice(),
                                            SshAuthMethod::Password,
                                            true,
                                        )?;
                                        password.clear();
                                        submitted_cached_password = true;
                                    }
                                    Err(_) => {
                                        credential_cache::clear_if_matches(
                                            &session.target_fingerprint,
                                        );
                                        session.auth.password_stored = false;
                                    }
                                    Ok(None) => {}
                                }
                            }
                            if !submitted_cached_password {
                                session.current_prompt = Some(prompt);
                                session.status = SessionStatus::WaitingUser;
                                if rejected {
                                    session.password_candidate = None;
                                    session.error = Some("sshAuthRejected".into());
                                }
                            }
                        }
                    }
                }
                if session.status == SessionStatus::Failed {
                    // Preserve strict host-key rejection set above.
                } else if session.current_prompt.is_some() {
                    session.status = SessionStatus::WaitingUser;
                } else if session.waiting_since.elapsed() >= PROMPT_WAIT_TIMEOUT {
                    session.status = SessionStatus::PromptUnavailable;
                    session.error = Some("sshAuthPromptUnavailable".into());
                    let process = session.process.as_mut().ok_or("sshAuthSessionMissing")?;
                    let _ = process.child.kill();
                    process.close_master();
                } else if matches!(session.status, SessionStatus::Submitting) {
                    session.status = SessionStatus::WaitingServer;
                } else if session.status != SessionStatus::WaitingServer {
                    session.status = SessionStatus::WaitingPrompt;
                }
            }
        }
    }
    if session.status == SessionStatus::Failed
        && session.cached_password_attempted
        && matches!(
            session.error.as_deref(),
            Some("sshAuth" | "sshAuthRejected")
        )
    {
        credential_cache::clear_if_matches(&session.target_fingerprint);
        session.auth.password_stored = false;
        session.cached_password_attempted = false;
    }
    let prompt_detected = session.current_prompt.is_some() || session.last_prompt.is_some();
    let prompt = (session.status == SessionStatus::WaitingUser)
        .then(|| session.current_prompt.clone())
        .flatten();
    let terminal_diagnostic = diagnostic(&session.output, prompt_detected)?;
    Ok(Snapshot {
        session_id: session.id.clone(),
        operation: session.operation,
        status: session.status,
        auth: session.auth,
        prompt,
        diagnostic: terminal_diagnostic,
        error: session.error.clone(),
    })
}

fn write_response(
    session: &mut Session,
    response: &[u8],
    method: SshAuthMethod,
    suppress_echo: bool,
) -> BridgeResult<()> {
    let (_, _, _, output_len) = transcript(&session.output)?;
    session.auth.method = method;
    session.status = SessionStatus::Submitting;
    session.error = None;
    session.attempt = session.attempt.saturating_add(1);
    session.prompt_consumed_at = output_len;
    session.current_prompt = None;
    session.waiting_since = Instant::now();
    if suppress_echo {
        let mut output = session.output.lock().map_err(|_| "stateUnavailable")?;
        output.pending_echo = Some(Zeroizing::new(response.to_vec()));
        output.echo_match_len = 0;
    }
    let mut writer = session.writer.lock().map_err(|_| "stateUnavailable")?;
    writer
        .write_all(response)
        .and_then(|_| writer.write_all(b"\r"))
        .and_then(|_| writer.flush())
        .map_err(|_| "processFailed".into())
}

fn map_followup_auth_error(code: String, non_reusable_auth: bool, has_password: bool) -> String {
    if code == "sshAuth" && non_reusable_auth && !has_password {
        "sshAuthNotReusable".into()
    } else {
        code
    }
}

pub fn submit(session_id: &str, prompt_id: &str, response: String) -> BridgeResult<Snapshot> {
    if !valid_response(&response) {
        return Err("sshAuthInputInvalid".into());
    }
    let mut response = Zeroizing::new(response);
    {
        let mut sessions = lock_sessions()?;
        let session = sessions
            .get_mut(session_id)
            .ok_or("sshAuthSessionMissing")?;
        if session.auth.authenticated || session.status != SessionStatus::WaitingUser {
            return Err("sshAuthSessionClosed".into());
        }
        let prompt = matching_prompt(session.current_prompt.as_ref(), prompt_id)?;
        if prompt.prompt_type == PromptType::HostKeyConfirmation {
            return Err("sshAuthInputInvalid".into());
        }
        let method = match prompt.prompt_type {
            PromptType::Password => SshAuthMethod::Password,
            PromptType::KeyPassphrase => SshAuthMethod::IdentityFile,
            _ => SshAuthMethod::KeyboardInteractive,
        };
        if matches!(
            prompt.prompt_type,
            PromptType::KeyPassphrase
                | PromptType::VerificationCode
                | PromptType::KeyboardInteractive
        ) {
            session.non_reusable_auth = true;
        }
        if prompt.prompt_type == PromptType::Password && session.password_cache_eligible {
            session.password_candidate =
                credential_cache::protect(response.as_bytes(), &session.target_fingerprint).ok();
        } else if prompt.prompt_type != PromptType::HostKeyConfirmation {
            session.password_cache_eligible = false;
            session.password_candidate = None;
        }
        write_response(session, response.as_bytes(), method, prompt.secret)?;
    }
    response.clear();
    state(session_id)
}

fn commit_confirmed_known_hosts(session: &mut Session) -> BridgeResult<()> {
    if !session.host_key_confirmed {
        return Ok(());
    }
    let Some(staged) = session.staged_known_hosts.take() else {
        return Ok(());
    };
    let global_path = session
        .global_known_hosts_path
        .clone()
        .or_else(super::recovery::default_known_hosts_path)
        .ok_or("sshConfigMissing")?;
    let journal = super::recovery::RecoveryJournal::open_default()?;
    let (platform, generation) = super::lock()
        .map(|s| (s.resolved_target_platform(), s.connection_generation))
        .unwrap_or((super::recovery::TargetPlatformKind::Unknown, 0));
    let now = super::recovery_now_secs();
    super::recovery::known_hosts::commit_staged_known_hosts_transactional(
        &journal,
        &session.target_id,
        &session.target_fingerprint,
        &session.target_user,
        platform,
        &session.id,
        generation,
        staged.path(),
        &global_path,
        &session.target_host,
        session.target_port,
        session.confirmed_host_key_sha256.as_deref(),
        now,
    )?;
    Ok(())
}

pub fn confirm_host(session_id: &str, prompt_id: &str) -> BridgeResult<Snapshot> {
    {
        let mut sessions = lock_sessions()?;
        let session = sessions
            .get_mut(session_id)
            .ok_or("sshAuthSessionMissing")?;
        if session.auth.authenticated || session.status != SessionStatus::WaitingUser {
            return Err("sshAuthSessionClosed".into());
        }
        let prompt = matching_prompt(session.current_prompt.as_ref(), prompt_id)?;
        if prompt.prompt_type != PromptType::HostKeyConfirmation {
            return Err("sshAuthInputInvalid".into());
        }
        if session.host_key_policy != ssh::HostKeyPolicy::Ask {
            return Err("hostKeyStrict".into());
        }
        // DF-CLOSE-02 (R-04): Record user approval and the exact displayed SHA256
        // fingerprint so `finish()` cryptographically verifies and merges ONLY
        // this host's confirmed key from the isolated staged known_hosts file.
        session.host_key_confirmed = true;
        session.confirmed_host_key_sha256 = prompt.fingerprint.clone();
        write_response(session, b"yes", SshAuthMethod::Unknown, false)?;
    }
    state(session_id)
}

pub fn finish(session_id: &str) -> BridgeResult<Outcome> {
    let snapshot = state(session_id)?;
    if snapshot.status != SessionStatus::Succeeded {
        return Err(snapshot.error.unwrap_or_else(|| "sshAuthPending".into()));
    }
    // Register the finishing cancellation token BEFORE removing the session
    // from SESSIONS so cancel()/shutdown() never misses post-finish SSH work.
    let (mut session, finish_guard) = {
        let mut sessions = lock_sessions()?;
        let session = sessions.remove(session_id).ok_or("sshAuthSessionMissing")?;
        let guard = FinishingGuard::register(session_id);
        (session, guard)
    };
    let password = session
        .password_cache_eligible
        .then(|| session.password_candidate.take())
        .flatten();
    let has_password = password.is_some();
    let non_reusable = session.non_reusable_auth;
    if let Err(err) = commit_confirmed_known_hosts(&mut session) {
        if matches!(
            session.completion,
            Completion::Connect { .. } | Completion::ConnectVerifyPlatform { .. }
        ) {
            super::cancel_interactive_connect(session_id, None);
        }
        return Err(err);
    }
    match session.completion {
        #[cfg(windows)]
        Completion::ProbePlatform => {
            drop(session.process.take());
            if finish_guard.cancelled() {
                return Err("operationCancelled".into());
            }
            let platform = ssh::probe_with_login_cancellable(
                session.target_id,
                Some((&session.target_fingerprint, password.as_ref())),
                Some(Arc::clone(&finish_guard.flag)),
            )
            .map_err(|code| map_followup_auth_error(code, non_reusable, has_password))?;
            Ok(Outcome {
                operation: Operation::ProbePlatform,
                platform: Some(platform),
                ports: None,
                summary: None,
            })
        }
        Completion::CheckUnknownPlatform => {
            drop(session.process.take());
            if finish_guard.cancelled() {
                return Err("operationCancelled".into());
            }
            // Obtain fresh positive Linux evidence bound to this operation before
            // caching credentials or sending any Linux-specific shell payload,
            // preserving ProxyCommand/ProxyJump and reusing either the freshly
            // entered password or an already-cached password for this fingerprint.
            let verified = ssh::VerifiedLinuxTarget::verify_with_session_password(
                &session.target_id,
                &session.target_fingerprint,
                password.as_ref(),
                session.cached_password_attempted,
                Some(Arc::clone(&finish_guard.flag)),
            )
            .map_err(|code| {
                map_followup_auth_error(
                    code,
                    non_reusable,
                    has_password || session.cached_password_attempted,
                )
            })?;
            if finish_guard.cancelled() {
                return Err("operationCancelled".into());
            }
            if let Some(password) = password {
                credential_cache::store(session.target_fingerprint.clone(), password)?;
            }
            session.auth.password_stored = credential_cache::contains(&session.target_fingerprint);
            super::complete_interactive_check(session.auth);
            let ports = super::allocate_ports_for_verified_linux(
                &verified,
                true,
                Some(finish_guard.flag.as_ref()),
            )
            .map_err(|code| {
                map_followup_auth_error(
                    code,
                    non_reusable,
                    has_password || session.cached_password_attempted,
                )
            })?;
            Ok(Outcome {
                operation: Operation::Check,
                platform: None,
                ports: Some(ports),
                summary: None,
            })
        }
        Completion::ConnectVerifyPlatform {
            request,
            fingerprint,
            bound_proxy_client_identity,
        } => {
            drop(session.process.take());
            let authenticated_at = session.authenticated_at.unwrap_or_else(Instant::now);
            let auth_duration_ms = authenticated_at
                .duration_since(session.created_at)
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX);
            let result = (|| {
                if finish_guard.cancelled() {
                    return Err("operationCancelled".into());
                }
                super::ensure_interactive_connect(session_id)?;
                // Acquire fresh positive Linux platform evidence bound to this
                // exact operation BEFORE sending any Linux shell payload, opening
                // any reverse forward, or caching credentials.
                let verified = ssh::VerifiedLinuxTarget::verify_with_session_password(
                    &request.target_id,
                    &fingerprint,
                    password.as_ref(),
                    session.cached_password_attempted,
                    Some(Arc::clone(&finish_guard.flag)),
                )
                .map_err(|code| {
                    map_followup_auth_error(
                        code,
                        non_reusable,
                        has_password || session.cached_password_attempted,
                    )
                })?;
                if finish_guard.cancelled() {
                    return Err("operationCancelled".into());
                }
                super::establish_verified_interactive_connect(
                    session_id,
                    request,
                    fingerprint,
                    bound_proxy_client_identity,
                    verified,
                    session.auth,
                    password,
                    auth_duration_ms,
                    finish_guard.flag.as_ref(),
                )
                .map_err(|code| {
                    map_followup_auth_error(
                        code,
                        non_reusable,
                        has_password || session.cached_password_attempted,
                    )
                })
            })();
            if result.is_err() {
                super::cancel_interactive_connect(session_id, None);
            }
            let summary = result?;
            Ok(Outcome {
                operation: Operation::Connect,
                platform: None,
                ports: None,
                summary: Some(summary),
            })
        }
        Completion::Connect {
            request,
            summary,
            fingerprint,
            bound_proxy_client_identity,
            proxy_relay,
            ai_relay,
        } => {
            if finish_guard.cancelled() {
                super::cancel_interactive_connect(session_id, None);
                return Err("operationCancelled".into());
            }
            let authenticated_at = session.authenticated_at.unwrap_or_else(Instant::now);
            let auth_duration_ms = authenticated_at
                .duration_since(session.created_at)
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX);
            let core_duration_ms = authenticated_at
                .elapsed()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX);
            let result = session
                .process
                .take()
                .ok_or_else(|| String::from("processFailed"))
                .and_then(|process| {
                    super::complete_interactive_connect(
                        session_id,
                        super::InteractiveConnectCompletion {
                            request,
                            summary: *summary,
                            fingerprint,
                            bound_proxy_client_identity,
                            process: Box::new(process),
                            auth: session.auth,
                            password,
                            auth_duration_ms,
                            core_duration_ms,
                            proxy_relay: *proxy_relay,
                            ai_relay: *ai_relay,
                        },
                    )
                });
            if result.is_err() {
                super::cancel_interactive_connect(session_id, None);
            }
            let summary = result?;
            Ok(Outcome {
                operation: Operation::Connect,
                platform: None,
                ports: None,
                summary: Some(summary),
            })
        }
    }
}

pub fn cancel(session_id: &str) -> BridgeResult<()> {
    let mut cancelled_finishing = false;
    let session = {
        let mut sessions = lock_sessions()?;
        let removed = sessions.remove(session_id);
        if let Ok(map) = finishing().lock() {
            if let Some(flag) = map.get(session_id) {
                flag.store(true, Ordering::Release);
                cancelled_finishing = true;
            }
        }
        removed
    };
    match session {
        #[cfg(windows)]
        Some(session) if session.operation == Operation::ProbePlatform => {}
        Some(session) if session.operation == Operation::Check => {
            credential_cache::clear_if_matches(&session.target_fingerprint);
        }
        Some(session) => {
            super::cancel_interactive_connect(session_id, Some(&session.target_fingerprint));
        }
        None if super::cancel_interactive_connect(session_id, None) || cancelled_finishing => {}
        None => return Err("sshAuthSessionMissing".into()),
    }
    Ok(())
}

pub fn cleanup() {
    let retired: Vec<_> = {
        let Ok(mut sessions) = sessions().try_lock() else {
            return;
        };
        sessions
            .extract_if(|_, session| session.created_at.elapsed() >= SESSION_TTL)
            .collect()
    };
    for (id, session) in retired {
        let cached_target = session
            .cached_password_attempted
            .then_some(session.target_fingerprint.as_str());
        if session.operation == Operation::Connect {
            super::cancel_interactive_connect(&id, cached_target);
        } else if let Some(fingerprint) = cached_target {
            credential_cache::clear_if_matches(fingerprint);
        }
    }
}

pub fn shutdown() {
    if let Ok(map) = finishing().lock() {
        for flag in map.values() {
            flag.store(true, Ordering::Release);
        }
    }
    ssh::cancel_probes(None, None);
    ssh::clear_verified_platforms();
    let retired = {
        let mut sessions = sessions().lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *sessions)
    };
    drop(retired);
    credential_cache::clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_output() -> TerminalOutput {
        TerminalOutput {
            bytes: Vec::new(),
            authenticated: false,
            marker: b"test-marker".to_vec(),
            pending_echo: None,
            echo_match_len: 0,
            bytes_received: 0,
            printable_bytes: 0,
            cpr_requests: 0,
            remote_result_detected: false,
            closed: false,
        }
    }

    #[test]
    fn terminal_output_removes_control_sequences_and_private_marker() {
        let marker = b"__PROXYENV_SSH_AUTH_test__";
        let raw = b"\x1b]0;private title\x07\x1b[2JPassword: __PROXYENV_SSH_AUTH_test__\r\n";
        let clean = strip_terminal(raw, marker);
        assert_eq!(clean, "Password:");
        assert!(!clean.contains("PROXYENV"));
    }

    #[test]
    fn terminal_output_is_bounded() {
        let raw = vec![b'a'; MAX_TRANSCRIPT_CHARS + 100];
        assert_eq!(
            strip_terminal(&raw, b"marker").chars().count(),
            MAX_TRANSCRIPT_CHARS
        );
    }

    #[test]
    fn remote_result_detection_accepts_only_complete_json_lines() {
        assert!(contains_remote_result(
            b"noise\r\nmarker\r\n{\"verified\":true}\r\n",
            b"marker"
        ));
        assert!(!contains_remote_result(
            b"{\"verified\":true}\r\nmarker\r\n",
            b"marker"
        ));
        assert!(!contains_remote_result(
            b"marker\r\nprintf '{\"verified\":true}'\r\n",
            b"marker"
        ));
        assert!(!contains_remote_result(
            b"marker\r\n{\"verified\":true",
            b"marker"
        ));
    }

    #[test]
    fn prompt_parser_classifies_common_openssh_questions() {
        for value in ["student@host's password:", "Password:"] {
            let prompt = parse_ssh_prompt(value, 1).expect("password prompt");
            assert_eq!(prompt.prompt_type, PromptType::Password);
            assert!(prompt.secret);
        }
        let passphrase = parse_ssh_prompt(
            "Enter passphrase for key '/home/student/.ssh/id_ed25519':",
            1,
        )
        .expect("passphrase prompt");
        assert_eq!(passphrase.prompt_type, PromptType::KeyPassphrase);
        assert_eq!(passphrase.message, "Enter passphrase for key 'id_ed25519':");
        assert!(!passphrase.message.contains("/home/student"));

        for value in ["Verification code:", "OTP:", "One-time password:"] {
            let prompt = parse_ssh_prompt(value, 2).expect("verification prompt");
            assert_eq!(prompt.prompt_type, PromptType::VerificationCode);
            assert!(prompt.secret);
        }
        let challenge = parse_ssh_prompt("Duo two-factor login\nToken:", 2)
            .expect("keyboard-interactive prompt");
        assert_eq!(challenge.prompt_type, PromptType::KeyboardInteractive);
        for value in ["Password for student:", "服务器密码：", "口令："] {
            let prompt = parse_ssh_prompt(value, 1).expect("localized password prompt");
            assert_eq!(prompt.prompt_type, PromptType::KeyboardInteractive);
            assert!(prompt.secret);
        }
        assert!(PROMPT_WAIT_TIMEOUT >= Duration::from_secs(15));
    }

    #[test]
    fn prompt_parser_handles_fragmented_host_confirmation_and_unknown_prompts() {
        let fragmented = ["student@host's pass", "word:"].concat();
        assert_eq!(
            parse_ssh_prompt(&fragmented, 1)
                .expect("fragmented prompt")
                .prompt_type,
            PromptType::Password
        );

        let host = "The authenticity of host 'gpu01' can't be established.\nED25519 key fingerprint is SHA256:abc123.\nAre you sure you want to continue connecting (yes/no/[fingerprint])?";
        let prompt = parse_ssh_prompt(host, 1).expect("host confirmation");
        assert_eq!(prompt.prompt_type, PromptType::HostKeyConfirmation);
        assert_eq!(prompt.fingerprint.as_deref(), Some("SHA256:abc123"));
        assert!(!prompt.secret);

        assert_eq!(
            parse_ssh_prompt("University access policy accepted?", 1)
                .expect("unknown prompt")
                .prompt_type,
            PromptType::Unknown
        );
    }

    #[test]
    fn submitted_response_echo_is_suppressed_without_swallowing_the_next_prompt() {
        let mut output = test_output();
        output.pending_echo = Some(Zeroizing::new(b"secret-response".to_vec()));

        let first = suppress_confirmed_echo(&mut output, b"secret-");
        let second = suppress_confirmed_echo(&mut output, b"response\r\nVerification code:");

        assert!(first.is_empty());
        assert_eq!(second, b"\r\nVerification code:");
        assert!(output.pending_echo.is_none());
        assert_eq!(
            parse_ssh_prompt(&String::from_utf8_lossy(&second), 2)
                .expect("next prompt")
                .prompt_type,
            PromptType::VerificationCode
        );
    }

    #[test]
    fn terminal_control_parser_answers_complete_and_fragmented_cursor_queries() {
        let mut complete = TerminalControlParser::default();
        let parsed = complete.push(b"\x1b[6n");
        assert_eq!(parsed.cpr_requests, 1);
        assert!(parsed.printable.is_empty());

        let mut fragmented = TerminalControlParser::default();
        assert_eq!(fragmented.push(b"\x1b[").cpr_requests, 0);
        assert_eq!(fragmented.push(b"6").cpr_requests, 0);
        let parsed = fragmented.push(b"n");
        assert_eq!(parsed.cpr_requests, 1);
        assert!(parsed.printable.is_empty());
    }

    #[test]
    fn fragmented_ansi_output_still_exposes_a_password_prompt() {
        let mut parser = TerminalControlParser::default();
        let mut visible = Vec::new();
        for chunk in [
            b"\x1b[".as_slice(),
            b"31mPass".as_slice(),
            b"word:".as_slice(),
        ] {
            visible.extend(parser.push(chunk).printable);
        }
        let text = String::from_utf8(visible).expect("utf8 prompt");
        assert_eq!(
            parse_ssh_prompt(&text, 1)
                .expect("password prompt")
                .prompt_type,
            PromptType::Password
        );
    }

    #[test]
    fn response_must_match_the_session_owned_prompt_identifier() {
        let prompt = AuthPrompt {
            id: "session-a:2".into(),
            prompt_type: PromptType::VerificationCode,
            message: "Verification code:".into(),
            secret: true,
            attempt: 2,
            target: None,
            fingerprint: None,
        };
        assert!(matching_prompt(Some(&prompt), "session-a:2").is_ok());
        assert_eq!(
            matching_prompt(Some(&prompt), "session-a:1").unwrap_err(),
            "sshAuthPromptChanged"
        );
        assert_eq!(
            matching_prompt(None, "session-a:2").unwrap_err(),
            "sshAuthPromptChanged"
        );
    }

    #[test]
    fn tunnel_command_only_contains_validated_numeric_ports() {
        let command = linux::tunnel_remote_command(&[23841, 31472], "marker");
        assert!(command.contains("127\\.0\\.0\\.1:23841"));
        assert!(command.contains("127\\.0\\.0\\.1:31472"));
        assert!(command.contains("while :; do sleep 3600"));
    }

    #[test]
    fn interactive_check_is_a_bounded_fixed_command_without_stdin_payload() {
        let command = linux::interactive_check_remote_command(&[23841, 31472], "safe-marker");
        assert!(command.contains("safe-marker"));
        assert!(command.contains("for number in 23841 31472"));
        assert!(command.contains("dependencyMissing"));
        assert!(command.contains("portInUse"));
        assert!(command.contains("{\\\"verified\\\":true}"));
        assert!(!command.contains("sh -s"));
        assert!(command.len() < 2_048);
    }

    #[test]
    fn authentication_errors_keep_host_key_auth_and_forwarding_separate() {
        assert_eq!(classify_error("Host key verification failed"), "hostKey");
        assert_eq!(
            classify_error("WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!"),
            "hostKeyChanged"
        );
        assert_eq!(
            classify_error("Permission denied (publickey,password)"),
            "sshAuth"
        );
        assert_eq!(
            classify_error("remote port forwarding failed for listen port"),
            "forwardDenied"
        );
        assert_eq!(classify_error("connection reset"), "sshFailed");
    }

    #[test]
    fn authentication_response_rejects_multiline_or_unbounded_input() {
        assert!(valid_response("one-time-response"));
        assert!(!valid_response(""));
        assert!(!valid_response("first\nsecond"));
        assert!(!valid_response("first\rsecond"));
        assert!(!valid_response(&"x".repeat(4097)));
    }

    #[test]
    fn changed_or_revoked_host_key_never_parses_as_confirmable_host_prompt() {
        let changed = "WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!\nAre you sure you want to continue connecting (yes/no/[fingerprint])?";
        assert_ne!(
            parse_ssh_prompt(changed, 1).map(|prompt| prompt.prompt_type),
            Some(PromptType::HostKeyConfirmation)
        );
        let revoked = "Host key for lab has been revoked.\nAre you sure you want to continue connecting (yes/no/[fingerprint])?";
        assert_ne!(
            parse_ssh_prompt(revoked, 1).map(|prompt| prompt.prompt_type),
            Some(PromptType::HostKeyConfirmation)
        );
    }

    #[test]
    fn non_reusable_auth_maps_batch_followup_ssh_auth_without_hiding_other_errors() {
        assert_eq!(
            map_followup_auth_error("sshAuth".into(), true, false),
            "sshAuthNotReusable"
        );
        assert_eq!(
            map_followup_auth_error("sshAuth".into(), true, true),
            "sshAuth"
        );
        assert_eq!(
            map_followup_auth_error("sshAuth".into(), false, false),
            "sshAuth"
        );
        assert_eq!(
            map_followup_auth_error("windowsBridgeUnavailable".into(), true, false),
            "windowsBridgeUnavailable"
        );
    }

    #[test]
    fn finishing_guard_allows_cancellation_after_session_leaves_sessions_map() {
        let guard = FinishingGuard::register("finishing-session-test");
        assert!(!guard.cancelled());
        cancel("finishing-session-test").unwrap();
        assert!(guard.cancelled());
        drop(guard);
        assert_eq!(
            cancel("finishing-session-test").unwrap_err(),
            "sshAuthSessionMissing"
        );
    }

    #[test]
    fn frozen_tunnel_remote_command_emits_marker_without_json_and_maps_exit_codes() {
        let marker = "__PROXYENV_SSH_AUTH_test123__";
        let cmd = linux::tunnel_remote_command(&[18080], marker);
        assert!(cmd.contains(marker));
        assert!(cmd.contains("exit 74"));
        assert!(cmd.contains("exit 73"));
        // Prove frozen `tunnel_remote_command` outputs the marker without JSON,
        // so `Completion::Connect` must NOT wait for `remote_result_detected`.
        let simulated_pty = format!("\n{marker}\n");
        assert!(!contains_remote_result(
            simulated_pty.as_bytes(),
            marker.as_bytes()
        ));
        assert!(simulated_pty
            .as_bytes()
            .windows(marker.len())
            .any(|w| w == marker.as_bytes()));
    }

    #[test]
    fn c_f05_interactive_connect_stage_never_authorizes_linux_from_cache_or_fails_on_tombstone() {
        use super::super::{decide_interactive_connect_stage, InteractiveConnectStage};
        use crate::features::remote_bridge::TargetPlatform;

        // 1. Cached Linux WITHOUT cached password MUST go to VerifyPlatformFirst
        // without calling BatchMode preflight and without trusting historical cache.
        let mut probed = false;
        let stage = decide_interactive_connect_stage(Some(TargetPlatform::Linux), false, || {
            probed = true;
            Ok(())
        })
        .unwrap();
        assert_eq!(stage, InteractiveConnectStage::VerifyPlatformFirst);
        assert!(
            !probed,
            "uncached password flow must not waste a doomed BatchMode preflight"
        );

        // 2. Tombstone (None) WITHOUT cached password also proceeds cleanly to VerifyPlatformFirst.
        let stage =
            decide_interactive_connect_stage(None, false, || Err("sshAuth".into())).unwrap();
        assert_eq!(stage, InteractiveConnectStage::VerifyPlatformFirst);

        // 3. Cached Windows / Unsupported fail fast immediately.
        assert_eq!(
            decide_interactive_connect_stage(Some(TargetPlatform::Windows), false, || Ok(()))
                .unwrap_err(),
            "windowsBridgeUnavailable"
        );
        assert_eq!(
            decide_interactive_connect_stage(Some(TargetPlatform::Unsupported), true, || Ok(()))
                .unwrap_err(),
            "remoteUnsupported"
        );

        // 4. Cached password WITH fresh same-operation Linux proof uses VerifiedLinux.
        let stage = decide_interactive_connect_stage(None, true, || Ok(())).unwrap();
        assert_eq!(stage, InteractiveConnectStage::VerifiedLinux);

        // 5. Cached password that is now stale (sshAuth) or needs host confirmation (hostKey)
        // degrades cleanly into VerifyPlatformFirst rather than failing on tombstone.
        for code in ["sshAuth", "hostKey"] {
            let stage = decide_interactive_connect_stage(Some(TargetPlatform::Linux), true, || {
                Err(code.into())
            })
            .unwrap();
            assert_eq!(stage, InteractiveConnectStage::VerifyPlatformFirst);
        }

        // 6. Strict/changed host key or Windows target from fresh verify still fails closed.
        for code in [
            "hostKeyStrict",
            "hostKeyChanged",
            "windowsBridgeUnavailable",
            "remoteUnsupported",
        ] {
            assert_eq!(
                decide_interactive_connect_stage(Some(TargetPlatform::Linux), true, || Err(
                    code.into()
                ))
                .unwrap_err(),
                code
            );
        }
    }

    #[cfg(windows)]
    fn insert_test_conpty_session(
        id: &str,
        operation: Operation,
        completion: Completion,
        cmd_line: &str,
        marker: &str,
    ) {
        let mut command = std::process::Command::new("cmd.exe");
        command.args(["/C", cmd_line]);
        let spawned = spawn_raw(command, marker.to_owned()).expect("spawn ConPTY test process");
        let session = Session {
            id: id.into(),
            target_id: "conpty-test-target".into(),
            target_host: "127.0.0.1".into(),
            target_user: "testuser".into(),
            target_port: 22,
            operation,
            auth: SshAuthState {
                mode: SshAuthMode::Interactive,
                method: SshAuthMethod::Password,
                authenticated: false,
                password_stored: false,
            },
            status: SessionStatus::Starting,
            error: None,
            output: spawned.output,
            output_closed_notify: spawned.closed_notify,
            writer: spawned.writer,
            process: Some(spawned.process),
            exit_status: None,
            exited_at: None,
            completion,
            created_at: Instant::now(),
            attempt: 1,
            current_prompt: None,
            last_prompt: None,
            prompt_generation: 0,
            prompt_consumed_at: 0,
            observed_output_len: 0,
            waiting_since: Instant::now(),
            authenticated_at: None,
            target_fingerprint: "fp-conpty-test".into(),
            host_key_policy: ssh::HostKeyPolicy::Ask,
            password_candidate: None,
            password_cache_eligible: false,
            cached_password_attempted: false,
            non_reusable_auth: false,
            staged_known_hosts: None,
            global_known_hosts_path: None,
            host_key_confirmed: false,
            confirmed_host_key_sha256: None,
        };
        lock_sessions().unwrap().insert(id.into(), session);
    }

    #[cfg(windows)]
    fn poll_session_until_terminal(id: &str, timeout: Duration) -> Snapshot {
        let deadline = Instant::now() + timeout;
        loop {
            let snapshot = state(id).expect("poll test ConPTY session");
            if matches!(
                snapshot.status,
                SessionStatus::Succeeded | SessionStatus::Failed | SessionStatus::PromptUnavailable
            ) {
                return snapshot;
            }
            assert!(
                Instant::now() < deadline,
                "ConPTY session {id} stuck in {:?} (auth_marker={}, output_closed={}, bytes={})",
                snapshot.status,
                snapshot.diagnostic.auth_marker_detected,
                snapshot.diagnostic.output_closed,
                snapshot.diagnostic.bytes_received
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(windows)]
    #[test]
    fn conpty_short_lived_marker_sessions_complete_without_completion_timeout() {
        let scenarios = [
            (Operation::Check, "check", Completion::CheckUnknownPlatform),
            (Operation::ProbePlatform, "probe", Completion::ProbePlatform),
            (
                Operation::Connect,
                "connect-verify",
                Completion::ConnectVerifyPlatform {
                    request: Request {
                        target_id: "conpty-test-target".into(),
                        proxy_port: Some(17897),
                        cc_port: None,
                        cc_local_port: 0,
                        expected_revision: 0,
                    },
                    fingerprint: "fp-conpty-test".into(),
                    bound_proxy_client_identity: None,
                },
            ),
        ];
        for (operation, label, completion) in scenarios {
            let id = format!("conpty-ok-{label}-{}", session_id().unwrap());
            let marker = format!("{AUTH_MARKER_PREFIX}{id}__");
            insert_test_conpty_session(
                &id,
                operation,
                completion,
                &format!("echo {marker}"),
                &marker,
            );
            let snapshot = poll_session_until_terminal(&id, Duration::from_secs(5));
            let _ = lock_sessions().unwrap().remove(&id);
            assert_eq!(
                snapshot.status,
                SessionStatus::Succeeded,
                "{label} failed with error={:?}, diag={:?}",
                snapshot.error,
                snapshot.diagnostic
            );
            assert!(snapshot.diagnostic.auth_marker_detected);
            assert!(snapshot.diagnostic.output_closed);
            assert_eq!(snapshot.error, None);
        }

        // Rapid stress check: ensure ClosePseudoConsole after child exit never
        // drops the final marker line across repeated ConPTY runs.
        for round in 0..8 {
            let id = format!("conpty-stress-{round}-{}", session_id().unwrap());
            let marker = format!("{AUTH_MARKER_PREFIX}{id}__");
            insert_test_conpty_session(
                &id,
                Operation::Check,
                Completion::CheckUnknownPlatform,
                &format!("echo {marker}"),
                &marker,
            );
            let snapshot = poll_session_until_terminal(&id, Duration::from_secs(5));
            let _ = lock_sessions().unwrap().remove(&id);
            assert_eq!(
                snapshot.status,
                SessionStatus::Succeeded,
                "stress round {round} failed with error={:?}, diag={:?}",
                snapshot.error,
                snapshot.diagnostic
            );
            assert!(snapshot.diagnostic.auth_marker_detected);
            assert!(snapshot.diagnostic.output_closed);
        }
    }

    #[cfg(windows)]
    #[test]
    fn conpty_failed_exit_classifies_real_ssh_error_without_waiting_for_prompt_timeout() {
        let id = format!("conpty-fail-{}", session_id().unwrap());
        let marker = format!("{AUTH_MARKER_PREFIX}{id}__");
        insert_test_conpty_session(
            &id,
            Operation::Check,
            Completion::CheckUnknownPlatform,
            "echo Permission denied (publickey,password).& exit /b 255",
            &marker,
        );
        let snapshot = poll_session_until_terminal(&id, Duration::from_secs(5));
        let _ = lock_sessions().unwrap().remove(&id);
        assert_eq!(snapshot.status, SessionStatus::Failed);
        assert_eq!(snapshot.error.as_deref(), Some("sshAuth"));
        assert!(!snapshot.diagnostic.auth_marker_detected);
        assert!(snapshot.diagnostic.output_closed);

        // Connect tunnel exit codes 73 (forwardDenied) and 74 (unsafeBinding)
        // must also settle promptly on Windows ConPTY without hanging.
        for (exit_code, expected_error) in [(73, "forwardDenied"), (74, "unsafeBinding")] {
            let id = format!("conpty-connect-{exit_code}-{}", session_id().unwrap());
            let marker = format!("{AUTH_MARKER_PREFIX}{id}__");
            insert_test_conpty_session(
                &id,
                Operation::Connect,
                Completion::Connect {
                    request: Request {
                        target_id: "conpty-test-target".into(),
                        proxy_port: Some(17897),
                        cc_port: None,
                        cc_local_port: 0,
                        expected_revision: 0,
                    },
                    summary: Box::new(Summary::default()),
                    fingerprint: "fp-conpty-test".into(),
                    bound_proxy_client_identity: None,
                    proxy_relay: Box::new(None),
                    ai_relay: Box::new(None),
                },
                &format!("exit /b {exit_code}"),
                &marker,
            );
            let snapshot = poll_session_until_terminal(&id, Duration::from_secs(5));
            let _ = lock_sessions().unwrap().remove(&id);
            assert_eq!(snapshot.status, SessionStatus::Failed);
            assert_eq!(snapshot.error.as_deref(), Some(expected_error));
            assert!(snapshot.diagnostic.output_closed);
        }
    }
}
