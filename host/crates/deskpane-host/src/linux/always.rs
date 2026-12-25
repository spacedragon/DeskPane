//! One fixed identity towards the desktop portal, and KDE's own permission for
//! it to share without asking again.
use super::*;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const ENTRY: &str = "applications/deskpane.desktop";
/// Marks the entry as ours. Any other one belongs to a package or the user.
const OURS: &str = "X-DeskPane-Identity=true";

/// The portal accepts an identity only together with its desktop entry. The
/// archive installs none, so the Host provides it unless there is one.
pub(super) fn provide_identity() {
    let var = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let Some(user) = var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(var("HOME")?).join(".local/share")))
    else {
        return;
    };
    let system = var("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let system: Vec<_> = std::env::split_paths(&system).collect();
    let written = std::env::current_exe().and_then(|exe| write_entry(&user, &system, &exe));
    if let Err(e) = written {
        tracing::warn!("cannot provide the desktop entry for the portal: {e}");
    }
}

fn write_entry(user: &Path, system: &[PathBuf], exe: &Path) -> io::Result<()> {
    let path = user.join(ENTRY);
    let existing = match fs::read_to_string(&path) {
        Ok(text) if text.lines().any(|line| line == OURS) => Some(text),
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    if system.iter().any(|dir| dir.join(ENTRY).exists()) {
        // Ours would hide the installed one.
        return existing.map_or(Ok(()), |_| fs::remove_file(&path));
    }
    // An entry whose program is missing counts as absent, one without does not.
    let exec = exe
        .to_str()
        .filter(|exe| !exe.contains(|c: char| c.is_control() || "\"`$\\%".contains(c)))
        .map(|exe| format!("Exec=\"{exe}\"\n"))
        .unwrap_or_default();
    let text = format!(
        "[Desktop Entry]\nType=Application\nName=DeskPane\n{exec}NoDisplay=true\n{OURS}\n"
    );
    if existing.as_ref() == Some(&text) {
        return Ok(());
    }
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    io::Write::write_all(&mut temp, text.as_bytes())?;
    temp.persist(&path).map_err(|e| e.error)?;
    Ok(())
}

pub(super) fn command(action: &str) -> Command {
    let mut cmd = Command::new("/usr/bin/python3");
    cmd.args(["-I", "-c", include_str!("always.py"), action]);
    cmd
}

/// Whether KDE shares without asking. None if it cannot be told to.
pub(super) async fn run(mut cmd: Command) -> Result<Option<bool>, String> {
    #[derive(serde::Deserialize)]
    struct Answer {
        supported: bool,
        allowed: bool,
    }
    let output = cmd
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let failed = || deskpane_i18n::kde_permission_failed().to_owned();
    let output = tokio::time::timeout(Duration::from_secs(8), output)
        .await
        .map_err(|_| failed())?
        .map_err(|_| failed())?;
    let answer: Answer = serde_json::from_slice(&output.stdout).map_err(|_| failed())?;
    Ok((answer.supported || answer.allowed).then_some(answer.allowed))
}

impl HostRuntime {
    /// Local user only. Lets KDE share the desktop without asking again, or
    /// makes it ask from now on. The grants of each device still decide.
    pub async fn set_portal_always(&self, allowed: bool) -> Result<(), String> {
        let policy = self.on_demand.as_ref().filter(|p| p.by_grant());
        let policy = policy.ok_or("the desktop is not shared from here")?;
        let result = policy.ask_kde(if allowed { "allow" } else { "deny" }).await;
        if allowed {
            return match result? {
                Some(true) => Ok(()),
                _ => Err(deskpane_i18n::kde_permission_failed().into()),
            };
        }
        // Saved consent would also avoid the question. Whatever runs was
        // possibly never approved by hand.
        let state = self.state.lock().await;
        let mut forgotten = self.disable_linux_share(None, false);
        for client in &state.paired_clients {
            forgotten = forgotten.and(self.forget_consent(&client.client_id));
        }
        drop(state);
        match result? {
            Some(true) => Err(deskpane_i18n::kde_permission_failed().into()),
            _ => forgotten,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_identity_never_replaces_or_hides_another_entry() {
        let dir = tempfile::tempdir().unwrap();
        let (user, system) = (dir.path().join("user"), dir.path().join("system"));
        let (own, installed) = (user.join(ENTRY), system.join(ENTRY));
        let write = |exe: &str| write_entry(&user, std::slice::from_ref(&system), Path::new(exe)).unwrap();
        write("/opt/Desk Pane/deskpane");
        let text = fs::read_to_string(&own).unwrap();
        assert!(text.contains("Exec=\"/opt/Desk Pane/deskpane\"\n") && text.contains(OURS));
        // The program was moved, or its path cannot be written safely.
        write("/new/deskpane");
        assert!(fs::read_to_string(&own).unwrap().contains("Exec=\"/new/deskpane\"\n"));
        write("/new/$(deskpane)");
        assert!(!fs::read_to_string(&own).unwrap().contains("Exec"));
        // A package brings its own.
        fs::create_dir_all(installed.parent().unwrap()).unwrap();
        fs::write(&installed, "[Desktop Entry]\n").unwrap();
        write("/new/deskpane");
        assert!(!own.exists());
        write("/new/deskpane");
        assert!(!own.exists());
        // The user wrote one.
        fs::remove_file(&installed).unwrap();
        fs::write(&own, "[Desktop Entry]\nName=Mine\n").unwrap();
        write("/new/deskpane");
        assert_eq!(fs::read_to_string(&own).unwrap(), "[Desktop Entry]\nName=Mine\n");
    }
}
