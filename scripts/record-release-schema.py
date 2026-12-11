"""Record the schema shipped at a release cut."""

import re
import sqlite3
import sys
from pathlib import Path


SQLITE = Path(__file__).resolve().parents[1] / "crates/swage-storage/src/sqlite"
STEPS = SQLITE / "release_steps"


def definitions(sql):
    # Match the store fingerprint's input, ignoring comments outside object
    # definitions and the order in which independent objects were created.
    with sqlite3.connect(":memory:") as db:
        db.executescript(sql)
        return db.execute(
            "SELECT type, name, tbl_name, sql FROM sqlite_schema "
            "WHERE substr(name, 1, 7) <> 'sqlite_' ORDER BY type, name"
        ).fetchall()


def alias(version, schema_of, indent=""):
    return (
        f'{indent}SchemaUnchanged {{\n'
        f'{indent}    version: "{version}",\n'
        f'{indent}    schema_of: "{schema_of}",\n'
        f'{indent}}}'
    )


def record(version):
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        sys.exit(f"invalid release version {version!r}")

    registry = SQLITE / "release_steps.rs"
    text = registry.read_text()
    carried = text.partition("pub(super) const CARRIED:")[2].partition("];")[0]
    releases = re.findall(r'include_str!\("release_steps/([0-9.]+)\.sql"\)', carried)
    prefix, marker, aliases = text.partition(
        "pub(super) const SCHEMA_UNCHANGED: &[SchemaUnchanged] = &["
    )
    entries, end, remainder = aliases.partition("];")
    if not releases or not marker or not end:
        sys.exit("could not locate the release schema registry")
    latest = releases[-1]

    schema = (SQLITE / "schema.sql").read_text()
    recorded = STEPS / f"{version}.sql"
    same_schema = definitions(schema) == definitions((STEPS / f"{latest}.sql").read_text())
    versions = dict(re.findall(r'version: "([0-9.]+)",\s+schema_of: "([0-9.]+)"', entries))
    if version in versions:
        if not same_schema or versions[version] != latest or recorded.exists():
            sys.exit(f"release {version} already names a different schema")
        return
    if recorded.exists():
        if definitions(recorded.read_text()) != definitions(schema):
            sys.exit(f"release {version} already has a different schema")
        return
    if not same_schema:
        recorded.write_text(schema)
        return

    versions[version] = latest
    if len(versions) == 1:
        updated = alias(version, latest)
    else:
        updated = "\n" + "".join(
            alias(release, schema_of, "    ") + ",\n"
            for release, schema_of in versions.items()
        )
    registry.write_text(prefix + marker + updated + end + remainder)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: record-release-schema.py VERSION")
    record(sys.argv[1])
