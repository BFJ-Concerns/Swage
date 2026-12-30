"""Run as the signed-in account. Never give the command the control pipe."""
import contextlib
import hashlib
import os
import re
import select
import shlex
import signal
import stat
import subprocess
import sys
import tempfile

os.chdir("/")
os.umask(0o077)
os.environ["PATH"] = "/usr/bin:/bin:/usr/sbin:/sbin"


def stopping(wait=0):
    return bool(select.select([0], [], [], wait)[0])


def regular(path):
    # Do not block on a FIFO substituted during a check.
    fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK)
    if not stat.S_ISREG(os.fstat(fd).st_mode):
        os.close(fd)
        raise ValueError("Expected a regular file.")
    return os.fdopen(fd, "rb")


def version(program, operand, copy=None):
    with regular(program) as executable:
        shebang = executable.read(2) == b"#!"
        if not shebang and operand is None and not program.endswith(".sh"):
            return "binary", None
        path = program if shebang or operand is None else operand
        executable.seek(0)
        source = executable if path == program else regular(path)
        with source:
            digest = hashlib.sha384()
            header = None
            while True:
                if stopping():
                    raise SystemExit(1)
                block = source.read(131072)
                if not block:
                    break
                if header is None:
                    header = block[:256].partition(b"\n")[0]
                digest.update(block)
                if copy is not None:
                    copy.write(block)
            return digest.hexdigest(), (header or b"") if path == program else None


def needs_script_operand(shell):
    # A dot command would itself be the one command in onecmd mode,
    # would never run in parse-only modes, and cannot load an absolute
    # path in restricted Bash. Let the shell read the file directly.
    enabled = set()
    options = iter(shell[1:])
    for option in options:
        if option in ("--pretty-print", "--dump-strings", "--dump-po-strings", "--restricted"):
            return True
        if option in ("--rcfile", "--init-file"):
            next(options, None)
        if not re.fullmatch(r"[-+][a-zA-Z]+", option):
            continue
        flags = set(option[1:])
        if option.endswith(("o", "O")):
            name = next(options, None)
            if name == "noexec":
                flags.add("n")
            elif name == "onecmd":
                flags.add("t")
        if option.startswith("-"):
            enabled.update(flags)
        else:
            enabled.difference_update(flags)
    return not enabled.isdisjoint("ntrD")


def snapshot(work, kind, expected, index, argv):
    # Resolve as the caller, before sudo. Only the private bytes we
    # measured are passed to the interpreter after authentication.
    path = os.path.join(work, "script")
    with open(path, "xb") as copy:
        operand = argv[index] if index else (argv[0] if kind == "script" else None)
        actual, header = version(argv[0], operand, copy)
    if actual != expected:
        raise ValueError("The script changed before it could run.")
    if actual == "binary":
        return argv, argv
    os.chmod(path, 0o700)
    if kind == "script":
        command = [path] if header.startswith(b"#!") else ["/bin/sh", path]
        return command, command
    # Keep the original $0 and positional arguments for shell scripts.
    # The dot command reads the snapshot without putting its body in argv.
    if header is None:
        shell = argv[:index]
        args = argv[index:]
    elif not header.startswith(b"#!") and b"\0" not in header:
        # Bash used to handle an executable .sh with no interpreter.
        shell, args = ["/bin/bash"], argv
    else:
        shell = os.fsdecode(header[2:]).strip().split(maxsplit=1)
        shells = ("sh", "bash", "dash")
        paths = tuple(directory + name for directory in ("/bin/", "/usr/bin/") for name in shells)
        if shell and shell[0] in ("/bin/env", "/usr/bin/env"):
            # Leave PATH lookup and -S splitting to env. Only recognise
            # plain shell names and simple flags that still read a file.
            option = shell[1] if len(shell) == 2 else ""
            split = re.fullmatch(r"-S\s+(\S+)(?:\s+-[eux]+)*", option)
            name = split[1] if split else option
            if name not in shells + paths:
                return argv, [path, *argv[1:]]
        elif not shell or shell[0] not in paths:
            return argv, [path, *argv[1:]]
        args = argv
    if needs_script_operand(shell):
        return argv, [*shell, path, *args[1:]]
    if shell[-1] in ("--", "-"):
        shell.pop()
    return argv, [*shell, "-c", ". " + shlex.quote(path), *args]


