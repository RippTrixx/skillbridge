//! PSEUDO-TERMINAL for proof runs (generic: no cartridge is named here).
//!
//! Some programs only work on a terminal: a menu (questionary,
//! prompt_toolkit, whiptail), a "press a key" prompt, a REPL. Run with stdin
//! from /dev/null they stop with "not a tty" / "Input is not a terminal"
//! errors, so a skill that drives one could never be proved.
//!
//! A verify (and its discrimination runs) goes under a pseudo-terminal when
//! - the skill asks for it: `skillbridge-tty` in its metadata (any value but
//!   no/false/off), or a keystroke file `assets/tty-keys.txt`, or
//! - its plain run failed with a no-terminal error: it is retried ONCE under
//!   a pseudo-terminal, and that run decides.
//!
//! The P2 box exec does the same retry for one command.
//!
//! How: in the box, `script` (util-linux; Debian/Ubuntu images carry it as
//! an essential package) runs the command on a pty; a box without `script`
//! but with python3 uses Python's stdlib `pty` module. A box with neither
//! gets a host-side pty (`SandboxManager::exec_tty`): the host opens a pty
//! and runs `podman exec -i -t` on it (needs a podman whose `exec -t` works;
//! rootless podman 4.9.3 refuses it with a conmon error, so there
//! the two in-box ways are the ones that count). No image change.
//!
//! Keystrokes: `assets/tty-keys.txt` (or the file `skillbridge-tty` names,
//! relative to the skill) holds one chunk per line in printf escape syntax
//! (`\e[B` Down, `\r` Enter, `\t`, `\x1b`, `\033`, `\\`). They are typed into
//! the terminal after a short pause, one chunk at a time.

use std::path::Path;

/// Metadata key a skill uses to ask for a terminal.
pub const TTY_KEY: &str = "skillbridge-tty";
/// Default keystroke file under the skill's assets/.
pub const KEYS_FILE: &str = "tty-keys.txt";
/// What the in-box wrapper prints (with exit 211) when the box has neither `script` nor python3.
pub const NO_SCRIPT_MARK: &str = "@@DOS_NO_SCRIPT@@";
pub const NO_SCRIPT_EXIT: i32 = 211;
/// Pause before the first chunk, and between chunks (ms).
pub const FIRST_KEY_MS: u64 = 2000;
pub const KEY_GAP_MS: u64 = 700;
/// Most chunks taken from a keystroke file.
const MAX_CHUNKS: usize = 200;

/// A run under a pseudo-terminal, and the keys to type into it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TtyRun {
    pub keys: Vec<Vec<u8>>,
    /// Why it runs on a pty (for the logs).
    pub why: String,
}

/// The skill's own terminal request (metadata value, skill folder).
pub fn skill_tty(meta_val: Option<&str>, dir: &Path) -> Option<TtyRun> {
    let v = meta_val.map(str::trim).unwrap_or("");
    let off = matches!(v.to_lowercase().as_str(), "no" | "false" | "off" | "0");
    // A value that names a file in the skill is the keystroke file.
    let named = (!v.is_empty() && !off && v.contains('/') && !v.contains("..")).then(|| dir.join(v)).filter(|p| p.is_file());
    let keys_file = named.unwrap_or_else(|| dir.join("assets").join(KEYS_FILE));
    let has_file = keys_file.is_file();
    if off || (v.is_empty() && !has_file) {
        return None;
    }
    let keys = if has_file { parse_keys(&std::fs::read_to_string(&keys_file).unwrap_or_default()) } else { vec![] };
    let why = if v.is_empty() { format!("it ships {}", keys_file.strip_prefix(dir).unwrap_or(&keys_file).display()) } else { format!("{TTY_KEY}: {v}") };
    Some(TtyRun { keys, why })
}

/// Keystroke file -> chunks. Blank lines and `#` comment lines are skipped.
pub fn parse_keys(text: &str) -> Vec<Vec<u8>> {
    text.lines().filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#')).take(MAX_CHUNKS).map(unescape).filter(|c| !c.is_empty()).collect()
}

