//! Helpers shared by the crate's unit tests.

use std::path::Path;

/// Create the executable script a test is about to run, at `path`.
///
/// Every test that runs a script it made goes through this, because writing
/// the file from the test binary is a race on Linux. The kernel refuses to
/// execute a file that any process has open for writing (`ETXTBSY`, "Text
/// file busy"). Tests run on parallel threads and most of them spawn
/// processes: a child forked by another test while this one has the script
/// open inherits that descriptor and keeps it until its own exec. A script
/// run in that window does not start. Doctor reports a probe that could not
/// start as a missing version or a failed check, so the test fails on an
/// assertion that says nothing about the cause. macOS has no such check,
/// which is why it only shows in CI.
///
/// So the file is written by a child process and the test binary never opens
/// it for writing: there is no descriptor for a concurrent fork to inherit.
/// The writer has exited, and closed the file with it, before this returns.
/// The mode is set by path, which opens nothing.
pub(crate) fn write_executable(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create executable parent");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};

        // `printf` is a shell builtin, so the shell is the only process that
        // ever holds the file open.
        let status = Command::new("/bin/sh")
            .arg("-c")
            .arg(r#"printf %s "$2" > "$1""#)
            .arg("sh")
            .arg(path)
            .arg(contents)
            .stdin(Stdio::null())
            .status()
            .expect("run sh to write executable");
        assert!(
            status.success(),
            "writing {} exited {status}",
            path.display()
        );
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod executable");
    }

    #[cfg(not(unix))]
    std::fs::write(path, contents).expect("write executable");
}

#[cfg(unix)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    fn writes_the_contents_as_given_and_makes_them_executable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "doctor-test-support-contents-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        // Nothing a shell or `printf` would read as its own: a format
        // directive, an escape, quotes, a leading dash, no final newline.
        let contents = "-n %s \\n 'single' \"double\" $HOME `id`\n#!/bin/sh\nlast line";
        let script = dir.join("nested dir/it's a script");

        write_executable(&script, contents);

        assert_eq!(std::fs::read_to_string(&script).unwrap(), contents);
        let mode = std::fs::metadata(&script).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The race the helper exists for, forced: other threads spawn processes
    /// without a pause while this one writes scripts and runs each at once.
    /// With the scripts written by the test binary itself, some of the runs
    /// fail to start on Linux with "Text file busy".
    #[test]
    fn a_written_script_runs_at_once_while_other_threads_spawn_processes() {
        let dir = std::env::temp_dir().join(format!(
            "doctor-test-support-spawn-race-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let stop = Arc::new(AtomicBool::new(false));
        let spawners: Vec<_> = (0..2)
            .map(|_| {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let _ = Command::new("/bin/sh").args(["-c", ":"]).status();
                    }
                })
            })
            .collect();

        let mut failures = Vec::new();
        for i in 0..150 {
            let script = dir.join(format!("script-{i}"));
            write_executable(&script, "#!/bin/sh\nexit 0\n");
            match Command::new(&script).stdin(Stdio::null()).status() {
                Ok(status) if status.success() => {}
                Ok(status) => failures.push(format!("script-{i} exited {status}")),
                Err(error) => failures.push(format!("script-{i} did not start: {error}")),
            }
        }

        stop.store(true, Ordering::Relaxed);
        for spawner in spawners {
            spawner.join().unwrap();
        }
        let _ = std::fs::remove_dir_all(dir);
        assert!(failures.is_empty(), "{failures:#?}");
    }
}
