"""The privileged half. Only supervisor messages carry the call's random tag."""
import select
import time


def write(fd, data):
    try:
        while data:
            data = data[os.write(fd, data):]
    except BrokenPipeError:
        # Keep draining a package manager even after loss of SSH.
        pass


def report(message):
    write(2, b"\x1e" + tag + b":" + message.encode("ascii") + b"\n")


def drain_detached(pipes):
    # An inherited descriptor must not keep SSH waiting, nor should
    # closing the connection give the service SIGPIPE on its next write.
    if os.fork() == 0:
        os.setsid()
        for fd in (0, 1, 2):
            os.close(fd)
        while pipes:
            for fd in select.select(list(pipes), [], [])[0]:
                if not os.read(fd, 65536):
                    del pipes[fd]
        os._exit(0)


def supervise(kind, original, command):
    if not os.access(original, os.X_OK):
        raise PermissionError("The requested program cannot be executed.")
    # An unversioned executable must still be a binary after authentication.
    if kind == "command" and command[0] == original:
        with open(original, "rb", opener=lambda p, f: os.open(p, f | os.O_NONBLOCK)) as program:
            if program.read(2) == b"#!":
                raise ValueError("The command changed before it could run.")
    report("ready")
    if os.read(0, 1) != b"G" or select.select([0], [], [], 0)[0]:
        report("refused")
        return 1
    out, stdout = os.pipe()
    err, stderr = os.pipe()
    pipes = {out: 1, err: 2}
    try:
        job = start_session(command, stdout=stdout, stderr=stderr)
    except OSError:
        report("refused")
        raise
    os.close(stdout)
    os.close(stderr)
    report("started")
    stopping = False

    def pump(wait):
        nonlocal stopping
        inputs = list(pipes)
        if not stopping:
            inputs.append(0)
        if not inputs:
            time.sleep(wait)
            return
        for fd in select.select(inputs, [], [], wait)[0]:
            if fd == 0:
                stopping = True
                if not job.exited() and job.signal_group(signal.SIGINT):
                    report("ending")
                continue
            data = os.read(fd, 16384)
            if data:
                write(pipes[fd], data)
            else:
                os.close(fd)
                del pipes[fd]

    deadline = None
    while not job.exited():
        pump(0.02)
        if stopping:
            if deadline is None:
                deadline = time.monotonic() + 900
            if time.monotonic() >= deadline:
                break

    # Keep the leader unreaped until the last signal. Adopted children
    # can be in other groups and can hand us replacements as they exit.
    job.signal_group(signal.SIGTERM)
    until = time.monotonic() + 60
    while True:
        if time.monotonic() >= until:
            job.signal_group(signal.SIGKILL)
            while not job.exited():
                pump(0.02)
            while job.visit_adopted(signal.SIGKILL):
                pump(0.02)
            break
        if job.exited():
            remaining = job.visit_adopted(signal.SIGTERM)
            if remaining is None:
                # macOS has no subreaper. Check the anchored group until
                # it disappears or the deadline forces its last signal.
                remaining = job.signal_group(0)
            if not remaining:
                break
        pump(0.02)

    # After release, EOF can end collection but must never signal a PID.
    stopping = True
    code = job.reap_leader()
    if code < 0:
        code = 128 - code
    report(str(code))
    until = time.monotonic() + 1
    while pipes and time.monotonic() < until:
        pump(0.02)
    if pipes:
        drain_detached(pipes)
    else:
        report("complete")
    return code


tag = sys.argv[1].encode("ascii")
try:
    sys.exit(supervise(sys.argv[2], sys.argv[3], sys.argv[4:]))
except (ValueError, OSError) as error:
    sys.exit(str(error))
