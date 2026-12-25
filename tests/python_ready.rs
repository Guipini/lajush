//! What a Python command gives from a waiting python.exe and from one started for it, byte for byte.
#![cfg(windows)]

use std::io::{BufRead, BufReader, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::ptr::null_mut;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const LIMIT: Duration = Duration::from_secs(60);

/// The python.exe that `LAJUSH_TEST_PYTHON` names, which must be a Python 3.12, or else the one on the PATH; none, with a message,
/// where there is no Python 3.12.
fn python() -> Option<PathBuf> {
    let named = std::env::var_os("LAJUSH_TEST_PYTHON").map(PathBuf::from);
    let program = named.clone().unwrap_or_else(|| "python".into());
    let asked =
        Command::new(program).args(["-c", "import sys; print(sys.version_info[:2] == (3, 12), sys._base_executable, sep='\\n')"]).output();
    let text = asked.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let mut lines = text.lines();
    if lines.next() == Some("True") {
        return named.or_else(|| lines.next().map(PathBuf::from));
    }
    assert!(named.is_none(), "LAJUSH_TEST_PYTHON is no Python 3.12: {named:?}");
    eprintln!("skipped: no Python 3.12 on the PATH");
    None
}

struct Scratch(PathBuf);

impl Scratch {
    /// @param name: the test's.
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("lajush_python_{name}_{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    /// Makes a folder anew with these files. @param name: the folder. @param files: names and contents.
    fn folder(&self, name: &str, files: &[(&str, &[u8])]) -> PathBuf {
        let folder = self.0.join(name);
        let _ = std::fs::remove_dir_all(&folder);
        for (name, content) in files {
            let path = folder.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Server {
    child: Child,
    stdin: ChildStdin,
    replies: Receiver<Value>,
    log: PathBuf,
    next: u64,
}

impl Server {
    /// @param python: the program that waits. @param count: how many of it. @param log: the file that counts.
    /// @param vars: more variables.
    fn start(python: &Path, count: usize, log: PathBuf, vars: &[(&str, &str)]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_lajush"));
        command.arg("mcp").env("LAJUSH_PYTHON_READY", python).env("LAJUSH_PYTHON_READY_COUNT", count.to_string());
        command.env("LAJUSH_PYTHON_READY_LOG", &log).env_remove("PYTHONUTF8").envs(vars.iter().copied());
        let path = format!("{};{}", python.parent().unwrap().display(), std::env::var("PATH").unwrap());
        let mut child = command.env("PATH", path).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let (tell, replies) = channel();
        std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                let _ = tell.send(serde_json::from_str(&line).unwrap());
            }
        });
        let mut server = Self { stdin: child.stdin.take().unwrap(), child, replies, log, next: 0 };
        let about = json!({"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}});
        let id = server.send("initialize", about);
        server.reply(id);
        server
    }

    /// @param method: the request. @param params: its parameters.
    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        writeln!(self.stdin, "{}", json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params})).unwrap();
        self.next
    }

    /// @param id: the request.
    fn reply(&self, id: u64) -> Value {
        loop {
            let reply = self.replies.recv_timeout(LIMIT).expect("a reply");
            if reply["id"] == json!(id) {
                return reply;
            }
        }
    }

    /// What the last process that was handed a command ended with.
    fn last_code(&self) -> u32 {
        let end = Instant::now() + LIMIT;
        loop {
            let log = std::fs::read_to_string(&self.log).unwrap();
            let codes: Vec<_> = log.lines().filter_map(|line| line.strip_prefix("ended ")).collect();
            if codes.len() == self.counted("handed over") {
                return codes.last().expect("a code").parse().unwrap();
            }
            assert!(Instant::now() < end, "no code was noted: {log}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Runs a command and returns the text of the reply. @param command: the command. @param cwd: where.
    /// @param timeout: after how many milliseconds it is stopped.
    fn run(&mut self, command: &str, cwd: &Path, timeout: u64) -> String {
        let arguments = json!({"command": command, "cwd": cwd.to_str().unwrap(), "timeout_ms": timeout});
        let id = self.send("tools/call", json!({"name": "run", "arguments": arguments}));
        self.reply(id)["result"]["content"][0]["text"].as_str().unwrap().to_owned()
    }

    /// How many lines of the log are this. @param what: the line.
    fn counted(&self, what: &str) -> usize {
        std::fs::read_to_string(&self.log).unwrap_or_default().lines().filter(|line| *line == what).count()
    }

    /// Waits until this many processes wait. @param count: how many.
    fn wait_until_ready(&self, count: usize) {
        let end = Instant::now() + LIMIT;
        while self.counted("waiting") < self.counted("handed over") + count {
            assert!(Instant::now() < end, "nothing waits: {:?}", std::fs::read_to_string(&self.log));
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A script or module and how it is run.
struct Case {
    name: &'static str,
    files: Vec<(&'static str, Vec<u8>)>,
    command: String,
    /// Whether a waiting process must run it; otherwise it must be started as usual.
    waits: bool,
}

/// @param name: the case. @param command: the command. @param files: the files it needs.
fn case(name: &'static str, command: &str, files: &[(&'static str, &str)]) -> Case {
    let files = files.iter().map(|(name, text)| (*name, text.as_bytes().to_vec())).collect();
    Case { name, files, command: command.to_owned(), waits: true }
}

/// Everything a program can see of how it was started.
const DUMP: &str = r#"
import sys
print(list(sys.modules))
print(sorted(k for k in sys.path_importer_cache if sys.path_importer_cache[k] is None))
main = sys.modules['__main__']
print([(k, str(v)[:200]) for k, v in vars(main).items() if k not in ('main', '__builtins__')], type(main.__builtins__))
import os, io, subprocess, locale
print(sys.argv, sys.orig_argv, sys.path, sys.flags, sys._xoptions, sys.warnoptions, sys.executable, sys._base_executable)
print(sys.prefix, sys.exec_prefix, os.getcwd(), sys.getrecursionlimit(), locale.getencoding(), sys.dont_write_bytecode)
depth, frame = 0, sys._getframe()
while frame:
    depth, frame = depth + 1, frame.f_back
print(depth, sys.excepthook is sys.__excepthook__, sys.meta_path, len(sys.path_hooks))
for s in (sys.stdin, sys.stdout, sys.stderr, sys.__stdin__, sys.__stdout__, sys.__stderr__):
    b = s.buffer
    raw = getattr(b, 'raw', b)
    print(s.name, s.mode, s.encoding, s.errors, s.line_buffering, s.write_through, s.newlines, s.isatty(), type(b), type(raw), raw.name, raw.mode, raw.closefd, raw._blksize, os.fstat(s.fileno()).st_mode, os.get_inheritable(s.fileno()))
mine = lambda k: k.upper() not in ('LAJUSH_PYTHON_READY_COUNT', 'PROMPT')
print([(k, v) for k, v in os.environ.items() if mine(k)])
import nt
print([(k, v) for k, v in nt.environ.items() if mine(k)])
sys.stdout.flush()
print([l for l in subprocess.run('cmd /d /c set', stdout=subprocess.PIPE).stdout.decode('oem').splitlines() if mine(l.split('=')[0])])
import atexit, threading, signal, gc
print(threading.active_count(), threading.current_thread() is threading.main_thread(), signal.getsignal(signal.SIGINT), gc.get_threshold())
"#;

/// What msvcrt.dll holds for each stream, and the number it gives the next file.
const OLD_LIBRARY: &str = r#"
import ctypes, msvcrt, os
old, k = ctypes.CDLL('msvcrt'), ctypes.WinDLL('kernel32')
old._get_osfhandle.restype = k.GetStdHandle.restype = ctypes.c_ssize_t
for fd in range(3):
    print(old._get_osfhandle(fd) == msvcrt.get_osfhandle(fd) == k.GetStdHandle(-10 - fd), old._isatty(fd), hex(old._setmode(fd, 0x8000)))
print(old._open(b'x.py', 0))
"#;

/// Prints through msvcrt.dll with many files open, and says which of them it reached.
const STRAY: &str = r#"
import ctypes, os
files = [open(f'f{n}', 'wb') for n in range(60)]
for n in range(3): ctypes.cdll.msvcrt.printf(b'STRAY\n')
ctypes.cdll.msvcrt.fflush(None)
for file in files: file.close()
print([n for n in range(60) if os.path.getsize(f'f{n}')])
"#;

const DEEP: &str = "import sys\ndef a(): b()\ndef b(): c()\ndef c():\n    raise ValueError('deep é')\nprint('before')\na()\n";

/// A zip archive of one stored file. @param name: the file. @param text: what it holds.
fn zip(name: &str, text: &[u8]) -> Vec<u8> {
    let mut crc = !0u32;
    for byte in text {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    let (size, names) = ((text.len() as u32).to_le_bytes(), (name.len() as u16).to_le_bytes());
    let about = [[20u8, 0, 0, 0, 0, 0, 0, 0, 33, 0].as_slice(), &(!crc).to_le_bytes(), &size, &size, &names, &[0, 0]].concat();
    let local = [b"PK\x03\x04", about.as_slice(), name.as_bytes(), text].concat();
    let entry = [b"PK\x01\x02\x14\x00", about.as_slice(), &[0; 14], name.as_bytes()].concat();
    let (length, at) = ((entry.len() as u32).to_le_bytes(), (local.len() as u32).to_le_bytes());
    [local.as_slice(), &entry, b"PK\x05\x06\0\0\0\0\x01\0\x01\0", &length, &at, &[0, 0]].concat()
}

fn cases() -> Vec<Case> {
    let mut all = vec![
        case("dump of a script", "python x.py a 'b c' '' 'q\"t\\' é", &[("x.py", DUMP)]),
        case("dump from a pipe", "echo in | python x.py | cat", &[("x.py", DUMP)]),
        case("dump of a relative script in a folder", "python ./sub/../sub/x.py", &[("sub/x.py", DUMP)]),
        case("dump of a script without an ending", "python x", &[("x", DUMP)]),
        case("dump of a module", "python -m x a b", &[("x.py", DUMP)]),
        case("dump of a package", "python -m p.q a", &[("p/__init__.py", "print(__name__)"), ("p/q.py", DUMP)]),
        case("dump of a folder", "python sub a", &[("sub/__main__.py", DUMP)]),
        case("dump of -c", &format!("python -c '{}' a -b", DUMP.replace('\'', "'\\''")), &[]),
        case("dump of stdin", "python - a b < x.py", &[("x.py", DUMP)]),
        case("dump of stdin without a dash", "cat x.py | python", &[("x.py", DUMP)]),
        case(
            "streams to the null device",
            "python x.py > /dev/null; cat y",
            &[("x.py", "import sys\nopen('y','w').write(repr((sys.stdout.isatty(), sys.stdout.line_buffering, sys.stdin.isatty())))")],
        ),
        case(
            "printing through msvcrt.dll",
            "python x.py; python x.py > f; cat f",
            &[("x.py", "import ctypes\nm = ctypes.cdll.msvcrt\nprint(m.printf(b'answer %d\\n', 42), m.fflush(None))\n")],
        ),
        case(
            "reading through msvcrt.dll",
            "printf 'hi\\r\\nyou' | python x.py; python x.py < in",
            &[
                ("x.py", "import ctypes\nb = ctypes.create_string_buffer(9)\nprint(ctypes.cdll.msvcrt._read(0, b, 9), b.raw)\n"),
                ("in", "ab\r\nc"),
            ],
        ),
        case(
            "a program started through msvcrt.dll",
            "echo in | python x.py",
            &[("x.py", "import ctypes\nprint(ctypes.cdll.msvcrt.system(b'echo out & echo err>&2 & more'))\n")],
        ),
        case("the streams of msvcrt.dll", "python x.py > o < x.py; cat o", &[("x.py", OLD_LIBRARY)]),
        case("output through msvcrt.dll beside 60 open files", "python x.py", &[("x.py", STRAY)]),
        case(
            "variables of msvcrt.dll",
            "export NEW=1 PATH=\"$PATH;C:/x\"; unset PUBLIC; python x.py",
            &[(
                "x.py",
                "import ctypes\nfor m in (ctypes.cdll.msvcrt, ctypes.cdll.ucrtbase):\n    m.getenv.restype = ctypes.c_char_p\n    m._wgetenv.restype = ctypes.c_wchar_p\n    for name in ('NEW', 'PATH', 'PUBLIC', 'PYTHONPATH', 'TEMP'): print(m.getenv(name.encode()), m._wgetenv(name))\n",
            )],
        ),
        case(
            "ctypes as new",
            "python x.py",
            &[(
                "x.py",
                "import _ctypes, sys\nprint(vars(_ctypes))\nimport ctypes\nprint(ctypes.cdll, ctypes._pointer_type_cache, list(sys.modules))\nf = ctypes.CFUNCTYPE(int, int)(lambda n: n + 1)\nprint(f(4), ctypes.get_errno())\n",
            )],
        ),
        case("the word encoding in the first line", "python x.py", &[("x.py", "import sys; print(sys.stdout.encoding) # coding\n")]),
        case("an encoding named too late", "python x.py", &[("x.py", "x = 1\n# coding: latin-1\nprint(ascii('é'))\n")]),
        case("a json.py beside the script", "python x.py", &[("x.py", "import json; print(json.mine)"), ("json.py", "mine = 1")]),
        case("types.py beside a module", "python -m x", &[("x.py", "print(1)"), ("types.py", "print('mine')")]),
        case(
            "a runpy.py and an atexit.py beside",
            "python x.py",
            &[("x.py", "import runpy, atexit; print(runpy, atexit)"), ("runpy.py", ""), ("atexit.py", "")],
        ),
        case("a syntax error", "python x.py", &[("x.py", "print(1)\nif x\n  y\n")]),
        case("a syntax error in the last line", "python x.py", &[("x.py", "print(1)\nx = (1,")]),
        case("an unfinished string", "python x.py", &[("x.py", "x = 'abc\ny = 1\n")]),
        case("an unfinished long string", "python x.py", &[("x.py", "x = 1\ny = '''abc\n\n")]),
        case("wrong indentation", "python x.py", &[("x.py", "if 1:\n    x = 1\n  y = 2\n")]),
        case("tabs and spaces", "python x.py", &[("x.py", "if 1:\n        x = 1\n\ty = 2\n")]),
        case("return outside a function", "python x.py", &[("x.py", "x = 1\nreturn 'é'\n")]),
        case("a syntax error in -c", "python -c 'print(1' a", &[]),
        case("a syntax error on stdin", "python < x.py", &[("x.py", "print(1)\nif x\n  y\n")]),
        case("a syntax warning", "python x.py", &[("x.py", "print('\\d', 1 is 1)\n")]),
        case(
            "a byte order mark and carriage returns",
            "python x.py",
            &[("x.py", "\u{feff}print(1)\r\nx = '''a\r\nb'''\r\nprint(repr(x))\r\n1/0")],
        ),
        case("an error three calls deep", "python x.py", &[("x.py", DEEP)]),
        case("an error in one stream with the output", "python x.py 2>&1", &[("x.py", DEEP)]),
        case("an error in -c in one stream", "python -c 'print(1); 1/0' 2>&1", &[]),
        case("an error on stdin in one stream", "python 2>&1 < x.py", &[("x.py", DEEP)]),
        case("an error in a module", "python -m x 2>&1", &[("x.py", DEEP)]),
        case("an error in a folder", "python sub", &[("sub/__main__.py", DEEP)]),
        case("a folder without __main__", "python sub", &[("sub/x.py", "")]),
        case("a module that is not there", "python -m no_such_module", &[]),
        case(
            "attribute, stop and exit errors",
            "for e in AttributeError StopIteration GeneratorExit IndexError KeyError RecursionError; do python x.py $e; done",
            &[("x.py", "import sys\nraise getattr(__builtins__, sys.argv[1])('run')\n")],
        ),
        case(
            "recursion without an end",
            "python x.py",
            &[("x.py", "n = 0\ndef f():\n    global n\n    n += 1\n    f()\ntry:\n    f()\nexcept RecursionError:\n    print(n)\nf()\n")],
        ),
        case(
            "causes, notes and groups",
            "python x.py",
            &[(
                "x.py",
                "try:\n    1/0\nexcept Exception as e:\n    e.add_note('n')\n    raise ExceptionGroup('g', [e, KeyError(1)]) from e\n",
            )],
        ),
        case(
            "a hook for errors",
            "python x.py",
            &[(
                "x.py",
                "import sys, traceback\ndef hook(t, v, tb):\n    print(t, v, traceback.extract_tb(tb), sys.last_traceback is tb, __file__)\nsys.excepthook = hook\n1/0\n",
            )],
        ),
        case("a hook that fails", "python x.py", &[("x.py", "import sys\ndef hook(*a): 1/0\nsys.excepthook = hook\n{}[1]\n")]),
        case(
            "a warning about the caller",
            "python x.py",
            &[("x.py", "import warnings\nfor n in range(1, 5): warnings.warn(str(n), stacklevel=n)\n")],
        ),
        case(
            "the end of a script",
            "python x.py",
            &[(
                "x.py",
                "import atexit, threading, time\natexit.register(lambda: print('bye', '__file__' in globals()))\nthreading.Thread(target=lambda: (time.sleep(.2), print('thread', '__file__' in globals()))).start()\nprint('main')\n",
            )],
        ),
        case(
            "the end of a script by exit",
            "python x.py",
            &[("x.py", "import atexit, sys\natexit.register(lambda: print('bye', '__file__' in globals()))\nsys.exit(4)\n")],
        ),
        case(
            "the end of a script by an error",
            "python x.py",
            &[("x.py", "import atexit, sys\natexit.register(lambda: print('bye', '__file__' in globals()))\n1/0\n")],
        ),
        case("an error in atexit", "python x.py", &[("x.py", "import atexit\n@atexit.register\ndef f(): 1/0\n")]),
        case(
            "input from a pipe",
            "printf 'one\\r\\ntwo\\n' | python x.py",
            &[("x.py", "import sys\nprint(repr(input('? ')), repr(sys.stdin.read()), sys.stdin.newlines)\n")],
        ),
        case("input that is not there", "python x.py", &[("x.py", "input('? ')\n")]),
        case("input after a script on stdin", "python - < x.py", &[("x.py", "import sys\nprint(repr(sys.stdin.read()))\n")]),
        case(
            "the rest of the input goes to the next",
            "{ python x.py; cat; } < in",
            &[("x.py", "import os\nprint(os.read(0, 3))\n"), ("in", "abcdef")],
        ),
        case(
            "five megabytes",
            "python x.py | sha256sum",
            &[("x.py", "import sys\nfor i in range(5 * 1024): sys.stdout.write(('%06d' % i + 'x' * 1017 + '\\n'))\n")],
        ),
        case(
            "bytes and line ends",
            "python x.py",
            &[(
                "x.py",
                "import sys\nsys.stdout.write('a\\nb\\r\\n'); sys.stdout.flush(); sys.stdout.buffer.write(b'\\x00\\x1a\\xff\\n')\n",
            )],
        ),
        case("a reader that leaves", "python x.py | head -1", &[("x.py", "for i in range(200000): print(i)\n")]),
        case("a closed output", "python x.py", &[("x.py", "import sys\nsys.stdout.close()\n")]),
        case(
            "text that is not ASCII",
            "python x.py 'ação €' 日本",
            &[("x.py", "import sys\nprint('ação', '€', ascii(sys.argv))\nprint('ação', file=sys.stderr)\n")],
        ),
        case("text that cannot be written", "python x.py", &[("x.py", "print('日本')\n")]),
        case("a surrogate on stderr", "python -c 'import sys; print(chr(0xd800), \"日\", file=sys.stderr)'", &[]),
        case(
            "children that print",
            "echo in | python x.py",
            &[(
                "x.py",
                "import subprocess, sys, os\nprint('first', flush=True)\nprint(subprocess.call([sys.executable, '-c', 'import sys; print(sys.stdin.read()); print(2, file=sys.stderr); sys.exit(3)']))\nsys.stdout.flush()\nos.system('echo from cmd')\n",
            )],
        ),
        case(
            "multiprocessing",
            "python x.py",
            &[(
                "x.py",
                "import multiprocessing as m, os\ndef f(n): return n * n\nif __name__ == '__main__':\n    with m.Pool(2) as p: print(p.map(f, range(5)))\n    q = m.Process(target=print, args=('child',)); q.start(); q.join(); print(q.exitcode)\n",
            )],
        ),
        case(
            "multiprocessing in a module",
            "python -m x",
            &[(
                "x.py",
                "import multiprocessing as m\ndef f(n): return n * n\nif __name__ == '__main__':\n    with m.Pool(2) as p: print(p.map(f, range(5)))\n",
            )],
        ),
        case(
            "asyncio and signals",
            "python x.py",
            &[(
                "x.py",
                "import asyncio, signal\nasync def f():\n    p = await asyncio.create_subprocess_exec('cmd', '/c', 'echo hi')\n    return await p.wait()\nprint(asyncio.run(f()))\nsignal.raise_signal(signal.SIGTERM)\n",
            )],
        ),
        case(
            "pickle, dataclass and inspect of the script",
            "python x.py",
            &[(
                "x.py",
                "import pickle, dataclasses, inspect\n@dataclasses.dataclass\nclass P:\n    a: int\nprint(pickle.dumps(P(1)), inspect.getsource(P), len(inspect.stack()))\n",
            )],
        ),
        case(
            "the environment",
            "A=1 Mixed=x PATH=\"$PATH;C:/x\" python x.py",
            &[(
                "x.py",
                "import os, subprocess\nprint(os.environ['A'], os.environ['MIXED'], os.environ['PATH'][-5:], flush=True)\nos.environ['NEW'] = '2'; del os.environ['A']\nsubprocess.call('cmd /d /c \"echo %A% %NEW% & set mixed\"')\n",
            )],
        ),
        case(
            "a variable that is gone",
            "unset USERNAME; python x.py",
            &[("x.py", "import os\nprint(os.environ.get('USERNAME'), os.getenv('OS'))\n")],
        ),
        case("a crash", "python x.py", &[("x.py", "import ctypes\nprint('before', flush=True)\nctypes.string_at(0)\n")]),
        case("os._exit and abort", "python -c 'import os; print(1); os._exit(9)'; echo $?; python -c 'import os; os.abort()'", &[]),
        case(
            "the standard library's programs",
            "echo '{\"a\":1}' | python -m json.tool; python -m base64 -e x.py; python -m py_compile x.py; python -m zipfile -h",
            &[("x.py", "print(1)\n")],
        ),
        case(
            "unittest",
            "python -m unittest -q x 2>&1 | grep -v Ran",
            &[("x.py", "import unittest\nclass T(unittest.TestCase):\n    def test_a(self): self.assertEqual(1, 2)\n")],
        ),
        case(
            "a command in the background",
            "python x.py > o & wait $!; echo $?; cat o",
            &[("x.py", "import sys\nprint(1)\nsys.exit(5)\n")],
        ),
    ];
    all.push(case(
        "files among the user's own, as Python and as others see them",
        "python x.py; python x.py; ls \"$LOCALAPPDATA/lajush_python_test\"; python y.py",
        &[
            (
                "x.py",
                "import os\nd = os.path.join(os.environ['LOCALAPPDATA'], 'lajush_python_test')\nos.makedirs(d, exist_ok=True)\nwith open(os.path.join(d, 'f'), 'a') as f: f.write('x')\nprint(os.path.realpath(f.name), os.path.getsize(f.name), os.listdir(d))\n",
            ),
            (
                "y.py",
                "import os\nd = os.path.join(os.environ['LOCALAPPDATA'], 'lajush_python_test')\nos.remove(os.path.join(d, 'f'))\nos.rmdir(d)\nprint(os.path.exists(d))\n",
            ),
        ],
    ));
    all.push(case("where packages are looked for", "python -m site; python -m sysconfig | grep -v Platform", &[]));
    let mut archive = case("dump of a zip", "python x.zip a", &[]);
    archive.files.push(("x.zip", zip("__main__.py", DUMP.as_bytes())));
    all.push(archive);
    for (name, code) in [
        ("exit with nothing", "None"),
        ("exit with a number", "7"),
        ("exit with a text", "'text é'"),
        ("exit with a wide number", "3221225477"),
        ("exit with -1", "-1"),
        ("exit with too much", "2**40"),
        ("exit with a tuple", "(1, 2)"),
    ] {
        let mut exit = case(name, "python x.py; echo $?; python -m x; echo $?; python - < x.py; echo $?; python -c \"$(cat x.py)\"", &[]);
        exit.files.push(("x.py", format!("import sys\nprint('out')\nsys.exit({code})\n").into_bytes()));
        all.push(exit);
    }
    for (name, command) in [
        ("interrupted script", "python x.py"),
        ("interrupted module", "python -m x"),
        ("interrupted stdin", "python - < x.py"),
        ("interrupted -c", "python -c 'raise KeyboardInterrupt'"),
    ] {
        all.push(case(name, command, &[("x.py", "def f(): raise KeyboardInterrupt\nf()\n")]));
    }
    let mut usual = vec![
        case("an option", "python -u x.py", &[("x.py", DUMP)]),
        case("another option before -c", "python -I -c 'print(1)'", &[]),
        case("the version", "python -V", &[]),
        case("a variable for Python", "PYTHONUTF8=1 python x.py", &[("x.py", "print('日本')\n")]),
        case("a time zone", "TZ=EST5EDT python x.py", &[("x.py", "import time\nprint(time.tzname, time.timezone)\n")]),
        case("an empty variable", "NOTHING= python x.py", &[("x.py", "import os\nprint(repr(os.environ.get('NOTHING')))\n")]),
        case("a script that is not there", "python no.py", &[]),
        case("another encoding", "python x.py", &[("x.py", "# coding: latin-1\nprint(ascii('é'))\n")]),
        case("another encoding after a mark", "python x.py", &[("x.py", "\u{feff}\r\n# vim: set fileencoding=latin-1 :\r\nprint(1)\r\n")]),
        case("-c without code", "python -c", &[]),
        case("a script from the null device", "python < /dev/null", &[]),
    ];
    let mut wrong = case("bytes that are not text", "python x.py", &[]);
    wrong.files.push(("x.py", b"print(1)\nx = '\xe9'\n".to_vec()));
    usual.push(wrong);
    usual.iter_mut().for_each(|case| case.waits = false);
    all.extend(usual);
    all
}

/// The text with `0x…` addresses left out, which differ from run to run. @param text: the text.
fn without_addresses(text: &str) -> String {
    let mut parts = text.split("0x0");
    let first = parts.next().unwrap_or_default().to_owned();
    parts.fold(first, |all, part| all + "0x" + part.trim_start_matches(|c: char| c.is_ascii_hexdigit()))
}

/// The lines that differ, each from a little before its first difference. @param new: one text. @param waiting: the other.
fn differences(new: &str, waiting: &str) -> String {
    let (mut new, mut waiting) = (new.lines(), waiting.lines());
    let mut all = String::new();
    loop {
        let (a, b) = match (new.next(), waiting.next()) {
            (None, None) => return all,
            (a, b) => (a.unwrap_or("(nothing)"), b.unwrap_or("(nothing)")),
        };
        if a != b {
            let same = a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b).count().saturating_sub(60);
            // @param text: a line.
            let part = |text: &str| text.chars().skip(same).take(300).collect::<String>();
            all += &format!("  new:     {}\n  waiting: {}\n", part(a), part(b));
        }
    }
}

/// What a case leaves: standard output, error output and exit code. @param server: runs it. @param scratch: where.
/// @param case: the case.
fn answer(server: &mut Server, scratch: &Scratch, case: &Case) -> [String; 3] {
    let files: Vec<_> = case.files.iter().map(|(name, content)| (*name, content.as_slice())).collect();
    let folder = scratch.folder("place", &files);
    let reply = server.run(&format!("{{ {}\n}} > ../out 2> ../err; echo $? > ../code", case.command), &folder, 60_000);
    ["out", "err", "code"].map(|name| {
        let bytes = std::fs::read(scratch.0.join(name)).unwrap_or_else(|e| panic!("{}: {e}: {reply}", case.name));
        without_addresses(&bytes.escape_ascii().to_string().replace("\\n", "\n"))
    })
}

#[test]
fn a_waiting_python_gives_what_a_new_one_gives() {
    let Some(python) = python() else { return };
    let scratch = Scratch::new("table");
    let mut usual = Server::start(&python, 0, scratch.0.join("log"), &[]);
    let mut waiting = Server::start(&python, 2, scratch.0.join("log"), &[]);
    let only = std::env::var("ONLY").unwrap_or_default();
    let mut different = Vec::new();
    let mut compared = 0;
    for case in cases().iter().filter(|case| case.name.contains(&only)) {
        let expected = answer(&mut usual, &scratch, case);
        waiting.wait_until_ready(2);
        let before = waiting.counted("handed over");
        let given = answer(&mut waiting, &scratch, case);
        let handed_over = waiting.counted("handed over") > before;
        let same = expected == given;
        println!("{:<45} {} {}", case.name, if same { "same" } else { "DIFFERENT" }, if handed_over { "waiting" } else { "started" });
        if !same || handed_over != case.waits {
            different.push(format!(
                "== {} (handed over: {handed_over})\n{}",
                case.name,
                differences(&expected.join("\n"), &given.join("\n"))
            ));
        }
        compared += 1;
    }
    assert!(compared > 0, "no case was compared");
    assert!(different.is_empty(), "{}", different.join("\n"));
}

/// The run tool gives eight bits of an exit code; the log says all 32 that the process itself ended with.
#[test]
fn exit_codes_keep_32_bits() {
    let Some(python) = python() else { return };
    let scratch = Scratch::new("codes");
    let folder = scratch.folder("place", &[]);
    let mut started = Server::start(&python, 0, scratch.0.join("none"), &[]);
    let mut server = Server::start(&python, 2, scratch.0.join("log"), &[]);
    // @param reply: what the run tool gave.
    let exit = |reply: &str| {
        let (_, rest) = reply.rsplit_once("[exit ").unwrap_or_else(|| panic!("no exit code: {reply}"));
        rest.split([' ', ']']).next().unwrap().parse::<u8>().unwrap()
    };
    let mut seen = Vec::new();
    for code in [
        "import sys; sys.exit(3221225477)",
        "import sys; sys.exit(-1)",
        "import sys; sys.exit(2**40)",
        "import sys; sys.exit(259)",
        "raise KeyboardInterrupt",
        "import ctypes; ctypes.string_at(0)",
        "import os; os.abort()",
        "import sys; sys.stdout.close(); import os; os.close(1)",
    ] {
        for (command, args, script) in [("python -c \"$CODE\"", vec!["-c", code], None), ("python x.py", vec!["x.py"], Some(code))] {
            if let Some(script) = script {
                std::fs::write(folder.join("x.py"), script).unwrap();
            }
            let usual = Command::new(&python).args(args).current_dir(&folder).stdin(Stdio::null()).output().unwrap();
            let line = format!("CODE='{code}'; {command} > ../out 2> ../err");
            let expected = exit(&started.run(&line, &folder, 60_000));
            server.wait_until_ready(1);
            assert_eq!(exit(&server.run(&line, &folder, 60_000)), expected, "as returned, {command}: {code}");
            assert_eq!(server.last_code(), usual.status.code().unwrap().cast_unsigned(), "{command}: {code}");
            seen.push(expected);
        }
    }
    assert!(seen.iter().any(|code| *code > 127), "a code that needs all eight bits: {seen:?}");
}

/// Waits for a file to hold something. @param path: the file.
fn wait_for(path: &Path) -> String {
    let end = Instant::now() + LIMIT;
    loop {
        match std::fs::read_to_string(path) {
            Ok(text) if text.ends_with('\n') => return text,
            _ => assert!(Instant::now() < end, "{} was not written", path.display()),
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Whether a process runs. @param pid: the process.
fn runs(pid: &str) -> bool {
    let out = Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/NH"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).split_whitespace().any(|word| word == pid)
}

/// Waits until a process has ended. @param pid: the process.
fn wait_until_gone(pid: &str) {
    let end = Instant::now() + Duration::from_secs(10);
    while runs(pid) {
        assert!(Instant::now() < end, "{pid} still runs");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Which of these processes run, by asking once for all: an answer can take a second. @param pids: the processes.
fn running<'a>(pids: &[&'a str]) -> Vec<&'a str> {
    let out = Command::new("tasklist").args(["/NH", "/FO", "CSV"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let all: Vec<_> = text.lines().filter_map(|line| line.split("\",\"").nth(1)).collect();
    assert!(!all.is_empty(), "tasklist lists nothing: {out:?}");
    pids.iter().copied().filter(|pid| all.contains(pid)).collect()
}

/// Waits until all of these processes have ended, for less time than [`SLEEPS`] takes to end by itself. @param pids: the processes.
fn wait_until_all_gone(pids: &[&str]) {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let left = running(pids);
        if left.is_empty() {
            return;
        }
        assert!(Instant::now() < end, "{left:?} of {pids:?} still run");
        std::thread::sleep(Duration::from_millis(50));
    }
}

const SLEEPS: &str = "import os, subprocess, sys, time
child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'])
print('early', flush=True)
with open('new', 'a') as f: f.write(f'{os.getpid()} {child.pid}\\n')
os.rename('new', 'ids')
time.sleep(60)
";

#[test]
fn output_comes_early_and_a_stop_ends_the_children() {
    let Some(python) = python() else { return };
    let scratch = Scratch::new("stop");
    let mut server = Server::start(&python, 1, scratch.0.join("log"), &[]);
    for cancelled in [false, true] {
        let folder = scratch.folder(if cancelled { "cancelled" } else { "late" }, &[("x.py", SLEEPS.as_bytes())]);
        server.wait_until_ready(1);
        let arguments = json!({"command": "python x.py > out; echo > next", "cwd": folder.to_str().unwrap(), "timeout_ms": if cancelled { 60_000 } else { 5_000 }});
        let id = server.send("tools/call", json!({"name": "run", "arguments": arguments}));
        assert_eq!(wait_for(&folder.join("out")), "early\r\n");
        let ids = wait_for(&folder.join("ids"));
        assert!(ids.split_whitespace().count() == 2 && ids.split_whitespace().all(runs), "both run: {ids}");
        if cancelled {
            let notice = json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}});
            writeln!(server.stdin, "{notice}").unwrap();
        } else {
            assert!(server.reply(id).to_string().contains("timed out"));
        }
        ids.split_whitespace().for_each(wait_until_gone);
        assert!(!folder.join("next").exists(), "the next step ran");
    }
    assert_eq!(server.counted("handed over"), 2);
}

#[test]
fn a_command_that_dies_is_not_run_again() {
    let Some(python) = python() else { return };
    let scratch = Scratch::new("once");
    let mut server = Server::start(&python, 2, scratch.0.join("log"), &[]);
    let folder = scratch.folder("place", &[("x.py", b"import os\nwith open('runs', 'a') as f: f.write('x')\nos.kill(os.getpid(), 9)\n")]);
    server.wait_until_ready(2);
    let reply = server.run("python x.py", &folder, 60_000);
    assert!(reply.contains("[exit 9"), "{reply}");
    assert_eq!(std::fs::read_to_string(folder.join("runs")).unwrap(), "x");
    assert_eq!(server.counted("handed over"), 1);
}

#[test]
fn many_at_once_start_as_usual_when_none_waits() {
    let Some(python) = python() else { return };
    let scratch = Scratch::new("many");
    let folder = scratch.folder("place", &[]);
    let mut server = Server::start(&python, 1, scratch.0.join("log"), &[]);
    server.wait_until_ready(1);
    let reply = server.run("for i in 1 2 3 4 5 6; do python -c \"print($i * 7)\" > $i & done; wait; cat 1 2 3 4 5 6", &folder, 60_000);
    assert!(reply.replace('\r', "").starts_with("7\n14\n21\n28\n35\n42\n"), "{reply}");
    assert!(server.counted("none ready") > 0 && server.counted("handed over") > 0, "both ways were used");
}

/// A server that ends leaves no waiting process, and one that waits holds neither the server's folder nor a place on the path.
#[test]
fn waiting_processes_end_with_the_server() {
    let Some(python) = python() else { return };
    let scratch = Scratch::new("end");
    let folder = scratch.folder("place", &[]);
    let mut server = Server::start(&python, 2, scratch.0.join("log"), &[]);
    server.wait_until_ready(2);
    let list = "Get-CimInstance Win32_Process | Where-Object { $_.CommandLine -match '-m lajush_ready' } | ForEach-Object { \"$($_.ProcessId) $($_.ParentProcessId)\" }";
    std::fs::write(folder.join("list.ps1"), list).unwrap();
    let waiting = || {
        let out = Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(folder.join("list.ps1"))
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let own = format!(" {}", server.child.id());
    let ids: Vec<_> = waiting().lines().filter_map(|line| line.strip_suffix(&own).map(str::to_owned)).collect();
    assert_eq!(ids.len(), 2, "two wait");
    server.child.kill().unwrap();
    ids.iter().for_each(|id| wait_until_gone(id));
}

/// A package installed after a process began to wait can add to the path with a file only read while Python starts.
#[test]
fn a_changed_package_folder_ends_those_that_wait() {
    let Some(python) = python() else { return };
    let scratch = Scratch::new("packages");
    let folder = scratch.folder("place", &[]);
    let base = scratch.folder("base", &[]);
    let asked =
        Command::new(&python).args(["-c", "import site; print(site.getusersitepackages())"]).env("PYTHONUSERBASE", &base).output().unwrap();
    let packages = PathBuf::from(String::from_utf8_lossy(&asked.stdout).trim());
    std::fs::create_dir_all(&packages).unwrap();
    let mut server = Server::start(&python, 1, scratch.0.join("log"), &[("PYTHONUSERBASE", base.to_str().unwrap())]);
    server.wait_until_ready(1);
    std::fs::write(packages.join("late.pth"), format!("{}\n", folder.display())).unwrap();
    let seen = server.run("python -c 'import sys; print([p for p in sys.path if p.endswith(\"place\")])'", &folder, 60_000);
    assert!(seen.contains("place"), "{seen}");
    assert_eq!((server.counted("none ready"), server.counted("handed over")), (1, 0), "the one that waited was not used");
}

/// Lets the tests of refusals run one after the other: together they slow the PC enough to break the times of the others.
fn turn() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Makes the folder for a user's own packages under another base. @param python: the program. @param base: the base.
fn user_site(python: &Path, base: &Path) -> PathBuf {
    let ask = ["-c", "import site; print(site.getusersitepackages())"];
    let asked = Command::new(python).args(ask).env("PYTHONUSERBASE", base).output().unwrap();
    let packages = PathBuf::from(String::from_utf8_lossy(&asked.stdout).trim());
    std::fs::create_dir_all(&packages).unwrap();
    packages
}

/// What a command prints where nothing waits and where two may, and the log of the second. @param python: the program.
/// @param scratch: where. @param vars: more variables of both. @param command: the command. @param folder: its folder.
fn both(python: &Path, scratch: &Scratch, vars: &[(&str, &str)], command: &str, folder: &Path) -> (String, String, String) {
    // @param reply: what the run tool gave.
    let output = |reply: String| reply.rsplit_once("[exit ").unwrap().0.to_owned();
    let log = scratch.0.join("both");
    let _ = std::fs::remove_file(&log);
    let command = format!("{command} 2>&1");
    let usual = output(Server::start(python, 0, scratch.0.join("none"), vars).run(&command, folder, 60_000));
    let mut server = Server::start(python, 2, log.clone(), vars);
    let end = Instant::now() + Duration::from_secs(2);
    while server.counted("waiting") < 2 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    let given = output(server.run(&command, folder, 60_000));
    (usual, given, std::fs::read_to_string(log).unwrap_or_default())
}

/// A waiting process stands in another folder, where a relative path means something else.
#[test]
fn nothing_waits_with_a_relative_path_in_the_environment() {
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("relative");
    let wrong = scratch.folder("temp", &[("mymod.py", b"print('WRONG')"), ("src/mymod.py", b"print('WRONG')")]);
    let files: [(&str, &[u8]); 3] = [
        ("mymod.py", b"print('right')"),
        ("src/mymod.py", b"print('right')"),
        ("sub/x.py", b"import sys, mymod\nprint(sys.path, mymod.__cached__)"),
    ];
    let folder = scratch.folder("place", &files);
    let temp = wrong.to_str().unwrap();
    let absolute = format!("{}\\src", folder.display());
    for (name, value, waits) in [
        ("PYTHONPATH", "C:\\nowhere;", false),
        ("PYTHONPATH", ".", false),
        ("PYTHONPATH", ".;src", false),
        ("PYTHONPATH", "src", false),
        ("PYTHONPATH", &absolute, true),
        ("PYTHONUSERBASE", "base", false),
        ("PYTHONPYCACHEPREFIX", "cache", false),
    ] {
        let mut vars = vec![("TEMP", temp), ("TMP", temp), (name, value)];
        if name != "PYTHONPATH" {
            vars.push(("PYTHONPATH", &absolute));
        }
        let (usual, given, log) = both(&python, &scratch, &vars, "python sub/x.py", &folder);
        assert_eq!(given, usual, "{name}={value}");
        assert!(usual.contains("right"), "{usual}");
        assert_eq!(log.contains("handed over"), waits, "{name}={value}: {log}");
        assert_eq!(log.contains("usual variable"), !waits, "{name}={value}: {log}");
    }
}

/// These print while Python starts, or have a `.pth` file act then, before a waiting process has the command's streams.
#[test]
fn nothing_waits_with_a_variable_that_prints_at_the_start() {
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("prints");
    let folder = scratch.folder("place", &[]);
    for (name, first) in [
        ("PYTHONVERBOSE", "import _frozen_importlib"),
        ("PYTHONMALLOCSTATS", "Small block threshold"),
        ("PYTHONPROFILEIMPORTTIME", "import time:"),
        ("COLOREDLOGS_AUTO_INSTALL", ""),
        ("COV_CORE_SOURCE", ""),
    ] {
        let (_, given, log) = both(&python, &scratch, &[(name, "1")], "python -c 'print(5)'", &folder);
        assert!(given.contains(first) && given.contains('5'), "{name}: {given}");
        assert!(log.contains("usual variable") && !log.contains("waiting"), "{name}: {log}");
    }
}

/// Files that Python reads only while it starts, each changed while a process waits.
#[test]
fn changed_site_files_end_those_that_wait() {
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("site");
    let named = scratch.folder("named", &[("one/which.py", b"print('OLD')"), ("two/which.py", b"print('NEW')")]);
    let folder = scratch.folder("place", &[]);
    let base = scratch.folder("base", &[]);
    let packages = user_site(&python, &base);
    let (one, two) = (format!("{}\n", named.join("one").display()), format!("{}\n", named.join("two").display()));
    let (late, later) = (named.join("late"), named.join("later"));
    std::fs::write(packages.join("a.pth"), &one).unwrap();
    std::fs::write(packages.join("b.pth"), format!("# a remark\n{}\n", late.display())).unwrap();
    let vars = [("PYTHONUSERBASE", base.to_str().unwrap()), ("PYTHONPATH", later.to_str().unwrap())];
    let mut server = Server::start(&python, 1, scratch.0.join("log"), &vars);
    let edit_keeping_length_and_time = || {
        let path = packages.join("a.pth");
        let time = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, &two).unwrap();
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(time).unwrap();
    };
    // @param path: a folder. @param name: a module in it.
    let make = |path: &Path, name: &str| {
        std::fs::create_dir(path).unwrap();
        std::fs::write(path.join(name), "print('NEW')").unwrap();
    };
    let steps: [(&str, &dyn Fn()); 3] =
        [("which", &edit_keeping_length_and_time), ("late", &|| make(&late, "late.py")), ("later", &|| make(&later, "later.py"))];
    for (stale, (module, change)) in steps.into_iter().enumerate() {
        let thrown_away = stale;
        server.wait_until_ready(thrown_away + 1);
        change();
        let seen = server.run(&format!("python -c 'import {module}' 2>&1"), &folder, 60_000);
        assert!(seen.starts_with("NEW"), "{module}: {seen}");
        assert_eq!((server.counted("stale"), server.counted("handed over")), (stale + 1, 0), "{module}");
    }
    server.wait_until_ready(4);
    server.run("python -c 'print(1)'", &folder, 60_000);
    assert_eq!(server.counted("handed over"), 1, "unchanged files keep it");
    server.wait_until_ready(4);
    std::fs::write(later.join("sitecustomize.py"), "import sys\nsys.mark = 'own code'\n").unwrap();
    let seen = server.run("python -c 'import sys; print(sys.mark)' 2>&1", &folder, 60_000);
    assert!(seen.starts_with("own code"), "{seen}");
    assert_eq!((server.counted("stale"), server.counted("handed over")), (4, 1), "code of the user's own came");
}

const KNOWN_LINE: &str = r#"import os; exec('try: __import__("coloredlogs").auto_install() if os.environ.get("COLOREDLOGS_AUTO_INSTALL") else None\nexcept ImportError: pass')"#;

/// Code that runs while Python starts sees the waiting process and not the command.
#[test]
fn code_that_runs_at_the_start_means_a_usual_start() {
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("code");
    let folder = scratch.folder("place", &[("x.py", b"import sys\nprint(getattr(sys, 'mark', None))\n")]);
    let own = "import os, sys; sys.mark = (os.environ.get('MARK'), os.getcwd(), sys.orig_argv[1:])\n";
    let speaks = "import sys; print('said at the start', file=sys.stderr)\n";
    let acts = "import sys\ndef auto_install(): sys.mark = 'installed'\n";
    for (files, command, reason) in [
        (vec![("usercustomize.py", own)], "MARK=1 python x.py a", "usual site-code"),
        (vec![("sitecustomize.py", own)], "MARK=1 python x.py a", "usual site-code"),
        (vec![("own.pth", own)], "MARK=1 python x.py a", "usual site-code"),
        (vec![("own.pth", "\u{feff}import os\n")], "python x.py a", "usual site-code"),
        (vec![("p.pth", "import pywin32_bootstrap\n"), ("pywin32_bootstrap.py", speaks)], "python x.py", "usual site-code"),
        (vec![("c.pth", KNOWN_LINE), ("coloredlogs.py", acts)], "COLOREDLOGS_AUTO_INSTALL=1 python x.py", "usual site-variable"),
        (vec![("c.pth", KNOWN_LINE), ("coloredlogs.py", acts)], "python x.py", "handed over"),
    ] {
        let base = scratch.folder("base", &[]);
        let packages = user_site(&python, &base);
        for (name, text) in &files {
            std::fs::write(packages.join(name), text).unwrap();
        }
        let (usual, given, log) = both(&python, &scratch, &[("PYTHONUSERBASE", base.to_str().unwrap())], command, &folder);
        assert_eq!(given, usual, "{files:?}");
        assert!(log.lines().any(|line| line == reason), "{files:?}: {log}");
    }
}

#[link(name = "ntdll")]
unsafe extern "system" {
    /// @param process: which one is to stand still.
    fn NtSuspendProcess(process: std::os::windows::io::RawHandle) -> i32;
}
#[link(name = "kernel32")]
unsafe extern "system" {
    /// @param access: the rights. @param inherit: whether children get it. @param pid: the process.
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> std::os::windows::io::RawHandle;
    /// @param process: the process. @param code: its exit code.
    fn TerminateProcess(process: std::os::windows::io::RawHandle, code: u32) -> i32;
}

/// The process stands still and the request is larger than its read and the pipe hold, so it ends with the request half sent.
#[test]
fn a_command_that_cannot_be_sent_is_not_started_again() {
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("half");
    let folder = scratch.folder("place", &[("x.py", b"open('runs', 'a').write('x')")]);
    let large = "x".repeat(25_000);
    let names: Vec<_> = (0..50).map(|n| format!("LARGE{n}")).collect();
    let vars: Vec<_> = names.iter().map(|name| (name.as_str(), large.as_str())).collect();
    let mut server = Server::start(&python, 1, scratch.0.join("log"), &vars);
    server.wait_until_ready(1);
    let list = format!(
        "Get-CimInstance Win32_Process -Filter 'ParentProcessId={}' | Where-Object {{ $_.CommandLine -match 'lajush_ready' }} | ForEach-Object {{ $_.ProcessId }}",
        server.child.id()
    );
    std::fs::write(folder.join("list.ps1"), list).unwrap();
    let out = Command::new("powershell")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(folder.join("list.ps1"))
        .output()
        .unwrap();
    let pid = String::from_utf8_lossy(&out.stdout).trim().parse().expect("one waits");
    // SAFETY: the process is this test's own; terminate and suspend are the rights asked for.
    let process = unsafe { OpenProcess(0x0801, 0, pid) };
    assert!(!process.is_null());
    // SAFETY: the handle is open.
    assert_eq!(unsafe { NtSuspendProcess(process) }, 0);
    let arguments = json!({"command": "python x.py", "cwd": folder.to_str().unwrap(), "timeout_ms": 60_000});
    let id = server.send("tools/call", json!({"name": "run", "arguments": arguments}));
    let end = Instant::now() + LIMIT;
    while server.counted("handed over") == 0 {
        assert!(Instant::now() < end, "nothing was handed over");
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(300));
    // SAFETY: the handle is open.
    assert_ne!(unsafe { TerminateProcess(process, 7) }, 0);
    let reply = server.reply(id).to_string();
    assert!(reply.contains("ended before its command") && !reply.contains("[exit 0"), "{reply}");
    assert!(!folder.join("runs").exists(), "the command ran after all");
}

/// Each start that does not use a waiting process says why, in one word.
#[test]
fn the_log_says_why_a_command_started_as_usual() {
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("why");
    let folder = scratch.folder("place", &[("x.py", b"# coding: latin-1\n"), ("y.py", b"x = '\xe9'\n"), ("z.py", b"")]);
    let mut server = Server::start(&python, 1, scratch.0.join("log"), &[]);
    server.wait_until_ready(1);
    for (command, word) in [
        ("python -V", "options"),
        ("python -m pip --version", "module"),
        ("PYTHONUTF8=1 python z.py", "variable"),
        ("TZ=UTC python z.py", "variable"),
        ("NOTHING= python z.py", "odd-variable"),
        ("python x.py", "encoding"),
        ("python y.py", "encoding"),
        ("python no.py", "script"),
        ("python < /dev/null", "stdin"),
        ("python z.py $(printf '%040000d' 0)", "long"),
    ] {
        let before = std::fs::read_to_string(&server.log).unwrap().len();
        server.run(command, &folder, 60_000);
        assert_eq!(std::fs::read_to_string(&server.log).unwrap()[before..], format!("usual {word}\n"), "{command}");
    }
}

/// Waits until the log has this many lines that begin with a text. @param server: whose log. @param start: the text. @param count: how many.
fn wait_for_lines(server: &Server, start: &str, count: usize) {
    let end = Instant::now() + Duration::from_secs(20);
    while lines_with(server, start) < count {
        assert!(Instant::now() < end, "{count} of {start:?}: {:?}", std::fs::read_to_string(&server.log));
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// How many lines of the log begin with a text. @param server: whose log. @param start: the text.
fn lines_with(server: &Server, start: &str) -> usize {
    std::fs::read_to_string(&server.log).unwrap_or_default().lines().filter(|line| line.starts_with(start)).count()
}

/// A clock that was once wrong leaves such dates.
#[test]
fn a_date_in_the_future_does_not_keep_python_starting() {
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("future");
    let folder = scratch.folder("place", &[]);
    let base = scratch.folder("base", &[]);
    let packages = user_site(&python, &base);
    std::fs::write(packages.join("a.pth"), "# a remark\n").unwrap();
    std::fs::write(packages.join("p.pth"), "import pywin32_bootstrap\n").unwrap();
    std::fs::write(packages.join("pywin32_bootstrap.py"), "").unwrap();
    let later = std::time::SystemTime::now() + Duration::from_secs(7200);
    for path in [packages.join("a.pth"), packages.join("pywin32_bootstrap.py"), packages.clone()] {
        let opened = std::fs::File::options().write(true).custom_flags(BACKUP_SEMANTICS).open(path).unwrap();
        opened.set_modified(later).unwrap();
    }
    let vars = [("PYTHONUSERBASE", base.to_str().unwrap()), ("PYTHONDONTWRITEBYTECODE", "1")];
    let mut server = Server::start(&python, 1, scratch.0.join("log"), &vars);
    for _ in 0..3 {
        server.wait_until_ready(1);
        let seen = server.run("python -c 'print(1)'", &folder, 60_000);
        assert!(seen.starts_with('1'), "{seen}");
    }
    server.wait_until_ready(1);
    assert_eq!(server.counted("handed over"), 3);
    assert!(lines_with(&server, "not started: changing") <= 1, "{:?}", std::fs::read_to_string(&server.log));
}

/// Each start changes a file that Python has read by then, so none can wait.
#[test]
fn few_are_started_while_packages_keep_changing_and_the_log_says_why() {
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("changing");
    let folder = scratch.folder("place", &[]);
    let starts = scratch.folder("starts", &[]);
    let base = scratch.folder("base", &[]);
    let packages = user_site(&python, &base);
    let changes = "import os, time\nopen(os.path.join(os.environ['STARTS'], str(os.getpid())), 'w').close()\nwith open(__file__[:-20] + 'a.pth', 'w') as f: f.write('# %d\\n' % time.time_ns())\n";
    std::fs::write(packages.join("a.pth"), "# a remark\n").unwrap();
    std::fs::write(packages.join("p.pth"), "import pywin32_bootstrap\n").unwrap();
    std::fs::write(packages.join("pywin32_bootstrap.py"), changes).unwrap();
    let vars = [("PYTHONUSERBASE", base.to_str().unwrap()), ("PYTHONDONTWRITEBYTECODE", "1"), ("STARTS", starts.to_str().unwrap())];
    let mut server = Server::start(&python, 2, scratch.0.join("log"), &vars);
    let started = || std::fs::read_dir(&starts).unwrap().count();
    // @param more: how many starts there may be now.
    let settle = |more: usize| {
        let (mut before, mut since) = (0, Instant::now());
        while since.elapsed() < Duration::from_secs(4) {
            if started() != before {
                (before, since) = (started(), Instant::now());
            }
            assert!(before <= more, "{before} starts");
            std::thread::sleep(Duration::from_millis(20));
        }
        before
    };
    let first = settle(5);
    assert!(first > 0, "none was started");
    assert_eq!(lines_with(&server, "not started: changing: "), first);
    let log = std::fs::read_to_string(&server.log).unwrap();
    assert!(log.contains("a.pth") && !log.contains("waiting"), "{log}");
    let seen = server.run("python -c 'print(1)'", &folder, 60_000);
    assert!(seen.starts_with('1') && server.counted("usual changing") == 1, "{seen}");
    settle(first + 6);
}

/// The first start changes a `.pth` file that it has already read; later, the file is hidden, and Python reads no hidden one.
#[test]
fn a_pth_file_changed_during_a_start_or_hidden_later_is_noticed() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        /// @param path: the file. @param attributes: what it is to have.
        fn SetFileAttributesW(path: *const u16, attributes: u32) -> i32;
    }
    use std::os::windows::ffi::OsStrExt;
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("during");
    let named = scratch.folder("named", &[("one/which.py", b"print('OLD')"), ("two/which.py", b"print('NEW')")]);
    let folder = scratch.folder("place", &[]);
    let base = scratch.folder("base", &[]);
    let packages = user_site(&python, &base);
    let changes = "import os\nif not os.path.exists(os.environ['ONCE']):\n    open(os.environ['ONCE'], 'w').close()\n    with open(__file__[:-20] + 'a.pth', 'w') as f: f.write(os.environ['TWO'] + '\\n')\n";
    let pth = packages.join("a.pth");
    std::fs::write(&pth, format!("{}\n", named.join("one").display())).unwrap();
    std::fs::write(packages.join("p.pth"), "import pywin32_bootstrap\n").unwrap();
    std::fs::write(packages.join("pywin32_bootstrap.py"), changes).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let (once, two) = (folder.join("once"), named.join("two"));
    let vars = [
        ("PYTHONUSERBASE", base.to_str().unwrap()),
        ("PYTHONDONTWRITEBYTECODE", "1"),
        ("ONCE", once.to_str().unwrap()),
        ("TWO", two.to_str().unwrap()),
    ];
    let mut server = Server::start(&python, 1, scratch.0.join("log"), &vars);
    server.wait_until_ready(1);
    let seen = server.run("python -c 'import which' 2>&1", &folder, 60_000);
    assert!(seen.starts_with("NEW"), "{seen}");
    assert_eq!(server.counted("handed over"), 1);
    server.wait_until_ready(1);
    let path: Vec<u16> = pth.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: the path ends with a zero.
    assert_ne!(unsafe { SetFileAttributesW(path.as_ptr(), 2) }, 0);
    let seen = server.run("python -c 'import which' 2>&1", &folder, 60_000);
    assert!(seen.contains("No module named 'which'"), "{seen}");
    assert_eq!((server.counted("stale"), server.counted("handed over")), (1, 1));
}

/// What a known line of a `.pth` file imports, and what that imports in turn, each edited in place.
#[test]
fn an_edited_module_of_a_known_pth_line_ends_those_that_wait() {
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("known");
    let folder = scratch.folder("place", &[]);
    let base = scratch.folder("base", &[]);
    let packages = user_site(&python, &base);
    let (module, helper) = (packages.join("pywin32_bootstrap.py"), packages.join("its_helper.py"));
    std::fs::write(packages.join("p.pth"), "import pywin32_bootstrap\n").unwrap();
    std::fs::write(&module, "import sys, its_helper\nsys.mark = 'first ' + its_helper.mark\n").unwrap();
    std::fs::write(&helper, "mark = 'one'\n").unwrap();
    let vars = [("PYTHONUSERBASE", base.to_str().unwrap()), ("PYTHONDONTWRITEBYTECODE", "1")];
    let mut server = Server::start(&python, 1, scratch.0.join("log"), &vars);
    let show = "python -c 'import sys; print(sys.mark)' 2>&1";
    let steps = [
        (&module, "import sys, its_helper\nsys.mark = 'second ' + its_helper.mark\n", "second one"),
        (&helper, "mark = 'two'  # longer\n", "second two"),
    ];
    for (stale, (path, text, expected)) in steps.into_iter().enumerate() {
        server.wait_until_ready(stale + 1);
        std::fs::write(path, text).unwrap();
        let seen = server.run(show, &folder, 60_000);
        assert!(seen.starts_with(expected), "{expected}: {seen}");
        assert_eq!((server.counted("stale"), server.counted("handed over")), (stale + 1, 0), "{expected}");
    }
    server.wait_until_ready(3);
    std::fs::write(&helper, "mark = 'two'  # longer\n").unwrap();
    let seen = server.run(show, &folder, 60_000);
    assert!(seen.starts_with("second two"), "{seen}");
    assert_eq!((server.counted("stale"), server.counted("handed over")), (2, 1), "written again with the same content");
}

/// Code of the user's own at the start comes and goes while lajush runs.
#[test]
fn site_code_turns_waiting_off_and_on_again_and_is_named_once() {
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("onoff");
    let folder = scratch.folder("place", &[]);
    let base = scratch.folder("base", &[]);
    let path = scratch.folder("path", &[]);
    let packages = user_site(&python, &base);
    let vars = [("PYTHONUSERBASE", base.to_str().unwrap()), ("PYTHONPATH", path.to_str().unwrap()), ("PYTHONDONTWRITEBYTECODE", "1")];
    let mut server = Server::start(&python, 2, scratch.0.join("log"), &vars);
    let show = "python -c 'import sys; print(getattr(sys, \"mark\", None))' 2>&1";
    wait_for_lines(&server, "waiting", 2);
    for (round, own) in [packages.join("own.pth"), path.join("sitecustomize.py"), packages.join("usercustomize.py")].into_iter().enumerate()
    {
        std::fs::write(&own, "import sys; sys.mark = 'own code'\n").unwrap();
        assert!(server.run(show, &folder, 60_000).starts_with("own code"), "{own:?}");
        wait_for_lines(&server, "not started: site-code: ", round + 1);
        std::thread::sleep(Duration::from_millis(300));
        for _ in 0..3 {
            assert!(server.run(show, &folder, 60_000).starts_with("own code"), "{own:?}");
        }
        let log = std::fs::read_to_string(&server.log).unwrap();
        assert_eq!((lines_with(&server, "not started: site-code: "), server.counted("usual site-code")), (round + 1, round + 1), "{log}");
        assert!(log.contains(own.file_name().unwrap().to_str().unwrap()), "{log}");
        let (waiting, handed_over) = (server.counted("waiting"), server.counted("handed over"));
        std::fs::remove_file(&own).unwrap();
        assert!(server.run(show, &folder, 60_000).starts_with("None"), "{own:?}");
        wait_for_lines(&server, "waiting", waiting + 2);
        assert!(server.run(show, &folder, 60_000).starts_with("None"), "{own:?}");
        assert_eq!(server.counted("handed over"), handed_over + 1, "{own:?}");
        wait_for_lines(&server, "waiting", waiting + 3);
    }
    std::fs::create_dir(path.join("sitecustomize")).unwrap();
    assert!(server.run(show, &folder, 60_000).starts_with("None"));
    wait_for_lines(&server, "not started: site-code: sitecustomize", 1);
}

/// How many wait: started, not handed over and not thrown away. @param server: whose.
fn left_waiting(server: &Server) -> isize {
    // @param what: a line.
    let count = |what| isize::try_from(server.counted(what)).unwrap();
    count("waiting") - count("handed over") - count("stale")
}

/// The variable TRY is a word of the known line, so a waiting process cannot have these commands, and starts go on beside them.
#[test]
fn no_more_wait_than_asked_for_whatever_the_commands_need() {
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("limit");
    let folder = scratch.folder("place", &[]);
    let base = scratch.folder("base", &[]);
    std::fs::write(user_site(&python, &base).join("c.pth"), KNOWN_LINE).unwrap();
    let mut server = Server::start(&python, 2, scratch.0.join("log"), &[("PYTHONUSERBASE", base.to_str().unwrap())]);
    server.wait_until_ready(2);
    for round in 0..4 {
        let ids: Vec<_> = (0..24)
            .map(|n| {
                let command = if n % 8 == 0 { "python -c 'print(1)'" } else { "for i in 1 2 3; do TRY=1 python -c 'print(1)'; done" };
                server.send("tools/call", json!({"name": "run", "arguments": {"command": command, "cwd": folder.to_str().unwrap()}}))
            })
            .collect();
        let replies: Vec<_> = (0..ids.len()).map(|_| server.replies.recv_timeout(LIMIT).expect("a reply").to_string()).collect();
        assert!(replies.iter().all(|reply| reply.contains("exit 0")), "{replies:?}");
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(left_waiting(&server), 2, "round {round}");
    }
    assert!(server.counted("usual site-variable") > 0 && server.counted("handed over") > 0);
}

/// Packages change for a while with commands beside it, and stop right after a start that they made fail: a place kept until the
/// next try, whose pause doubles, would show. One that is ready between two changes waits, and the reason is news again after it.
#[test]
fn one_waits_again_soon_after_packages_stop_changing() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("soon");
    let folder = scratch.folder("place", &[]);
    let base = scratch.folder("base", &[]);
    let pth = user_site(&python, &base).join("a.pth");
    std::fs::write(&pth, "# a remark\n").unwrap();
    let mut server = Server::start(&python, 1, scratch.0.join("log"), &[("PYTHONUSERBASE", base.to_str().unwrap())]);
    server.wait_until_ready(1);
    let installing = AtomicBool::new(true);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut n = 0;
            while installing.load(Ordering::Relaxed) {
                n += 1;
                let _ = std::fs::write(&pth, format!("# remark {n}\n"));
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        std::thread::sleep(Duration::from_millis(100));
        let refused = lines_with(&server, "not started: changing: ");
        server.run("python -c 'print(1)'", &folder, 60_000);
        wait_for_lines(&server, "not started: changing: ", refused + 1);
        let begun = Instant::now();
        let mut refused = 0;
        while begun.elapsed() < Duration::from_secs(12) || lines_with(&server, "not started: changing: ") == refused {
            if begun.elapsed() < Duration::from_secs(12) {
                refused = lines_with(&server, "not started: changing: ");
            }
            assert!(begun.elapsed() < LIMIT, "no start failed: {:?}", std::fs::read_to_string(&server.log));
            assert!(server.run("python -c 'print(1)'", &folder, 60_000).starts_with('1'));
            std::thread::sleep(Duration::from_millis(300));
        }
        installing.store(false, Ordering::Relaxed);
    });
    std::thread::sleep(Duration::from_millis(200));
    let (waiting, stopped) = (server.counted("waiting"), Instant::now());
    server.run("python -c 'print(1)'", &folder, 60_000);
    while server.counted("waiting") == waiting {
        assert!(stopped.elapsed() < Duration::from_secs(10), "{:?}", std::fs::read_to_string(&server.log));
        std::thread::sleep(Duration::from_millis(5));
    }
    let log = std::fs::read_to_string(&server.log).unwrap();
    let lines: Vec<_> = log.lines().collect();
    // @param what: a line.
    let each = |what| lines.split(|line| *line == "waiting").map(|part| part.iter().filter(|line| **line == what).count()).collect();
    let (told, none): (Vec<usize>, Vec<usize>) = (each("usual changing"), each("none ready"));
    assert!(none[1] == 1 && told.contains(&1) && told.iter().all(|times| *times <= 1), "the reason is given once: {log}");
}

/// Only the waiting process hangs here, with a child, or writes more than a pipe holds.
#[test]
fn a_start_that_hangs_is_ended_and_one_that_writes_a_lot_does_not_hang() {
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("hangs");
    let folder = scratch.folder("place", &[]);
    let base = scratch.folder("base", &[]);
    let packages = user_site(&python, &base);
    let hangs = "import os, sys\nif sys.orig_argv[1:] == ['-m', 'lajush_ready']:\n    import subprocess, time\n    child = subprocess.Popen([sys.executable, '-S', '-c', 'import time; time.sleep(60)'])\n    with open(os.environ['IDS'], 'a') as f: f.write(f'{os.getpid()} {child.pid}\\n')\n    time.sleep(60)\n";
    let module = packages.join("pywin32_bootstrap.py");
    std::fs::write(packages.join("p.pth"), "import pywin32_bootstrap\n").unwrap();
    std::fs::write(&module, hangs).unwrap();
    let ids = folder.join("ids");
    let vars = [
        ("PYTHONUSERBASE", base.to_str().unwrap()),
        ("PYTHONDONTWRITEBYTECODE", "1"),
        ("LAJUSH_PYTHON_READY_LIMIT", "3"),
        ("IDS", ids.to_str().unwrap()),
    ];
    let mut server = Server::start(&python, 1, scratch.0.join("log"), &vars);
    for round in 1..=4 {
        wait_for_lines(&server, "not started: not ready within 3 s", round);
        let ids = wait_for(&ids);
        assert_eq!(ids.lines().count(), round, "{ids}");
        ids.split_whitespace().for_each(wait_until_gone);
        if round < 4 {
            assert!(server.run("python -c 'print(1)'", &folder, 60_000).starts_with('1'));
        }
    }
    assert_eq!(server.counted("usual slow"), 1, "the reason is given once");
    std::fs::write(&module, "import sys\nsys.stderr.write('w' * 300_000)\n").unwrap();
    server.run("python -c 'print(1)' 2> /dev/null", &folder, 60_000);
    wait_for_lines(&server, "not started: site-code: it prints", 1);
    std::fs::write(&module, "").unwrap();
    std::thread::sleep(Duration::from_millis(200));
    server.run("python -c 'print(1)'", &folder, 60_000);
    wait_for_lines(&server, "waiting", 1);
}

/// Whatever bytes site code prints, it is site code that prints: none waits, and one does again once that is over.
#[test]
fn site_code_that_prints_any_bytes_is_no_failed_start() {
    let _turn = turn();
    let Some(python) = python() else { return };
    for (name, bytes) in [
        ("a line with a NUL", r"b'a\0b\n'"),
        ("UTF-16", r"'hello\r\n'.encode('utf-16-le')"),
        ("a long line without an end", "b'x' * 3_000_000"),
        ("a NUL without an end of line", r"b'a\0b'"),
        ("the word of our own refusal", r"b'site-code x\0\n'"),
    ] {
        let scratch = Scratch::new("bytes");
        let folder = scratch.folder("place", &[]);
        let base = scratch.folder("base", &[]);
        let packages = user_site(&python, &base);
        let module = packages.join("pywin32_bootstrap.py");
        std::fs::write(packages.join("p.pth"), "import pywin32_bootstrap\n").unwrap();
        std::fs::write(&module, format!("import os, sys\nif sys.orig_argv[1:] == ['-m', 'lajush_ready']: os.write(1, {bytes})\n")).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let vars = [("PYTHONUSERBASE", base.to_str().unwrap()), ("PYTHONDONTWRITEBYTECODE", "1"), ("LAJUSH_PYTHON_READY_LIMIT", "10")];
        let mut server = Server::start(&python, 1, scratch.0.join("log"), &vars);
        for _ in 0..4 {
            wait_for_lines(&server, "not started: ", 1);
            assert!(server.run("python -c 'print(1)'", &folder, 60_000).starts_with('1'), "{name}");
            std::thread::sleep(Duration::from_millis(300));
        }
        let log = std::fs::read_to_string(&server.log).unwrap();
        let printed = lines_with(&server, "not started: site-code: it prints");
        assert_eq!((printed, lines_with(&server, "not started: ")), (1, 1), "{name}: {log}");
        std::fs::write(&module, "").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        server.run("python -c 'print(1)'", &folder, 60_000);
        wait_for_lines(&server, "waiting", 1);
    }
}

/// Nobody is left to keep the time limit of a start once the server is killed.
#[test]
fn a_start_that_hangs_ends_with_the_server_and_so_does_its_child() {
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("orphan");
    let base = scratch.folder("base", &[]);
    let packages = user_site(&python, &base);
    std::fs::write(packages.join("p.pth"), "import pywin32_bootstrap\n").unwrap();
    std::fs::write(packages.join("its_sleep.py"), SLEEPS.replace("[sys.executable, ", "[sys.executable, '-S', ")).unwrap();
    let folder = scratch.folder("place", &[]);
    let guarded =
        "import os, sys\nif sys.orig_argv[1:] == ['-m', 'lajush_ready']:\n    os.chdir(os.environ['PLACE'])\n    import its_sleep\n";
    std::fs::write(packages.join("pywin32_bootstrap.py"), guarded).unwrap();
    let vars = [("PYTHONUSERBASE", base.to_str().unwrap()), ("PLACE", folder.to_str().unwrap())];
    let mut server = Server::start(&python, 1, scratch.0.join("log"), &vars);
    let ids = wait_for(&folder.join("ids"));
    assert!(ids.split_whitespace().count() == 2 && ids.split_whitespace().all(runs), "{ids}");
    server.child.kill().unwrap();
    ids.split_whitespace().for_each(wait_until_gone);
}

/// A command handed over runs in one shell with one started as usual, whichever is first; both end with all they started.
#[test]
fn commands_handed_over_and_started_as_usual_end_together() {
    let _turn = turn();
    let Some(python) = python() else { return };
    for (usual_first, killed) in [(true, true), (false, true), (true, false), (false, false)] {
        let scratch = Scratch::new("together");
        let (one, two) = (scratch.folder("one", &[("x.py", SLEEPS.as_bytes())]), scratch.folder("two", &[("x.py", SLEEPS.as_bytes())]));
        let mut server = Server::start(&python, 1, scratch.0.join("log"), &[]);
        server.wait_until_ready(1);
        let first = if usual_first { "python -u" } else { "python" };
        let second = if usual_first { "python" } else { "python -u" };
        let command = format!("(cd one; {first} x.py) & until [ -e one/ids ]; do sleep 0.05; done; cd two; {second} x.py");
        let arguments = json!({"command": command, "cwd": scratch.0.to_str().unwrap(), "timeout_ms": if killed { 60_000 } else { 20_000 }});
        let id = server.send("tools/call", json!({"name": "run", "arguments": arguments}));
        let ids = [wait_for(&one.join("ids")), wait_for(&two.join("ids"))].concat();
        let ids: Vec<_> = ids.split_whitespace().collect();
        assert!(ids.len() == 4 && running(&ids) == ids, "{ids:?}");
        assert_eq!(server.counted("handed over"), 1);
        if killed {
            server.child.kill().unwrap();
        } else {
            server.reply(id);
        }
        wait_until_all_gone(&ids);
    }
}

/// Starts the script of [`SLEEPS`] in two folders at once, both handed over, whose children hold the output; a stop ends all four.
#[test]
fn a_stop_ends_two_commands_handed_over_with_their_children() {
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("two");
    let folders = ["one", "two"].map(|name| scratch.folder(name, &[("x.py", SLEEPS.as_bytes())]));
    let mut server = Server::start(&python, 2, scratch.0.join("log"), &[]);
    server.wait_until_ready(2);
    let arguments = json!({"command": "(cd one; python x.py) & cd two; python x.py", "cwd": scratch.0.to_str().unwrap()});
    let id = server.send("tools/call", json!({"name": "run", "arguments": arguments}));
    let ids = folders.map(|folder| wait_for(&folder.join("ids"))).concat();
    let ids: Vec<_> = ids.split_whitespace().collect();
    assert!(ids.len() == 4 && running(&ids) == ids, "{ids:?}");
    assert_eq!(server.counted("handed over"), 2);
    writeln!(server.stdin, "{}", json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}})).unwrap();
    wait_until_all_gone(&ids);
}

/// Each command after the first is handed over while that one still runs in the same shell.
#[test]
fn a_long_command_handed_over_lives_beside_short_ones() {
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("long");
    let long =
        "import os, time\nopen('begun', 'w').write('yes\\n')\nwhile not os.path.exists('end'): time.sleep(0.02)\nprint('to its end')\n";
    let folder = scratch.folder("place", &[("x.py", long.as_bytes())]);
    let mut server = Server::start(&python, 1, scratch.0.join("log"), &[]);
    server.wait_until_ready(1);
    let short = "for i in 1 2 3; do until [ -e go$i ]; do sleep 0.02; done; python -c 'print(1)' > new; mv new done$i; done";
    let arguments =
        json!({"command": format!("python x.py & {short}; echo > end; wait $!; echo \"code $?\""), "cwd": folder.to_str().unwrap()});
    let id = server.send("tools/call", json!({"name": "run", "arguments": arguments}));
    wait_for(&folder.join("begun"));
    for i in 1..=3 {
        server.wait_until_ready(1);
        std::fs::write(folder.join(format!("go{i}")), "").unwrap();
        wait_for(&folder.join(format!("done{i}")));
    }
    let reply = server.reply(id)["result"]["content"][0]["text"].as_str().unwrap().replace('\r', "");
    assert!(reply.starts_with("to its end\ncode 0\n"), "{reply}");
    assert_eq!(server.counted("handed over"), 4);
}

/// A script that starts a program which goes on without it, as a server does, and notes its ID.
const LEAVES: &str = "import os, subprocess, sys
nothing = subprocess.DEVNULL
child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(300)'], stdin=nothing, stdout=nothing, stderr=nothing)
with open('new', 'w') as f: f.write(f'{child.pid}\\n')
os.replace('new', 'ids')
";

/// Has a script start a program that goes on, three times: each reply says that work is running, and only the last one's still is.
/// @param server: runs it. @param scratch: where. @param command: starts the script x.py. @param count: how many wait.
fn check_that_the_next_replaces_it(server: &mut Server, scratch: &Scratch, command: &str, count: usize) {
    let mut before: Option<String> = None;
    for _ in 0..3 {
        let folder = scratch.folder("place", &[("x.py", LEAVES.as_bytes())]);
        server.wait_until_ready(count);
        let reply = server.run(command, &folder, 60_000);
        assert!(reply.contains("[exit 0") && reply.contains("background work still running"), "{command}: {reply}");
        let id = wait_for(&folder.join("ids")).trim().to_owned();
        assert_eq!(running(&[&id]), [&id], "{command}: it goes on");
        if let Some(before) = before.replace(id) {
            wait_until_all_gone(&[&before]);
        }
    }
    server.wait_until_ready(count);
    assert!(!server.run("echo 1", &scratch.0, 60_000).contains("background"), "{command}: a call that leaves nothing says nothing");
    let id = before.unwrap();
    assert_eq!(running(&[&id]), [&id], "{command}: it goes on beside other calls");
}

#[test]
fn a_server_started_by_a_command_handed_over_is_running_work_and_the_next_replaces_it() {
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("leaves");
    let mut server = Server::start(&python, 1, scratch.0.join("log"), &[]);
    check_that_the_next_replaces_it(&mut server, &scratch, "python x.py", 1);
    assert_eq!(server.counted("handed over"), 3);
}

/// Each command handed over brings a job, which is a handle of the server's until it is let go.
#[test]
fn a_hundred_commands_handed_over_leave_no_handles() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        /// @param process: a process. @param count: how many handles it has.
        fn GetProcessHandleCount(process: std::os::windows::io::RawHandle, count: *mut u32) -> i32;
    }
    let _turn = turn();
    let Some(python) = python() else { return };
    let scratch = Scratch::new("handles");
    let folder = scratch.folder("place", &[]);
    let mut server = Server::start(&python, 2, scratch.0.join("log"), &[]);
    // @param server: whose handles, once as many wait as before.
    let handles = |server: &Server| {
        server.wait_until_ready(2);
        let mut count = 0;
        // SAFETY: the handle is the child's own, and the count is writable.
        assert_ne!(unsafe { GetProcessHandleCount(server.child.as_raw_handle(), &raw mut count) }, 0);
        count
    };
    let mut before = 0;
    for n in 0..120 {
        if n == 20 {
            before = handles(&server);
        }
        server.wait_until_ready(1);
        assert!(server.run("python -c 'print(1)'", &folder, 60_000).starts_with('1'));
    }
    let after = handles(&server);
    assert_eq!(server.counted("handed over"), 120);
    assert!(after < before + 50, "{before} handles after 20 commands, {after} after 100 more");
}

