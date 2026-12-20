"""Name the algorithm of everything Swage protects with a hash or a key in a
data root, and fail on one Swage's lines on cryptography do not allow.

    python3 scripts/data-root-algorithms.py <data root>

The data root is one a gateway has used, running or stopped; nothing in it is
written. Each digest's algorithm is read by taking the digest again from what
it protects, under each algorithm it could be, wherever the protected bytes
are still in the data root. Where they are not, the digest's own form names
it: the field it is kept in, or its length. Each line says which.

A hash that protects something must be SHA-384 or SHA-512. A public-key
algorithm Swage chooses for a key, certificate or signature it makes for
itself must be post-quantum, or else P-384 or P-521. Swage makes one key for
itself, the symmetric key its managed secrets are encrypted with, and no
public key, certificate or signature. A key or certificate found in the
`secrets` directory beside that key is the operator's, which keeps the
algorithm the operator chose: each one is read with `openssl`, or an SSH key
with `ssh-keygen`, and named, and none fails the check.

Exit status: 0 when every algorithm read is allowed, 1 when one is not, 2
when the data root cannot be read. A digest, file or key that cannot be read
is reported as unread and does not fail the check, nor does a digest the data
root keeps only as a record and checks nothing against: a managed secret's fingerprint marked
unconfirmed when its store was carried forward, and a settled question's.
"""

import base64
import hashlib
import json
import os
import re
import sqlite3
import stat
import struct
import subprocess
import sys
from pathlib import Path

STORE_FILE = "swage.db"
MANAGED_KEY_ENV = "SWAGE_MANAGED_SECRET_KEY"
MANAGED_KEY_FILE = Path("secrets") / "managed-secret.key"
# The gateway refuses to start on a managed secret key of any other size.
MANAGED_KEY_BYTES = 32
UNCONFIRMED_PREFIX = "unconfirmed:"

# Candidate algorithms, strongest first, so a digest's algorithm is the first
# under which it is taken again.
CANDIDATES = ("sha512", "sha384", "sha256", "sha1", "md5")
ALLOWED_HASHES = {"sha384", "sha512"}
BY_LENGTH = {128: "sha512", 96: "sha384", 64: "sha256", 40: "sha1", 32: "md5"}
HASH_NAMES = {
    "sha512": "SHA-512",
    "sha384": "SHA-384",
    "sha256": "SHA-256",
    "sha1": "SHA-1",
    "md5": "MD5",
}

# The bounds Swage's skill bundle digest takes a bundle within.
BUNDLE_BYTES = 64 * 1024 * 1024
BUNDLE_ENTRIES = 4096
BUNDLE_DEPTH = 32


class Report:
    def __init__(self):
        self.allowed = 0
        self.refused = 0
        self.unread = 0
        self.kept = 0
        self.operator = 0

    def line(self, verdict, what, algorithm, how):
        if verdict == "allowed":
            self.allowed += 1
        elif verdict == "refused":
            self.refused += 1
        elif verdict == "kept":
            self.kept += 1
        elif verdict == "operator":
            self.operator += 1
        else:
            self.unread += 1
        print(f"{verdict:8} {what}: {algorithm} ({how})")

    def digest(self, what, algorithm, how):
        if algorithm is None:
            self.line("unread", what, "unknown", how)
        else:
            verdict = "allowed" if algorithm in ALLOWED_HASHES else "refused"
            self.line(verdict, what, HASH_NAMES[algorithm], how)


def taken_again(digest, candidates, truncate=None):
    """The algorithm under which one of `candidates` (bytes) has `digest`."""
    digest = digest.lower()
    for algorithm in CANDIDATES:
        for data in candidates:
            taken = hashlib.new(algorithm, data).hexdigest()
            if truncate is not None:
                taken = taken[:truncate]
            if taken == digest:
                return algorithm
    return None


def by_form(digest):
    if re.fullmatch(r"[0-9a-fA-F]+", digest or ""):
        return BY_LENGTH.get(len(digest))
    return None


