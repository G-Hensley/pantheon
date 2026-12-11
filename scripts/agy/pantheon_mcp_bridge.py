#!/usr/bin/env python3
"""Carry MCP between agy and the Pantheon pane it is running in.

agy reads its MCP servers from one saved file, takes no launch flag or
variable for another, and expands no variables inside that file (measured on
agy 1.5.24, Pantheon issue #140). So a pane cannot hand agy its own endpoint
the way it does for the other agent CLIs. Instead the owner installs one
command-type entry that starts this script (see install.py beside it). agy
runs it as a child, the child inherits the pane's environment, and Pantheon
puts the pane's endpoint and token there:

    PANTHEON_MCP_URL    the pane's own endpoint, on loopback
    PANTHEON_MCP_TOKEN  the bearer token that proves the caller is that pane

Each JSON-RPC line agy writes to stdin is sent to that endpoint as one HTTP
POST, and whatever comes back is written to stdout, one message per line.

Outside a Pantheon pane neither variable is set. The script then answers as an
empty server with no tools, so agy starts normally and nothing is contacted.

Standard library only: the copy of Python inside agy's snap has nothing else.
"""

import json
import os
import sys
import threading
import urllib.error
import urllib.parse
import urllib.request

URL_ENV = "PANTHEON_MCP_URL"
TOKEN_ENV = "PANTHEON_MCP_TOKEN"

# Longer than the longest call Pantheon holds open (ask_conductor waits up to
# fifteen minutes for an answer), so the bridge is never what ends a call.
TIMEOUT_SECONDS = 1200

# Starting a session again after Pantheon has forgotten the old one is two
# short calls, made while other calls wait for the outcome.
REVIVE_TIMEOUT_SECONDS = 30

# Pantheon only ever serves a pane on loopback. Anything else in the variable
# did not come from Pantheon, and the token must not be sent to it.
LOOPBACK_HOSTS = ("127.0.0.1", "localhost", "::1")

_stdout_lock = threading.Lock()


def emit(message):
    """Write one JSON-RPC message to agy, on one line."""
    text = json.dumps(message, separators=(",", ":"))
    with _stdout_lock:
        sys.stdout.write(text + "\n")
        sys.stdout.flush()


def note(text):
    """Say something to whoever reads agy's log. Never to stdout."""
    sys.stderr.write("pantheon bridge: %s\n" % text)
    sys.stderr.flush()


def is_request(message):
    return isinstance(message, dict) and "method" in message and "id" in message


def loopback_endpoint(url):
    """The URL if it is a plain HTTP loopback address, otherwise nothing."""
    if not url:
        return None
    try:
        parts = urllib.parse.urlsplit(url)
    except ValueError:
        return None
    if parts.scheme != "http" or parts.hostname not in LOOPBACK_HOSTS:
        return None
    return url