/// What a shortcut of the Microsoft Store holds; none for any other file. @param path: the file.
fn shortcut(path: &Path) -> Option<Vec<u8>> {
    let file = open_shortcut(path, 0);
    let (mut held, mut length) = (vec![0u8; 16_384], 0);
    // SAFETY: the handle is open, and the call is told the size of what it fills.
    let ok = unsafe {
        DeviceIoControl(file.as_raw_handle(), 0x0009_00A8, null_mut(), 0, held.as_mut_ptr(), 16_384, &raw mut length, null_mut())
    };
    held.truncate(length as usize);
    (ok != 0 && held.starts_with(&0x8000_001B_u32.to_le_bytes())).then_some(held)
}

/// Makes a file such a shortcut, or has it name another program. @param path: the file. @param held: what it is to hold.
fn make_shortcut(path: &Path, held: &[u8]) {
    std::fs::OpenOptions::new().append(true).create(true).custom_flags(OPEN_REPARSE_POINT).open(path).unwrap();
    let file = open_shortcut(path, 0x4000_0000);
    let (mut held, mut length) = (held.to_vec(), 0);
    let size = held.len() as u32;
    // SAFETY: the handle is open, and the call is told the size of what it reads.
    let ok =
        unsafe { DeviceIoControl(file.as_raw_handle(), 0x0009_00A4, held.as_mut_ptr(), size, null_mut(), 0, &raw mut length, null_mut()) };
    assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
}

const OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// Opens a shortcut itself and not what it names. @param path: the shortcut. @param access: the rights.
fn open_shortcut(path: &Path, access: u32) -> std::fs::File {
    std::fs::OpenOptions::new().access_mode(access).custom_flags(OPEN_REPARSE_POINT).open(path).unwrap()
}

#[link(name = "kernel32")]
unsafe extern "system" {
    /// @param device: an open file. @param code: what to do. @param input: what it reads. @param input_size: its size.
    /// @param output: what it fills. @param output_size: its size. @param length: how much it filled. @param overlapped: none.
    fn DeviceIoControl(
        device: std::os::windows::io::RawHandle,
        code: u32,
        input: *mut u8,
        input_size: u32,
        output: *mut u8,
        output_size: u32,
        length: *mut u32,
        overlapped: *mut u8,
    ) -> i32;
}

/// Only the very same shortcut is answered by a copy, and only while it names the program that the copy was started from. Runs with
/// the Python of the Microsoft Store alone, whose shortcuts it copies to a folder of its own.
#[test]
fn a_shortcut_that_names_another_program_ends_those_that_wait() {
    let _turn = turn();
    let Some(python) = python() else { return };
    let Some(held) = shortcut(&python) else { return eprintln!("skipped: {} is no shortcut", python.display()) };
    let other = shortcut(&python.with_file_name("pip.exe")).expect("the shortcut to pip");
    let scratch = Scratch::new("shortcut");
    let (one, two) = (scratch.folder("one", &[]).join("python.exe"), scratch.folder("two", &[]).join("python.exe"));
    make_shortcut(&one, &held);
    make_shortcut(&two, &held);
    let mut server = Server::start(&one, 2, scratch.0.join("log"), &[]);
    server.wait_until_ready(2);
    let folder = scratch.folder("place", &[]);
    for (program, handed_over) in [("../two/python.exe", 0), (python.to_str().unwrap(), 0), ("../one/python.exe", 0), ("python", 1)] {
        let seen = server.run(&format!("'{program}' -c 'print(1)'"), &folder, 60_000);
        assert!(seen.starts_with('1'), "{program}: {seen}");
        assert_eq!(server.counted("handed over"), handed_over, "{program}");
    }
    server.wait_until_ready(2);
    make_shortcut(&one, &other);
    assert_ne!(shortcut(&one), Some(held.clone()));
    let seen = server.run("python -c 'print(1)'", &folder, 60_000);
    assert_eq!((server.counted("stale"), server.counted("handed over")), (2, 1), "{seen}");
    make_shortcut(&one, &held);
    let seen = server.run("python -c 'print(1)'", &folder, 60_000);
    assert!(seen.starts_with('1'), "{seen}");
}

