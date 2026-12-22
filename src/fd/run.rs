//! What `fd` does with the names it finds: fills the templates of `--format`, `-x` and `-X`, and runs the commands made of them.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use brush_core::commands::ExecutionContext;
use brush_core::extensions::ShellExtensions;
use brush_core::openfiles::{OpenFile, OpenFiles};
use brush_core::{ExecutionParameters, Shell, ShellFd, rawbytes};

use super::flags::Options;
use crate::launch::{Ended, Work, apart, first_done, is_process, line_room, run};
use crate::program::NOT_FOUND;

/// A part of a template.
#[derive(Clone, PartialEq, Debug)]
enum Part {
    Text(String),
    /// `{}`, `{/}`, `{//}`, `{.}` and `{/.}`: the path, its last name, the folder it is in, and the first two without an extension.
    Path,
    Name,
    Parent,
    PathStem,
    NameStem,
}

/// A word with places for a path.
#[derive(Clone, PartialEq, Debug)]
pub(super) struct Template(Vec<Part>);

impl Template {
    /// @param text: the word. `{{` and `}}` stand for one brace, and so does `}}` after a place for that place's own text.
    pub(super) fn new(text: &str) -> Self {
        const MARKS: [(&str, Option<Part>); 7] = [
            ("{{", None),
            ("}}", None),
            ("{}", Some(Part::Path)),
            ("{/}", Some(Part::Name)),
            ("{//}", Some(Part::Parent)),
            ("{.}", Some(Part::PathStem)),
            ("{/.}", Some(Part::NameStem)),
        ];
        let (mut parts, mut plain, mut rest) = (Vec::new(), String::new(), text);
        // @param rest: what is left of the word. @returns where the next mark ends, and the mark.
        let next = |rest: &str| {
            let braces = rest.char_indices().filter(|(_, c)| matches!(c, '{' | '}'));
            braces.map(|(at, _)| at + 1).find_map(|end| MARKS.iter().find(|(mark, _)| rest[..end].ends_with(mark)).map(|mark| (end, mark)))
        };
        while let Some((end, (mark, part))) = next(rest) {
            let start = end - mark.len();
            match part {
                None => plain.push_str(&rest[..=start]),
                Some(_) if rest[end..].starts_with('}') => {
                    plain.push_str(&rest[..end]);
                    rest = &rest[end + 1..];
                    continue;
                }
                Some(part) => {
                    plain.push_str(&rest[..start]);
                    if !plain.is_empty() {
                        parts.push(Part::Text(std::mem::take(&mut plain)));
                    }
                    parts.push(part.clone());
                }
            }
            rest = &rest[end..];
        }
        plain.push_str(rest);
        if !plain.is_empty() || parts.is_empty() {
            parts.push(Part::Text(plain));
        }
        Self(parts)
    }

    /// Whether there is a place for a path.
    fn has_place(&self) -> bool {
        self.0.iter().any(|part| !matches!(part, Part::Text(_)))
    }

    /// The word for a path, as the shell holds text. @param path: the path. @param separator: what stands between its names, if not `/`.
    pub(super) fn fill(&self, path: &Path, separator: Option<&str>) -> String {
        let name = || Path::new(path.file_name().unwrap_or(path.as_os_str()));
        // @param path: a path. @returns the folder it is in.
        let parent = |path: &Path| match path.parent() {
            Some(parent) if parent.as_os_str().is_empty() => PathBuf::from("."),
            Some(parent) => parent.to_owned(),
            None => path.to_owned(),
        };
        // @param path: a path. @returns it without its extension.
        let stem = |path: &Path| {
            let whole = parent(path).join(path.file_stem().unwrap_or(path.as_os_str()));
            shown(whole.strip_prefix(".").unwrap_or(&whole), separator)
        };
        let words = self.0.iter().map(|part| match part {
            Part::Text(text) => text.clone(),
            Part::Path => shown(path, separator),
            Part::Name => shown(name(), separator),
            Part::Parent => shown(&parent(path), separator),
            Part::PathStem => stem(path),
            Part::NameStem => stem(name()),
        });
        words.collect()
    }
}

/// A path as text of the shell. @param path: the path. @param separator: what stands between its names, if not `/`.
pub(super) fn shown(path: &Path, separator: Option<&str>) -> String {
    let mut text = rawbytes::decode(path.as_os_str().as_encoded_bytes());
    if cfg!(windows) {
        text = text.replace('\\', "/");
    }
    separator.map_or_else(|| text.clone(), |separator| text.replace('/', separator))
}

/// The commands as templates, each with a place for a path. @param commands: their words. @param batch: whether each takes all paths at once.
pub(super) fn templates(commands: &[Vec<String>], batch: bool) -> Result<Vec<Vec<Template>>, String> {
    // @param words: those of a command.
    let one = |words: &Vec<String>| {
        let mut words: Vec<_> = words.iter().map(|word| Template::new(word)).collect();
        if batch && words[0].has_place() {
            return Err("First argument of --exec-batch must be a fixed executable, not a placeholder".to_owned());
        }
        let places = words.iter().filter(|word| word.has_place()).count();
        if places == 0 {
            words.push(Template(vec![Part::Path]));
        }
        if batch && places > 1 { Err("Only one placeholder allowed for batch commands".to_owned()) } else { Ok(words) }
    };
    commands.iter().map(one).collect()
}

