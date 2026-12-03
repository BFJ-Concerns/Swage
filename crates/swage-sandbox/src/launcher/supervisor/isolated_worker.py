"""Enter a prepared worker view and reap its private PID namespace."""

import ctypes
import os
from pathlib import Path
import select
import signal
import subprocess
import sys

directory = Path(sys.argv[1])
uid, gid = map(int, sys.argv[2:])
root = directory / "root"
libc = ctypes.CDLL(None, use_errno=True)


def prctl(option, value):
    if libc.prctl(option, value, 0, 0, 0):
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error))


def mount(*args):
    subprocess.run(("/usr/bin/mount", *args), check=True, stdin=subprocess.DEVNULL)


network = os.open(directory / "net", os.O_RDONLY | os.O_CLOEXEC)
try:
    os.setns(network, os.CLONE_NEWNET)
finally:
    os.close(network)

os.unshare(os.CLONE_NEWNS | os.CLONE_NEWIPC)
mount("--make-rprivate", "/")
for source, target in (
    ("worker.sock", "run/swage/worker.sock"),
    ("startup.json", "run/swage/startup.json"),
    ("egress.sock", "run/swage/egress.sock"),
    ("git.sock", "run/swage/git.sock"),
    ("gitconfig", "home/tool/.gitconfig"),
    ("package", "run/swage/plugin"),
):
    entry = directory / source
    if entry.exists():
        destination = root / target
        if entry.is_dir():
            destination.mkdir()
        else:
            destination.touch(exist_ok=False)
        mount("--bind", "-o", "ro,nosuid,nodev", entry, destination)
for name in ("null", "zero", "random", "urandom"):
    destination = root / "dev" / name
    destination.touch()
    mount("--bind", "-o", "nosuid,noexec", f"/dev/{name}", destination)

os.unshare(os.CLONE_NEWPID)
pid = os.fork()
if pid == 0:
    try:
        os.close(0)
        os.dup2(os.open("/dev/null", os.O_RDONLY), 0)
        # Mount proc after entering the new PID namespace.
        mount("-t", "proc", "-o", "nosuid,nodev,noexec", "proc", root / "proc")
        os.chroot(root)
        os.chdir("/work")
        os.setgroups([])
        for capability in range(64):
            try:
                prctl(24, capability)  # PR_CAPBSET_DROP
            except OSError as error:
                if error.errno == 22:  # Beyond the running kernel's last capability.
                    break
                raise
        prctl(38, 1)  # PR_SET_NO_NEW_PRIVS
        os.setgid(gid)
        os.setuid(uid)
        prctl(1, signal.SIGKILL)  # PR_SET_PDEATHSIG
        os.execve("/usr/bin/swage", ["swage", "--leased-tool-worker"],
                  {"HOME": "/home/tool", "PATH": "/usr/bin:/bin"})
    except BaseException as error:
        print(error, file=sys.stderr)
        os._exit(1)

print(pid, flush=True)
os.close(1)

# EOF on the lease pipe also covers an abruptly lost supervisor. A worker is
# PID 1 in its namespace, so killing it terminates its whole process tree.
pidfd = os.pidfd_open(pid)
lifetime = select.poll()
lifetime.register(0, select.POLLIN)
lifetime.register(pidfd, select.POLLIN)
if any(fd == 0 for fd, _ in lifetime.poll()):
    try:
        os.kill(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
os.close(pidfd)
_, status = os.waitpid(pid, 0)
if os.WIFSIGNALED(status):
    signo = os.WTERMSIG(status)
    if signo not in (signal.SIGKILL, signal.SIGSTOP):
        signal.signal(signo, signal.SIG_DFL)
    os.kill(os.getpid(), signo)
os._exit(os.WEXITSTATUS(status))
