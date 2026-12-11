#!/usr/bin/env python3
"""Install or remove the one agy entry a Pantheon agy pane depends on.

Run by the owner, once. Pantheon never runs it and never writes agy's
configuration itself.

It does two things inside agy's home directory:

1. copies pantheon_mcp_bridge.py to <home>/pantheon/, where agy can read it;
2. adds a `pantheon` server to <home>/.gemini/config/mcp_config.json that
   starts that copy. Every other entry and key in the file is kept.

The entry holds a path and nothing else: no address, no token. Those reach
the bridge through the pane's environment, so agy started anywhere else gets
an empty server.

    python3 scripts/agy/install.py              install or update
    python3 scripts/agy/install.py --uninstall  remove both again
    python3 scripts/agy/install.py --home DIR   agy's home, if it is not the snap's
"""

import argparse
import json
import os
import shutil
import sys
import tempfile

SERVER = "pantheon"
BRIDGE = "pantheon_mcp_bridge.py"
SNAP_HOME = os.path.join("~", "snap", "antigravity-cli", "common")


class Refused(Exception):
    """The install cannot go ahead, and nothing was changed."""


def bridge_source():
    return os.path.join(os.path.dirname(os.path.abspath(__file__)), BRIDGE)


def resolve_home(given):
    if given:
        home = os.path.abspath(os.path.expanduser(given))
        if not os.path.isdir(home):
            raise Refused("%s is not a directory." % home)
        return home
    home = os.path.expanduser(SNAP_HOME)
    if not os.path.isdir(home):
        raise Refused(
            "agy's snap home was not found at %s.\n"
            "Pass --home with the directory that holds agy's .gemini folder." % home
        )
    return home


def read_config(path):
    """The parsed file and its exact text. Missing or empty means no servers."""
    try:
        with open(path, "r", encoding="utf-8") as handle:
            text = handle.read()
    except FileNotFoundError:
        return {}, None
    if not text.strip():
        return {}, text
    try:
        config = json.loads(text)
    except ValueError as error:
        raise Refused("%s is not valid JSON (%s). Nothing was changed." % (path, error))
    if not isinstance(config, dict):
        raise Refused("%s does not hold a JSON object. Nothing was changed." % path)
    servers = config.get("mcpServers", {})
    if not isinstance(servers, dict):
        raise Refused("mcpServers in %s is not an object. Nothing was changed." % path)
    return config, text


def write_config(path, config, original):
    """Replace the file in one step, keeping a copy of what was there first."""
    directory = os.path.dirname(path)
    os.makedirs(directory, exist_ok=True)
    backup = path + ".before-pantheon"
    if original and original.strip() and not os.path.exists(backup):
        shutil.copy2(path, backup)
        print("Kept the previous file as %s" % backup)
    mode = os.stat(path).st_mode & 0o777 if os.path.exists(path) else 0o600
    handle, temporary = tempfile.mkstemp(dir=directory, prefix=".mcp_config.")
    try:
        with os.fdopen(handle, "w", encoding="utf-8") as out:
            json.dump(config, out, indent=2)
            out.write("\n")
        os.chmod(temporary, mode)
        os.replace(temporary, path)
    except BaseException:
        if os.path.exists(temporary):
            os.unlink(temporary)
        raise


def config_file(home):
    """agy's MCP file, or the file it is a link to.

    Someone who keeps the file elsewhere and links to it gets that file
    edited and the link left alone. Writing to the link's own path would
    replace the link with a separate copy.
    """
    return os.path.realpath(os.path.join(home, ".gemini", "config", "mcp_config.json"))


def same_file(left, right):
    try:
        with open(left, "rb") as a, open(right, "rb") as b:
            return a.read() == b.read()
    except FileNotFoundError:
        return False


def install(home):
    source = bridge_source()
    target_dir = os.path.join(home, "pantheon")
    target = os.path.join(target_dir, BRIDGE)
    config_path = config_file(home)
    entry = {"command": "python3", "args": [target]}

    # Read first: a file that cannot be understood stops everything before
    # the bridge is copied.
    config, original = read_config(config_path)

    if same_file(source, target):
        print("Bridge already current: %s" % target)
    else:
        os.makedirs(target_dir, exist_ok=True)
        shutil.copyfile(source, target)
        os.chmod(target, 0o644)
        print("Copied the bridge to %s" % target)

    servers = config.setdefault("mcpServers", {})
    previous = servers.get(SERVER)
    if previous == entry:
        print("Entry already present in %s" % config_path)
    else:
        if previous is not None:
            print("Replacing an older '%s' entry: %s" % (SERVER, json.dumps(previous)))
        servers[SERVER] = entry
        write_config(config_path, config, original)
        print("Added the '%s' entry to %s" % (SERVER, config_path))

    print("Done. Restart agy if it is running, then open an agy pane in Pantheon.")


def uninstall(home):
    target_dir = os.path.join(home, "pantheon")
    target = os.path.join(target_dir, BRIDGE)
    config_path = config_file(home)

    config, original = read_config(config_path)
    servers = config.get("mcpServers", {})
    previous = servers.get(SERVER)
    ours = isinstance(previous, dict) and previous.get("args") == [target]
    if ours:
        del servers[SERVER]
        write_config(config_path, config, original)
        print("Removed the '%s' entry from %s" % (SERVER, config_path))
    elif previous is not None:
        print("Left the '%s' entry alone: it does not point at %s" % (SERVER, target))
    else:
        print("No '%s' entry in %s" % (SERVER, config_path))

    if os.path.exists(target):
        os.unlink(target)
        print("Removed %s" % target)
    if os.path.isdir(target_dir) and not os.listdir(target_dir):
        os.rmdir(target_dir)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--home", help="agy's home directory (default: the snap's)")
    parser.add_argument("--uninstall", action="store_true", help="remove the entry and the bridge")
    args = parser.parse_args()
    try:
        home = resolve_home(args.home)
        if args.uninstall:
            uninstall(home)
        else:
            install(home)
    except Refused as refusal:
        print(str(refusal), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