def open_store(root):
    path = root / STORE_FILE
    try:
        os.stat(path)
    except OSError as error:
        if not absent(error):
            raise
        raise SystemExit(f"{path}: no store; is {root} a Swage data root?")
    uri = f"file:{path}?mode=ro"
    return sqlite3.connect(uri, uri=True)


def table_exists(conn, name):
    return (
        conn.execute(
            "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?", (name,)
        ).fetchone()
        is not None
    )


def read_regular_file(path):
    """The bytes of the regular file at `path`, following links. Anything
    else there raises OSError: it is opened without waiting, so a pipe or
    a device is refused rather than read from."""
    descriptor = os.open(path, os.O_RDONLY | os.O_NONBLOCK)
    with os.fdopen(descriptor, "rb") as handle:
        if not stat.S_ISREG(os.fstat(descriptor).st_mode):
            raise OSError(0, "not a regular file", str(path))
        return handle.read()


def absent(error):
    """Whether `error` says nothing is at a path."""
    return isinstance(error, (FileNotFoundError, NotADirectoryError))


def managed_key(root):
    """The managed secret key's bytes, where they were read, and why they
    could not be: (None, None, None) where the data root holds no key."""
    encoded = os.environ.get(MANAGED_KEY_ENV)
    where = f"${MANAGED_KEY_ENV}"
    if encoded is None:
        path = root / MANAGED_KEY_FILE
        where = str(path)
        try:
            encoded = read_regular_file(path).decode()
        except OSError as error:
            # A link to nothing is there to be read and cannot be, as the
            # gateway finds it at start.
            if absent(error) and not os.path.lexists(path):
                return None, None, None
            return None, where, error.strerror
        except UnicodeDecodeError:
            return None, where, "not base64 text"
    text = encoded.strip()
    try:
        key = base64.b64decode(text, validate=True)
    except ValueError:
        return None, where, "not base64 text"
    # The gateway's decoder refuses padding or unused bits that do not
    # match the bytes' own encoding, which Python's accepts.
    if base64.b64encode(key).decode() != text:
        return None, where, "not base64 in the one form the gateway reads"
    if len(key) != MANAGED_KEY_BYTES:
        return (
            None,
            where,
            f"decodes to {len(key)} bytes where the gateway takes only {MANAGED_KEY_BYTES}",
        )
    return key, where, None


def check_managed_secrets(conn, root, report):
    key, where, unread = managed_key(root)
    if unread is not None:
        report.line("unread", f"managed secret key at {where}", "unknown", unread)
    if key is not None:
        # The key is symmetric; the lines on public-key algorithms do not
        # reach it, and it is named so that a reader sees what it is.
        report.line(
            "allowed",
            f"managed secret key at {where}",
            f"symmetric, {len(key) * 8} bits",
            "read from the key",
        )
    if not table_exists(conn, "managed_secret_values"):
        return
    rows = conn.execute(
        "SELECT secret_id, algorithm, key_source FROM managed_secret_values ORDER BY secret_id"
    ).fetchall()
    for secret, cipher, key_source in rows:
        report.line(
            "allowed",
            f"managed secret {secret} encryption",
            cipher,
            "named by the stored row",
        )
        fingerprint = key_source.removeprefix(UNCONFIRMED_PREFIX).rsplit(":", 1)[-1]
        what = f"managed secret {secret} key fingerprint"
        if key_source.startswith(UNCONFIRMED_PREFIX):
            # A row carried forward without its key keeps the release's
            # fingerprint as a record; the store reads it with the current
            # key, which the cipher accepts or refuses, and checks nothing
            # against the fingerprint.
            algorithm = taken_again(fingerprint, [key], truncate=len(fingerprint)) if key else None
            named = HASH_NAMES[algorithm] if algorithm else "unknown"
            report.line(
                "kept",
                what,
                named,
                "the release's record of the key, unconfirmed when carried; it protects nothing",
            )
            continue
        if key is None:
            report.digest(what, None, "no managed secret key in the data root to take it from")
            continue
        algorithm = taken_again(fingerprint, [key], truncate=len(fingerprint))
        if algorithm is None:
            report.digest(what, None, "taken under another key than the data root's")
        else:
            report.digest(what, algorithm, "taken again from the managed secret key")


