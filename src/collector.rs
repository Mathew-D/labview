use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::auth::{self, SharedAuth};
use crate::{MachineState, SharedState};

const HELPER_SCRIPT: &str = r#"#!/usr/bin/env bash
exec 2>/dev/null
set -u

# sudo wrapper: use the password piped via LABVIEW_SUDO_PASS when present
# (password auth mode), otherwise require passwordless sudo (key mode)
sud() {
  if [ -n "${LABVIEW_SUDO_PASS:-}" ]; then
    printf '%s\n' "$LABVIEW_SUDO_PASS" | sudo -S -p '' "$@"
  else
    sudo -n "$@"
  fi
}

user=""
uid=""
sid=""
for s in $(loginctl list-sessions --no-legend 2>/dev/null | awk '{print $1}'); do
  type=$(loginctl show-session "$s" -p Type --value 2>/dev/null)
  seat=$(loginctl show-session "$s" -p Seat --value 2>/dev/null)
  class=$(loginctl show-session "$s" -p Class --value 2>/dev/null)
  remote=$(loginctl show-session "$s" -p Remote --value 2>/dev/null)
  case "$type" in wayland|x11|mir|tally) ;; *) continue ;; esac
  [ "$seat" = "seat0" ] || continue
  [ "$class" = "user" ] || continue
  [ "$remote" = "no" ] || continue
  user=$(loginctl show-session "$s" -p Name --value 2>/dev/null)
  uid=$(id -u "$user" 2>/dev/null)
  sid="$s"
  break
done

if [ -z "$user" ]; then
  printf 'LABVIEW_STATUS user= idle=no excl=0\n'
  exit 0
fi

idle_hint=$(loginctl show-session "$sid" -p IdleHint --value 2>/dev/null)
[ "$idle_hint" = "yes" ] || idle_hint=no

mapfile -t socks < <(sud ls "/run/user/$uid/" 2>/dev/null | grep -E '^wayland-[0-9]+$' | sort -V)

ok=0
shot=""
for format in png jpg; do
  shot="/tmp/labview-shot-$sid.$format"
  sud rm -f "$shot" 2>/dev/null
  for sock in "${socks[@]}"; do
    sud -u "$user" env DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$uid/bus" \
      XDG_RUNTIME_DIR="/run/user/$uid" WAYLAND_DISPLAY="$sock" \
      timeout 5s spectacle -b -n -i -o "$shot" >/dev/null 2>&1
    if [ -s "$shot" ]; then ok=1; break; fi
  done
  if [ "$ok" = "1" ]; then break; fi
done

# count windows the user excluded from screen capture
# (KDE "Hide from Screencast" -> KWin excludeFromCapture property)
excl=0
if command -v qdbus >/dev/null 2>&1; then
  probe="/tmp/labview-kwinprobe.js"
  cat > "$probe" <<'JSEOF'
var n = 0, first = "";
var ws = workspace.stackingOrder;
for (var i = 0; i < ws.length; i++) {
  var c = ws[i];
  if (c.excludeFromCapture === true) {
    n++;
    if (!first) first = c.caption || c.resourceClass || "?";
  }
}
print("LABVIEW_EXCL n=" + n + " first=" + first);
JSEOF
  chmod 644 "$probe" 2>/dev/null
  bus="unix:path=/run/user/$uid/bus"
  sud -u "$user" env DBUS_SESSION_BUS_ADDRESS="$bus" \
    qdbus org.kde.KWin /Scripting org.kde.kwin.Scripting.unloadScript labviewprobe >/dev/null 2>&1
  sud -u "$user" env DBUS_SESSION_BUS_ADDRESS="$bus" \
    qdbus org.kde.KWin /Scripting org.kde.kwin.Scripting.loadScript "$probe" labviewprobe >/dev/null 2>&1
  sud -u "$user" env DBUS_SESSION_BUS_ADDRESS="$bus" \
    qdbus org.kde.KWin /Scripting org.kde.kwin.Scripting.start >/dev/null 2>&1
  sleep 1
  exclline=$(sud journalctl "_UID=$uid" --since "-4 sec" -o cat --no-pager 2>/dev/null | grep 'LABVIEW_EXCL' | tail -1)
  excl=$(printf '%s' "$exclline" | sed -n 's/.*n=\([0-9][0-9]*\).*/\1/p')
  excl=${excl:-0}
  sud -u "$user" env DBUS_SESSION_BUS_ADDRESS="$bus" \
    qdbus org.kde.KWin /Scripting org.kde.kwin.Scripting.unloadScript labviewprobe >/dev/null 2>&1
fi
rm -f "$probe" 2>/dev/null

printf 'LABVIEW_STATUS user=%s idle=%s excl=%s\n' "$user" "$idle_hint" "$excl"
if [ "$ok" = "1" ]; then
  small="/tmp/labview-small-$sid.jpg"
  rm -f "$small" 2>/dev/null
  if ffmpeg -y -loglevel error -i "$shot" -vf scale=640:-2 -q:v 4 "$small" >/dev/null 2>&1 && [ -s "$small" ]; then
    printf 'LABVIEW_IMG\n'
    cat "$small" 2>/dev/null
  else
    printf 'LABVIEW_PNG\n'
    cat "$shot" 2>/dev/null
  fi
  rm -f "$small" 2>/dev/null
fi
sud rm -f "$shot" 2>/dev/null
"#;

const SSH_TIMEOUT: Duration = Duration::from_secs(20);

