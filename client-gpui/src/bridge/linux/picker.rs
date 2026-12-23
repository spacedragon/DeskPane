//! Synchronous local file dialogs. Inherit the desktop's Wayland/X11 settings.

use std::{
    env,
    ffi::OsStr,
    io,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    process::{Command, Output},
};

pub(super) fn pick(directories: bool, multiple: bool, title: &str) -> Vec<PathBuf> {
    if !["WAYLAND_DISPLAY", "DISPLAY", "WAYLAND_SOCKET"]
        .iter()
        .any(|key| env::var_os(key).is_some_and(|value| !value.is_empty()))
    {
        return Vec::new();
    }

    run_picker(directories, multiple, title, Command::output)
}

fn run_picker(
    directories: bool,
    multiple: bool,
    title: &str,
    mut run: impl FnMut(&mut Command) -> io::Result<Output>,
) -> Vec<PathBuf> {
    let mut kde = Command::new("kdialog");
    kde.args(["--title", title]);
    if directories {
        kde.arg("--getexistingdirectory");
    } else {
        if multiple {
            kde.args(["--multiple", "--separate-output"]);
        }
        kde.arg("--getopenfilename");
    }

    // Only try a second backend if the first could not be found. Closing or
    // cancelling a dialog must never open another one.
    let result = run(&mut kde).or_else(|err| {
        if err.kind() != io::ErrorKind::NotFound {
            return Err(err);
        }
        let mut gtk = Command::new("zenity");
        gtk.args(["--file-selection", "--title", title]);
        if directories {
            gtk.arg("--directory");
        } else if multiple {
            gtk.args(["--multiple", "--separator=\n"]);
        }
        run(&mut gtk)
    });

    let Ok(output) = result else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }

    // Remove only the dialog's line terminator. Whitespace belongs to the path.
    let bytes = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
    let paths: Vec<_> = if multiple && !directories {
        bytes
            .split(|&b| b == b'\n')
            .map(OsStr::from_bytes)
            .map(PathBuf::from)
            .collect()
    } else {
        vec![PathBuf::from(OsStr::from_bytes(bytes))]
    };
    if paths.iter().all(|path| path.is_absolute()) {
        paths
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn output(code: i32, stdout: &str) -> io::Result<Output> {
        Ok(Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        })
    }

    #[test]
    fn kde_returns_separate_files_without_trimming() {
        let paths = run_picker(false, true, "Select files", |cmd| {
            assert_eq!(cmd.get_program(), "kdialog");
            assert_eq!(
                cmd.get_args().collect::<Vec<_>>(),
                [
                    "--title",
                    "Select files",
                    "--multiple",
                    "--separate-output",
                    "--getopenfilename"
                ]
            );
            output(0, "/tmp/\u{4e2d}\u{6587} a\n/tmp/b | c \n")
        });
        assert_eq!(
            paths,
            [PathBuf::from("/tmp/\u{4e2d}\u{6587} a"), PathBuf::from("/tmp/b | c ")]
        );
    }

    #[test]
    fn send_and_destination_use_one_directory() {
        for title in ["Send folder", "Destination"] {
            let paths = run_picker(true, false, title, |cmd| {
                assert_eq!(
                    cmd.get_args().collect::<Vec<_>>(),
                    ["--title", title, "--getexistingdirectory"]
                );
                output(0, "/tmp/\u{76ee}\u{5f55} name\n")
            });
            assert_eq!(paths, [PathBuf::from("/tmp/\u{76ee}\u{5f55} name")]);
        }
    }

    #[test]
    fn cancellation_and_empty_selection_do_not_retry() {
        for (code, stdout) in [(1, "/tmp/ignored\n"), (0, ""), (0, "\n")] {
            let paths = run_picker(false, true, "Files", |cmd| {
                assert_eq!(cmd.get_program(), "kdialog");
                output(code, stdout)
            });
            assert!(paths.is_empty());
        }
    }

    #[test]
    fn missing_kdialog_uses_zenity() {
        for directories in [true, false] {
            let paths = run_picker(directories, !directories, "Choose", |cmd| {
                if cmd.get_program() == "kdialog" {
                    return Err(io::ErrorKind::NotFound.into());
                }
                assert_eq!(cmd.get_program(), "zenity");
                let args = cmd.get_args().collect::<Vec<_>>();
                if directories {
                    assert!(args.ends_with(&[OsStr::new("--directory")]));
                    output(0, "/tmp/a")
                } else {
                    assert!(
                        args.ends_with(&[OsStr::new("--multiple"), OsStr::new("--separator=\n")])
                    );
                    output(0, "/tmp/a\n/tmp/b")
                }
            });
            assert_eq!(paths.len(), if directories { 1 } else { 2 });
        }
    }
}
