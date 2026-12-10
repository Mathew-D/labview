use std::io::Write;
use std::process::{Command, Stdio};
use std::thread;

use crate::auth::{self, AuthMode};

const ACTION_SCRIPT: &str = r#"#!/usr/bin/env bash
exec 2>/dev/null
set -u

sud() {
  if [ -n "${LABVIEW_SUDO_PASS:-}" ]; then
    printf '%s\n' "$LABVIEW_SUDO_PASS" | sudo -S -p '' "$@"
  else
    sudo -n "$@"
  fi
}

action="$1"
if [ "$action" = "reboot" ]; then
  sud systemctl reboot
  exit $?
fi
if [ "$action" = "shutdown" ]; then
  sud systemctl poweroff
  exit $?
fi
sid=""
for s in $(loginctl list-sessions --no-legend 2>/dev/null | awk '{print $1}'); do
  type=$(loginctl show-session "$s" -p Type --value 2>/dev/null)
  seat=$(loginctl show-session "$s" -p Seat --value 2>/dev/null)
  class=$(loginctl show-session "$s" -p Class --value 2>/dev/null)
  case "$type" in wayland|x11|mir|tally) ;; *) continue ;; esac
  [ "$seat" = "seat0" ] || continue
  [ "$class" = "user" ] || continue
  sid="$s"
  break
done
if [ -n "$sid" ]; then
  sud loginctl terminate-session "$sid"
fi
"#;

/// Fire-and-forget: run an action on a lab host in a background thread.
pub fn run(host: String, action: String, mode: AuthMode) {
    thread::spawn(move || {
        let plan = match auth::plan(&mode, &host) {
            Ok(p) => p,
            Err(_) => return,
        };
        let mut cmd = Command::new("ssh");
        cmd.args(&plan.args)
            .arg(&plan.target)
            .arg(auth::remote_wrapper(Some(&action)));
        for (k, v) in &plan.env {
            cmd.env(k, v);
        }
        let mut child = match cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return,
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&auth::stdin_payload(&mode, ACTION_SCRIPT));
        }
        let _ = child.wait();
    });
}
