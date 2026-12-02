//! Detaching spawned daemons from the invoking shell's session.

/// Make a spawned child a session leader, so it outlives the shell that started
/// it.
///
/// 2026-11-09. `spawn_router_serve` was a bare `spawn()`, which leaves the
/// child in the INVOKING shell's process group and session. Measured on a live
/// router:
///
///     router  pid=2025828  pgid=2025716  sid=3804885
///
/// Neither pgid nor sid is its own pid -- both inherited. So closing the
/// terminal, or the session leader exiting, delivers SIGHUP to the whole group
/// and takes the router with it. A customer's router then dies when they close
/// the window that started it, with nothing on screen explaining why.
///
/// `setsid()` makes the child a session leader with no controlling terminal,
/// which is the one property that has to hold for a daemon. It runs in the
/// child between fork and exec, where async-signal-safety is the constraint;
/// `setsid` is on the POSIX async-signal-safe list.
///
/// This lives in its own module because the router was only ONE of three
/// daemons with this defect: `savants daemon start` and the embedded engine
/// in embedded.rs both wrote a pid file and inherited the caller's session
/// too. The class is "every process we spawn and expect to outlive us"; one
/// shared function is what lets a single test cover all of them.
///
/// This is a free function rather than an inline closure so a test can apply it
/// to an arbitrary command and assert `pid == pgid == sid` on the result --
/// the property itself, not the presence of the call.
#[cfg(unix)]
pub(crate) fn detach_into_new_session(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    unsafe {
        cmd.pre_exec(|| {
            // Already a leader (pid == pgid) is not an error: setsid returns
            // EPERM and the process is already in the state we want.
            if libc::setsid() == -1 {
                let e = std::io::Error::last_os_error();
                if e.raw_os_error() != Some(libc::EPERM) {
                    return Err(e);
                }
            }
            Ok(())
        });
    }
}

#[cfg(all(test, unix))]
mod tests {
    //! Two kinds of test here: the OS-level property (a detached child really
    //! is a session leader), and a census that fails when a NEW daemon is added
    //! without detaching.

    use super::detach_into_new_session;
    use std::process::{Command, Stdio};

    /// pid, pgid and sid of a running process, read from /proc -- observing the
    /// child from outside, the way `ps` does, rather than trusting our own call.
    ///
    /// Fields 4 and 5 of stat are pgrp and session, but comm (field 2) can
    /// itself contain spaces and parens, so split after the LAST ')'.
    fn ids_of(pid: u32) -> (u32, u32, u32) {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .expect("read /proc/<pid>/stat for a process we just spawned");
        let tail = &stat[stat.rfind(')').expect("stat has a comm field") + 1..];
        let f: Vec<&str> = tail.split_whitespace().collect();
        // tail[0] is state, so pgrp and session are tail[2] and tail[3].
        (pid, f[2].parse().expect("pgrp"), f[3].parse().expect("session"))
    }

    fn sleeper() -> Command {
        let mut c = Command::new("sleep");
        c.arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        c
    }

    #[test]
    fn a_detached_child_leads_its_own_session() {
        let mut cmd = sleeper();
        detach_into_new_session(&mut cmd);
        let mut child = cmd.spawn().expect("spawned a detached sleep");
        let (pid, pgid, sid) = ids_of(child.id());
        let _ = child.kill();
        let _ = child.wait();

        assert_eq!(
            pgid, pid,
            "must lead its own process group, so a SIGHUP to the parent's \
             group does not reach it (pid={pid} pgid={pgid})"
        );
        assert_eq!(
            sid, pid,
            "must lead its own session, so the session leader exiting does \
             not HUP it (pid={pid} sid={sid})"
        );
    }

    /// The control: without the call the child inherits our ids. If this ever
    /// starts failing, the harness can no longer tell detached from attached
    /// and the test above is vacuous.
    #[test]
    fn a_plain_spawn_inherits_our_session() {
        let mut child = sleeper().spawn().expect("spawned a plain sleep");
        let (pid, _, sid) = ids_of(child.id());
        let _ = child.kill();
        let _ = child.wait();
        let (_, _, our_sid) = ids_of(std::process::id());

        assert_eq!(
            sid, our_sid,
            "a plain spawn must inherit the runner's session (pid={pid})"
        );
        assert_ne!(sid, pid, "a plain spawn must NOT be a session leader");
    }