/// The commands for one path, each with its open files.
type Job = Vec<(ExecutionParameters, Vec<String>)>;

/// What a job comes to: the shell it had, what fd says of each command that ran, and whether every one did well.
type Done<SE> = (Option<Shell<SE>>, Vec<Option<String>>, bool);

/// Runs the commands for one path, one after another until one fails. @param shell: the shell they run in. @param job: the commands.
fn one<SE: ShellExtensions>(mut shell: Shell<SE>, job: Job) -> Work<Done<SE>> {
    Box::pin(async move {
        let mut faults = Vec::new();
        for (params, words) in job {
            let name = words[0].clone();
            let ended = run(&mut shell, params, words).await;
            faults.push(fault(&name, &ended));
            if !matches!(ended, Ended::Exited(0)) {
                return (Some(shell), faults, false);
            }
        }
        (Some(shell), faults, true)
    })
}

/// What the commands of a job wrote: each one's output and errors.
type Said = Vec<[Vec<u8>; 2]>;

/// What a command writes to a pipe, once that is closed.
#[cfg(unix)]
type Ear = tokio::task::JoinHandle<Vec<u8>>;
#[cfg(windows)]
type Ear = tokio::sync::oneshot::Receiver<Vec<u8>>;

/// Gives a command a pipe to write to, and reads it to its end meanwhile. @param params: its open files. @param fd: which of them.
fn listen(params: &mut ExecutionParameters, fd: ShellFd) -> std::io::Result<Ear> {
    let (reader, writer) = std::io::pipe()?;
    #[cfg(unix)]
    let ear = {
        use tokio::io::AsyncReadExt;
        let mut reader = tokio::net::unix::pipe::Receiver::from_owned_fd(reader.into())?;
        tokio::spawn(async move {
            let mut text = Vec::new();
            let _ = reader.read_to_end(&mut text).await;
            text
        })
    };
    #[cfg(windows)]
    let ear = {
        let (tell, ear) = tokio::sync::oneshot::channel();
        std::thread::Builder::new().name("lajush-fd-output".to_owned()).spawn(move || {
            let (mut reader, mut text) = (reader, Vec::new());
            let _ = std::io::Read::read_to_end(&mut reader, &mut text);
            let _ = tell.send(text);
        })?;
        ear
    };
    params.set_fd(fd, OpenFile::from(writer));
    Ok(ear)
}

/// @param name: a command. @param ended: how it ended. @returns what fd says if it did not run.
fn fault(name: &str, ended: &Ended) -> Option<String> {
    let why = match ended {
        Ended::Exited(_) | Ended::Killed(_) => return None,
        Ended::NotRun(NOT_FOUND, _) => return Some(format!("[fd error]: Command not found: {name:?}\n")),
        Ended::NotRun(_, why) | Ended::Busy(why) => why,
        Ended::TooLong => "Argument list too long",
    };
    Some(format!("[fd error]: Problem while executing command: {why}\n"))
}

/// Runs the commands for each path, several at the same time, and writes what they say in the order of the paths. @returns the status.
/// @param context: the running command. @param shell: the shell to run them in. @param o: what is asked for. @param paths: the paths.
pub(super) async fn each<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, shell: &Shell<SE>, o: &Options, paths: &[PathBuf]) -> u8 {
    let most = o.threads.unwrap_or_else(crate::walk::threads);
    let mut params = context.params.clone();
    if let Some(null) = brush_core::openfiles::null().ok().filter(|_| most > 1) {
        params.set_fd(OpenFiles::STDIN_FD, null);
    }
    let (mut idle, mut running, mut waiting) = (Vec::new(), Vec::new(), BTreeMap::new());
    let (mut paths, mut turn, mut status) = (paths.iter().enumerate(), 0, 0);
    loop {
        while running.len() < most
            && let Some((number, path)) = paths.next()
        {
            let mut ears = Vec::new();
            let mut job = Job::new();
            for words in &o.commands {
                let mut params = params.clone();
                if most > 1 {
                    ears.push([OpenFiles::STDOUT_FD, OpenFiles::STDERR_FD].map(|fd| listen(&mut params, fd)));
                }
                job.push((params, words.iter().map(|word| word.fill(path, o.separator.as_deref())).collect()));
            }
            let alone = most == 1 || job.iter().all(|(_, words)| is_process(shell, &words[0]));
            let shell = idle.pop().unwrap_or_else(|| shell.clone());
            let work: Work<Done<SE>> = if alone {
                one(shell, job)
            } else {
                let work = apart(shell, job, one);
                Box::pin(async move { work.await.unwrap_or_else(|why| (None, vec![Some(format!("[fd error]: {why}\n"))], false)) })
            };
            let work: Work<(Done<SE>, Said)> = Box::pin(async move {
                let done = work.await;
                let mut said = Said::new();
                for pair in ears {
                    let mut heard = [Vec::new(), Vec::new()];
                    for (heard, ear) in heard.iter_mut().zip(pair) {
                        if let Ok(ear) = ear {
                            *heard = ear.await.unwrap_or_default();
                        }
                    }
                    said.push(heard);
                }
                (done, said)
            });
            running.push((number, work));
        }
        if running.is_empty() {
            return status;
        }
        let (number, ((shell, faults, well), mut said)) = first_done(&mut running).await;
        idle.extend(shell);
        status |= u8::from(!well);
        said.resize_with(said.len().max(faults.len()), Default::default);
        for ([_, err], fault) in said.iter_mut().zip(faults) {
            err.extend_from_slice(fault.unwrap_or_default().as_bytes());
        }
        waiting.insert(number, said);
        while let Some(said) = waiting.remove(&turn) {
            turn += 1;
            for [out, err] in said {
                let _ = context.stdout().write_all(&out);
                let _ = context.stderr().write_all(&err);
            }
            if o.print0 {
                let _ = context.stdout().write_all(b"\0");
            }
        }
    }
}

