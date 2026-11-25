//! OWNER: CoreProjects. Process helpers for git. The worktree of a task (create, carry, rebase, integrate,
//! clean up) is built on these.

use std::path::Path;

use anyhow::bail;

/// `git -C dir args`; stdout untrimmed. Errors carry stderr.
pub fn git_raw(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()?;
    if !out.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `git -C dir args`; stdout trimmed.
pub fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    Ok(git_raw(dir, args)?.trim().to_string())
}

/// Runs `program args` in `dir` without blocking the runtime; stdout on success.
pub async fn cmd(dir: &Path, program: &str, args: &[&str]) -> anyhow::Result<String> {
    let out = tokio::process::Command::new(program)
        .args(args)
        .current_dir(dir)
        .kill_on_drop(true)
        .output()
        .await?;
    if !out.status.success() {
        bail!(
            "{program} {}: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;
    use std::process::Command;

    pub fn sh(dir: &Path, cmd: &str) {
        let ok = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(dir)
            .status()
            .unwrap()
            .success();
        assert!(ok, "{cmd}");
    }

    /// A temp git repo with one commit on `main`.
    pub fn temp_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        sh(
            dir.path(),
            "git init -q -b main && git config user.name t && git config user.email t@t && echo hi > README.md && git add -A && git commit -qm init",
        );
        dir
    }

    #[test]
    fn git_reports_stdout_and_stderr() {
        let repo = temp_repo();
        assert_eq!(
            super::git(repo.path(), &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap(),
            "main"
        );
        let err = super::git(repo.path(), &["rev-parse", "--verify", "nope"]).unwrap_err();
        assert!(err.to_string().starts_with("git rev-parse"), "{err}");
    }
}