/// printf-style escapes -> bytes.
pub fn unescape(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' || i + 1 >= b.len() {
            out.push(b[i]);
            i += 1;
            continue;
        }
        let c = b[i + 1];
        i += 2;
        match c {
            b'e' | b'E' => out.push(0x1b),
            b'r' => out.push(b'\r'),
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'a' => out.push(0x07),
            b'b' => out.push(0x08),
            b'\\' => out.push(b'\\'),
            b'x' => {
                let h: String = b[i..].iter().take(2).take_while(|x| x.is_ascii_hexdigit()).map(|&x| x as char).collect();
                if h.is_empty() {
                    out.extend_from_slice(b"\\x");
                } else {
                    out.push(u8::from_str_radix(&h, 16).unwrap_or(0));
                    i += h.len();
                }
            }
            b'0'..=b'7' => {
                let mut o = String::from(c as char);
                o.extend(b[i..].iter().take(2).take_while(|x| (b'0'..=b'7').contains(x)).map(|&x| x as char));
                i += o.len() - 1;
                out.push((u32::from_str_radix(&o, 8).unwrap_or(0) & 0xff) as u8);
            }
            other => {
                out.push(b'\\');
                out.push(other);
            }
        }
    }
    out
}

fn b64(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// The shell that types `keys` (octal escapes only: safe in single quotes).
fn feeder(keys: &[Vec<u8>]) -> String {
    if keys.is_empty() {
        return "true".into();
    }
    let mut s = format!("( sleep {}", secs(FIRST_KEY_MS));
    for (i, k) in keys.iter().enumerate() {
        if i > 0 {
            s.push_str(&format!("; sleep {}", secs(KEY_GAP_MS)));
        }
        let esc: String = k.iter().map(|c| format!("\\{c:03o}")).collect();
        s.push_str(&format!("; printf '{esc}'"));
    }
    s.push_str(" )");
    s
}

fn secs(ms: u64) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

/// `command` run on a pseudo-terminal inside the box with `script`, the
/// keys typed into it. Its `timeout N` runs become `timeout --foreground N`
/// (where timeout knows the flag): a plain `timeout` puts the program in a
/// background process group, which stops it the moment it reads the terminal. Exit code: the command's. A box without `script`
/// prints `NO_SCRIPT_MARK` and exits `NO_SCRIPT_EXIT` (the caller then uses a
/// host-side pty).
pub fn wrap(command: &str, keys: &[Vec<u8>]) -> String {
    let (b, f) = (b64(command.as_bytes()), feeder(keys));
    format!(
        "if command -v base64 >/dev/null 2>&1 && {{ command -v script >/dev/null 2>&1 || command -v python3 >/dev/null 2>&1; }}; then \
T=$(mktemp /tmp/.dos-tty.XXXXXX) || exit 1; printf %s '{b}' | base64 -d > \"$T\"; \
if timeout --foreground 1 true 2>/dev/null; then sed -i 's/\\btimeout \\([0-9]\\)/timeout --foreground \\1/g' \"$T\"; fi; \
if command -v script >/dev/null 2>&1; then {f} | script -q -e -c \"sh $T\" /dev/null; rc=$?; \
else {f} | python3 -c '{PY_PTY}' \"$T\"; rc=$?; fi; rm -f \"$T\"; exit $rc; \
else echo '{NO_SCRIPT_MARK}'; exit {NO_SCRIPT_EXIT}; fi"
    )
}

/// The second in-box way to a pty: Python's own `pty` module (stdlib), for a
/// box with python3 but no `script`. Exit code: the command's.
const PY_PTY: &str = "import os,pty,sys; st=pty.spawn([\"sh\", sys.argv[1]]); sys.exit(os.waitstatus_to_exitcode(st) & 255 if os.WIFEXITED(st) else 128 + (os.WTERMSIG(st) if os.WIFSIGNALED(st) else 0))";

/// `timeout N cmd` -> `timeout --foreground N cmd` (GNU coreutils), for the
/// host-side pty path: see `wrap`.
pub fn foreground_timeouts(command: &str) -> String {
    let mut out = String::with_capacity(command.len() + 32);
    let mut rest = command;
    while let Some(i) = rest.find("timeout ") {
        let boundary = i == 0 || !rest[..i].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        let after = &rest[i + 8..];
        out.push_str(&rest[..i + 8]);
        if boundary && after.starts_with(|c: char| c.is_ascii_digit()) {
            out.push_str("--foreground ");
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The wrapper found no `script` in the box.
pub fn no_script(code: Option<i32>, output: &str) -> bool {
    code == Some(NO_SCRIPT_EXIT) && output.contains(NO_SCRIPT_MARK)
}

/// Terminal output -> log text: CRLF and lone CRs become newlines, the
/// terminal's echo of the keystroke bytes is left as is.
pub fn clean_output(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

/// The output shows a program that stopped because it had no terminal.
pub fn no_tty_error(output: &str) -> bool {
    let o = output.to_lowercase();
    const SIGNS: &[&str] = &[
        "not a tty",
        "not a terminal",
        "input is not a terminal",
        "output is not a terminal",
        "stdin is not a terminal",
        "the input device is not a tty",
        "inappropriate ioctl for device",
        "noconsolescreenbuffererror",
        "termios.error",
        "no console screen buffer",
        "requires a tty",
        "requires an interactive terminal",
        "must be run in a terminal",
        "must be run interactively",
    ];
    SIGNS.iter().any(|s| o.contains(s)) || (o.contains("prompt_toolkit") && o.contains("eoferror"))
}

/// Run `cmd` (stdin, stdout and stderr on the slave side of a fresh host
/// pty, in its own session with the pty as controlling terminal), type
/// `keys`, and collect everything it writes. Blocking: call it from
/// `spawn_blocking`. Returns (exit code, output, timed out).
#[cfg(unix)]
pub fn run_on_host_pty(mut cmd: std::process::Command, keys: Vec<Vec<u8>>, secs: u64, max_out: usize) -> std::io::Result<(Option<i32>, String, bool)> {
    use std::io::{Read, Write};
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    let (mut master, mut slave): (libc::c_int, libc::c_int) = (-1, -1);
    // SAFETY: openpty writes two fresh descriptors; the null name/termios/
    // winsize pointers are allowed.
    let rc = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), std::ptr::null()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both descriptors were just returned by openpty and are owned here only.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    cmd.stdin(slave.try_clone()?).stdout(slave.try_clone()?).stderr(slave.try_clone()?);
    // SAFETY: only async-signal-safe calls (setsid, ioctl) between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            libc::ioctl(0, libc::TIOCSCTTY as _, 0);
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    // The Command holds copies of the slave side: drop them with ours, or
    // the master never sees the end of the output.
    drop(cmd);
    drop(slave);
    let mut reader = std::fs::File::from(master.try_clone()?);
    let mut writer = std::fs::File::from(master);
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = vec![];
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                // EIO: every slave side is closed (the child is gone).
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if buf.len() < max_out {
                        buf.extend_from_slice(&chunk[..n]);
                    }
                }
            }
        }
        let _ = tx.send(buf);
    });
    let _typist = std::thread::spawn(move || {
        if keys.is_empty() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(FIRST_KEY_MS));
        for (i, k) in keys.iter().enumerate() {
            if i > 0 {
                std::thread::sleep(std::time::Duration::from_millis(KEY_GAP_MS));
            }
            if writer.write_all(k).is_err() {
                return;
            }
        }
    });
    let t0 = std::time::Instant::now();
    let (code, timed_out) = loop {
        if let Some(st) = child.try_wait()? {
            break (st.code(), false);
        }
        if t0.elapsed().as_secs() >= secs {
            let _ = child.kill();
            let _ = child.wait();
            break (None, true);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    // A process the command left behind may still hold the terminal: the
    // output is what arrived within a few seconds of the end.
    let raw = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap_or_default();
    let mut text = clean_output(&String::from_utf8_lossy(&raw));
    if text.len() > max_out {
        let mut cut = max_out;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
    }
    Ok((code, text, timed_out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_unescape_printf_style() {
        assert_eq!(unescape(r"\e[B\r"), vec![0x1b, b'[', b'B', b'\r']);
        assert_eq!(unescape(r"\x1b[A\t\\n"), vec![0x1b, b'[', b'A', b'\t', b'\\', b'n']);
        assert_eq!(unescape(r"\033y"), vec![0o33, b'y']);
        assert_eq!(unescape("plain"), b"plain".to_vec());
        assert_eq!(parse_keys("# down twice then enter\n\\e[B\n\n\\e[B\n\\r\n"), vec![b"\x1b[B".to_vec(), b"\x1b[B".to_vec(), b"\r".to_vec()]);
    }

    #[test]
    fn skill_tty_reads_meta_and_keys_file() {
        let d = std::env::temp_dir().join(format!("pty-skill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("assets")).unwrap();
        assert_eq!(skill_tty(None, &d), None);
        assert_eq!(skill_tty(Some("no"), &d), None);
        let t = skill_tty(Some("yes"), &d).unwrap();
        assert!(t.keys.is_empty());
        std::fs::write(d.join("assets").join(KEYS_FILE), "\\e[B\n\\r\n").unwrap();
        let t = skill_tty(None, &d).unwrap();
        assert_eq!(t.keys.len(), 2);
        assert_eq!(skill_tty(Some("off"), &d), None);
        std::fs::write(d.join("assets").join("menu.keys"), "q\n").unwrap();
        assert_eq!(skill_tty(Some("assets/menu.keys"), &d).unwrap().keys, vec![b"q".to_vec()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn timeouts_become_foreground() {
        assert_eq!(foreground_timeouts("cd /c; timeout 100 bash \"x\" 2>&1"), "cd /c; timeout --foreground 100 bash \"x\" 2>&1");
        assert_eq!(foreground_timeouts("my-timeout 5; timeout x"), "my-timeout 5; timeout x");
    }

    #[test]
    fn no_tty_signs() {
        assert!(no_tty_error("Warning: Input is not a terminal (fd=0)."));
        assert!(no_tty_error("prompt_toolkit.output.win32.NoConsoleScreenBufferError: Found xterm"));
        assert!(no_tty_error("termios.error: (25, 'Inappropriate ioctl for device')"));
        assert!(no_tty_error("  File \"/venv/lib/python3.12/site-packages/prompt_toolkit/input/vt100.py\", line 180\n    raise EOFError\nEOFError"));
        assert!(!no_tty_error("Error: no such file: model.safetensors"));
        assert!(!no_tty_error("ok 3 passed"));
    }

    /// The in-box wrapper really runs the command on a terminal and types the
    /// keys (needs `script`, `base64` and python3 on this host; skipped when absent).
    #[test]
    fn wrap_runs_on_a_real_pty_with_keys() {
        let have = |b: &str| std::process::Command::new("sh").arg("-c").arg(format!("command -v {b}")).output().is_ok_and(|o| o.status.success());
        if !have("script") || !have("base64") || !have("python3") {
            eprintln!("SKIP: no script/base64/python3 on this host");
            return;
        }
        let inner = "python3 -c 'import sys; print(\"TTY\", sys.stdin.isatty(), sys.stdout.isatty()); print(\"GOT\", repr(input()))'; exit 7";
        let o = std::process::Command::new("sh").arg("-c").arg(wrap(inner, &[b"abc\r".to_vec()])).output().unwrap();
        let text = clean_output(&String::from_utf8_lossy(&o.stdout));
        assert_eq!(o.status.code(), Some(7), "{text}");
        assert!(text.contains("TTY True True"), "{text}");
        assert!(text.contains("GOT 'abc'"), "{text}");
        // Without the wrapper the same program sees no terminal.
        let o = std::process::Command::new("sh").arg("-c").arg("python3 -c 'import sys; print(\"TTY\", sys.stdin.isatty())' </dev/null").output().unwrap();
        assert!(String::from_utf8_lossy(&o.stdout).contains("TTY False"));
    }

    /// The host-side pty (the fallback for a box without `script`).
    #[cfg(unix)]
    #[test]
    fn host_pty_runs_and_types() {
        if std::process::Command::new("python3").arg("-V").output().is_err() {
            eprintln!("SKIP: no python3");
            return;
        }
        let mut c = std::process::Command::new("python3");
        c.args(["-c", "import sys; print('TTY', sys.stdin.isatty(), sys.stdout.isatty()); print('GOT', repr(input())); sys.exit(5)"]);
        let (code, out, to) = run_on_host_pty(c, vec![b"xy\r".to_vec()], 30, 64 * 1024).unwrap();
        assert!(!to, "{out}");
        assert_eq!(code, Some(5), "{out}");
        assert!(out.contains("TTY True True"), "{out}");
        assert!(out.contains("GOT 'xy'"), "{out}");
        // Time limit.
        let mut c = std::process::Command::new("sh");
        c.args(["-c", "sleep 30"]);
        let (code, _, to) = run_on_host_pty(c, vec![], 1, 1024).unwrap();
        assert!(to && code.is_none());
    }

    /// GENUINE box check (ignored; needs podman): in a real
    /// python:3.12-slim container, a real questionary menu (from a venv
    /// mounted read-only: SB_PTY_VENV, e.g. a Quick Load cache's .dos/venv)
    /// is driven by keystrokes (Down, Enter) through (1) the in-box `script`
    /// wrapper and (2) the host-side pty (`podman exec -i -t`) after
    /// `script` is removed from the box. Without a pty the menu fails.
    #[test]
    #[ignore]
    fn podman_box_drives_a_real_menu_on_a_pty() {
        let podman = std::env::var("SKILLBRIDGE_PODMAN").unwrap_or_else(|_| "podman".into());
        let venv = std::env::var("SB_PTY_VENV").expect("SB_PTY_VENV");
        let name = format!("dos-ptytest-{}", std::process::id());
        let run = |args: &[&str]| std::process::Command::new(&podman).args(args).output().unwrap();
        let o = run(&["run", "-d", "--rm", "--name", &name, "--network", "none", "--cap-drop", "ALL", "-v", &format!("{venv}:/venv:ro"), "docker.io/library/python:3.12-slim", "sleep", "300"]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let menu = "/venv/bin/python -c \"import questionary,sys; a=questionary.select('Pick one', choices=['alpha','beta','gamma']).ask(); print('PICKED', a); sys.exit(0 if a else 4)\"";
        let keys = vec![b"\x1b[B".to_vec(), b"\r".to_vec()];
        // Without a terminal: the menu cannot run.
        let o = run(&["exec", &name, "sh", "-c", &format!("{menu} </dev/null")]);
        let plain = String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr);
        eprintln!("PLAIN exit {:?}: {}", o.status.code(), plain.lines().rev().take(3).collect::<Vec<_>>().join(" | "));
        assert!(!plain.contains("PICKED beta"));
        // 1. In-box `script`.
        let o = run(&["exec", &name, "sh", "-c", &wrap(menu, &keys)]);
        let out = clean_output(&String::from_utf8_lossy(&o.stdout));
        eprintln!("SCRIPT exit {:?}: {}", o.status.code(), out.lines().rev().take(3).collect::<Vec<_>>().join(" | "));
        assert_eq!(o.status.code(), Some(0), "{out}");
        assert!(out.contains("PICKED beta"), "{out}");
        // 2. No `script` in the box: Python's stdlib pty drives it.
        let _ = run(&["exec", &name, "rm", "-f", "/usr/bin/script"]);
        let o = run(&["exec", &name, "sh", "-c", &wrap(menu, &keys)]);
        let out = clean_output(&String::from_utf8_lossy(&o.stdout));
        eprintln!("PYPTY exit {:?}: {}", o.status.code(), out.lines().rev().take(3).collect::<Vec<_>>().join(" | "));
        assert_eq!(o.status.code(), Some(0), "{out}");
        assert!(out.contains("PICKED beta"), "{out}");
        // The exit code is the command's.
        let o = run(&["exec", &name, "sh", "-c", &wrap("exit 9", &[])]);
        assert_eq!(o.status.code(), Some(9));
        // 3. Neither: the wrapper says so; the host pty (`podman exec -i -t`) is tried.
        let _ = run(&["exec", &name, "sh", "-c", "rm -f /usr/local/bin/python3* /usr/bin/python3*"]);
        let o = run(&["exec", &name, "sh", "-c", &wrap(menu, &keys)]);
        assert!(no_script(o.status.code(), &String::from_utf8_lossy(&o.stdout)));
        let mut c = std::process::Command::new(&podman);
        c.args(["exec", "-i", "-t", &name, "sh", "-c", "tty; echo TTY_OK"]);
        let (code, out, to) = run_on_host_pty(c, vec![], 60, 64 * 1024).unwrap();
        eprintln!("HOSTPTY exit {code:?} timed_out {to}: {}", out.lines().rev().take(3).collect::<Vec<_>>().join(" | "));
        let _ = run(&["rm", "-f", "-t", "0", &name]);
        if std::env::var("SB_PTY_HOST_EXEC_T").is_ok() {
            assert!(out.contains("TTY_OK") && out.contains("/dev/pts"), "{out}");
        }
        eprintln!("PTY_PODMAN_OK");
    }
}