/// Runs each command with all paths, or as many as it may have at once. @returns the status.
/// @param context: the running command. @param shell: the shell to run them in. @param o: what is asked for. @param paths: the paths.
pub(super) async fn all<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, shell: &Shell<SE>, o: &Options, paths: &[PathBuf]) -> u8 {
    let separator = o.separator.as_deref();
    let most = if o.batch_size == 0 { usize::MAX } else { o.batch_size };
    let mut lines = Vec::new();
    for (command, words) in o.commands.iter().enumerate() {
        let fixed: Vec<_> = words.iter().map(|word| word.fill(Path::new(""), None)).collect();
        let place = words.iter().position(Template::has_place).unwrap_or(words.len());
        // @param word: one of a command. @returns the room it takes.
        let size = |word: &String| word.len() + 2 + size_of::<usize>();
        let room = line_room(shell, &fixed[0]).saturating_sub(fixed.iter().map(size).sum());
        let (mut line, mut left) = (Vec::new(), room);
        for (at, path) in paths.iter().enumerate() {
            let word = words[place].fill(path, separator);
            if !line.is_empty() && (line.len() >= most || size(&word) > left) {
                lines.push((at, command, std::mem::take(&mut line)));
                left = room;
            }
            left = left.saturating_sub(size(&word));
            line.push(word);
        }
        if !line.is_empty() {
            lines.push((paths.len(), command, line));
        }
        for (_, _, line) in lines.iter_mut().filter(|(_, of, _)| *of == command) {
            line.splice(..0, fixed[..place].iter().cloned());
            line.extend_from_slice(&fixed[place + 1..]);
        }
    }
    lines.sort_by_key(|(end, command, _)| (*end, *command));
    let (mut shell, mut status) = (shell.clone(), 0);
    for (_, _, words) in lines {
        let name = words[0].clone();
        let ended = run(&mut shell, context.params.clone(), words).await;
        if let Some(fault) = fault(&name, &ended) {
            let _ = context.stderr().write_all(fault.as_bytes());
            return 1;
        }
        status |= u8::from(!matches!(ended, Ended::Exited(0)));
    }
    status
}

#[cfg(test)]
mod tests {
    use super::{Part, Template, templates};

    /// @param text: a template. @param path: what it is filled with.
    fn fill(text: &str, path: &str) -> String {
        Template::new(text).fill(std::path::Path::new(path), None)
    }

    #[test]
    fn places_fill_as_fd_fills_them() {
        // @param path: a path.
        let filled = |path| ["{}", "{/}", "{//}", "{.}", "{/.}"].map(|text| fill(text, path));
        assert_eq!(filled("d1/sub/y.txt"), ["d1/sub/y.txt", "y.txt", "d1/sub", "d1/sub/y", "y"]);
        assert_eq!(filled("./a.txt"), ["./a.txt", "a.txt", ".", "a", "a"]);
        assert_eq!(filled(".hid"), [".hid", ".hid", ".", ".hid", ".hid"]);
        assert_eq!(Template::new("{}").fill(std::path::Path::new("a/b/c"), Some("#")), "a#b#c");
    }

    #[test]
    fn braces_are_written_twice() {
        assert_eq!(fill("{{}} {{{}}} a{b}", "x"), "{} {{}} a{b}");
        assert_eq!(fill("{}} {/}}", "x"), "{} {/}");
        assert_eq!(Template::new("").0, [Part::Text(String::new())]);
    }

    #[test]
    fn a_batch_has_one_place() {
        // @param words: those of a command.
        let words = |words: &[&str]| [words.iter().map(|&word| word.to_owned()).collect()];
        assert_eq!(templates(&words(&["ls"]), true).unwrap()[0].len(), 2);
        assert!(templates(&words(&["ls", "{}", "{/}"]), true).is_err() && templates(&words(&["{}"]), true).is_err());
        assert!(templates(&words(&["{}", "{/}"]), false).is_ok());
    }
}
