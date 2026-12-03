"""Prepare the default system installation from the operator and host."""

import ipaddress
import json
import os
from pathlib import Path
import pwd
import shutil
import subprocess
import tempfile

RUNTIME = Path("/usr/lib/swage/worker")
PRIVATE = Path("/var/lib/swage/private")
VOLUME = PRIVATE / "volume"
BACKING = VOLUME / "data"
IMAGE = PRIVATE / "data.ext4"
TOOLS = ("env", "sh", "bash", "git", "python3", "openssl", "curl", "cat", "ls", "id",
         "mkdir", "rm", "cp", "mv", "grep", "sed", "find", "head", "tail", "wc", "stat", "sort",
         "touch", "diff", "basename", "dirname", "readlink", "uname", "date", "which")


def capture(*args, operator=None):
    identity = ({} if operator is None else
                dict(user=operator.pw_uid, group=operator.pw_gid, extra_groups=[]))
    return subprocess.check_output(args, text=True, env={"PATH": "/usr/bin:/bin"}, **identity)


def system_program(name):
    program = shutil.which(name, path="/usr/sbin:/usr/bin:/sbin:/bin")
    if program is None:
        raise ValueError(f"install the distribution package that provides {name}")
    trusted_file(Path(program))
    return program


def trusted_file(path):
    resolved = path.resolve(strict=True)
    for item in (resolved, *resolved.parents):
        metadata = item.stat()
        if metadata.st_uid != 0 or metadata.st_mode & 0o022:
            raise ValueError(f"the distribution file {resolved} has a writable component")
    if not resolved.is_file():
        raise ValueError(f"{resolved} is not a regular distribution file")
    return resolved


def copy_system_file(runtime, path):
    path = Path(path)
    if not path.is_absolute() or ".." in path.parts:
        raise ValueError(f"invalid runtime path {path}")
    source = trusted_file(path)
    destination = runtime / path.relative_to("/")
    destination.parent.mkdir(parents=True, exist_ok=True)
    if not destination.exists():
        shutil.copyfile(source, destination)
        destination.chmod(source.stat().st_mode & 0o755)


def copy_libraries(runtime, executable, operator, optional=False):
    with executable.open("rb") as stream:
        if stream.read(4) != b"\x7fELF":
            return
    try:
        links = capture("/usr/bin/ldd", executable, operator=operator)
    except subprocess.CalledProcessError:
        if optional:
            return
        raise
    for line in links.splitlines():
        token = line.split("=>", 1)[-1].strip().split()
        if token[:2] == ["not", "found"] and not optional:
            raise ValueError(f"a library required by {executable} is missing")
        if token and token[0].startswith("/"):
            copy_system_file(runtime, token[0])
            loader = line.strip().split()[0]
            if loader.startswith("/") and loader != token[0]:
                # The ELF interpreter uses its original name even when ldd
                # also prints the resolved distribution path.
                copy_system_file(runtime, loader)


def resolver():
    for source in (Path("/run/systemd/resolve/resolv.conf"), Path("/etc/resolv.conf")):
        if not source.is_file():
            continue
        servers = []
        for line in source.read_text().splitlines():
            fields = line.split()
            if len(fields) >= 2 and fields[0] == "nameserver":
                address = ipaddress.ip_address(fields[1].split("%", 1)[0])
                if address.version == 4 and not (address.is_loopback or address.is_unspecified):
                    servers.append(f"nameserver {address}\n")
        if servers:
            return "".join(servers)
    raise ValueError("no outbound IPv4 DNS server is available for the worker runtime")


