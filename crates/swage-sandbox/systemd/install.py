"""Publish the system gateway from an operator's trusted build and placement manifest."""

import argparse
import grp
import importlib.util
import ipaddress
import os
from pathlib import Path
import pwd
import shutil
import stat
import subprocess
import sys
import tempfile
import tomllib

MANIFEST = Path("/etc/swage/placement.toml")
SYSTEM_BINARY = Path("/usr/bin/swage")
SYSTEM_UNITS = Path("/etc/systemd/system")
SOCKET = "swage-placement-supervisor.socket"
SERVICE = "swage-placement-supervisor.service"

UNITS = (SOCKET, SERVICE, "swage-relaxed-worker@.service", "swage-codex-app-server@.service")


def systemctl(*args, **kwargs):
    return subprocess.run(("/usr/bin/systemctl", "--system", *args), **kwargs)


def trusted_directory(path):
    if not path.is_absolute():
        raise ValueError(f"{path} must be absolute")
    for entry in reversed((path, *path.parents)):
        metadata = entry.lstat()
        if not stat.S_ISDIR(metadata.st_mode) or metadata.st_uid != 0 or metadata.st_mode & 0o022:
            raise ValueError(f"{entry} must be a root-owned directory with protected permissions")


def publish(destination, data, mode=0o644):
    trusted_directory(destination.parent)
    with tempfile.NamedTemporaryFile(dir=destination.parent, delete=False) as staged:
        path = Path(staged.name)
        try:
            if isinstance(data, Path):
                with data.open("rb") as source:
                    shutil.copyfileobj(source, staged)
            else:
                staged.write(data)
            staged.flush()
            os.fchmod(staged.fileno(), mode)
            os.fsync(staged.fileno())
            path.replace(destination)
        finally:
            path.unlink(missing_ok=True)


def bind_address(host, port):
    address = ipaddress.ip_address(host.strip("[]"))
    if not 1 <= port <= 65535:
        raise ValueError("the reserved port must be between 1 and 65535")
    return f"[{address}]:{port}" if address.version == 6 else f"{address}:{port}"


def verify_account(manifest, role, account):
    user = pwd.getpwnam(account)
    group = grp.getgrnam(account)
    if user.pw_uid != manifest[f"{role}_uid"] or user.pw_gid != manifest[f"{role}_gid"] or group.gr_gid != user.pw_gid:
        raise ValueError(f"{account} does not match the installation's configured UID and GID")
    if any(account in group.gr_mem and group.gr_gid != user.pw_gid for group in grp.getgrall()):
        raise ValueError(f"{account} must have no supplementary groups")


def install(args):
    units = Path(__file__).resolve().parent
    uid = int(os.environ.get("SUDO_UID", "0"))
    if uid == 0:
        raise ValueError("run installation as the operator with sudo for system publication")
    operator = pwd.getpwuid(uid)
    current = None
    if MANIFEST.exists() or MANIFEST.is_symlink():
        trusted_directory(MANIFEST.parent)
        metadata = MANIFEST.lstat()
        if not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != 0 or metadata.st_mode & 0o022:
            raise ValueError("the installed placement manifest is not root-controlled")
        installed = MANIFEST.read_bytes()
        current = tomllib.loads(installed.decode())

    dropin = SYSTEM_UNITS / (SOCKET + ".d") / "10-swage-bind.conf"
    active = systemctl("is-active", "--quiet", SOCKET).returncode == 0
    default = "127.0.0.1:3000"
    binding = None
    if active or current is not None:
        live = systemctl("show", "--property=Listen", "--value", SOCKET, capture_output=True, text=True, check=True).stdout.strip()
        if args.host is not None or args.port is not None:
            address = live.removesuffix(" (Stream)")
            host, port = address.rsplit(":", 1)
            requested = bind_address(args.host or host, args.port if args.port is not None else int(port))
            if live != f"{requested} (Stream)":
                raise ValueError("the system socket owns the paired origin. Its address cannot be changed by reinstalling")
    elif args.lan:
        binding = bind_address(args.host or "0.0.0.0", args.port if args.port is not None else 3000)

    if args.manifest is not None:
        body = args.manifest.read_bytes()
    elif current is not None:
        body = installed
        for flag, key in ((args.data, "data_directory"), (args.state, "operator_state_home")):
            if flag is not None and flag.resolve() != Path(current[key]):
                raise ValueError(f"{key} differs from the existing gateway installation")
    else:
        source = importlib.util.spec_from_file_location("swage_provision", units / "provision.py")
        provision = importlib.util.module_from_spec(source)
        source.loader.exec_module(provision)
        body = provision.default_manifest(
            args, operator, publish, trusted_directory, systemctl, SYSTEM_UNITS,
        )
    manifest = tomllib.loads(body.decode())
    if manifest["operator_uid"] != uid:
        raise ValueError("the manifest must name the invoking operator")
    if operator.pw_gid != manifest["operator_gid"]:
        raise ValueError("the manifest must name the operator's primary group")
    verify_account(manifest, "tool", "swage-tool")
    if "codex" in manifest:
        verify_account(
            {f"service_{key}": manifest["codex"][f"service_{key}"] for key in ("uid", "gid")},
            "service",
            "swage-codex",
        )

    for key in ("operator_home", "operator_state_home", "data_directory", "runtime_directory"):
        path = Path(manifest[key])
        if path.resolve(strict=True) != path or not path.is_dir():
            raise ValueError(f"{key} needs a canonical, existing directory")
    runtime = Path(manifest["tool_runtime"])
    trusted_directory(runtime / "usr/bin")
    if not manifest.get("uplink", {}).get("subnets"):
        raise ValueError("provide an uplink and at least one private tool subnet")

    if current is not None:
        for key in ("operator_uid", "operator_state_home", "data_directory"):
            if manifest[key] != current[key]:
                raise ValueError(f"{key} differs from the existing gateway installation")

    MANIFEST.parent.mkdir(mode=0o755, exist_ok=True)
    publish(SYSTEM_BINARY, args.binary, 0o755)
    publish(runtime / "usr/bin/swage", args.binary, 0o755)
    for unit in UNITS:
        publish(SYSTEM_UNITS / unit, units / unit)
    if binding and binding != default:
        dropin.parent.mkdir(mode=0o755, exist_ok=True)
        publish(dropin, f"[Socket]\nListenStream=\nListenStream={binding}\n".encode())
    publish(MANIFEST, body)
    systemctl("daemon-reload", check=True)
    systemctl("enable", "--now", SOCKET, check=True)
    # A running gateway is replaced through the service while its listener
    # stays owned by the socket unit.
    systemctl("try-restart", SERVICE, check=True)


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=Path)
    parser.add_argument("manifest", type=Path, nargs="?")
    parser.add_argument("--data", type=Path)
    parser.add_argument("--state", type=Path)
    parser.add_argument("--lan", action="store_true")
    parser.add_argument("--host")
    parser.add_argument("--port", type=int)
    try:
        install(parser.parse_args())
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"Could not install the gateway: {error}\n")
