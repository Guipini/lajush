//! Runs of routine lines in a long output (a step that went well, as one of the tools in [`step`] prints it, or one line that repeats), folded into the first of them and a line that says how many more there were.
//! A line that names an error or a warning is never routine, and any other line goes through unchanged; `docs/mcp.md` ("What a reply shows") says why.

use memchr::{memchr, memmem};

/// Fewest lines a run holds for it to be folded.
const RUN: u64 = 8;

/// Longest line looked at; a longer one is never routine.
const LONGEST: usize = 1000;

/// What makes the lines of a run alike.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Kind {
    /// Each is the same line.
    #[default]
    Same,
    /// Each is a step that went well, as one tool prints it.
    Step(Tool),
    /// Each starts with a tick, and the first one tells its time: check lists in a text have none.
    Tick,
}

/// Whose step a line is. The tools that print one another's lines in between share a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    Apt,
    Cargo,
    Ctest,
    Dotnet,
    Git,
    Go,
    GoPackages,
    Gradle,
    Gtest,
    Jest,
    Maven,
    Ninja,
    Nextest,
    Npm,
    Pip,
    Pytest,
    RustTest,
    Tap,
    Unzip,
}

/// A line that stands for others: where it ends in the text shown, and how many lines it stands for.
pub(crate) type Fold = (usize, u64);

/// Folds the routine lines of a stream as it comes. The last run's lines stand in the text shown until there are enough to fold.
#[derive(Default)]
pub(crate) struct Folder {
    /// The line still coming.
    partial: Vec<u8>,
    /// Inside a line too long to be looked at.
    long: bool,
    /// Nothing is folded.
    off: bool,
    kind: Kind,
    /// Lines in the run.
    count: u64,
    /// Where the run's first line starts and ends in the text shown.
    first: (usize, usize),
}

impl Folder {
    /// @param on: whether to fold at all.
    pub(crate) fn new(on: bool) -> Self {
        Self { off: !on, ..Self::default() }
    }

    /// @param bytes: the next bytes of the stream. @param out: the text shown, only ever changed here. @param folds: the lines standing for others.
    pub(crate) fn feed(&mut self, mut bytes: &[u8], out: &mut Vec<u8>, folds: &mut Vec<Fold>) {
        if self.off {
            return out.extend_from_slice(bytes);
        }
        while !bytes.is_empty() {
            let end = memchr(b'\n', bytes).map(|i| i + 1);
            let (piece, rest) = bytes.split_at(end.unwrap_or(bytes.len()));
            bytes = rest;
            if self.long {
                out.extend_from_slice(piece);
                self.long = end.is_none();
            } else if self.partial.len() + piece.len() > LONGEST {
                self.close(out, folds);
                out.append(&mut self.partial);
                out.extend_from_slice(piece);
                self.long = end.is_none();
            } else if end.is_none() {
                self.partial.extend_from_slice(piece);
            } else if self.partial.is_empty() {
                self.line(piece, out, folds);
            } else {
                let mut line = std::mem::take(&mut self.partial);
                line.extend_from_slice(piece);
                self.line(&line, out, folds);
                line.clear();
                self.partial = line;
            }
        }
    }

    /// Ends the stream. @param out: the text shown. @param folds: the lines standing for others.
    pub(crate) fn end(&mut self, out: &mut Vec<u8>, folds: &mut Vec<Fold>) {
        self.close(out, folds);
        out.append(&mut self.partial);
    }

    /// @param line: a whole line, with its end. @param out: the text shown. @param folds: the lines standing for others.
    fn line(&mut self, line: &[u8], out: &mut Vec<u8>, folds: &mut Vec<Fold>) {
        let joins = self.count > 0
            && match self.kind {
                Kind::Same => out[self.first.0..self.first.1] == *line,
                Kind::Step(tool) => step(line) == Some(tool),
                Kind::Tick => tick(line).is_some(),
            };
        if !joins {
            self.close(out, folds);
            self.kind = match step(line) {
                Some(tool) => Kind::Step(tool),
                None if tick(line) == Some(true) => Kind::Tick,
                None => Kind::Same,
            };
            self.first = (out.len(), out.len() + line.len());
        }
        self.count += 1;
        if self.count < RUN {
            out.extend_from_slice(line);
        } else if self.count == RUN {
            out.truncate(self.first.1);
        }
    }

