//! Deployable single-device Windows owner authority candidate (Option B).
//!
//! Runs strictly under the device owner's independent administrative context —
//! never inside ordinary RouteSpan UI or under the unprivileged SSH bridge user.
//! Supports:
//! - `init-key --state-dir <dir>`
//! - `inspect-sshd --account <user> --source-addr <client_ip> --target-addr <listen_ip>`
//! - `enroll --state-dir <dir> --input <enrollment-payload.json> --output <bundle.json>`
//! - `revoke --state-dir <dir> --review-id <id>`
//! - `serve --state-dir <dir> --bind <ip:port>`

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(code) = proxyenv_lib::run_windows_authority_cli(&args) {
        eprintln!("routespan-win-authority error: {code}");
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("routespan-win-authority is supported on Windows only");
    std::process::exit(1);
}