def stop_setup(child):
    # The child is an unreaped session leader and has received no launch
    # byte. Give sudo a chance to end authentication, but never wait on it.
    child.stdin.close()
    os.killpg(child.pid, signal.SIGTERM)
    try:
        child.wait(timeout=0.2)
    except subprocess.TimeoutExpired:
        os.killpg(child.pid, signal.SIGKILL)


def check(command, password):
    # The policy check can itself wait for authentication. No work is
    # launched from this process. Keep its identity until we finish signalling.
    if stopping():
        raise SystemExit(1)
    mode = ["-S", "-p", ""] if password else ["-n"]
    with subprocess.Popen(["/usr/bin/sudo", "-k", *mode, "-l", "--", *command],
                          stdin=subprocess.PIPE, stdout=subprocess.DEVNULL,
                          start_new_session=True) as child:
        if password:
            child.stdin.write(password)
        child.stdin.close()
        while child.poll() is None:
            if stopping(0.02):
                stop_setup(child)
                raise SystemExit(1)
        if child.returncode:
            raise SystemExit(1)


@contextlib.contextmanager
def askpass(work, password):
    if not password:
        yield "-n"
        return
    fifo = os.path.join(work, "input")
    os.mkfifo(fifo)
    helper = os.path.join(work, "askpass")
    with open(helper, "x") as script:
        script.write("""#!/bin/sh
dir=${0%/*}
mkdir "$dir/read" 2>/dev/null || exit 1
IFS= read -r value < "$dir/input" || exit 1
printf '%s\\n' "$value"
""")
    os.chmod(helper, 0o700)
    os.environ["SUDO_ASKPASS"] = helper
    # Hold one short line until the single-use reader opens. No writer
    # process remains blocked if sudo never needs a password.
    fd = os.open(fifo, os.O_RDWR | os.O_NONBLOCK)
    try:
        os.write(fd, password)
        yield "-A"
    finally:
        os.close(fd)


def run(mode, supervisor, tag, kind, expected, index, *argv):
    password = sys.stdin.buffer.raw.readline(512) if mode == "password" else None
    if password is not None and not password.endswith(b"\n"):
        raise SystemExit(1)
    if stopping():
        return
    with tempfile.TemporaryDirectory(prefix="swage-command.") as work:
        original, command = snapshot(work, kind, expected, int(index), list(argv))
        check(original, password)
        if original != command:
            check(command, password)
        if stopping():
            return
        with askpass(work, password) as option:
            args = ["/usr/bin/sudo", "-k", option, "--", "/usr/bin/python3",
                    "-I", "-S", "-c", supervisor, tag, kind, original[0], *command]
            with subprocess.Popen(args, stdin=subprocess.PIPE,
                                  start_new_session=True) as child:
                # Until the privileged supervisor asks and the gateway
                # answers, even a disconnected SSH client can start nothing.
                while child.poll() is None:
                    if stopping(0.02):
                        if os.read(0, 1) != b"G":
                            stop_setup(child)
                            return
                        child.stdin.write(b"G")
                        child.stdin.flush()
                        break
                while child.poll() is None:
                    if stopping(0.01):
                        child.stdin.close()
                        break
                raise SystemExit(child.wait())


try:
    mode = sys.argv[1]
    if mode in ("inspect", "digest"):
        program = sys.argv[2]
        operand = program if mode == "digest" else sys.argv[3] or None
        print(version(program, operand)[0])
    else:
        run(*sys.argv[1:])
except (OSError, ValueError) as error:
    sys.exit(str(error))