    /// Ends the run. @param out: the text shown. @param folds: the lines standing for others.
    fn close(&mut self, out: &mut Vec<u8>, folds: &mut Vec<Fold>) {
        if self.count >= RUN {
            let others = self.count - 1;
            let what = if self.kind == Kind::Same { "more of the same line" } else { "more lines like it" };
            out.extend_from_slice(format!("[... {others} {what} ...]\n").as_bytes());
            folds.push((out.len(), others));
        }
        self.count = 0;
    }
}

/// Whether `line` starts with a tick, and if so whether it ends with the time the step took (`12ms`, `(1.5 s)`). @param line: the line.
fn tick(line: &[u8]) -> Option<bool> {
    let line = line.trim_ascii();
    let ticks: [&[u8]; 3] = ["✓ ".as_bytes(), "✔ ".as_bytes(), "√ ".as_bytes()];
    if !ticks.iter().any(|t| line.starts_with(t)) || crate::output::issue(line).is_some() {
        return None;
    }
    let time = line.strip_suffix(b")").unwrap_or(line).strip_suffix(b"s");
    let time = time.map(|t| t.strip_suffix(b"m").unwrap_or(t).trim_ascii_end());
    Some(time.and_then(<[u8]>::last).is_some_and(u8::is_ascii_digit))
}

/// Whose step `line` is, when it is the line a tool prints for a step that went well. @param line: the line.
fn step(line: &[u8]) -> Option<Tool> {
    let line = line.trim_ascii();
    // @param words: what the line may start with.
    let starts = |words: &[&str]| words.iter().any(|w| line.starts_with(w.as_bytes()));
    // @param text: what the line may hold.
    let holds = |text: &str| memmem::find(line, text.as_bytes()).is_some();
    let tool = match line.first()? {
        b't' if starts(&["test "]) && (line.ends_with(b" ... ok") || holds(" ... ok <") || holds(" ... ok (")) => Tool::RustTest,
        b'A' | b'C' | b'D' | b'F' if starts(&CARGO) && version(line) => Tool::Cargo,
        b'C' | b'R' if starts(&["Collecting ", "Requirement already satisfied: "]) => Tool::Pip,
        b'D' | b'U' if starts(&["Downloading ", "Using cached "]) && (holds(".whl") || holds(".tar.gz")) => Tool::Pip,
        b'G' | b'H' if starts(&["Get:", "Hit:"]) && line[4..].first().is_some_and(u8::is_ascii_digit) => Tool::Apt,
        b'P' | b'S' | b'U' if starts(&APT) => Tool::Apt,
        b'P' if starts(&["PASS ["]) => Tool::Nextest,
        b'P' if starts(&["PASS "]) => Tool::Jest,
        b'P' if starts(&["Passed "]) && line.ends_with(b"s]") => Tool::Dotnet,
        b'=' if starts(&["=== RUN ", "=== PAUSE ", "=== CONT "]) => Tool::Go,
        b'-' if starts(&["--- PASS: "]) => Tool::Go,
        b'o' | b'?' if starts(&["ok  \t", "?   \t"]) => Tool::GoPackages,
        b'o' if starts(&["ok "]) && line[3..].first().is_some_and(u8::is_ascii_digit) && !holds(" # ") => Tool::Tap,
        b'[' if starts(&["[ RUN      ] ", "[       OK ] "]) => Tool::Gtest,
        b'[' if starts(&["[INFO] Downloading from ", "[INFO] Downloaded from "]) => Tool::Maven,
        b'[' if progress(line) => Tool::Ninja,
        b'>' if starts(&["> Task :"]) => Tool::Gradle,
        b'n' if starts(&["npm http fetch GET 2"]) => Tool::Npm,
        b'c' | b'd' if starts(&["create mode 1", "delete mode 1"]) => Tool::Git,
        b'c' | b'e' | b'i' if starts(&["creating: ", "extracting: ", "inflating: "]) => Tool::Unzip,
        b'0'..=b'9' if holds(" Test ") && holds("   Passed ") && line.ends_with(b" sec") => Tool::Ctest,
        b'S' if starts(&["Start "]) && holds(": ") => Tool::Ctest,
        _ if holds("::") && (line.ends_with(b" PASSED") || holds(" PASSED ") && line.ends_with(b"%]")) => Tool::Pytest,
        _ => return None,
    };
    crate::output::issue(line).is_none().then_some(tool)
}

