//! One fixed identity towards the desktop portal, and KDE's own permission for
//! it to share without asking again.
use super::*;
use crate::local::Unidentified;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The portal accepts an identity only together with a desktop entry of that
/// name. This one belongs to DeskPane alone. `deskpane.desktop` is what users
/// and packages call theirs, and the portal rejects it once its program is gone.
const ENTRY: &str = "applications/io.github.spacedragon.DeskPane.desktop";
/// Marks the entry as ours. Any other one belongs to a package or the user.
const OURS: &str = "X-DeskPane-Identity=true";
/// Names no program on purpose, so that it stays valid wherever DeskPane is.
const TEXT: &str = "[Desktop Entry]
Type=Application
Name=DeskPane
NoDisplay=true
X-DeskPane-Identity=true
";

fn directories() -> Option<(PathBuf, Vec<PathBuf>)> {
    let var = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let user = match var("XDG_DATA_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(var("HOME")?).join(".local/share"),
    };
    let system = var("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    Some((user, std::env::split_paths(&system).collect()))
}

/// The entry that the portal reads, and whether it exists.
pub fn identity_entry() -> Option<(PathBuf, bool)> {
    let (user, system) = directories()?;
    let own = user.join(ENTRY);
    let mut entries = std::iter::once(own.clone()).chain(system.iter().map(|dir| dir.join(ENTRY)));
    Some(match entries.find(|path| path.symlink_metadata().is_ok()) {
        Some(path) => (path, true),
        None => (own, false),
    })
}

/// The archive installs no entry, so the Host provides it unless there is one.
pub(super) fn provide_identity() {
    let Some((user, system)) = directories() else {
        return;
    };
    if let Err(e) = write_entry(&user, &system) {
        tracing::warn!("cannot provide the desktop entry for the portal: {e}");
    }
}

fn write_entry(user: &Path, system: &[PathBuf]) -> io::Result<()> {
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
    if existing.as_deref() == Some(TEXT) {
        return Ok(());
    }
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    io::Write::write_all(&mut temp, TEXT.as_bytes())?;
    temp.persist(&path).map_err(|e| e.error)?;
    Ok(())
}

pub(super) fn command(action: &str) -> Command {
    let mut cmd = Command::new("/usr/bin/python3");
    cmd.args(["-I", "-c", include_str!("always.py"), action]);
    cmd
}

/// What the portal says about sharing without a question.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Answer {
    /// None if KDE cannot be told to.
    pub always: Option<bool>,
    pub unidentified: Option<Unidentified>,
}

pub(super) async fn run(mut cmd: Command) -> Result<Answer, String> {
    #[derive(serde::Deserialize)]
    struct Reply {
        identity: String,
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
    let reply: Reply = serde_json::from_slice(&output.stdout).map_err(|_| failed())?;
    Ok(Answer {
        always: (reply.identity == "registered" || reply.allowed).then_some(reply.allowed),
        unidentified: match reply.identity.as_str() {
            "refused" => Some(Unidentified::Refused),
            "unsupported" => Some(Unidentified::Unsupported),
            _ => None,
        },
    })
}

impl HostRuntime {
    /// Local user only. Lets KDE share the desktop without asking again, or
    /// makes it ask from now on. The grants of each device still decide.
    pub async fn set_portal_always(&self, allowed: bool) -> Result<(), String> {
        let policy = self.on_demand.as_ref().filter(|p| p.by_grant());
        let policy = policy.ok_or("the desktop is not shared from here")?;
        if !allowed {
            let _state = self.state.lock().await;
            // Before anything that can take time or fail. What runs now was
            // possibly never approved by hand.
            policy.begin_withdrawal(&self.store);
            self.disable_linux_share(None, false)?;
        }
        self.finish_withdrawal().await?;
        if allowed && policy.ask_kde("allow").await?.always != Some(true) {
            return Err(deskpane_i18n::kde_permission_failed().into());
        }
        Ok(())
    }

    /// Removes everything that would let KDE share without a question, if the
    /// user has asked for that and it is not complete.
    pub(crate) async fn finish_withdrawal(&self) -> Result<(), String> {
        match &self.on_demand {
            Some(policy) => policy.finish_withdrawal(self).await,
            None => Ok(()),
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
        let write = || write_entry(&user, std::slice::from_ref(&system)).unwrap();
        // The entry of the user for this program is another one, and may name a
        // program that is gone. Neither matters.
        let theirs = user.join("applications/deskpane.desktop");
        let broken = "[Desktop Entry]\nType=Application\nName=Mine\nExec=/gone/deskpane\n";
        fs::create_dir_all(theirs.parent().unwrap()).unwrap();
        fs::write(&theirs, broken).unwrap();
        write();
        assert_eq!(fs::read_to_string(&theirs).unwrap(), broken);
        assert_eq!(fs::read_to_string(&own).unwrap(), TEXT);
        assert!(TEXT.contains(OURS));
        // Never a path, which an update or a move would invalidate. The one of
        // a running program that was replaced ends in " (deleted)".
        assert!(!TEXT.contains("Exec"));
        // An older one of ours is replaced.
        fs::write(&own, format!("{OURS}\nExec=/old\n")).unwrap();
        write();
        assert_eq!(fs::read_to_string(&own).unwrap(), TEXT);
        // A package brings its own.
        fs::create_dir_all(installed.parent().unwrap()).unwrap();
        fs::write(&installed, "[Desktop Entry]\n").unwrap();
        write();
        assert!(!own.exists());
        write();
        assert!(!own.exists());
        // The user wrote one.
        fs::remove_file(&installed).unwrap();
        fs::write(&own, "[Desktop Entry]\nName=Mine\n").unwrap();
        write();
        assert_eq!(fs::read_to_string(&own).unwrap(), "[Desktop Entry]\nName=Mine\n");
    }
}