def provision_runtime(binary, operator, trusted_directory, runtime=RUNTIME, dns=None):
    runtime.parent.mkdir(mode=0o755, exist_ok=True)
    trusted_directory(runtime.parent)
    if runtime.exists():
        trusted_directory(runtime / "usr/bin")
        return
    with tempfile.TemporaryDirectory(prefix=".worker-", dir=runtime.parent) as stage:
        root = Path(stage)
        root.chmod(0o755)
        for name in TOOLS:
            path = Path("/usr/bin") / name
            if path.exists():
                copy_system_file(root, path)
                copy_libraries(root, path, operator, optional=True)
            elif name in ("env", "sh", "git", "python3"):
                raise ValueError(f"install the distribution's {name} before running just install")
        copy_libraries(root, binary, operator)
        for name in ("sh", "bash"):
            if not (root / "usr/bin" / name).exists():
                continue
            target = root / "bin" / name
            target.parent.mkdir(exist_ok=True)
            target.symlink_to(f"../usr/bin/{name}")
        (root / "usr/bin/python").symlink_to("python3")
        commands = (
            (("git", "--exec-path"), ()),
            (("python3", "-I", "-c", "import sysconfig; print(sysconfig.get_path('stdlib'))"),
             ("site-packages", "dist-packages", "__pycache__")),
        )
        for args, ignored in commands:
            source = Path(capture(f"/usr/bin/{args[0]}", *args[1:], operator=operator).strip())
            trusted_directory(source)
            destination = root / source.relative_to("/")
            shutil.copytree(source, destination, symlinks=True, dirs_exist_ok=True,
                            ignore=shutil.ignore_patterns(*ignored))
            for entry in source.rglob("*"):
                if (entry.is_file() and not entry.is_symlink()
                        and (entry.suffix == ".so" or not ignored)
                        and not any(part in ignored for part in entry.parts)):
                    copy_libraries(root, trusted_file(entry), operator, optional=True)
        (root / "etc").mkdir(exist_ok=True)
        (root / "etc/resolv.conf").write_text(dns if dns is not None else resolver())
        for path in (Path("/etc/ssl/certs"), Path("/etc/ca-certificates"),
                     Path("/usr/share/ca-certificates")):
            if path.is_dir():
                shutil.copytree(path, root / path.relative_to("/"), symlinks=True, dirs_exist_ok=True)
        root.rename(runtime)


def allocate_network():
    ip = system_program("ip")
    default = json.loads(capture(ip, "-j", "-4", "route", "show", "default"))
    if not default:
        raise ValueError("the host has no default IPv4 route for tools")
    uplink = min(default, key=lambda route: route.get("metric", 0))["dev"]
    routes = json.loads(capture(ip, "-j", "-4", "route", "show", "table", "all"))
    occupied = [ipaddress.ip_network(route["dst"], strict=False) for route in routes
                if route.get("dst") not in (None, "default") and route.get("table") != "local"]
    pool = next((candidate for candidate in ipaddress.ip_network("100.64.0.0/10").subnets(new_prefix=26)
                 if all(not candidate.overlaps(route) for route in occupied)), None)
    if pool is None:
        raise ValueError("the host has no unused private tool subnet pool")
    return uplink, tuple(pool.subnets(new_prefix=30))


def provision_backing(publish, trusted_directory, systemctl, system_units, operator):
    PRIVATE.mkdir(mode=0o700, parents=True, exist_ok=True)
    trusted_directory(PRIVATE)
    VOLUME.mkdir(mode=0o700, exist_ok=True)
    trusted_directory(VOLUME)
    if not IMAGE.exists():
        with tempfile.NamedTemporaryFile(dir=PRIVATE, delete=False) as staged:
            path = Path(staged.name)
            try:
                staged.truncate(8 * 1024**3)
                subprocess.run((system_program("mkfs.ext4"), "-q", "-F", path), check=True)
                os.fsync(staged.fileno())
                path.replace(IMAGE)
            finally:
                path.unlink(missing_ok=True)
    trusted_file(IMAGE)
    mount_unit = capture("/usr/bin/systemd-escape", "--path", "--suffix=mount", VOLUME).strip()
    publish(system_units / mount_unit, f"""[Unit]
Description=Swage private data filesystem

[Mount]
What={IMAGE}
Where={VOLUME}
Type=ext4
Options=loop,nosuid,nodev,noexec
""".encode())
    systemctl("daemon-reload", check=True)
    systemctl("start", mount_unit, check=True)
    if not VOLUME.is_mount():
        raise ValueError("the private Swage data filesystem did not mount")
    VOLUME.chmod(0o700)
    BACKING.mkdir(mode=0o700, exist_ok=True)
    if BACKING.is_symlink():
        raise ValueError("the backing directory must be inside the private data filesystem")
    os.chown(BACKING, operator.pw_uid, operator.pw_gid)
    BACKING.chmod(0o700)
    service = system_units / "swage-placement-supervisor.service.d"
    service.mkdir(mode=0o755, exist_ok=True)
    publish(service / "10-swage-data.conf", f"[Unit]\nRequires={mount_unit}\nAfter={mount_unit}\n".encode())