/// What cargo prints before the name of a package and its version.
const CARGO: [&str; 8] = ["Adding ", "Checking ", "Compiling ", "Documenting ", "Downloaded ", "Downloading ", "Fresh ", "Dirty "];

/// What apt and dpkg print for each package.
const APT: [&str; 4] = ["Preparing to unpack ", "Selecting previously unselected package ", "Setting up ", "Unpacking "];

/// Whether a cargo line's second name is a version (` v1.2.3`). @param line: the line.
fn version(line: &[u8]) -> bool {
    line.split(|&b| b == b' ').nth(2).is_some_and(|v| v.first() == Some(&b'v') && v.get(1).is_some_and(u8::is_ascii_digit))
}

/// Whether a line starts with how far a build is: `[12/345] ` or `[ 45%] `. @param line: the line.
fn progress(line: &[u8]) -> bool {
    let Some(end) = memchr(b']', &line[..line.len().min(16)]) else { return false };
    let inside = line[1..end].trim_ascii();
    // @param digits: what should be a number.
    let number = |digits: &[u8]| !digits.is_empty() && digits.iter().all(u8::is_ascii_digit);
    match inside.strip_suffix(b"%") {
        Some(share) => number(share),
        None => memchr(b'/', inside).is_some_and(|i| number(&inside[..i]) && number(&inside[i + 1..])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text shown, and the lines each fold stands for. @param text: the stream. @param size: the length of the pieces it comes in.
    fn folded(text: &str, size: usize) -> (String, Vec<u64>) {
        let (mut folder, mut out, mut folds) = (Folder::default(), Vec::new(), Vec::new());
        for piece in text.as_bytes().chunks(size) {
            folder.feed(piece, &mut out, &mut folds);
        }
        folder.end(&mut out, &mut folds);
        for &(end, _) in &folds {
            assert!(out[..end].ends_with(b" ...]\n"), "a fold ends at {end}");
        }
        (String::from_utf8(out).unwrap(), folds.into_iter().map(|(_, n)| n).collect())
    }

    #[test]
    fn a_run_of_steps_that_went_well_is_one_line_and_a_count() {
        let mut text = String::from("running 300 tests\n");
        for i in 0..300 {
            text.push_str(&if i == 150 { "test a::t150 ... FAILED\n".to_owned() } else { format!("test a::t{i} ... ok\n") });
        }
        text.push_str("\nfailures:\n    a::t150\n\ntest result: FAILED. 299 passed; 1 failed");
        let want = "running 300 tests\ntest a::t0 ... ok\n[... 149 more lines like it ...]\ntest a::t150 ... FAILED\n\
                    test a::t151 ... ok\n[... 148 more lines like it ...]\n\nfailures:\n    a::t150\n\n\
                    test result: FAILED. 299 passed; 1 failed";
        for size in [1, 7, 100, 100_000] {
            assert_eq!(folded(&text, size), (want.to_owned(), vec![149, 148]), "in pieces of {size}");
        }
    }

    #[test]
    fn a_short_run_and_ordinary_lines_stay_as_they_are() {
        let seven: String = (0..7).map(|i| format!("test t{i} ... ok\n")).collect();
        let listing: String = (0..500).map(|i| format!("-rw-r--r-- 1 root root {i} Dec 22 10:00 file{i}.rs\n")).collect();
        let code = "    }\n}\n\nfn a() {\n    // ✓ done\n    let ok = 1;\n}\n".repeat(50);
        let found: String = (0..500).map(|i| format!("src/a.rs:{i}:    test(ok)\n")).collect();
        let checks: String = (0..50).map(|i| format!("✓ feature {i}\n")).collect();
        let long = format!("test {} ... ok\n", "x".repeat(1000)).repeat(20);
        let numbers: String = (0..500).map(|i| format!("{i}\n")).collect();
        for text in [seven, listing, code, found, checks, long, numbers, "no end".into(), String::new()] {
            for size in [3, 1 << 20] {
                assert_eq!(folded(&text, size), (text.clone(), vec![]));
            }
        }
    }

    #[test]
    fn one_line_many_times_is_counted() {
        assert_eq!(folded(&"retrying\n".repeat(1000), 64), ("retrying\n[... 999 more of the same line ...]\n".into(), vec![999]));
        assert_eq!(folded(&"\n".repeat(8), 3), ("\n[... 7 more of the same line ...]\n".into(), vec![7]));
        let seven = "retrying\n".repeat(7);
        assert_eq!(folded(&format!("{seven}retrying"), 64).0, format!("{seven}retrying"));
    }

    #[test]
    fn every_tool_named_is_known_by_its_lines() {
        let cases: [(&str, Tool); 34] = [
            ("test a::b ... ok", Tool::RustTest),
            ("test a::b ... ok <0.001s>", Tool::RustTest),
            ("   Compiling serde v1.0.200", Tool::Cargo),
            ("    Checking serde v1.0.200 (/work/serde)", Tool::Cargo),
            ("  Downloaded serde v1.0.200", Tool::Cargo),
            ("Collecting requests", Tool::Pip),
            ("  Downloading requests-2.31.0-py3-none-any.whl (62 kB)", Tool::Pip),
            ("Requirement already satisfied: idna in /usr/lib", Tool::Pip),
            ("Get:12 http://deb.debian.org/debian bookworm/main amd64 libc6", Tool::Apt),
            ("Unpacking libfoo (1.2) ...", Tool::Apt),
            ("Setting up libfoo (1.2) ...", Tool::Apt),
            ("        PASS [   0.004s] crate tests::a", Tool::Nextest),
            ("PASS src/a.test.js", Tool::Jest),
            ("  Passed Tests.A.B [1 ms]", Tool::Dotnet),
            ("=== RUN   TestA", Tool::Go),
            ("--- PASS: TestA (0.00s)", Tool::Go),
            ("    --- PASS: TestA/sub (0.00s)", Tool::Go),
            ("ok  \texample.com/a\t0.012s", Tool::GoPackages),
            ("?   \texample.com/b\t[no test files]", Tool::GoPackages),
            ("ok 12 - adds", Tool::Tap),
            ("[ RUN      ] A.B", Tool::Gtest),
            ("[       OK ] A.B (0 ms)", Tool::Gtest),
            ("[INFO] Downloading from central: https://repo/x.pom", Tool::Maven),
            ("[12/345] Building CXX object a.cc.o", Tool::Ninja),
            ("[ 45%] Building C object a.c.o", Tool::Ninja),
            ("> Task :app:compileJava UP-TO-DATE", Tool::Gradle),
            ("npm http fetch GET 200 https://registry.npmjs.org/a 12ms", Tool::Npm),
            (" create mode 100644 src/a.rs", Tool::Git),
            ("  inflating: a/b.txt", Tool::Unzip),
            (" 1/10 Test  #1: a ................   Passed    0.01 sec", Tool::Ctest),
            ("      Start  2: b", Tool::Ctest),
            ("tests/test_a.py::test_b PASSED                    [  3%]", Tool::Pytest),
            ("tests/test_a.py::test_b PASSED", Tool::Pytest),
            ("test output::error::kept ... ok", Tool::RustTest),
        ];
        for (line, tool) in cases {
            assert_eq!(step(line.as_bytes()), Some(tool), "{line}");
        }
        for line in [
            "test a::b ... FAILED",
            "test a::b ... ignored",
            "test result: ok. 3 passed; 0 failed",
            "--- FAIL: TestA (0.00s)",
            "not ok 12 - adds",
            "ok 12 - adds # TODO later",
            "[  FAILED  ] A.B (0 ms)",
            "> Task :app:compileJava FAILED",
            "tests/test_a.py::test_b FAILED                    [  3%]",
            "Compiling the list of names",
            "[1, 2, 3]",
            "[12/abc] x",
            "PASSED",
            "",
        ] {
            assert_eq!(step(line.as_bytes()), None, "{line}");
        }
    }

    #[test]
    fn ticks_are_steps_once_one_tells_its_time() {
        let times = ["✓ a (2 ms)", "  ✓ src/a.test.ts (12 tests) 45ms", "✔ a (1.234ms)", "√ a 2s"];
        assert!(times.iter().all(|t| tick(t.as_bytes()) == Some(true)));
        assert_eq!((tick("✓ passes".as_bytes()), tick(b"passes 2ms"), tick("✓ error: 2ms".as_bytes())), (Some(false), None, None));
        let text: String = (0..20).map(|i| if i % 5 == 0 { format!("  ✓ t{i} (3 ms)\n") } else { format!("  ✓ t{i}\n") }).collect();
        assert_eq!(folded(&text, 9), ("  ✓ t0 (3 ms)\n[... 19 more lines like it ...]\n".into(), vec![19]));
    }
}
