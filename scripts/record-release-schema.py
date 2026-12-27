"""Record the schema shipped at a release cut."""

import hashlib
import re
import subprocess
import sys
from pathlib import Path
from textwrap import indent


SQLITE = Path(__file__).resolve().parents[1] / "crates/swage-storage/src/sqlite"
STEPS = SQLITE / "release_steps"
CARRIED = "pub(super) const CARRIED: &[Release] = &["
ALIASES = "pub(super) const SCHEMA_UNCHANGED: &[SchemaUnchanged] = &["
SHIPPED_STEPS = "const SHIPPED_STEPS: &[(&str, &str)] = &["


def fingerprints(*paths):
    """The form the store gives each file of definitions, by the rule it opens
    a store by. The storage crate has to build, which the registry stops it
    doing while an entry names a file that is not there."""
    printed = subprocess.run(
        ["cargo", "run", "--quiet", "--locked", "-p", "swage-storage",
         "--example", "schema_fingerprint", "--", *paths],
        cwd=SQLITE, stdout=subprocess.PIPE, text=True, check=False)
    if printed.returncode:
        sys.exit("the storage crate could not say what form the schema has")
    return printed.stdout.split()


def step_digest(version):
    """The digest of the code of the step from `version`, taken as the test
    `a_closed_step_is_as_its_release_shipped_it` takes it."""
    module = STEPS / f"from_{version.replace('.', '_')}"
    code = hashlib.sha384()
    for part in [module.with_suffix(".rs"), *sorted(module.glob("*"))]:
        if not part.exists():
            continue
        for line in part.read_text().splitlines():
            if line == "#[cfg(test)]":
                break
            line = line.strip()
            if line and not line.startswith("//"):
                code.update(f"{line}\n".encode())
    return code.hexdigest()


def array_entries(text, marker):
    _, start, tail = text.partition(marker)
    entries, end, _ = tail.partition("];")
    if not start or not end:
        sys.exit(f"could not locate the registry array {marker}")
    return entries


def append_entry(text, marker, entry):
    existing = array_entries(text, marker)
    if not existing:
        updated = entry
    else:
        old = existing if existing.startswith("\n") else "\n" + indent(existing, "    ") + ",\n"
        updated = old + indent(entry, "    ") + ",\n"
    return text.replace(marker + existing + "];", marker + updated + "];", 1)


def record(version):
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        sys.exit(f"invalid release version {version!r}")

    registry = SQLITE / "release_steps.rs"
    text = registry.read_text()
    carried = re.findall(
        r'include_str!\("release_steps/([0-9.]+)\.sql"\)', array_entries(text, CARRIED)
    )
    aliases = dict(re.findall(
        r'version: "([0-9.]+)",\s+schema_of: "([0-9.]+)"', array_entries(text, ALIASES)
    ))
    schema = SQLITE / "schema.sql"
    recorded = STEPS / f"{version}.sql"

    if version in carried or version in aliases:
        form, recorded_form = fingerprints(
            schema, STEPS / f"{aliases.get(version, version)}.sql")
        if recorded_form != form:
            sys.exit(f"release {version} already names a different schema")
        return
    if carried:
        latest = carried[-1]
        form, latest_form = fingerprints(schema, STEPS / f"{latest}.sql")
        if latest_form == form:
            if recorded.exists():
                sys.exit(f"release {version} already has a schema snapshot")
            entry = f'SchemaUnchanged {{\n    version: "{version}",\n    schema_of: "{latest}",\n}}'
            registry.write_text(append_entry(text, ALIASES, entry))
            return

    if recorded.exists():
        form, recorded_form = fingerprints(schema, recorded)
        if recorded_form != form:
            sys.exit(f"release {version} already has a different schema")
    else:
        recorded.write_text(schema.read_text())
    # So that a commit of every tracked change takes it: the registry names it.
    subprocess.run(["git", "add", "--intent-to-add", "--", recorded], cwd=SQLITE, check=True)
    entry = (
        f'Release {{\n    version: "{version}",\n'
        f'    definitions: include_str!("release_steps/{version}.sql"),\n'
        '    step: &Step::BY_NAME,\n}'
    )
    text = append_entry(text, CARRIED, entry)
    if carried:
        # This release closes the step that reaches its form.
        shipped = f'(\n    "{latest}",\n    "{step_digest(latest)}",\n)'
        text = append_entry(text, SHIPPED_STEPS, shipped)
    registry.write_text(text)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: record-release-schema.py VERSION")
    record(sys.argv[1])
