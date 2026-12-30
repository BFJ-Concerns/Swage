"""Process ownership for one administrator command, on its target.

Embed as fixed source in the local and SSH launchers alike. Run with a
trusted target Python 3.9+ in isolated mode (-I -S -c), with argv separate
and stdin reserved for control. The sole waiter is this single-threaded
supervisor. Run it once per command, with no other children. Keep relays
and authentication outside the command session.

Observe exit before collecting the last output. Call reap_leader only
after the last signal. A new session (setsid or a service manager) owns
its own lifetime even if it inherited an output pipe.
"""

import errno
import os
import signal
import subprocess
import sys


class CommandSession:
    def __init__(self, argv, *, stdout, stderr):
        # No automatic reaping. Until wait, the leader's PID cannot be
        # reused to create an unrelated group with the same number.
        signal.signal(signal.SIGCHLD, signal.SIG_DFL)
        self._leader = subprocess.Popen(
            argv, stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr,
            start_new_session=True, close_fds=True,
        )

    @property
    def _session(self):
        if self._leader.returncode is not None:
            raise RuntimeError("command session already released")
        return self._leader.pid

    def signal_group(self, sig):
        """Whether the kernel accepted a signal to the anchored group.
        This does not establish delivery to a live command or its exit.
        """
        try:
            os.killpg(self._session, sig)
        except ProcessLookupError:
            return False
        return True

    def reap_leader(self):
        """Release the group identity and return the command's own status."""
        return self._leader.wait()


class LinuxSession(CommandSession):
    _children = "/proc/thread-self/children"

    def __init__(self, *args, **kwargs):
        import ctypes

        # Adopt orphans before any command code can fork. Fail before
        # launch if this target cannot enumerate the children we own.
        libc = ctypes.CDLL(None, use_errno=True)
        PR_SET_CHILD_SUBREAPER = 36
        if libc.prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0:
            error = ctypes.get_errno()
            raise OSError(error, os.strerror(error))
        with open(self._children, "rb") as children:
            children.read()
        self._asked_to_exit = set()
        self._pidfds = hasattr(os, "pidfd_open") and hasattr(signal, "pidfd_send_signal")
        super().__init__(*args, **kwargs)

    def exited(self):
        return os.waitid(os.P_PID, self._session,
                         os.WEXITED | os.WNOHANG | os.WNOWAIT) is not None

    def visit_adopted(self, sig):
        """One pass over direct children, including newly orphaned groups.

        True requires another pass, even after a reap. A departing
        child can hand us another child during this pass. False means
        only detached children or the unreaped leader remain. After
        signalling the group, visit with TERM on every pass. Newly
        adopted jobs outside the group need their own signal, once.
        """
        if not self.exited():
            raise RuntimeError("the command can still create more children")
        again = False
        with open(self._children, "rb") as children:
            pids = [int(pid) for pid in children.read().split()]
        for pid in pids:
            if pid == self._session:
                continue
            # waitpid establishes parentage. A live direct child stays
            # ours (even as a zombie) until this supervisor reaps it.
            if os.waitpid(pid, os.WNOHANG)[0]:
                self._asked_to_exit.discard(pid)
                again = True
                continue
            try:
                if os.getsid(pid) != self._session:
                    continue
                if sig == signal.SIGTERM:
                    if pid not in self._asked_to_exit:
                        if os.getpgid(pid) != self._session:
                            self._signal_child(pid, sig)
                        self._asked_to_exit.add(pid)
                else:
                    self._signal_child(pid, sig)
            except ProcessLookupError:
                # Reap on the next pass, along with any replacements.
                pass
            again = True
        return again

    def _signal_child(self, pid, sig):
        if self._pidfds:
            try:
                fd = os.pidfd_open(pid)
            except OSError as error:
                if error.errno != errno.ENOSYS:
                    raise
                self._pidfds = False
            else:
                try:
                    return signal.pidfd_send_signal(fd, sig)
                finally:
                    os.close(fd)
        # Even without pidfds this is our unreaped direct child. No
        # other thread can release its identity between wait and kill.
        os.kill(pid, sig)


class DarwinSession(CommandSession):
    """Only the anchored group can be signalled on macOS. Other groups
    cannot be certified gone. A process list supplies no signalling rights.
    """

    def visit_adopted(self, sig):
        return None  # No subreaper. Never report a verified empty session.

    def exited(self):
        import select

        # Popen.poll would reap the leader. Watch for exit without
        # releasing its identity, including an exit before registration.
        event = select.kevent(self._session, filter=select.KQ_FILTER_PROC,
                              flags=select.KQ_EV_ADD | select.KQ_EV_ONESHOT,
                              fflags=select.KQ_NOTE_EXIT)
        with select.kqueue() as queue:
            try:
                events = queue.control([event], 1, 0)
            except ProcessLookupError:
                return True
            for event in events:
                if event.flags & select.KQ_EV_ERROR:
                    if event.data == errno.ESRCH:
                        return True
                    raise OSError(event.data, os.strerror(event.data))
                if event.fflags & select.KQ_NOTE_EXIT:
                    return True
            return False


def start_session(argv, *, stdout, stderr):
    """Choose on the target. Do not fall back to scanning unrelated PIDs."""
    platform = {"linux": LinuxSession, "darwin": DarwinSession}[sys.platform]
    return platform(argv, stdout=stdout, stderr=stderr)