    /// The census, and the reason this is a class rather than three fixes.
    ///
    /// The router shipped attached; so did `savants daemon start` and the
    /// embedded engine. What they share is a shape: spawn a child, then persist
    /// its pid so a later command can find it. A process whose pid we write
    /// down is by definition expected to outlive this one, so it must be
    /// detached.
    ///
    /// So: find every file that both spawns a child and persists that child's
    /// pid, and require it to detach. This fails on a NEW daemon added without
    /// the call -- the failure the three instances above needed and did not
    /// have.
    ///
    /// Matched per FILE rather than per line, because the pid is normally bound
    /// to a variable on one line and written on another. A first version of
    /// this test matched single lines, found one site instead of three, and was
    /// caught only by the `checked >= EXPECTED` floor below. That floor is the
    /// load-bearing part: without it a broken pattern reports a clean pass.
    #[test]
    fn every_daemon_that_persists_a_pid_detaches() {
        /// Known daemons, so a pattern that silently stops matching cannot
        /// pass. Raise this when a legitimate new daemon is added.
        const EXPECTED: usize = 3;

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![root.clone()];
        let mut files: Vec<std::path::PathBuf> = Vec::new();
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).expect("read src/") {
                let p = e.expect("dir entry").path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    files.push(p);
                }
            }
        }
        assert!(
            files.len() > 20,
            "walked only {} .rs files -- the walk is broken, so a pass here \
             would mean nothing",
            files.len()
        );

        let mut found: Vec<String> = Vec::new();
        let mut offenders: Vec<String> = Vec::new();

        for path in &files {
            let src = std::fs::read_to_string(path).expect("read a source file");
            let rel = path
                .strip_prefix(&root)
                .unwrap_or(path)
                .display()
                .to_string();

            // This module's own tests spawn deliberately-attached sleeps.
            if rel == "daemonize.rs" {
                continue;
            }

            // Strip test modules: scaffolding spawns short-lived fakes whose
            // pids it inspects, which is the same shape for opposite reasons.
            //
            // Anchored to a module ATTRIBUTE at column 0, not to the bare
            // string. router_cli.rs carries a comment mentioning
            // `#[cfg(test)]` three lines above spawn_router_serve, and
            // truncating there hid the very daemon this test exists to find --
            // the detector matched prose about the code instead of the code.
            let cut = src
                .lines()
                .scan(0usize, |off, line| {
                    let here = *off;
                    *off += line.len() + 1;
                    Some((here, line))
                })
                .find(|(_, line)| {
                    let t = line.trim_start();
                    (t.starts_with("#[cfg(test)]") || t.starts_with("#[cfg(all(test"))
                        && !t.contains("//")
                })
                .map(|(off, _)| off);
            let prod = match cut {
                Some(i) => &src[..i],
                None => &src[..],
            };

            let spawns = prod.contains(".spawn()");
            // Whole calls, never the bare word "pid": a substring match here
            // would hit every log line that happens to mention one.
            //
            // Two variants of "persists the pid". Either the file writes it
            // itself (daemon.rs, embedded.rs), or it hands the pid back for a
            // caller to record (router_cli.rs: `Ok(child.id())` ->
            // `runtime.pid = Some(pid); runtime.save(..)`). The second is still
            // a daemon; missing it is how the router's bug stayed invisible.
            let writes_it = prod.contains("child.id()")
                && (prod.contains("write(&pid_file")
                    || prod.contains("fs::write")
                    || prod.contains("pid_file()"));
            let returns_it_to_be_saved = prod.contains("Ok(child.id())")
                && prod.contains("runtime.pid = Some(");
            let persists = writes_it || returns_it_to_be_saved;
            if !(spawns && persists) {
                continue;
            }

            found.push(rel.clone());
            if !prod.contains("detach_into_new_session") {
                offenders.push(rel);
            }
        }

        assert_eq!(
            found.len(),
            EXPECTED,
            "expected {EXPECTED} pid-persisting daemons, matched {}: {found:?}. \
             Either a daemon was added (raise EXPECTED) or the pattern stopped \
             matching -- and a pattern that matches nothing reports a pass.",
            found.len()
        );
        assert!(
            offenders.is_empty(),
            "these spawn a child, persist its pid, and never detach it, so \
             each dies when the invoking shell's session leader exits:\n  {}",
            offenders.join("\n  ")
        );
    }
}