def default_manifest(args, operator, publish, trusted_directory, systemctl, system_units):
    for name in ("useradd", "ldd", "git", "python3", "mkfs.ext4", "ip", "nsenter", "nft",
                 "mount", "systemctl", "systemd-escape", "sysctl"):
        system_program(name)
    if not Path("/dev/fuse").exists():
        raise ValueError("the host must provide /dev/fuse for managed tool grants")
    systemd = capture("/usr/bin/systemctl", "--version").splitlines()[0].split()[1]
    if int(systemd) < 257:
        raise ValueError("systemd 257 or later is required for isolated tool workers")
    uplink, subnets = allocate_network()
    home = Path(operator.pw_dir).resolve(strict=True)
    data = (args.data or home / ".swage").resolve()
    state = (args.state or home / ".local/state").resolve()
    runtime = Path("/run/user") / str(operator.pw_uid)
    if data == state or data in state.parents or state in data.parents:
        raise ValueError("the instance data root and operator state must be disjoint")
    for path in (data, state):
        if any(str(path).startswith(reserved) for reserved in ("/etc/", "/usr/", "/run/", "/proc/", "/sys/", "/dev/")):
            raise ValueError(f"{path} is reserved for the system, not an installation root")
        if not path.is_dir():
            # The operator creates these names with their own access.
            subprocess.run(("/usr/bin/mkdir", "-p", "-m", "700", path), user=operator.pw_uid,
                           group=operator.pw_gid, extra_groups=[], check=True)
        if path.stat().st_uid != operator.pw_uid:
            raise ValueError(f"{path} must belong to the operator")
    for path in (state, *state.parents):
        metadata = path.stat()
        if metadata.st_uid not in (0, operator.pw_uid) or metadata.st_mode & 0o022:
            raise ValueError(f"operator state has a writable ancestor: {path}")
    if any(data.iterdir()):
        raise ValueError(f"{data} is not empty. Choose a fresh SWAGE_HOME for this installation")
    if not runtime.is_dir() or runtime.stat().st_uid != operator.pw_uid:
        raise ValueError("start installation from the operator's Linux login session")

    try:
        worker = pwd.getpwnam("swage-tool")
    except KeyError:
        subprocess.run((system_program("useradd"), "--system", "--user-group", "--no-create-home",
                        "--home-dir", "/nonexistent", "--shell", "/usr/bin/nologin", "swage-tool"),
                       check=True)
        worker = pwd.getpwnam("swage-tool")
    provision_runtime(args.binary, operator, trusted_directory)
    publish(Path("/etc/sysctl.d/70-swage-forwarding.conf"), b"net.ipv4.ip_forward = 1\n")
    subprocess.run((system_program("sysctl"), "-p", "/etc/sysctl.d/70-swage-forwarding.conf"), check=True)
    provision_backing(publish, trusted_directory, systemctl, system_units, operator)

    result = {
        "operator_uid": operator.pw_uid, "operator_gid": operator.pw_gid,
        "operator_home": str(home), "operator_state_home": str(state),
        "data_directory": str(data), "runtime_directory": str(runtime),
        "tool_uid": worker.pw_uid, "tool_gid": worker.pw_gid, "tool_runtime": str(RUNTIME),
        "exports": [],
    }
    lines = [f"{key} = {json.dumps(value, ensure_ascii=False)}" for key, value in result.items()]
    chromium = shutil.which("chromium", path="/usr/bin:/bin")
    if chromium:
        lines.extend(("", "[chromium]", f"default = {json.dumps(chromium)}"))
    lines.extend(("", "[[managed_exports]]", f"visible = {json.dumps(str(data))}",
                  f"backing = {json.dumps(str(BACKING))}", "", "[uplink]",
                  f"interface = {json.dumps(uplink)}"))
    for subnet in subnets:
        lines.extend(("", "[[uplink.subnets]]", f'ipv4 = "{subnet.network_address}"'))
    return ("\n".join(lines) + "\n").encode()