pub async fn run_loop(
    hosts: Vec<String>,
    state: SharedState,
    sweep_secs: Arc<AtomicU64>,
    auth: SharedAuth,
) {
    loop {
        // interval = full cycle period: sweep time counts against it,
        // so "15s" really means a refresh every ~15s
        let start = std::time::Instant::now();
        let gen_before = auth::generation(&auth);
        sweep(&hosts, &state, &auth).await;
        let gen_now = auth::generation(&auth);
        // sleep in 1s ticks so UI changes to the interval take effect promptly
        // and an auth-mode change triggers an immediate re-sweep — including
        // one that landed mid-sweep (gen_now != gen_before skips the sleep)
        while gen_now == gen_before {
            let target = sweep_secs.load(Ordering::Relaxed).max(5);
            if start.elapsed().as_secs() >= target || auth::generation(&auth) != gen_now {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

async fn sweep(hosts: &[String], state: &SharedState, auth: &SharedAuth) {
    // all hosts polled concurrently — each is a different machine, so
    // sweep time is just the slowest single poll (~20s worst case)
    let mut set = tokio::task::JoinSet::new();
    for host in hosts {
        let host = host.clone();
        let state = state.clone();
        let auth = auth.clone();
        set.spawn(async move {
            if let Err((e, unreachable)) = poll_host(&host, &state, &auth).await {
                let mut guard = state.write().await;
                let entry = guard.entry(host).or_default();
                entry.last_error = Some(e);
                entry.unreachable = unreachable;
                entry.hidden_windows = 0;
            }
        });
    }
    while set.join_next().await.is_some() {}
}

async fn poll_host(
    host: &str,
    state: &SharedState,
    auth_shared: &SharedAuth,
) -> Result<(), (String, bool)> {
    let mode = auth::mode(auth_shared);
    let plan = auth::plan(&mode, host).map_err(|e| (e, false))?;

    let mut cmd = tokio::process::Command::new("ssh");
    cmd.args(&plan.args)
        .arg(&plan.target)
        .arg(auth::remote_wrapper(None));
    for (k, v) in &plan.env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| (e.to_string(), false))?;

    use tokio::io::AsyncWriteExt;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin
            .write_all(&auth::stdin_payload(&mode, HELPER_SCRIPT))
            .await;
    }

    let out = tokio::time::timeout(SSH_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| ("machine off or unreachable".to_string(), true))?
        .map_err(|e| (e.to_string(), false))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let raw = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("ssh failed")
            .trim()
            .to_string();
        let lower = raw.to_lowercase();
        if lower.contains("permission denied")
            || lower.contains("authentication failed")
            || lower.contains("too many authentication")
        {
            auth::fail(auth_shared);
        }
        // friendly message for the common "machine is off/asleep" cases
        let unreachable = [
            "No route to host",
            "Connection refused",
            "Connection timed out",
            "Operation timed out",
            "Host is down",
            "Network is unreachable",
        ]
        .iter()
        .any(|p| raw.contains(p));
        let msg = if unreachable {
            "machine off or unreachable".to_string()
        } else {
            format!("ssh exit {}: {}", out.status, raw)
        };
        return Err((msg, unreachable));
    }

    let stdout = out.stdout;
    // LABVIEW_IMG = remote already sent a small JPEG (common case) — store as-is.
    // LABVIEW_PNG = full PNG fallback — decode + downscale locally.
    let img_marker = find_subslice(&stdout, b"LABVIEW_IMG\n");
    let png_marker = find_subslice(&stdout, b"LABVIEW_PNG\n");
    let image_start = img_marker
        .map(|i| (i + b"LABVIEW_IMG\n".len(), true))
        .or_else(|| png_marker.map(|i| (i + b"LABVIEW_PNG\n".len(), false)));

    let header_end = stdout
        .iter()
        .position(|&b| b == b'\n')
        .ok_or_else(|| ("no status line".to_string(), false))?;
    let header = String::from_utf8_lossy(&stdout[..header_end]).to_string();

    let (user, idle_hint, hidden_windows) = parse_status(&header);

    let mut entry = MachineState {
        user,
        idle_hint,
        hidden_windows,
        updated: Some(std::time::SystemTime::now()),
        last_error: None,
        ..Default::default()
    };

    if let Some((start, is_jpeg)) = image_start {
        let bytes = &stdout[start..];
        let jpeg = if is_jpeg {
            Some(bytes.to_vec())
        } else {
            png_to_jpeg(bytes)
        };
        if let Some(jpeg) = jpeg {
            entry.jpeg = Some(Arc::new(jpeg));
        }
    }

    if entry.user.is_some() && entry.jpeg.is_none() {
        entry.last_error = Some("screen capture failed".to_string());
    }

    state.write().await.insert(host.to_string(), entry);
    Ok(())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_status(header: &str) -> (Option<String>, Option<bool>, u32) {
    let mut user = None;
    let mut idle = None;
    let mut excl = 0u32;
    for kv in header.split_whitespace().skip(1) {
        if let Some((k, v)) = kv.split_once('=') {
            match k {
                "user" if !v.is_empty() => user = Some(v.to_string()),
                "idle" => idle = Some(v == "yes"),
                "excl" => excl = v.parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    (user, idle, excl)
}

fn png_to_jpeg(png: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory(png).ok()?;
    let thumb = img.thumbnail(640, 400);
    let mut buf = Cursor::new(Vec::new());
    thumb.write_to(&mut buf, image::ImageFormat::Jpeg).ok()?;
    Some(buf.into_inner())
}
