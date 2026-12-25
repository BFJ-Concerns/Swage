#!/usr/bin/env python3
"""Measure what a brand-new session is sent before anything is said.

  measure-opening.py SWAGE [--settings FILE] [--switch-on SKILL]... [--parts]

SWAGE is a gateway executable. It is run on a data root made for the purpose,
with the least configuration that reaches a model, so what is measured is what
a fresh install sends. FILE is TOML added to that configuration, and
--switch-on a skill switched on, to measure an install that has them.

One turn is taken in a new session, and what the gateway recorded of it, the
sizes the turn context inspector shows, is printed as a table: each element
ahead of the conversation, and the definitions of the tools. --parts lists
every tool. The sizes are the gateway's estimates. The model is a stub, which
no text leaves this machine for.
"""

import argparse
import importlib.util
import json
import sys
import tempfile
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "release_data_root", Path(__file__).with_name("release-data-root.py"))
driver = importlib.util.module_from_spec(spec)
spec.loader.exec_module(driver)

SAID = "Hello."


def measure(swage, work, settings, skills):
    # The stub calls a tool it knows by name, which would add a round.
    driver.CALLS.clear()
    with driver.stub_model() as base_url:
        driver.configure(work, base_url)
        with (work / "root/config.toml").open("a") as config:
            config.write('\n[models]\ndefault = "chat"\n\n[models.entries.chat]\n'
                         'provider_id = "local"\nmodel_id = "local-chat"\n')
            config.write(settings)
        with driver.Gateway(swage, work) as gateway:
            for skill in skills:
                gateway.call("PUT", f"/api/skills/{skill}/switch", {"switched_on": True})
            conversation = gateway.call("POST", "/api/conversations", {})["id"]
            driver.take_turn(gateway, conversation, SAID)
            turn = gateway.call("GET", f"/api/conversations/{conversation}")["messages"][0]["turn_id"]
            return gateway.call("GET", f"/api/turns/{turn}/context")["report"]


def rows(report, parts):
    elements = [(element["name"], element["source"], element["token_count"])
                for element in report["elements"]]
    tools = sorted(report.get("tool_definitions", []), key=lambda tool: (-tool["token_count"], tool["name"]))
    total = sum(tool["token_count"] for tool in tools)
    yield from elements
    yield "tool definitions", f"{len(tools)} tools", total
    if parts:
        yield from ((f"— {tool['name']}", "tool", tool["token_count"]) for tool in tools)
    # The report's own total is of the elements, framed as one request.
    yield "**everything**", "", report["total_tokens"] + total


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("swage")
    parser.add_argument("--settings", type=Path)
    parser.add_argument("--switch-on", action="append", default=[], metavar="SKILL")
    parser.add_argument("--parts", action="store_true")
    parser.add_argument("--json", action="store_true", help="print the whole report")
    asked = parser.parse_args()
    settings = "\n" + asked.settings.read_text() if asked.settings else ""
    with tempfile.TemporaryDirectory(prefix="swage-opening-") as directory:
        work = Path(directory)
        try:
            report = measure(asked.swage, work, settings, asked.switch_on)
        except Exception as error:
            log = work / "gateway.log"
            print(f"{error}\n{log.read_text()[-4000:] if log.exists() else ''}", file=sys.stderr)
            return 1
    if asked.json:
        print(json.dumps(report, indent=2))
        return 0
    print("| Part | What it is | Tokens |\n|---|---|---:|")
    for name, source, count in rows(report, asked.parts):
        print(f"| {name} | {source} | {count:,} |")
    return 0


if __name__ == "__main__":
    sys.exit(main())
