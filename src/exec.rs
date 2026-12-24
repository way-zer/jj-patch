use std::path::Path;
use std::process::Command;
use std::process::Stdio;

use crate::Result;

pub(crate) async fn run_exec_capture(root: &Path, cmd: &str) -> Result<(bool, String, String)> {
    #[cfg(windows)]
    let mut command = {
        let mut c = Command::new("cmd");
        c.args(["/C", cmd]);
        c
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut c = Command::new("sh");
        c.args(["-c", cmd]);
        c
    };
    let output = command
        .current_dir(root)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to run EXEC command {cmd:?}: {e}"))?;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    Ok((output.status.success(), output.status.to_string(), stderr))
}

pub(crate) fn truncate_stderr(stderr: &str, max_bytes: usize) -> String {
    if stderr.len() <= max_bytes {
        return stderr.to_string();
    }
    let mut start = stderr.len() - max_bytes;
    while start < stderr.len() && !stderr.is_char_boundary(start) {
        start += 1;
    }
    format!("... (truncated)\n{}", &stderr[start..])
}

