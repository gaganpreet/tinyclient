#!/usr/bin/env python3
"""A fake chat.google.com on 127.0.0.1 for this scenario, standard library only.

It is the test fake of `crates/chatd/tests/support/googlechat_fake.rs`, cut down to what one
person's sign-in, read, send and receive need, and written in Python because the lab ships only
this folder beside the built app. The pages and listings are the same files: `fixtures/` is a
copy of `crates/chatd/tests/fixtures/googlechat/`, and a chatd test fails if the two differ.
Where the Rust fake documents a shape (and why), this one follows it; read that file for the
reasons.

What it serves, on one listener that `TINYCLIENT_GOOGLECHAT_API` points chatd at:

  GET  /                                   the Chat page (cookies needed), with a fresh XSRF token
  POST /u/0/api/<method>?c=<n>             paginated_world, list_topics, create_topic,
                                           mark_group_readstate, catch_up_*, get_group, members
  POST /punctual/prod-04-us/v1/chooseServer, v1/refreshCreds
  POST /punctual/prod-04-us/multi-watch/channel   init (no SID) and forward (with SID)
  GET  /punctual/prod-04-us/multi-watch/channel   the long poll, chunked, held open

Every value is invented. `python3 fake_chat.py --self-test` checks the page and a send without
chatd.
"""

import base64
import json
import os
import queue
import socket
import sys
import threading
import time
from urllib.parse import unquote_plus

HERE = os.path.dirname(os.path.abspath(__file__))
FIXTURES = os.path.join(HERE, "fixtures")

ME = "100000000000000000001"
ADA = "100000000000000000002"
BO = "100000000000000000003"
FERNHILL = "AAAAfake01"
ORCHARD = "AAAAfake02"
DM_ADA = "AAAAfakeD1"
HIDDEN = "AAAAfakeH1"
HANDLE = "f00df00df00df00df00df00df00df00d"
KEY = "fakeKEY0001"
REGION = "prod-04-us"
LOCALE = "en"
CHANNEL_TOKEN = "fakeS8ab"
COOKIES = [
    ("SID", "fakeSIDcookie0001"), ("HSID", "fakeHSID0001"), ("SSID", "fakeSSID0001"), ("OSID", "fakeOSID0001"),
    ("APISID", "fakeAPISID0001"), ("SAPISID", "fakeSAPISID0001"), ("COMPASS", "fakeCOMPASS0001"),
    ("__Secure-1PSID", "fake1PSID0001"), ("__Secure-1PSIDTS", "fake1PSIDTS0001"), ("__Secure-3PSIDTS", "fake3PSIDTS0001"),
    ("SIDCC", "fakeSIDCC0001"), ("OTZ", "fakeOTZ0001"),
]
REQUIRED = ["SID", "HSID", "SSID", "OSID"]
AGENT = "Mozilla/5.0 (X11; Linux x86_64) ExampleBrowser/1.0"
CHANNEL = "/punctual/%s/multi-watch/channel" % REGION
CHOOSE = "/punctual/%s/v1/chooseServer" % REGION
REFRESH = "/punctual/%s/v1/refreshCreds" % REGION
SIGNIN_PAGE = ('<!doctype html><html><head><script>window.WIZ_global_data = {"qwAQke":"AccountsSignInUi"};'
               "</script></head><body></body></html>")
END = object()


def compact(value):
    return json.dumps(value, separators=(",", ":"), ensure_ascii=False)


def now_us():
    return time.time_ns() // 1000


def fixture(name):
    with open(os.path.join(FIXTURES, name), encoding="utf-8") as handle:
        return handle.read()


def helper_output():
    """What the stand-in sign-in helper prints: cookies, the browser's agent, its language."""
    return compact({"cookies": dict(COOKIES), "user_agent": AGENT, "locale": LOCALE})


