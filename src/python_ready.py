"""Has python.exe wait for its command where runpy would run a module; see python_ready.rs. site imports this as sitecustomize."""

import sys


class Step:
    """One of the things done in turn, by calling its attribute run."""


def stream(fd, name, writes, first):
    """A standard stream as create_stdio in CPython's pylifecycle.c makes it. @param fd: its number. @param name: its name. @param writes: whether it is written to. @param first: the one Python started with."""
    import io

    unbuffered = first.write_through
    buffer = io.open(fd, "wb" if writes else "rb", 0 if unbuffered and writes else -1, None, None, None, False)
    raw = buffer if unbuffered and writes else buffer.raw
    raw.name = name
    lines = not unbuffered and (raw.isatty() or fd == 2)
    text = io.TextIOWrapper(buffer, first.encoding, first.errors, None, lines, unbuffered)
    text.mode = "w" if writes else "r"
    return text


def old_library():
    """The older C library, msvcrt.dll, copied the first streams and variables when Windows loaded it. Makes it give up the streams, whose handles are not to be closed for the newer library, and returns what gives it the command's: one function takes a stream's number, one a variable as NAME=value."""
    import nt
    from _frozen_importlib import ModuleSpec
    from _frozen_importlib_external import ExtensionFileLoader
    from _imp import create_dynamic
    from msvcrt import get_osfhandle

    path = sys.base_prefix + "\\DLLs\\_ctypes.pyd"
    ctypes = create_dynamic(ModuleSpec("_ctypes", ExtensionFileLoader("_ctypes", path), origin=path))

    class Function(ctypes.CFuncPtr):
        """A C function that returns an int."""

        _flags_ = 1

    class Handle(ctypes._SimpleCData):
        """A value as wide as a pointer."""

        _type_ = "P"

    old, system = Step(), Step()
    old._handle = ctypes.LoadLibrary("msvcrt.dll")
    system._handle = ctypes.LoadLibrary("kernel32.dll")
    close, opened = Function(("_close", old)), Function(("_open_osfhandle", old))
    protect = Function(("SetHandleInformation", system))
    for fd in range(3):
        handle = Handle(get_osfhandle(fd))
        protect(handle, 2, 2)
        close(fd)
        protect(handle, 2, 0)

    def give(fd):
        """The lowest free number is given out, so 0, 1 and 2 in turn; text mode as in a normal start. @param fd: the stream."""
        if opened(Handle(get_osfhandle(fd)), nt.O_TEXT) != fd:
            raise OSError("msvcrt.dll did not take stream " + str(fd))

    return give, Function(("_wputenv", old))


def take_streams(handles, give):
    """Puts the command's own handles on 0, 1 and 2. @param handles: their values in this process. @param give: gives one to msvcrt.dll."""
    import nt
    from msvcrt import open_osfhandle

    for fd, handle in enumerate(handles):
        opened = open_osfhandle(int(handle), nt.O_BINARY)
        nt.dup2(opened, fd)
        nt.close(opened)
        give(fd)
    for fd, name in enumerate(("stdin", "stdout", "stderr")):
        made = stream(fd, "<" + name + ">", fd > 0, getattr(sys, "__" + name + "__"))
        setattr(sys, "__" + name + "__", made)
        setattr(sys, name, made)


def take_environment(new, put):
    """Makes the variables those of the command, with their names as written. Those for Python were the same for both when this process started, but the python.exe of the Microsoft Store sets one of them by itself, so they stay as they are. @param new: name to value. @param put: sets one in msvcrt.dll."""
    import nt
    import os

    old = nt.environ
    given = {name.upper(): name for name in new}
    for name, value in old.items():
        if name.upper().startswith("PYTHON") and name.upper() != "PYTHONPATH":
            new[given.get(name.upper(), name)] = value
    for name in [name for name in old if name not in new]:
        nt.unsetenv(name)
        put(name + "=")
    for name, value in new.items():
        if old.get(name) != value:
            nt.putenv(name, value)
            put(name + "=" + value)
    old.clear()
    old.update(new)
    known = os.environ._data
    known.clear()
    known.update((name.upper(), value) for name, value in new.items())