def replay_envelope(model_result):
    """The compact replay envelope a tool call's model replay ends with."""
    last = model_result.rsplit("\n", 1)[-1]
    try:
        envelope = json.loads(last)
    except ValueError:
        return None
    if isinstance(envelope, dict) and envelope.get("kind") == "tool_result":
        return envelope
    return None


def check_replay_digests(conn, report):
    if not table_exists(conn, "tool_calls"):
        return
    rows = conn.execute(
        "SELECT id, result, model_result FROM tool_calls "
        "WHERE model_result LIKE '%\"tool_result\"%' ORDER BY id"
    ).fetchall()
    for call, result, model_result in rows:
        envelope = replay_envelope(model_result or "")
        if envelope is None:
            continue
        fields = [name for name in HASH_NAMES if name in envelope]
        what = f"tool call {call} replay digest"
        if not fields:
            continue
        field = fields[0]
        digest = str(envelope[field])
        candidates = [text.encode() for text in (result, envelope.get("preview")) if text]
        algorithm = taken_again(digest, candidates)
        if algorithm is not None:
            report.digest(what, algorithm, "taken again from the stored result")
        else:
            # The digest is of the result as the model was given it, which
            # may differ from the stored one by masked credentials.
            named = field if by_form(digest) == field else None
            report.digest(
                what,
                named,
                f"named by its field `{field}` and its length; the stored result is not the text it was taken of",
            )


