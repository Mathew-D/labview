use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::OnceLock;

/// How the collector authenticates to lab machines over SSH.
#[derive(Clone)]
pub enum AuthMode {
    /// ssh config / keys, BatchMode (no prompts)
    Key,
    /// username + password via SSH_ASKPASS (no sshpass needed)
    Password { user: String, pass: String },
}

impl Default for AuthMode {
    fn default() -> Self {
        Self::Key
    }
}

#[derive(Default)]
pub struct AuthShared {
    pub mode: AuthMode,
    /// collector sets this when ssh reports an auth failure
    pub failed: bool,
    /// incremented on every mode change so the collector can
    /// re-sweep immediately instead of waiting out the interval
    pub generation: u64,
}

pub type SharedAuth = Arc<Mutex<AuthShared>>;

pub fn mode(auth: &SharedAuth) -> AuthMode {
    auth.lock().map(|g| g.mode.clone()).unwrap_or_default()
}

pub fn set_mode(auth: &SharedAuth, m: AuthMode) {
    if let Ok(mut g) = auth.lock() {
        g.mode = m;
        g.generation += 1;
    }
}

pub fn generation(auth: &SharedAuth) -> u64 {
    auth.lock().map(|g| g.generation).unwrap_or(0)
}

pub fn fail(auth: &SharedAuth) {
    if let Ok(mut g) = auth.lock() {
        g.failed = true;
    }
}

/// Read and clear the auth-failed flag (UI polls once per frame).
pub fn take_failed(auth: &SharedAuth) -> bool {
    auth.lock()
        .map(|mut g| std::mem::replace(&mut g.failed, false))
        .unwrap_or(false)
}

/// ssh args + login target + extra env for a given mode.
pub struct SshPlan {
    pub args: Vec<String>,
    pub target: String,
    pub env: Vec<(String, String)>,
}

pub fn plan(mode: &AuthMode, host: &str) -> Result<SshPlan, String> {
    let mut args = vec![
        "-o".into(),
        "ConnectTimeout=8".into(),
        "-o".into(),
        "StrictHostKeyChecking=no".into(),
        "-o".into(),
        "UserKnownHostsFile=/dev/null".into(),
    ];
    let mut env = Vec::new();
    let target = match mode {
        AuthMode::Key => {
            args.extend(["-o".into(), "BatchMode=yes".into()]);
            host.to_string()
        }
        AuthMode::Password { user, pass } => {
            args.extend([
                "-o".into(),
                "BatchMode=no".into(),
                "-o".into(),
                "PubkeyAuthentication=no".into(),
                "-o".into(),
                "PreferredAuthentications=password,keyboard-interactive".into(),
                "-o".into(),
                "NumberOfPasswordPrompts=1".into(),
            ]);
            let askpass = askpass_path().ok_or("cannot create ssh askpass helper")?;
            env.push((
                "SSH_ASKPASS".into(),
                askpass.to_string_lossy().into_owned(),
            ));
            env.push(("SSH_ASKPASS_REQUIRE".into(), "force".into()));
            env.push(("LABVIEW_SSH_PASS".into(), pass.clone()));
            env.push(("DISPLAY".into(), ":0".into()));
            format!("{user}@{host}")
        }
    };
    Ok(SshPlan { args, target, env })
}

/// Remote command prefix: reads the sudo password from the first stdin
/// line, exports it, then execs `bash -s` on the remaining stdin.
/// Optionally appends a positional arg for the action script.
pub fn remote_wrapper(action: Option<&str>) -> String {
    match action {
        Some(a) => format!(
            "bash -c 'IFS= read -r P || true; export LABVIEW_SUDO_PASS=\"$P\"; exec bash -s -- {a}'"
        ),
        None => "bash -c 'IFS= read -r P || true; export LABVIEW_SUDO_PASS=\"$P\"; exec bash -s'"
            .to_string(),
    }
}

/// stdin payload: first line is the sudo password (empty in key mode),
/// rest is the remote script.
pub fn stdin_payload(mode: &AuthMode, script: &str) -> Vec<u8> {
    let pass = match mode {
        AuthMode::Password { pass, .. } => pass.as_str(),
        AuthMode::Key => "",
    };
    let mut v = format!("{pass}\n").into_bytes();
    v.extend_from_slice(script.as_bytes());
    v
}

/// Path to a tiny askpass helper that echoes $LABVIEW_SSH_PASS.
/// The password itself is never written to disk — it only travels in
/// the ssh process environment.
fn askpass_path() -> Option<&'static PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        let home = std::env::var_os("HOME")?;
        let dir = PathBuf::from(home).join(".config/labview");
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join("askpass.sh");
        std::fs::write(&path, "#!/bin/sh\nprintf '%s\\n' \"$LABVIEW_SSH_PASS\"\n").ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
        }
        Some(path)
    })
    .as_ref()
}
