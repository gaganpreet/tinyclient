#!/usr/bin/env python3
"""A person adds a Google Chat account, opens a space, sends a message and sees one arrive.

The real app (this build's chatd and window) runs in a scratch TINYCLIENT_DIR against
`fake_chat.py`, a fake chat.google.com on 127.0.0.1 with invented people and spaces. Sign-in runs
a stand-in for `tinyclient-login` (`TINYCLIENT_LOGIN`) that prints invented cookies, as the real
helper prints the browser's; chatd then loads the fake's Chat page with them, as it loads Google's.

Steps, all with the keyboard on the window:
  1. first launch: Down to Google Chat on the sign-in card, Return; Return again on the sheet's
     "Continue with Google". The account connects. (A build with no Google Chat has no such row:
     the same keys land on another network, and this step fails.)
  2. the conversation list holds Fernhill Collective;
  3. the jump box (secondary-K) opens it, and its invented history is there;
  4. "hello" is typed and sent, the fake receives it, and it is shown as sent;
  5. the fake pushes a message from Ada Example on the live channel, and it appears;
  6. the app quits.
What each step asserts comes from the app's own side: the fake's record of what chatd asked,
`tinyclient --text` (the same chatd the window draws from), and the store the window reads.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR; E2E_HELPER on macOS (TinyLabHelper.app);
E2E_SABOTAGE=1 makes the stand-in helper exit as a closed browser does, so step 1 fails.
E2E_NO_WINDOW=1 drives chatd through its socket instead of the window (Linux and macOS only),
for a check of the fake and the adapter on a machine with no display. The lab never sets it.
"""

import json
import os
import shutil
import socket
import sqlite3
import stat
import struct
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import fake_chat  # noqa: E402

OUT = os.environ.get("E2E_OUT", "")
T0 = float(os.environ.get("E2E_T0") or time.time())
APP = os.environ.get("E2E_APP_DIR", "")
SABOTAGE = os.environ.get("E2E_SABOTAGE") == "1"
NO_WINDOW = os.environ.get("E2E_NO_WINDOW") == "1"
WINDOWS = sys.platform == "win32"
MAC = sys.platform == "darwin"

TITLE = "Fernhill Collective"
HISTORY = "Morning, all. The seed swap is on Saturday."
TYPED = "hello"
INCOMING = "Seeds are in the shed, Sam."
INCOMING_ID = "fakeMsg0101"
# The sign-in card lists the networks in the shell's NETWORK_ORDER: Discord, Slack, Telegram,
# Teams, Signal, Messages, Google Chat, Tiny server. Google Chat is six rows down.
ROWS_DOWN = 6

FAILED = False
STEPS = ""


def now():
    return time.time() - T0


def step(words, ok):
    global FAILED
    if not ok:
        FAILED = True
    line = json.dumps({"t": round(now(), 1), "step": words, "ok": bool(ok)}, ensure_ascii=True)
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    if STEPS:
        with open(STEPS, "a", encoding="utf-8") as handle:
            handle.write(line + "\n")
    return ok


def binaries(app_dir):
    if WINDOWS:
        return os.path.join(app_dir, "chatd.exe"), os.path.join(app_dir, "tinyclient.exe")
    if MAC and app_dir.endswith(".app"):
        mac = os.path.join(app_dir, "Contents", "MacOS")
        return os.path.join(mac, "chatd"), os.path.join(mac, "tinyclient")
    return os.path.join(app_dir, "chatd"), os.path.join(app_dir, "tinyclient")


def scratch_dir():
    if WINDOWS:
        path = os.path.join(OUT, "data")
        os.makedirs(path, exist_ok=True)
        return path
    # Short: chatd's socket path has a 104-108 byte limit.
    return tempfile.mkdtemp(prefix="tgc-")