def importer(path):
    """What imports from a folder or an archive, None for any other file. @param path: the file."""
    found = None
    for hook in sys.path_hooks:
        try:
            found = hook(path)
            break
        except ImportError:
            pass
    sys.path_importer_cache[path] = found
    return found


def folder(script):
    """What sys.path starts with for a script, as in CPython's pathconfig.c. @param script: as on the command line."""
    import nt

    path = nt._getfullpathname(script)
    end = path.rfind("\\") + 1
    return path[: end - 1] if end > 1 and path[end - 2] != ":" else path[:end]


def read_all(fd):
    """Everything that can be read. @param fd: from where."""
    import nt

    parts = []
    while part := nt.read(fd, 1 << 20):
        parts.append(part)
    return b"".join(parts)


class After:
    """Flushes both streams once the script is over, however it ended, before an error is printed; then has something done first of all at exit."""

    def __init__(self, at_exit):
        """@param at_exit: what to do."""
        self.at_exit = at_exit

    def __del__(self):
        for name in ("stderr", "stdout"):
            try:
                getattr(sys, name).flush()
            except BaseException:
                pass
        self.at_exit()


def source(main, clean, text, name):
    """Has a script run, and returns what to drop after it. @param main: the step that runs it. @param clean: the step after it. @param text: the script. @param name: its file."""
    from _codecs import lookup_error
    from _functools import partial
    from atexit import register

    names = sys.modules["__main__"].__dict__
    names["__file__"] = name
    names["__cached__"] = None
    if name != "<stdin>":
        names["__loader__"] = sys.modules["_frozen_importlib_external"].SourceFileLoader("__main__", name)

    def forget():
        """What CPython takes back after a script."""
        names.pop("__file__", None)
        names.pop("__cached__", None)

    def failed():
        """Forgets, if an error other than SystemExit ended the script."""
        error = getattr(sys, "last_exc", None)
        if error is not None and error.__traceback__ and error.__traceback__.tb_frame.f_code is code:
            forget()

    code = None
    clean.run = forget
    after = After(partial(register, failed))
    try:
        code = compile(text, name, "exec", 0, True)
    except BaseException as error:
        error.__traceback__ = None
        main.run = partial(lookup_error("strict"), error)
        return after
    main.run = partial(exec, code, names)
    return after


def release(held):
    """Forgets the built-in modules that only this file asked for. @param held: the names of those there before."""
    for name in set(sys.modules) - held:
        del sys.modules[name]


def imported():
    """The files of the modules that site code has imported so far: those outside the standard library."""
    library = str(sys._stdlib_dir) + "\\"
    files = []
    for module in list(sys.modules.values()):
        spec = getattr(module, "__spec__", None)
        file = getattr(spec, "origin", None) if getattr(spec, "has_location", False) else None
        if file and (not file.startswith(library) or file.startswith(library + "site-packages\\")):
            files.append(file)
    return files


def say(first, files):
    """Tells lajush what this process is and what it has read, on a line of its own whatever site code has printed. @param first: its ID, or what keeps it from waiting. @param files: those of modules."""
    import nt
    import site

    folders = site.getsitepackages() + [site.USER_SITE or ""]
    fields = ["lajush-python-ready", first, str(len(folders)), str(len(files)), *folders, *files, *sys.path]
    nt.write(1, b"\n" + "\0".join(fields).encode("utf-8", "replace") + b"\n")


