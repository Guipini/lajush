//! Starts Git for Windows' own `git.exe` in place of the launcher `cmd\git.exe`, which only sets variables and starts it.
//! That saves one process for each git command.

use std::path::{Path, PathBuf};

use brush_core::processes::LaunchRequest;

/// Where a Git for Windows folder keeps the program, by build: 2.56 moved it from `mingw64` to `ucrt64`.
const BUILDS: [&str; 4] = ["ucrt64", "clangarm64", "mingw64", "mingw32"];

/// What a launcher stands for: the folder Git is installed in, and the build it starts.
struct Installed {
    root: PathBuf,
    build: &'static str,
}

impl Installed {
    /// The one behind this file, if it is a launcher. @param program: the file about to start.
    fn behind(program: &Path) -> Option<Self> {
        let folder = program.parent()?;
        if !is_named(program, "git.exe") || !is_named(folder, "cmd") {
            return None;
        }
        let root = folder.parent()?.to_path_buf();
        let build = BUILDS.into_iter().find(|build| root.join(build).join(r"bin\git.exe").is_file())?;
        Some(Self { root, build })
    }

    fn program(&self) -> PathBuf {
        self.root.join(self.build).join(r"bin\git.exe")
    }

    /// Sets what the launcher sets: aliases and hooks find `sh` and the other tools through it.
    /// @param env: the variables git is about to start with.
    fn prepare(&self, env: &mut Vec<(String, String)>) {
        set(env, "MSYSTEM", self.build.to_ascii_uppercase());
        if get(env, "PLINK_PROTOCOL").is_none() {
            set(env, "PLINK_PROTOCOL", "ssh".to_owned());
        }
        if get(env, "HOME").is_none()
            && let Some(home) = home(env)
        {
            set(env, "HOME", home);
        }
        let root = self.root.display();
        let mut path = format!(r"{root}\{}\bin;{root}\usr\bin;", self.build);
        if let Some(home) = get(env, "HOME") {
            path += &format!(r"{home}\bin;");
        }
        path += get(env, "PATH").unwrap_or_default();
        set(env, "PATH", path);
    }
}

/// Whether a path ends in this name, in any case. @param path: the path. @param name: the name.
fn is_named(path: &Path, name: &str) -> bool {
    path.file_name().is_some_and(|n| n.eq_ignore_ascii_case(name))
}

/// A variable's value; Windows takes its name in any case. @param env: the variables. @param name: its name.
fn get<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
    env.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
}

/// Gives a variable a value, in place of any it had. @param env: the variables. @param name: its name. @param value: the value.
fn set(env: &mut Vec<(String, String)>, name: &str, value: String) {
    env.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
    env.push((name.to_owned(), value));
}

/// The home folder when `HOME` is not set, as the launcher picks it: the home drive's if it is there and not
/// Windows' own folder, else the profile. @param env: the variables.
fn home(env: &[(String, String)]) -> Option<String> {
    let on_drive = get(env, "HOMEPATH").map(|path| format!("{}{path}", get(env, "HOMEDRIVE").unwrap_or_default()));
    on_drive
        .filter(|path| Path::new(path).is_dir() && !is_named(Path::new(path), "system32"))
        .or_else(|| get(env, "USERPROFILE").map(str::to_owned))
}

/// Points a request at git itself when it names the launcher. @param request: the program about to start.
pub(crate) fn skip_launcher(mut request: LaunchRequest) -> LaunchRequest {
    if let Some(installed) = Installed::behind(&request.program) {
        request.program = installed.program();
        installed.prepare(&mut request.env);
    }
    request
}

#[cfg(test)]
mod tests {
    use super::{Installed, get};
    use std::path::{Path, PathBuf};

    fn behind_launcher(program: &Path) -> Option<PathBuf> {
        Installed::behind(program).map(|i| i.program())
    }

    #[test]
    fn only_the_launcher_is_replaced() {
        let root = std::env::temp_dir().join(format!("lajush_git_direct_{}", std::process::id()));
        for folder in ["cmd", "mingw64/bin", "ucrt64/bin", "other"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
            std::fs::write(root.join(folder).join("git.exe"), "").unwrap();
        }
        let real = root.join("ucrt64").join("bin").join("git.exe");
        assert_eq!(behind_launcher(&root.join("cmd").join("git.exe")), Some(real.clone()));
        assert_eq!(behind_launcher(&root.join("CMD").join("Git.EXE")).map(|p| p.is_file()), Some(true));
        assert_eq!(behind_launcher(&real), None);
        assert_eq!(behind_launcher(&root.join("other").join("git.exe")), None);
        assert_eq!(behind_launcher(&root.join("cmd").join("gitk.exe")), None);
        std::fs::remove_dir_all(root.join("ucrt64")).unwrap();
        assert_eq!(behind_launcher(&root.join("cmd").join("git.exe")), Some(root.join("mingw64").join("bin").join("git.exe")));
        std::fs::remove_dir_all(root.join("mingw64")).unwrap();
        assert_eq!(behind_launcher(&root.join("cmd").join("git.exe")), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_launchers_variables_are_set() {
        let git = Installed { root: PathBuf::from(r"C:\Git"), build: "ucrt64" };
        let pair = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        let mut env = vec![pair("Path", r"C:\x"), pair("MSYSTEM", "MINGW64"), pair("UserProfile", r"C:\Users\u")];
        git.prepare(&mut env);
        assert_eq!(get(&env, "PATH"), Some(r"C:\Git\ucrt64\bin;C:\Git\usr\bin;C:\Users\u\bin;C:\x"));
        assert_eq!((get(&env, "MSYSTEM"), get(&env, "HOME")), (Some("UCRT64"), Some(r"C:\Users\u")));
        assert_eq!((get(&env, "PLINK_PROTOCOL"), env.len()), (Some("ssh"), 5));
        let mut env = vec![pair("HOME", r"D:\h"), pair("PLINK_PROTOCOL", "raw")];
        git.prepare(&mut env);
        assert_eq!((get(&env, "HOME"), get(&env, "PLINK_PROTOCOL")), (Some(r"D:\h"), Some("raw")));
        assert_eq!(get(&env, "PATH"), Some(r"C:\Git\ucrt64\bin;C:\Git\usr\bin;D:\h\bin;"));
    }
}