class Refused(Exception):
    """Pantheon answered with an HTTP error, under the session named here."""

    def __init__(self, code, session):
        super().__init__(code)
        self.code = code
        self.session = session


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    """Refuse redirects: one would carry the token to another address."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def direct_opener():
    """An opener that ignores proxy variables and never follows a redirect.

    urllib sends even a loopback request through `http_proxy` when one is set,
    which would hand the pane's token to the proxy.
    """
    return urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirect())


def refuse_discovery(message):
    """Answer `server/discover` as a server that has never heard of it.

    A client that tries discovery first falls back to `initialize` when told
    the method does not exist. Pantheon's endpoint keeps a session per client,
    and a discovery call without one is refused there with an HTTP error that
    says nothing about falling back, so the answer is given here.
    """
    error = {"code": -32601, "message": "Method not found"}
    emit({"jsonrpc": "2.0", "id": message["id"], "error": error})


def answer_inactive(message):
    """Behave as a server with nothing in it."""
    if not is_request(message):
        return
    method = message["method"]
    if method == "initialize":
        params = message.get("params")
        version = params.get("protocolVersion") if isinstance(params, dict) else None
        result = {
            "protocolVersion": version or "2025-03-26",
            "capabilities": {},
            "serverInfo": {"name": "pantheon-inactive", "version": "0"},
        }
        emit({"jsonrpc": "2.0", "id": message["id"], "result": result})
    elif method == "ping":
        emit({"jsonrpc": "2.0", "id": message["id"], "result": {}})
    else:
        error = {"code": -32601, "message": "not available outside a Pantheon pane"}
        emit({"jsonrpc": "2.0", "id": message["id"], "error": error})


class Bridge:
    def __init__(self, url, token):
        self.url = url
        self.token = token
        self.opener = direct_opener()
        # Both are learned from the answer to `initialize` and sent on every
        # request after it, which is what makes the calls one MCP session.
        self.session = None
        self.protocol = None
        # agy's own `initialize` line, kept so the session can be started
        # again without agy: it only ever sends that line once.
        self.hello = None
        # Held while a session is being started again, so every other call
        # waits for the new session instead of sending the forgotten one.
        self.lock = threading.RLock()

    def headers(self):
        headers = {
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
        }
        if self.token:
            headers["Authorization"] = "Bearer " + self.token
        with self.lock:
            session, protocol = self.session, self.protocol
        if session:
            headers["Mcp-Session-Id"] = session
        if protocol:
            headers["MCP-Protocol-Version"] = protocol
        return headers, session

    def relay(self, payload, sent, quiet=False):
        """Pass one message from Pantheon on to agy.

        Returns whether it was the answer to `sent`, which is how the reader
        of an event stream knows it may stop. `quiet` keeps the message from
        agy: it has already had its answer to the `initialize` being repeated.
        """
        try:
            message = json.loads(payload)
        except ValueError:
            note("dropped a reply that was not JSON")
            return False
        if not quiet:
            emit(message)
        if not isinstance(message, dict) or not is_request(sent):
            return False
        if message.get("id") != sent["id"] or "method" in message:
            return False
        result = message.get("result")
        if sent["method"] == "initialize" and isinstance(result, dict):
            version = result.get("protocolVersion")
            if isinstance(version, str):
                self.protocol = version
        return True

    def relay_events(self, response, sent, quiet):
        """Read a server-sent event stream until the answer to `sent` arrives.

        Returns whether it did: a stream can also simply end.
        """
        data = []
        for raw in response:
            line = raw.decode("utf-8", "replace").rstrip("\r\n")
            if line.startswith("data:"):
                data.append(line[5:].lstrip(" "))
                continue
            if line or not data:
                # A comment, an `event:` or `id:` field, or a keep-alive gap.
                continue
            payload = "\n".join(data)
            data = []
            if payload.strip() and self.relay(payload, sent, quiet):
                return True
        return False

    def exchange(self, line, sent, quiet=False, timeout=TIMEOUT_SECONDS):
        """Send one message and pass on what comes back.

        Returns whether `sent` was answered. An HTTP error is raised as
        `Refused`, which carries the session the message was sent under.
        """
        headers, session = self.headers()
        request = urllib.request.Request(
            self.url, data=line.encode("utf-8"), headers=headers, method="POST"
        )
        try:
            with self.opener.open(request, timeout=timeout) as response:
                started = response.headers.get("Mcp-Session-Id")
                if started and is_request(sent) and sent["method"] == "initialize":
                    self.session = started
                kind = response.headers.get("Content-Type", "")
                if kind.startswith("text/event-stream"):
                    return self.relay_events(response, sent, quiet)
                body = response.read().decode("utf-8", "replace").strip()
                return bool(body) and self.relay(body, sent, quiet)
        except urllib.error.HTTPError as error:
            raise Refused(error.code, session) from None

    def revive(self, stale):
        """Start a new session after Pantheon has forgotten `stale`.

        Pantheon drops a session nobody has used for a few minutes, and agy
        cannot be asked to initialize again: it believes it still has one. So
        its own `initialize` is sent again, with the answer kept from it.
        Returns whether there is now a session to retry under.
        """
        with self.lock:
            if self.session != stale:
                # Another call got here first and has already started one.
                return True
            if self.hello is None:
                return False
            line, message = self.hello
            protocol = self.protocol
            self.session = None
            self.protocol = None
            try:
                self.exchange(line, message, quiet=True, timeout=REVIVE_TIMEOUT_SECONDS)
                if self.session is not None:
                    ready = '{"jsonrpc":"2.0","method":"notifications/initialized"}'
                    self.exchange(ready, None, quiet=True, timeout=REVIVE_TIMEOUT_SECONDS)
            except Exception:  # noqa: BLE001 - the caller reports the first failure
                self.session = None
            if self.session is None:
                # Left as it was, so the next call is refused the same way and
                # tries again: Pantheon may only have been busy.
                self.session, self.protocol = stale, protocol
                return False
            note("Pantheon had dropped the idle session, so a new one was started")
            return True

    def post(self, line, sent):
        """Deliver one message from agy, and make sure a request is answered."""
        if is_request(sent) and sent["method"] == "initialize":
            with self.lock:
                self.hello = (line, sent)
                self.session = None
                self.protocol = None
        for attempt in (1, 2):
            try:
                answered = self.exchange(line, sent)
            except Refused as refused:
                # 404 is how Pantheon says it no longer knows the session.
                # Nothing was done with the message, so it is safe to repeat.
                forgotten = refused.code == 404 and refused.session
                if attempt == 1 and forgotten and self.revive(refused.session):
                    continue
                self.fail(sent, "Pantheon answered HTTP %d" % refused.code)
                return
            except Exception as error:  # noqa: BLE001 - agy must always get an answer
                self.fail(sent, "could not reach Pantheon (%s)" % type(error).__name__)
                return
            if is_request(sent) and not answered:
                # A notification is never answered. A request always must be,
                # or agy waits for it for good.
                self.fail(sent, "Pantheon closed the connection without answering")
            return

    def fail(self, sent, why):
        note(why)
        if is_request(sent):
            error = {"code": -32000, "message": "pantheon bridge: " + why}
            emit({"jsonrpc": "2.0", "id": sent["id"], "error": error})

    def close(self):
        """Tell Pantheon the MCP session is over. Best effort."""
        headers, session = self.headers()
        if not session:
            return
        request = urllib.request.Request(self.url, headers=headers, method="DELETE")
        try:
            self.opener.open(request, timeout=2).close()
        except Exception:  # noqa: BLE001 - the pane may already be gone
            pass


def main():
    url = os.environ.get(URL_ENV, "").strip()
    token = os.environ.get(TOKEN_ENV, "").strip()
    endpoint = loopback_endpoint(url)
    if url and not endpoint:
        note("%s is not a loopback http address, so it is ignored" % URL_ENV)
    bridge = Bridge(endpoint, token) if endpoint else None

    for raw in sys.stdin:
        line = raw.strip()
        if not line:
            continue
        try:
            message = json.loads(line)
        except ValueError:
            note("dropped a line from agy that was not JSON")
            continue
        if is_request(message) and message["method"] == "server/discover":
            refuse_discovery(message)
        elif bridge is None:
            answer_inactive(message)
        elif is_request(message) and message["method"] != "initialize":
            # A request may wait a long time for its answer (wait_for_tasks,
            # ask_conductor), and agy must still be able to cancel it or ask
            # for something else meanwhile.
            worker = threading.Thread(target=bridge.post, args=(line, message), daemon=True)
            worker.start()
        else:
            # `initialize` settles the session every later call names, and a
            # notification is answered at once, so both are sent in order.
            bridge.post(line, message)

    if bridge is not None:
        bridge.close()


if __name__ == "__main__":
    main()