def stand_in_helper(folder):
    """`tinyclient-login googlechat` as a test names it: prints invented cookies, or exits 1
    (the browser window closed) on a sabotage run."""
    printed = fake_chat.helper_output()
    if WINDOWS:
        path = os.path.join(folder, "login.cmd")
        body = "@echo off\r\nexit /b 1\r\n" if SABOTAGE else "@echo off\r\necho %s\r\n" % printed
        with open(path, "w", encoding="ascii", newline="") as handle:
            handle.write(body)
        return path
    path = os.path.join(folder, "login.sh")
    body = "#!/bin/sh\nexit 1\n" if SABOTAGE else "#!/bin/sh\nprintf '%%s' '%s'\n" % printed
    with open(path, "w", encoding="ascii") as handle:
        handle.write(body)
    os.chmod(path, os.stat(path).st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


def child_env(data, helper, base):
    env = os.environ.copy()
    for key in list(env):
        if key.startswith("TINYCLIENT_SESSION_"):
            del env[key]
    env["TINYCLIENT_DIR"] = data
    env["TINYCLIENT_LOGIN"] = helper
    env["TINYCLIENT_GOOGLECHAT_API"] = base
    env["TINYCLIENT_LOG_LEVEL"] = "info"
    if not WINDOWS and not MAC:
        for name in ("XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"):
            path = os.path.join(data, "xdg", name.lower())
            os.makedirs(path, exist_ok=True)
            env[name] = path
    return env


def popen(args, **kwargs):
    if WINDOWS:
        kwargs["creationflags"] = kwargs.get("creationflags", 0x08000000)
    return subprocess.Popen(args, **kwargs)


def stop(proc):
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()


def wait_until(limit, predicate):
    deadline = time.time() + limit
    while time.time() < deadline:
        if predicate():
            return True
        time.sleep(0.2)
    return False


def text_view(tinyclient, env, data):
    """`tinyclient --text`: the accounts and the inbox, from the chatd the window uses."""
    kwargs = {"cwd": data, "env": env, "capture_output": True, "text": True, "timeout": 30}
    if WINDOWS:
        kwargs["creationflags"] = 0x08000000
    try:
        done = subprocess.run([tinyclient, "--text"], **kwargs)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return done.stdout if done.returncode == 0 else None


def connected(tinyclient, env, data):
    text = text_view(tinyclient, env, data) or ""
    return any(line.split()[:2] == ["GoogleChat", "Connected"] for line in text.splitlines() if line.strip())


def store_rows(data, sql, args=()):
    """Rows of the store the window draws from. chatd keeps it open under WAL; a second
    connection reads what is committed."""
    path = os.path.join(data, "chat.sqlite")
    if not os.path.exists(path):
        return []
    for _ in range(10):
        try:
            con = sqlite3.connect("file:%s?mode=ro" % path.replace("\\", "/"), uri=True, timeout=2)
            try:
                return con.execute(sql, args).fetchall()
            finally:
                con.close()
        except sqlite3.Error:
            time.sleep(0.1)
    return []


def listed(data):
    rows = store_rows(data, "SELECT title FROM conversation WHERE network = 'googlechat' AND id = ?", ("s." + fake_chat.FERNHILL,))
    return bool(rows) and rows[0][0] == TITLE


def stored_message(data, text, sent_only=False):
    rows = store_rows(
        data,
        "SELECT pending FROM message WHERE network = 'googlechat' AND conversation = ? AND text = ?",
        ("s." + fake_chat.FERNHILL, text),
    )
    return any(row[0] == 0 for row in rows) if sent_only else bool(rows)


# The window, through the platform's own input. Keys are names: "down", "return", letters, and
# "secondary+k" for the shortcut key (Command on macOS, Control elsewhere).

class Keys:
    def __init__(self, pid):
        self.pid = pid
        if WINDOWS:
            self._windows_setup()
        elif not MAC:
            self._x11_setup()

    # Linux, X11: XTest, as e2e/scenarios/smoke/x11input.py does.
    def _x11_setup(self):
        import ctypes
        self.x11 = ctypes.CDLL("libX11.so.6")
        self.xtst = ctypes.CDLL("libXtst.so.6")
        self.x11.XOpenDisplay.restype = ctypes.c_void_p
        self.x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        self.x11.XStringToKeysym.restype = ctypes.c_ulong
        self.x11.XStringToKeysym.argtypes = [ctypes.c_char_p]
        self.x11.XKeysymToKeycode.restype = ctypes.c_ubyte
        self.x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
        self.xtst.XTestFakeKeyEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
        self.dpy = self.x11.XOpenDisplay(None)
        if not self.dpy:
            raise RuntimeError("cannot open the X display")

    def _x11_press(self, names):
        codes = []
        for name in names:
            sym = self.x11.XStringToKeysym(name.encode())
            code = self.x11.XKeysymToKeycode(self.dpy, sym) if sym else 0
            if not code:
                raise RuntimeError("no key called %r" % name)
            codes.append(code)
        for code in codes:
            self.xtst.XTestFakeKeyEvent(self.dpy, code, 1, 0)
            self.x11.XSync(self.dpy, 0)
            time.sleep(0.03)
        for code in reversed(codes):
            self.xtst.XTestFakeKeyEvent(self.dpy, code, 0, 0)
            self.x11.XSync(self.dpy, 0)
            time.sleep(0.03)

    # Windows: SendInput to the foreground window, which `front` made the app's.
    def _windows_setup(self):
        import ctypes
        from ctypes import wintypes
        self.ctypes = ctypes
        self.user32 = ctypes.WinDLL("user32", use_last_error=True)
        ulong_ptr = ctypes.c_size_t

        class KEYBDINPUT(ctypes.Structure):
            _fields_ = [("wVk", wintypes.WORD), ("wScan", wintypes.WORD), ("dwFlags", wintypes.DWORD),
                        ("time", wintypes.DWORD), ("dwExtraInfo", ulong_ptr)]

        class MOUSEINPUT(ctypes.Structure):
            _fields_ = [("dx", wintypes.LONG), ("dy", wintypes.LONG), ("mouseData", wintypes.DWORD),
                        ("dwFlags", wintypes.DWORD), ("time", wintypes.DWORD), ("dwExtraInfo", ulong_ptr)]

        class UNION(ctypes.Union):
            _fields_ = [("ki", KEYBDINPUT), ("mi", MOUSEINPUT)]

        class INPUT(ctypes.Structure):
            _fields_ = [("type", wintypes.DWORD), ("u", UNION)]

        self.KEYBDINPUT, self.INPUT = KEYBDINPUT, INPUT

    def _windows_send(self, vk=0, scan=0, flags=0):
        ki = self.KEYBDINPUT(wVk=vk, wScan=scan, dwFlags=flags, time=0, dwExtraInfo=0)
        event = self.INPUT(type=1)
        event.u.ki = ki
        self.user32.SendInput(1, self.ctypes.byref(event), self.ctypes.sizeof(self.INPUT))
        time.sleep(0.03)

    def _windows_press(self, vks):
        for vk in vks:
            self._windows_send(vk=vk)
        for vk in reversed(vks):
            self._windows_send(vk=vk, flags=0x0002)

    # macOS: TinyLabHelper, started through LaunchServices as the smoke driver starts it, posts
    # the key to the app's process only and lists that process's windows.
    def _mac_helper(self, *args):
        helper = os.environ.get("E2E_HELPER", "")
        if not helper:
            raise RuntimeError("E2E_HELPER is not set")
        fd, path = tempfile.mkstemp(prefix="helper-", dir=OUT)
        os.close(fd)
        subprocess.run(["open", "-W", "-n", "--stdout", path, "--stderr", path, "-a", helper, "--args"] + list(args),
                       capture_output=True, timeout=30)
        with open(path, encoding="utf-8", errors="replace") as handle:
            said = handle.read()
        os.remove(path)
        return said

    def _mac_key(self, combo):
        said = self._mac_helper("key", "--pid", str(self.pid), "--combo", combo)
        if not said.startswith("ok"):
            raise RuntimeError("key %s: %s" % (combo, said.strip()))

    def front(self):
        """The app's window in front with the keys, filling the screen as in the smoke run."""
        if MAC:
            return '"id"' in self._mac_helper("windows", "--pid", str(self.pid))
        if WINDOWS:
            found = []
            proc = self.ctypes.WINFUNCTYPE(self.ctypes.c_bool, self.ctypes.c_void_p, self.ctypes.c_void_p)

            def each(hwnd, _):
                pid = self.ctypes.c_ulong()
                self.user32.GetWindowThreadProcessId(self.ctypes.c_void_p(hwnd), self.ctypes.byref(pid))
                if pid.value == self.pid and self.user32.IsWindowVisible(self.ctypes.c_void_p(hwnd)):
                    found.append(hwnd)
                return True

            self.user32.EnumWindows(proc(each), None)
            if not found:
                return False
            hwnd = self.ctypes.c_void_p(found[0])
            self.user32.ShowWindow(hwnd, 3)
            self.user32.SetForegroundWindow(hwnd)
            return True
        listing = subprocess.run(["wmctrl", "-lp"], capture_output=True, text=True).stdout
        for line in listing.splitlines():
            parts = line.split()
            if len(parts) >= 3 and parts[2] == str(self.pid):
                subprocess.run(["wmctrl", "-i", "-r", parts[0], "-b", "add,maximized_vert,maximized_horz"])
                subprocess.run(["wmctrl", "-i", "-a", parts[0]])
                return True
        return False

    def key(self, name):
        modifier, _, key = name.rpartition("+")
        if MAC:
            mac = {"return": "return", "down": "down"}.get(key, key)
            self._mac_key(("cmd-" if modifier == "secondary" else "") + mac)
        elif WINDOWS:
            vk = {"return": 0x0D, "down": 0x28}.get(key) or ord(key.upper())
            self._windows_press(([0x11] if modifier == "secondary" else []) + [vk])
        else:
            x11 = {"return": "Return", "down": "Down"}.get(key, key)
            self._x11_press((["Control_L"] if modifier == "secondary" else []) + [x11])
        time.sleep(0.15)

    def type(self, text):
        for char in text:
            if WINDOWS:
                self._windows_send(scan=ord(char), flags=0x0004)
                self._windows_send(scan=ord(char), flags=0x0004 | 0x0002)
            elif MAC:
                self._mac_key({" ": "space"}.get(char, char))
            else:
                self._x11_press([{" ": "space"}.get(char, char)])
            time.sleep(0.06)


# The same steps through chatd's socket, for E2E_NO_WINDOW=1.

def ask(data, request):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as stream:
        stream.settimeout(30)
        stream.connect(os.path.join(data, "chat.sock"))
        body = json.dumps(request).encode()
        stream.sendall(struct.pack("!I", len(body)) + body)
        head = b""
        while len(head) < 4:
            more = stream.recv(4 - len(head))
            if not more:
                raise RuntimeError("chatd hung up")
            head += more
        size = struct.unpack("!I", head)[0]
        answer = b""
        while len(answer) < size:
            more = stream.recv(size - len(answer))
            if not more:
                raise RuntimeError("chatd hung up")
            answer += more
        return json.loads(answer)


def key_of():
    return {"network": "googlechat", "account": fake_chat.ME, "id": "s." + fake_chat.FERNHILL}


def main():
    global STEPS
    if not OUT or not APP:
        print("E2E_OUT and E2E_APP_DIR are required", file=sys.stderr)
        return 1
    os.makedirs(OUT, exist_ok=True)
    STEPS = os.path.join(OUT, "steps.jsonl")
    open(STEPS, "w", encoding="utf-8").close()
    chatd_bin, tiny_bin = binaries(APP)
    if not os.path.isfile(chatd_bin) or not os.path.isfile(tiny_bin):
        step("chatd and tinyclient are in E2E_APP_DIR", False)
        return 1

    data = scratch_dir()
    fake = fake_chat.Fake()
    helper = stand_in_helper(OUT if WINDOWS else data)
    env = child_env(data, helper, fake.base)
    chatd = window = None
    try:
        chatd = popen([chatd_bin], cwd=data, env=env, stdin=subprocess.DEVNULL,
                      stdout=open(os.path.join(OUT, "chatd.out.log"), "w", encoding="utf-8"),
                      stderr=open(os.path.join(OUT, "chatd.err.log"), "w", encoding="utf-8"))
        answered = wait_until(45, lambda: text_view(tiny_bin, env, data) is not None)
        if not step("chatd answers on a scratch directory with nobody signed in", answered and chatd.poll() is None):
            return 1

        keys = None
        if not NO_WINDOW:
            window = popen([tiny_bin], cwd=data, env=env, stdin=subprocess.DEVNULL,
                           stdout=open(os.path.join(OUT, "tinyclient.out.log"), "w", encoding="utf-8"),
                           stderr=open(os.path.join(OUT, "tinyclient.err.log"), "w", encoding="utf-8"),
                           creationflags=0)
            # The macOS recorder films the window of the process named here, and nothing else.
            with open(os.path.join(OUT, "app.pid"), "w", encoding="ascii") as handle:
                handle.write(str(window.pid))
            keys = Keys(window.pid)
            shown = wait_until(45, keys.front)
            if not step("the window is on screen, on the sign-in card", shown and window.poll() is None):
                return 1
            time.sleep(3.0)  # the card filled in

        # 1. Add account -> Google Chat.
        if keys:
            keys.front()
            for _ in range(ROWS_DOWN):
                keys.key("down")
                time.sleep(0.3)
            time.sleep(0.8)  # the Google Chat row lit, on camera
            keys.key("return")
            time.sleep(2.0)  # the sheet: "Continue with Google"
            keys.key("return")
        else:
            ask(data, {"op": "sign_in_begin", "network": "googlechat"})
            ask(data, {"op": "sign_in_answer", "network": "googlechat", "input": {"input": "open_browser"}})
        signed = wait_until(30, lambda: connected(tiny_bin, env, data))
        if not step("Add account, Google Chat: the account signs in and connects", signed):
            return 1

        # 2. The conversation list.
        if not step("the conversation list shows %s" % TITLE, wait_until(15, lambda: listed(data))):
            return 1
        time.sleep(2.0)

        # 3. Open it: the jump box, the space's name, Return.
        if keys:
            keys.front()
            keys.key("secondary+k")
            time.sleep(1.0)
            keys.type("fernhill")
            time.sleep(1.5)  # the match listed
            keys.key("return")
        else:
            ask(data, {"op": "watch", "conversation": key_of()})
            ask(data, {"op": "messages", "conversation": key_of(), "limit": 50})
        opened = wait_until(20, lambda: stored_message(data, HISTORY))
        if not step("%s opens with its history: \"%s\"" % (TITLE, HISTORY), opened):
            return 1
        time.sleep(2.5)  # the history on screen

        # 4. Send "hello". Letters typed at an open conversation go to its composer.
        if keys:
            keys.front()
            keys.type(TYPED)
            time.sleep(0.8)
            keys.key("return")
        else:
            ask(data, {"op": "send", "conversation": key_of(), "client_id": "e2e-hello-1", "text": TYPED})
        reached = wait_until(20, lambda: (fake_chat.FERNHILL, TYPED) in fake.sent_texts())
        step("\"%s\" reaches Google Chat in %s" % (TYPED, TITLE), reached)
        shown = wait_until(20, lambda: stored_message(data, TYPED, sent_only=True))
        if not step("\"%s\" is shown as sent" % TYPED, reached and shown):
            return 1
        time.sleep(2.0)

        # 5. Someone else posts; it arrives on the live channel with no click.
        live = wait_until(20, fake.polling)
        fake.push_message(fake_chat.FERNHILL, INCOMING_ID, fake_chat.ADA, INCOMING)
        arrived = wait_until(20, lambda: stored_message(data, INCOMING))
        if not step("a message from Ada Example arrives by itself: \"%s\"" % INCOMING, live and arrived):
            return 1
        time.sleep(3.0)  # the new message on screen

        # 6. Quit the way a person does.
        if keys and window is not None and window.poll() is None:
            keys.front()
            keys.key("secondary+q")
            try:
                code = window.wait(timeout=15)
            except subprocess.TimeoutExpired:
                code = None
            step("the app quits (exit %s)" % code, code == 0)
    finally:
        stop(window)
        stop(chatd)
        fake.stop()
        with open(os.path.join(OUT, "fake.log"), "w", encoding="utf-8") as handle:
            handle.write("\n".join(fake.log) + "\n")
        # The app's own logs go with the run's evidence; the scratch data does not stay.
        if os.path.isdir(os.path.join(data, "logs")):
            shutil.copytree(os.path.join(data, "logs"), os.path.join(OUT, "logs"), dirs_exist_ok=True)
        if not WINDOWS:
            shutil.rmtree(data, ignore_errors=True)
    return 1 if FAILED else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as error:  # a driver that broke is a failed run, said in words
        step("driver: %s" % error, False)
        print("driver: %s" % error, file=sys.stderr)
        sys.exit(1)