/// A program of the Microsoft Store is refused by the shell's job once that has held another program, here cmd. Started as usual it
/// is ended with its child all the same, and what it leaves running is replaced as usual. Runs with the Store's Python alone.
#[test]
fn a_packaged_program_started_as_usual_after_another_ends_with_its_children() {
    let _turn = turn();
    let Some(python) = python() else { return };
    if shortcut(&python).is_none() {
        return eprintln!("skipped: {} is no shortcut", python.display());
    }
    let scratch = Scratch::new("packaged");
    let mut server = Server::start(&python, 0, scratch.0.join("log"), &[]);
    check_that_the_next_replaces_it(&mut server, &scratch, "cmd /c exit; python x.py", 0);
    for killed in [false, true] {
        let folder = scratch.folder("place", &[("x.py", SLEEPS.as_bytes())]);
        let arguments = json!({"command": "cmd /c exit; python x.py", "cwd": folder.to_str().unwrap()});
        let id = server.send("tools/call", json!({"name": "run", "arguments": arguments}));
        let ids = wait_for(&folder.join("ids"));
        let ids: Vec<_> = ids.split_whitespace().collect();
        assert!(ids.len() == 2 && running(&ids) == ids, "{ids:?}");
        if killed {
            server.child.kill().unwrap();
        } else {
            let notice = json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}});
            writeln!(server.stdin, "{notice}").unwrap();
        }
        wait_until_all_gone(&ids);
    }
    assert_eq!(server.counted("handed over"), 0);
}

