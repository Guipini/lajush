//! Starts Git for Windows' own `git.exe` in place of the launcher `cmd\git.exe`, which only sets variables and starts it.
//! That saves one process for each git command.

use std::path::{Path, PathBuf};

use brush_core::processes::LaunchRequest;

/// Where a Git for Windows folder keeps the program, by build: 2.56 moved it from `mingw64` to `ucrt64`.
const BUILDS: [&str; 4] = ["ucrt64", "clangarm64", "mingw64", "mingw32"];

/// The program that a launcher stands for, if it is one. @param program: the file about to start.
fn behind_launcher(program: &Path) -> Option<PathBuf> {
    let folder = program.parent()?;
    let named = |path: &Path, name: &str| path.file_name().is_some_and(|n| n.eq_ignore_ascii_case(name));
    if !named(program, "git.exe") || !named(folder, "cmd") {
        return None;
    }
    let root = folder.parent()?;
    BUILDS.iter().map(|build| root.join(build).join("bin").join("git.exe")).find(|path| path.is_file())
}

/// Points a request at git itself when it names the launcher. Git adds its own folders to `PATH`, which hooks and
/// aliases need, only when `MSYSTEM` is not set, so that goes. @param request: the program about to start.
pub(crate) fn skip_launcher(mut request: LaunchRequest) -> LaunchRequest {
    if let Some(program) = behind_launcher(&request.program) {
        request.program = program;
        request.env.retain(|(name, _)| !name.eq_ignore_ascii_case("MSYSTEM"));
    }
    request
}

#[cfg(test)]
mod tests {
    use super::behind_launcher;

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
}