def field(value, n):
    """Field n of a positional array (element n-1 after a type tag, or key "n" of a trailing object)."""
    if not isinstance(value, list):
        return None
    skip = 1 if value and isinstance(value[0], str) and (value[0].startswith("dfe.") or value[0] == "er") else 0
    if value and isinstance(value[-1], dict) and str(n) in value[-1]:
        return value[-1][str(n)]
    at = skip + n - 1
    return value[at] if 0 <= at < len(value) else None


def conversation_id(reference):
    space = field(field(reference, 1), 1)
    direct = field(field(reference, 3), 1)
    found = space if space is not None else direct
    return found if isinstance(found, str) else None


def is_direct(conversation):
    return conversation in (DM_ADA, HIDDEN) or conversation.startswith("AAAAfakeD")


def conversation_ref(conversation):
    return [None, None, [conversation]] if is_direct(conversation) else [[conversation]]


def form(text):
    found = {}
    for pair in text.split("&"):
        if "=" in pair:
            name, value = pair.split("=", 1)
            found[unquote_plus(name)] = unquote_plus(value)
    return found


def frame_text(text):
    """`<length>\\n<json>`, the length in UTF-16 code units."""
    return "%d\n%s" % (len(text.encode("utf-16-le")) // 2, text)


# Protobuf, for the event envelopes the long poll carries as base64.

def _varint(value):
    value &= (1 << 64) - 1
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        if value == 0:
            out.append(byte)
            return bytes(out)
        out.append(byte | 0x80)


def pb_varint(n, value):
    return _varint(n << 3) + _varint(value)


def pb_bytes(n, value):
    if isinstance(value, str):
        value = value.encode("utf-8")
    return _varint(n << 3 | 2) + _varint(len(value)) + value


def pb_conversation(conversation):
    return pb_bytes(3 if is_direct(conversation) else 1, pb_bytes(1, conversation))


def message_proto(conversation, mid, author, created, text):
    thread = pb_bytes(2, mid) + pb_bytes(3, pb_conversation(conversation))
    reference = pb_bytes(1, pb_bytes(4, thread)) + pb_bytes(2, mid)
    who = pb_bytes(2, pb_bytes(1, pb_bytes(1, author) + pb_varint(2, 0)))
    return (pb_bytes(1, reference) + who + pb_varint(3, created) + pb_varint(4, created) + pb_bytes(10, text)
            + pb_varint(13, created) + pb_bytes(14, mid) + pb_varint(28, 1))


def message_json(conversation, mid, author, created, text):
    fields = [None] * 28
    fields[0] = [[None, None, None, [None, mid, conversation_ref(conversation)]], mid]
    fields[1] = [[author, 0]]
    fields[2] = str(created)
    fields[3] = str(created)
    fields[9] = text
    fields[12] = str(created)
    fields[13] = mid
    fields[27] = 1
    return fields


def payload_posted(conversation, mid, author, created, text):
    posted = pb_bytes(1, message_proto(conversation, mid, author, created, text)) + pb_varint(4, created) + pb_varint(6, 1)
    return pb_bytes(6, posted) + pb_varint(12, 6)


def envelope(conversation, user, payloads):
    now = now_us()
    out = (pb_bytes(1, pb_conversation(conversation)) + pb_bytes(5, pb_bytes(1, user) + pb_varint(2, 0))
           + pb_bytes(6, pb_varint(1, now)) + pb_bytes(7, pb_varint(1, now) + pb_varint(2, now - 1000000)))
    for payload in payloads:
        out += pb_bytes(8, payload)
    return out


def event_data(watch, conversation, raw):
    encoded = base64.b64encode(raw).decode("ascii")
    now = str(now_us())
    return [[[[watch, [None, [[[None, encoded, None, now], [[["group"], [conversation], [None, now]]], 0, 1]]]]]]]


def accepted_watch(watch, start):
    return [[[[watch, [[str(start)]]]]]]


def bootstrap_page(xsrf, created_s):
    registration = json.loads(fixture("registration.json").replace("{{CREATED_S}}", str(created_s)))
    world = json.loads(fixture("world.json"))
    world += [None] * (11 - len(world))
    world[10] = registration
    world[3] = [str(now_us())]
    settings = json.loads(fixture("settings.json"))
    request = [None, [[30]], None, [4, 2, 5, 6, 7, 3, 8], None, None, None, None, 0]
    ds0 = compact([None, None, [request, world], None, None, None, [None, settings]])
    return fixture("bootstrap.html").replace("{{XSRF}}", xsrf).replace("{{ACCOUNT}}", ME).replace("{{DS0}}", ds0)


class Call:
    def __init__(self, method, target, headers, body):
        self.method = method
        raw, _, self.query = target.partition("?")
        self.path = unquote_plus(raw)
        self.headers = headers
        self.body = body

    def param(self, name):
        return form(self.query).get(name)

    def json(self):
        try:
            return json.loads(self.body)
        except ValueError:
            return None

    def rpc(self):
        return self.path[len("/u/0/api/"):] if self.path.startswith("/u/0/api/") else None

    def conversation(self):
        at = {"list_topics": 8, "create_topic": 5, "mark_group_readstate": 1, "get_group": 1, "catch_up_group": 1}.get(self.rpc() or "")
        return conversation_id(field(self.json(), at)) if at else None

    def added_watches(self):
        found = []
        data = form(self.body)
        for n in range(8):
            try:
                spec_map = json.loads(data.get("req%d___data__" % n, ""))
            except ValueError:
                continue
            try:
                spec = spec_map[0][0][1]
                watch = spec_map[0][0][0]
            except (IndexError, TypeError, KeyError):
                continue
            if isinstance(spec, list):
                start = spec[0] if spec else None
                try:
                    start = int(start)
                except (TypeError, ValueError):
                    start = 0
                found.append((watch, start))
        return found


class Fake:
    def __init__(self):
        self.lock = threading.Lock()
        self.listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.listener.bind(("127.0.0.1", 0))
        self.listener.listen(32)
        self.base = "http://127.0.0.1:%d" % self.listener.getsockname()[1]
        self.log = []
        self.bootstraps = 0
        self.chosen = 0
        self.inits = 0
        self.gsessionid = None
        self.sid = None
        self.aid = 0
        self.watch = None
        self.queued = []
        self.poll = None
        self.polls = 0
        self.sent = []
        self.stopping = threading.Event()
        threading.Thread(target=self._accept, daemon=True).start()

    # What the driver asks of it.

    def note(self, line):
        with self.lock:
            self.log.append("%.1f %s" % (time.time(), line))

    def sent_texts(self):
        with self.lock:
            return list(self.sent)

    def polling(self):
        with self.lock:
            return self.poll is not None

    def push_message(self, conversation, mid, author, text):
        """A message posted by `author`, as the user's events watch carries it."""
        created = now_us()
        raw = envelope(conversation, author, [payload_posted(conversation, mid, author, created, text)])
        with self.lock:
            watch = self.watch or "1"
        self.push(event_data(watch, conversation, raw))

    def push(self, data):
        with self.lock:
            if self.poll is not None:
                self.poll.put(data)
            else:
                self.queued.append(data)

    def stop(self):
        self.stopping.set()
        with self.lock:
            if self.poll is not None:
                self.poll.put(END)
        try:
            self.listener.close()
        except OSError:
            pass

    # Serving.

    def _accept(self):
        while not self.stopping.is_set():
            try:
                conn, _ = self.listener.accept()
            except OSError:
                return
            threading.Thread(target=self._serve, args=(conn,), daemon=True).start()

    def _serve(self, conn):
        reader = conn.makefile("rb")
        try:
            while not self.stopping.is_set():
                call = read_request(reader)
                if call is None:
                    return
                self.note("%s %s" % (call.method, call.path))
                if call.method == "GET" and call.path == CHANNEL and call.param("TYPE") == "xmlhttp":
                    if not self._poll(call, conn):
                        return
                    continue
                status, kind, body = self._answer(call)
                if not write_reply(conn, status, kind, body):
                    return
        except OSError:
            return
        finally:
            try:
                conn.close()
            except OSError:
                pass

    def _signed_in(self, call):
        names = [pair.strip().split("=", 1)[0] for pair in call.headers.get("cookie", "").split(";") if "=" in pair]
        return all(name in names for name in REQUIRED)

    def _answer(self, call):
        if call.method == "GET" and call.path == "/":
            if not self._signed_in(call):
                return 200, "text/html; charset=utf-8", SIGNIN_PAGE
            with self.lock:
                self.bootstraps += 1
                xsrf = "fakeXSRF%04d" % self.bootstraps
            return 200, "text/html; charset=utf-8", bootstrap_page(xsrf, now_us() // 1000000)
        if call.rpc() is not None:
            return self._api(call.rpc(), call)
        if call.method == "POST" and call.path == CHOOSE:
            return self._choose(call)
        if call.method == "POST" and call.path == REFRESH:
            return 200, "application/json+protobuf; charset=UTF-8", "[]"
        if call.method == "POST" and call.path == CHANNEL:
            return self._forward(call) if call.param("SID") else self._init(call)
        return 404, "text/html; charset=utf-8", "<!doctype html><title>Error 404 (Not Found)</title>"

    def _api(self, method, call):
        def rpc(message):
            return 200, "application/json; charset=utf-8", ")]}'\n[%s]" % message

        def error(status, code):
            return status, "application/json; charset=utf-8", ")]}'\n" + compact([["er", None, None, None, None, status, None, None, None, code]])

        if call.method != "POST":
            return error(405, 3)
        if not self._signed_in(call):
            return error(401, 16)
        with self.lock:
            xsrf = "fakeXSRF%04d" % max(self.bootstraps, 1)
        if call.headers.get("x-framework-xsrf-token") != xsrf:
            return error(403, 7)
        if method == "paginated_world":
            world = json.loads(fixture("world.json"))
            world[3] = [str(now_us())]
            if field(call.json(), 9) in (1, "1"):
                registration = json.loads(fixture("registration.json").replace("{{CREATED_S}}", str(now_us() // 1000000)))
                world += [None] * (11 - len(world))
                world[10] = registration
            return rpc(compact(world))
        if method in ("catch_up_user", "catch_up_group"):
            reply = ["dfe.cu.cu", None, [], 1]
            if method == "catch_up_group":
                reply.append([1])
            return rpc(compact(reply))
        if method == "list_topics":
            conversation = call.conversation() or ""
            if conversation in (FERNHILL, ORCHARD, DM_ADA):
                return rpc(fixture("topics.%s.json" % conversation).strip())
            return rpc(compact(["dfe.t.lt", [], [], [str(now_us())], True, True, []]))
        if method == "create_topic":
            return self._create_topic(call, rpc)
        if method == "mark_group_readstate":
            stamp = field(call.json(), 2)
            state = [None] * 22
            state[1] = str(stamp)
            state[3] = 0
            state[15] = 2
            return rpc(compact(["dfe.rs.mgrs", state, [str(now_us())]]))
        if method == "heartbeat":
            return rpc('["dfe.hb.hbr"]')
        if method == "get_group":
            return rpc(compact(["dfe.g.gg", [conversation_ref(call.conversation() or "")]]))
        if method == "list_members":
            return rpc('["dfe.mem.lm",[]]')
        if method == "get_members":
            people = [(ME, "Sam Example", "sam@example.invalid"), (ADA, "Ada Example", "ada@example.invalid"), (BO, "Bo Example", "bo@example.invalid")]
            return rpc(compact(["dfe.mem.gm", [[[[pid, 0], name, None, email]] for pid, name, email in people]]))
        return error(404, 5)

    def _create_topic(self, call, rpc):
        body = call.json()
        mid = field(body, 7) if isinstance(field(body, 7), str) else ""
        text = field(body, 2) if isinstance(field(body, 2), str) else ""
        conversation = call.conversation() or ""
        created = now_us()
        with self.lock:
            self.sent.append((conversation, text))
        thread = [[None, mid, conversation_ref(conversation)], str(created), None, None, None, None,
                  [message_json(conversation, mid, ME, created, text)], None, None, None, None, None, [1], None, str(created)]
        reply = ["dfe.t.ct", thread, [str(created), str(created - 1000000)]]
        # Google sends our own message back on the stream too; the adapter drops it by id.
        raw = envelope(conversation, ME, [payload_posted(conversation, mid, ME, created, text)])
        with self.lock:
            watch = self.watch or "1"
        self.push(event_data(watch, conversation, raw))
        return rpc(compact(reply))

    def _choose(self, call):
        if call.param("key") != KEY or HANDLE not in call.body:
            body = compact({"error": {"code": 400, "message": "Request contains an invalid argument.", "status": "INVALID_ARGUMENT"}})
            return 400, "application/json; charset=UTF-8", body
        with self.lock:
            self.chosen += 1
            self.gsessionid = "fakeGSESSION%04d" % self.chosen
            self.sid = None
            session = self.gsessionid
        now = str(now_us())
        return 200, "application/json+protobuf; charset=UTF-8", compact([session, 1, None, now, now])

    def _init(self, call):
        with self.lock:
            matches = self.gsessionid is not None and call.param("gsessionid") == self.gsessionid and call.param("key") == KEY
        if not matches or call.param("VER") != "8":
            return 400, "text/html; charset=UTF-8", "Unknown SID"
        added = call.added_watches()
        with self.lock:
            self.inits += 1
            self.sid = "fakeS%03d" % self.inits
            self.aid = 0
            watch = str(added[0][0]) if added else "1"
            start = added[0][1] if added and added[0][1] else now_us()
            self.watch = watch
            if self.poll is not None:
                self.poll.put(END)
                self.poll = None
            self.queued[:0] = [[[None, None, [CHANNEL_TOKEN]]], accepted_watch(watch, start)]
            body = compact([[0, ["c", self.sid, "", 8, 15, 30000]]])
        return 200, "application/javascript; charset=utf-8", frame_text(body)

    def _forward(self, call):
        with self.lock:
            if call.param("SID") != self.sid or call.param("gsessionid") != self.gsessionid:
                return 400, "text/html; charset=UTF-8", "Unknown SID"
            added = call.added_watches()
            if "user-targeted-changes" in call.body and added:
                self.watch = str(added[0][0])
            body = compact([1, self.aid, 7])
        for watch, start in added:
            self.push(accepted_watch(str(watch), start or now_us()))
        return 200, "application/javascript; charset=utf-8", frame_text(body)

    def _poll(self, call, conn):
        feed = queue.Queue()
        with self.lock:
            known = self.sid is not None and call.param("SID") == self.sid and call.param("gsessionid") == self.gsessionid
            if not known:
                ok = write_reply(conn, 400, "text/html; charset=UTF-8", "Unknown SID")
                return ok
            if call.param("AID") not in (None, "0"):
                feed.put(["noop"])
            for waiting in self.queued:
                feed.put(waiting)
            self.queued = []
            if self.poll is not None:
                self.poll.put(END)
            self.polls += 1
            self.poll = feed
        head = ("HTTP/1.1 200 OK\r\nContent-Type: application/javascript; charset=utf-8\r\nTransfer-Encoding: chunked\r\n"
                "Cache-Control: no-cache, no-store, max-age=0, must-revalidate\r\n\r\n")
        try:
            conn.sendall(head.encode("ascii"))
            while not self.stopping.is_set():
                try:
                    data = feed.get(timeout=0.5)
                except queue.Empty:
                    continue
                if data is END:
                    conn.sendall(b"0\r\n\r\n")
                    return True
                with self.lock:
                    self.aid += 1
                    text = frame_text(compact([[self.aid, data]])).encode("utf-8")
                conn.sendall(b"%x\r\n" % len(text) + text + b"\r\n")
                self.note("long poll: frame %d (%d bytes)" % (self.aid, len(text)))
            return False
        except OSError:
            return False
        finally:
            with self.lock:
                if self.poll is feed:
                    self.poll = None
                left = []
                while True:
                    try:
                        data = feed.get_nowait()
                    except queue.Empty:
                        break
                    if data is not END:
                        left.append(data)
                self.queued[:0] = left


def read_request(reader):
    line = reader.readline()
    if not line:
        return None
    parts = line.decode("latin-1").split()
    if len(parts) < 2:
        return None
    method, target = parts[0], parts[1]
    headers = {}
    while True:
        header = reader.readline()
        if not header:
            return None
        text = header.decode("latin-1").rstrip("\r\n")
        if not text:
            break
        name, _, value = text.partition(":")
        name, value = name.strip().lower(), value.strip()
        if name in headers:
            value = headers[name] + ("; " if name == "cookie" else ", ") + value
        headers[name] = value
    if headers.get("transfer-encoding", "").lower() == "chunked":
        body = b""
        while True:
            size = int(reader.readline().split(b";")[0].strip() or b"0", 16)
            piece = reader.read(size + 2)
            if size == 0:
                break
            body += piece[:size]
    else:
        body = reader.read(int(headers.get("content-length", "0") or "0"))
    return Call(method, target, headers, body.decode("utf-8", "replace"))


def write_reply(conn, status, kind, body):
    reason = {200: "OK", 400: "Bad Request", 401: "Unauthorized", 403: "Forbidden", 404: "Not Found", 405: "Method Not Allowed"}.get(status, "Error")
    data = body.encode("utf-8")
    head = "HTTP/1.1 %d %s\r\nContent-Length: %d\r\nContent-Type: %s\r\n\r\n" % (status, reason, len(data), kind)
    try:
        conn.sendall(head.encode("ascii") + data)
        return True
    except OSError:
        return False


def _self_test():
    import http.client
    fake = Fake()
    host = fake.base[len("http://"):]
    cookie = "; ".join("%s=%s" % pair for pair in COOKIES)
    con = http.client.HTTPConnection(host, timeout=10)
    con.request("GET", "/", headers={"Cookie": cookie})
    page = con.getresponse().read().decode()
    assert '"SMqcke":"fakeXSRF0001"' in page and "Fernhill Collective" in page and HANDLE in page, page[:300]
    body = compact([None, "hello", None, None, [[FERNHILL]], [1], "fakeCli0001", 1, [1]])
    con.request("POST", "/u/0/api/create_topic?c=1", body=body, headers={"Cookie": cookie, "X-Framework-Xsrf-Token": "fakeXSRF0001"})
    reply = con.getresponse().read().decode()
    assert reply.startswith(")]}'\n") and "dfe.t.ct" in reply and "fakeCli0001" in reply, reply[:200]
    assert fake.sent_texts() == [(FERNHILL, "hello")], fake.sent_texts()
    con.request("POST", "/u/0/api/list_topics?c=2", body=compact([None, 32] + [None] * 5 + [[[FERNHILL]]]),
                headers={"Cookie": cookie, "X-Framework-Xsrf-Token": "fakeXSRF0001"})
    assert "The seed swap is on Saturday" in con.getresponse().read().decode()
    con.request("GET", "/", headers={})
    assert "AccountsSignInUi" in con.getresponse().read().decode()
    fake.stop()
    print("fake_chat self-test: ok")


if __name__ == "__main__":
    if "--self-test" in sys.argv:
        _self_test()
    else:
        print(__doc__)