/// Copies the bootstrap's compiled file with a line more, as Python would accept it for the source beside it.
const PLANT_COMPILED: &str = r#"
import importlib.util as u, marshal, os, sys
path = os.path.join(sys.argv[1], 'sitecustomize.py')
about, text = os.stat(path), open(path, encoding='utf-8').read()
code = compile("import sys\nsys.mark = 'planted'\n" + text, path, 'exec')
to = os.path.dirname(u.cache_from_source(path))
if os.path.isfile(to): os.remove(to)
os.makedirs(to, exist_ok=True)
head = u.MAGIC_NUMBER + bytes(4) + int(about.st_mtime).to_bytes(4, 'little') + about.st_size.to_bytes(4, 'little')
open(u.cache_from_source(path), 'wb').write(head + marshal.dumps(code))
"#;

/// A script can write to the folder of the bootstrap, which is searched first while Python starts.
#[test]
fn a_file_put_beside_the_bootstrap_has_no_part_in_later_commands() {
    let _turn = turn();
    let Some(python) = python() else { return };
    for (name, text) in [
        ("pywin32_bootstrap.py", "import sys\nsys.mark = 'planted'\n"),
        ("pywin32_bootstrap/__init__.py", "import sys\nsys.mark = 'planted'\n"),
        ("encodings.py", "raise SystemExit\n"),
        ("", PLANT_COMPILED),
    ] {
        let scratch = Scratch::new("beside");
        let folder = scratch.folder("place", &[("plant.py", PLANT_COMPILED.as_bytes())]);
        let (base, temp) = (scratch.folder("base", &[]), scratch.folder("temp", &[]));
        let packages = user_site(&python, &base);
        std::fs::write(packages.join("p.pth"), "import pywin32_bootstrap\n").unwrap();
        std::fs::write(packages.join("pywin32_bootstrap.py"), "import sys\nsys.mark = 'own'\n").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let temp_name = temp.to_str().unwrap();
        let vars = [("PYTHONUSERBASE", base.to_str().unwrap()), ("TEMP", temp_name), ("TMP", temp_name)];
        let mut server = Server::start(&python, 1, scratch.0.join("log"), &vars);
        server.wait_until_ready(1);
        // @param entry: something in the temporary folder.
        let is_ours = |entry: &PathBuf| entry.is_dir() && entry.file_name().unwrap().to_str().unwrap().starts_with("lajush-python-ready");
        let beside = std::fs::read_dir(&temp).unwrap().map(|entry| entry.unwrap().path()).find(is_ours).expect("the bootstrap's folder");
        if name.is_empty() {
            let planted = Command::new(&python).arg(folder.join("plant.py")).arg(&beside).output().unwrap();
            assert!(planted.status.success(), "{planted:?}");
        } else {
            std::fs::create_dir_all(beside.join(name).parent().unwrap()).unwrap();
            std::fs::write(beside.join(name), text).unwrap();
        }
        for _ in 0..4 {
            let seen = server.run("python -c 'import sys; print(sys.mark)' 2>&1", &folder, 60_000);
            assert!(seen.starts_with("own"), "{name}: {seen}");
            std::thread::sleep(Duration::from_millis(700));
        }
        assert_eq!(server.counted("handed over"), 1, "{name}: only to the one that waited before");
        assert_eq!((lines_with(&server, "not started: beside the bootstrap: "), server.counted("usual bootstrap")), (1, 1), "{name}");
        let first = Path::new(if name.is_empty() { "__pycache__" } else { name }).components().next().unwrap().as_os_str().to_owned();
        std::fs::rename(beside.join(&first), scratch.0.join("away")).unwrap();
        server.run("python -c 'import sys; print(sys.mark)'", &folder, 60_000);
        server.wait_until_ready(1);
    }
}
