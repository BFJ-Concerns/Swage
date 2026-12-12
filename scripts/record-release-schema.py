"""Record the schema shipped at a release cut."""

import re
import sqlite3
import sys
from pathlib import Path
from textwrap import indent


SQLITE = Path(__file__).resolve().parents[1] / "crates/swage-storage/src/sqlite"
STEPS = SQLITE / "release_steps"
CARRIED = "pub(super) const CARRIED: &[Release] = &["
ALIASES = "pub(super) const SCHEMA_UNCHANGED: &[SchemaUnchanged] = &["


def definitions(sql):
    # Match the store fingerprint's input, ignoring comments outside object
    # definitions and the order in which independent objects were created.
    with sqlite3.connect(":memory:") as db:
        db.executescript(sql)
        return db.execute(
            "SELECT type, name, tbl_name, sql FROM sqlite_schema "
            "WHERE substr(name, 1, 7) <> 'sqlite_' ORDER BY type, name"
        ).fetchall()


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
    schema = (SQLITE / "schema.sql").read_text()
    form = definitions(schema)
    recorded = STEPS / f"{version}.sql"
    latest = carried[-1] if carried else None

    if version in carried or version in aliases:
        schema_of = aliases.get(version, version)
        if definitions((STEPS / f"{schema_of}.sql").read_text()) != form:
            sys.exit(f"release {version} already names a different schema")
        return
    if latest and definitions((STEPS / f"{latest}.sql").read_text()) == form:
        if recorded.exists():
            sys.exit(f"release {version} already has a schema snapshot")
        entry = f'SchemaUnchanged {{\n    version: "{version}",\n    schema_of: "{latest}",\n}}'
        registry.write_text(append_entry(text, ALIASES, entry))
        return

    if recorded.exists() and definitions(recorded.read_text()) != form:
        sys.exit(f"release {version} already has a different schema")
    if not recorded.exists():
        recorded.write_text(schema)
    entry = (
        f'Release {{\n    version: "{version}",\n'
        f'    definitions: include_str!("release_steps/{version}.sql"),\n'
        '    step: &Step::BY_NAME,\n}'
    )
    registry.write_text(append_entry(text, CARRIED, entry))


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: record-release-schema.py VERSION")
    record(sys.argv[1])
