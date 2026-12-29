# Runs as the signed-in account. Only the approved command runs as root.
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

if [ "$1" = password ]; then
    # The FIFO is private to this invocation and contains no file data.
    # Only the first askpass can read it, even if sudo asks again.
    mkfifo "$work/input"
    cat > "$work/askpass" <<'ASKPASS'
#!/bin/sh
dir=${0%/*}
mkdir "$dir/read" 2>/dev/null || exit 1
exec /bin/cat "$dir/input"
ASKPASS
    chmod 700 "$work/askpass"
    export SUDO_ASKPASS="$work/askpass"
    exec 3<&0
    cat <&3 > "$work/input" &
    writer=$!
    exec 3<&-
    mode=-A
else
    mode=-n
fi
exec </dev/null
shift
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
# Ignore any cached authentication and leave none behind for another call.
/usr/bin/sudo -k "$mode" -- "$@"