def canonical_json(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()


def check_journal_hashes(conn, report):
    if not table_exists(conn, "workflow_journal"):
        return
    rows = conn.execute(
        "SELECT id, args_hash, request_json FROM workflow_journal ORDER BY run_id, seq"
    ).fetchall()
    for entry, digest, request in rows:
        what = f"workflow journal entry {entry} request hash"
        if not digest:
            continue
        candidates = []
        try:
            value = json.loads(request) if request else None
        except ValueError:
            value = None
        if value is not None:
            candidates.append(canonical_json(value))
            if isinstance(value, dict):
                # The gateway records an agent call with fields it adds after
                # hashing the request.
                made = {
                    key: field
                    for key, field in value.items()
                    if key not in ("provider_route", "catalogue_model", "admission_refused")
                }
                candidates.append(canonical_json(made))
        algorithm = taken_again(digest, candidates)
        if algorithm is not None:
            report.digest(what, algorithm, "taken again from the stored request")
        else:
            report.digest(
                what,
                by_form(digest),
                "named by its length; the stored request does not give the bytes it was taken of",
            )


def bundle_digest(directory, algorithm):
    """A skill bundle's digest as Swage takes it, or None outside its bounds.
    A file that cannot be read raises OSError."""
    hasher = hashlib.new(algorithm)
    budget = {"bytes": BUNDLE_BYTES, "entries": BUNDLE_ENTRIES}

    def visit(path, relative, depth):
        if depth > BUNDLE_DEPTH:
            return False
        names = []
        for name in os.listdir(path if isinstance(path, bytes) else os.fsencode(path)):
            budget["entries"] -= 1
            if budget["entries"] < 0:
                return False
            names.append(name)
        for name in sorted(names):
            full = os.path.join(os.fsencode(path), name)
            entry = os.lstat(full)
            if not (stat.S_ISDIR(entry.st_mode) or stat.S_ISREG(entry.st_mode)):
                return False
            inner = os.path.join(relative, name) if relative else name
            hasher.update(struct.pack("<Q", len(inner)))
            hasher.update(inner)
            hasher.update(struct.pack("<I", entry.st_mode))
            if stat.S_ISDIR(entry.st_mode):
                if not visit(full, inner, depth + 1):
                    return False
            elif entry.st_nlink == 1:
                budget["bytes"] -= entry.st_size
                if budget["bytes"] < 0:
                    return False
                with open(full, "rb") as handle:
                    contents = handle.read()
                hasher.update(struct.pack("<Q", len(contents)))
                hasher.update(contents)
            else:
                return False
        return True

    return hasher.hexdigest() if visit(os.fsencode(directory), b"", 0) else None


def check_skill_digests(conn, report):
    """Skill bundle digests that a remembered answer covers, and those of a
    question still open, whose answer is checked against the bundle before
    the skill runs. A settled question's subject is a record only."""
    rows = []
    if table_exists(conn, "remembered_answers"):
        rows += [
            (f"remembered answer {answer}", subject)
            for answer, subject in conn.execute(
                "SELECT id, subject FROM remembered_answers "
                "WHERE json_extract(subject, '$.kind') = 'skill' ORDER BY id"
            )
        ]
    if table_exists(conn, "approval_requests"):
        rows += [
            (f"open question {question}", subject)
            for question, subject in conn.execute(
                "SELECT id, subject FROM approval_requests "
                "WHERE state = 'pending' AND json_extract(subject, '$.kind') = 'skill' ORDER BY id"
            )
        ]
    for holder, subject in rows:
        subject = json.loads(subject)
        digest = subject.get("digest", "")
        what = f"{holder} for skill {subject.get('name')} bundle digest"
        directory = Path(subject.get("directory", ""))
        algorithm = None
        try:
            # Path.is_file would take a file it may not look at for one
            # that is not there.
            try:
                present = stat.S_ISREG(os.stat(directory / "SKILL.md").st_mode)
            except OSError as error:
                if not absent(error):
                    raise
                present = False
            if present:
                for candidate in CANDIDATES:
                    if bundle_digest(directory, candidate) == digest:
                        algorithm = candidate
                        break
        except OSError as error:
            report.digest(
                what,
                None,
                f"the skill's files could not be read: {error.strerror} at {error.filename}",
            )
            continue
        if algorithm is not None:
            report.digest(what, algorithm, "taken again from the skill's files")
        else:
            report.digest(
                what,
                by_form(digest),
                "named by its length; the skill's files are no longer the ones answered for",
            )


PEM_LINE = re.compile(rb"-----(BEGIN|END) ([A-Z0-9 ]+)-----")
KNOWN_HOSTS_MARKER = re.compile(rb"^\s*@[\w-]+\s+")
# What DER key material `openssl` is asked to read a file as, in turn.
DER_FORMS = (
    ("certificate", ["openssl", "x509", "-inform", "DER", "-noout", "-text"]),
    ("certificate request", ["openssl", "req", "-inform", "DER", "-noout", "-text"]),
    ("public key", ["openssl", "pkey", "-pubin", "-inform", "DER", "-noout", "-text_pub"]),
    (
        "private key",
        ["openssl", "pkey", "-inform", "DER", "-noout", "-text_pub", "-passin", "pass:"],
    ),
)


def run_shown(command, block=None):
    """What `command` printed, given `block` on its input, or None."""
    try:
        shown = subprocess.run(command, input=block, capture_output=True, check=False)
    except FileNotFoundError:
        return None
    if shown.returncode != 0:
        return None
    return shown.stdout.decode(errors="replace")


def pem_algorithm(label, block):
    """What `openssl` names the public-key algorithm of one PEM block."""
    if label == "OPENSSH PRIVATE KEY":
        public = openssh_public_line(block)
        return ssh_algorithm(public) if public else None
    if label == "CERTIFICATE REQUEST":
        command = ["openssl", "req", "-noout", "-text"]
    elif "CERTIFICATE" in label:
        command = ["openssl", "x509", "-noout", "-text"]
    elif label == "RSA PUBLIC KEY":
        command = ["openssl", "rsa", "-RSAPublicKey_in", "-noout", "-text"]
    elif "PUBLIC KEY" in label:
        command = ["openssl", "pkey", "-pubin", "-noout", "-text_pub"]
    else:
        # Only the public half is shown, so no private material is read out.
        command = ["openssl", "pkey", "-noout", "-text_pub", "-passin", "pass:"]
    return openssl_named(run_shown(command, block))


def openssl_named(shown):
    """The algorithm `openssl`'s text output names, or None."""
    if shown is None:
        return None
    lines = shown.splitlines()
    named = [
        line.strip()
        for line in lines
        if re.search(
            r"Public Key Algorithm|NIST CURVE|ASN1 OID|^[A-Z0-9-]+ (Private|Public)-Key",
            line.strip(),
        )
    ]
    if "Modulus:" in (line.strip() for line in lines) and not any("rsa" in n.lower() for n in named):
        # openssl names an RSA key by its size alone.
        named = ["RSA", *named] if named else ["RSA", lines[0].strip()]
    return "; ".join(named) or (lines[0].strip() if lines else None)


def openssh_public_line(block):
    """The public key an OpenSSH private key file holds, as a line of an
    `authorized_keys` file. It is stored unencrypted ahead of the private
    part, so no passphrase is needed and no private material is read."""
    body = b"".join(block.strip().splitlines()[1:-1])
    try:
        data = base64.b64decode(body, validate=True)
    except ValueError:
        return None
    magic = b"openssh-key-v1\0"
    if not data.startswith(magic):
        return None
    offset = len(magic)

    def string():
        nonlocal offset
        (length,) = struct.unpack_from(">I", data, offset)
        offset += 4 + length
        if offset > len(data):
            raise ValueError("truncated")
        return data[offset - length : offset]

    try:
        string()  # cipher
        string()  # key derivation
        string()  # key derivation options
        offset += 4  # the number of keys
        public = string()
        (length,) = struct.unpack_from(">I", public, 0)
        kind = public[4 : 4 + length]
    except (ValueError, struct.error):
        return None
    return kind + b" " + base64.b64encode(public) + b"\n"


def ssh_algorithm(key):
    """What `ssh-keygen` names an SSH public key: its size and type."""
    shown = run_shown(["ssh-keygen", "-l", "-f", "-"], key)
    if shown is None:
        return None
    # "<bits> <fingerprint> <comment> (<type>)": the fingerprint and
    # comment are left out.
    named = shown.strip().split()
    return f"{named[-1].strip('()')}, {named[0]} bits" if len(named) >= 2 else None


def key_material(contents):
    """Each piece of key material in a file's `contents`, in order, as
    (label, form, bytes). The form is `pem`, `der` or `ssh`, or `unended`
    for a PEM block begun and never ended, `cut` for DER bytes that end
    part-way through an element, and `line` for a line `ssh-keygen` could
    not read. Every line outside a PEM block that is neither blank nor a
    comment is given to `ssh-keygen`, which names the key in it, after any
    options, host names or known_hosts marker, or does not. A file none of
    whose lines it reads, and that holds no PEM block, is read as DER."""
    found = []
    opened = None
    for line in contents.splitlines(keepends=True):
        marker = PEM_LINE.search(line)
        if marker and marker.group(1) == b"BEGIN":
            if opened is not None:
                found.append((opened[0], "unended", b""))
            opened = (marker.group(2).decode(), [line])
            continue
        if opened is not None:
            opened[1].append(line)
            if marker and marker.group(2).decode() == opened[0]:
                found.append((opened[0], "pem", b"".join(opened[1])))
                opened = None
            continue
        text = line.strip()
        if not text or text.startswith(b"#"):
            continue
        entry = KNOWN_HOSTS_MARKER.sub(b"", text) + b"\n"
        named = ssh_algorithm(entry)
        found.append(("SSH key", "ssh", named) if named else ("line", "line", b""))
    if opened is not None:
        found.append((opened[0], "unended", b""))
    if any(form != "line" for _, form, _ in found):
        return found
    # No line is a key: the file is DER, or holds nothing this check reads.
    return der_elements(contents)


def der_elements(contents):
    """`contents` read as DER elements one after another, as a chain of
    certificates is: each whole element, then any bytes that end part-way
    through one. Empty where the contents do not open as DER."""
    found = []
    offset = 0
    while offset < len(contents):
        end = der_element_end(contents, offset)
        if end is None:
            if found:
                found.append(("DER element", "cut", contents[offset:]))
            return found
        found.append(("DER element", "der", contents[offset:end]))
        offset = end
    return found


def der_element_end(contents, offset):
    """Where the DER SEQUENCE at `offset` ends, or None where none is whole
    there."""
    if offset + 2 > len(contents) or contents[offset] != 0x30:
        return None
    first = contents[offset + 1]
    if first < 0x80:
        header, length = 2, first
    else:
        count = first & 0x7F
        if count == 0 or count > 4 or offset + 2 + count > len(contents):
            return None
        header = 2 + count
        length = int.from_bytes(contents[offset + 2 : offset + header], "big")
    end = offset + header + length
    return end if end <= len(contents) else None


def der_material(element):
    """What `openssl` reads one DER element as: (kind, algorithm), or None."""
    for kind, command in DER_FORMS:
        named = openssl_named(run_shown(command, element))
        if named is not None:
            return kind, named
    return None


def check_operator_key_material(root, report):
    """Keys and certificates under `secrets` beside the managed secret key.
    Swage makes none of them: each is the operator's, kept with the
    algorithm the operator chose, so each is named and none fails the check.
    Anything that cannot be read is said to be unread."""
    secrets = root / "secrets"
    try:
        if not stat.S_ISDIR(os.stat(secrets).st_mode):
            return
    except OSError as error:
        if not absent(error):
            report.line("unread", f"directory {secrets}", "unknown", error.strerror)
        return

    def unreadable_directory(error):
        report.line("unread", f"directory {error.filename}", "unknown", error.strerror)

    for directory, subdirectories, files in os.walk(secrets, onerror=unreadable_directory):
        subdirectories.sort()
        for name in sorted(files):
            path = Path(directory) / name
            if path == root / MANAGED_KEY_FILE:
                continue
            try:
                contents = read_regular_file(path)
            except OSError as error:
                report.line("unread", f"file {path}", "unknown", error.strerror)
                continue
            found = key_material(contents)
            if not found:
                report.line(
                    "unread",
                    f"file {path}",
                    "unknown",
                    "no key or certificate openssl or ssh-keygen can read",
                )
                continue
            for index, (label, form, data) in enumerate(found, start=1):
                place = f" {index} of {len(found)}" if len(found) > 1 else ""
                if form == "unended":
                    algorithm, why = None, "it begins and never ends"
                elif form == "cut":
                    algorithm, why = None, "it ends part-way through"
                elif form == "ssh":
                    algorithm, why = data, None
                elif form == "line":
                    algorithm, why = None, "ssh-keygen read no key in it"
                elif form == "der":
                    der = der_material(data)
                    if der is not None:
                        label, algorithm = der
                    else:
                        algorithm = None
                    why = "openssl could not read it"
                else:
                    algorithm, why = pem_algorithm(label, data), "openssl could not read it"
                what = f"{label.lower()}{place} in {path}"
                if algorithm is None:
                    report.line("unread", what, "unknown", why)
                else:
                    report.line(
                        "operator",
                        what,
                        algorithm,
                        "the operator's own, kept as the operator chose it",
                    )


def main(argv):
    if len(argv) != 2:
        print(__doc__.strip().splitlines()[2].strip(), file=sys.stderr)
        return 2
    root = Path(argv[1]).expanduser().resolve()
    report = Report()
    try:
        conn = open_store(root)
        with conn:
            check_managed_secrets(conn, root, report)
            check_replay_digests(conn, report)
            check_journal_hashes(conn, report)
            check_skill_digests(conn, report)
        conn.close()
        check_operator_key_material(root, report)
    except (sqlite3.Error, OSError) as error:
        print(f"{root}: {error}", file=sys.stderr)
        return 2
    except SystemExit as stop:
        print(stop, file=sys.stderr)
        return 2
    print(
        f"\n{report.allowed} allowed, {report.refused} not allowed, "
        f"{report.unread} not read either way, {report.kept} kept as records only, "
        f"{report.operator} the operator's own."
    )
    return 1 if report.refused else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
