# Prepare the command and password as the signed-in account.
set -eu
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH
cd /
umask 077

digest() {
    test -f "$1" && test -r "$1" || exit 1
    if command -v sha384sum >/dev/null; then
        sha384sum < "$1"
    else
        shasum -a 384 < "$1"
    fi
}

has_interpreter() {
    # Read the two bytes of #! without putting binary data in a variable.
    bytes=$(od -An -tx1 -N2 < "$1") || exit 1
    [ "$(printf '%s' "$bytes" | tr -d '[:space:]')" = 2321 ]
}

# A command can itself be a script, or pass a file to a shell. Probe
# only the paths, never the rest of the arguments or the password.
command_version() {
    test -f "$1" && test -r "$1" || exit 1
    if has_interpreter "$1"; then
        digest "$1"
    elif [ -n "$2" ]; then
        digest "$2"
    else
        case $1 in
            *.sh) digest "$1" ;;
            *) echo binary ;;
        esac
    fi
}

case $1 in
    digest) digest "$2"; exit ;;
    inspect) command_version "$2" "$3"; exit ;;
esac

work=$(mktemp -d "${TMPDIR:-/tmp}/swage-command.XXXXXXXX")
writer=
cleanup() {
    if [ -n "$writer" ]; then
        kill "$writer" 2>/dev/null || :
        wait "$writer" 2>/dev/null || :
    fi
    rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 1' INT TERM HUP

mode=$1
incomplete=$2
shift 2
if [ "$1" = script ]; then
    test -f "$2" && cat "$2" > "$work/script" || exit 1
    current=$(digest "$work/script")
    if [ "${current%% *}" != "$3" ]; then
        echo 'The script changed before it could run.' >&2
        exit 1
    fi
    if has_interpreter "$work/script"; then
        chmod 700 "$work/script"
        set -- "$work/script"
    else
        set -- /bin/sh "$work/script"
    fi
else
    # Keep the original executable path for sudoers, $0 and tools that
    # find their installation relative to it. Check the version again
    # after the person answers, including a binary replaced by a script.
    current=$(command_version "$4" "$3")
    if [ "${current%% *}" != "$2" ]; then
        echo 'The command changed before it could run.' >&2
        exit 1
    fi
    shift 3
fi
# Check the account may run this exact command as well as the supervisor.
# -l never runs a command. Neither invocation uses or caches authentication.
if [ "$mode" = password ]; then
    unset password
    IFS= read -r password
    printf '%s\n' "$password" | /usr/bin/sudo -k -S -p '' -l -- "$@" >/dev/null

    # Only the first askpass can read the private FIFO. The password is
    # already off the control stream before sudo and the watcher start.
    mkfifo "$work/input"
    cat > "$work/askpass" <<'ASKPASS'
#!/bin/sh
dir=${0%/*}
mkdir "$dir/read" 2>/dev/null || exit 1
exec /bin/cat "$dir/input"
ASKPASS
    chmod 700 "$work/askpass"
    export SUDO_ASKPASS="$work/askpass"
    printf '%s\n' "$password" > "$work/input" &
    writer=$!
    unset password
    mode=-A
else
    /usr/bin/sudo -k -n -l -- "$@" </dev/null >/dev/null
    mode=-n
fi

# Only the privileged supervisor can signal the command. Job control
# gives it a separate group on Linux and macOS. Keep the two output
# readers outside that group. Even if SSH or the gateway disappears,
# a package script writing its progress must not die of SIGPIPE.
/usr/bin/sudo -k "$mode" -- /bin/bash --noprofile --norc -p -c '
    set -m
    incomplete=$1
    shift
    # SSH waits for EOF on both streams before returning a status.
    # Use named jobs for the relays so they can be stopped separately
    # if a service in another session inherits an output descriptor.
    relay() {
        set +m
        # The trap waits for cat to end, so once a relay has been waited
        # for, nothing is left that could write to the reply.
        trap exit TERM
        cat || exec cat >/dev/null
    }
    pipes=$(mktemp -d /tmp/swage-output.XXXXXXXX) || exit 1
    mkfifo "$pipes/out" "$pipes/err" || { rm -rf "$pipes"; exit 1; }
    # Job control lets Bash report on a job whenever it likes, not only
    # during wait. Keep its own messages out of the reply altogether:
    # from here only what is written to 5 reaches standard error.
    exec 5>&2 2>/dev/null
    relay < "$pipes/out" 5>&- &
    out=$!
    relay < "$pipes/err" >&5 5>&- &
    err=$!
    exec 3>"$pipes/out" 4>"$pipes/err"
    rm -rf "$pipes"

    if read -r -t 0; then exit 1; fi
    "$@" </dev/null >&3 2>&4 3>&- 4>&- 5>&- &
    job=$!
    # A caught signal interrupts wait without ending the supervisor.
    # Use it only at the deadline so a quick exit is reported at once.
    trap : USR1
    (
        # Keep the timer in this watcher group. Both go away when
        # the command returns, even if the grace period just began.
        set +m
        # A lost reply pipe must not take the deadline with it.
        trap "" PIPE
        # A dropped call or gateway gives EOF. An attended Stop sends
        # a receipt to return only once the group was signalled.
        IFS= read -r receipt || receipt=
        if kill -INT -- "-$job"; then
            if [[ -n $receipt ]]; then printf "%s\n" "$receipt" >&5; fi
            # APT and pacman handle INT between operations, and RPM
            # can defer it while holding its transaction lock.
            sleep 900
            kill -USR1 "$$"
        fi
    ) <&0 &
    watcher=$!
    wait "$job"
    status=$?
    trap "" USR1
    kill -TERM -- "-$watcher"
    wait "$watcher"

    # On Linux, kill -0 also sees dead children left by a container
    # init that does not reap them. Keep the normal deadline unless
    # we find the group and every member has already exited.
    only_zombies() {
        [[ -r /proc/self/stat ]] || return 1
        local file stat state parent group found=0
        for file in /proc/[0-9]*/stat; do
            stat=$(<"$file") || continue
            # The name in parentheses can contain spaces and even ")".
            read -r state parent group _ <<< "${stat##*) }"
            [[ $group == "$job" ]] || continue
            [[ $state == Z ]] || return 1
            found=1
        done
        (( found ))
    }

    # A shell can return while background children still hold its
    # output. Such children often ignore INT. Ask the remaining group
    # to terminate even on ordinary exit, then enforce the deadline.
    if kill -TERM -- "-$job"; then
        until_time=$((SECONDS + 60))
        while kill -0 -- "-$job"; do
            only_zombies && break
            if (( SECONDS >= until_time )); then
                kill -KILL -- "-$job"
                break
            fi
            sleep 0.1
        done
    fi
    # Keep both relays alive until the command group has finished.
    # Allow a second for buffered output, then close just the relays.
    exec 3>&- 4>&-
    for ((i=0; i<20; i++)); do
        kill -0 "$out" || kill -0 "$err" || break
        sleep 0.05
    done
    # The gateway knows the marker by its place at the very end of the
    # stream, so write it only when both relays have gone.
    if kill -TERM -- "-$out" "-$err"; then
        wait "$out" "$err"
        printf "%s" "$incomplete" >&5
    fi
    exit "$status"
' swage "$incomplete" "$@"
