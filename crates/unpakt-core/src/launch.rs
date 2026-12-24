//! Points the `Exec` lines of a launcher at the installed program.

use std::path::{Path, PathBuf};

use crate::desktop::{exec_args, exec_argv0, exec_line, field_codes, replace_argv0, split_env};

/// Set to `1`, this makes an AppImage unpack itself on each start instead of
/// using FUSE.
pub(crate) const EXTRACT_AND_RUN: &str = "APPIMAGE_EXTRACT_AND_RUN";

/// Programs that run something named in their arguments, without the version
/// some names end in (`python3.12`). Their arguments are not the app's.
const RUNNERS: &[&str] = &[
    // shells and `env` with options
    "sh",
    "bash",
    "dash",
    "zsh",
    "ksh",
    "fish",
    "busybox",
    "env",
    // interpreters and runtimes
    "python",
    "pypy",
    "perl",
    "ruby",
    "node",
    "nodejs",
    "deno",
    "bun",
    "php",
    "lua",
    "luajit",
    "gjs",
    "java",
    "mono",
    "dotnet",
    "wine",
    "electron",
    // tools that start another program
    "flatpak",
    "snap",
    "gtk-launch",
    "xdg-open",
    "pkexec",
    "sudo",
    "nice",
    "nohup",
    "setsid",
    "systemd-run",
    "dbus-launch",
    "dbus-run-session",
    "gamemoderun",
    "prime-run",
    "ionice",
    "taskset",
    "timeout",
    "stdbuf",
    "optirun",
    "mangohud",
    "npx",
    // terminals
    "xterm",
    "x-terminal-emulator",
    "xdg-terminal-exec",
    "gnome-terminal",
    "ptyxis",
    "kgx",
    "konsole",
    "xfce4-terminal",
    "kitty",
    "alacritty",
    "foot",
    "wezterm",
    "ghostty",
];

/// Whether `program` is known to run something else. See [`RUNNERS`].
pub(crate) fn is_runner(program: &str) -> bool {
    let name = program.rsplit('/').next().unwrap_or(program);
    RUNNERS.contains(&name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.'))
}

/// The installed program a launcher has to start.
pub(crate) struct Installed<'a> {
    /// Absolute path of the program, via `apps/<id>/current/…`.
    pub exec: &'a Path,
    /// `apps/<id>`.
    pub app_dir: &'a Path,
    /// Whether to set [`EXTRACT_AND_RUN`].
    pub extract_and_run: bool,
}

impl Installed<'_> {
    /// Starts the program with only the file arguments (`%U` and the like)
    /// that `value` takes.
    pub fn plain_exec(&self, value: &str) -> String {
        self.with_env(&[], &exec_line(self.exec, &field_codes(value)))
    }

    /// The `Exec` value `value`, starting the installed program instead of the
    /// one it names. `None` when it names none.
    ///
    /// Variables set through a leading `env` and all arguments are kept when
    /// the named program is the app itself (see [`Self::is_the_app`]). An
    /// argument naming a missing file below `/opt` or `/usr` means the app's
    /// data is not where its launcher expects it; so does a relative path when
    /// the launcher starts the app `in_folder`, a working folder of its own.
    /// Then, as for any other program, only the file arguments are kept.
    /// Variables naming a missing place are left out. Rewriting the result
    /// again gives the same result.
    pub fn rewrite_exec(&self, value: &str, in_folder: bool) -> Option<String> {
        let (mut vars, command) = split_env(value)?;
        let args = exec_args(command);
        if !self.is_the_app(&exec_argv0(command)?, &args) {
            return Some(self.plain_exec(value));
        }
        vars.retain(|v| !exec_argv0(v).is_some_and(|v| sets_missing_place(&v)));
        let lost = |arg: &String| {
            names_missing_file(arg) || (in_folder && is_relative_path(option_value(arg)))
        };
        let line = if args.iter().any(lost) {
            exec_line(self.exec, &field_codes(command))
        } else {
            replace_argv0(command, self.exec)?
        };
        Some(self.with_env(&vars, &line))
    }

    fn with_env(&self, vars: &[&str], line: &str) -> String {
        // Set or left out by us alone, so that it is never there twice.
        let vendor = vars
            .iter()
            .filter(|v| v.trim_start_matches('"').split('=').next() != Some(EXTRACT_AND_RUN))
            .map(|v| v.to_string());
        let ours = self.extract_and_run.then(|| format!("{EXTRACT_AND_RUN}=1"));
        let words: Vec<String> = ours.into_iter().chain(vendor).collect();
        if words.is_empty() {
            line.to_string()
        } else {
            format!("env {} {line}", words.join(" "))
        }
    }

    /// Whether `program`, as a launcher names it, is the app: a file of the
    /// installed app, an AppImage's `AppRun`, or a program with the installed
    /// one's name. Any other name is taken for an alias of the app, unless it
    /// is known to run other programs, is told to run the app by one of `args`,
    /// or is a different file of the package.
    fn is_the_app(&self, program: &str, args: &[String]) -> bool {
        let path = Path::new(program);
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        if path.starts_with(self.app_dir)
            || name == "AppRun"
            || self.exec.file_name().is_some_and(|n| n == name)
        {
            return true;
        }
        let starts_the_app = |arg: &String| {
            let name = Path::new(arg).file_name();
            name.is_some() && (name == self.exec.file_name() || name == self.app_dir.file_name())
        };
        !is_runner(name) && !args.iter().any(starts_the_app) && !self.is_another_file(path)
    }

    /// Whether the package itself has `program` and it is not the installed one.
    fn is_another_file(&self, program: &Path) -> bool {
        let root = self.app_dir.join("current");
        let relative = program.strip_prefix("/").unwrap_or(program);
        let mut places: Vec<PathBuf> = ["", "usr/bin", "bin"].map(|d| root.join(d)).to_vec();
        places.extend(self.exec.parent().map(Path::to_path_buf));
        places
            .iter()
            .find_map(|dir| dir.join(relative).canonicalize().ok())
            .is_some_and(|found| self.exec.canonicalize().ok() != Some(found))
    }
}

/// The value of an `--option=value`, or else all of `arg`.
fn option_value(arg: &str) -> &str {
    match arg.split_once('=') {
        Some((option, value)) if option.starts_with('-') => value,
        _ => arg,
    }
}

/// Whether `arg` is written as a path that depends on the working folder.
fn is_relative_path(arg: &str) -> bool {
    arg.contains('/') && !arg.starts_with(['/', '-', '~', '$']) && !arg.contains("://")
}

/// Whether `NAME=value` names a missing file, alone or in a list like `PATH`.
fn sets_missing_place(assignment: &str) -> bool {
    assignment
        .split_once('=')
        .is_some_and(|(_, value)| value.split(':').any(names_missing_file))
}

/// Whether `arg`, or the value of an `--option=value`, is a path below a
/// package's usual places that does not exist here.
fn names_missing_file(arg: &str) -> bool {
    let path = option_value(arg);
    (path.starts_with("/opt/") || path.starts_with("/usr/")) && !Path::new(path).exists()
}