def wait(main, clean):
    """Says that this process is ready, waits for the command and prepares it. @param main: the step that runs it. @param clean: the step after it."""
    import nt

    del sys.modules["runpy"]
    if not sys.flags.safe_path:
        del sys.path[0]
    held = set(sys.modules)
    files = imported()
    give, put = old_library()
    say(str(nt.getpid()), files)
    request = b""
    while len(request) < 4 or len(request) < 4 + int.from_bytes(request[:4], "little"):
        part = nt.read(0, 1 << 20)
        if not part:
            nt._exit(0)
        request += part
    kind, stdin, stdout, stderr, program, directory, count, *rest = request[4:].decode().split("\0")
    args, variables = rest[: int(count)], rest[int(count) :]
    take_streams((stdin, stdout, stderr), give)
    nt.chdir(directory)
    take_environment(dict(variable.split("=", 1) for variable in variables), put)
    for finder in sys.path_importer_cache.values():
        if finder is not None:
            finder.invalidate_caches()
    from _codecs import lookup_error
    from _functools import partial

    sys.orig_argv = [program, *args]
    sys.argv = args[1:] if kind == "m" or kind == "c" else args or [""]
    first = None
    module = None
    path = None
    if kind == "c":
        sys.argv[0] = "-c"
        first = ""
        main.run = partial(exec, args[1] + "\n", sys.modules["__main__"].__dict__)
    elif kind == "m":
        sys.argv[0] = "-m"
        first = nt.getcwd()
        module = (args[1], True)
    elif kind == "f":
        path = nt._getfullpathname(args[0])
        if importer(path) is not None:
            module = ("__main__", False)
            sys.path.insert(0, path)
        else:
            first = folder(args[0])
    else:
        first = folder("-") if args else ""
    if first is not None and not sys.flags.safe_path:
        sys.path.insert(0, first)
    guard = None
    if module:
        release(held)
        try:
            import runpy
        except BaseException as error:
            error.__traceback__ = error.__traceback__.tb_next
            nt.write(2, b"Could not import runpy module\n")
            main.run = partial(lookup_error("strict"), error)
        else:
            main.run = partial(runpy._run_module_as_main, *module)
        return None
    if path:
        script = nt.open(path, nt.O_RDONLY | nt.O_BINARY | nt.O_NOINHERIT)
        text = read_all(script)
        nt.close(script)
        guard = source(main, clean, text, path)
    elif kind == "s":
        guard = source(main, clean, read_all(0), "<stdin>")
    release(held)
    return guard


def install():
    """Puts wait and then the command where python.exe calls runpy, by calls from C alone: no frame of ours is below the command's."""
    held = set(sys.modules)
    from _functools import partial
    from _operator import itemgetter, methodcaller

    first, main, clean = Step(), Step(), Step()
    first.run = partial(wait, main, clean)
    clean.run = bool

    class Steps:
        """Calls run of what it is asked for, without an argument."""

        __getitem__ = methodcaller("run")

    in_turn = property(itemgetter(first, main, clean))
    ignoring = property(partial(in_turn.__get__, Steps()))
    runpy = type(sys)("runpy")
    runpy._run_module_as_main = ignoring.__get__
    release(held)
    sys.modules["runpy"] = runpy


def leave():
    """Takes this file's folder off the path again, so that the user's own sitecustomize is found."""
    here = __file__.rpartition("\\")[0]
    sys.path[:] = [entry for entry in sys.path if entry != here]
    sys.path_importer_cache.pop(here, None)
    del sys.modules["sitecustomize"]


def end_for_own_code():
    """Ends this process if the user has a sitecustomize or usercustomize: that code is to see the command, not this process."""
    import nt
    import site
    from _frozen_importlib_external import PathFinder

    for name in ("sitecustomize", "usercustomize") if site.ENABLE_USER_SITE else ("sitecustomize",):
        if spec := PathFinder.find_spec(name):
            say("site-code " + (spec.origin or name), imported())
            nt._exit(1)


leave()
end_for_own_code()
if sys.version_info[:2] == (3, 12) and sys.implementation.name == "cpython":
    install()
import sitecustomize
